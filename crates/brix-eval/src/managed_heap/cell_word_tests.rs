use std::panic::AssertUnwindSafe;

use brix_gc::raw::RawHeap;

use super::super::heap_layout::{RawEnv, CELL, CLOSURE, DESCRIPTORS, ENV, NUMBER as NUMBER_BOX};
use super::*;

/// A pointer that is stored and compared, never dereferenced.
pub fn fake<T>(address: usize) -> NonNull<T> {
    NonNull::new(std::ptr::without_provenance_mut(address)).unwrap()
}

/// The highest address of a heap object. Everywhere but on wasm32.
const LAST_ADDRESS: usize = (1 << 35) - 8;

/// The derived output names the variant and every field, including a float's sign
/// and a pointer's address.
pub fn shown(value: RawValue) -> String {
    format!("{value:?}")
}

pub fn decoded(word: Word) -> String {
    // SAFETY: nothing collects in these tests, and boxes are in live heaps.
    let (value, copy) = unsafe { (word.decode(), RootedWord::from(word).decode()) };
    assert_eq!(shown(value), shown(copy));
    shown(value)
}

/// The word for a cell, as the heap gets it for a value in a root.
fn encode(value: RawValue) -> Result<Word, NeedsBox> {
    let rooted = RootedWord::new(value);
    // SAFETY: nothing collects.
    assert_eq!(shown(unsafe { rooted.decode() }), shown(value));
    rooted.for_cell()
}

pub fn inline(value: RawValue) -> Word {
    encode(value).unwrap_or_else(|_| panic!("{value:?} needs a box"))
}

/// Values of every variant that fit in a word, with the extremes of each field.
pub fn inline_values() -> Vec<RawValue> {
    // No wildcard arm: a new variant must be added to the list below.
    #[allow(unused)]
    fn exhaustive(value: RawValue) {
        match value {
            RawValue::Int(_)
            | RawValue::Float(_)
            | RawValue::Bool(_)
            | RawValue::Null
            | RawValue::String(_)
            | RawValue::Path(_)
            | RawValue::Attrs(_)
            | RawValue::List(_)
            | RawValue::Lambda { .. }
            | RawValue::PrimOp(_)
            | RawValue::PrimOpApp(_)
            | RawValue::Thunk { .. }
            | RawValue::App(_)
            | RawValue::Blackhole
            | RawValue::Failed(_) => {}
        }
    }
    let mut values = vec![
        RawValue::Int(0),
        RawValue::Int(1),
        RawValue::Int(-1),
        RawValue::Int((1 << 59) - 1),
        RawValue::Int(-(1 << 59)),
        RawValue::Bool(false),
        RawValue::Bool(true),
        RawValue::Null,
        RawValue::PrimOp(0),
        RawValue::PrimOp(u32::MAX as usize),
        RawValue::Blackhole,
    ];
    for address in [8, 0x1_2345_6780, LAST_ADDRESS] {
        values.extend([
            RawValue::String(fake(address)),
            RawValue::Path(fake(address)),
            RawValue::Attrs(fake(address)),
            RawValue::List(fake(address)),
            RawValue::PrimOpApp(fake(address)),
            RawValue::App(fake(address)),
            RawValue::Failed(fake(address)),
        ]);
        for node in [0, 1, BOXED_CODE - 1].map(GlobalNode) {
            let env = fake(address);
            values.extend([
                RawValue::Lambda { node, env },
                RawValue::Thunk { node, env },
            ]);
        }
    }
    values
}

pub fn is_suspension(value: RawValue) -> bool {
    matches!(value, RawValue::Thunk { .. } | RawValue::App(_))
}

fn is_whnf(value: RawValue) -> bool {
    !is_suspension(value) && !matches!(value, RawValue::Blackhole | RawValue::Failed(_))
}

#[test]
fn every_inline_value_survives() {
    let values = inline_values();
    for &value in &values {
        let word = inline(value);
        assert_eq!(decoded(word), shown(value));
        assert_eq!(word.is_whnf(), is_whnf(value), "{value:?}");
        assert_eq!(word.is_suspended(), is_suspension(value), "{value:?}");
        #[cfg(brix_parallel)]
        assert_eq!(word.owner(), None);
        assert!(!word.flag());
        if !matches!(value, RawValue::Int(_)) {
            let flagged = word.with_flag();
            assert!(flagged.flag());
            assert_eq!(decoded(flagged), shown(value));
            assert_eq!(flagged.is_whnf(), is_whnf(value), "{value:?}");
            assert_eq!(flagged.is_suspended(), is_suspension(value), "{value:?}");
        }
    }
    // No two of them share a word.
    for (index, &a) in values.iter().enumerate() {
        for &b in &values[..index] {
            assert!(inline(a) != inline(b), "{a:?} and {b:?}");
        }
    }
}

/// The address of the object a word refers to.
fn target(word: Word) -> Option<NonNull<u8>> {
    word.edge().map(|edge| match edge {
        Edge::Number(number) => number.get().cast(),
        Edge::App(app) => app.get().cast(),
        Edge::Env { env, .. } => env.get().cast(),
        Edge::Closure(closure) => closure.get().cast(),
        Edge::Other(object) => object.get(),
    })
}

#[test]
fn an_edge_is_found_and_can_be_moved() {
    for value in inline_values() {
        let word = inline(value);
        let text = shown(value);
        let has_pointer = text.contains("0x");
        assert_eq!(word.has_edge(), has_pointer, "{text}");
        let Some(edge) = target(word) else {
            assert!(!has_pointer, "{text}");
            continue;
        };
        // The collector is told what code reads an environment.
        match (value, word.edge()) {
            (
                RawValue::Thunk { node, .. } | RawValue::Lambda { node, .. },
                Some(Edge::Env { node: told, .. }),
            ) => assert_eq!(told, node),
            (RawValue::Thunk { .. } | RawValue::Lambda { .. }, _) | (_, Some(Edge::Env { .. })) => {
                panic!("{text}")
            }
            _ => {}
        }
        for word in [word, word.with_flag()] {
            let moved = word.moved(Compressed::new(fake::<u8>(0x4_4444_4440)));
            assert_eq!(moved.flag(), word.flag());
            assert_eq!(target(moved), Some(fake(0x4_4444_4440)));
            // Everything but the pointer is as it was.
            assert_eq!(
                decoded(moved),
                text.replace(&format!("{edge:?}"), "0x444444440")
            );
            assert!(moved.moved(Compressed::new(edge)) == word);
        }
    }
}

pub fn heap(workers: usize) -> RawHeap {
    let config = brix_gc::Config {
        workers,
        chunk_bytes: 4096,
        cell_kind: Some(CELL),
        ..brix_gc::Config::default()
    };
    let mut heap = RawHeap::new(config, &DESCRIPTORS).unwrap();
    // SAFETY: heap_layout's tracers touch nothing but the object they are given.
    unsafe { heap.enable_parallel_tracing() };
    heap
}

pub fn put<T>(heap: &mut RawHeap, kind: usize, value: T) -> NonNull<T> {
    // SAFETY: every caller passes the kind of its type, and the object is
    // initialized before the heap is used again.
    unsafe {
        let object = heap.allocate_slow(kind, size_of::<T>()).unwrap().cast();
        object.write(value);
        object
    }
}

/// An environment without variables.
pub fn env(heap: &mut RawHeap, up: Option<NonNull<RawEnv>>) -> NonNull<RawEnv> {
    // SAFETY: an environment of this size is nothing but its header, and is
    // initialized before the heap is used again.
    unsafe {
        let size = RawEnv::layout(0).unwrap().size();
        let env = heap.allocate_slow(ENV, size).unwrap().cast();
        env.write(RawEnv {
            up: up.map(Compressed::new),
            len: 0,
        });
        env
    }
}

/// What the heap does to store a value, with boxes for nodes from `limit` on.
pub fn store(heap: &mut RawHeap, value: RawValue, limit: u32) -> Word {
    match RootedWord::new_below(value, limit).for_cell() {
        Ok(word) => word,
        Err(NeedsBox::Number(number)) => number.word(put(heap, NUMBER_BOX, number.contents)),
        Err(NeedsBox::Closure(closure)) => closure.word(put(heap, CLOSURE, closure.contents)),
    }
}

#[test]
fn numbers_that_do_not_fit_are_boxed_bit_by_bit() {
    let mut heap = heap(1);
    for int in [1 << 59, -(1 << 59) - 1, 1 << 62, i64::MIN, i64::MAX] {
        assert!(matches!(
            encode(RawValue::Int(int)),
            Err(NeedsBox::Number(_))
        ));
        let word = store(&mut heap, RawValue::Int(int), BOXED_CODE);
        assert!(word.is_whnf() && word.has_edge());
        assert!(matches!(word.edge(), Some(Edge::Number(_))));
        assert_eq!(decoded(word), shown(RawValue::Int(int)));
        assert_eq!(decoded(word.with_flag()), shown(RawValue::Int(int)));
    }
    for bits in [
        0.0_f64.to_bits(),
        (-0.0_f64).to_bits(),
        1.5_f64.to_bits(),
        f64::MIN_POSITIVE.to_bits(),
        f64::INFINITY.to_bits(),
        f64::NEG_INFINITY.to_bits(),
        f64::NAN.to_bits(),
        // Quiet and signalling NaNs with a payload, of either sign.
        0x7ff8_0000_dead_beef,
        0xfff8_0000_dead_beef,
        0x7ff0_0000_0000_0001,
        0xfff7_ffff_ffff_ffff,
    ] {
        let word = store(&mut heap, RawValue::Float(f64::from_bits(bits)), BOXED_CODE);
        assert!(word.is_whnf() && word.has_edge());
        assert!(matches!(word.edge(), Some(Edge::Number(_))));
        // SAFETY: nothing collects.
        let RawValue::Float(float) = (unsafe { word.decode() }) else {
            panic!("a float stays one")
        };
        assert_eq!(float.to_bits(), bits);
    }
}

#[test]
fn nodes_that_do_not_fit_are_boxed_with_their_environment() {
    let mut heap = heap(1);
    let env = env(&mut heap, None);
    for (node, limit, boxed) in [
        (BOXED_CODE - 1, BOXED_CODE, false),
        (BOXED_CODE, BOXED_CODE, true),
        (BOXED_CODE + 1, BOXED_CODE, true),
        // The node of a cleared variable.
        (u32::MAX, BOXED_CODE, true),
        // A limit that small programs reach.
        (6, 7, false),
        (7, 7, true),
        (0, 0, true),
    ] {
        let node = GlobalNode(node);
        for value in [
            RawValue::Lambda { node, env },
            RawValue::Thunk { node, env },
        ] {
            let word = store(&mut heap, value, limit);
            assert!(word.has_edge());
            assert_eq!(target(word) != Some(env.cast()), boxed, "{value:?}");
            assert_eq!(word.boxed_closure().is_some(), boxed, "{value:?}");
            assert_eq!(decoded(word), shown(value));
            assert_eq!(word.is_whnf(), is_whnf(value));
            assert_eq!(word.is_suspended(), is_suspension(value));
        }
    }
}

#[test]
fn what_does_not_fit_is_refused() {
    let refused = |value: RawValue| {
        let message = std::panic::catch_unwind(AssertUnwindSafe(|| encode(value).is_ok()))
            .expect_err("a cell was made that reads as another value");
        message
            .downcast_ref::<String>()
            .cloned()
            .unwrap_or_default()
    };
    for address in [LAST_ADDRESS + 8, 0x1004, usize::MAX - 7] {
        for value in [
            RawValue::String(fake(address)),
            RawValue::App(fake(address)),
            RawValue::Thunk {
                node: GlobalNode(0),
                env: fake(address),
            },
            // Its environment does not fit in the box either.
            RawValue::Lambda {
                node: GlobalNode(u32::MAX),
                env: fake(address),
            },
        ] {
            let message = refused(value);
            assert!(message.contains("compressed pointer"), "{message}");
        }
    }
    let message = refused(RawValue::PrimOp(1 << 32));
    assert!(message.contains("numbered from zero"), "{message}");
}

#[test]
#[should_panic(expected = "0x0000000000000000 is not a cell")]
fn uninitialized_memory_is_not_a_cell() {
    decoded(Word(0));
}
