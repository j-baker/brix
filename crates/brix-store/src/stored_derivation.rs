//! How the virtual store keeps derivations: as ATerm text, in compressed
//! blocks.
//!
//! An evaluation makes many thousands of derivations, writes each once and
//! seldom reads one again. As [`Derivation`]s, with a node or a string per
//! environment variable and input, they would be a large part of its
//! memory. Their texts resemble each other, and those made one after the
//! other most of all, so the store appends each text to an open block and
//! has the block compressed once it is full, by a thread of its own.
//!
//! What closure walks ask for (the inputs, and the names of the outputs)
//! stays beside the text, so that only a reader of the derivation itself
//! unpacks anything.

use std::collections::{BTreeSet, VecDeque};
use std::fmt;
use std::ops::Range;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{sync_channel, SyncSender, TrySendError};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};

use crate::derivation::Derivation;
use crate::experimental::XpSettings;
use crate::output_names::OutputNames;
use crate::store_path::{StoreDir, StorePath};

/// A block is full, and is compressed, once it holds this much text. On
/// the closure of a Rust workspace (mean text 24 KB) zstd level 1 makes
/// blocks of 64 KiB 4.7 times smaller, of 256 KiB 10.8 times and of 1 MiB
/// 17.9 times; reading one derivation unpacks its whole block, which at
/// this size takes well under a millisecond.
const BLOCK_SIZE: usize = 256 * 1024;

/// How many unpacked blocks are kept for the next reader, so that reading
/// a closure in dependency order, which is roughly the order it was made
/// in, does not unpack the same few blocks over and over. At most about
/// 2 MiB, as only a block ending in an unusually long text is larger than
/// [`BLOCK_SIZE`].
const UNPACKED_KEPT: usize = 8;

/// How many full blocks can wait for the thread that compresses them, about
/// 2 MiB. At 1.6 GB/s it seldom falls behind by more than one.
const MAX_WAITING: usize = 8;

/// A derivation in the virtual store. It is a handle: a clone shares the
/// stored text, and can be read after the store is released.
#[derive(Clone)]
pub struct StoredDerivation {
    path: StorePath,
    /// The input derivations, then the input sources, each in path order.
    /// 16 bytes per input, as the names are shared with the rest of the
    /// evaluation.
    inputs: Arc<[StorePath]>,
    input_drv_count: usize,
    output_names: OutputNames,
    block: Arc<Block>,
    /// Where in the block the text is.
    range: Range<usize>,
    /// The derivation itself, if parsing its text would not give it back
    /// (see [`Derivation::aterm_reads_back`]).
    unparseable: Option<Arc<Derivation>>,
}

impl StoredDerivation {
    /// The derivation, parsed from its text, for which its block may have
    /// to be unpacked. Call it without holding a lock others wait for; to
    /// read many, use [`StoredDerivation::read_all`].
    pub fn read(&self) -> Derivation {
        if let Some(drv) = &self.unparseable {
            return Derivation::clone(drv);
        }
        let block = self.block.text();
        parse_back(
            &self.block.shared.store_dir,
            &self.path,
            self.text_in(&block),
        )
    }

    /// The derivations `stored`, in the order given. They are read in the
    /// order they are stored in, so that each block is unpacked once.
    pub fn read_all(stored: &[StoredDerivation]) -> Vec<Derivation> {
        let mut order: Vec<usize> = (0..stored.len()).collect();
        order.sort_unstable_by_key(|&i| (stored[i].block.number, stored[i].range.start));
        let mut read: Vec<Option<Derivation>> = vec![None; stored.len()];
        for i in order {
            read[i] = Some(stored[i].read());
        }
        read.into_iter()
            .map(|drv| drv.expect("`order` has every index"))
            .collect()
    }

    /// The text of the `.drv` file ([`Derivation::to_aterm`]), which is
    /// what is stored: nothing is parsed or serialised.
    pub fn to_aterm(&self) -> Vec<u8> {
        self.text_in(&self.block.text()).to_vec()
    }

    fn text_in<'b>(&self, block: &'b [u8]) -> &'b [u8] {
        block.get(self.range.clone()).unwrap_or_else(|| {
            panic!(
                "internal error: derivation '{}' is at {:?} of a block of {} bytes",
                self.path,
                self.range,
                block.len()
            )
        })
    }

    /// The input derivations ([`Derivation::input_drvs`]), in path order.
    /// Reads nothing.
    pub fn input_drvs(&self) -> &[StorePath] {
        &self.inputs[..self.input_drv_count]
    }

    /// [`Derivation::input_srcs`], in path order. Reads nothing.
    pub fn input_srcs(&self) -> &[StorePath] {
        &self.inputs[self.input_drv_count..]
    }

    /// [`Derivation::references`]. Reads nothing.
    pub fn references(&self) -> BTreeSet<StorePath> {
        self.inputs.iter().cloned().collect()
    }

    /// [`Derivation::output_names`]. Reads nothing.
    pub fn output_names(&self) -> &OutputNames {
        &self.output_names
    }
}

impl fmt::Debug for StoredDerivation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "StoredDerivation({})", self.path)
    }
}

/// Parse a stored text. Every experimental feature is on: what the
/// derivation needed was checked when it was made.
fn parse_back(store_dir: &StoreDir, path: &StorePath, text: &[u8]) -> Derivation {
    path.derivation_name()
        .map_err(Into::into)
        .and_then(|name| Derivation::parse(store_dir, text, name, XpSettings::ALL))
        .unwrap_or_else(|e| {
            panic!("internal error: the stored text of derivation '{path}' does not parse: {e}")
        })
}

/// What the store keeps of a derivation, worked out before the store is
/// locked to add it.
pub(crate) struct NewDerivation {
    path: StorePath,
    inputs: Arc<[StorePath]>,
    input_drv_count: usize,
    output_names: OutputNames,
    text: Vec<u8>,
    unparseable: Option<Arc<Derivation>>,
}

impl NewDerivation {
    /// `text` is the ATerm text of `drv` and `path` its store path.
    pub(crate) fn new(
        store_dir: &StoreDir,
        drv: &Derivation,
        path: &StorePath,
        text: Vec<u8>,
    ) -> NewDerivation {
        let unparseable = if drv.aterm_reads_back(store_dir) {
            // Checked for every derivation a debug build makes, so for
            // those of all the tests.
            debug_assert_eq!(&parse_back(store_dir, path, &text), drv);
            None
        } else {
            Some(Arc::new(drv.clone()))
        };
        NewDerivation {
            path: path.clone(),
            inputs: drv
                .input_drvs
                .keys()
                .chain(&drv.input_srcs)
                .cloned()
                .collect(),
            input_drv_count: drv.input_drvs.len(),
            output_names: drv.output_names(),
            text,
            unparseable,
        }
    }
}

/// The blocks of one store.
pub(crate) struct DerivationBlocks {
    /// The block new texts go to. Never compressed, so an evaluation that
    /// does not fill one compresses nothing.
    open: Arc<Block>,
    compressor: Arc<Compressor>,
    derivations: u64,
    text_bytes: u64,
}

impl Drop for DerivationBlocks {
    fn drop(&mut self) {
        self.stop_compressing();
    }
}

impl DerivationBlocks {
    pub(crate) fn new(store_dir: StoreDir) -> DerivationBlocks {
        let shared = Arc::new(Shared {
            store_dir,
            unpacked: Mutex::default(),
            counters: Counters::default(),
            #[cfg(test)]
            before_packing: Mutex::default(),
        });
        DerivationBlocks {
            open: Arc::new(Block::new(0, shared)),
            compressor: Arc::default(),
            derivations: 0,
            text_bytes: 0,
        }
    }

    /// Store `new`: a copy of its text into the open block. If that fills
    /// the block, it is handed back to be compressed.
    pub(crate) fn add(&mut self, new: NewDerivation) -> (StoredDerivation, Option<FullBlock>) {
        let range = self.open.append(&new.text);
        self.derivations += 1;
        self.text_bytes += new.text.len() as u64;
        let is_full = range.end >= BLOCK_SIZE;
        let stored = StoredDerivation {
            path: new.path,
            inputs: new.inputs,
            input_drv_count: new.input_drv_count,
            output_names: new.output_names,
            block: Arc::clone(&self.open),
            range,
            unparseable: new.unparseable,
        };
        let full = is_full.then(|| {
            let next = Block::new(self.open.number + 1, Arc::clone(&self.open.shared));
            FullBlock {
                block: std::mem::replace(&mut self.open, Arc::new(next)),
                compressor: Arc::clone(&self.compressor),
            }
        });
        (stored, full)
    }

    /// See [`VirtualStore::stop_compressing`](crate::VirtualStore::stop_compressing).
    pub(crate) fn stop_compressing(&self) {
        self.compressor.stop();
    }

    pub(crate) fn stats(&self) -> DerivationStats {
        let counters = &self.open.shared.counters;
        let count = |counter: &AtomicU64| counter.load(Ordering::Relaxed);
        // First: see `Block::compress`.
        let compressed_blocks = counters.compressed_blocks.load(Ordering::Acquire);
        DerivationStats {
            derivations: self.derivations,
            text_bytes: self.text_bytes,
            full_blocks: self.open.number,
            compressed_blocks,
            compressed_text_bytes: count(&counters.compressed_text_bytes),
            compressed_bytes: count(&counters.compressed_bytes),
            blocks_unpacked: count(&counters.blocks_unpacked),
        }
    }
}

/// A block that takes no more text, to be compressed once the store is
/// unlocked. Until then, and if it is dropped instead, its derivations are
/// read from the text as it is.
#[must_use = "compress it once the store is unlocked"]
pub struct FullBlock {
    block: Arc<Block>,
    compressor: Arc<Compressor>,
}

impl FullBlock {
    /// Have the block compressed by the store's thread for that, or do it here
    /// if too many are waiting for that thread already. Readers are not kept
    /// waiting: they use the text until the compressed form replaces it. Does
    /// nothing without the `compress` feature.
    pub fn compress(self) {
        if cfg!(feature = "compress") {
            if let Some(block) = self.compressor.hand_over(self.block) {
                block.compress();
            }
        }
    }
}

/// Compresses the full blocks of one store on a thread that starts with the
/// first of them.
#[derive(Default)]
struct Compressor {
    helper: Mutex<Helper>,
    /// Tells the thread to leave the blocks that are still waiting.
    stop: Arc<AtomicBool>,
}

#[derive(Default)]
enum Helper {
    #[default]
    NotStarted,
    Running {
        waiting: SyncSender<Arc<Block>>,
        thread: JoinHandle<()>,
    },
    /// It could not be started, was stopped or has panicked. Whoever fills a
    /// block compresses it.
    Gone,
}

impl Compressor {
    /// Gives the block back if the caller has to compress it.
    fn hand_over(&self, block: Arc<Block>) -> Option<Arc<Block>> {
        let mut helper = self.helper.lock().expect(HELPER_POISONED);
        if matches!(*helper, Helper::NotStarted) {
            *helper = self.start();
        }
        let Helper::Running { waiting, .. } = &*helper else {
            return Some(block);
        };
        match waiting.try_send(block) {
            Ok(()) => None,
            Err(TrySendError::Full(block)) => Some(block),
            // It only hangs up before it is told to if it panics.
            Err(TrySendError::Disconnected(block)) => {
                let panicked = std::mem::replace(&mut *helper, Helper::Gone);
                drop(helper);
                panicked.join();
                Some(block)
            }
        }
    }

    // Not reached on a target without threads: those have no `compress` feature.
    #[allow(clippy::disallowed_methods)]
    fn start(&self) -> Helper {
        let (waiting, blocks) = sync_channel::<Arc<Block>>(MAX_WAITING);
        let stop = Arc::clone(&self.stop);
        let thread = thread::Builder::new()
            .name("brix-compress".into())
            .spawn(move || {
                for block in blocks {
                    if stop.load(Ordering::Relaxed) {
                        break;
                    }
                    block.compress();
                }
            });
        match thread {
            Ok(thread) => Helper::Running { waiting, thread },
            Err(_) => Helper::Gone,
        }
    }

    /// Returns once the thread has ended, after the block it is working on.
    fn stop(&self) {
        self.stop.store(true, Ordering::Relaxed);
        let mut helper = self.helper.lock().expect(HELPER_POISONED);
        let running = std::mem::replace(&mut *helper, Helper::Gone);
        drop(helper);
        running.join();
    }
}

impl Helper {
    /// Waits for the thread to end. If it panicked, so does this, unless the
    /// current thread is panicking already.
    fn join(self) {
        if let Helper::Running { waiting, thread } = self {
            drop(waiting);
            if let Err(panic) = thread.join() {
                if !thread::panicking() {
                    std::panic::resume_unwind(panic);
                }
            }
        }
    }
}

const HELPER_POISONED: &str = "a thread panicked while it handed over a block of derivations";

/// The texts of derivations added one after the other.
struct Block {
    /// The blocks of a store in the order they were filled.
    number: u64,
    /// Locked only to look at or replace the contents, never while text
    /// is compressed, unpacked or parsed.
    contents: Mutex<Contents>,
    shared: Arc<Shared>,
}

enum Contents {
    Text(Arc<Vec<u8>>),
    Packed { packed: Arc<[u8]>, text_len: usize },
}

const POISONED: &str = "a thread panicked while it held a block of derivations";

impl Block {
    fn new(number: u64, shared: Arc<Shared>) -> Block {
        Block {
            number,
            contents: Mutex::new(Contents::Text(Arc::default())),
            shared,
        }
    }

    /// Append `text`; where it is now.
    fn append(&self, text: &[u8]) -> Range<usize> {
        match &mut *self.contents.lock().expect(POISONED) {
            Contents::Text(block) => {
                // Copies the block first if a reader holds it right now.
                let block = Arc::make_mut(block);
                let start = block.len();
                block.extend_from_slice(text);
                start..block.len()
            }
            Contents::Packed { .. } => unreachable!("only a full block is compressed"),
        }
    }

    /// Replaces the text with its compressed form, if there is a compressor.
    fn compress(&self) {
        let text = self.text();
        #[cfg(test)]
        self.shared.before_packing(self.number);
        let Some(packed) = codec::pack(&text) else {
            return;
        };
        // Copied to its exact size: the compressor's buffer has room for
        // text that does not compress at all.
        let packed: Arc<[u8]> = packed.into();
        let packed_len = packed.len() as u64;
        *self.contents.lock().expect(POISONED) = Contents::Packed {
            packed,
            text_len: text.len(),
        };
        let counters = &self.shared.counters;
        counters
            .compressed_text_bytes
            .fetch_add(text.len() as u64, Ordering::Relaxed);
        counters
            .compressed_bytes
            .fetch_add(packed_len, Ordering::Relaxed);
        // Last: whoever sees this block counted sees its bytes counted too.
        counters.compressed_blocks.fetch_add(1, Ordering::Release);
    }

    /// The whole block's text, unpacked if need be.
    fn text(&self) -> Arc<Vec<u8>> {
        let (packed, text_len) = match &*self.contents.lock().expect(POISONED) {
            Contents::Text(text) => return Arc::clone(text),
            Contents::Packed { packed, text_len } => (Arc::clone(packed), *text_len),
        };
        if let Some(text) = self.shared.recently_unpacked(self.number) {
            return text;
        }
        let text = codec::unpack(&packed, text_len).unwrap_or_else(|e| {
            panic!(
                "internal error: block {} of the stored derivations cannot be unpacked: {e}",
                self.number
            )
        });
        assert_eq!(
            text.len(),
            text_len,
            "internal error: block {} of the stored derivations unpacked to the wrong length",
            self.number
        );
        let text = Arc::new(text);
        self.shared.keep_unpacked(self.number, &text);
        text
    }
}

/// What the blocks of a store have in common.
struct Shared {
    /// The store directory the texts name paths in.
    store_dir: StoreDir,
    /// The blocks unpacked last, by number, the latest used at the back.
    unpacked: Mutex<VecDeque<(u64, Arc<Vec<u8>>)>>,
    counters: Counters,
    /// Called with the number of each block that is about to be compressed.
    #[cfg(test)]
    before_packing: Mutex<Option<tests::Hook>>,
}

#[derive(Default)]
struct Counters {
    compressed_blocks: AtomicU64,
    compressed_text_bytes: AtomicU64,
    compressed_bytes: AtomicU64,
    blocks_unpacked: AtomicU64,
}

impl Shared {
    #[cfg(test)]
    fn before_packing(&self, number: u64) {
        let hook = self.before_packing.lock().unwrap().clone();
        if let Some(hook) = hook {
            hook(number);
        }
    }

    fn recently_unpacked(&self, number: u64) -> Option<Arc<Vec<u8>>> {
        let mut unpacked = self.unpacked.lock().expect(POISONED);
        let at = unpacked.iter().position(|(n, _)| *n == number)?;
        let entry = unpacked.remove(at)?;
        let text = Arc::clone(&entry.1);
        unpacked.push_back(entry);
        Some(text)
    }

    fn keep_unpacked(&self, number: u64, text: &Arc<Vec<u8>>) {
        self.counters
            .blocks_unpacked
            .fetch_add(1, Ordering::Relaxed);
        let mut unpacked = self.unpacked.lock().expect(POISONED);
        // Another thread may have unpacked the same block meanwhile.
        if unpacked.iter().any(|(n, _)| *n == number) {
            return;
        }
        if unpacked.len() == UNPACKED_KEPT {
            unpacked.pop_front();
        }
        unpacked.push_back((number, Arc::clone(text)));
    }
}

/// What a store's derivations take, as `BRIX_TIMINGS` reports it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DerivationStats {
    pub derivations: u64,
    /// The length of all their ATerm texts.
    pub text_bytes: u64,
    /// Blocks that take no more text. Those that are not compressed are waiting
    /// for it, unless the store was built without compression.
    pub full_blocks: u64,
    pub compressed_blocks: u64,
    /// The part of `text_bytes` that is in compressed blocks.
    pub compressed_text_bytes: u64,
    /// What the compressed blocks take.
    pub compressed_bytes: u64,
    /// How often a block was unpacked to read from it.
    pub blocks_unpacked: u64,
}

impl fmt::Display for DerivationStats {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "derivations: {} stored, {} bytes of text, of which {} bytes compressed to {} bytes in {} blocks and {} bytes uncompressed in {} full blocks and the open one; {} blocks unpacked",
            self.derivations,
            self.text_bytes,
            self.compressed_text_bytes,
            self.compressed_bytes,
            self.compressed_blocks,
            self.text_bytes.saturating_sub(self.compressed_text_bytes),
            self.full_blocks.saturating_sub(self.compressed_blocks),
            self.blocks_unpacked,
        )
    }
}

#[cfg(feature = "compress")]
mod codec {
    use std::io;

    /// The cheapest of zstd's usual levels: 1.6 GB/s on derivations.
    const ZSTD_LEVEL: i32 = 1;

    pub fn pack(text: &[u8]) -> Option<Vec<u8>> {
        let packed = zstd::bulk::compress(text, ZSTD_LEVEL).unwrap_or_else(|e| {
            panic!("internal error: a block of derivations cannot be compressed: {e}")
        });
        Some(packed)
    }

    pub fn unpack(packed: &[u8], text_len: usize) -> io::Result<Vec<u8>> {
        zstd::bulk::decompress(packed, text_len)
    }
}

/// zstd is C, which not every target brix-store builds for has a compiler
/// for (wasm): there, blocks stay as they are.
#[cfg(not(feature = "compress"))]
mod codec {
    use std::io;

    pub fn pack(_text: &[u8]) -> Option<Vec<u8>> {
        None
    }

    pub fn unpack(_packed: &[u8], _text_len: usize) -> io::Result<Vec<u8>> {
        Err(io::Error::other("brix-store is built without `compress`"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::content_address::{ContentAddress, ContentAddressMethod};
    use crate::derivation::DerivationOutput;
    use crate::experimental::Xp;
    use crate::hash::{Hash, HashAlgo};
    use crate::virtual_store::{HashedDerivation, StoreObject, VirtualStore};
    use bstr::BString;
    use std::sync::RwLock;
    use std::time::{Duration, Instant};

    const COMPRESSES: bool = cfg!(feature = "compress");

    pub(super) type Hook = Arc<dyn Fn(u64) + Send + Sync>;

    /// Waits until the full blocks are compressed.
    fn finish_compressing(stats: impl Fn() -> DerivationStats) {
        let deadline = Instant::now() + Duration::from_secs(60);
        while COMPRESSES && stats().compressed_blocks < stats().full_blocks {
            assert!(Instant::now() < deadline, "{}", stats());
            thread::sleep(Duration::from_millis(1));
        }
    }

    fn path(digit: char, name: &str) -> StorePath {
        StorePath::new(format!("{}-{name}", digit.to_string().repeat(32))).unwrap()
    }

    fn plain(name: &str) -> Derivation {
        let mut drv = Derivation {
            name: name.into(),
            platform: "x86_64-linux".into(),
            builder: "/bin/sh".into(),
            ..Default::default()
        };
        drv.env.insert("name".into(), name.into());
        drv.env.insert("out".into(), "".into());
        drv.outputs.insert("out".into(), DerivationOutput::Deferred);
        drv
    }

    fn with_outputs(
        name: &str,
        outputs: impl IntoIterator<Item = (BString, DerivationOutput)>,
    ) -> Derivation {
        Derivation {
            outputs: outputs.into_iter().collect(),
            ..plain(name)
        }
    }

    /// Every byte but those an ATerm string cannot hold unescaped.
    fn unescaped_bytes() -> BString {
        (0..=255u8).filter(|b| !b"\"\\".contains(b)).collect()
    }

    /// Every kind of derivation the store may be given, whose texts parse
    /// back.
    fn every_kind() -> Vec<Derivation> {
        use ContentAddressMethod::{Flat, Git, NixArchive, Text};
        let methods = [Flat, NixArchive, Git, Text];
        let algos = [
            HashAlgo::Md5,
            HashAlgo::Sha1,
            HashAlgo::Sha256,
            HashAlgo::Sha512,
            HashAlgo::Blake3,
        ];
        let every_byte: BString = (0..=255u8).collect();
        let mut drvs = vec![plain("deferred")];

        drvs.push(with_outputs(
            "input-addressed",
            ["dev", "doc", "out"].map(|o| {
                let out = path('1', &format!("input-addressed-{o}"));
                (o.into(), DerivationOutput::InputAddressed(out))
            }),
        ));
        for (i, method) in methods.into_iter().enumerate() {
            for hash_algo in algos {
                let name = format!("{i}-{}", hash_algo.name());
                // Git hashes name a tree or blob by SHA-1 or SHA-256 only,
                // and a text's hash is SHA-256.
                let has_fixed_path = match method {
                    Git => matches!(hash_algo, HashAlgo::Sha1 | HashAlgo::Sha256),
                    Text => hash_algo == HashAlgo::Sha256,
                    _ => true,
                };
                if has_fixed_path {
                    let ca = ContentAddress {
                        method,
                        hash: Hash::of(hash_algo, b"contents"),
                    };
                    drvs.push(with_outputs(
                        &format!("fixed-{name}"),
                        [("out".into(), DerivationOutput::CAFixed(ca))],
                    ));
                }
                let floating = DerivationOutput::CAFloating { method, hash_algo };
                let impure = DerivationOutput::Impure { method, hash_algo };
                for (kind, output) in [("floating", floating), ("impure", impure)] {
                    drvs.push(with_outputs(
                        &format!("{kind}-{name}"),
                        [
                            ("out".into(), output.clone()),
                            (b"caf\xe9".into(), output.clone()),
                            (unescaped_bytes(), output),
                        ],
                    ));
                }
            }
        }
        // No output at all, which nothing evaluation makes has.
        drvs.push(with_outputs("no-outputs", []));

        // Inputs: none of an input's outputs used, one, several, with any
        // bytes; a source that is also an input derivation.
        let mut inputs = plain("inputs");
        for (digit, names) in [
            ('2', vec![]),
            ('3', vec!["out".into()]),
            ('4', vec!["dev".into(), "out".into(), b"\xff\n".into()]),
            ('5', vec![unescaped_bytes()]),
        ] {
            inputs
                .input_drvs
                .insert(path(digit, "dep.drv"), OutputNames::from_iter(names));
        }
        inputs.input_srcs.insert(path('3', "dep.drv"));
        inputs.input_srcs.insert(path('0', "src"));
        drvs.push(inputs);

        let mut bytes = plain("bytes");
        bytes.platform = unescaped_bytes();
        bytes.builder = every_byte.clone();
        bytes.args = vec![
            "".into(),
            every_byte.clone(),
            b"\\n".into(),
            b"\xff\"])".into(),
        ];
        bytes.env.insert("".into(), "".into());
        bytes.env.insert(every_byte.clone(), every_byte);
        bytes.env.insert("\",\"".into(), "\\\\\"),(\"".into());
        drvs.push(bytes);

        let mut structured = plain("structured");
        structured.env.clear();
        structured.env.insert(
            crate::derivation::STRUCTURED_ATTRS_ENV.into(),
            r#"{"a":[1,"\n\"é\\"],"outputs":["out"]}"#.into(),
        );
        drvs.push(structured);

        let mut empty = with_outputs("empty", []);
        empty.platform = "".into();
        empty.builder = "".into();
        empty.env.clear();
        drvs.push(empty);
        drvs
    }

    /// Derivations whose texts parse as something else, or not at all:
    /// Nix prints these strings without escaping them.
    fn ambiguous() -> Vec<Derivation> {
        let mut drvs = Vec::new();
        for (i, bytes) in ["a\"b", "a\\b", "\\", "\"", "a\\nb"].iter().enumerate() {
            let mut platform = plain(&format!("platform-{i}"));
            platform.platform = (*bytes).into();
            drvs.push(platform);
            let floating = DerivationOutput::CAFloating {
                method: ContentAddressMethod::NixArchive,
                hash_algo: HashAlgo::Sha256,
            };
            drvs.push(with_outputs(
                &format!("output-{i}"),
                [((*bytes).into(), floating)],
            ));
            let mut input = plain(&format!("input-{i}"));
            input
                .input_drvs
                .insert(path('6', "dep.drv"), OutputNames::from_iter([*bytes]));
            drvs.push(input);
        }
        drvs
    }

    fn add(
        blocks: &mut DerivationBlocks,
        store_dir: &StoreDir,
        drv: &Derivation,
    ) -> (StoredDerivation, Option<FullBlock>) {
        let text = drv.to_aterm(store_dir).unwrap();
        let path = drv.store_path(store_dir).unwrap();
        blocks.add(NewDerivation::new(store_dir, drv, &path, text))
    }

    /// Fill the open block, so that what is in it is compressed.
    fn fill_block(blocks: &mut DerivationBlocks, store_dir: &StoreDir) {
        let mut filler = plain("filler");
        filler
            .env
            .insert("filler".into(), vec![b'x'; BLOCK_SIZE].into());
        let (_, full) = add(blocks, store_dir, &filler);
        full.expect("the block is full").compress();
        finish_compressing(|| blocks.stats());
    }

    fn assert_stored(stored: &StoredDerivation, drv: &Derivation, store_dir: &StoreDir) {
        assert_eq!(stored.read(), *drv);
        assert_eq!(stored.to_aterm(), drv.to_aterm(store_dir).unwrap());
        assert!(stored.input_drvs().iter().eq(drv.input_drvs.keys()));
        assert!(stored.input_srcs().iter().eq(&drv.input_srcs));
        assert_eq!(stored.references(), drv.references());
        assert_eq!(*stored.output_names(), drv.output_names());
    }

    #[test]
    fn every_kind_of_derivation_round_trips() {
        for dir in ["/nix/store", "/", "/tmp/caf\u{e9} (x)/store"] {
            let store_dir = StoreDir::new(dir);
            let mut blocks = DerivationBlocks::new(store_dir.clone());
            let drvs: Vec<_> = every_kind().into_iter().chain(ambiguous()).collect();
            let ambiguous_from = every_kind().len();
            let stored: Vec<_> = drvs
                .iter()
                .map(|drv| add(&mut blocks, &store_dir, drv).0)
                .collect();
            for (i, stored) in stored.iter().enumerate() {
                // Only what ATerm loses is kept whole.
                assert_eq!(stored.unparseable.is_some(), i >= ambiguous_from);
            }
            let check = || {
                for (stored, drv) in stored.iter().zip(&drvs) {
                    assert_stored(stored, drv, &store_dir);
                }
                assert_eq!(StoredDerivation::read_all(&stored), drvs);
            };
            // From the open block, then from the compressed one.
            check();
            assert_eq!(blocks.stats().compressed_blocks, 0);
            fill_block(&mut blocks, &store_dir);
            check();
            assert_eq!(blocks.stats().compressed_blocks, u64::from(COMPRESSES));
        }
    }

    /// Why [`StoredDerivation::unparseable`] exists.
    #[test]
    fn ambiguous_texts_do_not_parse_back() {
        let store_dir = StoreDir::default();
        for drv in ambiguous() {
            let text = drv.to_aterm(&store_dir).unwrap();
            let parsed = Derivation::parse(&store_dir, &text, &drv.name, XpSettings::ALL);
            assert_ne!(parsed.as_ref(), Ok(&drv), "{}", bstr::BStr::new(&text));
        }
        // The store directory is printed as it is, too.
        let quoted = StoreDir::new("/tmp/a\"b\\c/store");
        let mut drv = plain("x");
        drv.input_srcs.insert(path('0', "src"));
        let (stored, _) = add(&mut DerivationBlocks::new(quoted.clone()), &quoted, &drv);
        assert!(stored.unparseable.is_some());
        assert_stored(&stored, &drv, &quoted);
    }

    /// A derivation of about 20 KB that refers to `inputs`.
    fn sizeable(i: usize, inputs: &[StorePath]) -> Derivation {
        let mut drv = plain(&format!("drv-{i}"));
        let text: String = (0..3000).map(|n| format!("{} ", n * (i + 1))).collect();
        drv.env.insert("script".into(), text.into());
        for input in inputs {
            drv.input_drvs
                .insert(input.clone(), OutputNames::from_iter(["out"]));
        }
        drv
    }

    /// A store with a chain of `count` sizeable derivations, and their
    /// paths in the order they were added.
    fn chain(count: usize) -> (VirtualStore, Vec<StorePath>) {
        let mut store = VirtualStore::default();
        let mut paths: Vec<StorePath> = Vec::new();
        for i in 0..count {
            let drv = sizeable(i, &paths[i.saturating_sub(1)..i]);
            paths.push(store.fill_in_and_add_derivation(drv).unwrap());
        }
        finish_compressing(|| store.derivation_stats());
        (store, paths)
    }

    #[test]
    fn blocks_are_compressed_when_full_and_unpacked_for_readers_only() {
        let (store, paths) = chain(200);
        let stats = store.derivation_stats();
        assert_eq!(stats.derivations, 200);
        assert_eq!(stats.blocks_unpacked, 0);
        let stored: Vec<StoredDerivation> = paths
            .iter()
            .map(|p| store.derivation(p).unwrap().clone())
            .collect();
        let blocks = stored.last().unwrap().block.number;
        assert!(blocks as usize > UNPACKED_KEPT, "{blocks} blocks");
        if COMPRESSES {
            assert_eq!(stats.compressed_blocks, blocks);
            assert!(stats.compressed_bytes < stats.compressed_text_bytes);
            // All but the open block's text.
            let open = stored
                .iter()
                .filter(|d| d.block.number == blocks)
                .map(|d| d.range.len() as u64)
                .sum::<u64>();
            assert_eq!(stats.compressed_text_bytes + open, stats.text_bytes);
        } else {
            assert_eq!(stats.compressed_blocks, 0);
        }

        // Walking the references reads nothing.
        let mut todo = vec![paths.last().unwrap().clone()];
        let mut walked = Vec::new();
        while let Some(p) = todo.pop() {
            let drv = store.derivation(&p).unwrap();
            todo.extend(drv.input_drvs().iter().cloned());
            assert_eq!(drv.references().len(), drv.input_drvs().len());
            assert_eq!(*drv.output_names(), OutputNames::from_iter(["out"]));
            walked.push(p);
        }
        walked.reverse();
        assert_eq!(walked, paths);
        assert_eq!(store.derivation_stats().blocks_unpacked, 0);

        // Reading all, here in path order, unpacks each block once and
        // keeps only so many.
        let in_path_order: Vec<StoredDerivation> = store
            .iter()
            .map(|(_, object)| match object {
                StoreObject::Derivation(stored) => stored.clone(),
                other => panic!("{other:?}"),
            })
            .collect();
        let read = StoredDerivation::read_all(&in_path_order);
        for (drv, (path, _)) in read.iter().zip(store.iter()) {
            assert_eq!(drv.store_path(store.store_dir()).unwrap(), *path);
        }
        let unpacked = || store.derivation_stats().blocks_unpacked;
        let kept = || stored[0].block.shared.unpacked.lock().unwrap().len();
        if COMPRESSES {
            assert_eq!(unpacked(), blocks);
            assert_eq!(kept(), UNPACKED_KEPT);
            // The last ones are still there; the first is not.
            let in_last_full = stored.iter().rfind(|d| d.block.number < blocks).unwrap();
            in_last_full.read();
            assert_eq!(unpacked(), blocks);
            stored[0].read();
            assert_eq!(unpacked(), blocks + 1);
            assert_eq!(kept(), UNPACKED_KEPT);
        } else {
            assert_eq!((unpacked(), kept()), (0, 0));
        }
    }

    /// A full block that is not compressed yet, or never, is read as it
    /// is, and the handles taken before see the compressed one after.
    #[test]
    fn full_blocks_are_readable_before_they_are_compressed() {
        let store_dir = StoreDir::default();
        let mut blocks = DerivationBlocks::new(store_dir.clone());
        let mut big = plain("big");
        big.env
            .insert("big".into(), vec![b'x'; 3 * BLOCK_SIZE].into());
        let (stored, full) = add(&mut blocks, &store_dir, &big);
        let full = full.expect("one text fills the block");
        assert_stored(&stored, &big, &store_dir);
        // The next one opens another block meanwhile.
        let (next, none) = add(&mut blocks, &store_dir, &plain("next"));
        assert!(none.is_none());
        assert_eq!((stored.block.number, next.block.number), (0, 1));
        full.compress();
        finish_compressing(|| blocks.stats());
        assert_eq!(blocks.stats().compressed_blocks, u64::from(COMPRESSES));
        assert_stored(&stored, &big, &store_dir);
        assert_stored(&next, &plain("next"), &store_dir);
    }

    /// Blocks of one derivation each, and a helper that stops before it
    /// compresses one until it is allowed to.
    #[cfg(feature = "compress")]
    struct Paused {
        /// Dropped before `blocks`, which waits for the helper: a test that fails
        /// must not leave it paused.
        go_on: std::sync::mpsc::Sender<()>,
        blocks: DerivationBlocks,
        store_dir: StoreDir,
        stored: Vec<(StoredDerivation, Derivation)>,
        /// The numbers of the blocks that the helper has reached.
        reached: std::sync::mpsc::Receiver<u64>,
    }

    #[cfg(feature = "compress")]
    impl Paused {
        fn new() -> Paused {
            let store_dir = StoreDir::default();
            let blocks = DerivationBlocks::new(store_dir.clone());
            let (reaches, reached) = std::sync::mpsc::channel();
            let (go_on, goes_on) = std::sync::mpsc::channel();
            let goes_on = Mutex::new(goes_on);
            let filler = thread::current().id();
            let hook: Hook = Arc::new(move |number| {
                if thread::current().id() != filler {
                    reaches.send(number).unwrap();
                    // An error says that nobody will stop it any more.
                    let _ = goes_on.lock().unwrap().recv();
                }
            });
            *blocks.open.shared.before_packing.lock().unwrap() = Some(hook);
            Paused {
                blocks,
                store_dir,
                stored: Vec::new(),
                reached,
                go_on,
            }
        }

        fn fill_block(&mut self) {
            let mut drv = plain(&format!("full-{}", self.stored.len()));
            drv.env
                .insert("filler".into(), vec![b'x'; BLOCK_SIZE].into());
            let (stored, full) = add(&mut self.blocks, &self.store_dir, &drv);
            self.stored.push((stored, drv));
            full.expect("one text fills the block").compress();
        }

        fn is_compressed(&self, index: usize) -> bool {
            let contents = self.stored[index].0.block.contents.lock().unwrap();
            matches!(*contents, Contents::Packed { .. })
        }

        fn assert_readable(&self) {
            for (stored, drv) in &self.stored {
                assert_stored(stored, drv, &self.store_dir);
            }
        }
    }

    #[cfg(feature = "compress")]
    #[test]
    fn blocks_are_readable_while_they_wait_and_while_they_are_compressed() {
        let mut paused = Paused::new();
        add(&mut paused.blocks, &paused.store_dir, &plain("small"));
        let started = |blocks: &DerivationBlocks| {
            !matches!(
                *blocks.compressor.helper.lock().unwrap(),
                Helper::NotStarted
            )
        };
        assert!(!started(&paused.blocks), "no block is full yet");
        paused.fill_block();
        assert!(started(&paused.blocks));
        paused.fill_block();
        assert_eq!(paused.reached.recv(), Ok(0));
        // It is at work on the first, and the second is waiting.
        paused.assert_readable();
        let stats = paused.blocks.stats();
        assert_eq!((stats.full_blocks, stats.compressed_blocks), (2, 0));
        assert_eq!(stats.blocks_unpacked, 0);
        let line = stats.to_string();
        let uncompressed = format!("{} bytes uncompressed in 2 full blocks", stats.text_bytes);
        assert!(line.contains(&uncompressed), "{line}");

        paused.go_on.send(()).unwrap();
        assert_eq!(paused.reached.recv(), Ok(1));
        assert!(paused.is_compressed(0) && !paused.is_compressed(1));
        paused.assert_readable();
        paused.go_on.send(()).unwrap();
        finish_compressing(|| paused.blocks.stats());
        assert!(paused.is_compressed(1));
        paused.assert_readable();
    }

    #[cfg(feature = "compress")]
    #[test]
    fn whoever_fills_a_block_compresses_it_when_too_many_are_waiting() {
        let mut paused = Paused::new();
        paused.fill_block();
        assert_eq!(paused.reached.recv(), Ok(0));
        for _ in 0..MAX_WAITING {
            paused.fill_block();
        }
        assert_eq!(paused.blocks.stats().compressed_blocks, 0);
        for more in 1..=3 {
            paused.fill_block();
            assert_eq!(paused.blocks.stats().compressed_blocks, more);
            assert!(paused.is_compressed(paused.stored.len() - 1));
        }
        paused.assert_readable();
        for _ in 0..=MAX_WAITING {
            paused.go_on.send(()).unwrap();
        }
        finish_compressing(|| paused.blocks.stats());
        paused.assert_readable();
    }

    #[cfg(feature = "compress")]
    #[test]
    fn a_dropped_store_leaves_the_blocks_that_are_waiting() {
        let mut paused = Paused::new();
        for _ in 0..4 {
            paused.fill_block();
        }
        assert_eq!(paused.reached.recv(), Ok(0));
        let stop = Arc::clone(&paused.blocks.compressor.stop);
        let other = DerivationBlocks::new(paused.store_dir.clone());
        let blocks = std::mem::replace(&mut paused.blocks, other);
        thread::scope(|scope| {
            scope.spawn(move || drop(blocks));
            while !stop.load(Ordering::Relaxed) {
                thread::yield_now();
            }
            paused.go_on.send(()).unwrap();
        });
        // The thread is gone, and so is its share of this.
        assert_eq!(Arc::strong_count(&stop), 1);
        assert!(paused.reached.try_recv().is_err(), "it went on");
        assert!(paused.is_compressed(0));
        assert!((1..4).all(|index| !paused.is_compressed(index)));
        paused.assert_readable();
    }

    /// Also when the store is dropped between filling a block and compressing it.
    #[cfg(feature = "compress")]
    #[test]
    fn no_thread_outlives_its_store() {
        let store_dir = StoreDir::default();
        let mut drv = plain("full");
        drv.env
            .insert("filler".into(), vec![b'x'; BLOCK_SIZE].into());
        for round in 0..300 {
            let mut blocks = DerivationBlocks::new(store_dir.clone());
            let mut last = None;
            for _ in 0..round % 4 {
                let (stored, full) = add(&mut blocks, &store_dir, &drv);
                full.expect("one text fills the block").compress();
                last = Some(stored);
            }
            let (late, full) = add(&mut blocks, &store_dir, &drv);
            let stop = Arc::clone(&blocks.compressor.stop);
            drop(blocks);
            assert_eq!(Arc::strong_count(&stop), 2, "`full` has the other");
            full.expect("one text fills the block").compress();
            assert_eq!(Arc::strong_count(&stop), 1);
            assert!(matches!(
                *late.block.contents.lock().unwrap(),
                Contents::Packed { .. }
            ));
            for stored in last.iter().chain([&late]) {
                assert_stored(stored, &drv, &store_dir);
            }
        }
    }

    #[cfg(feature = "compress")]
    #[test]
    fn a_panic_while_compressing_reaches_the_store_but_not_its_readers() {
        let broken = || {
            let mut paused = Paused::new();
            let hook: Hook = Arc::new(|number| assert_ne!(number, 0, "block {number} is bad"));
            *paused.blocks.open.shared.before_packing.lock().unwrap() = Some(hook);
            paused.fill_block();
            let helper = paused.blocks.compressor.helper.lock().unwrap();
            let Helper::Running { thread, .. } = &*helper else {
                panic!("it was started");
            };
            while !thread.is_finished() {
                thread::yield_now();
            }
            drop(helper);
            paused
        };
        // The next to fill a block hears of it.
        let mut paused = broken();
        let message = panic_message(std::panic::AssertUnwindSafe(|| paused.fill_block()));
        assert!(message.contains("block 0 is bad"), "{message}");
        paused.assert_readable();
        // From then on there is no helper.
        paused.fill_block();
        assert!(paused.is_compressed(2));
        paused.assert_readable();

        // If there is no next one, whoever drops the store.
        let mut paused = broken();
        let other = DerivationBlocks::new(paused.store_dir.clone());
        let blocks = std::mem::replace(&mut paused.blocks, other);
        let message = panic_message(std::panic::AssertUnwindSafe(|| drop(blocks)));
        assert!(message.contains("block 0 is bad"), "{message}");
        paused.assert_readable();
    }

    #[test]
    fn the_first_derivation_at_a_path_stays() {
        let mut store = VirtualStore::default();
        let drv = plain("x");
        let path = store.add_derivation(drv.clone()).unwrap();
        let (stats, hash) = (store.derivation_stats(), store.drv_hash(&path).cloned());
        assert_eq!(store.add_derivation(drv).unwrap(), path);
        assert_eq!(store.derivation_stats(), stats);
        assert_eq!(store.drv_hash(&path).cloned(), hash);
        assert_eq!(store.len(), 1);

        // Two derivations with one text: outputs `dev` and `out`, and a
        // single output whose name spells the text of both.
        let deferred = |names: &[&str]| {
            let outputs = names
                .iter()
                .map(|n| ((*n).into(), DerivationOutput::Deferred));
            with_outputs("twins", outputs)
        };
        let two = deferred(&["dev", "out"]);
        let one = deferred(&["dev\",\"\",\"\",\"\"),(\"out"]);
        for (first, second) in [(&two, &one), (&one, &two)] {
            let mut store = VirtualStore::default();
            let path = store.add_derivation(first.clone()).unwrap();
            assert_eq!(store.add_derivation(second.clone()).unwrap(), path);
            assert_eq!(store.derivation(&path).unwrap().read(), *first);
        }

        // A text object that is the derivation's `.drv` file stays too.
        let mut store = VirtualStore::default();
        let drv = plain("x");
        let text = drv.to_aterm(store.store_dir()).unwrap();
        let path = store.add_text("x.drv", &text, drv.references()).unwrap();
        assert_eq!(store.add_derivation(drv).unwrap(), path);
        assert!(matches!(store.get(&path), Some(StoreObject::Text { .. })));
        assert_eq!(store.derivation_stats().derivations, 0);
    }

    /// The store's features decide what may be added, not what can be
    /// read back.
    #[test]
    fn reading_back_needs_no_experimental_feature() {
        let mut store = VirtualStore::new(StoreDir::default(), XpSettings::NONE);
        let drv = with_outputs(
            "floating",
            [(
                "out".into(),
                DerivationOutput::CAFloating {
                    method: ContentAddressMethod::NixArchive,
                    hash_algo: HashAlgo::Sha256,
                },
            )],
        );
        let path = store.add_derivation(drv.clone()).unwrap();
        assert!(!store.xp().is_enabled(Xp::CaDerivations));
        assert_eq!(store.derivation(&path).unwrap().read(), drv);
    }

    /// As the parallel evaluator uses the store: looked up and added to
    /// under a lock, hashed, compressed and read outside it.
    #[test]
    fn threads_add_and_read_at_the_same_time() {
        const THREADS: usize = 8;
        const COUNT: usize = 160;
        let (serial, paths) = chain(COUNT);
        let store = RwLock::new(VirtualStore::default());
        std::thread::scope(|scope| {
            for thread in 0..THREADS {
                let (store, paths) = (&store, &paths);
                scope.spawn(move || {
                    for i in 0..COUNT {
                        // Every thread adds the whole chain, so most adds
                        // race with one of the same derivation.
                        let drv = sizeable(i, &paths[i.saturating_sub(1)..i]);
                        let inputs = store.read().unwrap().input_hashes(&drv).unwrap();
                        let mut hashed = HashedDerivation::new(
                            &StoreDir::default(),
                            XpSettings::NONE,
                            drv,
                            true,
                            &inputs,
                            |p| store.read().unwrap().is_hashed_derivation(p),
                        )
                        .unwrap();
                        assert_eq!(*hashed.path(), paths[i]);
                        let full = store.write().unwrap().add_hashed_derivation(&mut hashed);
                        if let Some(block) = full {
                            block.compress();
                        }
                        let earlier = &paths[(i * 7 + thread * 13) % (i + 1)];
                        let stored = store.read().unwrap().derivation(earlier).cloned().unwrap();
                        let read = stored.read();
                        assert_eq!(read.store_path(&StoreDir::default()).unwrap(), *earlier);
                    }
                });
            }
        });
        let store = store.into_inner().unwrap();
        finish_compressing(|| store.derivation_stats());
        assert_eq!(store.len(), COUNT);
        for path in &paths {
            let (ours, theirs) = (store.derivation(path), serial.derivation(path));
            assert_eq!(ours.unwrap().read(), theirs.unwrap().read());
            assert_eq!(store.drv_hash(path), serial.drv_hash(path));
        }
        // Every full block was compressed, and nothing was stored twice.
        let (ours, theirs) = (store.derivation_stats(), serial.derivation_stats());
        assert_eq!(ours.text_bytes, theirs.text_bytes);
        assert_eq!(ours.compressed_blocks, theirs.compressed_blocks);
    }

    fn panic_message(f: impl FnOnce() + std::panic::UnwindSafe) -> String {
        let panic = std::panic::catch_unwind(f).expect_err("it should panic");
        *panic.downcast::<String>().expect("a formatted message")
    }

    #[test]
    fn damaged_blocks_are_loud() {
        let store_dir = StoreDir::default();
        let stored = || {
            let mut blocks = DerivationBlocks::new(store_dir.clone());
            add(&mut blocks, &store_dir, &plain("x")).0
        };
        let replace = |stored: &StoredDerivation, contents| {
            *stored.block.contents.lock().unwrap() = contents;
        };
        let read = |stored: StoredDerivation| {
            panic_message(std::panic::AssertUnwindSafe(move || drop(stored.read())))
        };

        let drv = stored();
        replace(
            &drv,
            Contents::Packed {
                packed: b"not zstd".as_slice().into(),
                text_len: 10,
            },
        );
        let message = read(drv);
        assert!(
            message.contains("block 0 of the stored derivations cannot be unpacked"),
            "{message}"
        );

        let drv = stored();
        let len = drv.range.end;
        replace(&drv, Contents::Text(Arc::new(vec![b'x'; len])));
        let message = read(drv);
        assert!(
            message.contains("-x.drv' does not parse: expected string 'D'"),
            "{message}"
        );

        let drv = stored();
        replace(&drv, Contents::Text(Arc::default()));
        let message = read(drv);
        assert!(message.contains("of a block of 0 bytes"), "{message}");
    }

    #[cfg(feature = "compress")]
    #[test]
    fn a_block_of_the_wrong_length_is_loud() {
        let store_dir = StoreDir::default();
        let mut blocks = DerivationBlocks::new(store_dir.clone());
        let (stored, _) = add(&mut blocks, &store_dir, &plain("x"));
        *stored.block.contents.lock().unwrap() = Contents::Packed {
            packed: codec::pack(b"short").unwrap().into(),
            text_len: 10,
        };
        let message = panic_message(std::panic::AssertUnwindSafe(|| drop(stored.read())));
        assert!(
            message.contains("unpacked to the wrong length"),
            "{message}"
        );
    }

    #[test]
    fn stats_read_as_one_line() {
        let stats = DerivationStats {
            derivations: 3,
            text_bytes: 700,
            full_blocks: 3,
            compressed_blocks: 1,
            compressed_text_bytes: 600,
            compressed_bytes: 50,
            blocks_unpacked: 2,
        };
        assert_eq!(
            stats.to_string(),
            "derivations: 3 stored, 700 bytes of text, of which 600 bytes compressed to 50 bytes in 1 blocks and 100 bytes uncompressed in 2 full blocks and the open one; 2 blocks unpacked"
        );
    }
}
