//! FlakeHub credentials: the token `brix flakehub login` stores, and what
//! brix does with it.
//!
//! Nix has no notion of FlakeHub. It fetches a private flake there
//! because something else (`determinate-nixd`, or `fh login`) wrote a
//! netrc file naming FlakeHub's hosts and pointed `netrc-file` at it.
//! brix honours such a file as Nix does, and can also hold the token
//! itself: it is kept where `fh` keeps it
//! (`$XDG_CONFIG_HOME/flakehub/auth`, which `fh status` reads too), and
//! every fetch sends it to FlakeHub's hosts the way that netrc file would
//! (basic authentication, login `flakehub`), with no change to `nix.conf`.
//! A netrc `machine` entry for one of those hosts still wins, so a
//! machine `determinate-nixd` manages behaves exactly as it does with
//! Nix.
//!
//! Only brix's own fetches see the token: the commands brix hands to Nix
//! and the Nix daemon (and so the FlakeHub binary cache) do not.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fmt;
use std::io::Write as _;
use std::os::unix::fs::{DirBuilderExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};

use brix_flake::native::http::HttpClient;
use brix_flake::{BasicAuth, FetchSettings};
use brix_store::hash::base64;

use crate::{CliError, Result};

/// `fh`'s variable for the address of FlakeHub's API, where flakes are
/// downloaded from and tokens are checked.
pub const API_VAR: &str = "FH_API_ADDR";
/// `fh`'s variable for the address of FlakeHub's website, which flake
/// references name and where tokens are made.
pub const FRONTEND_VAR: &str = "FH_FRONTEND_ADDR";

/// The login the token is the password of in the netrc files
/// `determinate-nixd` and `fh` write.
const LOGIN: &str = "flakehub";

type Env<'a> = &'a dyn Fn(&str) -> Option<OsString>;

fn process_env(name: &str) -> Option<OsString> {
    std::env::var_os(name)
}

/// Where FlakeHub is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Addresses {
    /// The website, without a trailing `/` (`https://flakehub.com`).
    pub frontend: String,
    /// The API, without a trailing `/` (`https://api.flakehub.com`).
    pub api: String,
}

impl Addresses {
    /// FlakeHub's addresses, or the ones [`FRONTEND_VAR`] and [`API_VAR`]
    /// name (another deployment, or a test's server).
    pub fn from_environment() -> Result<Addresses> {
        Addresses::from_env(&process_env)
    }

    fn from_env(env: Env<'_>) -> Result<Addresses> {
        let address = |var: &str, default: &str| -> Result<String> {
            let value = match env(var) {
                Some(value) if !value.is_empty() => value
                    .into_string()
                    .map_err(|_| CliError::msg(format!("the value of {var} is not valid UTF-8")))?,
                _ => default.to_owned(),
            };
            let value = value.trim_end_matches('/').to_owned();
            if host_of(&value).is_none() {
                return Err(CliError::msg(format!(
                    "{var} must be an http:// or https:// URL, not '{value}'"
                )));
            }
            Ok(value)
        };
        Ok(Addresses {
            frontend: address(FRONTEND_VAR, "https://flakehub.com")?,
            api: address(API_VAR, "https://api.flakehub.com")?,
        })
    }

    /// The hosts the token is sent to: the website's (flake references
    /// name it, and it redirects to the API) and the API's.
    pub fn hosts(&self) -> Vec<String> {
        let mut hosts: Vec<String> = [&self.frontend, &self.api]
            .into_iter()
            .filter_map(|address| host_of(address))
            .collect();
        hosts.dedup();
        hosts
    }

    /// The page on which a token for this machine is made.
    pub fn token_page(&self, hostname: &str) -> String {
        format!(
            "{}/token/create?description={}",
            self.frontend,
            brix_store::url::percent_encode(&format!("brix on {hostname}"), "")
        )
    }
}

/// The host of an HTTP(S) URL.
fn host_of(url: &str) -> Option<String> {
    let parsed = brix_store::url::parse_url(url, true, &|_| {}).ok()?;
    if !matches!(parsed.scheme.as_str(), "http" | "https") {
        return None;
    }
    let host = parsed.authority?.host;
    (!host.is_empty()).then_some(host)
}

/// A FlakeHub token. It is a secret: `Debug` does not show it.
#[derive(Clone, PartialEq, Eq)]
pub struct Token(String);

impl fmt::Debug for Token {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Token(..)")
    }
}

impl Token {
    /// The token in `text` (a file's contents, or a pasted line), without
    /// the whitespace around it. A token is one word of printable ASCII:
    /// it travels in an HTTP header.
    pub fn parse(text: &str) -> std::result::Result<Token, String> {
        let token = text.trim();
        if token.is_empty() {
            return Err("it is empty".to_owned());
        }
        if !token.bytes().all(|b| b.is_ascii_graphic()) {
            return Err("it is not a single word of printable ASCII".to_owned());
        }
        Ok(Token(token.to_owned()))
    }

    pub fn secret(&self) -> &str {
        &self.0
    }

    /// When the token stops working, in seconds since the epoch: the
    /// `exp` claim of the JSON Web Token FlakeHub's tokens are. `None`
    /// for a token that is not one or has no such claim; FlakeHub then
    /// decides alone.
    pub fn expiry(&self) -> Option<i64> {
        let mut parts = self.0.split('.');
        let (_header, payload, _signature) = (parts.next()?, parts.next()?, parts.next()?);
        if parts.next().is_some() {
            return None;
        }
        // base64url without padding (RFC 7515), in the standard alphabet.
        let standard: String = payload
            .chars()
            .map(|c| match c {
                '-' => '+',
                '_' => '/',
                c => c,
            })
            .collect();
        let claims: serde_json::Value = serde_json::from_slice(&base64::decode(&standard)?).ok()?;
        let exp = claims.get("exp")?;
        // `arbitrary_precision` numbers: a NumericDate may have a fraction.
        exp.as_i64().or_else(|| exp.as_f64().map(|f| f as i64))
    }

    /// When the token expired, if by its own account ([`Token::expiry`])
    /// it has at `now` (seconds since the epoch).
    pub fn expired_at(&self, now: i64) -> Option<i64> {
        self.expiry().filter(|expiry| *expiry <= now)
    }
}

/// Seconds since the epoch, now.
pub fn now() -> i64 {
    jiff::Timestamp::now().as_second()
}

/// A time in seconds since the epoch, in the local time zone
/// (`2027-01-31 12:00:00 +01:00`).
pub fn format_time(seconds: i64) -> String {
    match jiff::Timestamp::from_second(seconds) {
        Ok(time) => time
            .to_zoned(jiff::tz::TimeZone::system())
            .strftime("%Y-%m-%d %H:%M:%S %:z")
            .to_string(),
        Err(_) => format!("{seconds} seconds after 1970-01-01 00:00:00 UTC"),
    }
}

/// The file the token is kept in: `flakehub/auth` in the user's
/// configuration directory (`$XDG_CONFIG_HOME`, else `$HOME/.config`),
/// which is where `fh login` writes it.
pub fn token_file() -> Result<PathBuf> {
    token_file_in(&process_env)
}

fn token_file_in(env: Env<'_>) -> Result<PathBuf> {
    let abs = |name: &str| env(name).map(PathBuf::from).filter(|p| p.is_absolute());
    let config_home = match abs("XDG_CONFIG_HOME") {
        Some(dir) => dir,
        None => abs("HOME")
            .ok_or_else(|| {
                CliError::msg(
                    "cannot tell where the FlakeHub token is kept: neither XDG_CONFIG_HOME nor HOME is an absolute path",
                )
            })?
            .join(".config"),
    };
    Ok(config_home.join("flakehub").join("auth"))
}

/// The token in `path`: `None` if there is no such file. A file that
/// cannot be read or does not hold a token is an error, not a logout.
pub fn load_token(path: &Path) -> Result<Option<Token>> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => {
            return Err(brix::Error::io(
                format!("reading the FlakeHub token '{}'", path.display()),
                e,
            )
            .into())
        }
    };
    match Token::parse(&text) {
        Ok(token) => Ok(Some(token)),
        Err(why) => Err(CliError::msg(format!(
            "'{}' does not hold a FlakeHub token ({why}); run 'brix flakehub login' to replace it or 'brix flakehub logout' to remove it",
            path.display()
        ))),
    }
}

/// Writes `token` to `path`, readable by the user alone, replacing the
/// file in one step so that a fetch running meanwhile reads the old
/// token or the new one.
pub fn store_token(path: &Path, token: &Token) -> Result<()> {
    let dir = path.parent().expect("the token file is in a directory");
    let failed = |e: std::io::Error| -> CliError {
        brix::Error::io(
            format!("writing the FlakeHub token '{}'", path.display()),
            e,
        )
        .into()
    };
    // The directories brix creates are the user's alone; an existing
    // one keeps its permissions.
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
        .map_err(failed)?;
    // Created with mode 0600.
    let mut file = tempfile::NamedTempFile::new_in(dir).map_err(failed)?;
    file.write_all(token.secret().as_bytes())
        .and_then(|()| file.write_all(b"\n"))
        .and_then(|()| file.as_file().sync_all())
        .map_err(failed)?;
    file.persist(path).map_err(|e| failed(e.error))?;
    Ok(())
}

/// Removes the token file. Whether there was one.
pub fn remove_token(path: &Path) -> Result<bool> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(brix::Error::io(
            format!("removing the FlakeHub token '{}'", path.display()),
            e,
        )
        .into()),
    }
}

/// Whether others than the owner can read the file at `path`.
pub fn readable_by_others(path: &Path) -> bool {
    std::fs::metadata(path).is_ok_and(|m| m.permissions().mode() & 0o077 != 0)
}

/// What FlakeHub says of a token (`GET /cli/status`).
#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize)]
pub struct Status {
    /// The GitHub user the token belongs to.
    pub gh_name: String,
    /// When the token expires, in seconds since the epoch.
    pub expires_at: i64,
}

/// Asks FlakeHub whose `token` is, which is also how a token is checked:
/// FlakeHub answers 401 to one it does not accept.
pub fn status(
    client: &HttpClient,
    addresses: &Addresses,
    token: &Token,
    settings: &FetchSettings,
) -> Result<Status> {
    let url = format!("{}/cli/status", addresses.api);
    let headers = [(
        "Authorization".to_owned(),
        format!("Bearer {}", token.secret()),
    )];
    let response = client
        .download(&url, &headers, settings)
        .map_err(|e| CliError::msg(format!("checking the token with FlakeHub: {e}")))?;
    serde_json::from_slice(&response.data).map_err(|e| {
        CliError::msg(format!(
            "checking the token with FlakeHub: '{url}' did not answer with a token status: {e}"
        ))
    })
}

/// The credentials fetches send to FlakeHub's hosts
/// (`brix::FetchConfig::host_credentials`): the stored token, if there is
/// one. An expired token is not sent, and `warn` says so: FlakeHub would
/// refuse it, where it serves a public flake to a request without
/// credentials.
pub fn host_credentials(warn: &dyn Fn(&str)) -> Result<BTreeMap<String, BasicAuth>> {
    let path = token_file()?;
    let Some(token) = load_token(&path)? else {
        return Ok(BTreeMap::new());
    };
    if let Some(expiry) = token.expired_at(now()) {
        warn(&format!(
            "the FlakeHub token in '{}' expired at {} and is not used; run 'brix flakehub login' for a new one",
            path.display(),
            format_time(expiry)
        ));
        return Ok(BTreeMap::new());
    }
    Ok(credentials_for(&Addresses::from_environment()?, &token))
}

fn credentials_for(addresses: &Addresses, token: &Token) -> BTreeMap<String, BasicAuth> {
    addresses
        .hosts()
        .into_iter()
        .map(|host| {
            let auth = BasicAuth {
                login: LOGIN.to_owned(),
                password: token.secret().to_owned(),
            };
            (host, auth)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env<'a>(vars: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<OsString> + 'a {
        move |name| {
            vars.iter()
                .find(|(k, _)| *k == name)
                .map(|(_, v)| OsString::from(v))
        }
    }

    /// A JSON Web Token with `claims` as its payload (and a signature
    /// nobody checks here).
    fn jwt(claims: &str) -> Token {
        let encode = |text: &str| {
            base64::encode(text.as_bytes())
                .trim_end_matches('=')
                .replace('+', "-")
                .replace('/', "_")
        };
        Token::parse(&format!(
            "{}.{}.c2lnbmF0dXJl",
            encode(r#"{"alg":"RS256"}"#),
            encode(claims)
        ))
        .unwrap()
    }

    #[test]
    fn addresses_default_to_flakehub_and_follow_fh_variables() {
        let addresses = Addresses::from_env(&env(&[])).unwrap();
        assert_eq!(addresses.frontend, "https://flakehub.com");
        assert_eq!(addresses.api, "https://api.flakehub.com");
        assert_eq!(addresses.hosts(), ["flakehub.com", "api.flakehub.com"]);
        assert_eq!(
            addresses.token_page("my host"),
            "https://flakehub.com/token/create?description=brix%20on%20my%20host"
        );

        let vars = [
            (FRONTEND_VAR, "http://127.0.0.1:8080/"),
            (API_VAR, "http://127.0.0.1:8081"),
        ];
        let addresses = Addresses::from_env(&env(&vars)).unwrap();
        assert_eq!(addresses.frontend, "http://127.0.0.1:8080");
        // One host for both: one entry.
        assert_eq!(addresses.hosts(), ["127.0.0.1"]);

        for bad in ["flakehub.com", "ftp://flakehub.com", "https://"] {
            let vars = [(API_VAR, bad)];
            assert!(Addresses::from_env(&env(&vars)).is_err(), "{bad}");
        }
    }

    #[test]
    fn tokens_are_single_words() {
        assert_eq!(Token::parse("  abc.def\n").unwrap().secret(), "abc.def");
        assert!(Token::parse(" \n").is_err());
        assert!(Token::parse("two words").is_err());
        assert!(Token::parse("line\nbreak").is_err());
        assert!(Token::parse("caf\u{e9}").is_err());
        assert_eq!(
            format!("{:?}", Token::parse("s3cr3t").unwrap()),
            "Token(..)"
        );
    }

    #[test]
    fn expiry_is_the_jwt_exp_claim() {
        let token = jwt(r#"{"sub":"user","exp":1900000000}"#);
        assert_eq!(token.expiry(), Some(1_900_000_000));
        assert_eq!(token.expired_at(1_899_999_999), None);
        assert_eq!(token.expired_at(1_900_000_000), Some(1_900_000_000));
        // base64url: `?>` and `>>` encode to `_` and `-`.
        let token = jwt(r#"{"n":"?>?>>>","exp":7}"#);
        assert!(token.secret().contains('_') || token.secret().contains('-'));
        assert_eq!(token.expiry(), Some(7));
        assert_eq!(jwt(r#"{"exp":12.5}"#).expiry(), Some(12));
        // No claim, and tokens that are not JWTs: FlakeHub decides.
        for opaque in [jwt(r#"{"sub":"user"}"#), Token::parse("opaque").unwrap()] {
            assert_eq!(opaque.expiry(), None);
            assert_eq!(opaque.expired_at(i64::MAX), None);
        }
        assert_eq!(Token::parse("a.b.c.d").unwrap().expiry(), None);
        assert_eq!(Token::parse("a.!!.c").unwrap().expiry(), None);
    }

    #[test]
    fn the_token_file_is_where_fh_keeps_it() {
        let vars = [("XDG_CONFIG_HOME", "/xdg"), ("HOME", "/home/u")];
        assert_eq!(
            token_file_in(&env(&vars)).unwrap(),
            Path::new("/xdg/flakehub/auth")
        );
        // A relative XDG_CONFIG_HOME is ignored, as the XDG rules say.
        let vars = [("XDG_CONFIG_HOME", "relative"), ("HOME", "/home/u")];
        assert_eq!(
            token_file_in(&env(&vars)).unwrap(),
            Path::new("/home/u/.config/flakehub/auth")
        );
        assert!(token_file_in(&env(&[])).is_err());
    }

    #[test]
    fn tokens_are_stored_privately_and_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config/flakehub/auth");
        assert_eq!(load_token(&path).unwrap(), None);
        assert!(!remove_token(&path).unwrap());

        store_token(&path, &Token::parse("first").unwrap()).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "first\n");
        assert!(!readable_by_others(&path));
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&path), 0o600);
        assert_eq!(mode(path.parent().unwrap()), 0o700);

        store_token(&path, &Token::parse("second").unwrap()).unwrap();
        assert_eq!(load_token(&path).unwrap().unwrap().secret(), "second");
        // Nothing but the token is left in the directory.
        assert_eq!(
            std::fs::read_dir(path.parent().unwrap()).unwrap().count(),
            1
        );

        std::fs::write(&path, "not a token\n").unwrap();
        let CliError::Message(message) = load_token(&path).unwrap_err() else {
            panic!("a message");
        };
        assert!(message
            .to_string()
            .contains("does not hold a FlakeHub token"));

        assert!(remove_token(&path).unwrap());
        assert_eq!(load_token(&path).unwrap(), None);
    }

    #[test]
    fn the_token_is_the_password_of_the_flakehub_login() {
        let addresses = Addresses::from_env(&env(&[])).unwrap();
        let credentials = credentials_for(&addresses, &Token::parse("s3cr3t").unwrap());
        assert_eq!(
            credentials.keys().collect::<Vec<_>>(),
            ["api.flakehub.com", "flakehub.com"]
        );
        for auth in credentials.values() {
            assert_eq!(
                (auth.login.as_str(), auth.password.as_str()),
                ("flakehub", "s3cr3t")
            );
        }
    }
}
