//! What an evaluation does when its heap runs out of address space.

use brix_eval::managed_api::{GcConfig, GcEvaluator, GcStats};
use brix_eval::{Arena, Config, Evaluator, NullHost};

const MIB: usize = 1 << 20;

/// Evaluates the elements of a list, on four workers in the parallel evaluator,
/// in a heap of 16 MiB. The thresholds for ordinary collections are parameters.
fn evaluate(list: &str, threshold_bytes: usize) -> (Result<(), String>, GcStats) {
    let config = GcConfig {
        block_limit_bytes: Some(16 * MIB),
        threshold_bytes,
        ..GcConfig::default()
    };
    evaluate_with(list, 4, config)
}

fn evaluate_with(list: &str, cores: u32, gc: GcConfig) -> (Result<(), String>, GcStats) {
    let arena = Arena::new();
    let host = NullHost;
    let config = Config {
        eval_cores: cores,
        ..Config::default()
    };
    let evaluator = Evaluator::new(&arena, config, &host);
    let mut evaluator = GcEvaluator::new(evaluator, gc).unwrap();
    let result = (|| {
        let list = evaluator.eval_str(list.as_bytes(), b"/")?;
        let mut elements = Vec::new();
        while let Some(element) = evaluator.list_item(&list, elements.len())? {
            elements.push(element);
        }
        evaluator
            .force_many(&elements)
            .into_iter()
            .collect::<Result<(), _>>()
    })();
    let stats = evaluator.gc_stats().clone();
    (result.map_err(|error| error.to_string()), stats)
}

/// Small objects, and lists and strings that take a run of blocks each.
const GARBAGE: [&str; 3] = [
    "builtins.foldl' (sum: n: sum + builtins.length (map (x: x) (builtins.genList (x: x) 1000))) n \
     (builtins.genList (x: x) 200)",
    "builtins.foldl' (sum: n: sum + builtins.length (builtins.genList (x: x) 20000)) n \
     (builtins.genList (x: x) 20)",
    "builtins.foldl' (sum: n: sum + builtins.stringLength (builtins.concatStringsSep (toString n) \
     (builtins.genList (x: \"0123456789\") 10000))) n (builtins.genList (x: x) 20)",
];

#[test]
fn garbage_does_not_count_against_the_limit() {
    for garbage in GARBAGE {
        for elements in [1, 8] {
            let list = format!("builtins.genList (n: {garbage}) {elements}");
            // With the larger threshold only the lack of memory can start a
            // collection.
            for threshold in [MIB, 1 << 40] {
                let (result, stats) = evaluate(&list, threshold);
                assert_eq!(result, Ok(()), "{list}, {stats:?}");
                assert!(stats.collections > 0, "{list}");
            }
        }
    }
}

/// Chunks as large as brix's would use up the heap before any work is done.
#[test]
fn many_workers_share_a_small_heap() {
    for garbage in GARBAGE {
        let list = format!("builtins.genList (n: {garbage}) 32");
        let config = GcConfig {
            block_limit_bytes: Some(64 * MIB),
            threshold_bytes: 1 << 40,
            chunk_bytes: 2 * MIB,
            ..GcConfig::default()
        };
        let (result, stats) = evaluate_with(&list, 16, config);
        assert_eq!(result, Ok(()), "{list}, {stats:?}");
        assert!(stats.major_collections < 100, "{list}, {stats:?}");
    }
}

#[test]
fn a_heap_that_outgrows_the_limit_is_an_error_that_names_it() {
    for element in [
        // One large object, and many small ones that stay alive.
        "builtins.length (builtins.genList (x: x + n) 10000000)",
        "(builtins.foldl' (list: n: { inherit list n; }) null (builtins.genList (x: x) 1000000)).n",
    ] {
        for elements in [1, 8] {
            for threshold in [MIB, 1 << 40] {
                let list = format!("builtins.genList (n: {element}) {elements}");
                let (result, stats) = evaluate(&list, threshold);
                let error = result.unwrap_err();
                assert!(
                    error.contains("garbage collector: the heap is limited to 16 MiB: "),
                    "{error}"
                );
                // It gives up instead of collecting for every little bit. Each
                // element runs out of memory anew.
                assert!(stats.major_collections < 25 * elements, "{stats:?}");
            }
        }
    }
}
