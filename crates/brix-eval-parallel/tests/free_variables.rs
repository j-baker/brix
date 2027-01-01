//! brix-eval's tests of what collections keep, on the parallel evaluator.
extern crate brix_eval_parallel as brix_eval;

#[path = "../../brix-eval/tests/free_variables.rs"]
mod serial;

use std::sync::atomic::{AtomicUsize, Ordering};

use brix_eval::managed_api::{GcConfig, GcEvaluator};
use brix_eval::{Arena, Config, ErrorKind, Evaluator, NullHost, PruneEnvironments};

/// Several evaluation threads share one heap, and the free-variable check runs
/// at rendezvous they reach in the middle of their own work.
#[test]
fn concurrent_jobs_read_only_their_free_variables() {
    run_concurrent_jobs(PruneEnvironments::InMajors, 0);
    run_concurrent_jobs(PruneEnvironments::Always, 0);
}

/// The same with code whose numbers do not fit in a cell. Each thunk and function is
/// then an object of its own, which the worker that evaluates it keeps alive.
#[test]
fn concurrent_jobs_share_closures_that_do_not_fit_in_a_cell() {
    run_concurrent_jobs(PruneEnvironments::InMajors, 1 << 27);
    run_concurrent_jobs(PruneEnvironments::Always, 1 << 27);
}

/// All jobs need the thunk `common`. It is interrupted the first time, and then
/// evaluated again by one job while the others wait for it and a collection runs.
fn run_concurrent_jobs(prune_environments: PruneEnvironments, first_node: u32) {
    let arena = Arena::new();
    let host = NullHost;
    let evaluator = Evaluator::with_builtins(
        &arena,
        Config {
            eval_cores: 4,
            check_free_variables: true,
            prune_environments,
            first_node,
            ..Config::default()
        },
        &host,
        |evaluator| {
            evaluator.add_primop("__tick", 1, &|_, _, _| unreachable!("replaced below"));
        },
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
    let cancellation = evaluator.cancellation();
    let ticks = AtomicUsize::new(0);
    evaluator
        .register_callback("tick", move |cx, _, args| {
            if ticks.fetch_add(1, Ordering::SeqCst) == 0 {
                cancellation.cancel();
            }
            cx.force(&args[0])?;
            cx.collect()?;
            Ok(args[0].clone())
        })
        .unwrap();
    let list = evaluator
        .eval_str(
            b"let shared = builtins.genList (i: { n = i; unused = throw \"unused\"; }) 200;
                  common = builtins.foldl' (sum: e: sum + e.n) (builtins.tick 0) shared;
                  work = k: let
                    table = map (e: with e; { inherit n; twice = n * 2; }) shared;
                    total = builtins.foldl' (sum: e: sum + e.twice) common table;
                    later = { x ? total, y ? x + k }: y;
                  in { inherit total; result = later { }; };
              in map work [ 1 2 3 4 5 6 7 8 ]",
            b"/",
        )
        .unwrap();
    let values: Vec<_> = (0..8)
        .map(|index| evaluator.list_item(&list, index).unwrap().unwrap())
        .collect();
    let interrupted = evaluator.evaluate_many(values.len(), |cx, index| cx.to_json(&values[index]));
    for result in interrupted {
        assert_eq!(result.unwrap_err().kind, ErrorKind::Interrupted);
    }
    evaluator.clear_cancellation();
    let results = evaluator.evaluate_many(values.len(), |cx, index| cx.to_json(&values[index]));
    for (index, result) in results.into_iter().enumerate() {
        let result = String::from_utf8(result.unwrap()).unwrap();
        let expected = format!("{{\"result\":{},\"total\":59700}}", 59700 + index + 1);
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
