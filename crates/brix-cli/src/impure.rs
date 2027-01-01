//! What impure evaluation (`--impure`, `--file`) takes from the process:
//! the search path, the clock, the system and the home directory.

use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::MetadataExt;
use std::path::PathBuf;

use brix::nixconf::NixConf;
use brix_store::os_path::path_bytes;

use crate::commands::{Ctx, LVL_WARN};
use crate::CliError;

/// Turns pure evaluation off in `eval`, and fills in what it then sees.
pub fn configure(
    eval: &mut brix::EvalConfig,
    conf: &NixConf,
    ctx: &Ctx<'_>,
) -> Result<(), CliError> {
    let home = home_dir(&|message| {
        if ctx.verbosity() >= LVL_WARN {
            brix::log::stderr(&format!("warning: {message}"));
        }
    })?;
    eval.pure_eval = false;
    // `-I`, then `nix-path` (which `NIX_PATH` sets), then the channels.
    let mut entries: Vec<Vec<u8>> = ctx
        .inv
        .flag_uses_bytes("include")
        .filter_map(|values| values.first().map(|v| v.to_vec()))
        .collect();
    entries.extend(
        conf.get_list("nix-path")
            .into_iter()
            .map(|e| e.as_bytes().to_vec()),
    );
    entries.extend(default_nix_path(conf, &home)?);
    eval.nix_path = entries
        .iter()
        .map(|e| brix::LookupPathElem::parse(e))
        .collect();
    eval.current_time = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64);
    eval.current_system = ctx.system();
    eval.home = Some(home.into_os_string().into_vec());
    eval.cwd = Some(ctx.cwd.to_vec());
    Ok(())
}

/// `EvalSettings::parseNixPath`: the entries of `NIX_PATH`, separated by
/// colons, which URLs and flake references contain too.
pub fn parse_nix_path(text: &str) -> Vec<String> {
    let mut entries = Vec::new();
    let mut rest = text;
    while !rest.is_empty() {
        let end = rest.find(':').unwrap_or(rest.len());
        // What follows the last `=` of the entry so far.
        let value = rest[..end].rfind('=').map_or(0, |at| at + 1);
        let is_url =
            brix::is_pseudo_url(&rest.as_bytes()[value..]) || rest[value..].starts_with("flake:");
        let end = match is_url && end < rest.len() {
            true => rest[end + 1..]
                .find(':')
                .map_or(rest.len(), |at| end + 1 + at),
            false => end,
        };
        entries.push(rest[..end].to_owned());
        rest = rest.get(end + 1..).unwrap_or("");
    }
    entries
}

/// `EvalSettings::getDefaultNixPath`: the user's and root's channels, those
/// that exist.
fn default_nix_path(conf: &NixConf, home: &std::path::Path) -> Result<Vec<Vec<u8>>, CliError> {
    let absolute = |name: &str| {
        std::env::var_os(name)
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
    };
    let defexpr = if conf.get_bool("use-xdg-base-directories")? == Some(true) {
        absolute("NIX_STATE_HOME")
            .or_else(|| absolute("XDG_STATE_HOME").map(|dir| dir.join("nix")))
            .unwrap_or_else(|| home.join(".local/state/nix"))
            .join("defexpr")
    } else {
        home.join(".nix-defexpr")
    };
    let state_dir = std::env::var_os("NIX_STATE_DIR")
        .filter(|dir| !dir.is_empty())
        .map_or_else(|| PathBuf::from("/nix/var/nix"), PathBuf::from);
    let root_channels = state_dir.join("profiles/per-user/root/channels");
    Ok([
        ("", defexpr.join("channels")),
        ("nixpkgs=", root_channels.join("nixpkgs")),
        ("", root_channels),
    ]
    .into_iter()
    .filter(|(_, path)| path.exists())
    .map(|(prefix, path)| {
        let path = path_bytes(&path).expect("paths are bytes on Unix");
        [prefix.as_bytes(), path].concat()
    })
    .collect())
}

/// `getHome`: `$HOME` if it is absolute and, when it exists, belongs to the
/// user; else the home directory in the user database.
fn home_dir(warn: &dyn Fn(&str)) -> Result<PathBuf, CliError> {
    // SAFETY: `geteuid` has no preconditions and cannot fail.
    let euid = unsafe { libc::geteuid() };
    let mut unowned = None;
    if let Some(home) = std::env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|home| home.is_absolute())
    {
        match std::fs::metadata(&home) {
            Ok(meta) if meta.uid() != euid => unowned = Some(home),
            Ok(_) => return Ok(home),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(home),
            Err(e) => warn(&format!(
                "couldn't stat $HOME ('{}') for reason other than not existing, falling back to the one defined in the 'passwd' file: {e}",
                home.display()
            )),
        }
    }
    let home = passwd_home(euid).ok_or_else(|| {
        CliError::Brix(brix::Error::Config(
            "cannot determine user's home directory".into(),
        ))
    })?;
    if let Some(unowned) = unowned.filter(|unowned| *unowned != home) {
        warn(&format!(
            "$HOME ('{}') is not owned by you, falling back to the one defined in the 'passwd' file ('{}')",
            unowned.display(),
            home.display()
        ));
    }
    Ok(home)
}

/// The home directory of `uid` in the user database.
fn passwd_home(uid: u32) -> Option<PathBuf> {
    let mut buffer = vec![0u8; 16384];
    // SAFETY: `passwd` is plain data, for which zeroes are valid.
    let mut entry: libc::passwd = unsafe { std::mem::zeroed() };
    let mut found = std::ptr::null_mut();
    // SAFETY: every pointer is to a live local, and the length is the
    // buffer's.
    let status = unsafe {
        libc::getpwuid_r(
            uid,
            &mut entry,
            buffer.as_mut_ptr().cast(),
            buffer.len(),
            &mut found,
        )
    };
    if status != 0 || found.is_null() || entry.pw_dir.is_null() {
        return None;
    }
    // SAFETY: a found entry's `pw_dir` is a C string in `buffer`.
    let dir = unsafe { std::ffi::CStr::from_ptr(entry.pw_dir) };
    Some(PathBuf::from(std::ffi::OsStr::from_bytes(dir.to_bytes())))
}

#[cfg(test)]
mod tests {
    use super::parse_nix_path;

    /// Nix's own cases (`src/libexpr-tests/nix_path`).
    #[test]
    fn nix_path_entries() {
        for (text, entries) in [
            ("", vec![]),
            ("foo", vec!["foo"]),
            ("foo:bar=/x:", vec!["foo", "bar=/x"]),
            (
                "nixpkgs=flake:nixpkgs:/channels",
                vec!["nixpkgs=flake:nixpkgs", "/channels"],
            ),
            (
                "foo=https://a/b.tar.gz:channel:nixos:bar",
                vec!["foo=https://a/b.tar.gz", "channel:nixos", "bar"],
            ),
        ] {
            assert_eq!(parse_nix_path(text), entries, "{text}");
        }
    }
}
