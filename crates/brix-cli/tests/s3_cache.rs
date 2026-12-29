//! Import-from-derivation out of an `s3://` binary cache, with the
//! credentials a `credential_process` prints: what a CI job with a remote
//! store and no Nix daemon does. The store is a host that does not exist,
//! so nothing here passes by asking it.

use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::path::Path;
use std::process::{Command, Output};
use std::sync::{Arc, Mutex};

use assert_cmd::prelude::*;
use brix_store::{Hash, HashAlgo};

const EXPR: &str = r#"(import (derivation {
    name = "brix-s3"; system = "x86_64-linux"; builder = "/bin/sh"; args = [ "-c" "exit 1" ];
})).answer"#;

/// A request: its path and its headers, their names in lower case.
type Request = (String, Vec<(String, String)>);

/// An S3 endpoint with the bucket `cache` in it, which holds the output of
/// [`EXPR`]'s derivation. It answers 403 to a request without the session
/// token, as to one for a file it does not have. Returns its address and
/// the requests it got.
fn serve(output: &str) -> (String, Arc<Mutex<Vec<Request>>>) {
    let mut nar = Vec::new();
    brix_store::nar::dump_bytes(b"{ answer = 42; }", &mut nar).unwrap();
    let hash = Hash::of(HashAlgo::Sha256, &nar);
    let hash_part = &output["/nix/store/".len()..][..32];
    let files = [
        (
            "/cache/nix-cache-info".to_owned(),
            b"StoreDir: /nix/store\n".to_vec(),
        ),
        (
            format!("/cache/{hash_part}.narinfo"),
            format!(
                "StorePath: {output}\nURL: nar/out.nar\nCompression: none\nNarHash: {hash}\nNarSize: {}\nReferences: \n",
                nar.len()
            )
            .into_bytes(),
        ),
        (
            "/cache/nar/out.nar".to_owned(),
            nar,
        ),
    ];
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap().to_string();
    let requests = Arc::new(Mutex::new(Vec::new()));
    let log = requests.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let mut reader = BufReader::new(stream.unwrap());
            let mut lines = Vec::new();
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap() == 0 || line == "\r\n" {
                    break;
                }
                lines.push(line.trim_end().to_owned());
            }
            if lines.is_empty() {
                continue;
            }
            let path = lines[0].split(' ').nth(1).unwrap().to_owned();
            let headers: Vec<(String, String)> = lines[1..]
                .iter()
                .filter_map(|line| line.split_once(": "))
                .map(|(name, value)| (name.to_ascii_lowercase(), value.to_owned()))
                .collect();
            let known = headers.contains(&("x-amz-security-token".into(), "TOKEN".into()));
            let (status, body) = match files.iter().find(|(name, _)| *name == path) {
                Some((_, body)) if known => (200, body.as_slice()),
                _ => (403, &b"<Error><Code>AccessDenied</Code></Error>"[..]),
            };
            log.lock().unwrap().push((path, headers));
            let mut stream = reader.into_inner();
            write!(
                stream,
                "HTTP/1.1 {status} X\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            )
            .unwrap();
            stream.write_all(body).unwrap();
        }
    });
    (address, requests)
}

fn brix(home: &Path) -> Command {
    let mut cmd = Command::cargo_bin("brix").unwrap();
    cmd.env("HOME", home)
        .env("XDG_CACHE_HOME", home.join("cache"))
        .env("NIX_CONF_DIR", home)
        .env("NIX_USER_CONF_FILES", "")
        .env("NIX_CONFIG", "extra-experimental-features = nix-command")
        .env("BRIX_HAVE_INTERNET", "1")
        .env_remove("NIX_REMOTE");
    for (name, _) in std::env::vars_os() {
        if name.to_string_lossy().starts_with("AWS_") {
            cmd.env_remove(name);
        }
    }
    cmd.arg("eval");
    cmd
}

/// Evaluates [`EXPR`] with the cache's profile printing `token`.
fn import(token: &str) -> (Output, Vec<Request>) {
    let home = tempfile::tempdir().unwrap();
    let drv = EXPR.trim_end_matches(".answer").replacen("import ", "", 1);
    let shown = brix(home.path())
        .args(["--raw", "--expr", &format!("({drv}).outPath")])
        .output()
        .unwrap();
    assert!(shown.status.success(), "{shown:?}");
    let (address, requests) = serve(&String::from_utf8(shown.stdout).unwrap());
    std::fs::create_dir(home.path().join(".aws")).unwrap();
    std::fs::write(
        home.path().join(".aws/config"),
        format!(
            "[profile ci]\ncredential_process = echo run >> {}; echo '{{\"Version\": 1, \"AccessKeyId\": \"ID\", \"SecretAccessKey\": \"SECRET\", \"SessionToken\": \"{token}\"}}'\n",
            home.path().join("runs").display()
        ),
    )
    .unwrap();
    let output = brix(home.path())
        // Some other account's, as a CI job can have.
        .envs([
            ("AWS_ACCESS_KEY_ID", "OTHER"),
            ("AWS_SECRET_ACCESS_KEY", "OTHER"),
        ])
        .args(["--store", "ssh-ng://brix-test.invalid"])
        .args(["--option", "require-sigs", "false"])
        .args(["--option", "substituters"])
        .arg(format!(
            "s3://cache?profile=ci&region=eu-west-2&scheme=http&endpoint={address}"
        ))
        .args(["--expr", EXPR])
        .output()
        .unwrap();
    let runs = std::fs::read_to_string(home.path().join("runs")).unwrap();
    assert_eq!(runs, "run\n", "credential_process is run once");
    let requests = requests.lock().unwrap().clone();
    (output, requests)
}

#[test]
fn an_import_is_read_from_s3() {
    let (output, requests) = import("TOKEN");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(String::from_utf8_lossy(&output.stdout), "42\n", "{stderr}");
    assert_eq!(requests.len(), 3, "{requests:?}");
    for (path, headers) in requests {
        let (_, authorization) = headers
            .iter()
            .find(|(name, _)| name == "authorization")
            .unwrap_or_else(|| panic!("{path} is not signed"));
        assert!(authorization.starts_with("AWS4-HMAC-SHA256 Credential=ID/"));
        assert!(
            authorization.contains("/eu-west-2/s3/aws4_request"),
            "{authorization}"
        );
    }
}

/// Credentials S3 refuses are reported, not taken for an empty cache.
#[test]
fn refused_credentials_are_reported() {
    let (output, _) = import("OLD");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success());
    assert!(
        stderr.contains("not using the substituter 's3://cache?"),
        "{stderr}"
    );
    assert!(stderr.contains("AccessDenied"), "{stderr}");
    assert!(!stderr.contains("SECRET"), "{stderr}");
}
