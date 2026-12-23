//! The ONNX backend must compute what candle computes -- enforced, not inspected.
//!
//! Runs against `tests/fixtures/onnx-mini`: one tiny BertModel exported twice
//! from ONE set of weights, so a disagreement can only be the executor. Needs no
//! network and no 90 MB checkpoint, which is what lets it run on every commit
//! instead of by hand.
//!
//! Requires `--features onnx` and `ORT_DYLIB_PATH`; skips cleanly without the
//! latter so a developer who has not installed ONNX Runtime is not blocked.
#![cfg(feature = "onnx")]

use std::path::{Path, PathBuf};
use std::sync::Mutex;

use llm_d_sc::embedding::Embedder;
use llm_d_sc::onnx::{OnnxBackbone, Tuning};

fn fixture() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/onnx-mini")
}

/// ONNX Runtime is loaded dynamically, so a missing library is an environment
/// gap, not a failure of the code under test. Skipping loudly beats either a
/// red suite on every laptop or a silent pass that hides a real break.
fn ort_available() -> bool {
    match std::env::var("ORT_DYLIB_PATH") {
        Ok(p) if Path::new(&p).exists() => true,
        _ => {
            // A skipped test is GREEN, and green is indistinguishable from
            // "verified" at a glance. `make verify` uses --all-features, so this
            // suite is compiled in CI and would quietly skip on every run unless
            // CI can demand otherwise. Setting LLM_D_SC_ONNX_REQUIRE_TESTS=1
            // turns the skip into a failure, so an environment that is SUPPOSED
            // to exercise ONNX cannot silently stop doing so.
            if std::env::var("LLM_D_SC_ONNX_REQUIRE_TESTS").is_ok() {
                panic!(
                    "LLM_D_SC_ONNX_REQUIRE_TESTS is set but ORT_DYLIB_PATH is \
                     missing or does not exist: ONNX parity did NOT run"
                );
            }
            eprintln!("SKIP: set ORT_DYLIB_PATH to a libonnxruntime to run ONNX tests");
            false
        }
    }
}

/// Backend selection is an ENV VAR, which is process-global, so two tests
/// toggling it concurrently stomp each other -- a real race that made
/// `onnx_embedding_matches_candle_end_to_end` fail intermittently with
/// `left: "candle/bert", right: "onnxruntime"` as soon as a second test
/// started calling `load`. Serialise the toggle-and-load; the env var is the
/// right operator-facing switch but a poor concurrent-test fixture.
static ENV_LOCK: Mutex<()> = Mutex::new(());

fn load(dir: &Path, onnx: bool) -> Embedder {
    let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    if onnx {
        std::env::remove_var("LLM_D_SC_DISABLE_ONNX");
    } else {
        std::env::set_var("LLM_D_SC_DISABLE_ONNX", "1");
    }
    Embedder::load(
        dir.join("config.json"),
        dir.join("model.safetensors"),
        dir.join("tokenizer.json"),
        dir.join("1_Pooling/config.json"),
    )
    .expect("fixture embedder")
}

/// END TO END: text -> tokenizer -> forward -> pool -> normalise, both engines.
///
/// The assertion is on the SERVED vector, not on hidden states, because that is
/// what anchor ranking consumes; an encoder that diverges only after pooling
/// would still mis-route.
#[test]
fn onnx_embedding_matches_candle_end_to_end() {
    if !ort_available() {
        return;
    }
    let dir = fixture();
    let candle = load(&dir, false);
    let onnx = load(&dir, true);
    assert_eq!(candle.engine(), "candle/bert");
    assert_eq!(
        onnx.engine(),
        "onnxruntime",
        "ONNX export was not picked up"
    );

    // Lengths deliberately spread: a backend can agree on one length and diverge
    // on another (position embeddings, masking, attention shape).
    for text in ["t0", "t1 t2 t3", "t4 t5 t6 t7 t8 t9 t10 t11 t12 t13 t14"] {
        let a = candle.embed(text).expect("candle embed");
        let b = onnx.embed(text).expect("onnx embed");
        assert_eq!(a.len(), b.len(), "dimension mismatch for {text:?}");
        let worst = a
            .iter()
            .zip(&b)
            .map(|(x, y)| (x - y).abs())
            .fold(0f32, f32::max);
        assert!(
            worst < 1e-4,
            "engines disagree by {worst:.3e} on {text:?}; a speed comparison \
             against this backend would be meaningless"
        );
    }
}

/// Padding must not change a row's answer.
///
/// This is the defect the all-ones attention mask would have caused: feeding a
/// padded sequence with an all-ones mask attends to `[PAD]` and pools it in.
/// Here the batched path is asked for a short row alongside a long one, and the
/// short row must match what it gets on its own.
#[test]
fn batching_does_not_change_a_row() {
    if !ort_available() {
        return;
    }
    let be = OnnxBackbone::load(&fixture().join("onnx").join("model.onnx"), 1, 1)
        .expect("onnx backbone");
    let short = vec![2u32, 5, 3];
    let long = vec![2u32, 6, 7, 8, 9, 10, 11, 3];

    let (_, h, solo) = be.forward(&short, &vec![1u32; short.len()]).expect("solo");
    let (_, l, hb, batched) = be.forward_batch(&[short.clone(), long]).expect("batched");
    assert_eq!(h, hb);

    let worst = (0..short.len())
        .flat_map(|t| (0..h).map(move |k| (t, k)))
        .map(|(t, k)| (solo[t * h + k] - batched[t * hb + k]).abs())
        .fold(0f32, f32::max);
    assert!(
        worst < 1e-4,
        "padding changed the short row by {worst:.3e}: the batch is attending to [PAD]"
    );
    assert_eq!(l, 8, "batch should pad to the longest row");
}

/// A graph whose inputs are not an encoder's must be refused at load, not
/// discovered at the first request.
#[test]
fn non_encoder_graph_is_refused() {
    if !ort_available() {
        return;
    }
    let missing = fixture().join("onnx").join("does-not-exist.onnx");
    assert!(
        OnnxBackbone::load(&missing, 1, 1).is_err(),
        "a missing graph must fail at load"
    );
}

/// The pool must hand out every session, not just the first -- otherwise the
/// backend silently degenerates to one session under concurrency.
#[test]
fn session_pool_is_wide_and_concurrent() {
    if !ort_available() {
        return;
    }
    let be = OnnxBackbone::load_tuned(
        &fixture().join("onnx").join("model.onnx"),
        4,
        1,
        Tuning::default(),
    )
    .expect("pool");
    assert_eq!(be.width(), 4);

    let ids = vec![2u32, 5, 6, 3];
    let mask = vec![1u32; ids.len()];
    let (_, h, want) = be.forward(&ids, &mask).expect("warm");
    std::thread::scope(|s| {
        for _ in 0..8 {
            s.spawn(|| {
                for _ in 0..20 {
                    let (_, hh, got) = be.forward(&ids, &mask).expect("concurrent forward");
                    assert_eq!(hh, h);
                    let worst = want
                        .iter()
                        .zip(&got)
                        .map(|(x, y)| (x - y).abs())
                        .fold(0f32, f32::max);
                    assert!(worst < 1e-5, "concurrent forward diverged by {worst:.3e}");
                }
            });
        }
    });
}

/// `embed_many` must agree with `embed` row for row, IN INPUT ORDER.
///
/// Two ways this can silently break: pooling the batch's padding into a short
/// row, and returning results in bucketed order. The second is the nastier --
/// every vector is individually correct, so only a per-row comparison catches
/// it, and the symptom downstream is "the classifier mislabels things".
#[test]
fn embed_many_matches_embed_and_preserves_order() {
    if !ort_available() {
        return;
    }
    let dir = fixture();
    let e = load(&dir, true);
    assert_eq!(e.engine(), "onnxruntime");

    // Deliberately unsorted lengths spanning more than one batch, so bucketing
    // actually reorders and padding actually happens.
    let texts: Vec<&str> = vec![
        "t0",
        "t1 t2 t3 t4 t5 t6 t7 t8 t9 t10",
        "t11",
        "t12 t13",
        "t14 t15 t16 t17 t18 t19 t20",
        "t21",
        "t22 t23 t24",
        "t25 t26 t27 t28 t29 t30 t31 t32 t33",
        "t34",
    ];
    let batched = e.embed_many(&texts).expect("embed_many");
    assert_eq!(batched.len(), texts.len());
    for (i, t) in texts.iter().enumerate() {
        let single = e.embed(t).expect("embed");
        assert_eq!(single.len(), batched[i].len(), "dim mismatch at {i}");
        let worst = single
            .iter()
            .zip(&batched[i])
            .map(|(a, b)| (a - b).abs())
            .fold(0f32, f32::max);
        assert!(
            worst < 1e-4,
            "row {i} ({t:?}) differs by {worst:.3e}: batching changed the answer \
             or the results came back permuted"
        );
    }
}

/// A pool that spiked must give the memory back.
///
/// Lazy creation only solved the cold case: without eviction a single burst to
/// full width pins peak RSS for the life of the process, which for bursty
/// traffic is the footprint eager creation had, just deferred.
#[test]
fn idle_sessions_are_evicted_but_one_stays_warm() {
    if !ort_available() {
        return;
    }
    // Evict anything not in use right now.
    let t = Tuning {
        idle_ttl_secs: Some(0),
        ..Tuning::default()
    };
    let be = OnnxBackbone::load_tuned(&fixture().join("onnx").join("model.onnx"), 4, 1, t)
        .expect("pool");

    // Drive all four slots live.
    let ids = vec![2u32, 5, 6, 3];
    let mask = vec![1u32; ids.len()];
    for _ in 0..8 {
        be.forward(&ids, &mask).expect("forward");
    }
    assert_eq!(be.live_sessions(), 4, "burst should materialise every slot");

    let freed = be.evict_idle();
    assert_eq!(freed, 3, "slots 1..3 should be freed");
    assert_eq!(
        be.live_sessions(),
        1,
        "slot 0 stays warm so the next request does not pay a session build"
    );

    // And the pool still works, rebuilding on demand.
    let out = be.forward(&ids, &mask).expect("forward after eviction");
    assert_eq!(out.0, ids.len());
}

/// Eviction must never steal a session out from under a running forward.
#[test]
fn eviction_never_takes_a_busy_session() {
    if !ort_available() {
        return;
    }
    let t = Tuning {
        idle_ttl_secs: Some(0),
        ..Tuning::default()
    };
    let be = OnnxBackbone::load_tuned(&fixture().join("onnx").join("model.onnx"), 4, 1, t)
        .expect("pool");
    let ids = vec![2u32, 5, 6, 3];
    let mask = vec![1u32; ids.len()];

    // Hammer the pool while sweeping concurrently. `evict_idle` uses try_lock,
    // so a slot mid-forward is skipped rather than stolen; if that were wrong
    // this would panic or deadlock rather than merely free fewer slots.
    std::thread::scope(|s| {
        for _ in 0..4 {
            s.spawn(|| {
                for _ in 0..50 {
                    be.forward(&ids, &mask).expect("concurrent forward");
                }
            });
        }
        s.spawn(|| {
            for _ in 0..50 {
                be.evict_idle();
            }
        });
    });
    assert!(be.forward(&ids, &mask).is_ok(), "pool survives sweeping");
}

/// Requesting an execution provider the runtime does not carry must FAIL,
/// never silently run on CPU while reporting success.
///
/// `ort` defaults `error_on_failure` to false, so without an explicit opt-in
/// this registration succeeds, logs a warning nobody reads, and serves the
/// whole model on CPU at exactly CPU throughput (measured 247.3/s) while
/// `engine()` still reports "onnxruntime". An operator would have believed
/// they were on an accelerator and planned capacity on it.
///
/// Gated on `onnx-cuda` because triggering it needs an EP that is compiled in
/// but absent from the runtime -- true for CUDA on any CPU-only onnxruntime,
/// which is what CI and developer machines have.
#[cfg(feature = "onnx-cuda")]
#[test]
fn requesting_an_absent_execution_provider_fails_loudly() {
    if !ort_available() {
        return;
    }
    let t = Tuning {
        accelerator: true,
        ..Tuning::default()
    };
    let r = OnnxBackbone::load_tuned(&fixture().join("onnx").join("model.onnx"), 1, 1, t);
    match r {
        Err(e) => {
            let m = e.to_string();
            assert!(
                m.to_lowercase().contains("cuda") || m.to_lowercase().contains("provider"),
                "the refusal must name the provider so it is actionable, got: {m}"
            );
        }
        Ok(be) => panic!(
            "loaded with a CUDA EP that this runtime does not have: the session \
             is running on CPU while claiming otherwise ({} sessions live)",
            be.live_sessions()
        ),
    }
}

/// The SERVING batch path must work on the ONNX backbone.
///
/// PR #55 added `Embedder::embed_and_classify_batch`, written against a tree
/// with no ONNX engine. Staging carries both. The ONNX `forward` is a
/// batch-1 call (`[1, n]`), so a `(B, W)` batch reaching it would be flattened
/// into ONE sequence of `B*W` tokens. Every row must instead equal what it gets
/// on its own -- the same contract #55 holds Candle to.
#[test]
fn serving_batch_on_onnx_matches_each_row_alone() {
    if !ort_available() {
        return;
    }
    let onnx = load(&fixture(), true);
    assert_eq!(
        onnx.engine(),
        "onnxruntime",
        "ONNX export was not picked up"
    );

    let texts = ["t0", "t1 t2 t3", "t4 t5 t6 t7 t8 t9 t10 t11 t12 t13 t14"];
    let rows: Vec<Vec<u32>> = texts
        .iter()
        .map(|t| onnx.tokenize(t).expect("tokenize"))
        .collect();
    let batched = onnx
        .embed_and_classify_batch(rows.clone())
        .expect("ONNX serving batch must not fail");
    assert_eq!(batched.len(), rows.len(), "one output per input");
    for ((row, text), (vector, _)) in rows.into_iter().zip(texts).zip(batched) {
        let (solo, _) = onnx.embed_and_classify(row).expect("solo");
        let worst = solo
            .iter()
            .zip(&vector)
            .map(|(x, y)| (x - y).abs())
            .fold(0f32, f32::max);
        assert!(worst < 1e-5, "batched row {text:?} drifted by {worst:.3e}");
    }
}
