//! `brix flakehub {login,logout,status}` and the token they manage: a
//! brix extension (Nix leaves FlakeHub credentials to `determinate-nixd`
//! and `fh`), so there is no oracle; a local server stands in for
//! FlakeHub. Its website is `127.0.0.1` and its API `localhost`: two
//! hosts to brix, as `flakehub.com` and `api.flakehub.com` are.

use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};

use assert_cmd::prelude::*;

/// The token the server accepts.
const TOKEN: &str = "valid-token";
/// 2030-03-17 17:46:40 UTC.
const EXPIRES_AT: i64 = 1_900_000_000;

/// A request the server saw: its request line and `Authorization`.
type Request = (String, Option<String>);

struct FlakeHub {
    port: u16,
    requests: Arc<Mutex<Vec<Request>>>,
}

fn basic(token: &str) -> String {
    format!(
        "Basic {}",
        brix_store::hash::base64::encode(format!("flakehub:{token}").as_bytes())
    )
}

impl FlakeHub {
    /// Serves, until the test ends:
    /// - `/cli/status`: whose the bearer token is, or 401;
    /// - `/f/org/private/0.1`: a redirect to the API host, as the website
    ///   redirects a flake reference;
    /// - `/f/pinned/private`: the flake's file, to the token as basic
    ///   authentication with the login `flakehub`, else 401;
    /// - `/public`: a file anyone gets.
    fn serve() -> FlakeHub {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().expect("address").port();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let record = requests.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(stream) = stream else { continue };
                let mut reader = BufReader::new(stream);
                let mut request = String::new();
                if reader.read_line(&mut request).unwrap_or(0) == 0 {
                    continue;
                }
                let request = request.trim_end().to_owned();
                let mut authorization = None;
                let mut line = String::new();
                while reader.read_line(&mut line).is_ok_and(|n| n > 0) && line != "\r\n" {
                    if let Some((name, value)) = line.split_once(':') {
                        if name.eq_ignore_ascii_case("authorization") {
                            authorization = Some(value.trim().to_owned());
                        }
                    }
                    line.clear();
                }
                let path = request.split(' ').nth(1).unwrap_or("");
                let auth = authorization.as_deref();
                let (status, headers, body) = match path {
                    "/cli/status" if auth == Some(&format!("Bearer {TOKEN}")) => (
                        200,
                        String::new(),
                        format!(r#"{{"gh_name":"octocat","expires_at":{EXPIRES_AT}}}"#),
                    ),
                    "/f/org/private/0.1" => (
                        301,
                        format!("Location: http://localhost:{port}/f/pinned/private\r\n"),
                        String::new(),
                    ),
                    "/f/pinned/private" if auth == Some(&basic(TOKEN)) => {
                        (200, String::new(), "a private flake\n".to_owned())
                    }
                    "/public" => (200, String::new(), "a public flake\n".to_owned()),
                    "/cli/status" | "/f/pinned/private" => {
                        (401, String::new(), "Unauthorized".to_owned())
                    }
                    _ => (404, String::new(), "Not found".to_owned()),
                };
                record.lock().unwrap().push((request, authorization));
                let mut stream = reader.into_inner();
                let _ = write!(
                    stream,
                    "HTTP/1.1 {status} X\r\nContent-Length: {}\r\nConnection: close\r\n{headers}\r\n{body}",
                    body.len()
                );
            }
        });
        FlakeHub { port, requests }
    }

    fn frontend(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }

    /// The requests seen since the last call.
    fn requests(&self) -> Vec<Request> {
        std::mem::take(&mut *self.requests.lock().unwrap())
    }
}

/// A user's home, with no Nix configuration but the test's.
struct Home {
    dir: tempfile::TempDir,
}

impl Home {
    fn new() -> Home {
        let dir = tempfile::tempdir().expect("temporary directory");
        std::fs::create_dir(dir.path().join("etc")).unwrap();
        Home { dir }
    }

    fn path(&self) -> &Path {
        self.dir.path()
    }

    fn token_file(&self) -> PathBuf {
        self.path().join("config/flakehub/auth")
    }

    /// `brix` in this home, talking to `hub`.
    fn brix(&self, hub: &FlakeHub) -> Command {
        let mut cmd = Command::cargo_bin("brix").expect("brix binary");
        cmd.env("HOME", self.path())
            .env("XDG_CONFIG_HOME", self.path().join("config"))
            .env("XDG_CACHE_HOME", self.path().join("cache"))
            // No system or user `nix.conf` (and so no `netrc-file` of the
            // machine's own).
            .env("NIX_CONF_DIR", self.path().join("etc"))
            .env("NIX_USER_CONF_FILES", "")
            .env(
                "NIX_CONFIG",
                "experimental-features = nix-command flakes\nflake-registry =\nfiletransfer-retry-attempts = 1",
            )
            .env("BRIX_HAVE_INTERNET", "1")
            .env("TZ", "UTC")
            .env("FH_FRONTEND_ADDR", hub.frontend())
            .env("FH_API_ADDR", format!("http://localhost:{}/", hub.port));
        cmd
    }

    /// Status, stdout and stderr of `brix <args>`.
    fn run(&self, hub: &FlakeHub, args: &[&str]) -> (i32, String, String) {
        output(self.brix(hub).args(args).stdin(Stdio::null()))
    }

    /// `brix flake prefetch` of the file at `path` on the website. Every
    /// call has a cache of its own, so that every call asks the server.
    fn prefetch(&self, hub: &FlakeHub, path: &str) -> (i32, String, String) {
        let cache = tempfile::tempdir_in(self.path()).unwrap().keep();
        output(
            self.brix(hub)
                .env("XDG_CACHE_HOME", cache)
                .args(["--store", "dummy://", "flake", "prefetch"])
                .arg(format!("file+{}{path}", hub.frontend()))
                .stdin(Stdio::null()),
        )
    }
}

fn output(cmd: &mut Command) -> (i32, String, String) {
    let out = cmd.output().expect("run brix");
    let stderr = String::from_utf8_lossy(&out.stderr)
        .lines()
        .filter(|l| !brix_testutil::is_noise(l.as_bytes()))
        .map(|l| format!("{l}\n"))
        .collect();
    (
        out.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        stderr,
    )
}

/// A JSON Web Token that says it expires at `exp`.
fn jwt(exp: i64) -> String {
    let encode = |text: &str| {
        brix_store::hash::base64::encode(text.as_bytes())
            .trim_end_matches('=')
            .replace('+', "-")
            .replace('/', "_")
    };
    format!(
        "{}.{}.c2lnbmF0dXJl",
        encode(r#"{"alg":"RS256"}"#),
        encode(&format!(r#"{{"exp":{exp}}}"#))
    )
}

const STATUS: &str =
    "Logged in: true\nGitHub user name: octocat\nToken expires at: 2030-03-17 17:46:40 +00:00\n";

#[test]
fn a_login_is_checked_stored_used_and_removed() {
    let hub = FlakeHub::serve();
    let home = Home::new();
    let token_file = home.token_file();

    // Before: no token, and a private flake is refused.
    let (code, stdout, stderr) = home.run(&hub, &["flakehub", "status"]);
    assert_eq!(
        (code, stdout.as_str(), stderr.as_str()),
        (
            0,
            "Logged in: false\nTo log in, run `brix flakehub login`.\n",
            ""
        )
    );
    let (code, _, stderr) = home.prefetch(&hub, "/f/org/private/0.1");
    assert_eq!(code, 1, "{stderr}");
    assert!(stderr.contains("HTTP error 401"), "{stderr}");
    assert_eq!(
        hub.requests(),
        [
            ("GET /f/org/private/0.1 HTTP/1.1".to_owned(), None),
            ("GET /f/pinned/private HTTP/1.1".to_owned(), None),
        ]
    );

    // Login: FlakeHub is asked about the token, which is then stored for
    // the user alone.
    let given = home.path().join("token");
    std::fs::write(&given, format!("{TOKEN}\n")).unwrap();
    let (code, stdout, stderr) = home.run(
        &hub,
        &["flakehub", "login", "--token-file", given.to_str().unwrap()],
    );
    assert_eq!(code, 0, "{stderr}");
    assert_eq!(stdout, STATUS);
    assert_eq!(
        stderr,
        format!("stored the FlakeHub token in '{}'\n", token_file.display())
    );
    assert_eq!(
        hub.requests(),
        [(
            "GET /cli/status HTTP/1.1".to_owned(),
            Some(format!("Bearer {TOKEN}"))
        )]
    );
    assert_eq!(
        std::fs::read_to_string(&token_file).unwrap(),
        format!("{TOKEN}\n")
    );
    let mode = std::fs::metadata(&token_file).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600);

    // Status asks again.
    let (code, stdout, stderr) = home.run(&hub, &["flakehub", "status"]);
    assert_eq!(code, 0, "{stderr}");
    assert_eq!(
        stdout,
        format!("{STATUS}Token file: {}\n", token_file.display())
    );
    let (code, stdout, stderr) = home.run(&hub, &["flakehub", "status", "--json"]);
    assert_eq!(code, 0, "{stderr}");
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&stdout).unwrap(),
        serde_json::json!({
            "loggedIn": true,
            "gitHubUserName": "octocat",
            "tokenExpiresAt": EXPIRES_AT,
            "tokenFile": token_file.to_str().unwrap(),
        })
    );
    hub.requests();

    // Fetches send the token to the website and to the API it redirects
    // to, as the netrc file `determinate-nixd` writes would have Nix do.
    let (code, _, stderr) = home.prefetch(&hub, "/f/org/private/0.1");
    assert_eq!(code, 0, "{stderr}");
    assert_eq!(
        hub.requests(),
        [
            (
                "GET /f/org/private/0.1 HTTP/1.1".to_owned(),
                Some(basic(TOKEN))
            ),
            (
                "GET /f/pinned/private HTTP/1.1".to_owned(),
                Some(basic(TOKEN))
            ),
        ]
    );

    // Logout forgets it.
    let (code, stdout, stderr) = home.run(&hub, &["flakehub", "logout"]);
    assert_eq!(
        (code, stdout.as_str(), stderr.as_str()),
        (
            0,
            "",
            format!("removed the FlakeHub token '{}'\n", token_file.display()).as_str()
        )
    );
    assert!(!token_file.exists());
    let (code, _, stderr) = home.run(&hub, &["flakehub", "logout"]);
    assert_eq!(code, 0);
    assert!(stderr.starts_with("not logged in to FlakeHub"), "{stderr}");
    let (code, _, stderr) = home.prefetch(&hub, "/f/org/private/0.1");
    assert_eq!(code, 1, "{stderr}");
    assert_eq!(hub.requests().last().unwrap().1, None);
}

#[test]
fn a_token_flakehub_refuses_is_not_stored() {
    let hub = FlakeHub::serve();
    let home = Home::new();
    let given = home.path().join("token");
    std::fs::write(&given, "wrong-token").unwrap();
    let (code, stdout, stderr) = home.run(
        &hub,
        &["flakehub", "login", "--token-file", given.to_str().unwrap()],
    );
    assert_eq!((code, stdout.as_str()), (1, ""), "{stderr}");
    assert!(
        stderr.starts_with("error: checking the token with FlakeHub: unable to download")
            && stderr.contains("HTTP error 401"),
        "{stderr}"
    );
    assert!(!home.token_file().exists());

    // Nor is what is not a token at all, which FlakeHub is not asked about.
    hub.requests();
    std::fs::write(&given, "two words").unwrap();
    let (code, _, stderr) = home.run(
        &hub,
        &["flakehub", "login", "--token-file", given.to_str().unwrap()],
    );
    assert_eq!(code, 1);
    assert!(stderr.contains("does not hold a token"), "{stderr}");
    assert_eq!(hub.requests(), []);
}

#[test]
fn a_token_can_be_piped_in() {
    let hub = FlakeHub::serve();
    let home = Home::new();
    let mut child = home
        .brix(&hub)
        .args(["flakehub", "login", "--skip-status"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("run brix");
    child
        .stdin
        .take()
        .unwrap()
        .write_all(format!("{TOKEN}\n").as_bytes())
        .unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    // No prompt off a terminal, and no status when it is skipped.
    assert_eq!(out.stdout, b"");
    assert_eq!(
        std::fs::read_to_string(home.token_file()).unwrap(),
        format!("{TOKEN}\n")
    );

    // Nothing piped in is no token.
    let (code, _, stderr) = home.run(&hub, &["flakehub", "login"]);
    assert_eq!(code, 1);
    assert!(stderr.contains("no FlakeHub token was given"), "{stderr}");
}

#[test]
fn an_expired_token_is_not_sent() {
    let hub = FlakeHub::serve();
    let home = Home::new();
    let token_file = home.token_file();
    std::fs::create_dir_all(token_file.parent().unwrap()).unwrap();
    std::fs::write(&token_file, jwt(1)).unwrap();

    // Public flakes still work, with a warning.
    let (code, _, stderr) = home.prefetch(&hub, "/public");
    assert_eq!(code, 0, "{stderr}");
    assert!(
        stderr.starts_with(&format!(
            "warning: the FlakeHub token in '{}' expired at 1970-01-01 00:00:01 +00:00 and is not used; run 'brix flakehub login' for a new one\n",
            token_file.display()
        )),
        "{stderr}"
    );
    assert_eq!(hub.requests(), [("GET /public HTTP/1.1".to_owned(), None)]);

    // Status says so without asking FlakeHub.
    let (code, _, stderr) = home.run(&hub, &["flakehub", "status"]);
    assert_eq!(code, 1);
    assert!(
        stderr.contains("expired at 1970-01-01 00:00:01 +00:00"),
        "{stderr}"
    );
    assert_eq!(hub.requests(), []);

    // A token that has not expired by its own account is sent.
    std::fs::write(&token_file, jwt(4_000_000_000)).unwrap();
    let (code, _, stderr) = home.prefetch(&hub, "/public");
    assert_eq!(code, 0, "{stderr}");
    assert!(!stderr.contains("warning"), "{stderr}");
    assert_eq!(
        hub.requests(),
        [(
            "GET /public HTTP/1.1".to_owned(),
            Some(basic(&jwt(4_000_000_000)))
        )]
    );
}

#[test]
fn a_netrc_entry_for_flakehub_is_reported_and_wins() {
    let hub = FlakeHub::serve();
    let home = Home::new();
    // What `determinate-nixd` sets up: `netrc-file` (here Nix's default,
    // `netrc` in the configuration directory) names the API's host.
    let netrc = home.path().join("etc/netrc");
    std::fs::write(
        &netrc,
        format!("machine localhost login flakehub password {TOKEN}\n"),
    )
    .unwrap();

    let (code, stdout, _) = home.run(&hub, &["flakehub", "status"]);
    assert_eq!(code, 0);
    assert_eq!(
        stdout,
        format!(
            "Logged in: false\nTo log in, run `brix flakehub login`.\nFetches from localhost use the credentials in '{}'.\n",
            netrc.display()
        )
    );

    // With a token of brix's own as well, the netrc speaks for its host
    // and the token for the other.
    let token_file = home.token_file();
    std::fs::create_dir_all(token_file.parent().unwrap()).unwrap();
    std::fs::write(&token_file, "other-token").unwrap();
    hub.requests();
    let (code, _, stderr) = home.prefetch(&hub, "/f/org/private/0.1");
    assert_eq!(code, 0, "{stderr}");
    assert_eq!(
        hub.requests(),
        [
            (
                "GET /f/org/private/0.1 HTTP/1.1".to_owned(),
                Some(basic("other-token"))
            ),
            (
                "GET /f/pinned/private HTTP/1.1".to_owned(),
                Some(basic(TOKEN))
            ),
        ]
    );
}
