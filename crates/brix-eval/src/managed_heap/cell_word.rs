//! What a cell contains, as one 64-bit word.
//!
//! ```text
//!  63    60  59   58                    32 31                     0
//! +--------+----+-------------------------+------------------------+
//! |  kind  |flag|       code number       |       reference        |
//! +--------+----+-------------------------+------------------------+
//! |  INT   |            the number, 60 bits, signed                |
//! +--------+----+----+--------------------+------------------------+
//! |  HOLE  |flag|wait|  owner, 26 bits    |           0            |
//! +--------+----+----+--------------------+------------------------+
//! ```
//!
//! - The reference is a [`Compressed`] pointer, or a built-in function's number.
//! - The code number is the node of a thunk or a function. Programs have far
//!   fewer than 2^27 nodes, but nothing stops one from having more: from
//!   [`BOXED_CODE`] on, that number stands for "see the reference", which is then
//!   a [`RawClosure`] with the whole node and the environment.
//! - Numbers that do not fit are in a [`RawNumber`]: every float, and integers of
//!   more than 60 bits.
//! - The flag is spare: nothing sets it yet. It belongs to the cell and not to its
//!   value, so it stays when a worker claims the cell, gives it back or publishes
//!   a result. An inline integer is the exception: it needs the bit.
//!
//! # A cell that is being evaluated
//!
//! A worker that claims a suspension takes the whole word and leaves a HOLE with
//! its own number. So a running cell refers to nothing, and the collector has
//! nothing to do with it; the worker keeps the suspension alive with its own
//! roots, and restores the cell from those. A HOLE without an owner is the
//! blackhole of the serial build, and in both builds the placeholder of a value
//! that is still being made.
//!
//! Since the word is all there is, one atomic load gives a reader a consistent
//! value and one exchange publishes it. No state is needed in which a reader
//! holds a cell. `cell` has the operations.
//!
//! # A value in a root
//!
//! A root holds the word that a cell with its value would, as a [`RootedWord`], so
//! that values go from cells to roots and back without being taken apart. What a
//! cell would need an object for lies next to the word until it is stored. The kind
//! LOOSE, which no cell has, says so, and the code number says what it is.
//!
//! A root gets the flag along with the value: whoever starts to set flags has to
//! remove them there.

use std::mem::MaybeUninit;
use std::num::NonZeroU32;
use std::ptr::NonNull;

use brix_gc::compressed::Compressed;

use super::heap_layout::{EnvRef, RawApp, RawEnv, RawValue};
#[cfg(brix_parallel)]
use crate::parallel::{WorkerId, MAX_WORKERS};
use crate::value::GlobalNode;

const KIND_SHIFT: u32 = 60;
const CODE_SHIFT: u32 = 32;
const CODE_BITS: u32 = 27;
const CODE_MASK: u64 = (1 << CODE_BITS) - 1;
const REFERENCE_MASK: u64 = u32::MAX as u64;
const FLAG: u64 = 1 << 59;

const _: () = assert!(CODE_SHIFT + CODE_BITS == FLAG.trailing_zeros());
const _: () = assert!(FLAG.trailing_zeros() + 1 == KIND_SHIFT);

/// The code number that says to look in a [`RawClosure`]. Smaller nodes are
/// stored in the word.
pub(super) const BOXED_CODE: u32 = CODE_MASK as u32;

/// A cell of zeros is memory that nobody initialized.
const INVALID: u64 = 0;
const INT: u64 = 1;
/// A [`RawNumber`]; the code number is one of the two below.
const NUMBER: u64 = 2;
const NUMBER_INT: u64 = 0;
const NUMBER_FLOAT: u64 = 1;
/// The code number is one of the three below.
const CONST: u64 = 3;
const CONST_NULL: u64 = 0;
const CONST_FALSE: u64 = 1;
const CONST_TRUE: u64 = 2;
const STRING: u64 = 4;
const PATH: u64 = 5;
const ATTRS: u64 = 6;
const LIST: u64 = 7;
const LAMBDA: u64 = 8;
const PRIMOP: u64 = 9;
const PRIMOP_APP: u64 = 10;
/// From here on, the cell is not a value: one comparison tells.
const FAILED: u64 = 11;
const HOLE: u64 = 12;
/// From here on, the cell is a suspension that can be claimed.
const THUNK: u64 = 13;
const APP: u64 = 14;
/// Not in cells: see [`RootedWord`]. The code number is one of those below, and a
/// closure's reference is its environment.
const LOOSE: u64 = 15;
const LOOSE_INT: u64 = 0;
const LOOSE_FLOAT: u64 = 1;
const LOOSE_LAMBDA: u64 = 2;
const LOOSE_THUNK: u64 = 3;

/// The kinds with a pointer.
const WITH_EDGE: u64 = 1 << NUMBER
    | 1 << STRING
    | 1 << PATH
    | 1 << ATTRS
    | 1 << LIST
    | 1 << LAMBDA
    | 1 << PRIMOP_APP
    | 1 << FAILED
    | 1 << THUNK
    | 1 << APP;

const AWAITED: u64 = 1 << 58;
const OWNER_MASK: u64 = (1 << (58 - CODE_SHIFT)) - 1;
#[cfg(brix_parallel)]
const _: () = assert!(MAX_WORKERS as u64 <= OWNER_MASK);

const INT_BITS: u32 = KIND_SHIFT;

/// The bits of an `i64` or an `f64`; the cell knows which.
#[repr(C, align(8))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct RawNumber(pub u64);

/// What a thunk or a function is made of, when its node does not fit in a cell.
#[repr(C, align(8))]
#[derive(Clone, Copy, Debug)]
pub(crate) struct RawClosure {
    pub node: GlobalNode,
    pub env: EnvRef,
}

const _: () = assert!(size_of::<Word>() == 8 && align_of::<Word>() == 8);
const _: () = assert!(size_of::<RawNumber>() == 8 && align_of::<RawNumber>() == 8);
const _: () = assert!(size_of::<RawClosure>() == 8 && align_of::<RawClosure>() == 8);

/// The contents of a cell. Two are equal if they are the same value or the same
/// suspension, as long as nothing is collected in between.
#[repr(transparent)]
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct Word(u64);

/// A value as a root holds it.
#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) struct RootedWord {
    word: Word,
    /// If the word is LOOSE, the number, or the node of the closure.
    beside: MaybeUninit<u64>,
}

/// An object that has to be made before a value fits in a cell.
#[derive(Debug)]
pub(crate) struct Boxed<T> {
    pub contents: T,
    /// The cell's word, except for the reference.
    head: u64,
}

impl<T> Boxed<T> {
    /// The word of a cell whose object, holding `contents`, is at `object`.
    #[inline]
    pub fn word(&self, object: NonNull<T>) -> Word {
        Word(self.head | reference(object))
    }
}

/// Why a value does not fit in a word of its own.
#[derive(Debug)]
pub(crate) enum NeedsBox {
    Number(Boxed<RawNumber>),
    Closure(Boxed<RawClosure>),
}

/// The pointer in a cell, by what the collector has to know of its target.
pub(crate) enum Edge {
    Number(Compressed<RawNumber>),
    App(Compressed<RawApp>),
    /// The environment of a thunk or function, whose code is at `node`.
    Env {
        env: EnvRef,
        node: GlobalNode,
    },
    Closure(Compressed<RawClosure>),
    /// An object whose kind has to be looked up.
    Other(Compressed<u8>),
}

#[inline(always)]
fn reference<T>(pointer: NonNull<T>) -> u64 {
    u64::from(Compressed::new(pointer).bits().get())
}

const fn head(kind: u64, code: u64) -> u64 {
    assert!(code <= CODE_MASK);
    kind << KIND_SHIFT | code << CODE_SHIFT
}

impl Word {
    /// What a placeholder holds, and in the serial build a cell that is being
    /// evaluated.
    pub const BLACKHOLE: Self = Self(head(HOLE, 0));

    /// The word for a suspended application.
    #[inline(always)]
    pub fn app(app: NonNull<RawApp>) -> Self {
        Self(head(APP, 0) | reference(app))
    }

    /// The word for a thunk that is in an object of its own.
    #[inline]
    pub fn boxed_thunk(closure: NonNull<RawClosure>) -> Self {
        Self(head(THUNK, u64::from(BOXED_CODE)) | reference(closure))
    }

    /// The object of a thunk or function that has one.
    #[inline(always)]
    pub fn boxed_closure(self) -> Option<NonNull<RawClosure>> {
        let boxed = matches!(self.kind(), LAMBDA | THUNK) && self.code() == u64::from(BOXED_CODE);
        // SAFETY: both kinds have a pointer.
        boxed.then(|| unsafe { self.pointer() })
    }

    /// Whether a thunk or function with this node needs an object of its own.
    #[inline(always)]
    pub fn needs_closure(node: GlobalNode) -> bool {
        node.0 >= BOXED_CODE
    }

    /// The word for a thunk, unless it [needs an object](Self::needs_closure).
    #[inline(always)]
    pub fn thunk(node: GlobalNode, env: NonNull<RawEnv>) -> Option<Self> {
        Self::closure_below(BOXED_CODE, THUNK, node, env)
    }

    #[inline(always)]
    fn closure_below(
        limit: u32,
        kind: u64,
        node: GlobalNode,
        env: NonNull<RawEnv>,
    ) -> Option<Self> {
        debug_assert!(limit <= BOXED_CODE);
        let code = u64::from(node.0) << CODE_SHIFT;
        (node.0 < limit).then(|| Self(kind << KIND_SHIFT | code | reference(env)))
    }

    /// The word for an integer, if it has at most 60 bits.
    #[inline(always)]
    fn int(int: i64) -> Option<Self> {
        // Shifting out the kind's bits and back loses nothing if they only repeat
        // the sign.
        const SPARE: u32 = u64::BITS - INT_BITS;
        (int << SPARE >> SPARE == int)
            .then_some(Self(INT << KIND_SHIFT | int as u64 & ((1 << INT_BITS) - 1)))
    }

    #[inline(always)]
    fn object<T>(kind: u64, object: NonNull<T>) -> Self {
        Self(head(kind, 0) | reference(object))
    }

    /// The value, with ordinary pointers. A cell that is being evaluated reads as
    /// a blackhole.
    ///
    /// This is meant for callers that match on the result: the two matches become
    /// one, and "is it a set?" a single comparison. A panic for what is not a cell
    /// would prevent that, by making each kind a case of its own, so release builds
    /// read that as a blackhole. The collector does check, in every build.
    ///
    /// # Safety
    /// Nothing may have been collected since this word was read from a live cell.
    #[inline(always)]
    pub unsafe fn decode(self) -> RawValue {
        // SAFETY: forwarded caller contract.
        unsafe {
            self.decode_or(|| {
                self.debug_check(false);
                RawValue::Blackhole
            })
        }
    }

    /// `decode`, with the value of a word that is LOOSE.
    ///
    /// # Safety
    /// As for `decode`.
    #[inline(always)]
    unsafe fn decode_or(self, loose: impl FnOnce() -> RawValue) -> RawValue {
        // SAFETY: the kind says what the word was made from a pointer to.
        unsafe {
            match self.kind() {
                INT => RawValue::Int(
                    ((self.0 << (u64::BITS - INT_BITS)) as i64) >> (u64::BITS - INT_BITS),
                ),
                NUMBER => {
                    let RawNumber(bits) = self.pointer::<RawNumber>().read();
                    self.debug_check(self.code() <= NUMBER_FLOAT);
                    match self.code() {
                        NUMBER_INT => RawValue::Int(bits as i64),
                        _ => RawValue::Float(f64::from_bits(bits)),
                    }
                }
                CONST => {
                    self.debug_check(self.code() <= CONST_TRUE);
                    match self.code() {
                        CONST_NULL => RawValue::Null,
                        CONST_FALSE => RawValue::Bool(false),
                        _ => RawValue::Bool(true),
                    }
                }
                STRING => RawValue::String(self.pointer()),
                PATH => RawValue::Path(self.pointer()),
                ATTRS => RawValue::Attrs(self.pointer()),
                LIST => RawValue::List(self.pointer()),
                LAMBDA => {
                    let RawClosure { node, env } = self.closure();
                    RawValue::Lambda {
                        node,
                        env: env.get(),
                    }
                }
                PRIMOP => RawValue::PrimOp((self.0 & REFERENCE_MASK) as usize),
                PRIMOP_APP => RawValue::PrimOpApp(self.pointer()),
                FAILED => RawValue::Failed(self.pointer()),
                THUNK => {
                    let RawClosure { node, env } = self.closure();
                    RawValue::Thunk {
                        node,
                        env: env.get(),
                    }
                }
                APP => RawValue::App(self.pointer()),
                LOOSE => loose(),
                _ => {
                    self.debug_check(self.kind() == HOLE);
                    RawValue::Blackhole
                }
            }
        }
    }

    /// Whether this is a value in weak head normal form: not a suspension, not a
    /// blackhole and not a failure.
    #[inline(always)]
    pub fn is_whnf(self) -> bool {
        self.debug_check(self.kind() != INVALID);
        self.0 < FAILED << KIND_SHIFT
    }

    /// Whether this is an unevaluated expression or application that no worker
    /// has claimed.
    #[inline(always)]
    pub fn is_suspended(self) -> bool {
        self.0 >= THUNK << KIND_SHIFT
    }

    /// The worker evaluating this cell.
    #[cfg(brix_parallel)]
    #[inline]
    pub fn owner(self) -> Option<WorkerId> {
        if self.kind() != HOLE {
            return None;
        }
        let owner = (self.0 >> CODE_SHIFT & OWNER_MASK) as usize;
        owner.checked_sub(1).map(WorkerId::from_index)
    }

    /// What `worker` leaves behind when it takes this suspension.
    #[cfg(brix_parallel)]
    #[inline(always)]
    pub fn claimed_by(self, worker: WorkerId) -> Self {
        let owner = (worker.index() as u64 + 1) << CODE_SHIFT;
        Self(HOLE << KIND_SHIFT | self.0 & FLAG | owner)
    }

    /// Whether another worker waits for the one that evaluates this cell.
    #[cfg(brix_parallel)]
    #[inline(always)]
    pub fn is_awaited(self) -> bool {
        self.kind() == HOLE && self.0 & AWAITED != 0
    }

    #[cfg(brix_parallel)]
    pub fn awaited(self) -> Self {
        debug_assert!(self.owner().is_some());
        Self(self.0 | AWAITED)
    }

    /// This value in a cell that has held `previous`, whose flag it takes over.
    #[cfg(brix_parallel)]
    #[inline(always)]
    pub fn with_flag_of(self, previous: Self) -> Self {
        let flag = if self.kind() == INT {
            0
        } else {
            previous.0 & FLAG
        };
        Self(self.0 | flag)
    }

    /// The value without what belongs to its cell.
    #[cfg(brix_parallel)]
    #[inline(always)]
    pub fn without_flag(self) -> Self {
        debug_assert!(self.kind() != INT, "the bit is a digit");
        Self(self.0 & !FLAG)
    }

    #[cfg(test)]
    pub fn flag(self) -> bool {
        self.kind() != INT && self.0 & FLAG != 0
    }

    #[cfg(test)]
    pub fn with_flag(self) -> Self {
        assert!(self.kind() != INT, "an integer has no flag");
        Self(self.0 | FLAG)
    }

    #[cfg(brix_parallel)]
    #[inline(always)]
    pub const fn bits(self) -> u64 {
        self.0
    }

    /// The word with these [`bits`](Self::bits).
    #[cfg(brix_parallel)]
    #[inline(always)]
    pub fn from_bits(bits: u64) -> Self {
        Self(bits)
    }

    /// Whether the cell refers to another object. Cheaper than asking for
    /// [`edge`](Self::edge).
    #[inline(always)]
    pub fn has_edge(self) -> bool {
        WITH_EDGE >> self.kind() & 1 != 0
    }

    /// The object this cell keeps alive, for the collector. Aborts if this is not a
    /// cell: a collection cannot be left half done.
    #[inline(always)]
    pub fn edge(self) -> Option<Edge> {
        // SAFETY: these are the kinds with a pointer, and the kind says to what.
        unsafe {
            Some(match self.kind() {
                INT | CONST | PRIMOP | HOLE => return None,
                NUMBER => Edge::Number(self.reference()),
                APP | PRIMOP_APP => Edge::App(self.reference()),
                LAMBDA | THUNK if self.code() == u64::from(BOXED_CODE) => {
                    Edge::Closure(self.reference())
                }
                LAMBDA | THUNK => Edge::Env {
                    env: self.reference(),
                    node: GlobalNode(self.code() as u32),
                },
                STRING | PATH | ATTRS | LIST | FAILED => Edge::Other(self.reference()),
                _ => self.abort_collection(),
            })
        }
    }

    /// The same cell after the collector has moved its object to `target`.
    #[inline(always)]
    pub fn moved<T>(self, target: Compressed<T>) -> Self {
        debug_assert!(self.0 & REFERENCE_MASK != 0);
        Self(self.0 & !REFERENCE_MASK | u64::from(target.bits().get()))
    }

    #[inline(always)]
    fn kind(self) -> u64 {
        self.0 >> KIND_SHIFT
    }

    #[inline(always)]
    fn code(self) -> u64 {
        self.0 >> CODE_SHIFT & CODE_MASK
    }

    /// # Safety
    /// This kind of cell must have a pointer, which is not zero.
    #[inline(always)]
    unsafe fn reference<T>(self) -> Compressed<T> {
        let bits = (self.0 & REFERENCE_MASK) as u32;
        debug_assert!(bits != 0);
        // SAFETY: every word with such a kind was made from a pointer.
        Compressed::from_bits(unsafe { NonZeroU32::new_unchecked(bits) })
    }

    /// # Safety
    /// As for `reference`.
    #[inline(always)]
    unsafe fn pointer<T>(self) -> NonNull<T> {
        // SAFETY: forwarded caller contract.
        unsafe { self.reference().get() }
    }

    /// The node and environment of a thunk or function, wherever they are.
    ///
    /// # Safety
    /// As for `decode`.
    #[inline(always)]
    unsafe fn closure(self) -> RawClosure {
        // SAFETY: both kinds have a pointer, and the boxed code number is only
        // used with one to such an object.
        unsafe {
            if self.code() == u64::from(BOXED_CODE) {
                return self.pointer::<RawClosure>().read();
            }
            RawClosure {
                node: GlobalNode(self.code() as u32),
                env: self.reference(),
            }
        }
    }

    #[inline(always)]
    #[track_caller]
    fn debug_check(self, is_cell: bool) {
        debug_assert!(is_cell, "internal error: {:#018x} is not a cell", self.0);
    }

    #[cold]
    #[inline(never)]
    fn abort_collection(self) -> ! {
        eprintln!(
            "internal error: the collector found {:#018x} in a cell",
            self.0
        );
        std::process::abort()
    }
}

impl From<Word> for RootedWord {
    #[inline(always)]
    fn from(word: Word) -> Self {
        debug_assert!(word.kind() != LOOSE, "a cell has no loose parts");
        Self {
            word,
            beside: MaybeUninit::uninit(),
        }
    }
}

impl RootedWord {
    /// # Panics
    /// If a pointer is not one to heap memory.
    #[inline(always)]
    pub fn new(value: RawValue) -> Self {
        Self::new_below(value, BOXED_CODE)
    }

    /// `new`, with nodes from `limit` on next to the word, for tests of that.
    #[inline(always)]
    fn new_below(value: RawValue, limit: u32) -> Self {
        let closure = |kind, loose, node: GlobalNode, env| {
            let loose = || (Word(head(LOOSE, loose) | reference(env)), u64::from(node.0));
            Word::closure_below(limit, kind, node, env).ok_or_else(loose)
        };
        let number = |which, bits| (Word(head(LOOSE, which)), bits);
        let word = match value {
            RawValue::Int(int) => Word::int(int).ok_or_else(|| number(LOOSE_INT, int as u64)),
            RawValue::Float(float) => Err(number(LOOSE_FLOAT, float.to_bits())),
            RawValue::Lambda { node, env } => closure(LAMBDA, LOOSE_LAMBDA, node, env),
            RawValue::Thunk { node, env } => closure(THUNK, LOOSE_THUNK, node, env),
            RawValue::Null => Ok(Word(head(CONST, CONST_NULL))),
            RawValue::Bool(false) => Ok(Word(head(CONST, CONST_FALSE))),
            RawValue::Bool(true) => Ok(Word(head(CONST, CONST_TRUE))),
            RawValue::String(p) => Ok(Word::object(STRING, p)),
            RawValue::Path(p) => Ok(Word::object(PATH, p)),
            RawValue::Attrs(p) => Ok(Word::object(ATTRS, p)),
            RawValue::List(p) => Ok(Word::object(LIST, p)),
            RawValue::PrimOp(id) => {
                let id = u32::try_from(id).expect("built-in functions are numbered from zero");
                Ok(Word(head(PRIMOP, 0) | u64::from(id)))
            }
            RawValue::PrimOpApp(p) => Ok(Word::object(PRIMOP_APP, p)),
            RawValue::Failed(p) => Ok(Word::object(FAILED, p)),
            RawValue::Blackhole => Ok(Word::BLACKHOLE),
            RawValue::App(p) => Ok(Word::app(p)),
        };
        match word {
            Ok(word) => word.into(),
            Err((word, beside)) => Self {
                word,
                beside: MaybeUninit::new(beside),
            },
        }
    }

    /// The word for a cell, or the object it needs. Making that is up to the
    /// caller, who knows whether it can collect.
    #[inline(always)]
    pub fn for_cell(self) -> Result<Word, NeedsBox> {
        if self.word.0 >= LOOSE << KIND_SHIFT {
            return Err(self.needs_box());
        }
        // The value of a cell that was being evaluated. Nobody evaluates this one.
        #[cfg(brix_parallel)]
        if self.word.kind() == HOLE {
            return Ok(Word::BLACKHOLE);
        }
        Ok(self.word)
    }

    #[cold]
    #[inline(never)]
    fn needs_box(self) -> NeedsBox {
        let number = |which| {
            NeedsBox::Number(Boxed {
                contents: RawNumber(self.beside()),
                head: head(NUMBER, which),
            })
        };
        let closure = |kind| {
            NeedsBox::Closure(Boxed {
                contents: self.closure(),
                head: head(kind, u64::from(BOXED_CODE)),
            })
        };
        match self.word.code() {
            LOOSE_INT => number(NUMBER_INT),
            LOOSE_FLOAT => number(NUMBER_FLOAT),
            LOOSE_LAMBDA => closure(LAMBDA),
            _ => closure(THUNK),
        }
    }

    /// The value, with ordinary pointers: see [`Word::decode`].
    ///
    /// # Safety
    /// Nothing may have been collected since this was read from a root.
    #[inline(always)]
    pub unsafe fn decode(self) -> RawValue {
        let loose = || match self.word.code() {
            LOOSE_INT => RawValue::Int(self.beside() as i64),
            LOOSE_FLOAT => RawValue::Float(f64::from_bits(self.beside())),
            kind => {
                let RawClosure { node, env } = self.closure();
                let env = env.get();
                if kind == LOOSE_LAMBDA {
                    RawValue::Lambda { node, env }
                } else {
                    RawValue::Thunk { node, env }
                }
            }
        };
        // SAFETY: forwarded caller contract.
        unsafe { self.word.decode_or(loose) }
    }

    /// The object this root keeps alive, for the collector: see [`Word::edge`].
    #[inline(always)]
    pub fn edge(self) -> Option<Edge> {
        if self.word.kind() != LOOSE {
            return self.word.edge();
        }
        (self.word.code() >= LOOSE_LAMBDA).then(|| {
            let RawClosure { node, env } = self.closure();
            Edge::Env { env, node }
        })
    }

    /// The same value after the collector has moved its object to `target`.
    #[inline(always)]
    pub fn moved<T>(self, target: Compressed<T>) -> Self {
        Self {
            word: self.word.moved(target),
            ..self
        }
    }

    #[inline(always)]
    fn beside(self) -> u64 {
        assert!(self.word.kind() == LOOSE);
        // SAFETY: such a word is only made together with what lies beside it.
        unsafe { self.beside.assume_init() }
    }

    /// A loose closure.
    #[inline(always)]
    fn closure(self) -> RawClosure {
        assert!(self.word.code() >= LOOSE_LAMBDA);
        RawClosure {
            node: GlobalNode(self.beside() as u32),
            // SAFETY: a loose closure's word was made from a pointer.
            env: unsafe { self.word.reference() },
        }
    }
}

#[cfg(test)]
#[path = "cell_word_tests.rs"]
pub(super) mod tests;
