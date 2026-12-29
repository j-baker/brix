//! Binary caches in S3 (`s3://<bucket>?region=…&profile=…`): the HTTPS
//! request for a file of one, signed with AWS Signature Version 4.
//!
//! The URL's settings are Nix's (`s3-url.cc`): `region`, `profile`,
//! `endpoint`, `scheme` and `addressing-style`. Credentials are looked for
//! in fewer places than Nix's AWS library does (`aws-creds.cc`): the
//! environment, and a profile of the AWS configuration files with either
//! keys or a `credential_process`. A profile that wants anything else (SSO,
//! a role to assume) is an error, not a request without credentials.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::time::{Duration, SystemTime};

use aws_credential_types::Credentials;
use aws_sigv4::http_request::{
    sign, PayloadChecksumKind, PercentEncodingMode, SignableBody, SignableRequest, SigningSettings,
    UriPathNormalizationMode,
};
use aws_sigv4::sign::v4;
use brix_store::url::percent_encode;

type Result<T> = std::result::Result<T, String>;

/// Temporary credentials are replaced when they have less than this left,
/// so that none expires between being signed with and being checked.
const EXPIRY_MARGIN: Duration = Duration::from_secs(60);

/// A bucket and the credentials to read it with.
pub(crate) struct Bucket {
    /// The HTTP(S) URL of the cache, without a trailing slash.
    base: String,
    region: String,
    source: Source,
    /// The credentials in use. Held while new ones are fetched, so that
    /// many requests at once run one `credential_process`.
    credentials: Mutex<Option<Credentials>>,
}

/// Where credentials come from.
enum Source {
    /// Nothing is configured: requests are not signed, which a public
    /// bucket accepts.
    Anonymous,
    Static(Credentials),
    /// `credential_process`: a shell command that prints them.
    Process(String),
}

impl Bucket {
    /// The bucket of `s3://<location>`, with the URL's settings.
    pub(crate) fn open(location: &str, params: &BTreeMap<String, String>) -> Result<Bucket> {
        Ok(Bucket {
            base: base_url(location, params)?,
            region: region(params).to_owned(),
            source: Source::find(
                params.get("profile").map(String::as_str),
                &Environment::real(),
            )?,
            credentials: Mutex::new(None),
        })
    }

    /// The URL and headers of a GET of the cache's `file`.
    pub(crate) fn request(&self, file: &str) -> Result<(String, Vec<(String, String)>)> {
        // S3 signs the path as it is sent, with everything escaped but
        // these.
        let url = format!("{}/{}", self.base, percent_encode(file, "/"));
        let now = SystemTime::now();
        let headers = match self.credentials(now)? {
            Some(credentials) => signed_headers(&url, credentials, &self.region, now)?,
            None => vec![],
        };
        Ok((url, headers))
    }

    fn credentials(&self, now: SystemTime) -> Result<Option<Credentials>> {
        let command = match &self.source {
            Source::Anonymous => return Ok(None),
            Source::Static(credentials) => return Ok(Some(credentials.clone())),
            Source::Process(command) => command,
        };
        let mut current = self.credentials.lock().expect("credentials poisoned");
        let usable = current.as_ref().is_some_and(|credentials| {
            credentials
                .expiry()
                .is_none_or(|expiry| expiry > now + EXPIRY_MARGIN)
        });
        if !usable {
            *current = Some(run_credential_process(command)?);
        }
        Ok(current.clone())
    }
}

fn region(params: &BTreeMap<String, String>) -> &str {
    params.get("region").map_or("us-east-1", String::as_str)
}

/// `ParsedS3URL::toHttpsUrl`, for the cache rather than for a file.
fn base_url(location: &str, params: &BTreeMap<String, String>) -> Result<String> {
    let (bucket, prefix) = location.split_once('/').unwrap_or((location, ""));
    if bucket.is_empty() {
        return Err("the URL has no bucket name".into());
    }
    let scheme = params.get("scheme").map_or("https", String::as_str);
    let endpoint = match params.get("endpoint") {
        Some(endpoint) if endpoint.contains("://") => endpoint.trim_end_matches('/').to_owned(),
        Some(endpoint) => format!("{scheme}://{endpoint}"),
        None => format!("{scheme}://s3.{}.amazonaws.com", region(params)),
    };
    let (scheme, host) = endpoint.split_once("://").expect("made with a scheme");
    if !matches!(scheme, "http" | "https") {
        return Err(format!("'{scheme}' is not a scheme S3 can be reached by"));
    }
    // A bucket name with a dot makes a host name Amazon's certificate does
    // not cover.
    let dotted = bucket.contains('.');
    let virtual_host = match params.get("addressing-style").map(String::as_str) {
        None | Some("auto") => !params.contains_key("endpoint") && !dotted,
        Some("path") => false,
        Some("virtual") if dotted => {
            return Err(format!(
                "bucket name '{bucket}' contains a dot, which is incompatible with virtual-hosted-style addressing; use 'addressing-style=path' or 'addressing-style=auto' instead"
            ));
        }
        Some("virtual") => true,
        Some(style) => {
            return Err(format!(
                "unknown S3 addressing style '{style}', expected 'auto', 'path', or 'virtual'"
            ));
        }
    };
    let mut url = if virtual_host {
        format!("{scheme}://{bucket}.{host}")
    } else {
        format!("{scheme}://{host}/{bucket}")
    };
    if !prefix.is_empty() {
        url.push('/');
        url.push_str(prefix);
    }
    Ok(url)
}

/// The headers that sign a GET of `url`.
fn signed_headers(
    url: &str,
    credentials: Credentials,
    region: &str,
    time: SystemTime,
) -> Result<Vec<(String, String)>> {
    let mut settings = SigningSettings::default();
    // What S3 does differently from every other service.
    settings.percent_encoding_mode = PercentEncodingMode::Single;
    settings.uri_path_normalization_mode = UriPathNormalizationMode::Disabled;
    settings.payload_checksum_kind = PayloadChecksumKind::XAmzSha256;
    let identity = credentials.into();
    let params = v4::SigningParams::builder()
        .identity(&identity)
        .region(region)
        .name("s3")
        .time(time)
        .settings(settings)
        .build()
        .expect("every parameter is set")
        .into();
    let failed = |e| format!("cannot sign the request for '{url}': {e}");
    let request = SignableRequest::new("GET", url, std::iter::empty(), SignableBody::Bytes(&[]))
        .map_err(failed)?;
    let (instructions, _) = sign(request, &params).map_err(failed)?.into_parts();
    Ok(instructions
        .headers()
        .map(|(name, value)| (name.to_owned(), value.to_owned()))
        .collect())
}

/// What of the process's environment says where credentials are.
struct Environment {
    vars: HashMap<&'static str, String>,
}

impl Environment {
    fn real() -> Environment {
        let names = [
            "AWS_ACCESS_KEY_ID",
            "AWS_SECRET_ACCESS_KEY",
            "AWS_SESSION_TOKEN",
            "AWS_PROFILE",
            "AWS_CONFIG_FILE",
            "AWS_SHARED_CREDENTIALS_FILE",
            "HOME",
        ];
        Environment {
            vars: names
                .into_iter()
                .filter_map(|name| Some((name, std::env::var(name).ok()?)))
                .filter(|(_, value)| !value.is_empty())
                .collect(),
        }
    }

    fn get(&self, name: &str) -> Option<&str> {
        self.vars.get(name).map(String::as_str)
    }

    /// The file `variable` names, or else `~/.aws/<name>`.
    fn file(&self, variable: &str, name: &str) -> Option<PathBuf> {
        match self.get(variable) {
            Some(file) => Some(file.into()),
            None => Some(Path::new(self.get("HOME")?).join(".aws").join(name)),
        }
    }
}

impl Source {
    /// The credentials for a URL that names `profile`, or none.
    ///
    /// Nix looks at the environment's keys first even then. Its daemon has
    /// an environment of its own; brix runs in the user's, where a CI job
    /// may have put the keys of some other account. So, as with `aws
    /// --profile`, a profile that was asked for is the one used.
    fn find(profile: Option<&str>, env: &Environment) -> Result<Source> {
        if profile.is_none() {
            if let (Some(id), Some(secret)) = (
                env.get("AWS_ACCESS_KEY_ID"),
                env.get("AWS_SECRET_ACCESS_KEY"),
            ) {
                let token = env.get("AWS_SESSION_TOKEN").map(str::to_owned);
                return Ok(Source::Static(Credentials::new(
                    id,
                    secret,
                    token,
                    None,
                    "environment",
                )));
            }
        }
        let asked = profile.or_else(|| env.get("AWS_PROFILE"));
        let name = asked.unwrap_or("default");
        let files = [
            (env.file("AWS_CONFIG_FILE", "config"), true),
            (
                env.file("AWS_SHARED_CREDENTIALS_FILE", "credentials"),
                false,
            ),
        ];
        // The credentials file is read last: its settings win.
        let mut settings = None;
        for (file, is_config) in &files {
            let Some(file) = file else { continue };
            let text = match std::fs::read_to_string(file) {
                Ok(text) => text,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(e) => return Err(format!("reading '{}': {e}", file.display())),
            };
            if let Some(found) = read_profile(&text, name, *is_config) {
                settings.get_or_insert_with(HashMap::new).extend(found);
            }
        }
        match settings {
            Some(settings) => Source::of_profile(name, &settings),
            None if asked.is_none() => Ok(Source::Anonymous),
            None => {
                let files: Vec<String> = files
                    .iter()
                    .filter_map(|(file, _)| Some(format!("'{}'", file.as_ref()?.display())))
                    .collect();
                Err(format!(
                    "there is no AWS profile '{name}' in {}",
                    if files.is_empty() {
                        "any file, as HOME is not set".to_owned()
                    } else {
                        files.join(" or ")
                    }
                ))
            }
        }
    }

    fn of_profile(name: &str, settings: &HashMap<String, String>) -> Result<Source> {
        let get = |setting: &str| settings.get(setting).filter(|value| !value.is_empty());
        // First: beside a role, keys are those to assume it with.
        if let Some(setting) = ["role_arn", "sso_session", "sso_start_url"]
            .into_iter()
            .find(|setting| get(setting).is_some())
        {
            return Err(format!(
                "AWS profile '{name}' uses '{setting}', which brix does not support; it reads 'credential_process' and 'aws_access_key_id'"
            ));
        }
        match (get("aws_access_key_id"), get("aws_secret_access_key")) {
            (Some(id), Some(secret)) => Ok(Source::Static(Credentials::new(
                id,
                secret,
                get("aws_session_token").cloned(),
                None,
                "profile",
            ))),
            (None, None) => match get("credential_process") {
                Some(command) => Ok(Source::Process(command.clone())),
                // Such a `default` profile only sets a region, say.
                None if name == "default" => Ok(Source::Anonymous),
                None => Err(format!("AWS profile '{name}' has no credentials")),
            },
            _ => Err(format!(
                "AWS profile '{name}' has only one of 'aws_access_key_id' and 'aws_secret_access_key'"
            )),
        }
    }
}

/// The settings of profile `name` in an AWS configuration file, if it is
/// there: `[profile <name>]` in `config` (but `[default]`), `[<name>]` in
/// `credentials`.
fn read_profile(text: &str, name: &str, is_config: bool) -> Option<HashMap<String, String>> {
    let mut found = None;
    let mut inside = false;
    // A setting without a value is followed by indented ones of its own.
    let mut nested = false;
    for line in text.lines() {
        let indented = line.starts_with([' ', '\t']);
        let line = line.trim();
        if line.is_empty() || line.starts_with(['#', ';']) {
            continue;
        }
        if let Some(section) = line.strip_prefix('[') {
            let section = section.split(']').next().unwrap_or_default().trim();
            let profile = section
                .strip_prefix("profile")
                .filter(|rest| is_config && rest.starts_with([' ', '\t']))
                .map(str::trim);
            inside = match profile {
                Some(profile) => profile.trim_matches('"') == name,
                None => section == name && (!is_config || name == "default"),
            };
            nested = false;
            if inside {
                found.get_or_insert_with(HashMap::new);
            }
        } else if let (true, Some((key, value))) = (inside, line.split_once('=')) {
            if indented && nested {
                continue;
            }
            let value = value.trim();
            nested = value.is_empty();
            if let Some(found) = &mut found {
                found.insert(key.trim().to_ascii_lowercase(), value.to_owned());
            }
        }
    }
    found
}

/// The credentials that `command` prints
/// (<https://docs.aws.amazon.com/sdkref/latest/guide/feature-process-credentials.html>).
fn run_credential_process(command: &str) -> Result<Credentials> {
    let failed = |e: String| format!("credential_process '{command}' {e}");
    // Its stderr is brix's: what `ssh` has to say is said to the user, and
    // a connection `ssh` leaves in the background holds no pipe of ours.
    let output = Command::new("/bin/sh")
        .args(["-c", command])
        .stdin(Stdio::null())
        .stderr(Stdio::inherit())
        .output()
        .map_err(|e| failed(format!("cannot be run: {e}")))?;
    if !output.status.success() {
        return Err(failed(format!("failed: {}", output.status)));
    }
    parse_credentials(&output.stdout).map_err(failed)
}

/// The errors never quote the output, which has the secret in it.
fn parse_credentials(output: &[u8]) -> Result<Credentials> {
    let json: serde_json::Value =
        serde_json::from_slice(output).map_err(|_| "did not print JSON".to_owned())?;
    if json["Version"] != 1 {
        return Err("did not print credentials of version 1".into());
    }
    let get = |name: &str| json[name].as_str().filter(|value| !value.is_empty());
    let need = |name: &str| get(name).ok_or_else(|| format!("printed no '{name}'"));
    let expiry = get("Expiration")
        .map(|time| {
            time.parse::<jiff::Timestamp>()
                .map(SystemTime::from)
                .map_err(|_| format!("printed '{time}', not a time, as 'Expiration'"))
        })
        .transpose()?;
    Ok(Credentials::new(
        need("AccessKeyId")?,
        need("SecretAccessKey")?,
        get("SessionToken").map(str::to_owned),
        expiry,
        "credential_process",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn params(settings: &[(&str, &str)]) -> BTreeMap<String, String> {
        settings
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    type Settings<'a> = &'a [(&'a str, &'a str)];

    /// The cases of Nix's `s3-url.cc` tests that a cache can have.
    #[test]
    fn urls_are_nixs() {
        let cases: [(&str, Settings, &str); 9] = [
            ("b", &[], "https://b.s3.us-east-1.amazonaws.com"),
            (
                "b/some/prefix",
                &[("region", "eu-west-2")],
                "https://b.s3.eu-west-2.amazonaws.com/some/prefix",
            ),
            ("my.b", &[], "https://s3.us-east-1.amazonaws.com/my.b"),
            (
                "b",
                &[("addressing-style", "path")],
                "https://s3.us-east-1.amazonaws.com/b",
            ),
            ("b", &[("endpoint", "h:9000")], "https://h:9000/b"),
            (
                "b",
                &[("endpoint", "h:9000"), ("scheme", "http")],
                "http://h:9000/b",
            ),
            ("b", &[("endpoint", "http://h/x/")], "http://h/x/b"),
            (
                "b",
                &[("endpoint", "http://h"), ("addressing-style", "virtual")],
                "http://b.h",
            ),
            (
                "my.b",
                &[("endpoint", "http://h"), ("addressing-style", "auto")],
                "http://h/my.b",
            ),
        ];
        for (location, settings, url) in cases {
            assert_eq!(base_url(location, &params(settings)).unwrap(), url);
        }
        for (location, settings) in [
            ("", &[][..]),
            ("b", &[("scheme", "ftp")]),
            ("b", &[("addressing-style", "other")]),
            ("my.b", &[("addressing-style", "virtual")]),
        ] {
            base_url(location, &params(settings)).unwrap_err();
        }
    }

    /// "GET Bucket Lifecycle" of Amazon's examples for S3
    /// (<https://docs.aws.amazon.com/AmazonS3/latest/API/sig-v4-header-based-auth.html>).
    #[test]
    fn a_signature_is_the_one_amazon_documents() {
        let time: jiff::Timestamp = "2013-05-24T00:00:00Z".parse().unwrap();
        let headers = signed_headers(
            "https://examplebucket.s3.amazonaws.com/?lifecycle",
            Credentials::new(
                "AKIAIOSFODNN7EXAMPLE",
                "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY",
                None,
                None,
                "test",
            ),
            "us-east-1",
            time.into(),
        )
        .unwrap();
        let (_, authorization) = headers
            .iter()
            .find(|(name, _)| name == "authorization")
            .unwrap();
        assert!(
            authorization.ends_with(
                "Signature=fea454ca298b7da1c68078a5d1bdbfbbe0d65c699e0f91ac7a200a0136783543"
            ),
            "{authorization}"
        );
    }

    #[test]
    fn profiles_are_read_from_both_files() {
        let config = "\
# [profile ci]
[default]
region = r
[profile ci]
s3 =
  credential_process = nested
credential_process = ssh host creds cache = x
[profile ci-2]
credential_process = other
   [profile indented]
     credential_process = pasted
[ci-3]
credential_process = not a profile
";
        let command =
            |name| read_profile(config, name, true).map(|p| p.get("credential_process").cloned());
        assert_eq!(
            command("ci"),
            Some(Some("ssh host creds cache = x".to_owned()))
        );
        assert_eq!(command("indented"), Some(Some("pasted".to_owned())));
        assert_eq!(command("default"), Some(None));
        assert_eq!(command("ci-3"), None);
        assert!(read_profile("[ci]\naws_access_key_id = k", "ci", false).is_some());
    }

    #[test]
    fn a_named_profile_is_used_or_is_an_error() {
        let home = tempfile::tempdir().unwrap();
        std::fs::create_dir(home.path().join(".aws")).unwrap();
        std::fs::write(
            home.path().join(".aws/config"),
            "[profile keys]\naws_access_key_id = file\naws_secret_access_key = s\n\
             [profile half]\naws_access_key_id = file\n\
             [profile role]\nrole_arn = arn\naws_access_key_id = a\naws_secret_access_key = s\n\
             [profile empty]\nregion = r\n",
        )
        .unwrap();
        let env = |vars: &[(&'static str, &str)]| Environment {
            vars: vars
                .iter()
                .map(|&(k, v)| (k, v.to_owned()))
                .chain([("HOME", home.path().to_str().unwrap().to_owned())])
                .collect(),
        };
        let key = |profile, vars: &[(&'static str, &str)]| match Source::find(profile, &env(vars)) {
            Ok(Source::Static(credentials)) => Ok(credentials.access_key_id().to_owned()),
            Ok(Source::Anonymous) => Ok("anonymous".into()),
            Ok(Source::Process(_)) => unreachable!(),
            Err(e) => Err(e),
        };
        let keys = [("AWS_ACCESS_KEY_ID", "env"), ("AWS_SECRET_ACCESS_KEY", "s")];
        assert_eq!(key(None, &[]).unwrap(), "anonymous");
        assert_eq!(key(None, &keys).unwrap(), "env");
        assert_eq!(key(Some("keys"), &keys).unwrap(), "file");
        assert_eq!(key(None, &[("AWS_PROFILE", "keys")]).unwrap(), "file");
        for (profile, error) in [
            ("missing", "there is no AWS profile 'missing'"),
            ("half", "only one of"),
            ("role", "uses 'role_arn'"),
            ("empty", "has no credentials"),
        ] {
            let e = key(Some(profile), &keys).unwrap_err();
            assert!(e.contains(error), "{e}");
        }
    }

    /// A command is run once while what it printed lasts, and again when
    /// it is about to expire.
    #[test]
    fn a_credential_process_is_run_when_needed() {
        let dir = tempfile::tempdir().unwrap();
        let runs = dir.path().join("runs");
        let bucket = Bucket {
            base: "https://h/b".into(),
            region: "r".into(),
            source: Source::Process(format!(
                r#"echo run >> '{}'; echo '{{"Version": 1, "AccessKeyId": "k", "SecretAccessKey": "s", "SessionToken": "t", "Expiration": "2030-01-01T00:00:00+00:00"}}'"#,
                runs.display()
            )),
            credentials: Mutex::new(None),
        };
        let at = |time: &str| SystemTime::from(time.parse::<jiff::Timestamp>().unwrap());
        for (time, total) in [
            ("2029-12-31T23:00:00Z", 1),
            ("2029-12-31T23:58:00Z", 1),
            ("2029-12-31T23:59:30Z", 2),
        ] {
            let credentials = bucket.credentials(at(time)).unwrap().unwrap();
            assert_eq!(credentials.session_token(), Some("t"));
            let runs = std::fs::read_to_string(&runs).unwrap();
            assert_eq!(runs.lines().count(), total, "{time}");
        }
    }

    #[test]
    fn a_credential_process_that_fails_says_so_without_the_secret() {
        for (command, error) in [
            ("exit 3", "exit status: 3"),
            ("echo SECRET", "did not print JSON"),
            (
                r#"echo '{"SecretAccessKey": "SECRET"}'"#,
                "credentials of version 1",
            ),
        ] {
            let e = run_credential_process(command).unwrap_err();
            assert!(e.contains(error), "{e}");
        }
        let e = parse_credentials(br#"{"Version": 1, "SecretAccessKey": "SECRET"}"#).unwrap_err();
        assert_eq!(e, "printed no 'AccessKeyId'");
    }
}
