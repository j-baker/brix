//! What evaluation may do outside pure mode, and the search path both
//! evaluators look names up in.

use std::collections::BTreeMap;

use brix_store::{AccessorId, CanonPath, StorePath};

use crate::builtins::fetch::{fetch_failed, mount_tree};
use crate::error::{msg, ErrorKind};
use crate::evaluator::Evaluator;
use crate::host::{FetchAttr, FetchRequest};
use crate::value::{PathVal, SrcPos};
use crate::Result;

/// `EvalSettings::isPseudoUrl`.
pub fn is_pseudo_url(s: &[u8]) -> bool {
    if s.starts_with(b"channel:") {
        return true;
    }
    let Some(at) = s.windows(3).position(|w| w == b"://") else {
        return false;
    };
    matches!(
        &s[..at],
        b"http" | b"https" | b"file" | b"channel" | b"git" | b"s3" | b"ssh"
    )
}

impl<'a> Evaluator<'a> {
    /// `EvalSettings::resolvePseudoUrl`: the URL of a `channel:` name.
    pub(crate) fn resolve_pseudo_url(&self, url: &str) -> String {
        let Some(channel) = url.strip_prefix("channel:") else {
            return url.to_owned();
        };
        let real = format!("https://channels.nixos.org/{channel}/nixexprs.tar.xz");
        static WARNED: std::sync::Once = std::sync::Once::new();
        WARNED.call_once(|| {
            self.host.warn(
                format!(
                    "Channels are deprecated in favor of flakes in Determinate Nix. Instead of '{url}', use '{real}'. See https://zero-to-nix.com for a guide to Nix flakes. For details and to offer feedback on the deprecation process, see: https://github.com/DeterminateSystems/nix-src/issues/34."
                )
                .as_bytes(),
            )
        });
        real
    }

    /// `EvalState::findFile`: `name` in the search path `lookup` of
    /// (prefix, path) entries.
    pub(crate) fn find_file<P: AsRef<[u8]>>(
        &self,
        lookup: &[(P, P)],
        name: &[u8],
        pos: SrcPos,
    ) -> Result<(AccessorId, CanonPath)> {
        for (prefix, path) in lookup {
            let Some(suffix) =
                crate::builtins::paths::suffix_if_potential_match(prefix.as_ref(), name)
            else {
                continue;
            };
            let Some(base) = self.resolve_lookup_entry(path.as_ref())? else {
                continue;
            };
            // `r.path / CanonPath(suffix)`: the suffix is canonicalised on
            // its own, so `..` in it never leaves the entry.
            let full = base.join(&self.canon_path(suffix)?);
            if let Some(found) = self.existing_path(&full)? {
                return Ok((self.root_accessor, found));
            }
        }
        if name.starts_with(b"nix/") {
            // `CanonPath(path.substr(3))`: `/…`, canonicalised.
            return Ok((self.corepkgs_accessor(), self.canon_path(&name[3..])?));
        }
        // Pure evaluation reports the lookup itself as impossible rather
        // than the file as missing.
        Err(self.error_at(
            ErrorKind::Thrown,
            if self.config.pure_eval {
                msg!(
                    "cannot look up '<",
                    name,
                    ">' in pure evaluation mode (use '--impure' to override)"
                )
            } else {
                msg!(
                    "file '",
                    name,
                    "' was not found in the Nix search path (add it using $NIX_PATH or -I)"
                )
            },
            pos,
        ))
    }

    /// [`Evaluator::find_file`] in the configured search path (`-f
    /// '<nixpkgs>'`).
    pub fn find_in_nix_path(&self, name: &[u8]) -> Result<(AccessorId, CanonPath)> {
        let lookup: Vec<(&[u8], &[u8])> = self
            .config
            .nix_path
            .iter()
            .map(|e| (e.prefix.as_slice(), e.path.as_slice()))
            .collect();
        self.find_file(&lookup, name, SrcPos::NONE)
    }

    /// `path` with its symlinks resolved, if it exists. Access errors
    /// propagate.
    fn existing_path(&self, path: &CanonPath) -> Result<Option<CanonPath>> {
        let p = PathVal {
            accessor: self.root_accessor,
            path: path.as_bytes(),
        };
        if self.lstat(&p, true)?.is_none() {
            return Ok(None);
        }
        self.resolve_path(&p).map(Some)
    }

    /// `resolveLookupPathPath`: the path a search path entry stands for,
    /// worked out once. A missing one is ignored with a warning.
    fn resolve_lookup_entry(&self, entry: &[u8]) -> Result<Option<CanonPath>> {
        if let Some(known) = self.lookup_resolved.borrow().get(entry) {
            return Ok(known.clone());
        }
        let resolved = self.resolve_lookup_entry_uncached(entry)?;
        self.lookup_resolved
            .borrow_mut()
            .insert(entry.to_vec(), resolved.clone());
        Ok(resolved)
    }

    fn resolve_lookup_entry_uncached(&self, entry: &[u8]) -> Result<Option<CanonPath>> {
        let warn = |what: &str| {
            // `logWarning`, laid out like an error.
            self.host.log(&crate::terminal::indent_message(
                "warning",
                msg!("Nix search path entry '", entry, "' ", what, ", ignoring"),
            ));
        };
        if !self.config.pure_eval {
            if is_pseudo_url(entry) {
                let tree = std::str::from_utf8(entry)
                    .ok()
                    .and_then(|url| self.fetch_lookup_url(url).ok());
                if tree.is_none() {
                    warn("cannot be downloaded");
                }
                // Nix goes on to try the URL as a path, which warns again;
                // no file is called that in practice.
                return Ok(tree);
            }
            if let Some(reference) = entry.strip_prefix(b"flake:") {
                return self.fetch_lookup_flake(reference).map(Some);
            }
        }
        // `rootPath(value)`.
        let base = match &self.config.cwd {
            _ if entry.starts_with(b"/") => self.canon_path(entry)?,
            Some(cwd) => self.canon_path(&[cwd.as_slice(), b"/", entry].concat())?,
            // See KNOWN_DEVIATIONS.md.
            None => return Ok(None),
        };
        // The entry keeps its symlinks (`finish(std::move(path))`).
        if self.existing_path(&base)?.is_none() {
            warn("does not exist");
            return Ok(None);
        }
        Ok(Some(base))
    }

    /// `downloadTarball` of `url`, in the store.
    pub fn fetch_lookup_url(&self, url: &str) -> Result<CanonPath> {
        let attrs = BTreeMap::from([
            ("type".to_owned(), FetchAttr::String("tarball".into())),
            (
                "url".to_owned(),
                FetchAttr::String(self.resolve_pseudo_url(url)),
            ),
        ]);
        let tree = self
            .host
            .fetch_tree(&FetchRequest {
                attrs,
                who: "fetchTarball",
                empty_rev_fallback: false,
                nar_hash_is_final: false,
                refetch: false,
            })
            .map_err(|e| fetch_failed(self, e))?;
        Ok(self.store_path_mount_point(&mount_tree(self, &tree)?))
    }

    /// The source tree of the flake reference after `flake:`, in the store.
    pub fn fetch_lookup_flake(&self, reference: &[u8]) -> Result<CanonPath> {
        let reference = std::str::from_utf8(reference).map_err(|_| {
            self.error(
                ErrorKind::Eval,
                msg!("flake reference '", reference, "' is not valid UTF-8"),
            )
        })?;
        let tree = self
            .host
            .fetch_flake_ref(reference)
            .map_err(|e| fetch_failed(self, e))?;
        Ok(self.store_path_mount_point(&mount_tree(self, &tree)?))
    }

    /// `builtins.storePath` of a path: the text of its value and the store
    /// path it lies in, which is made valid.
    pub(crate) fn existing_store_path(
        &self,
        p: &PathVal<'_>,
        pos: SrcPos,
    ) -> Result<(CanonPath, StorePath)> {
        let store_dir = &self.config.store_dir;
        let mut path = self.canon_path(p.path)?;
        // A symlink directly in the store is a store path itself.
        let is_store_path = p.accessor == self.root_accessor
            && store_dir
                .store_path_of(path.as_bytes())
                .is_ok_and(|sp| store_dir.display(&sp).as_bytes() == path.as_bytes());
        if !is_store_path {
            path = self.resolve_path(p)?;
        }
        let Some(store_path) = self.maybe_store_path(path.as_bytes()) else {
            return Err(self.error_at(
                ErrorKind::Eval,
                msg!("path '", path.as_bytes(), "' is not in the Nix store"),
                pos,
            ));
        };
        if !self.store.borrow().contains(&store_path) {
            self.host
                .ensure_path(&store_path)
                .map_err(|e| self.error(ErrorKind::Eval, e))?;
        }
        Ok((path, store_path))
    }
}

#[cfg(test)]
mod tests {
    use super::is_pseudo_url;
    use crate::evaluator::LookupPathElem;

    #[test]
    fn pseudo_urls() {
        for url in ["channel:nixos-unstable", "https://x/y.tar.gz", "file:///x"] {
            assert!(is_pseudo_url(url.as_bytes()), "{url}");
        }
        for path in ["/x", "./x", "flake:nixpkgs", "ftp://x"] {
            assert!(!is_pseudo_url(path.as_bytes()), "{path}");
        }
    }

    #[test]
    fn search_path_entries() {
        let parse = |s: &str| {
            let e = LookupPathElem::parse(s.as_bytes());
            (
                String::from_utf8(e.prefix).unwrap(),
                String::from_utf8(e.path).unwrap(),
            )
        };
        assert_eq!(parse("/a"), (String::new(), "/a".into()));
        assert_eq!(parse("n=/a=b"), ("n".into(), "/a=b".into()));
    }
}
