//! Which variables each piece of code can read, for the garbage collector.
//!
//! A thunk or function holds its whole chain of environments, though its code
//! reads only some of the variables in them. A major collection uses these sets
//! to keep just those (see `managed_heap::environments`).
//!
//! The sets come from the loaded code. They are never stored in a compiled
//! image, where a wrong one would corrupt an evaluation long after the bug that
//! wrote it was fixed.
//!
//! # Representation
//!
//! Every node is compiled in one static scope, whose depth is the number of
//! environments above the built-ins' one. So a variable is named by the absolute
//! depth of its environment (its *frame*) and its slot there, and a node's set
//! is the union of its children's sets without the frames the node itself
//! creates: those deeper than its own. No levels need shifting on the way up.
//!
//! Frame 0 holds the built-ins. The evaluator keeps it alive in full, so the
//! sets leave it out. A file loaded for `scopedImport` has its scope as frame 1
//! and starts at depth 1.

#![allow(unsafe_code)] // Only `LoadedCode`, which outlives a borrow's type.

use std::collections::hash_map::Entry;
use std::collections::HashMap;
use std::ptr::NonNull;
use std::sync::{Mutex, MutexGuard};

use super::{LinkedCode, NODE_PAGE_BITS};
use crate::ir::{AttrName, AttrsId, Node, NodeId, Range, VarRef};
use crate::value::GlobalNode;

/// A variable: slot `slot` of the environment at depth `frame`. Ordered by
/// frame, outermost first.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(crate) struct Variable {
    pub frame: u32,
    pub slot: u32,
}

/// What a closure over some node needs of its environment.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Needs<'s> {
    /// The depth of the closure's own environment.
    pub depth: u32,
    /// Ascending, without duplicates, and only frames `1..=depth`.
    pub variables: &'s [Variable],
}

/// A set that was not computed: the code may read anything.
const UNKNOWN: u32 = u32::MAX;
/// A node the walk has not reached (yet).
const UNVISITED: NodeNeeds = NodeNeeds {
    set: UNKNOWN,
    depth: u32::MAX,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct NodeNeeds {
    /// Index in [`FreeVariables::sets`], or [`UNKNOWN`].
    set: u32,
    depth: u32,
}

/// One page of the evaluator-wide node space.
#[derive(Clone, Copy, Default)]
struct Page {
    /// Index of the page's first node in [`FreeVariables::nodes`].
    first: usize,
    /// How many nodes of the page exist: a file's last page is partial.
    len: u32,
}

/// The sets of every file analysed so far. Owns all its data, so a collection
/// can read it whatever has become of the code.
pub(crate) struct FreeVariables {
    pages: Vec<Page>,
    nodes: Vec<NodeNeeds>,
    /// Ranges of `variables`. Nodes of a file that need the same share one.
    sets: Vec<(usize, u32)>,
    variables: Vec<Variable>,
    /// How many of the [`LoadedCode`] files have been analysed.
    analysed: usize,
    unknown_files: usize,
}

/// Why a file's sets were not computed. Its closures then keep everything.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Unknown {
    /// The tables do not describe a tree of well-scoped nodes. The compiler
    /// never produces that; a damaged image might.
    Malformed,
    /// The sets would take more memory than they are likely to save.
    TooLarge,
}

/// More variables than this per node, over a whole file, are not worth storing.
/// Ordinary code needs about one. Only an expression nested thousands deep that
/// reads a new variable at every level comes near.
const VARIABLES_PER_NODE: usize = 64;

impl Default for FreeVariables {
    fn default() -> Self {
        Self {
            pages: Vec::new(),
            nodes: Vec::new(),
            // Set 0 is the empty one.
            sets: vec![(0, 0)],
            variables: Vec::new(),
            analysed: 0,
            unknown_files: 0,
        }
    }
}

/// A visit to a node: on the way down, or after all its children.
enum Visit {
    Enter {
        node: NodeId,
        depth: u32,
        /// How many slots the environment at `depth` has.
        slots: u32,
    },
    Leave {
        node: NodeId,
        depth: u32,
    },
}

/// The number of slots of an environment the analysis did not see created: the
/// built-ins' and a `scopedImport` scope.
const ANY_SLOT: u32 = u32::MAX;

impl FreeVariables {
    /// What a closure over `node` can read, or `None` if that is not known and
    /// it has to keep everything.
    #[inline]
    pub fn needs(&self, node: GlobalNode) -> Option<Needs<'_>> {
        let page = self.pages.get((node.0 >> NODE_PAGE_BITS) as usize)?;
        let index = node.0 & ((1 << NODE_PAGE_BITS) - 1);
        if index >= page.len {
            return None;
        }
        let NodeNeeds { set, depth } = self.nodes[page.first + index as usize];
        if set == UNKNOWN {
            return None;
        }
        let (first, len) = self.sets[set as usize];
        Some(Needs {
            depth,
            variables: &self.variables[first..first + len as usize],
        })
    }

    /// Analyses the files loaded since the last call.
    pub fn update(&mut self, loaded: &LoadedCode) {
        let files = loaded.files();
        // The list is shorter than before once the evaluator is gone.
        for file in files.get(self.analysed..).unwrap_or_default() {
            // SAFETY: the evaluator empties the list, under the lock held here,
            // before the arena its code lives in can be freed.
            let code = unsafe { file.code.as_ref() };
            if self.add(code, file.depth).is_err() {
                self.unknown_files += 1;
            }
        }
        self.analysed = self.analysed.max(files.len());
    }

    pub fn files(&self) -> usize {
        self.analysed
    }

    pub fn unknown_files(&self) -> usize {
        self.unknown_files
    }

    pub fn capacity_bytes(&self) -> usize {
        self.pages.capacity() * size_of::<Page>()
            + self.nodes.capacity() * size_of::<NodeNeeds>()
            + self.sets.capacity() * size_of::<(usize, u32)>()
            + self.variables.capacity() * size_of::<Variable>()
    }

    /// Computes the sets of one file, whose root is evaluated at `depth`. On
    /// failure the file is left out, and its nodes are unknown.
    pub fn add(&mut self, code: &LinkedCode<'_>, depth: u32) -> Result<(), Unknown> {
        let marks = (self.nodes.len(), self.sets.len(), self.variables.len());
        let result = self.analyse(code, depth);
        if result.is_err() {
            self.nodes.truncate(marks.0);
            self.sets.truncate(marks.1);
            self.variables.truncate(marks.2);
            return result;
        }
        let first_page = (code.node_base >> NODE_PAGE_BITS) as usize;
        let page_size = 1usize << NODE_PAGE_BITS;
        for (index, page) in code.nodes.chunks(page_size).enumerate() {
            let at = first_page + index;
            if at >= self.pages.len() {
                self.pages.resize(at + 1, Page::default());
            }
            self.pages[at] = Page {
                first: marks.0 + index * page_size,
                len: page.len() as u32,
            };
        }
        Ok(())
    }

    /// Visits the file's tree depth first, with a stack of its own: source may
    /// nest as deep as it likes. A node's set is made when its children have
    /// theirs.
    fn analyse(&mut self, code: &LinkedCode<'_>, depth: u32) -> Result<(), Unknown> {
        let first = self.nodes.len();
        self.nodes.resize(first + code.nodes.len(), UNVISITED);
        let limit = self.variables.len() + code.nodes.len() * VARIABLES_PER_NODE;
        let mut known: HashMap<Box<[Variable]>, u32> = HashMap::new();
        // The environments around the node being entered, by depth. Everything
        // below the current node on the stack shares its ancestors' entries.
        let mut frames = vec![ANY_SLOT; depth as usize + 1];
        let mut set: Vec<Variable> = Vec::new();
        let mut stack = vec![Visit::Enter {
            node: code.root,
            depth,
            slots: ANY_SLOT,
        }];
        while let Some(visit) = stack.pop() {
            match visit {
                Visit::Enter { node, depth, slots } => {
                    // An `inherit (from)` attribute is two environments in, and
                    // reads nothing of the one in between: see `bindings`.
                    frames.resize(depth as usize, 0);
                    frames.push(slots);
                    let needs = self
                        .nodes
                        .get_mut(first + node.0 as usize)
                        .ok_or(Unknown::Malformed)?;
                    if needs.depth != UNVISITED.depth {
                        return Err(Unknown::Malformed);
                    }
                    needs.depth = depth;
                    variables_of(code, node, depth, |variable| {
                        let slots = *frames.get(variable.frame as usize)?;
                        (variable.slot < slots).then_some(())
                    })?;
                    stack.push(Visit::Leave { node, depth });
                    children(code, node, |child| {
                        stack.push(Visit::Enter {
                            node: child.node,
                            depth: depth + child.deeper,
                            slots: child.slots.unwrap_or(slots),
                        });
                    })?;
                }
                Visit::Leave { node, depth } => {
                    set.clear();
                    variables_of(code, node, depth, |variable| {
                        set.push(variable);
                        Some(())
                    })?;
                    // Most nodes need what one of their children needs, and
                    // then share its set without building another.
                    let mut only: Option<u32> = None;
                    let mut several = !set.is_empty();
                    children(code, node, |child| {
                        let child = self.nodes[first + child.node.0 as usize].set;
                        several |= child != 0 && only.is_some_and(|only| only != child);
                        if child != 0 {
                            only = Some(child);
                        }
                    })?;
                    if let (Some(only), false) = (only, several) {
                        let (start, len) = self.sets[only as usize];
                        let outermost_first = &self.variables[start..start + len as usize];
                        if outermost_first.last().is_none_or(|v| v.frame <= depth) {
                            self.nodes[first + node.0 as usize].set = only;
                            continue;
                        }
                    }
                    children(code, node, |child| {
                        let child = self.nodes[first + child.node.0 as usize].set;
                        let (start, len) = self.sets[child as usize];
                        set.extend_from_slice(&self.variables[start..start + len as usize]);
                    })?;
                    set.retain(|variable| (1..=depth).contains(&variable.frame));
                    set.sort_unstable();
                    set.dedup();
                    let id = if set.is_empty() {
                        0
                    } else {
                        let next = u32::try_from(self.sets.len()).expect("fewer sets than nodes");
                        match known.entry(set.as_slice().into()) {
                            Entry::Occupied(entry) => *entry.get(),
                            Entry::Vacant(entry) => {
                                entry.insert(next);
                                self.sets.push((self.variables.len(), set.len() as u32));
                                self.variables.extend_from_slice(&set);
                                if self.variables.len() > limit {
                                    return Err(Unknown::TooLarge);
                                }
                                next
                            }
                        }
                    };
                    self.nodes[first + node.0 as usize].set = id;
                }
            }
        }
        Ok(())
    }
}

/// The variables `node` itself reads in an environment at `depth`, without its
/// children's. `visit` returns `None` for one that cannot exist.
fn variables_of(
    code: &LinkedCode<'_>,
    node: NodeId,
    depth: u32,
    mut visit: impl FnMut(Variable) -> Option<()>,
) -> Result<(), Unknown> {
    let mut read = |frame: Option<u32>, slot: u32| {
        frame
            .and_then(|frame| visit(Variable { frame, slot }))
            .ok_or(Unknown::Malformed)
    };
    match *code.node(node) {
        Node::Var {
            var: VarRef::Env { level, displ },
            ..
        } => read(depth.checked_sub(level), displ),
        // The name is looked up in the set of each enclosing `with` in turn,
        // innermost first. Which of them has it is not known until then.
        Node::Var {
            var: VarRef::With { level, with },
            ..
        } => {
            let mut frame = depth.checked_sub(level);
            let mut with = with;
            loop {
                read(frame, 0)?;
                let Some(Node::With {
                    prev_with,
                    parent_with,
                    ..
                }) = code.nodes.get(with.0 as usize)
                else {
                    return Err(Unknown::Malformed);
                };
                let Some(parent) = parent_with.get() else {
                    return Ok(());
                };
                // Strictly outwards, so this ends even if the nodes do not.
                if *prev_with == 0 {
                    return Err(Unknown::Malformed);
                }
                frame = frame.and_then(|frame| frame.checked_sub(*prev_with));
                with = parent;
            }
        }
        Node::InheritFrom { displ, .. } => read(Some(depth), displ),
        _ => Ok(()),
    }
}

struct Child {
    node: NodeId,
    /// How many environments the parent puts around it.
    deeper: u32,
    /// The size of the innermost of those, or `None` if there are none and the
    /// child shares the parent's environment.
    slots: Option<u32>,
}

/// Every node that evaluating `node`, or a value it makes, can evaluate next.
fn children(
    code: &LinkedCode<'_>,
    node: NodeId,
    mut visit: impl FnMut(Child),
) -> Result<(), Unknown> {
    fn slice<T>(table: &[T], range: Range) -> Result<&[T], Unknown> {
        let first = range.start as usize;
        first
            .checked_add(range.len as usize)
            .and_then(|end| table.get(first..end))
            .ok_or(Unknown::Malformed)
    }
    let mut same = |node: NodeId| {
        visit(Child {
            node,
            deeper: 0,
            slots: None,
        })
    };
    // No wildcard arm: a new kind of node has to name its children here.
    match *code.node(node) {
        Node::Int(_)
        | Node::Float(_)
        | Node::Str(_)
        | Node::Path { .. }
        | Node::Var { .. }
        | Node::InheritFrom { .. }
        | Node::CurPos(_) => {}
        Node::Select {
            pos: _,
            subject,
            path,
            default,
        } => {
            same(subject);
            dynamic_names(slice(code.attr_names, path)?, &mut same);
            default.get().into_iter().for_each(same);
        }
        Node::HasAttr { subject, path } => {
            same(subject);
            dynamic_names(slice(code.attr_names, path)?, &mut same);
        }
        Node::List { elems } => slice(code.node_lists, elems)?
            .iter()
            .copied()
            .for_each(same),
        Node::Call { pos: _, fun, args } => {
            same(fun);
            slice(code.node_lists, args)?.iter().copied().for_each(same);
        }
        Node::If {
            pos: _,
            cond,
            then_,
            else_,
        } => [cond, then_, else_].into_iter().for_each(same),
        Node::Assert { pos: _, cond, body } => [cond, body].into_iter().for_each(same),
        Node::Not(operand) => same(operand),
        Node::BinOp {
            pos: _,
            op: _,
            lhs,
            rhs,
        } => [lhs, rhs].into_iter().for_each(same),
        Node::ConcatStrings {
            pos: _,
            force_string: _,
            parts,
        } => slice(code.parts, parts)?
            .iter()
            .for_each(|&(_, part)| same(part)),
        Node::Attrs(id) => {
            bindings(code, id, &mut visit)?;
        }
        Node::Let { attrs, body } => {
            let slots = bindings(code, attrs, &mut visit)?.ok_or(Unknown::Malformed)?;
            visit(Child {
                node: body,
                deeper: 1,
                slots: Some(slots),
            });
        }
        Node::With {
            pos: _,
            attrs,
            body,
            prev_with: _,
            parent_with: _,
        } => {
            same(attrs);
            visit(Child {
                node: body,
                deeper: 1,
                slots: Some(1),
            });
        }
        Node::Lambda(id) => {
            let lambda = code.lambdas.get(id.0 as usize).ok_or(Unknown::Malformed)?;
            let slots = Some(lambda.env_size() as u32);
            let mut inside = |node| {
                visit(Child {
                    node,
                    deeper: 1,
                    slots,
                })
            };
            if let Some(formals) = &lambda.formals {
                formals
                    .formals
                    .iter()
                    .filter_map(|formal| formal.default.get())
                    .for_each(&mut inside);
            }
            inside(lambda.body);
        }
    }
    Ok(())
}

fn dynamic_names(path: &[AttrName], visit: &mut impl FnMut(NodeId)) {
    for name in path {
        match *name {
            AttrName::Static(_) => {}
            AttrName::Dynamic(node) => visit(node),
        }
    }
}

/// The nodes of a set or `let`, each in the scope the compiler gave it: see
/// `Compiler::attr_set_with_env`. Returns the size of the set's own
/// environment if it is recursive.
fn bindings(
    code: &LinkedCode<'_>,
    id: AttrsId,
    visit: &mut impl FnMut(Child),
) -> Result<Option<u32>, Unknown> {
    let set = code
        .attr_sets
        .get(id.0 as usize)
        .ok_or(Unknown::Malformed)?;
    let (own, slots) = if set.recursive {
        (1, Some(set.attrs.len() as u32))
    } else {
        (0, None)
    };
    let from = (own + 1, Some(set.inherit_from.len() as u32));
    let mut child = |node, (deeper, slots)| {
        visit(Child {
            node,
            deeper,
            slots,
        })
    };
    for &node in set.inherit_from {
        child(node, (own, slots));
    }
    for attr in set.attrs {
        child(
            attr.expr,
            attr.kind.choose((own, slots), (0, None), Some(from)),
        );
    }
    for attr in set.dynamic_attrs {
        child(attr.name, (own, slots));
        child(attr.value, (own, slots));
    }
    Ok(slots)
}

/// A file the evaluator has loaded, and the depth its root is evaluated at.
struct LoadedFile {
    code: NonNull<LinkedCode<'static>>,
    depth: u32,
}

// SAFETY: a reader only borrows the tables of the code, which are immutable
// once it is installed, and never the cells of its constants or closures.
unsafe impl Send for LoadedFile {}

/// The files an evaluator has loaded, in order, for heaps to analyse when they
/// first need to.
///
/// A heap's type does not mention the lifetime of the code its closures run, and
/// either may be dropped first. So the code is named without its lifetime, and
/// the evaluator empties the list when it goes: see [`LoadedCode::clear`].
#[derive(Default)]
pub(crate) struct LoadedCode(Mutex<Vec<LoadedFile>>);

impl LoadedCode {
    fn files(&self) -> MutexGuard<'_, Vec<LoadedFile>> {
        self.0.lock().unwrap_or_else(|poison| poison.into_inner())
    }

    /// Records a completely linked file, before anything can evaluate it.
    ///
    /// # Safety
    /// `code` must stay valid until [`LoadedCode::clear`] returns.
    pub unsafe fn push(&self, code: &LinkedCode<'_>, depth: u32) {
        self.files().push(LoadedFile {
            code: NonNull::from(code).cast(),
            depth,
        });
    }

    /// Forgets every file, waiting for an analysis in progress. Sets already
    /// computed stay valid, as they refer to nothing.
    pub fn clear(&self) {
        self.files().clear();
    }
}

#[cfg(test)]
#[path = "free_variables_tests.rs"]
mod tests;
