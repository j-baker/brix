//! brix-eval's tests of what collections keep, on the parallel evaluator.
extern crate brix_eval_parallel as brix_eval;

#[path = "../../brix-eval/tests/free_variables.rs"]
mod serial;

use brix_eval::managed_api::{GcConfig, GcEvaluator};
use brix_eval::{Arena, Config, Evaluator, NullHost, PruneEnvironments};

/// Several evaluation threads share one heap, and the free-variable check runs
/// at rendezvous they reach in the middle of their own work.
#[test]
fn concurrent_jobs_read_only_their_free_variables() {
    run_concurrent_jobs(PruneEnvironments::InMajors);
    run_concurrent_jobs(PruneEnvironments::Always);
}

fn run_concurrent_jobs(prune_environments: PruneEnvironments) {
    let arena = Arena::new();
    let host = NullHost;
    let evaluator = Evaluator::new(
        &arena,
        Config {
            eval_cores: 4,
            check_free_variables: true,
            prune_environments,
            ..Config::default()
        },
        &host,
    );
    let mut evaluator = GcEvaluator::new(
        evaluator,
        GcConfig {
            workers: 4,
            threshold_bytes: 32 << 10,
            chunk_bytes: 4096,
            ..GcConfig::default()
        },
    )
    .unwrap();
    let list = evaluator
        .eval_str(
            b"let shared = builtins.genList (i: { n = i; unused = throw \"unused\"; }) 200;
                  work = k: let
                    table = map (e: with e; { inherit n; twice = n * 2; }) shared;
                    total = builtins.foldl' (sum: e: sum + e.twice) 0 table;
                    later = { x ? total, y ? x + k }: y;
                  in { inherit total; result = later { }; };
              in map work [ 1 2 3 4 5 6 7 8 ]",
            b"/",
        )
        .unwrap();
    let values: Vec<_> = (0..8)
        .map(|index| evaluator.list_item(&list, index).unwrap().unwrap())
        .collect();
    let results = evaluator.evaluate_many(values.len(), |cx, index| cx.to_json(&values[index]));
    for (index, result) in results.into_iter().enumerate() {
        let result = String::from_utf8(result.unwrap()).unwrap();
        let expected = format!("{{\"result\":{},\"total\":39800}}", 39800 + index + 1);
        assert_eq!(result, expected);
    }
    let stats = evaluator.gc_stats();
    assert!(stats.collections > 4);
    // The check leaves no minor collections if those prune nothing.
    assert_eq!(
        stats.minor_collections > 0,
        prune_environments == PruneEnvironments::Always
    );
    assert!(stats.pruned_fields > 0);
}
