//! Sets of output names, as a derivation keeps one for every input
//! derivation.

use std::collections::{btree_set, BTreeSet};
use std::fmt;
use std::ops::Deref;
use std::sync::{Arc, LazyLock};

use bstr::BString;

type Set = BTreeSet<BString>;

/// The names whose one-element sets are shared by the whole process.
/// They are the outputs that inputs are usually taken from in nixpkgs; a
/// set of any other name works the same, unshared.
const COMMON: [&str; 4] = ["out", "dev", "bin", "lib"];

/// The set `{name}` for every name of [`COMMON`], in its order.
static COMMON_SETS: LazyLock<[Arc<Set>; COMMON.len()]> =
    LazyLock::new(|| COMMON.map(|name| Arc::new(Set::from([BString::from(name)]))));

/// The empty set, which every [`OutputNames`] starts as.
static EMPTY: LazyLock<Arc<Set>> = LazyLock::new(|| Arc::new(Set::new()));

/// A set of output names (bytes, as Nix's are), in byte order.
///
/// It reads as the `BTreeSet` it holds. An evaluation keeps every
/// derivation it makes, each with such a set per input derivation, and a
/// `BTreeSet` allocates a node with room for eleven names to hold even
/// one. So the sets are shared: a clone is another reference to the same
/// set, the usual one-element sets exist once in the process, and
/// inserting into a set that something else holds copies it first.
#[derive(Clone, PartialEq, Eq)]
pub struct OutputNames(Arc<Set>);

impl OutputNames {
    /// The empty set: an input derivation none of whose outputs is used,
    /// which is not the same as no input.
    pub fn new() -> OutputNames {
        OutputNames(Arc::clone(&EMPTY))
    }

    /// Add `name`, and say whether it was missing. Other holders of the
    /// same set do not see it. The name is copied only if no shared set
    /// serves.
    pub fn insert(&mut self, name: impl AsRef<[u8]> + Into<BString>) -> bool {
        let bytes: &[u8] = name.as_ref();
        if self.0.is_empty() {
            if let Some(i) = COMMON.iter().position(|common| common.as_bytes() == bytes) {
                self.0 = Arc::clone(&COMMON_SETS[i]);
                return true;
            }
        } else if self.0.contains(bytes) {
            // Checked before `make_mut`, which would copy a shared set.
            return false;
        }
        Arc::make_mut(&mut self.0).insert(name.into())
    }
}

impl Default for OutputNames {
    fn default() -> OutputNames {
        OutputNames::new()
    }
}

impl Deref for OutputNames {
    type Target = BTreeSet<BString>;

    fn deref(&self) -> &BTreeSet<BString> {
        &self.0
    }
}

/// As the set itself.
impl fmt::Debug for OutputNames {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(&*self.0, f)
    }
}

impl<N: AsRef<[u8]> + Into<BString>> FromIterator<N> for OutputNames {
    fn from_iter<I: IntoIterator<Item = N>>(names: I) -> OutputNames {
        let mut set = OutputNames::new();
        for name in names {
            set.insert(name);
        }
        set
    }
}

impl<'a> IntoIterator for &'a OutputNames {
    type Item = &'a BString;
    type IntoIter = btree_set::Iter<'a, BString>;

    fn into_iter(self) -> Self::IntoIter {
        self.0.iter()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Derivation, DerivationOutput, StoreDir, StorePath, XpSettings};
    use std::collections::BTreeMap;

    fn same_set(a: &OutputNames, b: &OutputNames) -> bool {
        Arc::ptr_eq(&a.0, &b.0)
    }

    fn plain(names: &[&str]) -> BTreeSet<BString> {
        names.iter().map(|name| BString::from(*name)).collect()
    }

    fn input(digit: char) -> StorePath {
        StorePath::new(format!("{}-dep.drv", digit.to_string().repeat(32))).unwrap()
    }

    #[test]
    fn common_single_names_share_one_set() {
        for name in COMMON {
            let a = OutputNames::from_iter([name]);
            let b = OutputNames::from_iter([name.as_bytes()]);
            assert!(same_set(&a, &b), "{name}");
            assert_eq!(*a, plain(&[name]));
        }
        assert!(same_set(&OutputNames::new(), &OutputNames::default()));
        // Another name, UTF-8 or not, has a set of its own.
        for name in [b"man".as_slice(), b"\xff", b""] {
            let a = OutputNames::from_iter([name]);
            let b = OutputNames::from_iter([name]);
            assert!(!same_set(&a, &b));
            assert_eq!(a, b);
            assert_eq!(*a, BTreeSet::from([BString::from(name)]));
        }
    }

    /// The way the evaluator adds a context's outputs to a derivation.
    #[test]
    fn sets_built_up_in_a_derivation_are_shared() {
        let mut inputs: BTreeMap<StorePath, OutputNames> = BTreeMap::new();
        for (path, name) in [
            (input('0'), "out"),
            (input('1'), "out"),
            (input('1'), "out"),
            (input('2'), "out"),
            (input('2'), "dev"),
        ] {
            inputs.entry(path).or_default().insert(name);
        }
        assert!(same_set(&inputs[&input('0')], &inputs[&input('1')]));
        assert_eq!(*inputs[&input('1')], plain(&["out"]));
        assert_eq!(*inputs[&input('2')], plain(&["dev", "out"]));
    }

    #[test]
    fn inserting_leaves_other_holders_unchanged() {
        let shared = OutputNames::from_iter(["out"]);
        let mut grown = shared.clone();
        assert!(grown.insert("dev"));
        assert_eq!(*grown, plain(&["dev", "out"]));
        assert_eq!(*shared, plain(&["out"]));
        assert_eq!(*OutputNames::from_iter(["out"]), plain(&["out"]));

        let before = grown.clone();
        assert!(same_set(&before, &grown));
        // A name already there copies nothing.
        assert!(!grown.insert("out"));
        assert!(same_set(&before, &grown));
        assert!(grown.insert("man"));
        assert_eq!(*before, plain(&["dev", "out"]));
        assert_eq!(*grown, plain(&["dev", "man", "out"]));

        // The shared empty set stays empty.
        let mut from_empty = OutputNames::new();
        assert!(from_empty.insert("man"));
        assert_eq!(*from_empty, plain(&["man"]));
        assert!(OutputNames::new().is_empty());
    }

    #[test]
    fn compares_and_prints_as_the_set() {
        // Equality is of the names, however the set came about.
        let mut a = OutputNames::from_iter(["out"]);
        a.insert("dev");
        let b = OutputNames::from_iter(["dev", "out"]);
        assert!(!same_set(&a, &b));
        assert_eq!(a, b);
        assert_ne!(a, OutputNames::from_iter(["out"]));
        assert_ne!(OutputNames::new(), OutputNames::from_iter(["out"]));
        let cases: [&[&str]; 3] = [&[], &["out"], &["out", "dev"]];
        for names in cases {
            let set = OutputNames::from_iter(names.iter().copied());
            assert_eq!(format!("{set:?}"), format!("{:?}", plain(names)));
            assert_eq!(format!("{set:#?}"), format!("{:#?}", plain(names)));
        }
    }

    /// Parsing shares the usual sets, keeps an input with no outputs, and
    /// sorts and deduplicates several; printing gives them in byte order.
    #[test]
    fn aterm_round_trip() {
        let store = StoreDir::default();
        let text = |lists: [&str; 5]| {
            let inputs: Vec<String> = lists
                .iter()
                .enumerate()
                .map(|(i, list)| {
                    let digit = char::from_digit(i as u32, 10).unwrap();
                    format!(r#"("/nix/store/{}",[{list}])"#, input(digit))
                })
                .collect();
            format!(
                r#"Derive([("out","","","")],[{}],[],"x","x",[],[("out","")])"#,
                inputs.join(",")
            )
        };
        let sorted = text([
            r#""out""#,
            r#""out""#,
            "",
            r#""Z","dev","dev-2","out""#,
            r#""dev""#,
        ]);
        let drv = Derivation::parse(&store, &sorted, "x", XpSettings::NONE).unwrap();
        assert_eq!(drv.outputs[b"out".as_slice()], DerivationOutput::Deferred);
        let names = |digit| &drv.input_drvs[&input(digit)];
        assert!(same_set(names('0'), names('1')));
        assert!(same_set(names('0'), &OutputNames::from_iter(["out"])));
        assert!(same_set(names('4'), &OutputNames::from_iter(["dev"])));
        assert!(names('2').is_empty());
        assert_eq!(**names('3'), plain(&["Z", "dev", "dev-2", "out"]));
        assert_eq!(drv.to_aterm(&store).unwrap(), sorted.as_bytes());

        let unsorted = text([
            r#""out","out""#,
            r#""out""#,
            "",
            r#""out","dev-2","Z","dev","out""#,
            r#""dev""#,
        ]);
        let again = Derivation::parse(&store, &unsorted, "x", XpSettings::NONE).unwrap();
        assert_eq!(again, drv);
        assert_eq!(again.to_aterm(&store).unwrap(), sorted.as_bytes());
    }

    #[test]
    fn a_derivations_own_output_names_are_shared_too() {
        let mut drv = Derivation::default();
        assert!(drv.output_names().is_empty());
        drv.outputs.insert("out".into(), DerivationOutput::Deferred);
        assert!(same_set(
            &drv.output_names(),
            &OutputNames::from_iter(["out"])
        ));
        drv.outputs.insert("dev".into(), DerivationOutput::Deferred);
        assert_eq!(*drv.output_names(), plain(&["dev", "out"]));
    }
}
