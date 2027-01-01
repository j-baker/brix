//! Run-time values.
//!
//! The model is Nix's own (`value.hh`): a [`Value`] is a 16-byte tagged
//! union, mutable *cells* ([`ValueCell`]) hold values and are shared
//! between environments, attribute sets and lists, and forcing a thunk
//! overwrites its cell in place so every sharer sees the result. All
//! run-time objects live in an arena owned by the [`crate::Evaluator`] and
//! borrow its lifetime `'a`; nothing is reference counted and nothing is
//! freed before the evaluator is.

use crate::runtime::cell::Cell;

use brix_store::AccessorId;

use crate::symbol::Symbol;

/// Index of a loaded [`crate::LinkedCode`] in the evaluator's registry.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct CodeId(pub u32);

/// A source position, or what it takes to find one. `SrcPos::NONE` is Nix's
/// `noPos`.
///
/// Attributes do not keep their positions: nearly all are only ever asked for
/// their values. An attribute knows its [`Source`], and that together with its
/// name, in one word, is a position the evaluator looks up when somebody wants to
/// see it ([`crate::Evaluator::position`]). So a position is as cheap to pass
/// along, for an error that may not come, as a plain offset would be.
#[derive(Clone, Copy)]
pub struct SrcPos(u64);

/// Only a definition is told apart by the attribute's name: an offset is the same
/// position whatever is defined there.
impl PartialEq for SrcPos {
    fn eq(&self, other: &Self) -> bool {
        let source = self.source();
        source == other.source()
            && (!matches!(source.kind(), SourceKind::DefinedBy(_)) || self.name() == other.name())
    }
}

impl Eq for SrcPos {}

impl SrcPos {
    pub const NONE: SrcPos = SrcPos::new(Source::NONE, Symbol(0));

    /// A byte offset in the loaded files. Like Nix's `PosIdx` it is a single
    /// number: every file has a range of its own, its base offset plus its
    /// length, and the evaluator finds the file by binary search over the bases.
    pub const fn at(offset: u32) -> SrcPos {
        SrcPos::new(Source::at(offset), Symbol(0))
    }

    /// The position of the attribute `name` that comes from `source`.
    #[inline(always)]
    pub(crate) const fn new(source: Source, name: Symbol) -> SrcPos {
        SrcPos((name.0 as u64) << 32 | source.0 as u64)
    }

    /// Of a set, its own position; of an attribute, which has `name`, where it
    /// comes from.
    #[inline(always)]
    pub(crate) const fn source(self) -> Source {
        Source(self.0 as u32)
    }

    pub(crate) const fn name(self) -> Symbol {
        Symbol((self.0 >> 32) as u32)
    }

    /// [`SrcPos::source`] for an attribute called `name`. A definition is looked up
    /// by that name, so it must be the one the position was made for.
    #[inline(always)]
    pub(crate) fn source_of(self, name: Symbol) -> Source {
        let source = self.source();
        assert!(
            source.0 >> Source::VALUE_BITS != Source::DEFINED_BY >> Source::VALUE_BITS
                || self.name() == name,
            "{self:?} given to an attribute called {name:?}"
        );
        source
    }

    /// The offset in the loaded files, of a position that is one.
    pub(crate) fn offset(self) -> Option<u32> {
        match self.source().kind() {
            SourceKind::Offset(offset) => Some(offset),
            SourceKind::None => None,
            _ => unreachable!("{self:?} has not been looked up"),
        }
    }

    /// For those who have to keep a position without knowing what it is.
    pub const fn to_bits(self) -> u64 {
        self.0
    }

    /// The reverse of [`SrcPos::to_bits`], for the same evaluator.
    pub const fn from_bits(bits: u64) -> SrcPos {
        SrcPos(bits)
    }

    #[inline(always)]
    pub const fn is_none(self) -> bool {
        self.source().0 == Source::NONE.0
    }

    #[inline(always)]
    pub const fn is_some(self) -> bool {
        !self.is_none()
    }

    pub fn or(self, other: SrcPos) -> SrcPos {
        if self.is_some() {
            self
        } else {
            other
        }
    }
}

impl std::fmt::Debug for SrcPos {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.source().kind() {
            SourceKind::None => f.write_str("SrcPos::NONE"),
            SourceKind::Offset(offset) => write!(f, "SrcPos::at({offset})"),
            SourceKind::Itself(node) => write!(f, "SrcPos(the set at {node:?})"),
            SourceKind::DefinedBy(node) => {
                write!(f, "SrcPos({:?} defined by {node:?})", self.name())
            }
        }
    }
}

/// Where an attribute comes from, or where a set is, in four bytes. One source
/// serves all attributes of a literal set.
///
/// The top two bits tell the kinds apart. The fourth combination belongs to the
/// lists of sources in the heap, apart from `NONE`, which has all bits set.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub(crate) struct Source(u32);

/// A [`Source`] taken apart.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum SourceKind {
    None,
    /// A byte offset in the loaded files.
    Offset(u32),
    /// The position of the set that this expression makes.
    Itself(GlobalNode),
    /// The expression that defines the attribute: a set, or a function with
    /// named arguments (for `functionArgs`). The name tells which attribute.
    DefinedBy(GlobalNode),
}

impl Source {
    const VALUE_BITS: u32 = 30;
    /// Offsets and node numbers have to be below this.
    pub(crate) const LIMIT: u32 = 1 << Self::VALUE_BITS;
    const ITSELF: u32 = 0;
    const OFFSET: u32 = 1 << Self::VALUE_BITS;
    const DEFINED_BY: u32 = 2 << Self::VALUE_BITS;

    pub(crate) const NONE: Source = Source(u32::MAX);

    pub(crate) const fn at(offset: u32) -> Source {
        // `Evaluator::register_source` has checked it with a better message.
        assert!(offset < Self::LIMIT, "source offset out of range");
        Source(Self::OFFSET | offset)
    }

    /// `None` if the program is too large for its expressions to be named. Its
    /// attributes have to have their offsets as sources then.
    pub(crate) const fn defined_by(node: GlobalNode) -> Option<Source> {
        if node.0 < Self::LIMIT {
            Some(Source(Self::DEFINED_BY | node.0))
        } else {
            None
        }
    }

    /// The set itself, of a source of attributes.
    pub(crate) const fn itself(node: GlobalNode) -> Option<Source> {
        if node.0 < Self::LIMIT {
            Some(Source(Self::ITSELF | node.0))
        } else {
            None
        }
    }

    pub(crate) const fn is_none(self) -> bool {
        self.0 == Self::NONE.0
    }

    pub(crate) const fn is_some(self) -> bool {
        !self.is_none()
    }

    // What the header of a block of attributes says: see
    // `crate::managed_heap::attributes`. It is a single source or the length of a
    // list of them.

    const LIST: u32 = 3 << Self::VALUE_BITS;
    /// The list also has the set's own position, at its end.
    const WITH_OWN: u32 = 1 << 16;

    /// Stands for a list of `sources` attributes' sources.
    pub(crate) const fn list(sources: usize, with_own: bool) -> Source {
        assert!(sources < Self::WITH_OWN as usize);
        let with_own = if with_own { Self::WITH_OWN } else { 0 };
        Source(Self::LIST | with_own | sources as u32)
    }

    #[inline(always)]
    pub(crate) const fn is_list(self) -> bool {
        // `NONE`, the highest number, wraps around to the lowest.
        self.0.wrapping_add(1) > Self::LIST
    }

    /// Of a list, its attributes' sources and whether the set's position follows.
    pub(crate) const fn listed(self) -> Option<(usize, bool)> {
        if self.is_list() {
            let sources = self.0 & (Self::WITH_OWN - 1);
            Some((sources as usize, self.0 & Self::WITH_OWN != 0))
        } else {
            None
        }
    }

    /// How many sources there are after the attributes of the block.
    pub(crate) const fn entries_after(self) -> usize {
        match self.listed() {
            Some((sources, with_own)) => sources + with_own as usize,
            None => 0,
        }
    }

    /// The source of all attributes of a block without a list.
    #[inline(always)]
    pub(crate) const fn of_attributes(self) -> Source {
        // Attributes of a literal set are defined by it.
        const { assert!(Self::ITSELF | Self::DEFINED_BY == 1 << 31) };
        Source(self.0 | ((self.0 >> Self::VALUE_BITS == 0) as u32) << 31)
    }

    /// The position of a set without a list. Only a literal set has one.
    pub(crate) const fn of_set(self) -> Source {
        if self.0 >> Self::VALUE_BITS == 0 {
            self
        } else {
            Self::NONE
        }
    }

    pub(crate) const fn kind(self) -> SourceKind {
        let value = self.0 & (Self::LIMIT - 1);
        match self.0 & !(Self::LIMIT - 1) {
            Self::ITSELF => SourceKind::Itself(GlobalNode(value)),
            Self::OFFSET => SourceKind::Offset(value),
            Self::DEFINED_BY => SourceKind::DefinedBy(GlobalNode(value)),
            _ => {
                assert!(self.0 == Self::NONE.0, "a list is not a source");
                SourceKind::None
            }
        }
    }
}

/// One element of a string's context: the store objects a string refers
/// to. (`NixStringContextElem` in Nix.) Store paths are kept as their
/// basename (`<hash>-<name>`), independent of the store directory.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
pub enum ContextElem<'a> {
    /// Hidden, never part of the context Nix shows (see
    /// [`crate::lazy_tree`]): bytes `offset..offset + 32` of the string
    /// stand for the hash of lazy tree `tree`'s store path, which nobody
    /// has computed. The hidden kinds sort first, so a string with lazy
    /// parts is recognised by its first element.
    LazyHash { offset: u32, tree: u32 },
    /// Hidden: the `Path` element for lazy tree `tree`'s store path.
    LazyPath(u32),
    /// A plain store path: the string refers to that path.
    Opaque(&'a str),
    /// A derivation and its whole closure (`drvPath` of a derivation).
    DrvDeep(&'a str),
    /// One output of a derivation (`outPath` of a derivation). The output
    /// name is bytes, as Nix's are: a floating content-addressed output's
    /// need not be UTF-8.
    Built { drv: &'a str, output: &'a [u8] },
    /// A path inside the store that was mentioned without being copied;
    /// Nix tracks it but it does not count as "having context".
    Path(&'a str),
}

impl<'a> ContextElem<'a> {
    /// Whether this element makes `builtins.hasContext` true.
    pub fn is_real(self) -> bool {
        !matches!(
            self,
            ContextElem::Path(_) | ContextElem::LazyHash { .. } | ContextElem::LazyPath(_)
        )
    }

    /// Whether this is one of the hidden lazy-tree elements.
    pub fn is_lazy(self) -> bool {
        matches!(
            self,
            ContextElem::LazyHash { .. } | ContextElem::LazyPath(_)
        )
    }

    /// Nix's internal encoding, as `getContext`/`appendContext` and
    /// `.drv` inputs see it: `!out!drv`, `=drv`, `@path` or `path`.
    /// Bytes, as an output name is.
    pub fn encode(self) -> Vec<u8> {
        let tagged = |tag: u8, p: &str| {
            let mut out = Vec::with_capacity(1 + p.len());
            out.push(tag);
            out.extend_from_slice(p.as_bytes());
            out
        };
        match self {
            ContextElem::Opaque(p) => p.as_bytes().to_vec(),
            ContextElem::DrvDeep(p) => tagged(b'=', p),
            ContextElem::Built { drv, output } => {
                let mut out = Vec::with_capacity(2 + output.len() + drv.len());
                out.push(b'!');
                out.extend_from_slice(output);
                out.push(b'!');
                out.extend_from_slice(drv.as_bytes());
                out
            }
            ContextElem::Path(p) => tagged(b'@', p),
            ContextElem::LazyHash { .. } | ContextElem::LazyPath(_) => {
                unreachable!("lazy context is resolved before it is shown")
            }
        }
    }
}

/// A string value with its context.
///
/// The fields are private because a string may hold lazy hashes (see
/// [`crate::lazy_tree`]), whose bytes are placeholders. Code reads a string
/// through [`crate::Evaluator::str_bytes`] or
/// [`crate::Evaluator::str_parts`], which compute any lazy hash first, or,
/// when it handles lazy hashes itself, through the `raw_` accessors.
#[derive(Debug)]
pub struct NixStr<'a> {
    bytes: &'a [u8],
    /// Sorted and deduplicated; hidden lazy elements first.
    context: &'a [ContextElem<'a>],
}

impl<'a> NixStr<'a> {
    pub(crate) fn new(bytes: &'a [u8], context: &'a [ContextElem<'a>]) -> NixStr<'a> {
        NixStr { bytes, context }
    }

    /// Whether the string holds a lazy hash or a lazy path's context.
    pub fn is_lazy(&self) -> bool {
        self.context.first().is_some_and(|c| c.is_lazy())
    }

    pub fn has_context(&self) -> bool {
        self.context.iter().any(|c| c.is_real())
    }

    /// The length in bytes, exact even with lazy hashes in it.
    pub fn len(&self) -> usize {
        self.bytes.len()
    }

    pub fn is_empty(&self) -> bool {
        self.bytes.is_empty()
    }

    /// The bytes, lazy hashes as placeholders: only for code that handles
    /// them ([`crate::lazy_tree`]).
    pub(crate) fn raw_bytes(&self) -> &'a [u8] {
        self.bytes
    }

    /// The context with its hidden lazy elements first.
    pub(crate) fn raw_context(&self) -> &'a [ContextElem<'a>] {
        self.context
    }
}

/// A path value: an absolute canonical path on one accessor. The path is
/// bytes, as Nix's are: `/a + "\xff"` is the path `/a\xff`, and a file
/// name read from a tree is kept as it is, UTF-8 or not.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PathVal<'a> {
    pub accessor: AccessorId,
    pub path: &'a [u8],
}

/// Attribute sets live in `crate::bindings`; re-exported here because
/// everything that handles values needs them.
pub use crate::bindings::{Attr, Bindings};

/// A list. Boxed so that [`Value`] stays 16 bytes.
#[derive(Debug)]
pub struct List<'a> {
    pub elems: &'a [ValueRef<'a>],
}

/// A node in the evaluator-wide node index space: every linked file gets
/// a page-aligned range of it (see `crate::code::NODE_PAGE_BITS`), so a
/// suspended expression or a function is `(env, node)` and fits in a
/// [`Value`] without a separate allocation, as Nix's `tThunk` and
/// `tLambda` do. The evaluator maps it back to `(code, NodeId)` with one
/// table lookup ([`crate::Evaluator::resolve_node`]).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct GlobalNode(pub u32);

/// A suspended function application `fun arg`. (`tApp` in Nix.)
#[derive(Debug)]
pub struct App<'a> {
    pub fun: ValueRef<'a>,
    pub arg: ValueRef<'a>,
}

/// The implementation of a built-in function.
#[cfg(not(brix_parallel))]
pub type PrimOpFn<'a> =
    dyn Fn(&crate::Evaluator<'a>, SrcPos, &[ValueRef<'a>]) -> crate::Result<Value<'a>> + 'a;
#[cfg(brix_parallel)]
pub type PrimOpFn<'a> = dyn Fn(&crate::Evaluator<'a>, SrcPos, &[ValueRef<'a>]) -> crate::Result<Value<'a>>
    + Send
    + Sync
    + 'a;

/// A built-in function. (`PrimOp` in Nix.)
pub struct PrimOp<'a> {
    /// The name without the `__` prefix, as shown in messages.
    pub name: &'a str,
    pub arity: u8,
    /// Whether an error inside it gets a "while calling the 'x' builtin"
    /// trace (`PrimOp::addTrace`).
    pub add_trace: bool,
    pub imp: &'a PrimOpFn<'a>,
}

impl std::fmt::Debug for PrimOp<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "PrimOp({}/{})", self.name, self.arity)
    }
}

/// A partial application of a primop. (`tPrimOpApp`.)
#[derive(Debug)]
pub struct PrimOpApp<'a> {
    pub fun: ValueRef<'a>,
    pub arg: ValueRef<'a>,
}

/// The run-time value. 16 bytes.
#[derive(Clone, Copy, Debug)]
pub enum Value<'a> {
    Int(i64),
    Float(f64),
    Bool(bool),
    Null,
    String(&'a NixStr<'a>),
    Path(&'a PathVal<'a>),
    Attrs(Bindings<'a>),
    List(&'a List<'a>),
    /// A function: the [`crate::ir::Node::Lambda`] at `node` closed over
    /// `env`. Recover its definition with
    /// [`crate::Evaluator::lambda_def`].
    Lambda {
        env: Env<'a>,
        node: GlobalNode,
    },
    PrimOp(&'a PrimOp<'a>),
    PrimOpApp(&'a PrimOpApp<'a>),
    /// Not yet evaluated: the expression `node` in environment `env`.
    Thunk {
        env: Env<'a>,
        node: GlobalNode,
    },
    /// A suspended application, also not yet evaluated.
    App(&'a App<'a>),
    /// Being evaluated: forcing it again is infinite recursion.
    Blackhole,
    /// Evaluation failed; forcing it again rethrows the same error.
    Failed(&'a crate::Error),
}

const _: () = assert!(std::mem::size_of::<Value<'static>>() == 16);

/// The coarse type of a value, as `builtins.typeOf` and error messages
/// see it. (`ValueType` in Nix.)
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ValueType {
    Int,
    Float,
    Bool,
    Null,
    String,
    Path,
    Attrs,
    List,
    Function,
    Thunk,
}

impl<'a> Value<'a> {
    pub fn value_type(self) -> ValueType {
        match self {
            Value::Int(_) => ValueType::Int,
            Value::Float(_) => ValueType::Float,
            Value::Bool(_) => ValueType::Bool,
            Value::Null => ValueType::Null,
            Value::String(_) => ValueType::String,
            Value::Path(_) => ValueType::Path,
            Value::Attrs(_) => ValueType::Attrs,
            Value::List(_) => ValueType::List,
            Value::Lambda { .. } | Value::PrimOp(_) | Value::PrimOpApp(_) => ValueType::Function,
            Value::Thunk { .. } | Value::App(_) | Value::Blackhole | Value::Failed(_) => {
                ValueType::Thunk
            }
        }
    }

    /// Whether the value is in weak head normal form.
    pub fn is_forced(self) -> bool {
        self.value_type() != ValueType::Thunk
    }

    /// `showType(ValueType)`: the type name in messages, with an article
    /// when `with_article`.
    pub fn type_name(t: ValueType, with_article: bool) -> &'static str {
        match (t, with_article) {
            (ValueType::Int, true) => "an integer",
            (ValueType::Int, false) => "integer",
            (ValueType::Bool, true) => "a Boolean",
            (ValueType::Bool, false) => "Boolean",
            (ValueType::String, true) => "a string",
            (ValueType::String, false) => "string",
            (ValueType::Path, true) => "a path",
            (ValueType::Path, false) => "path",
            (ValueType::Null, _) => "null",
            (ValueType::Attrs, true) => "a set",
            (ValueType::Attrs, false) => "set",
            (ValueType::List, true) => "a list",
            (ValueType::List, false) => "list",
            (ValueType::Function, true) => "a function",
            (ValueType::Function, false) => "function",
            (ValueType::Float, true) => "a float",
            (ValueType::Float, false) => "float",
            (ValueType::Thunk, true) => "a thunk",
            (ValueType::Thunk, false) => "thunk",
        }
    }

    /// `showType(const Value &)`: like [`Value::type_name`] but more
    /// specific for strings with context and built-in functions.
    pub fn show_type(self) -> String {
        match self {
            Value::String(s) if s.has_context() => "a string with context".to_owned(),
            Value::PrimOp(p) => format!("the built-in function '{}'", p.name),
            Value::PrimOpApp(app) => format!(
                "the partially applied built-in function '{}'",
                primop_app_primop(app).map_or("", |p| p.name)
            ),
            Value::Blackhole => "a black hole".to_owned(),
            Value::Thunk { .. } | Value::Failed(_) => "a thunk".to_owned(),
            Value::App(_) => "a function application".to_owned(),
            v => Value::type_name(v.value_type(), true).to_owned(),
        }
    }

    /// `builtins.typeOf`.
    pub fn type_of(self) -> &'static str {
        match self.value_type() {
            ValueType::Int => "int",
            ValueType::Float => "float",
            ValueType::Bool => "bool",
            ValueType::Null => "null",
            ValueType::String => "string",
            ValueType::Path => "path",
            ValueType::Attrs => "set",
            ValueType::List => "list",
            ValueType::Function => "lambda",
            ValueType::Thunk => "thunk",
        }
    }

    pub fn as_list(self) -> Option<&'a [ValueRef<'a>]> {
        match self {
            Value::List(l) => Some(l.elems),
            _ => None,
        }
    }
}

/// Follows a partial-application chain down to its primop.
pub fn primop_app_primop<'a>(app: &'a PrimOpApp<'a>) -> Option<&'a PrimOp<'a>> {
    let mut cur = app.fun.get();
    loop {
        match cur {
            Value::PrimOp(p) => return Some(p),
            Value::PrimOpApp(a) => cur = a.fun.get(),
            _ => return None,
        }
    }
}

/// A mutable cell holding a value. Forcing updates the cell in place.
#[derive(Debug)]
pub struct ValueCell<'a>(Cell<Value<'a>>);

/// A shared reference to a cell: what environments, attributes and lists
/// hold. (`Value *` in Nix.)
pub type ValueRef<'a> = &'a ValueCell<'a>;

impl<'a> ValueCell<'a> {
    pub const fn new(v: Value<'a>) -> ValueCell<'a> {
        ValueCell(Cell::new(v))
    }

    pub fn get(&self) -> Value<'a> {
        self.0.get()
    }

    pub fn set(&self, v: Value<'a>) {
        self.0.set(v)
    }
}

/// Environments live in `crate::env`; re-exported here because thunks
/// and lambdas refer to them.
pub use crate::env::Env;
