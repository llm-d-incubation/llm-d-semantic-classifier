#![cfg(feature = "server")]
//! Opportunistic batching preserves the bounded per-request contract.
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

use llm_d_sc::classify::{
    ClassificationInput, ClassificationResult, ClassifierRuntime, ClassifyError, ClassifyService,
    ContextCompleteness, Embedding, RuntimeMetadata, ServiceCore,
};
use llm_d_sc::handoff::InferenceExecutor;
use llm_d_sc::metrics::Metrics;

fn input(text: &str) -> ClassificationInput {
    ClassificationInput {
        text: text.into(),
        requested_signals: vec![],
        session_metadata: Default::default(),
        context_completeness: ContextCompleteness::Full,
    }
}

struct RecordingRuntime {
    batches: Arc<Mutex<Vec<Vec<String>>>>,
    started: mpsc::SyncSender<()>,
    release: Mutex<mpsc::Receiver<()>>,
}
impl ClassifierRuntime for RecordingRuntime {
    fn metadata(&self) -> RuntimeMetadata {
        ClassifyService::from_synthetic_fixtures().metadata()
    }
    fn embed(&self, input: &ClassificationInput) -> Result<Embedding, ClassifyError> {
        ClassifyService::from_synthetic_fixtures().embed(input)
    }
    fn rank(
        &self,
        e: &Embedding,
        input: &ClassificationInput,
    ) -> Result<ClassificationResult, ClassifyError> {
        ClassifyService::from_synthetic_fixtures().rank(e, input)
    }
    fn classify(&self, input: ClassificationInput) -> Result<ClassificationResult, ClassifyError> {
        self.classify_batch(vec![input]).pop().unwrap()
    }
    fn classify_batch(
        &self,
        inputs: Vec<ClassificationInput>,
    ) -> Vec<Result<ClassificationResult, ClassifyError>> {
        self.batches
            .lock()
            .unwrap()
            .push(inputs.iter().map(|i| i.text.clone()).collect());
        if inputs.iter().any(|i| i.text == "block") {
            self.started.send(()).unwrap();
            self.release
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(5))
                .unwrap();
        }
        inputs
            .into_iter()
            .map(|i| ClassifyService::from_synthetic_fixtures().classify(i))
            .collect()
    }
}

/// I-090/I-091/U-030/U-031/U-032/U-033: a lone request starts immediately;
/// after it finishes, drain only queued live jobs, bounded by batch size.
#[test]
fn i091_queued_batches_are_bounded_and_skip_cancelled_or_expired_jobs() {
    let batches = Arc::new(Mutex::new(vec![]));
    let (started_tx, started_rx) = mpsc::sync_channel(1);
    let (release_tx, release_rx) = mpsc::sync_channel(1);
    let metrics = Metrics::new();
    let executor = InferenceExecutor::spawn_with_batch_size(
        RecordingRuntime {
            batches: batches.clone(),
            started: started_tx,
            release: Mutex::new(release_rx),
        },
        metrics.clone(),
        7,
        1,
        2,
    );
    let first = executor.try_enqueue(input("block")).unwrap();
    // No companion is queued: the first request must still start.
    started_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("must not wait for batch fill");
    let a = executor.try_enqueue(input("a")).unwrap();
    drop(executor.try_enqueue(input("cancelled")).unwrap());
    let expired = executor
        .try_enqueue_with_deadline(
            input("expired"),
            Some(Instant::now() - Duration::from_secs(1)),
        )
        .unwrap();
    let b = executor.try_enqueue(input("b")).unwrap();
    let c = executor.try_enqueue(input("c")).unwrap();
    let d = executor.try_enqueue(input("d")).unwrap();
    assert!(executor.try_enqueue(input("overflow")).is_err());
    release_tx.send(()).unwrap();
    for (receiver, text) in [(first, "block"), (a, "a"), (b, "b"), (c, "c"), (d, "d")] {
        let result = receiver.blocking_recv().unwrap().unwrap();
        let expected = ClassifyService::from_synthetic_fixtures()
            .classify(input(text))
            .unwrap();
        assert_eq!(result, expected, "response must belong to its own input");
    }
    assert!(matches!(
        expired.blocking_recv().unwrap(),
        Err(ClassifyError::RequestExpired)
    ));
    let batches = batches.lock().unwrap();
    assert_eq!(batches[0], ["block"]);
    assert!(batches.iter().all(|b| b.len() <= 2));
    assert!(
        batches.iter().any(|b| b.len() == 2),
        "queued live companions must actually batch"
    );
    assert_eq!(
        batches
            .iter()
            .flatten()
            .map(String::as_str)
            .collect::<Vec<_>>(),
        ["block", "a", "b", "c", "d"]
    );
    assert!(executor.max_admitted() <= 7);
    assert_eq!(metrics.snapshot().queued_cancelled, 1);
    assert_eq!(metrics.snapshot().queued_expired, 1);
}

struct BatchRuntime {
    calls: Arc<Mutex<Vec<Vec<String>>>>,
}
impl ClassifierRuntime for BatchRuntime {
    fn metadata(&self) -> RuntimeMetadata {
        ClassifyService::from_synthetic_fixtures().metadata()
    }
    fn embed(&self, _: &ClassificationInput) -> Result<Embedding, ClassifyError> {
        panic!("core must batch its misses")
    }
    fn embed_batch(&self, inputs: &[ClassificationInput]) -> Vec<Result<Embedding, ClassifyError>> {
        self.calls
            .lock()
            .unwrap()
            .push(inputs.iter().map(|i| i.text.clone()).collect());
        inputs
            .iter()
            .map(|i| {
                if i.text == "fail" {
                    Err(ClassifyError::Embedding("test failure".into()))
                } else {
                    ClassifyService::from_synthetic_fixtures().embed(i)
                }
            })
            .collect()
    }
    fn rank(
        &self,
        e: &Embedding,
        i: &ClassificationInput,
    ) -> Result<ClassificationResult, ClassifyError> {
        ClassifyService::from_synthetic_fixtures().rank(e, i)
    }
}

/// U-040/U-041/U-048: only distinct misses are embedded; cached hits and
/// abstentions bypass the model, failures coalesce but are retried next time.
#[test]
fn u040_core_batches_distinct_misses_and_preserves_cache_metrics_and_errors() {
    let calls = Arc::new(Mutex::new(vec![]));
    let metrics = Metrics::new();
    let core = ServiceCore::with_metrics(
        BatchRuntime {
            calls: calls.clone(),
        },
        metrics.clone(),
    );
    let mut delta = input("delta");
    delta.context_completeness = ContextCompleteness::Delta;
    let results = core.classify_batch(vec![
        input("a"),
        input(" a "),
        input("b"),
        delta,
        input("fail"),
        input("fail"),
    ]);
    assert_eq!(results.len(), 6);
    assert_eq!(results[0].as_ref().unwrap(), results[1].as_ref().unwrap());
    assert_eq!(
        results[3].as_ref().unwrap().status,
        llm_d_sc::classify::ClassifyStatus::Abstain
    );
    assert!(results[4].is_err());
    assert_eq!(
        results[4].as_ref().unwrap_err().to_string(),
        results[5].as_ref().unwrap_err().to_string()
    );
    let next = core.classify_batch(vec![input("a"), input("fail")]);
    assert_eq!(next[0].as_ref().unwrap(), results[0].as_ref().unwrap());
    assert!(next[1].is_err());
    assert_eq!(
        *calls.lock().unwrap(),
        vec![vec!["a", "b", "fail"], vec!["fail"]]
    );
    let snapshot = metrics.snapshot();
    assert_eq!(snapshot.cache_hits, 1);
    assert_eq!(snapshot.cache_misses, 4);
    assert_eq!(snapshot.cache_coalesced, 2);
    assert!(core.classify_batch(vec![]).is_empty());
}

/// U-041: two workers with overlapping batches must finish their own
/// forwards before waiting for each other. Neither duplicate is recomputed.
#[test]
fn u041_overlapping_batches_complete_without_duplicate_forwards() {
    use std::sync::Barrier;
    struct OverlapRuntime {
        gate: Barrier,
        calls: Mutex<Vec<String>>,
    }
    impl ClassifierRuntime for OverlapRuntime {
        fn metadata(&self) -> RuntimeMetadata {
            ClassifyService::from_synthetic_fixtures().metadata()
        }
        fn embed(&self, _: &ClassificationInput) -> Result<Embedding, ClassifyError> {
            unreachable!()
        }
        fn embed_batch(
            &self,
            inputs: &[ClassificationInput],
        ) -> Vec<Result<Embedding, ClassifyError>> {
            self.calls
                .lock()
                .unwrap()
                .extend(inputs.iter().map(|i| i.text.clone()));
            self.gate.wait();
            inputs
                .iter()
                .map(|i| ClassifyService::from_synthetic_fixtures().embed(i))
                .collect()
        }
        fn rank(
            &self,
            e: &Embedding,
            i: &ClassificationInput,
        ) -> Result<ClassificationResult, ClassifyError> {
            ClassifyService::from_synthetic_fixtures().rank(e, i)
        }
    }
    let core = Arc::new(ServiceCore::new(OverlapRuntime {
        gate: Barrier::new(2),
        calls: Mutex::new(vec![]),
    }));
    let (tx, rx) = mpsc::channel();
    for texts in [["a", "shared"], ["b", "shared"]] {
        let core = core.clone();
        let tx = tx.clone();
        std::thread::spawn(move || {
            let result = core.classify_batch(texts.iter().map(|s| input(s)).collect());
            tx.send(result).unwrap();
        });
    }
    for _ in 0..2 {
        let results = rx
            .recv_timeout(Duration::from_secs(3))
            .expect("overlapping batches deadlocked");
        assert_eq!(results.len(), 2);
        assert!(results.iter().all(Result::is_ok));
    }
    assert_eq!(
        core.forward_count(),
        3,
        "three distinct keys, one shared forward"
    );
}

/// U-040/U-041: malformed backend output is never zipped onto the wrong
/// request and errors are not cached or left in the single-flight table.
#[test]
fn u041_invalid_batch_cardinality_is_an_explicit_retryable_error() {
    struct WrongCount;
    impl ClassifierRuntime for WrongCount {
        fn metadata(&self) -> RuntimeMetadata {
            ClassifyService::from_synthetic_fixtures().metadata()
        }
        fn embed(&self, _: &ClassificationInput) -> Result<Embedding, ClassifyError> {
            unreachable!()
        }
        fn embed_batch(&self, _: &[ClassificationInput]) -> Vec<Result<Embedding, ClassifyError>> {
            vec![]
        }
        fn rank(
            &self,
            _: &Embedding,
            _: &ClassificationInput,
        ) -> Result<ClassificationResult, ClassifyError> {
            unreachable!()
        }
    }
    let core = ServiceCore::new(WrongCount);
    for _ in 0..2 {
        let results = core.classify_batch(vec![input("a"), input("a"), input("b")]);
        assert_eq!(results.len(), 3);
        assert!(results
            .iter()
            .all(|r| matches!(r, Err(ClassifyError::Unavailable(_)))));
    }
    assert_eq!(core.forward_count(), 0);
}
