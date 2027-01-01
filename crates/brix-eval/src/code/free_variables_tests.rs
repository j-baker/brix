use super::*;
use std::path::Path;

use bstr::ByteSlice;

use crate::compile::recording::{compile_recorded, Recording};
use crate::compile::{compile, StaticEnv};
use crate::ir::{self, BinOp, Code, Origin, Pos};
use crate::value::CodeId;
use crate::{Arena, Config, Evaluator, NullHost};

#[path = "../../tests/common/cases.rs"]
mod cases;

fn node(code: &LinkedCode<'_>, node: NodeId) -> GlobalNode {
    GlobalNode(code.node_base + node.0)
}

/// Loads `source`, which must compile, into `evaluator` and returns its sets.
fn analyse<'a>(
    evaluator: &Evaluator<'a>,
    source: &str,
    scope: Option<&[&str]>,
) -> (&'a LinkedCode<'a>, FreeVariables) {
    let expr = evaluator
        .parse_source(source.as_bytes(), b"/", &Origin::String)
        .unwrap();
    let scope = scope.map(|names| {
        let vars = names
            .iter()
            .enumerate()
            .map(|(slot, name)| (evaluator.intern(name.as_bytes()), slot as u32))
            .collect();
        StaticEnv::new(None, vars)
    });
    let code = evaluator
        .load(&expr, Origin::String, source.into(), scope.as_ref(), false)
        .unwrap_or_else(|error| panic!("{source}: {}", error.render(false)));
    let mut free = FreeVariables::default();
    free.update(&evaluator.loaded_code);
    assert_eq!(free.unknown_files(), 0, "{source}");
    (code, free)
}

fn lambda_body(code: &LinkedCode<'_>, node: NodeId) -> NodeId {
    match *code.node(node) {
        Node::Lambda(id) => code.lambda(id).body,
        other => panic!("not a function: {other:?}"),
    }
}

/// The needs of every node `select` picks, in the order the compiler made them.
fn needs_where(
    code: &LinkedCode<'_>,
    free: &FreeVariables,
    select: impl Fn(&Node) -> bool,
) -> Vec<(u32, Vec<(u32, u32)>)> {
    (0..code.nodes.len() as u32)
        .map(NodeId)
        .filter(|&id| select(code.node(id)))
        .map(|id| {
            let needs = free.needs(node(code, id)).expect("a known node");
            let variables = needs.variables.iter().map(|v| (v.frame, v.slot));
            (needs.depth, variables.collect())
        })
        .collect()
}

#[test]
fn every_kind_of_node_needs_what_it_and_its_children_read() {
    // Each expression is evaluated inside `a: b: c:`. Listed are those of the
    // three it can read, and no others.
    const CASES: &[(&str, &str)] = &[
        // Constants
        ("1", ""),
        ("1.5", ""),
        ("\"text\"", ""),
        ("/path", ""),
        ("__curPos", ""),
        // Variables, and the built-ins, which are always kept
        ("a", "a"),
        ("c", "c"),
        ("map", ""),
        ("builtins.map", ""),
        // Selection, with dynamic names and defaults
        ("a.x", "a"),
        ("a.x.y or b", "ab"),
        ("a.${b}.x", "ab"),
        ("a.\"x${b}\" or c", "abc"),
        ("a ? x", "a"),
        ("a ? x.${c}", "ac"),
        // Operators and control flow
        ("!b", "b"),
        ("-b", "b"),
        ("a + b", "ab"),
        ("a // c", "ac"),
        ("a == b && c", "abc"),
        ("\"${a} and ${c}\"", "ac"),
        ("/. + a", "a"),
        ("if a then b else c", "abc"),
        ("assert a; c", "ac"),
        // Lists and calls
        ("[ ]", ""),
        ("[ a 1 (b c) ]", "abc"),
        ("a b", "ab"),
        ("map a [ c ]", "ac"),
        // Sets: every kind of binding
        ("{ }", ""),
        ("{ x = a; y.z = b; }", "ab"),
        ("{ inherit a c; }", "ac"),
        ("{ inherit (a) x y; }", "a"),
        ("{ inherit (a) x; inherit (b) y; inherit c; }", "abc"),
        ("{ ${a} = b; }", "ab"),
        ("{ x = 1; \"${c}\" = 2; }", "c"),
        // Recursive sets hide their own names
        ("rec { x = a; y = x; }", "a"),
        ("rec { a = 1; y = a; }", ""),
        ("rec { inherit a; y = a; }", "a"),
        ("rec { inherit (a) b; y = b; }", "a"),
        ("rec { inherit (x) y; x = a; }", "a"),
        ("rec { x = b; ${a} = x; }", "ab"),
        ("rec { x = 1; ${x} = b; }", "b"),
        ("rec { __overrides = a; x = b; y = x; }", "ab"),
        ("rec { __overrides = { x = 1; }; inherit (c) x; }", "c"),
        // `let`
        ("let x = a; in x", "a"),
        ("let x = a; in b", "ab"),
        ("let a = 1; in a", ""),
        ("let inherit (a) x; inherit b; in x", "ab"),
        ("let x = y; y = x; in c", "c"),
        // Functions
        ("x: x", ""),
        ("x: a", "a"),
        ("a: a", ""),
        ("x: y: b x", "b"),
        ("{ }: a", "a"),
        ("{ x }: x", ""),
        ("{ x ? a, y ? x }: y", "a"),
        ("{ x ? b, ... }@args: args", "b"),
        ("args@{ x ? args, y ? c }: x", "c"),
        ("{ a, x ? a }: x", ""),
        // `with`
        ("with a; 1", "a"),
        ("with a; b", "ab"),
        ("with a; x", "a"),
        ("with a; with b; x", "ab"),
        ("with a; y: with y; x", "a"),
        ("with a; { inherit x; }", "a"),
        ("with a; rec { inherit (x) y; x = y; }", "a"),
    ];
    let arena = Arena::new();
    let host = NullHost;
    let evaluator = Evaluator::new(&arena, Config::default(), &host);
    for &(source, expected) in CASES {
        let (code, free) = analyse(&evaluator, &format!("a: b: c: ({source})"), None);
        let body = (0..3).fold(code.root, |node, _| lambda_body(code, node));
        let needs = free.needs(node(code, body)).expect("a known node");
        assert_eq!(needs.depth, 3, "{source}");
        let names: String = needs
            .variables
            .iter()
            .map(|variable| {
                assert_eq!(variable.slot, 0, "{source}");
                ["a", "b", "c"][variable.frame as usize - 1]
            })
            .collect();
        assert_eq!(names, expected, "{source}");
        // The functions around it need nothing of what they bind themselves.
        let root = free.needs(node(code, code.root)).expect("a known node");
        assert_eq!((root.depth, root.variables), (0, &[][..]), "{source}");
    }
}

#[test]
fn with_lookups_need_every_enclosing_set() {
    let arena = Arena::new();
    let host = NullHost;
    let evaluator = Evaluator::new(&arena, Config::default(), &host);
    let (code, free) = analyse(
        &evaluator,
        "a: with a; b: with b; let c = 1; in [ x c ]",
        None,
    );
    let lookups = needs_where(code, &free, |node| {
        matches!(
            node,
            Node::Var {
                var: VarRef::With { .. },
                ..
            }
        )
    });
    // Frames: a, its `with`, b, its `with`, the `let`.
    assert_eq!(lookups, [(5, vec![(2, 0), (4, 0)])]);
}

#[test]
fn inherited_attributes_run_in_the_scope_of_their_sources() {
    let arena = Arena::new();
    let host = NullHost;
    let evaluator = Evaluator::new(&arena, Config::default(), &host);
    let (code, free) = analyse(
        &evaluator,
        "a: rec { inherit (a) p; inherit (a.b) q; z = p; }",
        None,
    );
    // The values of the two clauses are in an environment of their own, on top
    // of the recursive set's.
    let attributes = needs_where(code, &free, |node| matches!(node, Node::InheritFrom { .. }));
    assert_eq!(attributes, [(3, vec![(3, 0)]), (3, vec![(3, 1)])]);
    let z = needs_where(code, &free, |node| {
        matches!(
            node,
            Node::Var {
                var: VarRef::Env { level: 0, .. },
                ..
            }
        )
    });
    let p = code.attr_sets[0]
        .attrs
        .iter()
        .find(|attr| evaluator.symbol_name(attr.name) == b"p")
        .unwrap()
        .displ;
    assert_eq!(z, [(2, vec![(2, p)])]);
}

#[test]
fn a_scoped_import_has_its_scope_below_the_file() {
    let arena = Arena::new();
    let host = NullHost;
    let evaluator = Evaluator::new(&arena, Config::default(), &host);
    let (code, free) = analyse(&evaluator, "[ (x: s x) t map ]", Some(&["s", "t"]));
    let root = free.needs(node(code, code.root)).unwrap();
    assert_eq!(root.depth, 1);
    let variables: Vec<_> = root.variables.iter().map(|v| (v.frame, v.slot)).collect();
    assert_eq!(variables, [(1, 0), (1, 1)]);
    // The next ordinary file is back at the built-ins.
    let (code, free) = analyse(&evaluator, "x: map x", None);
    assert_eq!(free.needs(node(code, code.root)).unwrap().depth, 0);
}

#[test]
fn nodes_without_a_file_are_unknown() {
    let arena = Arena::new();
    let host = NullHost;
    let evaluator = Evaluator::new(&arena, Config::default(), &host);
    let (code, free) = analyse(&evaluator, "1", None);
    assert!(free.needs(node(code, NodeId(0))).is_some());
    // The rest of the file's page, the next page, and the last node there is.
    for id in [
        code.node_base + code.nodes.len() as u32,
        code.node_base + (1 << NODE_PAGE_BITS),
        u32::MAX,
    ] {
        assert!(free.needs(GlobalNode(id)).is_none());
    }
}

fn link<'a>(arena: &'a Arena, node_base: u32, code: &Code) -> &'a LinkedCode<'a> {
    LinkedCode::link(arena, CodeId(0), Some(0), node_base, code)
}

fn code(root: u32, nodes: Vec<Node>) -> Code {
    Code {
        root: NodeId(root),
        nodes,
        strings: Vec::new(),
        attr_sets: Vec::new(),
        lambdas: Vec::new(),
        attr_names: Vec::new(),
        node_lists: Vec::new(),
        parts: Vec::new(),
    }
}

fn function(body: u32) -> ir::Lambda {
    ir::Lambda {
        pos: Pos::NONE,
        name: None,
        arg: Some(crate::symbol::sym::OUT_PATH),
        formals: None,
        body: NodeId(body),
    }
}

fn variable(level: u32, displ: u32) -> Node {
    Node::Var {
        pos: Pos::NONE,
        name: crate::symbol::sym::OUT_PATH,
        var: VarRef::Env { level, displ },
    }
}

#[test]
fn deep_code_does_not_overflow_the_stack() {
    const DEPTH: u32 = 1_000_000;
    let mut nodes = vec![Node::Lambda(ir::LambdaId(0))];
    nodes.extend((2..DEPTH).map(|next| Node::Not(NodeId(next))));
    nodes.push(variable(0, 0));
    let mut deep = code(0, nodes);
    deep.lambdas.push(function(1));
    let arena = Arena::new();
    let linked = link(&arena, 0, &deep);
    let mut free = FreeVariables::default();
    free.add(linked, 0).unwrap();
    let outermost = free.needs(GlobalNode(1)).unwrap();
    assert_eq!(outermost.variables, [Variable { frame: 1, slot: 0 }]);
    assert_eq!(free.variables.len(), 1, "the nodes share one set");
}

#[test]
fn damaged_code_is_unknown_and_leaves_other_files_alone() {
    let with = |prev_with, parent_with: Option<NodeId>| Node::With {
        pos: Pos::NONE,
        attrs: NodeId(1),
        body: NodeId(2),
        prev_with,
        parent_with: parent_with.into(),
    };
    let lookup = Node::Var {
        pos: Pos::NONE,
        name: crate::symbol::sym::OUT_PATH,
        var: VarRef::With {
            level: 0,
            with: NodeId(0),
        },
    };
    let damaged = [
        // A node that contains itself, and one with two parents.
        code(0, vec![Node::Not(NodeId(0))]),
        code(
            0,
            vec![
                Node::BinOp {
                    pos: Pos::NONE,
                    op: BinOp::And,
                    lhs: NodeId(1),
                    rhs: NodeId(1),
                },
                Node::Int(1),
            ],
        ),
        // Nodes and tables that do not exist.
        code(1, vec![Node::Int(1)]),
        code(0, vec![Node::Not(NodeId(7))]),
        code(0, vec![Node::Lambda(ir::LambdaId(0))]),
        code(0, vec![Node::Attrs(AttrsId(0))]),
        code(
            0,
            vec![Node::List {
                elems: Range {
                    start: u32::MAX,
                    len: 2,
                },
            }],
        ),
        // Variables outside every scope.
        code(0, vec![variable(1, 0)]),
        code(
            0,
            vec![Node::InheritFrom {
                pos: Pos::NONE,
                displ: 0,
            }],
        ),
        {
            let mut code = code(0, vec![Node::Lambda(ir::LambdaId(0)), variable(0, 1)]);
            code.lambdas.push(function(1));
            code
        },
        // Links between `with`s that lead nowhere, or round in a circle.
        code(0, vec![with(0, Some(NodeId(0))), Node::Int(1), lookup]),
        code(0, vec![with(9, Some(NodeId(0))), Node::Int(1), lookup]),
        code(0, vec![with(1, Some(NodeId(1))), Node::Int(1), lookup]),
    ];
    let arena = Arena::new();
    let mut free = FreeVariables::default();
    let good = {
        let mut code = code(0, vec![Node::Lambda(ir::LambdaId(0)), variable(0, 0)]);
        code.lambdas.push(function(1));
        code
    };
    let page = 1 << NODE_PAGE_BITS;
    free.add(link(&arena, 0, &good), 0).unwrap();
    for (index, code) in damaged.iter().enumerate() {
        // An `inherit (from)` node in frame 0 reads a built-in's slot, which the
        // evaluator would do as well. Everything else is caught.
        let result = free.add(link(&arena, page, code), 0);
        if matches!(code.nodes[0], Node::InheritFrom { .. }) {
            continue;
        }
        assert_eq!(result, Err(Unknown::Malformed), "case {index}");
        assert!(free.needs(GlobalNode(0)).is_some());
    }
    free.add(link(&arena, 2 * page, &good), 0).unwrap();
    for base in [0, 2 * page] {
        let needs = free.needs(GlobalNode(base + 1)).unwrap();
        assert_eq!(needs.variables, [Variable { frame: 1, slot: 0 }]);
    }
}

#[test]
fn sets_that_would_outgrow_the_code_are_given_up() {
    // Every partial sum reads one variable more than the one before.
    let names: Vec<String> = (0..1500).map(|i| format!("v{i}")).collect();
    let source = format!("{{ {} }}: {}", names.join(", "), names.join(" + "));
    let arena = Arena::new();
    let host = NullHost;
    let evaluator = Evaluator::new(&arena, Config::default(), &host);
    let expr = evaluator
        .parse_source(source.as_bytes(), b"/", &Origin::String)
        .unwrap();
    let code = evaluator
        .load(&expr, Origin::String, source.into(), None, false)
        .unwrap();
    let mut free = FreeVariables::default();
    assert_eq!(free.add(code, 0), Err(Unknown::TooLarge));
    assert!(free.needs(node(code, code.root)).is_none());
    assert!(free.nodes.is_empty() && free.variables.is_empty());
}

#[test]
fn files_are_analysed_once_and_forgotten_with_the_evaluator() {
    let arena = Arena::new();
    let host = NullHost;
    let evaluator = Evaluator::new(&arena, Config::default(), &host);
    let (code, mut free) = analyse(&evaluator, "a: a", None);
    let (files, nodes) = (free.files(), free.nodes.len());
    free.update(&evaluator.loaded_code);
    assert_eq!((free.files(), free.nodes.len()), (files, nodes));
    let loaded = evaluator.loaded_code.clone();
    let root = node(code, code.root);
    drop(evaluator);
    assert!(loaded.files().is_empty());
    // A heap that outlives the evaluator keeps the sets and finds nothing new.
    free.update(&loaded);
    assert!(free.needs(root).is_some());
    assert_eq!(free.files(), files);
}

/// Compares the sets of one source with what the compiler recorded. Returns how
/// many nodes were checked, or `None` if the source does not compile.
fn check(evaluator: &Evaluator<'_>, source: &[u8], what: &dyn std::fmt::Display) -> Option<usize> {
    let expr = evaluator.parse_source(source, b"/", &Origin::String).ok()?;
    let (code, Recording { variables, nodes }) = compile_recorded(
        &expr,
        &mut evaluator.symbols.borrow_mut(),
        &evaluator.base_static_env.borrow(),
    )
    .ok()?;
    let arena = Arena::new();
    let linked = link(&arena, 0, &code);
    let mut free = FreeVariables::default();
    free.add(linked, 0)
        .unwrap_or_else(|error| panic!("{what}: {error:?}"));
    assert_eq!(
        nodes.len(),
        code.nodes.len(),
        "{what}: a node was not recorded"
    );
    for (id, depth, read) in &nodes {
        let needs = free
            .needs(GlobalNode(id.0))
            .unwrap_or_else(|| panic!("{what}: node {} is unknown", id.0));
        let mut expected: Vec<(u32, u32)> = variables[read.clone()]
            .iter()
            .copied()
            .filter(|(frame, _)| (1..=*depth).contains(frame))
            .collect();
        expected.sort_unstable();
        expected.dedup();
        let actual: Vec<_> = needs.variables.iter().map(|v| (v.frame, v.slot)).collect();
        assert_eq!(
            (needs.depth, actual),
            (*depth, expected),
            "{what}: node {} ({:?})",
            id.0,
            code.nodes[id.0 as usize]
        );
    }
    Some(nodes.len())
}

fn nix_files(dir: &Path, visit: &mut dyn FnMut(&Path)) {
    let entries = std::fs::read_dir(dir).unwrap_or_else(|e| panic!("{}: {e}", dir.display()));
    for entry in entries {
        let entry = entry.unwrap();
        let kind = entry.file_type().unwrap();
        if kind.is_dir() {
            nix_files(&entry.path(), visit);
        } else if kind.is_file() && entry.path().extension().is_some_and(|e| e == "nix") {
            visit(&entry.path());
        }
    }
}

/// The second opinion: on real code, the sets derived from compiled nodes are
/// those of the scopes the compiler walked.
#[test]
fn sets_agree_with_the_scopes_the_compiler_saw() {
    let arena = Arena::new();
    let host = NullHost;
    let evaluator = Evaluator::new(&arena, Config::default(), &host);
    evaluator.seal();
    let mut checked = 0;
    for source in cases::DIFFERENTIAL_CASES {
        checked += check(&evaluator, source.as_bytes(), source).unwrap_or(0);
    }
    assert!(checked > 1000, "only {checked} nodes in the expressions");
    let nixpkgs = Path::new(brix_testutil::nixpkgs());
    let directories = [
        brix_testutil::nix_src().join("tests/functional"),
        nixpkgs.join("lib"),
        nixpkgs.join("nixos/modules/services/networking"),
        nixpkgs.join("pkgs/build-support"),
        nixpkgs.join("pkgs/stdenv"),
        nixpkgs.join("pkgs/top-level"),
    ];
    for directory in directories {
        let (mut files, mut nodes) = (0, 0);
        nix_files(&directory, &mut |path| {
            let source = std::fs::read(path).unwrap();
            if let Some(count) = check(&evaluator, &source, &path.display()) {
                files += 1;
                nodes += count;
            }
        });
        assert!(
            files > 20 && nodes > 1000,
            "{}: {files} files",
            directory.display()
        );
    }
}

/// The recording is the compiler's own: it does not change what is compiled.
#[test]
fn recording_does_not_change_the_code() {
    let arena = Arena::new();
    let host = NullHost;
    let evaluator = Evaluator::new(&arena, Config::default(), &host);
    evaluator.seal();
    let source = b"a: with a; rec { inherit (x) y; z = { b ? y }: b; }".as_bstr();
    let expr = evaluator
        .parse_source(source, b"/", &Origin::String)
        .unwrap();
    let base = evaluator.base_static_env.borrow();
    let mut symbols = evaluator.symbols.borrow_mut();
    let plain = compile(&expr, &mut symbols, &base).unwrap();
    let (recorded, _) = compile_recorded(&expr, &mut symbols, &base).unwrap();
    assert_eq!(format!("{plain:?}"), format!("{recorded:?}"));
}
