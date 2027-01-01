//! Reading store paths from binary caches (Nix's substituters), for an
//! evaluation whose store is not on this machine.
//!
//! With `--store ssh-ng://…` and no local `--eval-store`, what an
//! import-from-derivation builds is wanted here and lies there. The
//! remote store can send it (`NarFromPath`), one path at a time down one
//! connection; a binary cache serves many at once, and may have the
//! output before anything is built. brix has no store to substitute into:
//! a path read here is a tree in memory, mounted under the store
//! directory by [`crate::host`].
//!
//! [`Substituters::closure`] finds the closure of some outputs: every
//! `.narinfo` of it, each asked for as soon as a path that refers to it
//! is known, and the NARs of the outputs themselves. The other paths of
//! the closure are [`LazyNar`]s, downloaded when something reads them:
//! evaluation rarely reads more than the output it imports, whose closure
//! can be hundreds of megabytes.
//!
//! A locked flake input is found here too ([`Substituters::source`]),
//! before it is fetched from where it comes from.
//!
//! No daemon checks what is read here, so brix does: a path must be
//! signed by a key of `trusted-public-keys` or be content-addressed
//! (`ValidPathInfo::checkSignatures`), and its NAR must have the hash and
//! size that were signed.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::Read;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use brix_flake::native::http::HttpClient;
use brix_flake::native::tarball::decompress_method;
use brix_flake::FetchSettings;
use brix_store::{
    AccessorError, BString, CanonPath, ContentAddressMethod, DirEntries, FileIngestionMethod, Hash,
    HashAlgo, Hasher, MemoryAccessor, NarInfo, SourceAccessor, Stat, StoreDir, StorePath,
};

use crate::config::SubstituterConfig;
use crate::error::{Error, Result};
use crate::s3::Bucket;

fn warn(message: &str) {
    crate::log::stderr(&format!("warning: {message}"));
}

/// A tree read as a NAR the first time something looks into it. A failure
/// is remembered, so every access reports the same one.
pub(crate) struct LazyNar {
    load: Box<dyn Fn() -> std::result::Result<MemoryAccessor, String> + Send + Sync>,
    tree: OnceLock<std::result::Result<MemoryAccessor, String>>,
}

impl LazyNar {
    pub(crate) fn new(
        load: impl Fn() -> std::result::Result<MemoryAccessor, String> + Send + Sync + 'static,
    ) -> LazyNar {
        LazyNar {
            load: Box::new(load),
            tree: OnceLock::new(),
        }
    }

    /// The tree, read now if it has not been.
    pub(crate) fn tree(&self) -> std::result::Result<&MemoryAccessor, &str> {
        self.tree
            .get_or_init(|| (self.load)())
            .as_ref()
            .map_err(String::as_str)
    }

    fn read(&self) -> std::result::Result<&MemoryAccessor, AccessorError> {
        self.tree().map_err(|e| AccessorError::Io(e.into()))
    }
}

impl SourceAccessor for LazyNar {
    fn maybe_lstat(&self, path: &CanonPath) -> std::result::Result<Option<Stat>, AccessorError> {
        self.read()?.maybe_lstat(path)
    }

    fn read_dir(&self, path: &CanonPath) -> std::result::Result<DirEntries, AccessorError> {
        self.read()?.read_dir(path)
    }

    fn read_file(&self, path: &CanonPath) -> std::result::Result<Vec<u8>, AccessorError> {
        self.read()?.read_file(path)
    }

    fn read_link(&self, path: &CanonPath) -> std::result::Result<BString, AccessorError> {
        self.read()?.read_link(path)
    }
}

/// A key of `trusted-public-keys`.
struct PublicKey {
    name: String,
    algorithm: &'static dyn ring::signature::VerificationAlgorithm,
    key: Vec<u8>,
}

/// What a DER `SubjectPublicKeyInfo` of a P-384 key starts with: all of it
/// but the uncompressed point (`04`, x, y), which is its last 97 bytes.
const P384_SPKI_PREFIX: &[u8] = &[
    0x30, 0x76, 0x30, 0x10, 0x06, 0x07, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x02, 0x01, 0x06, 0x05, 0x2b,
    0x81, 0x04, 0x00, 0x22, 0x03, 0x62, 0x00,
];
const P384_POINT_LEN: usize = 97;

impl PublicKey {
    /// `<name>:<base64>`: of the 32 bytes of an Ed25519 key, or of the
    /// `SubjectPublicKeyInfo` of another type. `None`, with a warning, for
    /// a type brix cannot check signatures of (ML-DSA): what only that key
    /// signed is not trusted, and the other keys are as good as before.
    fn parse(text: &str) -> Result<Option<PublicKey>> {
        let (name, key) = text
            .split_once(':')
            .filter(|(name, _)| !name.is_empty())
            .and_then(|(name, key)| Some((name, brix_store::hash::base64::decode(key)?)))
            .filter(|(_, key)| !key.is_empty())
            .ok_or_else(|| {
                Error::Config(format!(
                    "'{text}' in 'trusted-public-keys' is not a valid public key"
                ))
            })?;
        let (algorithm, key): (&'static dyn ring::signature::VerificationAlgorithm, _) =
            if key.len() == 32 {
                (&ring::signature::ED25519, key)
            } else if let Some(point) = key
                .strip_prefix(P384_SPKI_PREFIX)
                .filter(|point| point.len() == P384_POINT_LEN)
            {
                (&ring::signature::ECDSA_P384_SHA384_ASN1, point.to_vec())
            } else {
                warn(&format!(
                    "ignoring the key '{name}' in 'trusted-public-keys': \
                     brix can only check Ed25519 and ECDSA P-384 signatures"
                ));
                return Ok(None);
            };
        Ok(Some(PublicKey {
            name: name.to_owned(),
            algorithm,
            key,
        }))
    }
}

/// One binary cache that answered with a `nix-cache-info` brix can use.
struct BinaryCache {
    /// Without a trailing slash or settings.
    url: String,
    /// Set for an `s3://` cache, whose files other URLs lead to.
    bucket: Option<Bucket>,
    /// `?trusted=true`: its paths need no signature.
    trusted: bool,
    /// Lower is asked first.
    priority: i32,
    /// It failed: it is not asked again in this session.
    disabled: AtomicBool,
}

/// `HttpBinaryCacheStoreConfig`'s default `priority`.
const DEFAULT_PRIORITY: i32 = 50;

struct Shared {
    store_dir: StoreDir,
    http: HttpClient,
    settings: FetchSettings,
    urls: Vec<String>,
    keys: Vec<PublicKey>,
    require_sigs: bool,
    /// The usable caches in the order to ask them, opened on first use.
    caches: OnceLock<Vec<Arc<BinaryCache>>>,
}

/// A store path a cache has.
#[derive(Clone)]
pub(crate) struct Substitute {
    pub info: Arc<NarInfo>,
    pub nar: Arc<LazyNar>,
}

/// The configured binary caches.
pub(crate) struct Substituters {
    shared: Arc<Shared>,
    threads: usize,
    pool: OnceLock<rayon::ThreadPool>,
    /// The paths found so far. What was missing is not remembered: a
    /// build can put it there.
    known: Mutex<HashMap<StorePath, Substitute>>,
}

/// The state of one [`Substituters::closure`].
struct Walk<'a> {
    subs: &'a Substituters,
    seen: Mutex<HashSet<StorePath>>,
    found: Mutex<BTreeMap<StorePath, Substitute>>,
    /// Some path is in no cache, so the closure is incomplete.
    missing: AtomicBool,
}

impl Substituters {
    /// At most `threads` transfers at once (`http-connections`); 0 is
    /// rayon's default, one per CPU.
    pub(crate) fn new(
        config: &SubstituterConfig,
        store_dir: StoreDir,
        http: HttpClient,
        settings: FetchSettings,
        threads: usize,
    ) -> Result<Substituters> {
        Ok(Substituters {
            shared: Arc::new(Shared {
                store_dir,
                http,
                settings,
                urls: config.urls.clone(),
                keys: config
                    .trusted_public_keys
                    .iter()
                    .filter_map(|key| PublicKey::parse(key).transpose())
                    .collect::<Result<_>>()?,
                require_sigs: config.require_sigs,
                caches: OnceLock::new(),
            }),
            threads,
            pool: OnceLock::new(),
            known: Mutex::new(HashMap::new()),
        })
    }

    fn pool(&self) -> &rayon::ThreadPool {
        self.pool.get_or_init(|| {
            rayon::ThreadPoolBuilder::new()
                .num_threads(self.threads)
                .thread_name(|i| format!("brix-substitute-{i}"))
                .build()
                .expect("starting the substitution threads")
        })
    }

    /// Opens the caches, if they are not open yet.
    fn open(&self) {
        self.shared.caches.get_or_init(|| self.shared.open_caches());
    }

    /// The tree at `path`, a flake input's, which its lock says has the NAR
    /// hash `nar_hash`; `None` when no cache has it. Downloaded on this
    /// thread: inputs are fetched on a pool of their own.
    pub(crate) fn source(&self, path: &StorePath, nar_hash: &Hash) -> Option<Arc<LazyNar>> {
        self.open();
        let found = Shared::find(&self.shared, path)?;
        // `download` holds the NAR to the hash of the `.narinfo`.
        if found.info.nar_hash != *nar_hash {
            warn(&format!(
                "ignoring substitute for '{}', whose NAR hash is {} rather than {nar_hash}",
                self.shared.store_dir.display(path),
                found.info.nar_hash
            ));
            return None;
        }
        if let Err(e) = found.nar.tree() {
            warn(e);
            return None;
        }
        Some(found.nar)
    }

    /// The closure of `outputs`, with the outputs' own NARs downloaded, or
    /// `None` when the caches do not have all of it.
    pub(crate) fn closure(&self, outputs: &[StorePath]) -> Option<BTreeMap<StorePath, Substitute>> {
        self.open();
        let walk = Walk {
            subs: self,
            seen: Mutex::new(outputs.iter().cloned().collect()),
            found: Mutex::new(BTreeMap::new()),
            missing: AtomicBool::new(false),
        };
        self.pool().in_place_scope(|scope| {
            for output in outputs {
                let walk = &walk;
                scope.spawn(move |scope| walk.visit(scope, output.clone(), true));
            }
        });
        let found = walk.found.into_inner().expect("substitution panicked");
        self.known
            .lock()
            .expect("known substitutes poisoned")
            .extend(found.iter().map(|(p, s)| (p.clone(), s.clone())));
        if walk.missing.into_inner() {
            return None;
        }
        for output in outputs {
            if let Err(e) = found[output].nar.tree() {
                warn(e);
                // Not remembered: the next request tries again.
                self.known
                    .lock()
                    .expect("known substitutes poisoned")
                    .remove(output);
                return None;
            }
        }
        Some(found)
    }
}

impl<'a> Walk<'a> {
    /// Finds `path`, then what it refers to; an `output`'s NAR is
    /// downloaded meanwhile.
    fn visit<'s>(&'s self, scope: &rayon::Scope<'s>, path: StorePath, output: bool) {
        if self.missing.load(Ordering::Relaxed) {
            return;
        }
        let known = self
            .subs
            .known
            .lock()
            .expect("known substitutes poisoned")
            .get(&path)
            .cloned();
        let Some(substitute) = known.or_else(|| Shared::find(&self.subs.shared, &path)) else {
            self.missing.store(true, Ordering::Relaxed);
            return;
        };
        for reference in &substitute.info.references {
            let new = self
                .seen
                .lock()
                .expect("substitution panicked")
                .insert(reference.clone());
            if new {
                let reference = reference.clone();
                scope.spawn(move |scope| self.visit(scope, reference, false));
            }
        }
        self.found
            .lock()
            .expect("substitution panicked")
            .insert(path, substitute.clone());
        if output {
            // Its failure is reported by whoever asks for the tree.
            let _ = substitute.nar.tree();
        }
    }
}

impl Shared {
    /// Opens every cache at once, on threads of their own rather than a
    /// pool's. The caller may be a thread of another rayon pool (an input is
    /// fetched on one), and rayon has such a thread run its own pool's jobs
    /// while it waits: the next fetch, which waits for `caches`, which this
    /// thread is to set.
    fn open_caches(&self) -> Vec<Arc<BinaryCache>> {
        let open = |url: &str| match self.open_cache(url) {
            Ok(cache) => Some(Arc::new(cache)),
            // Said here, not by the caller, who may be holding back what it
            // says for an input that is never asked for.
            Err(e) => {
                warn(&format!("not using the substituter '{url}': {e}"));
                None
            }
        };
        let open = &open;
        let mut caches: Vec<Arc<BinaryCache>> = std::thread::scope(|scope| {
            let opening: Vec<_> = self
                .urls
                .iter()
                .map(|url| scope.spawn(move || open(url)))
                .collect();
            opening
                .into_iter()
                .filter_map(|cache| {
                    cache
                        .join()
                        .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
                })
                .collect()
        });
        // Stable: caches of one priority are asked in the order given.
        caches.sort_by_key(|cache| cache.priority);
        caches
    }

    /// The cache at `url`, its settings read from the URL and its
    /// `nix-cache-info`. Settings that only matter to a cache that is
    /// written to are not looked at.
    fn open_cache(&self, url: &str) -> std::result::Result<BinaryCache, String> {
        let (base, query) = url.split_once('?').unwrap_or((url, ""));
        let base = base.trim_end_matches('/');
        let scheme = base.split_once("://").map(|(scheme, _)| scheme);
        if !matches!(scheme, Some("http" | "https" | "file" | "s3")) {
            return Err(
                "brix reads only http://, https://, s3:// and file:// binary caches".into(),
            );
        }
        let params =
            brix_store::url::decode_query(query, true, &|_| {}).map_err(|e| e.to_string())?;
        let mut trusted = false;
        let mut priority = None;
        for (name, value) in &params {
            match name.as_str() {
                "trusted" => {
                    trusted =
                        brix_store::setting::parse_bool(name, value).map_err(|e| e.to_string())?;
                }
                "priority" => {
                    priority = Some(
                        brix_store::setting::parse_int(name, value).map_err(|e| e.to_string())?,
                    );
                }
                _ => {}
            }
        }
        let bucket = base
            .strip_prefix("s3://")
            .map(|location| Bucket::open(location, &params))
            .transpose()?;
        let mut cache = BinaryCache {
            url: base.to_owned(),
            bucket,
            trusted,
            priority: DEFAULT_PRIORITY,
            disabled: AtomicBool::new(false),
        };
        let info = match &cache.bucket {
            // S3 answers 403 to bad credentials as it does for a missing
            // file. This file is always there, so here it is an error, and
            // S3's own message says which.
            Some(bucket) => {
                let (url, headers) = bucket.request("nix-cache-info")?;
                self.http
                    .download(&url, &headers, &self.settings)
                    .map_err(|e| e.to_string())?
                    .data
            }
            None => self
                .get(&cache, "nix-cache-info")?
                .ok_or("it does not appear to be a binary cache (it has no nix-cache-info)")?,
        };
        for line in String::from_utf8_lossy(&info).lines() {
            let Some((name, value)) = line.split_once(':') else {
                continue;
            };
            match (name, value.trim()) {
                ("StoreDir", dir) if dir != self.store_dir.as_str() => {
                    return Err(format!(
                        "it is for Nix stores with prefix '{dir}', not '{}'",
                        self.store_dir.as_str()
                    ));
                }
                ("Priority", value) => priority = priority.or(value.parse().ok()),
                _ => {}
            }
        }
        cache.priority = priority.unwrap_or(DEFAULT_PRIORITY);
        Ok(cache)
    }

    /// The file `name` of `cache`, or the one at `name` if that is a URL,
    /// if it exists.
    fn get(&self, cache: &BinaryCache, name: &str) -> std::result::Result<Option<Vec<u8>>, String> {
        let (url, headers) = if name.contains("://") {
            (name.to_owned(), vec![])
        } else if let Some(bucket) = &cache.bucket {
            bucket.request(name)?
        } else {
            (format!("{}/{name}", cache.url), vec![])
        };
        self.http
            .download_if_exists(&url, &headers, &self.settings)
            .map(|found| found.map(|download| download.data))
            .map_err(|e| e.to_string())
    }

    /// `path` in the first cache that has it, acceptably signed.
    fn find(shared: &Arc<Shared>, path: &StorePath) -> Option<Substitute> {
        let shown = shared.store_dir.display(path);
        for cache in shared.caches.get().expect("invariant: opened first") {
            if cache.disabled.load(Ordering::Relaxed) {
                continue;
            }
            let name = format!("{}.narinfo", path.hash_part());
            let text = match shared.get(cache, &name) {
                Ok(Some(text)) => text,
                Ok(None) => continue,
                Err(e) => {
                    // Said once, not for each path of a closure.
                    if !cache.disabled.swap(true, Ordering::Relaxed) {
                        warn(&format!(
                            "not using the substituter '{}' any more: {e}",
                            cache.url
                        ));
                    }
                    continue;
                }
            };
            let info = match NarInfo::parse(
                &shared.store_dir,
                &String::from_utf8_lossy(&text),
                &format!("{}/{name}", cache.url),
                shared.settings.xp(),
            ) {
                Ok(info) => info,
                Err(e) => {
                    warn(&e.to_string());
                    continue;
                }
            };
            if info.path != *path {
                warn(&format!(
                    "asked '{}' for '{shown}' but got '{}'",
                    cache.url,
                    shared.store_dir.display(&info.path)
                ));
                continue;
            }
            if !cache.trusted && shared.require_sigs && !shared.is_trusted(&info) {
                warn(&format!(
                    "ignoring substitute for '{shown}' from '{}', as it's not signed by any of the keys in 'trusted-public-keys'",
                    cache.url
                ));
                continue;
            }
            let info = Arc::new(info);
            let nar = {
                let (shared, info, cache) = (shared.clone(), info.clone(), cache.clone());
                LazyNar::new(move || {
                    shared.download(&cache, &info).map_err(|e| {
                        format!(
                            "cannot read '{}' from '{}': {e}",
                            shared.store_dir.display(&info.path),
                            cache.url
                        )
                    })
                })
            };
            return Some(Substitute {
                info,
                nar: Arc::new(nar),
            });
        }
        None
    }

    /// `checkSignatures`: a good signature by a trusted key, or a content
    /// address, which [`Shared::download`] then checks.
    fn is_trusted(&self, info: &NarInfo) -> bool {
        info.is_content_addressed(&self.store_dir) || self.is_signed(info)
    }

    /// Whether a trusted key signed `info`.
    fn is_signed(&self, info: &NarInfo) -> bool {
        let fingerprint = info.fingerprint(&self.store_dir);
        info.sigs.iter().any(|sig| {
            let Some((name, sig)) = sig.split_once(':') else {
                return false;
            };
            let Some(sig) = brix_store::hash::base64::decode(sig) else {
                return false;
            };
            self.keys.iter().filter(|key| key.name == name).any(|key| {
                ring::signature::UnparsedPublicKey::new(key.algorithm, &key.key)
                    .verify(fingerprint.as_bytes(), &sig)
                    .is_ok()
            })
        })
    }

    /// The NAR of `info`, unpacked, if it is the one `info` describes.
    fn download(
        &self,
        cache: &BinaryCache,
        info: &NarInfo,
    ) -> std::result::Result<MemoryAccessor, String> {
        let data = self
            .get(cache, &info.url)?
            .ok_or_else(|| format!("file '{}' does not exist in the binary cache", info.url))?;
        let reader = decompress_method(&info.compression, data.as_slice())
            .ok_or_else(|| format!("unknown compression method '{}'", info.compression))?
            .map_err(|e| e.to_string())?;
        // One byte more than announced is enough to notice there is more.
        let mut reader = Hashing {
            reader: reader.take(info.nar_size.saturating_add(1)),
            hasher: Hasher::new(HashAlgo::Sha256),
        };
        let tree = brix_store::nar::parse(&mut reader).map_err(|e| e.to_string())?;
        std::io::copy(&mut reader, &mut std::io::sink()).map_err(|e| e.to_string())?;
        let (hash, size) = reader.hasher.finish();
        if (hash, size) != (info.nar_hash, info.nar_size) {
            return Err(format!(
                "hash mismatch: expected {} ({} bytes), got {} ({size} bytes)",
                info.nar_hash, info.nar_size, hash
            ));
        }
        self.check_content_address(cache, info, &tree)?;
        Ok(tree)
    }

    /// `LocalStore::addToStore`'s check of a content-addressed path: the
    /// address is what vouched for the path, so the contents must have
    /// it. (A signed path that claims an address is checked too.)
    fn check_content_address(
        &self,
        cache: &BinaryCache,
        info: &NarInfo,
        tree: &MemoryAccessor,
    ) -> std::result::Result<(), String> {
        let Some(ca) = &info.ca else {
            return Ok(());
        };
        let root = CanonPath::root();
        let algo = ca.hash.algo();
        let actual = match ca.method {
            ContentAddressMethod::Text => {
                Hash::of(algo, &tree.read_file(&root).map_err(|e| e.to_string())?)
            }
            method => {
                let method = method.ingestion_method();
                // The hash of a NAR that names its own path is taken with
                // the name blanked out, and Git's is of Git objects:
                // neither is computed here, so only a signature will do.
                if method == FileIngestionMethod::Git || info.references.contains(&info.path) {
                    return if cache.trusted || !self.require_sigs || self.is_signed(info) {
                        Ok(())
                    } else {
                        Err("its content address cannot be checked and it is not signed".into())
                    };
                }
                brix_store::nar::hash_path(tree, &root, method, algo, &mut |_| Ok(true))
                    .map_err(|e| e.to_string())?
                    .0
            }
        };
        if actual != ca.hash {
            return Err(format!(
                "content address mismatch: expected {}, got {actual}",
                ca.hash
            ));
        }
        Ok(())
    }
}

/// Hashes what is read through it.
struct Hashing<R> {
    reader: R,
    hasher: Hasher,
}

impl<R: Read> Read for Hashing<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.reader.read(buf)?;
        self.hasher.update(&buf[..n]);
        Ok(n)
    }
}
