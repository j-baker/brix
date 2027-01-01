//! Attributes do not have positions: their set knows which pieces of the program
//! they come from, and a position is looked up there when it is asked for. That must
//! show the positions Nix shows, however a set was made, whether its code comes from
//! source or from an image, and after any number of collections. It also must not
//! matter how much code and how many sources were loaded before, except that files
//! beyond the limit for sources have no positions.

mod common;

use std::path::Path;
use std::sync::Arc;

use brix_eval::image::writer::CompileOptions;
use brix_eval::image::{compile_tree, Image, ImageAccessor, ImageCompileContext};
use brix_eval::managed_api::{GcConfig, GcEvaluator};
use brix_eval::{Arena, Config, Evaluator, SrcPos};
use brix_store::{CanonPath, FsAccessor};
use bstr::ByteSlice;
use common::{Format, Outcome, TestHost};

/// Sets made in every way there is. Positions in strings given on the command line
/// are not shown, so this is a file.
const SETS: &str = r#"let
  dynamic = "dynamic";
  from = { inherited = 1; also = 2; };
  plain = {
    a = 1;
      b = 2; c = 3;
    "quoted name" = 4;
  };
  other = {
    b = "other";
    d = "other";
  };
  none = null;
  names = n: builtins.genList (i: "n${toString i}") n;
  # Each name is defined by a set of its own, at the same place.
  one = name: { ${name} = name; };
  many = n: builtins.foldl' (all: name: all // one name) { } (names n);
  generated = n: builtins.listToAttrs (map (name: { inherit name; value = name; }) (names n));
  large = import ./large.nix;
  function = { first, second ? 1,
    third ? 2 }@all: all;
in rec {
  inherit plain other large;
  empty = { };
  inherits = { inherit dynamic; inherit (from) inherited
    also; };
  one-dynamic = { a = 1; ${dynamic} = 2; };
  several-dynamic = { a = 1; ${dynamic} = 2; ${"x" + "y"} = 3;
    "${"z"}" = 4; ${none} = 5; };
  only-null = { ${none} = 1; a = 2; };
  nested = { a.b.c = 1; a.b.d = 2; a.${dynamic} = 3; x = { y = 1; }; x.z = 2; };
  recursive = rec { a = 1; b = a; inherit (from) also; ${dynamic} = b; };
  overrides = rec { a = 1; b = a; __overrides = { b = 2; c = 3; }; };
  arguments = builtins.functionArgs function;
  called = function { first = 1; second = 2; third = 3; };
  listed = builtins.listToAttrs [
    { name = "x"; value = 1; }
    { value = 2; name = "y"; }
    { inherit (plain) a; name = "z"; value = 3; }
    { name = "x"; value = 4; }
  ];
  generated-few = generated 5;
  generated-many = generated 150;
  mapped = builtins.mapAttrs (name: value: value) plain;
  mapped-large = builtins.mapAttrs (name: value: value) large;
  removed = removeAttrs plain [ "b" "missing" ];
  removed-all = removeAttrs plain (builtins.attrNames plain);
  intersected = builtins.intersectAttrs other plain;
  zipped = builtins.zipAttrsWith (name: values: values) [ plain other ];
  grouped = builtins.groupBy (x: x) [ "a" "b" ];
  caught = builtins.tryEval 1;
  parsed = builtins.fromJSON ''{"a": 1, "b": {"c": 2}}'';
  updated = plain // other;
  updated-twice = plain // other // { a = "last"; };
  updated-empty = plain // { };
  empty-updated = { } // plain;
  updated-mapped = plain // builtins.mapAttrs (name: value: value) other;
  updated-listed = listed // plain // one-dynamic // several-dynamic;
  many-sources = many 40;
  too-many-for-one-block = many 200;
  many-literals = plain // other // from // inherits // nested // arguments // listed
    // { l1 = 1; } // { l2 = 1; } // { l3 = 1; } // { l4 = 1; } // { l5 = 1; } // { l6 = 1; }
    // { l7 = 1; }
    // { l8 = 1; } // { l9 = 1; } // { l10 = 1; } // { l11 = 1; } // { l12 = 1; };
  large-updated = large // plain // { name7 = "new"; name250 = "new"; };
  large-swapped = plain // large;
  large-removed = removeAttrs large [ "name0" "name100" "name299" ];
  large-intersected = builtins.intersectAttrs large (large // { name3 = 3; });
  large-filtered = removeAttrs large (builtins.genList (i: "name${toString (i + 3)}") 290);
  large-generated = large // generated 100 // many 30;
}
"#;

const POSITIONS: &str = r#"let
  show = name: set: {
    ${name} = builtins.mapAttrs (attr: value: builtins.unsafeGetAttrPos attr set) set;
    "${name} missing" = builtins.unsafeGetAttrPos "no such attribute" set;
  };
  sets = import ./sets.nix;
in
builtins.foldl' (all: name: all // show name sets.${name}) (show "sets" sets)
  (builtins.attrNames (removeAttrs sets [ "caught" ]))
"#;

/// Errors that show positions of attributes.
const ERRORS: &[&str] = &[
    "{ a = throw \"boom\"; }.a",
    "let s = {\n  a.b = throw \"boom\"; }; in s.a.b",
    "let s = {\n  a = throw \"boom\"; }; in s.a.b",
    "let s = {\n  a = throw \"boom\"; }; in s.a.b or 1",
    "let s = { a = 1; } // {\n  ${\"b\"} = throw \"boom\"; }; in s.b",
    "let s = { a = 1; } // {\n  ${\"b\"} = throw \"boom\";\n ${\"c\"} = 1; }; n = \"b\"; in s.${n}",
    "let s = {\n  a = 1; }; in s.b",
    "let s = {\n  a = 1; }; in s.a.b",
    "let x = {\n a = throw \"boom\"; }; s = {\n inherit (x) a; }; in s.a",
    "let s = removeAttrs {\n  a = throw \"boom\"; b = 1; } [ \"b\" ]; in s.a",
    "let s = builtins.mapAttrs (n: v: throw n) {\n  a = 1; }; in s.a",
    "let s = builtins.listToAttrs [ { name = \"a\";\n  value = throw \"boom\"; } ]; in s.a",
    "builtins.toJSON {\n  a = {\n    b = throw \"boom\"; }; }",
    "builtins.deepSeq {\n  a = {\n    b = throw \"boom\"; }; } 1",
    "builtins.toXML ({ b = 1; } // {\n  a = throw \"boom\"; })",
    "{\n  a = { b = throw \"boom\"; }; }",
    "({ a, b }: a) {\n  a = 1; }",
    "({ a }: a) {\n  a = 1;\n  b = 2; }",
    "let s = {\n  a = 1;\n  a = 2; }; in s",
    "{ ${\"a\"} = 1;\n  ${\"a\"} = 2; }",
    "derivation {\n  name = throw \"boom\"; builder = \"b\"; system = \"s\"; }",
    "derivation ({ name = \"n\"; builder = \"b\"; system = \"s\"; } // {\n  extra = throw \"boom\"; })",
    "(import ./large.nix // {\n  name7 = throw \"boom\"; }).name7",
    "(import ./failing.nix).name9",
];

fn large_set(value: impl Fn(u32) -> String) -> String {
    let attrs = (0..300).map(|i| format!("  name{i} = {};\n", value(i)));
    format!("{{\n{}}}\n", attrs.collect::<String>())
}

fn fixture() -> tempfile::TempDir {
    let dir = tempfile::tempdir().expect("create a directory");
    let write = |name: &str, text: &str| {
        std::fs::write(dir.path().join(name), text).expect("write a fixture");
    };
    write("sets.nix", SETS);
    write("positions.nix", POSITIONS);
    write("large.nix", &large_set(|i| i.to_string()));
    write("failing.nix", &large_set(|i| format!("throw \"boom {i}\"")));
    for (index, error) in ERRORS.iter().enumerate() {
        write(&format!("error{index}.nix"), error);
    }
    dir
}

fn compile(dir: &Path, context: &ImageCompileContext) -> Arc<Image> {
    let root = CanonPath::root();
    let options = CompileOptions::default();
    let bytes = compile_tree(&FsAccessor::new(dir), &root, context, &options).expect("compiles");
    Arc::new(Image::open(bytes, Some(&context.fingerprint)).expect("opens"))
}

#[derive(Clone, Copy, Debug)]
struct Setup {
    /// Whether the files come from a compiled image.
    image: bool,
    stress: bool,
    first_node: u32,
}

/// From this number on, a position cannot name the expression that defines an
/// attribute, and attributes have exact positions instead.
const TOO_MANY_NODES: u32 = 1 << 30;

/// Collecting all the time is slow, and has nothing to do with node numbers.
fn setups() -> impl Iterator<Item = Setup> {
    [(0, false), (0, true), (TOO_MANY_NODES, false)]
        .into_iter()
        .flat_map(|(first_node, stress)| {
            [false, true].map(|image| Setup {
                image,
                stress,
                first_node,
            })
        })
}

fn evaluate(dir: &Path, setup: Setup, expr: &str) -> Outcome {
    evaluate_within(dir, setup, Config::default().position_space, expr)
}

/// The JSON of `expr` and the errors it causes, when only `position_space` bytes
/// of source can have positions.
fn evaluate_within(dir: &Path, setup: Setup, position_space: u32, expr: &str) -> Outcome {
    let Setup {
        image,
        stress,
        first_node,
    } = setup;
    let source = Arc::new(FsAccessor::new(dir));
    let config = Config {
        show_trace: true,
        eval_cores: 0,
        first_node,
        position_space,
        ..Config::default()
    };
    let arena = Arena::new();
    let empty = TestHost::new(&[]);
    let context = Evaluator::new(&arena, config.clone(), &empty)
        .image_compile_context()
        .clone();
    let image = image.then(|| compile(dir, &context));
    let host = match &image {
        Some(image) => {
            let tree = ImageAccessor::new(image.clone()).with_fallback(source);
            TestHost::with_accessors(
                &[("/pwd", common::shown_as("/pwd", Arc::new(tree)))],
                &["/pwd"],
            )
        }
        None => TestHost::new(&[("/pwd", dir)]),
    };
    let legacy = Evaluator::new(&arena, config, &host);
    if let Some(image) = image {
        legacy
            .register_image(CanonPath::new("/pwd").unwrap(), image)
            .expect("the image fits the evaluator");
    }
    let gc = GcConfig {
        workers: 0,
        stress,
        steady_threshold_bytes: None,
        threshold_bytes: 64 << 10,
        ..GcConfig::default()
    };
    let mut evaluator = GcEvaluator::new(legacy, gc).unwrap();
    let result = evaluator
        .eval_str(expr.as_bytes(), b"/pwd")
        .and_then(|value| {
            evaluator.collect()?;
            evaluator.to_json_with_options(&value, SrcPos::NONE, true)
        });
    let (stdout, error) = match result {
        Ok(mut json) => {
            json.push(b'\n');
            (json, None)
        }
        Err(error) => (Vec::new(), Some(error)),
    };
    let mut stderr = host.take_stderr();
    if let Some(error) = &error {
        let text = brix_eval::filter_ansi_escapes(&error.render(true), true, usize::MAX);
        stderr.extend_from_slice(&text);
        stderr.push(b'\n');
    }
    Outcome {
        stdout: stdout.into(),
        stderr,
        ok: error.is_none(),
    }
}

fn nix(dir: &Path, expr: &str) -> Outcome {
    common::run_nix_expr(expr, dir, Format::Json, &common::NIX_READS_CWD, false)
}

fn compare(dir: &Path, expr: &str) -> Result<(), String> {
    let theirs = nix(dir, expr);
    for setup in setups() {
        let what = format!("{expr} ({setup:?})");
        common::same_outcome(&what, &evaluate(dir, setup, expr), &theirs)?;
    }
    Ok(())
}

fn json(outcome: &Outcome) -> serde_json::Value {
    assert!(outcome.ok, "{}", outcome.stderr);
    serde_json::from_slice(&outcome.stdout).expect("JSON")
}

#[test]
fn every_kind_of_set_has_the_positions_nix_shows() {
    let dir = fixture();
    let expr = "import ./positions.nix";
    let theirs = nix(dir.path(), expr);
    assert!(theirs.ok, "{}", theirs.stderr);
    let shown = theirs.stdout.find_iter("\"line\":").count();
    assert!(shown > 2000, "only {shown} attributes have positions");
    let theirs = json(&theirs);
    for setup in setups() {
        let ours = json(&evaluate(dir.path(), setup, expr));
        for (name, positions) in theirs.as_object().expect("a set") {
            assert_eq!(&ours[name], positions, "{name} ({setup:?})");
        }
        assert_eq!(ours, theirs);
    }
}

#[test]
fn errors_show_the_positions_nix_shows() {
    let dir = fixture();
    let cases: Vec<_> = (0..ERRORS.len())
        .flat_map(|index| {
            [
                format!("import ./error{index}.nix"),
                ERRORS[index].to_owned(),
            ]
        })
        .collect();
    common::compare_all("attribute positions", &cases, |case| {
        compare(dir.path(), case)
    });
}

/// Without room for any position, every set and every error is as it would be, only
/// without positions.
#[test]
fn files_beyond_the_limit_have_no_positions() {
    fn forget(positions: &mut serde_json::Value) {
        for set in positions.as_object_mut().expect("a set").values_mut() {
            match set.as_object_mut() {
                Some(attributes) => attributes
                    .values_mut()
                    .for_each(|position| *position = serde_json::Value::Null),
                None => assert!(set.is_null(), "the position of a missing attribute"),
            }
        }
    }
    // The error itself, which comes after its traces.
    fn message(outcome: &Outcome) -> Option<String> {
        let mut lines = outcome.stderr.lines().map(|line| line.trim_ascii());
        let error = lines.rfind(|line| line.starts_with(b"error:"))?;
        Some(error.to_str_lossy().into_owned())
    }

    let dir = fixture();
    let expr = "import ./positions.nix";
    let mut expected = json(&nix(dir.path(), expr));
    forget(&mut expected);
    for setup in setups().filter(|setup| !setup.stress) {
        let ours = evaluate_within(dir.path(), setup, 0, expr);
        assert_eq!(json(&ours), expected, "{setup:?}");
        for (index, error) in ERRORS.iter().enumerate() {
            let expr = format!("import ./error{index}.nix");
            let ours = evaluate_within(dir.path(), setup, 0, &expr);
            let theirs = evaluate(dir.path(), setup, &expr);
            let what = format!("{error} ({setup:?}):\n{}", ours.stderr);
            assert_eq!(ours.ok, theirs.ok, "{what}");
            assert_eq!(message(&ours), message(&theirs), "{what}");
            // The parser takes positions from the text it is reading.
            let parser = message(&ours).is_some_and(|m| m.contains("already defined"));
            assert!(parser || !ours.stderr.contains_str(".nix:"), "{what}");
        }
    }
}

/// `scopedImport` loads its file each time, so that small programs reach the limit.
/// Files that still fit keep their positions.
#[test]
fn loading_files_past_the_limit_costs_only_their_positions() {
    let dir = tempfile::tempdir().expect("create a directory");
    let padding = "#".repeat(10_000);
    for (name, text) in [
        ("counted.nix", format!("one\n{padding}")),
        ("wide.nix", format!("{{ a = 1; }}\n{padding}")),
        ("small.nix", "{\n  a = 1; }".to_owned()),
    ] {
        std::fs::write(dir.path().join(name), text).expect("write a fixture");
    }
    let expr = r#"let
      position = file: builtins.unsafeGetAttrPos "a" (import file);
      count = n: builtins.foldl'
        (sum: i: sum + builtins.scopedImport { one = 1; } ./counted.nix) 0
        (builtins.genList (i: i) n);
    in builtins.deepSeq (count 40) {
      count = count 2;
      wide = position ./wide.nix;
      small = { inherit (position ./small.nix) line column; };
    }"#;
    for first_node in [0, TOO_MANY_NODES] {
        let setup = Setup {
            image: false,
            stress: false,
            first_node,
        };
        assert_eq!(
            json(&evaluate_within(dir.path(), setup, 100_000, expr)),
            serde_json::json!({
                "count": 2,
                "wide": null,
                "small": { "line": 2, "column": 3 },
            })
        );
    }
}
