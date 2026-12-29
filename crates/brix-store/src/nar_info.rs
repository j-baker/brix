//! `.narinfo` files: what a binary cache says about a store path
//! (`src/libstore/nar-info.cc`), and the text its signatures sign
//! (`ValidPathInfo::fingerprint`).

use std::collections::BTreeSet;

use crate::{
    ContentAddress, ContentAddressWithReferences, Hash, HashFormat, StoreDir, StorePath,
    StoreReferences, XpSettings,
};

/// `NarInfo`, without what brix has no use for (`FileHash`, `FileSize`,
/// `Deriver`, `Provenance`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NarInfo {
    pub path: StorePath,
    /// Where the NAR is, relative to the cache.
    pub url: String,
    /// The compression method's name (`xz`, `zstd`, `none`, …); `bzip2`
    /// when the file does not say.
    pub compression: String,
    pub nar_hash: Hash,
    pub nar_size: u64,
    pub references: BTreeSet<StorePath>,
    /// `<key name>:<base64>`, as written.
    pub sigs: Vec<String>,
    pub ca: Option<ContentAddress>,
}

/// `NAR info file '…' is corrupt: …`.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("NAR info file '{whence}' is corrupt: {reason}")]
pub struct NarInfoError {
    whence: String,
    reason: String,
}

impl NarInfo {
    /// The narinfo `text`, read from `whence`.
    pub fn parse(
        store_dir: &StoreDir,
        text: &str,
        whence: &str,
        xp: XpSettings,
    ) -> Result<NarInfo, NarInfoError> {
        let corrupt = |reason: String| NarInfoError {
            whence: whence.to_owned(),
            reason,
        };
        let mut path = None;
        let mut url = String::new();
        let mut compression = String::new();
        let mut nar_hash = None;
        let mut nar_size = 0;
        let mut references = BTreeSet::new();
        let mut sigs = Vec::new();
        let mut ca = None;
        for (i, line) in text.split_inclusive('\n').enumerate() {
            let at = |reason: &str| corrupt(format!("{reason} at line {}", i + 1));
            let (name, value) = line.split_once(':').ok_or_else(|| at("expecting ':'"))?;
            let value = value
                .strip_suffix('\n')
                .ok_or_else(|| at("expecting '\\n'"))?;
            let value = value.strip_prefix(' ').unwrap_or(value);
            match name {
                "StorePath" => {
                    path = Some(store_dir.parse(value).map_err(|e| at(&e.to_string()))?);
                }
                "URL" => url = value.to_owned(),
                "Compression" => compression = value.to_owned(),
                "NarHash" => {
                    nar_hash =
                        Some(Hash::parse_any_prefixed(value, xp).map_err(|_| at("bad hash"))?);
                }
                "NarSize" => nar_size = value.parse().map_err(|_| at("invalid NarSize"))?,
                "References" => {
                    if !references.is_empty() {
                        return Err(at("extra References"));
                    }
                    for r in value.split(' ').filter(|r| !r.is_empty()) {
                        references.insert(StorePath::new(r).map_err(|e| at(&e.to_string()))?);
                    }
                }
                "Sig" => sigs.push(value.to_owned()),
                "CA" => {
                    if ca.is_some() {
                        return Err(at("extra CA"));
                    }
                    ca = ContentAddress::parse_opt(value, xp).map_err(|e| at(&e.to_string()))?;
                }
                _ => {}
            }
        }
        if compression.is_empty() {
            compression = "bzip2".to_owned();
        }
        let missing = |what: &str| corrupt(format!("{what} missing"));
        let path = path.ok_or_else(|| missing("StorePath"))?;
        let nar_hash = nar_hash.ok_or_else(|| missing("NarHash"))?;
        if url.is_empty() {
            return Err(missing("URL"));
        }
        if nar_size == 0 {
            return Err(corrupt("NarSize missing or zero".to_owned()));
        }
        Ok(NarInfo {
            path,
            url,
            compression,
            nar_hash,
            nar_size,
            references,
            sigs,
            ca,
        })
    }

    /// `ValidPathInfo::fingerprint`: what a signature signs.
    pub fn fingerprint(&self, store_dir: &StoreDir) -> String {
        let references: Vec<String> = self
            .references
            .iter()
            .map(|r| store_dir.display(r))
            .collect();
        format!(
            "1;{};{};{};{}",
            store_dir.display(&self.path),
            self.nar_hash.to_string(HashFormat::Nix32, true),
            self.nar_size,
            references.join(",")
        )
    }

    /// `ValidPathInfo::isContentAddressed`: whether the path's name
    /// follows from its content address and references. Such a path needs
    /// no signature, provided its contents have that address.
    pub fn is_content_addressed(&self, store_dir: &StoreDir) -> bool {
        let Some(ca) = &self.ca else {
            return false;
        };
        let mut others = self.references.clone();
        let self_reference = others.remove(&self.path);
        ContentAddressWithReferences::from_parts(
            ca.method,
            ca.hash,
            StoreReferences {
                others,
                self_reference,
            },
        )
        .ok()
        .and_then(|ca| {
            store_dir
                .make_fixed_output_path_from_ca(self.path.name(), &ca)
                .ok()
        })
        .is_some_and(|path| path == self.path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HELLO: &str = "StorePath: /nix/store/26xbg1ndr7hbcncrlf9nhx5is2b25d13-hello-2.12.1\n\
        URL: nar/x.nar.xz\n\
        Compression: xz\n\
        FileHash: sha256:ignored\n\
        NarHash: sha256:0000000000000000000000000000000000000000000000000000\n\
        NarSize: 226560\n\
        References: 26xbg1ndr7hbcncrlf9nhx5is2b25d13-hello-2.12.1 00000000000000000000000000000000-glibc\n\
        Sig: k:c2ln\n";

    fn parse(text: &str) -> Result<NarInfo, NarInfoError> {
        NarInfo::parse(&StoreDir::default(), text, "x.narinfo", XpSettings::NONE)
    }

    #[test]
    fn fields_and_fingerprint() {
        let info = parse(HELLO).unwrap();
        assert_eq!(info.url, "nar/x.nar.xz");
        assert_eq!(info.compression, "xz");
        assert_eq!(info.sigs, ["k:c2ln"]);
        // References are full paths, sorted.
        assert_eq!(
            info.fingerprint(&StoreDir::default()),
            "1;/nix/store/26xbg1ndr7hbcncrlf9nhx5is2b25d13-hello-2.12.1;\
             sha256:0000000000000000000000000000000000000000000000000000;226560;\
             /nix/store/00000000000000000000000000000000-glibc,\
             /nix/store/26xbg1ndr7hbcncrlf9nhx5is2b25d13-hello-2.12.1"
        );
        assert!(!info.is_content_addressed(&StoreDir::default()));
    }

    #[test]
    fn corrupt_files_are_refused() {
        for (text, reason) in [
            ("StorePath", "expecting ':' at line 1"),
            ("URL: x", "expecting '\\n' at line 1"),
            ("URL: x\n", "StorePath missing"),
            (&HELLO.replace("226560", "0"), "NarSize missing or zero"),
            (&HELLO.replace("226560", "x"), "invalid NarSize at line 6"),
        ] {
            assert_eq!(
                parse(text).unwrap_err().to_string(),
                format!("NAR info file 'x.narinfo' is corrupt: {reason}")
            );
        }
    }

    /// A false content address does not exempt a path from signatures.
    #[test]
    fn a_content_address_must_give_the_path() {
        let ca = "CA: fixed:r:sha256:0000000000000000000000000000000000000000000000000000\n";
        let info = parse(&format!("{HELLO}{ca}")).unwrap();
        assert!(info.ca.is_some());
        assert!(!info.is_content_addressed(&StoreDir::default()));
    }
}
