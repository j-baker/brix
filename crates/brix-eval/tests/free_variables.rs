//! Evaluation with the collector's check of free variables switched on
//! (`Config::check_free_variables`): collections clear each variable that no live
//! code asked for, even if its value lives. A variable missing from a free set
//! then fails the test that reads it, rather than hiding behind whatever else
//! holds the value. Minor and major collections find out in different ways what
//! is asked for, so each kind is checked without the other, and then both mixed.
//!
//! brix-eval-parallel runs the same tests on its own build of the evaluator.

#[path = "common/cases.rs"]
mod cases;

use std::fmt::Write;
use std::path::Path;
use std::sync::{Arc, Mutex};

use brix_eval::image::writer::CompileOptions;
use brix_eval::image::{compile_tree, Image};
use brix_eval::managed_api::{GcConfig, GcEvaluator, GcValue, GcView};
use brix_eval::{Arena, Config, Evaluator, Host, PruneEnvironments};
use brix_store::{CanonPath, FsAccessor, MemoryAccessor, MountedAccessor, SourceAccessor};
use bstr::{BString, ByteSlice};

/// Directories mounted read-only, and a log of what evaluation prints.
struct Files {
    root: Arc<dyn SourceAccessor>,
    mounts: Vec<CanonPath>,
    log: Mutex<Vec<u8>>,
}

impl Files {
    fn new(mounts: &[(&str, &Path)]) -> Self {
        let mut root = MountedAccessor::new(Arc::new(MemoryAccessor::new()));
        let paths: Vec<_> = mounts
            .iter()
            .map(|(at, directory)| {
                let at = CanonPath::new(at).unwrap();
                root.mount(at.clone(), Arc::new(FsAccessor::new(directory)));
                at
            })
            .collect();
        Self {
            root: Arc::new(root),
            mounts: paths,
            log: Mutex::default(),
        }
    }
}

impl Host for Files {
    fn root_accessor(&self) -> Arc<dyn SourceAccessor> {
        self.root.clone()
    }
    fn allowed_paths(&self) -> Vec<CanonPath> {
        self.mounts.clone()
    }
    fn log(&self, text: &[u8]) {
        let mut log = self.log.lock().unwrap();
        log.extend_from_slice(text);
        log.push(b'\n');
    }
}

/// How environments are collected.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Environments {
    Whole,
    Pruned,
    Checked(Collections),
}

/// The collections of an evaluation that checks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Collections {
    Majors,
    Minors,
    Mixed,
    /// As `Mixed`, in a program so large that the number of its code does not fit
    /// in a cell, which each thunk and function keeps in an object of its own then.
    MixedInLargeProgram,
}

const MIXED: Environments = Environments::Checked(Collections::Mixed);
const LARGE_PROGRAM: Environments = Environments::Checked(Collections::MixedInLargeProgram);
const CHECKED: [Environments; 4] = [
    Environments::Checked(Collections::Majors),
    Environments::Checked(Collections::Minors),
    MIXED,
    LARGE_PROGRAM,
];

fn config(environments: Environments) -> Config {
    Config {
        max_call_depth: 256,
        prune_environments: match environments {
            Environments::Whole => PruneEnvironments::Never,
            // The check makes every collection a major one then.
            Environments::Checked(Collections::Majors) => PruneEnvironments::InMajors,
            _ => PruneEnvironments::Always,
        },
        check_free_variables: matches!(environments, Environments::Checked(_)),
        first_node: if environments == LARGE_PROGRAM {
            1 << 27
        } else {
            0
        },
        ..Config::default()
    }
}

/// An evaluator that collects whenever it has allocated `gc.threshold_bytes`,
/// with the kinds of collections `environments` names.
fn start<'a>(
    evaluator: Evaluator<'a>,
    environments: Environments,
    gc: GcConfig,
) -> GcEvaluator<'a> {
    if environments != Environments::Checked(Collections::Minors) {
        return GcEvaluator::new(evaluator, gc).unwrap();
    }
    let gc = GcConfig {
        // How large the old generation may get before a minor collection turns
        // into a major one. The first collection too waits for it.
        threshold_bytes: 1 << 40,
        steady_threshold_bytes: Some(gc.threshold_bytes),
        ..gc
    };
    let mut evaluator = GcEvaluator::new(evaluator, gc).unwrap();
    evaluator.collect_minor().unwrap();
    evaluator
}

/// Checks that the collections were those asked for, and returns how many
/// variables they cleared.
fn cleared(evaluator: &GcEvaluator<'_>, environments: Environments) -> usize {
    let stats = evaluator.gc_stats();
    match environments {
        Environments::Whole => assert_eq!(stats.pruned_fields, 0),
        Environments::Pruned | MIXED | LARGE_PROGRAM => {}
        Environments::Checked(Collections::Majors) => assert_eq!(stats.minor_collections, 0),
        Environments::Checked(Collections::Minors) => assert_eq!(stats.major_collections, 0),
    }
    stats.pruned_fields
}

/// What a walk over a value shows, and what evaluating it logged.
type Outcome = (String, Vec<u8>);

/// How many values of each source a walk looks at, and how deep.
const WALK_VALUES: usize = 150;
const WALK_DEPTH: usize = 6;

/// The collection before a walk's next step. `turn` counts the steps.
fn collect(evaluator: &mut GcEvaluator<'_>, environments: Environments, turn: usize) {
    let minor = match environments {
        Environments::Checked(Collections::Minors) => true,
        MIXED | LARGE_PROGRAM => turn % 4 != 0,
        _ => false,
    };
    if minor {
        evaluator.collect_minor()
    } else {
        evaluator.collect()
    }
    .unwrap();
}

/// Forces `value` and what is in it, one value at a time with a collection
/// before each, and calls the functions it finds.
///
/// Running code keeps its whole environment, and with it those of all enclosing
/// code. A variable its set lacks is only missed once all of that has returned
/// and a collection has come before the closure's turn. `deepSeq` and the
/// printers force one value right after another, and would hide it.
fn walk(
    evaluator: &mut GcEvaluator<'_>,
    environments: Environments,
    value: &GcValue,
    arguments: &[GcValue],
    depth: usize,
    left: &mut usize,
    out: &mut String,
) {
    if *left == 0 || depth == WALK_DEPTH {
        return;
    }
    *left -= 1;
    collect(evaluator, environments, *left);
    let indent = depth * 2;
    if let Err(error) = evaluator.force(value) {
        writeln!(out, "{:indent$}error: {}", "", error.render(true)).unwrap();
        return;
    }
    let mut children = Vec::new();
    let shown = match evaluator.view(value).unwrap() {
        GcView::Int(n) => n.to_string(),
        GcView::Float(n) => n.to_string(),
        GcView::Bool(b) => b.to_string(),
        GcView::Null => "null".to_owned(),
        GcView::String(string) => format!("{:?}", string.bytes().as_bstr()),
        GcView::Path { bytes, .. } => bytes.as_bstr().to_string(),
        GcView::List(list) => {
            children.extend((0..list.len()).map(|i| (i.to_string(), list.get(i).unwrap())));
            format!("list of {}", list.len())
        }
        GcView::Attrs(attrs) => {
            children.extend(
                attrs
                    .iter()
                    .map(|(name, value)| (name.as_bstr().to_string(), value)),
            );
            format!("set of {}", attrs.len())
        }
        GcView::Function => "function".to_owned(),
        GcView::Thunk | GcView::Blackhole | GcView::Failed(_) => panic!("a value was forced"),
    };
    let function = shown == "function";
    writeln!(out, "{:indent$}{shown}", "").unwrap();
    for (name, child) in children {
        writeln!(out, "{:indent$}{name}:", "").unwrap();
        walk(
            evaluator,
            environments,
            &child,
            arguments,
            depth + 1,
            left,
            out,
        );
    }
    if function {
        for argument in arguments {
            collect(evaluator, environments, *left);
            writeln!(out, "{:indent$}called:", "").unwrap();
            match evaluator.apply(value, argument) {
                Ok(result) => {
                    let depth = depth + 1;
                    walk(
                        evaluator,
                        environments,
                        &result,
                        arguments,
                        depth,
                        left,
                        out,
                    );
                }
                Err(error) => {
                    writeln!(out, "{:indent$}error: {}", "", error.render(true)).unwrap();
                }
            }
        }
    }
}

/// What happened during an evaluation that must not show.
struct Work {
    /// Files served from an image.
    image_modules: u64,
    /// Variables that collections cleared.
    cleared: usize,
}

fn evaluate(
    host: &Files,
    environments: Environments,
    gc: GcConfig,
    source: &str,
    image: Option<&Arc<Image>>,
    mut values: usize,
) -> (Outcome, Work) {
    let arena = Arena::new();
    let evaluator = Evaluator::new(&arena, config(environments), host);
    if let Some(image) = image {
        evaluator
            .register_image(CanonPath::new("/pwd/lang").unwrap(), image.clone())
            .unwrap();
    }
    let mut evaluator = start(evaluator, environments, gc);
    let arguments = ["{ }", "1"].map(|source| evaluator.eval_str(source.as_bytes(), "/").unwrap());
    let mut out = String::new();
    match evaluator.eval_str(source.as_bytes(), "/pwd/lang") {
        Ok(value) => walk(
            &mut evaluator,
            environments,
            &value,
            &arguments,
            0,
            &mut values,
            &mut out,
        ),
        Err(error) => out = error.render(true).to_string(),
    }
    let log = std::mem::take(&mut *host.log.lock().unwrap());
    let work = Work {
        image_modules: evaluator.services().stats().image_modules.get(),
        cleared: cleared(&evaluator, environments),
    };
    ((out, log), work)
}

/// Runs `f` on a thread with a deep stack, as the language corpus needs.
fn with_deep_stack(f: impl FnOnce() + Send + 'static) {
    std::thread::Builder::new()
        .stack_size(1 << 30)
        .spawn(f)
        .unwrap()
        .join()
        .unwrap();
}

/// How many variables each kind of check in [`CHECKED`] cleared. One that
/// cleared nothing checked nothing.
#[derive(Default)]
struct Cleared([usize; 4]);

impl Cleared {
    fn add(&mut self, other: Self) {
        for (total, cleared) in self.0.iter_mut().zip(other.0) {
            *total += cleared;
        }
    }

    #[track_caller]
    fn assert_some(&self) {
        for (environments, &cleared) in CHECKED.iter().zip(&self.0) {
            assert!(cleared > 0, "{environments:?} cleared nothing");
        }
    }
}

/// Evaluates `source` with whole environments and without, and returns what the
/// strict checks cleared.
fn compare(host: &Files, gc: GcConfig, source: &str) -> Cleared {
    compare_values(host, gc, source, WALK_VALUES)
}

fn compare_values(host: &Files, gc: GcConfig, source: &str, values: usize) -> Cleared {
    compare_with_image(host, gc, source, None, values).0
}

/// [`compare_values`], and if there is an image, the mixed check once more with
/// the files coming from that. Returns what the strict checks did from source
/// and from the image: without free-variable sets for an image's files, the
/// second would clear nothing and prove nothing.
fn compare_with_image(
    host: &Files,
    gc: GcConfig,
    source: &str,
    image: Option<&Arc<Image>>,
    values: usize,
) -> (Cleared, Option<Work>) {
    let (expected, _) = evaluate(host, Environments::Whole, gc, source, None, values);
    let (pruned, _) = evaluate(host, Environments::Pruned, gc, source, None, values);
    assert_eq!(pruned, expected, "pruned: {source}");
    let check = |environments, image| {
        let (checked, work) = evaluate(host, environments, gc, source, image, values);
        let from = if image.is_some() { "image" } else { "source" };
        assert_eq!(checked, expected, "{environments:?}, from {from}: {source}");
        work
    };
    (
        Cleared(CHECKED.map(|environments| check(environments, None).cleared)),
        image.map(|image| check(MIXED, Some(image))),
    )
}

/// Collects every few hundred objects.
fn often() -> GcConfig {
    GcConfig {
        workers: 1,
        threshold_bytes: 16 << 10,
        chunk_bytes: 1024,
        ..GcConfig::default()
    }
}

#[test]
fn expressions_read_only_their_free_variables() {
    with_deep_stack(|| {
        let functional = brix_testutil::nix_src().join("tests/functional");
        let host = Files::new(&[("/pwd", &functional)]);
        let mut cleared = Cleared::default();
        for source in cases::DIFFERENTIAL_CASES {
            if !source.contains("{src}") && !source.contains("{tree}") {
                cleared.add(compare(&host, often(), source));
            }
        }
        cleared.assert_some();
    });
}

/// A collection before every allocation leaves no moment at which a variable
/// could be missing unnoticed. But it promotes each environment while the code
/// that made it runs, and so needs all of it: minor collections only find
/// something to clear if they come later.
fn at_each_allocation_and_often() -> [GcConfig; 2] {
    [true, false].map(|stress| GcConfig { stress, ..often() })
}

#[test]
fn every_kind_of_scope_survives_a_collection_at_each_allocation() {
    const SOURCES: &[&str] = &[
        "let f = a: b: { x ? a, y ? x + b }@args: args // { inherit x y; }; in f 1 2 { y = 5; } // f 3 4 { }",
        "rec { a = b + 1; b = c.d; c = rec { d = 1; e = a + d; }; }",
        "let s = { p = 1; q = 2; }; in rec { inherit (s) p q; inherit s; r = p + q + s.p; }",
        "with { a = 1; b = 2; }; with { b = 3; }; let c = a + b; in [ a b c (x: a + b + x) ]",
        "let w = { a = 1; }; in map (x: with w; with { b = x; }; { inherit a b; c = a + b; }) [ 1 2 3 ]",
        "rec { __overrides = { b = 10; }; a = b + 1; b = 2; c = a + b; }",
        "let n = \"k\"; in rec { ${n} = v; v = 3; \"${n}2\" = v + 1; }",
        "let fix = f: let x = f x; in x; in fix (self: { a = 1; b = self.a + 1; c = [ self.b self.a ]; })",
        "let f = { a, b ? a + 1, ... }@args: if args ? c then b else a + b; in [ (f { a = 1; }) (f { a = 1; c = 2; }) ]",
        "builtins.foldl' (acc: x: acc ++ [ (acc: acc + x) ]) [ ] [ 1 2 3 ]",
        "let a = 1; in assert a == 1; if a == 1 then { inherit a; } else throw \"no\"",
        "builtins.scopedImport { extra = 41; } ./lib.nix",
        "let big = builtins.genList (i: i) 20; n = builtins.length big; in { keep = n + 1; also = builtins.elemAt big 3; }",
        "let x = throw \"kept lazy\"; f = y: 1; in f x + f (throw \"also\")",
    ];
    let functional = brix_testutil::nix_src().join("tests/functional");
    let host = Files::new(&[("/pwd", &functional)]);
    let mut cleared = Cleared::default();
    for source in SOURCES {
        for gc in at_each_allocation_and_often() {
            cleared.add(compare(&host, gc, source));
        }
    }
    cleared.assert_some();
}

#[test]
fn a_scoped_import_reads_its_scope_after_collections() {
    let directory = tempfile::tempdir().unwrap();
    std::fs::write(
        directory.path().join("scoped.nix"),
        "{ now = given + 1; later = x: with other; given + y + x; nested = let z = given; in _: z; }",
    )
    .unwrap();
    let host = Files::new(&[("/scoped", directory.path())]);
    let source = "let set = builtins.scopedImport { given = 1; other = { y = 10; }; unused = throw \"unused\"; } /scoped/scoped.nix;
        in [ set.now (set.later 100) (set.nested null) ]";
    let mut cleared = Cleared::default();
    for gc in at_each_allocation_and_often() {
        cleared.add(compare(&host, gc, source));
    }
    cleared.assert_some();
    let ((result, _), _) = evaluate(&host, MIXED, often(), source, None, WALK_VALUES);
    assert_eq!(result, "list of 3\n0:\n  2\n1:\n  111\n2:\n  1\n");
}

/// Corpus files that hold on to a list of 100 000 elements. Collecting that every
/// few kilobytes, or for each of many values, would take minutes.
const LARGE: &[&str] = &[
    "eval-fail-deepseq-stack-overflow.nix",
    "eval-fail-derivation-structuredAttrs-stack-overflow.nix",
    "eval-fail-toJSON-stack-overflow.nix",
];

#[test]
fn the_language_corpus_reads_only_its_free_variables() {
    with_deep_stack(|| {
        let functional = brix_testutil::nix_src().join("tests/functional");
        let host = Files::new(&[("/pwd", &functional)]);
        let mut names: Vec<String> = std::fs::read_dir(functional.join("lang"))
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .filter(|name| name.starts_with("eval-") && name.ends_with(".nix"))
            .collect();
        names.sort();
        assert!(names.len() > 200, "only {} corpus files", names.len());
        let image = {
            let arena = Arena::new();
            let evaluator = Evaluator::new(&arena, config(MIXED), &host);
            let context = evaluator.image_compile_context();
            let bytes = compile_tree(
                &FsAccessor::new(functional.join("lang")),
                &CanonPath::root(),
                context,
                &CompileOptions::default(),
            )
            .unwrap();
            Arc::new(Image::open(bytes, Some(&context.fingerprint)).unwrap())
        };
        let (mut linked, mut cleared) = (0, 0);
        let mut unchecked = Vec::new();
        for name in names {
            let (threshold_bytes, values) = if LARGE.contains(&name.as_str()) {
                (4 << 20, 4)
            } else {
                (often().threshold_bytes, WALK_VALUES)
            };
            let gc = GcConfig {
                threshold_bytes,
                ..often()
            };
            // Code from a compiled image has its sets computed when it is loaded,
            // like any other.
            let source = format!("import /pwd/lang/{name}");
            let (from_source, from_image) =
                compare_with_image(&host, gc, &source, Some(&image), values);
            let from_image = from_image.unwrap();
            if from_image.image_modules > 0 {
                linked += from_image.image_modules;
                cleared += from_image.cleared;
                // The mixed check is the last one.
                if from_source.0[2] > 0 && from_image.cleared == 0 {
                    unchecked.push(name);
                }
            }
        }
        assert!(
            unchecked.is_empty(),
            "variables are cleared from source but not from the image: {unchecked:?}"
        );
        assert!(linked > 200, "only {linked} modules came from the image");
        assert!(cleared > 0, "the check cleared nothing from the image");
    });
}

/// The library's fix points, `with`s and curried functions, called after
/// everything around them has returned.
#[test]
fn the_nixpkgs_library_reads_only_its_free_variables() {
    with_deep_stack(|| {
        let host = Files::new(&[("/nixpkgs", Path::new(brix_testutil::nixpkgs()))]);
        let gc = GcConfig {
            threshold_bytes: 1 << 20,
            ..GcConfig::default()
        };
        for source in [
            "let lib = import /nixpkgs/lib; in { inherit (lib) fixedPoints lists strings attrsets options types; }",
            "let lib = import /nixpkgs/lib; in lib.evalModules { modules = [ ({ config, lib, ... }: with lib; {
               options.a = mkOption { type = types.int; default = 1; };
               options.b = mkOption { type = types.listOf types.int; };
               config.b = mkIf (config.a == 1) [ config.a 2 ]; }) ]; }",
        ] {
            compare_values(&host, gc, source, 400).assert_some();
        }
    });
}

/// Real code at scale: the standard environment's bootstrap, fix points and
/// overrides, with several collector threads.
#[test]
fn nixpkgs_reads_only_its_free_variables() {
    with_deep_stack(|| {
        let host = Files::new(&[("/nixpkgs", Path::new(brix_testutil::nixpkgs()))]);
        let source = "let pkgs = import /nixpkgs { system = \"x86_64-linux\"; config = { }; overlays = [ ]; };
            in map (p: p.drvPath) [ pkgs.hello pkgs.python3 pkgs.git ]";
        let gc = GcConfig {
            workers: 4,
            threshold_bytes: 8 << 20,
            ..GcConfig::default()
        };
        let evaluate = |environments| {
            let arena = Arena::new();
            let config = Config {
                max_call_depth: 10_000,
                ..config(environments)
            };
            let evaluator = Evaluator::new(&arena, config, &host);
            let mut evaluator = start(evaluator, environments, gc);
            let value = evaluator
                .eval_str(source.as_bytes(), "/")
                .unwrap_or_else(|error| panic!("{}", error.render(true)));
            let json = evaluator
                .to_json(&value)
                .unwrap_or_else(|error| panic!("{}", error.render(true)));
            let cleared = cleared(&evaluator, environments);
            assert!(cleared > 0 || environments == Environments::Whole);
            if environments == MIXED {
                let stats = evaluator.gc_stats();
                assert!(stats.minor_collections > 0 && stats.major_collections > 0);
            }
            BString::from(json)
        };
        let expected = evaluate(Environments::Whole);
        assert!(expected.starts_with(b"[\"/nix/store/"), "{expected}");
        assert_eq!(evaluate(Environments::Pruned), expected);
        for environments in CHECKED {
            assert_eq!(evaluate(environments), expected, "{environments:?}");
        }
    });
}

/// What the whole thing is for.
#[test]
fn a_finished_variable_is_freed_unless_a_thunk_reads_it() {
    let host = Files::new(&[]);
    let held = |environments, body: &str, expected: &str| {
        let arena = Arena::new();
        let evaluator = Evaluator::new(&arena, config(environments), &host);
        let mut evaluator = GcEvaluator::new(evaluator, GcConfig::default()).unwrap();
        let source = format!(
            "let big = builtins.genList (i: [ i ]) 50000;
                 sum = builtins.foldl' (a: b: a + builtins.head b) 0 big;
             in builtins.seq sum {{ thunk = {body}; }}"
        );
        let set = evaluator.eval_str(source.as_bytes(), "/").unwrap();
        evaluator.collect().unwrap();
        let bytes = evaluator.heap_bytes();
        // The thunk still has all it needs.
        let value = evaluator.get_attr(&set, b"thunk").unwrap().unwrap();
        assert_eq!(evaluator.to_json(&value).unwrap(), expected.as_bytes());
        bytes
    };
    let sum = (0..50_000u64).sum::<u64>();
    let only_sum = ("sum + 1", (sum + 1).to_string());
    let reads_big = ("builtins.length big + 1", "50001".to_owned());
    // Each of the list's elements takes at least a cell and a list of one, of 8
    // bytes each.
    const BIG: usize = 50_000 * 16;
    for (environments, (body, expected), keeps) in [
        (Environments::Whole, &only_sum, true),
        (Environments::Pruned, &only_sum, false),
        (MIXED, &only_sum, false),
        (Environments::Pruned, &reads_big, true),
        (MIXED, &reads_big, true),
    ] {
        let bytes = held(environments, body, expected);
        assert_eq!(
            bytes > BIG,
            keeps,
            "{environments:?} `{body}` holds {bytes} bytes"
        );
    }
}
