//! Import-from-derivation read from binary caches
//! (`Config::substituters`). The caches here are made by the tests; the
//! store is one that cannot be reached, so that a test passes only if
//! nothing asks it, or, in the gated tests, the machine's own daemon
//! reached as a remote store (`ssh-ng://localhost`).

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::path::Path;
use std::sync::{Arc, Mutex};

use brix::{Config, Format, Session, StoreDir, StorePath, SubstituterConfig};
use brix_store::hash::base64;
use brix_store::{Hash, HashAlgo, NarInfo};
use brix_testutil::{require_env, Oracle, REAL_DAEMON};
use ring::signature::{EcdsaKeyPair, Ed25519KeyPair, KeyPair as _, ECDSA_P384_SHA384_ASN1_SIGNING};

const UNREACHABLE: &str = "unix:///nonexistent/brix-substitute-test";

fn key() -> Ed25519KeyPair {
    Ed25519KeyPair::from_seed_unchecked(&[7; 32]).unwrap()
}

fn public_key() -> String {
    format!("test-1:{}", base64::encode(key().public_key().as_ref()))
}

/// A regular file's NAR.
fn nar(contents: &str) -> Vec<u8> {
    let mut nar = Vec::new();
    brix_store::nar::dump_bytes(contents.as_bytes(), &mut nar).unwrap();
    nar
}

fn store_path(name: &str) -> StorePath {
    StorePath::new(format!("{}-{name}", "0".repeat(32 - 1) + &name[..1])).unwrap()
}

/// The cache's files for `path`, the narinfo first: a file holding
/// `contents` that refers to `references`, signed.
fn files(path: &StorePath, contents: &str, references: &[&StorePath]) -> [(String, Vec<u8>); 2] {
    let nar = nar(contents);
    let info = NarInfo {
        path: path.clone(),
        url: format!("nar/{}.nar", path.hash_part()),
        compression: "none".into(),
        nar_hash: Hash::of(HashAlgo::Sha256, &nar),
        nar_size: nar.len() as u64,
        references: references.iter().map(|&r| r.clone()).collect(),
        sigs: vec![],
        ca: None,
    };
    let dir = StoreDir::default();
    let sig = base64::encode(key().sign(info.fingerprint(&dir).as_bytes()).as_ref());
    let refs: Vec<&str> = info.references.iter().map(StorePath::as_str).collect();
    let text = format!(
        "StorePath: {}\nURL: {}\nCompression: none\nNarHash: {}\nNarSize: {}\nReferences: {}\nSig: test-1:{sig}\n",
        dir.display(path), info.url, info.nar_hash, info.nar_size, refs.join(" "),
    );
    [
        (format!("{}.narinfo", path.hash_part()), text.into_bytes()),
        (info.url, nar),
    ]
}

fn write_cache(dir: &Path, files: impl IntoIterator<Item = (String, Vec<u8>)>) -> String {
    std::fs::create_dir_all(dir.join("nar")).unwrap();
    std::fs::write(dir.join("nix-cache-info"), "StoreDir: /nix/store\n").unwrap();
    for (name, contents) in files {
        std::fs::write(dir.join(name), contents).unwrap();
    }
    format!("file://{}", dir.display())
}

fn session(store: &str, cache: &str) -> Session {
    session_trusting(store, cache, vec![public_key()]).unwrap()
}

fn session_trusting(store: &str, cache: &str, keys: Vec<String>) -> brix::Result<Session> {
    Session::new(Config {
        daemon: Some(store.into()),
        substituters: Some(SubstituterConfig {
            urls: vec![cache.into()],
            trusted_public_keys: keys,
            require_sigs: true,
        }),
        ..Config::default()
    })
}

/// A derivation that writes `{ answer = 42; }`.
fn drv(name: &str) -> String {
    format!(
        r#"(derivation {{ name = "{name}"; system = "{}"; builder = "/bin/sh";
            args = [ "-c" "echo '{{ answer = 42; }}' > $out" ]; }})"#,
        brix::host_system()
    )
}

fn out_path(drv: &str) -> StorePath {
    let shown = Session::new(Config::default())
        .unwrap()
        .eval_expr_to_string(format!("{drv}.outPath"), "/", Format::Raw)
        .unwrap();
    StoreDir::default().parse(shown).unwrap()
}

fn import(session: &Session, drv: &str) -> Result<String, String> {
    session
        .eval_expr_to_string(format!("(import {drv}).answer"), "/", Format::Nix)
        .map_err(|e| e.to_string())
}

/// A secret key of `key_type` that Nix made, without its name, and its
/// public key as `trusted-public-keys` has it.
fn nix_key(name: &str, key_type: &str) -> (Vec<u8>, String) {
    let nix = |args: &[&str], input: &str| {
        let out = Oracle::new()
            .config("extra-experimental-features = cnsa")
            .args(args)
            .stdin(input)
            .output();
        assert!(out.success(), "{args:?}: {}", out.stderr_lossy());
        out.stdout_lossy()
    };
    let generate = [
        "key",
        "generate-secret",
        "--key-name",
        name,
        "--key-type",
        key_type,
    ];
    let secret = nix(&generate, "");
    let public = nix(&["key", "convert-secret-to-public"], &secret);
    let (_, key) = secret.trim().split_once(':').unwrap();
    (base64::decode(key).unwrap(), public.trim().to_owned())
}

/// FlakeHub's caches sign with several keys. One of a type brix cannot
/// check (ML-DSA) is left out: what another key signed is still read, and
/// what only that one signed is not trusted. P-384 signatures are checked.
#[test]
fn keys_of_other_types() {
    let (p384, p384_public) = nix_key("p384-1", "ecdsa-p384");
    let (_, ml_dsa_public) = nix_key("mldsa-1", "ml-dsa-65");
    let random = ring::rand::SystemRandom::new();
    // Nix writes an `ECPrivateKey` (RFC 5915): a header, then the 48 bytes of
    // the secret. The point ends the public key.
    let secret = p384
        .strip_prefix(b"\x30\x81\xa4\x02\x01\x01\x04\x30")
        .unwrap();
    let public = base64::decode(p384_public.split_once(':').unwrap().1).unwrap();
    let p384 = EcdsaKeyPair::from_private_key_and_public_key(
        &ECDSA_P384_SHA384_ASN1_SIGNING,
        &secret[..48],
        &public[public.len() - 97..],
        &random,
    )
    .unwrap();

    let drv = drv("brix-substitute-key-types");
    let out = out_path(&drv);
    let [(info_name, info), nar] = files(&out, "{ answer = 42; }", &[]);
    let info = String::from_utf8(info).unwrap();
    let parsed = NarInfo::parse(&StoreDir::default(), &info, "test", Default::default()).unwrap();
    let fingerprint = parsed.fingerprint(&StoreDir::default());
    let sign = |text: &str| {
        let signature = p384.sign(&random, text.as_bytes()).unwrap();
        format!("Sig: p384-1:{}\n", base64::encode(signature.as_ref()))
    };
    let unsigned = &info[..info.find("Sig: ").unwrap()];
    let ml_dsa = format!("Sig: mldsa-1:{}\n", base64::encode(&[1; 3309]));
    let ed25519 = &info[unsigned.len()..];
    let keys = || vec![ml_dsa_public.clone(), p384_public.clone(), public_key()];
    for (what, sigs, trusted) in [
        ("Ed25519 too", format!("{ml_dsa}{ed25519}"), true),
        ("P-384 too", format!("{ml_dsa}{}", sign(&fingerprint)), true),
        ("P-384, of something else", sign("something else"), false),
        ("ML-DSA only", ml_dsa.clone(), false),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let info = format!("{unsigned}{sigs}").into_bytes();
        let url = write_cache(dir.path(), [(info_name.clone(), info), nar.clone()]);
        let session = session_trusting(UNREACHABLE, &url, keys()).unwrap();
        let result = import(&session, &drv);
        assert_eq!(result.is_ok(), trusted, "{what}: {result:?}");
    }

    // What is no key at all is still a mistake in the configuration.
    for bad in ["no-colon", "name:not base64!", "name:"] {
        let error = session_trusting(UNREACHABLE, "file:///none", vec![bad.into()])
            .err()
            .expect(bad);
        assert!(
            error.to_string().contains("not a valid public key"),
            "{error}"
        );
    }
}

/// An output a cache has is read from there, with its dependencies, and
/// the store is not asked for anything. A dependency nothing reads is not
/// downloaded: its NAR is not even there.
#[test]
fn a_cached_closure_needs_no_store() {
    let drv = drv("brix-substitute-hit");
    let (used, unused) = (store_path("1used"), store_path("2unused"));
    let out = out_path(&drv);
    let dir = tempfile::tempdir().unwrap();
    let [unused_info, _] = files(&unused, "never read", &[]);
    let url = write_cache(
        dir.path(),
        files(
            &out,
            &format!("import /nix/store/{used}"),
            &[&out, &used, &unused],
        )
        .into_iter()
        .chain(files(&used, "{ answer = 6 * 7; }", &[&unused]))
        .chain([unused_info]),
    );
    assert_eq!(import(&session(UNREACHABLE, &url), &drv).unwrap(), "42");
}

/// What a cache has but cannot vouch for is not used: the store is asked
/// to build it instead.
#[test]
fn untrusted_damaged_and_incomplete_closures_are_built() {
    let drv = drv("brix-substitute-bad");
    let out = out_path(&drv);
    let good = files(&out, "{ answer = 1; }", &[]);
    let edit = |from: &str, to: &str| {
        let [(name, text), nar] = good.clone();
        let text = String::from_utf8(text).unwrap();
        assert!(text.contains(from));
        [(name, text.replace(from, to).into_bytes()), nar]
    };
    let other = files(&out, "{ answer = 2; }", &[]);
    let cases = [
        ("unsigned", edit("Sig: ", "X: ")),
        ("another key", edit("Sig: test-1", "Sig: test-2")),
        ("signature of something else", {
            let text = String::from_utf8(other[0].1.clone()).unwrap();
            let sig = text.lines().last().unwrap().to_owned();
            let ours = String::from_utf8(good[0].1.clone()).unwrap();
            edit(ours.lines().last().unwrap(), &sig)
        }),
        ("another NAR", [good[0].clone(), other[1].clone()]),
        (
            "a missing reference",
            files(&out, "{ answer = 1; }", &[&store_path("3missing")]),
        ),
    ];
    for (what, files) in cases {
        let dir = tempfile::tempdir().unwrap();
        let url = write_cache(dir.path(), files);
        let error = import(&session(UNREACHABLE, &url), &drv).expect_err(what);
        assert!(
            error.contains("cannot connect to socket"),
            "{what}: {error}"
        );
    }
}

/// A binary cache on localhost serving `files`, except that the first
/// request for each of `late` is answered with 403, as S3 answers for a
/// missing file. Returns its URL.
fn serve(files: HashMap<String, Vec<u8>>, late: &[String]) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let files = Arc::new(files);
    let late = Arc::new(Mutex::new(late.to_vec()));
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let (files, late) = (files.clone(), late.clone());
            std::thread::spawn(move || {
                let mut reader = BufReader::new(stream.unwrap());
                let mut request = String::new();
                reader.read_line(&mut request).unwrap();
                let mut line = String::new();
                while reader.read_line(&mut line).unwrap() > 0 && line != "\r\n" {
                    line.clear();
                }
                let Some(name) = request.split(' ').nth(1).map(|p| p[1..].to_owned()) else {
                    return;
                };
                if name == "nix-cache-info" {
                    // As long as getting credentials for a cache may take.
                    std::thread::sleep(std::time::Duration::from_millis(500));
                }
                let mut late = late.lock().unwrap();
                let withheld = late.iter().position(|l| *l == name).map(|i| late.remove(i));
                let (status, body) = match files.get(&name) {
                    Some(body) if withheld.is_none() => (200, body.as_slice()),
                    _ => (403, &b""[..]),
                };
                let mut stream = reader.into_inner();
                write!(
                    stream,
                    "HTTP/1.1 {status} X\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                )
                .unwrap();
                stream.write_all(body).unwrap();
            });
        }
    });
    url
}

/// The machine's daemon as a remote store.
fn remote_store() -> String {
    let daemon = brix_testutil::nix_bin().with_file_name("nix-daemon");
    format!("ssh-ng://localhost?remote-program={}", daemon.display())
}

/// After a build the caches are asked again, and what they have is read
/// rather than the store's copy (which here says something else).
#[test]
#[ignore = "builds through the real Nix daemon; set BRIX_TEST_REAL_DAEMON=1"]
fn a_built_output_is_read_from_the_cache() {
    require_env(REAL_DAEMON);
    let drv = drv("brix-substitute-late");
    let out = out_path(&drv);
    let mut served: HashMap<_, _> = files(&out, "{ answer = 43; }", &[]).into();
    served.insert("nix-cache-info".into(), b"StoreDir: /nix/store\n".to_vec());
    let url = serve(served, &[format!("{}.narinfo", out.hash_part())]);
    assert_eq!(import(&session(&remote_store(), &url), &drv).unwrap(), "43");
}

/// When no cache has it even then, the store's copy is read.
#[test]
#[ignore = "builds through the real Nix daemon; set BRIX_TEST_REAL_DAEMON=1"]
fn a_built_output_no_cache_has_is_read_from_the_store() {
    require_env(REAL_DAEMON);
    let drv = drv("brix-substitute-never");
    let dir = tempfile::tempdir().unwrap();
    let url = write_cache(dir.path(), []);
    assert_eq!(import(&session(&remote_store(), &url), &drv).unwrap(), "42");
}

/// A locked input a cache has is read from there, not from its source
/// (here a server that does not exist), and stays in the fetch cache. One
/// whose tree is not the locked one, or that nobody vouches for, is not.
#[test]
fn a_locked_input_is_read_from_the_cache() {
    let contents = "{ answer = 42; }";
    let nar_hash = Hash::of(HashAlgo::Sha256, &nar(contents));
    let path = StoreDir::default()
        .make_fixed_output_path(
            "source",
            &brix_store::FixedOutputInfo {
                method: brix_store::FileIngestionMethod::NixArchive,
                hash: nar_hash,
                references: brix_store::StoreReferences::default(),
            },
        )
        .unwrap();
    let good = files(&path, contents, &[]);
    let other = files(&path, "{ answer = 1; }", &[]);
    let unsigned = {
        let [(name, text), nar] = good.clone();
        let text = String::from_utf8(text).unwrap().replace("Sig: ", "X: ");
        [(name, text.into_bytes()), nar]
    };
    for (what, files, found) in [
        ("good", good, true),
        ("another tree", other, false),
        ("unsigned", unsigned, false),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let cache = dir.path().join("cache");
        let url = write_cache(&cache, files);
        let eval = || {
            let mut config = Config {
                daemon: Some(UNREACHABLE.into()),
                substituters: Some(SubstituterConfig {
                    urls: vec![url.clone()],
                    trusted_public_keys: vec![public_key()],
                    require_sigs: true,
                }),
                ..Config::default()
            };
            config.fetch.cache_dir = Some(dir.path().join("fetched"));
            config.fetch.download_attempts = 1;
            Session::new(config)
                .unwrap()
                .eval_expr_to_string(
                    format!(
                        r#"(import (builtins.fetchTree {{
                            type = "file";
                            url = "http://127.0.0.1:1/source";
                            narHash = "{}";
                        }})).answer"#,
                        nar_hash.to_string(brix_store::HashFormat::Sri, true)
                    ),
                    "/",
                    Format::Nix,
                )
                .map_err(|e| e.to_string())
        };
        if found {
            assert_eq!(eval().unwrap(), "42");
            std::fs::remove_dir_all(&cache).unwrap();
            assert_eq!(eval().unwrap(), "42", "from the fetch cache");
        } else {
            let error = eval().expect_err(what);
            assert!(error.contains("unable to download"), "{what}: {error}");
        }
    }
}

/// With a daemon on this machine it is the daemon that substitutes a
/// locked input, into the store.
#[test]
#[ignore = "substitutes through the real Nix daemon; set BRIX_TEST_REAL_DAEMON=1"]
fn a_locked_input_is_substituted_by_the_daemon() {
    require_env(REAL_DAEMON);
    // New to the store each time, or it would be read from there.
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let contents = format!("{{ answer = 42; }} # {now}");
    let nar_hash = Hash::of(HashAlgo::Sha256, &nar(&contents));
    let path = StoreDir::default()
        .make_fixed_output_path(
            "source",
            &brix_store::FixedOutputInfo {
                method: brix_store::FileIngestionMethod::NixArchive,
                hash: nar_hash,
                references: brix_store::StoreReferences::default(),
            },
        )
        .unwrap();
    let mut served: HashMap<_, _> = files(&path, &contents, &[]).into();
    served.insert("nix-cache-info".into(), b"StoreDir: /nix/store\n".to_vec());
    let url = serve(served, &[]);
    let dir = tempfile::tempdir().unwrap();
    let mut config = Config {
        daemon: Some("daemon".into()),
        ..Config::default()
    };
    config.daemon_settings = [
        ("substituters".to_owned(), url),
        ("trusted-public-keys".to_owned(), public_key()),
    ]
    .into();
    config.fetch.cache_dir = Some(dir.path().to_path_buf());
    config.fetch.download_attempts = 1;
    let answer = Session::new(config)
        .unwrap()
        .eval_expr_to_string(
            format!(
                r#"(import (builtins.fetchTree {{
                    type = "file";
                    url = "http://127.0.0.1:1/source";
                    narHash = "{}";
                }})).answer"#,
                nar_hash.to_string(brix_store::HashFormat::Sri, true)
            ),
            "/",
            Format::Nix,
        )
        .map_err(|e| e.to_string());
    assert_eq!(answer.as_deref(), Ok("42"));
    assert!(Path::new(&StoreDir::default().display(&path)).exists());
}

/// A flake's locked inputs are looked for in the caches by several threads
/// at once, and the first of them opens the caches. That takes a while (an
/// `s3://` cache runs a `credential_process`), and meanwhile more inputs are
/// queued: the thread that waits must not start one of those, which would
/// wait for that very thread.
#[test]
fn many_locked_inputs_are_read_from_a_slow_cache() {
    const INPUTS: usize = 40;
    let dir = tempfile::tempdir().unwrap();
    let mut served = HashMap::new();
    served.insert("nix-cache-info".into(), b"StoreDir: /nix/store\n".to_vec());
    let (mut inputs, mut nodes, mut root, mut sum) =
        (String::new(), String::new(), vec![], String::new());
    for i in 0..INPUTS {
        let contents = format!("{{ answer = {i}; }}");
        let nar_hash = Hash::of(HashAlgo::Sha256, &nar(&contents));
        let path = StoreDir::default()
            .make_fixed_output_path(
                "source",
                &brix_store::FixedOutputInfo {
                    method: brix_store::FileIngestionMethod::NixArchive,
                    hash: nar_hash,
                    references: brix_store::StoreReferences::default(),
                },
            )
            .unwrap();
        served.extend(files(&path, &contents, &[]));
        let hash = nar_hash.to_string(brix_store::HashFormat::Sri, true);
        // No source: only the cache has them.
        let url = format!("http://127.0.0.1:1/i{i}");
        inputs += &format!("inputs.i{i} = {{ url = \"file+{url}\"; flake = false; }};\n");
        nodes += &format!(
            r#""i{i}": {{ "flake": false,
                "locked": {{ "type": "file", "url": "{url}", "narHash": "{hash}" }},
                "original": {{ "type": "file", "url": "{url}" }} }},"#
        );
        root.push(format!(r#""i{i}": "i{i}""#));
        sum += &format!(" + (import inputs.i{i}).answer");
    }
    let flake = dir.path().join("flake");
    std::fs::create_dir(&flake).unwrap();
    std::fs::write(
        flake.join("flake.nix"),
        format!("{{ {inputs} outputs = inputs: {{ sum = 0{sum}; }}; }}"),
    )
    .unwrap();
    std::fs::write(
        flake.join("flake.lock"),
        format!(
            r#"{{ "nodes": {{ {nodes} "root": {{ "inputs": {{ {} }} }} }}, "root": "root", "version": 7 }}"#,
            root.join(",")
        ),
    )
    .unwrap();

    let mut config = Config {
        daemon: Some(UNREACHABLE.into()),
        substituters: Some(SubstituterConfig {
            urls: vec![serve(served, &[])],
            trusted_public_keys: vec![public_key()],
            require_sigs: true,
        }),
        ..Config::default()
    };
    config.eval.pure_eval = false;
    config.fetch.cache_dir = Some(dir.path().join("fetched"));
    config.fetch.download_attempts = 1;
    let (done, result) = std::sync::mpsc::channel();
    let expr = format!("(builtins.getFlake \"path:{}\").sum", flake.display());
    std::thread::spawn(move || {
        let sum = Session::new(config)
            .unwrap()
            .eval_expr_to_string(expr, "/", Format::Nix)
            .map_err(|e| e.to_string());
        let _ = done.send(sum);
    });
    let sum = result
        .recv_timeout(std::time::Duration::from_secs(20))
        .expect("the inputs are fetched without a deadlock");
    assert_eq!(sum.unwrap(), (0..INPUTS).sum::<usize>().to_string());
}
