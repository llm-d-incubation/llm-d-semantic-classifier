//! Local P-020..P-023 comparison. See specs/0.21-performance/batching/README.md.
use llm_d_sc::classify::{CandleClassifier, ClassificationInput, ClassifierRuntime, ServiceCore};
use llm_d_sc::handoff::InferenceExecutor;
use llm_d_sc::metrics::Metrics;
use llm_d_sc::taxonomy::ClassifierDefinition;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Barrier};
use std::time::Instant;

fn input(text: String) -> ClassificationInput {
    ClassificationInput {
        text,
        requested_signals: vec![],
        session_metadata: Default::default(),
        context_completeness: Default::default(),
    }
}
fn main() {
    let model =
        std::env::var("BATCH_BENCH_MODEL").unwrap_or_else(|_| "artifacts/models/complexity".into());
    let samples: usize = std::env::var("BATCH_BENCH_SAMPLES")
        .unwrap_or_else(|_| "256".into())
        .parse()
        .unwrap();
    assert!(samples >= 32 && samples.is_multiple_of(32));
    let repeats: usize = std::env::var("BATCH_BENCH_REPEATS")
        .unwrap_or_else(|_| "3".into())
        .parse()
        .unwrap();
    assert!(repeats > 0);
    let mut rows = vec![];
    let mut identity = None;
    for repeat in 0..repeats {
        for workers in [1, 4] {
            for mixed in [false, true] {
                // Reverse arm order every repeat to reduce systematic warmup/order bias.
                for batch in if repeat % 2 == 0 { [1, 8] } else { [8, 1] } {
                    for concurrency in [1, 4, 16, 32] {
                        let metrics = Metrics::new();
                        let classifier = CandleClassifier::from_modelcar_with(
                            std::path::Path::new(&model),
                            ClassifierDefinition::built_in("complexity")
                                .unwrap()
                                .unwrap(),
                        )
                        .unwrap();
                        identity = Some(classifier.metadata());
                        let forwards = classifier.forward_call_counter();
                        let tokenizer = llm_d_sc::tokenizer::Tokenizer::load(
                            std::path::Path::new(&model).join("tokenizer.json"),
                        )
                        .unwrap();
                        let core = ServiceCore::with_metrics(classifier, metrics.clone());
                        let seed = "benchmark ".repeat(32);
                        let long = "benchmark ".repeat(240);
                        let lengths = [
                            tokenizer
                                .tokenize(&format!("sample 0 {seed}"))
                                .unwrap()
                                .len(),
                            tokenizer
                                .tokenize(&format!("sample 0 {long}"))
                                .unwrap()
                                .len(),
                        ];
                        let executor = Arc::new(InferenceExecutor::spawn_with_batch_size(
                            core,
                            metrics.clone(),
                            32,
                            workers,
                            batch,
                        ));
                        // Warm the real encoder and each worker with keys disjoint from measurement.
                        let warm: Vec<_> = (0..32)
                            .map(|i| {
                                executor
                                    .try_enqueue(input(format!("warm {i} {seed}")))
                                    .unwrap()
                            })
                            .collect();
                        for rx in warm {
                            rx.blocking_recv().unwrap().unwrap();
                        }
                        let before = metrics.snapshot();
                        let before_forwards = forwards.load(Ordering::SeqCst);
                        let gate = Arc::new(Barrier::new(concurrency + 1));
                        let threads: Vec<_> = (0..concurrency)
                            .map(|client| {
                                let executor = executor.clone();
                                let gate = gate.clone();
                                let seed = seed.clone();
                                let long = long.clone();
                                std::thread::spawn(move || {
                                    let mut latencies = Vec::new();
                                    gate.wait();
                                    for i in 0..samples / concurrency {
                                        let seq = client + i * concurrency;
                                        let body =
                                            if mixed && seq % 2 == 1 { &long } else { &seed };
                                        let start = Instant::now();
                                        executor
                                            .try_enqueue(input(format!("sample {seq} {body}")))
                                            .unwrap()
                                            .blocking_recv()
                                            .unwrap()
                                            .unwrap();
                                        latencies.push(start.elapsed().as_secs_f64() * 1000.0);
                                    }
                                    latencies
                                })
                            })
                            .collect();
                        let start = Instant::now();
                        gate.wait();
                        let mut latencies: Vec<_> = threads
                            .into_iter()
                            .flat_map(|t| t.join().unwrap())
                            .collect();
                        let elapsed = start.elapsed().as_secs_f64();
                        latencies.sort_by(f64::total_cmp);
                        let percentile = |p: f64| {
                            latencies[((p * samples as f64).ceil() as usize)
                                .saturating_sub(1)
                                .min(samples - 1)]
                        };
                        let after = metrics.snapshot();
                        assert_eq!(after.cache_misses - before.cache_misses, samples as u64);
                        assert_eq!(after.cache_hits - before.cache_hits, 0);
                        assert_eq!(after.cache_coalesced - before.cache_coalesced, 0);
                        let row = serde_json::json!({"repeat":repeat,"workers":workers,"batch_size":batch,"concurrency":concurrency,"mixed_lengths":mixed,"approx_token_lengths":if mixed { lengths.to_vec() } else { vec![lengths[0]] },"samples":samples,"cache_mode":"exact/distinct misses; L0 and L2 disabled","warmup":32,"p50_ms":percentile(0.5),"p95_ms":percentile(0.95),"p99_ms":percentile(0.99),"requests_per_second":samples as f64/elapsed,"encoder_forwards":forwards.load(Ordering::SeqCst)-before_forwards,"latencies_ms":latencies});
                        eprintln!("w={workers} b={batch} c={concurrency} mixed={mixed}: {:.1} req/s p99={:.1}ms", samples as f64/elapsed, percentile(0.99));
                        rows.push(row);
                    }
                }
            }
        }
    }
    let id = identity.unwrap();
    let report = serde_json::json!({"model_path":model,"model_revision":id.model_revision,"artifact_digest":id.artifact_digest,"tokenizer_revision":id.tokenizer_revision,"taxonomy_revision":id.taxonomy_revision,"backend":"Candle CPU","transport":"in-process bounded executor, closed-loop clients; includes cache/tokenize/queue/forward/rank","os":std::env::consts::OS,"arch":std::env::consts::ARCH,"logical_cpus":std::thread::available_parallelism().unwrap().get(),"cpu":std::env::var("BATCH_BENCH_CPU").unwrap_or_else(|_| "unspecified".into()),"git_sha":std::process::Command::new("git").args(["rev-parse","HEAD"]).output().map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string()).unwrap_or_default(),"working_tree":"uncommitted batching implementation; retain patch with results","rows":rows});
    println!("{}", serde_json::to_string_pretty(&report).unwrap());
}
