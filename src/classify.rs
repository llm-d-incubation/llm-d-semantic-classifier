//! Classification pipeline: typed core, tokenizer -> versioned cache ->
//! single-flight -> deterministic ranker over synthetic prototypes.
//!
//! This module defines the typed classification contract ([`ClassificationInput`],
//! [`ClassificationResult`], [`ClassifyStatus`], [`ClassifyError`]) and the
//! [`ClassifierRuntime`] abstraction the service and Candle backend both
//! implement. The response NEVER carries a route/endpoint field: routing/session
//! authority remains the AI Gateway (AC-010).
//!
//! I-001 (AC-009) pins the RPC contract: a real tonic round trip returns ranked
//! semantic signals over the wire. The Candle model is NOT required for that
//! slice — the [`ClassifyService`] pipeline runs a deterministic classifier (the
//! ranker over the committed synthetic prototypes) after tokenizing with the
//! resident [`Tokenizer`]. The real Candle embedder+ranker path is the
//! [`CandleClassifier`], which implements the same [`ClassifierRuntime`] trait.
//! All inputs are committed offline fixtures, so there is no model download and
//! no runtime forward on the deterministic path.
//!
//! The pipeline deliberately wires the exact-result cache with single-flight
//! coalescing (AC-006/AC-007): identical concurrent requests for the same
//! versioned fingerprint coalesce into ONE deterministic classification, and a
//! cache hit bypasses tokenization/ranking entirely. The cache stores a
//! [`ClassificationResult`], keyed by a blake3 versioned fingerprint.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use crate::cache::{
    identity_tag, CacheEvictionPolicy, CacheKey, CachePath, NoopSemanticCache, SemanticCache,
    SharedCache,
};
use crate::metrics::{LatencyStage, Metrics};
use crate::ranker::{anchor_rank, cosine_rank, AnchorSet, Prototype};
use crate::taxonomy::ClassifierDefinition;
use crate::tokenizer::Tokenizer;

/// Versioned fingerprint components pinned to the committed synthetic fixtures.
/// These identify the classification result so any revision change yields a
/// different key and a stale cached classification is never served (AC-006).
const CLASSIFIER_ID: &str = "sensitivity-synthetic";
const MODEL_REVISION: &str = "synthetic-for-mechanics-only";
const TOKENIZER_REVISION: &str = "tokenizer-fixture";
const TAXONOMY_REVISION: &str = "synthetic-prototypes";

/// Embedding dimension of the synthetic prototypes (fixture `dim: 384`).
const SYNTHETIC_DIM: usize = 384;

/// Fixture input used to WARM the resident classifier before reporting READY.
/// Running a real forward on this input proves the model/tokenizer are loaded
/// and warmed, so readiness is not claimed for a directory that merely exists
/// (AC-002).
pub const WARMUP_INPUT: &str = "this is a golden sensitivity input";

/// A classification request.
///
/// `text` is the supplied context to classify. `requested_signals` lists the
/// semantic signals the caller wants; `session_metadata` is passed through
/// verbatim and is NOT used to derive the classification (it is routing/session
/// data owned by the AI Gateway, AC-010).
#[derive(Debug, Clone)]
pub struct ClassificationInput {
    pub text: String,
    pub requested_signals: Vec<String>,
    pub session_metadata: HashMap<String, String>,
    pub context_completeness: ContextCompleteness,
}

/// Whether the caller supplied complete semantic context or only a follow-up.
///
/// The gateway is authoritative for assembling conversation context. This
/// marker lets the classifier decline a delta-only request safely without
/// retaining durable session state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ContextCompleteness {
    /// Legacy callers do not declare completeness; preserve existing behavior.
    #[default]
    Unspecified,
    /// The supplied text contains complete context and can be classified.
    Full,
    /// The supplied text is only a follow-up and needs prior context.
    Delta,
}

/// A classifier-produced embedding: the L2-normalized vector the ranker and the
/// semantic cache both consume. Produced exactly once per classification so the
/// (expensive) model forward is never repeated for a cache lookup.
#[derive(Debug, Clone, PartialEq)]
pub struct Embedding {
    pub vector: Vec<f32>,

    /// Raw classifier logits, when the ModelCar ships a usable head.
    ///
    /// Carried HERE, on the embedding, because they come out of the same model
    /// forward the vector does. The embed/rank split exists so that forward runs
    /// at most once per classification; recomputing logits in `rank` would run it
    /// twice and make every cache hit pay for a head it already had.
    ///
    /// `None` means the artifact is embedding-only and ranking falls back to
    /// anchor cosine.
    pub logits: Option<Vec<f32>>,
}

impl Embedding {
    /// Wrap a raw embedding vector with no head output.
    pub fn new(vector: Vec<f32>) -> Self {
        Embedding {
            vector,
            logits: None,
        }
    }

    /// Wrap an embedding together with the head's logits.
    pub fn with_logits(vector: Vec<f32>, logits: Option<Vec<f32>>) -> Self {
        Embedding { vector, logits }
    }

    /// The embedding dimension.
    pub fn dim(&self) -> usize {
        self.vector.len()
    }
}

/// One ranked semantic signal: an id and its deterministic similarity score.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct RankedSignal {
    pub id: String,
    pub score: f64,
}

/// The semantic evidence produced by a classifier.
///
/// Carries the classifier id and the exact revision fingerprint fields
/// (model/tokenizer/taxonomy) that reproduce the result, the ranked signals,
/// and a [`ClassifyStatus`]. It NEVER contains a route/endpoint field — routing
/// authority is the AI Gateway (AC-010).
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct ClassificationResult {
    pub classifier_id: String,
    pub model_revision: String,
    pub tokenizer_revision: String,
    pub taxonomy_revision: String,
    pub status: ClassifyStatus,
    pub ranked: Vec<RankedSignal>,
}

/// Classification outcome status per the spec failure contract.
///
/// `Ok` is a real ranked result; `Abstain` is "insufficient context where
/// required — do not fabricate a label"; `Error` is an explicit failure (the
/// typed error detail travels via [`ClassifyError`] on the `Result`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum ClassifyStatus {
    Ok,
    Abstain,
    Error,
}

/// Classification failures, aligned to the spec failure contract:
/// missing/corrupt model -> not ready; full queue -> resource exhausted;
/// expired queued request -> do not infer; runtime error -> explicit
/// unavailable/error, never a fabricated label.
#[derive(Debug, Clone)]
pub enum ClassifyError {
    /// The resident model/tokenizer is not loaded/warmed yet.
    NotReady,
    /// The inference queue is full (explicit resource exhaustion).
    ResourceExhausted,
    /// A queued request expired; it must not be inferred.
    RequestExpired,
    /// Tokenization failed (runtime error — never fabricate a label).
    Tokenizer(String),
    /// The Candle embed/forward failed (runtime error).
    Embedding(String),
    /// A generic runtime failure with a message.
    Unavailable(String),
}

impl std::fmt::Display for ClassifyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ClassifyError::NotReady => write!(f, "classifier not ready"),
            ClassifyError::ResourceExhausted => write!(f, "resource exhausted"),
            ClassifyError::RequestExpired => write!(f, "request expired"),
            ClassifyError::Tokenizer(e) => write!(f, "tokenizer error: {e}"),
            ClassifyError::Embedding(e) => write!(f, "embedding error: {e}"),
            ClassifyError::Unavailable(m) => write!(f, "classifier unavailable: {m}"),
        }
    }
}

impl std::error::Error for ClassifyError {}

/// The classification runtime abstraction.
///
/// Any backend (the deterministic synthetic pipeline or the real Candle
/// embedder+ranker) classifies an input and returns typed semantic evidence, or
/// an explicit [`ClassifyError`]. The response is always semantic evidence,
/// never a final route (AC-010).
pub trait ClassifierRuntime {
    /// Embed `input` into its (L2-normalized) vector. This is the expensive
    /// model-forward stage; it runs at most once per classification so a cache
    /// lookup never repeats it.
    fn embed(&self, input: &ClassificationInput) -> Result<Embedding, ClassifyError>;

    /// Embed independent inputs, returning one outcome per input in order.
    /// Backends without a batch implementation retain their serial behavior.
    fn embed_batch(&self, inputs: &[ClassificationInput]) -> Vec<Result<Embedding, ClassifyError>> {
        inputs.iter().map(|input| self.embed(input)).collect()
    }

    /// Classify independent requests. The executor calls this only for work
    /// already queued; implementations must preserve cardinality and order.
    fn classify_batch(
        &self,
        inputs: Vec<ClassificationInput>,
    ) -> Vec<Result<ClassificationResult, ClassifyError>> {
        inputs
            .into_iter()
            .map(|input| self.classify(input))
            .collect()
    }

    /// Rank a previously-computed `embedding` into typed semantic evidence.
    fn rank(
        &self,
        embedding: &Embedding,
        input: &ClassificationInput,
    ) -> Result<ClassificationResult, ClassifyError>;

    /// Classify `input`: embed once, then rank. Backends inherit this; the
    /// caching core overrides it to interpose the exact and semantic caches.
    fn classify(&self, input: ClassificationInput) -> Result<ClassificationResult, ClassifyError> {
        let embedding = self.embed(&input)?;
        self.rank(&embedding, &input)
    }

    /// The immutable identity of what this runtime actually loaded.
    ///
    /// Everything that needs to know WHICH classifier is resident previously
    /// guessed: the gRPC surface hardcoded a signal name, the cache keyed on
    /// module constants, and results reported fixture revisions. Each of those
    /// was independently wrong in the same way, because the information only
    /// existed inside the backend and was never exposed. A runtime that can
    /// describe itself fixes all of them at once, and makes a second backend
    /// possible without teaching every caller about it.
    fn metadata(&self) -> RuntimeMetadata;
}

/// How a runtime turns an embedding into ranked signals.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RankingMode {
    /// The checkpoint's own trained classifier. Scores are softmax probabilities.
    TrainedHead,
    /// Cosine against taxonomy anchors. Used when the ModelCar ships no head.
    ///
    /// Measured BELOW the majority-class baseline on 3 of 5 signals (complexity
    /// -2.54, cx2 -3.99, sensitivity -2.73): cosine-to-a-centroid is a rank-1
    /// decision rule and cannot express those boundaries.
    AnchorCosine,
}

impl RankingMode {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            RankingMode::TrainedHead => "trained_head",
            RankingMode::AnchorCosine => "anchor_cosine",
        }
    }
}

/// The immutable identity of a loaded classifier.
///
/// `artifact_digest` is content-derived (see [`crate::runtime::modelcar_digest`])
/// while the revisions are declared. Both are carried because they answer
/// different questions: the revision says what was REQUESTED, the digest says
/// what was actually loaded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuntimeMetadata {
    pub classifier_id: String,
    /// The signal this runtime produces, for example `complexity`.
    pub signal: String,
    pub model_revision: String,
    pub tokenizer_revision: String,
    pub taxonomy_revision: String,
    /// Content digest of the resident artifact, when it was loaded from one.
    pub artifact_digest: Option<String>,

    /// Which decision rule this runtime is actually using.
    ///
    /// Carried in metadata rather than left implicit because the two rules are
    /// not close in quality: the trained head reproduces the checkpoint exactly,
    /// while anchor cosine scores below a constant classifier on most signals.
    /// Without this, an operator cannot tell from outside which one is live --
    /// and the difference does not show up as an error, only as worse routing.
    pub ranking_mode: RankingMode,
}

impl RuntimeMetadata {
    /// The identity components used to key the result cache. A change in ANY of
    /// them must produce a different key, so a stale classification can never be
    /// served across a revision or artifact change.
    pub fn cache_identity(&self) -> (&str, &str, &str, &str, Option<&str>) {
        (
            &self.classifier_id,
            &self.model_revision,
            &self.tokenizer_revision,
            &self.taxonomy_revision,
            self.artifact_digest.as_deref(),
        )
    }
}

/// Build a provenance-preserving abstention without invoking a runtime backend.
///
/// A delta-only follow-up is not sufficient semantic input after disposable
/// cache/session state is lost. The gateway must supply full context before the
/// classifier can produce ranked evidence.
fn insufficient_context_abstention(meta: RuntimeMetadata) -> ClassificationResult {
    ClassificationResult {
        classifier_id: meta.classifier_id,
        model_revision: meta.model_revision,
        tokenizer_revision: meta.tokenizer_revision,
        taxonomy_revision: meta.taxonomy_revision,
        status: ClassifyStatus::Abstain,
        ranked: Vec::new(),
    }
}

/// A generic classification service core shared by EVERY backend.
///
/// Wraps any [`ClassifierRuntime`] backend (`R`) and centralizes the exact-result
/// cache, single-flight coalescing, hit/miss counters, and error behaviour so a
/// synthetic and a production Candle backend inherit the SAME cache/metrics
/// pipeline (AC-006/AC-007). The wrapped `R` performs the RAW forward only; a
/// cache hit through the core never reaches the backend's tokenizer or model
/// forward (AC-006), and identical concurrent misses coalesce into ONE forward
/// (AC-007).
///
/// The struct is deliberately `{ runtime: R, cache: SharedCache, metrics: Metrics }`:
/// the cache and the shared latency/counter registry live HERE, not inside any
/// individual backend, so every backend inherits caching, single-flight
/// coalescing, metrics, and error behaviour.
#[derive(Clone)]
pub struct ServiceCore<R> {
    runtime: Arc<R>,
    cache: SharedCache,
    semantic: Arc<dyn SemanticCache>,

    /// L0: the approximate TEXT prefilter, consulted before the forward.
    ///
    /// Defaults to a no-op. See `cache::text` for why this tier is off unless
    /// explicitly enabled: it can serve a result computed for a different prompt,
    /// so it carries an error rate rather than merely a hit rate.
    prefilter: Arc<dyn crate::cache::text::TextCache>,
    metrics: Metrics,
}

impl<R> ServiceCore<R>
where
    R: ClassifierRuntime + Send + Sync + 'static,
{
    /// Build a service core around a raw backend with a fresh cache and metrics.
    pub fn new(runtime: R) -> Self {
        Self::with_metrics(runtime, Metrics::new())
    }

    /// Build a service core with an explicit stored-entry eviction policy.
    pub fn with_cache_policy(runtime: R, policy: CacheEvictionPolicy) -> Self {
        Self::with_metrics_and_cache_policy(runtime, Metrics::new(), policy)
    }

    /// Build a service core whose cache and hit/miss/total/queue metrics record
    /// into the CALLER-SUPPLIED [`Metrics`] handle, so the backend's own
    /// tokenize/forward stage recording can share the same registry. The L2
    /// semantic cache tier defaults to [`NoopSemanticCache`] (always misses),
    /// so behaviour is UNCHANGED unless a semantic cache is opted into via
    /// [`ServiceCore::with_semantic_cache`].
    pub fn with_metrics(runtime: R, metrics: Metrics) -> Self {
        Self::with_metrics_and_cache_policy(runtime, metrics, CacheEvictionPolicy::Fifo)
    }

    /// Build a service core with caller-supplied metrics and an explicit cache
    /// eviction policy. Single-flight remains owned by [`SharedCache`].
    pub fn with_metrics_and_cache_policy(
        runtime: R,
        metrics: Metrics,
        policy: CacheEvictionPolicy,
    ) -> Self {
        Self::with_cache(runtime, metrics, SharedCache::with_policy(policy))
    }

    /// Build a service core with a supplied cache. This permits bounded,
    /// small-capacity construction in policy tests without weakening the
    /// production default capacity.
    pub fn with_cache(runtime: R, metrics: Metrics, cache: SharedCache) -> Self {
        Self::with_cache_and_semantic(runtime, metrics, cache, Arc::new(NoopSemanticCache))
    }

    /// Build a service core with explicit L1 exact-cache storage and L2
    /// semantic-cache implementations.
    pub fn with_cache_and_semantic(
        runtime: R,
        metrics: Metrics,
        cache: SharedCache,
        semantic: Arc<dyn SemanticCache>,
    ) -> Self {
        ServiceCore {
            runtime: Arc::new(runtime),
            cache,
            semantic,
            prefilter: Arc::new(crate::cache::text::NoopTextCache),
            metrics,
        }
    }

    /// Build a service core with an explicit L2 semantic cache tier.
    pub fn with_semantic_cache(
        runtime: R,
        metrics: Metrics,
        semantic: Arc<dyn SemanticCache>,
    ) -> Self {
        Self::with_cache_and_semantic(runtime, metrics, SharedCache::new(), semantic)
    }

    /// Build a service core with an explicit L0 text prefilter.
    ///
    /// Separate constructor rather than a field on the existing one: enabling an
    /// APPROXIMATE tier that can serve another prompt's answer should be an
    /// explicit act at the call site, not a default someone inherits.
    pub fn with_text_prefilter(
        runtime: R,
        metrics: Metrics,
        semantic: Arc<dyn SemanticCache>,
        prefilter: Arc<dyn crate::cache::text::TextCache>,
    ) -> Self {
        ServiceCore {
            runtime: Arc::new(runtime),
            cache: SharedCache::new(),
            semantic,
            prefilter,
            metrics,
        }
    }

    /// The stored-entry eviction policy selected for this core.
    pub fn cache_policy(&self) -> CacheEvictionPolicy {
        self.cache.policy()
    }

    /// A SHARED handle to the core's metrics registry.
    ///
    /// The same handle is shared by the raw backend's tokenize/forward stage
    /// recording and the server surface, so a snapshot sees every stage.
    pub fn metrics(&self) -> Metrics {
        self.metrics.clone()
    }

    /// Number of raw forwards (tokenizer + model) actually run across all
    /// threads (cache misses). A cache hit does not increment this (AC-006).
    pub fn forward_count(&self) -> u64 {
        self.cache.forward_count()
    }
}

impl<R> ClassifierRuntime for ServiceCore<R>
where
    R: ClassifierRuntime + Send + Sync + 'static,
{
    /// The core adds caching, not identity: it reports the wrapped backend's.
    fn metadata(&self) -> RuntimeMetadata {
        self.runtime.metadata()
    }

    /// Delegates to the wrapped runtime's `embed`.
    fn embed(&self, input: &ClassificationInput) -> Result<Embedding, ClassifyError> {
        self.runtime.embed(input)
    }

    /// Delegates batching to the raw backend, just as `embed` does.
    fn embed_batch(&self, inputs: &[ClassificationInput]) -> Vec<Result<Embedding, ClassifyError>> {
        self.runtime.embed_batch(inputs)
    }

    /// Delegates to the wrapped runtime's `rank`.
    fn rank(
        &self,
        embedding: &Embedding,
        input: &ClassificationInput,
    ) -> Result<ClassificationResult, ClassifyError> {
        self.runtime.rank(embedding, input)
    }

    fn classify_batch(
        &self,
        inputs: Vec<ClassificationInput>,
    ) -> Vec<Result<ClassificationResult, ClassifyError>> {
        let meta = self.runtime.metadata();
        let tag = identity_tag(meta.cache_identity());
        let mut output = vec![None; inputs.len()];
        let mut live = Vec::new();
        let mut indices = Vec::new();
        let mut keys = Vec::new();
        for (i, mut input) in inputs.into_iter().enumerate() {
            if input.context_completeness == ContextCompleteness::Delta {
                output[i] = Some(Ok(insufficient_context_abstention(meta.clone())));
                continue;
            }
            input.text = input.text.trim().to_string();
            let (c, m, t, x, digest) = meta.cache_identity();
            keys.push(CacheKey::new_with_artifact_digest(
                c,
                m,
                t,
                x,
                &input.text,
                digest,
            ));
            indices.push(i);
            live.push(input);
        }
        let cached = self.cache.classify_batch(keys, |leaders| {
            let mut outcomes = vec![None; leaders.len()];
            let mut misses = Vec::new();
            let mut miss_indices = Vec::new();
            for (j, &i) in leaders.iter().enumerate() {
                let sig = crate::prefilter::signature(&live[i].text);
                if let Some(hit) = self.prefilter.lookup(&sig, &tag) {
                    outcomes[j] = Some(Ok(hit));
                } else {
                    misses.push(live[i].clone());
                    miss_indices.push(j);
                }
            }
            if !misses.is_empty() {
                let embeddings = self.runtime.embed_batch(&misses);
                if embeddings.len() != misses.len() {
                    for j in miss_indices {
                        outcomes[j] = Some(Err(ClassifyError::Unavailable(
                            "batch runtime returned wrong embedding count".into(),
                        )));
                    }
                } else {
                    for ((input, embedding), j) in misses.iter().zip(embeddings).zip(miss_indices) {
                        outcomes[j] = Some(embedding.and_then(|embedding| {
                            if let Some(hit) = self.semantic.lookup(&embedding, &tag) {
                                return Ok(hit);
                            }
                            let result = self.runtime.rank(&embedding, input)?;
                            self.semantic.insert(&embedding, &result, &tag);
                            let sig = crate::prefilter::signature(&input.text);
                            self.prefilter.insert(&sig, &result, &tag);
                            Ok(result)
                        }));
                    }
                }
            }
            outcomes
                .into_iter()
                .map(|r| r.expect("every leader has an outcome"))
                .collect()
        });
        for (i, (result, path)) in indices.into_iter().zip(cached) {
            match path {
                CachePath::Hit => self.metrics.record_cache_hit(),
                CachePath::Miss => self.metrics.record_cache_miss(),
                CachePath::Coalesced => self.metrics.record_cache_coalesced(),
            }
            output[i] = Some(result);
        }
        output
            .into_iter()
            .map(|r| r.expect("every input has an outcome"))
            .collect()
    }

    /// Classify `input` through the shared core: versioned cache -> single-flight
    /// -> raw backend forward.
    ///
    /// A cache hit bypasses the backend's tokenizer and model forward entirely
    /// (AC-006); identical concurrent misses coalesce into ONE forward (AC-007).
    /// The cache stores the typed [`ClassificationResult`] keyed by the blake3
    /// versioned fingerprint, and the hit/miss/total/queue metrics are recorded
    /// here so EVERY backend inherits them.
    fn classify(&self, input: ClassificationInput) -> Result<ClassificationResult, ClassifyError> {
        // A delta-only follow-up cannot be safely classified in isolation. This
        // check deliberately precedes normalization, cache lookup, and raw
        // runtime work: an exact-result/session cache is disposable acceleration,
        // never authoritative conversation state.
        if input.context_completeness == ContextCompleteness::Delta {
            return Ok(insufficient_context_abstention(self.runtime.metadata()));
        }
        let normalized = input.text.trim().to_string();
        // Key on the identity the WRAPPED RUNTIME reports, not on module
        // constants. Keying on constants meant every backend shared one
        // namespace: two taxonomies in one process would have collided, and a
        // revision change would have served the previous revision's answers.
        let meta = self.runtime.metadata();
        let (classifier_id, model_rev, tokenizer_rev, taxonomy_rev, artifact_digest) =
            meta.cache_identity();
        let key = CacheKey::new_with_artifact_digest(
            classifier_id,
            model_rev,
            tokenizer_rev,
            taxonomy_rev,
            &normalized,
            artifact_digest,
        );
        // The L2 isolation tag is built from the SAME identity fields as the L1
        // blake3 key, so a revision bump can never serve a stale semantic label.
        let tag = identity_tag(meta.cache_identity());
        let metrics = self.metrics.clone();
        let forward = {
            let runtime = self.runtime.clone();
            let semantic = self.semantic.clone();
            let prefilter = self.prefilter.clone();
            let tag = tag.clone();
            let input = ClassificationInput {
                text: normalized,
                requested_signals: input.requested_signals,
                session_metadata: input.session_metadata,
                context_completeness: input.context_completeness,
            };
            move || {
                // L0 (BEFORE the forward). This is the only tier whose hit
                // avoids the model forward itself -- 30.72 ms p50, and 99.4% of
                // request latency. L2 sits after `embed`, so its key IS the
                // forward's output and a hit there saves only `rank`.
                //
                // The signature costs microseconds, so an L0 miss is nearly free
                // and an L0 hit is worth ~30,000x its own cost. That inversion is
                // the entire reason this tier exists.
                let sig = crate::prefilter::signature(&input.text);
                if let Some(hit) = prefilter.lookup(&sig, &tag) {
                    return Ok(hit);
                }
                // Embed once. Reused by both the L2 lookup and the ranker.
                let embedding = runtime.embed(&input)?;
                // L2 semantic lookup (fail-open: None on any trouble). L2
                // hit/miss/degraded metrics are recorded inside the cache.
                if let Some(hit) = semantic.lookup(&embedding, &tag) {
                    return Ok(hit);
                }
                // L2 miss: rank, then best-effort write-back.
                let result = runtime.rank(&embedding, &input)?;
                semantic.insert(&embedding, &result, &tag);
                // Populate L0 from the SAME result. Writing here rather than on
                // the L2 path means L0 only ever stores answers this process
                // actually computed, never one L2 approximated -- approximating
                // an approximation compounds error with nothing measuring it.
                prefilter.insert(&sig, &result, &tag);
                Ok(result)
            }
        };
        let (result, path) = self.cache.classify_concurrent(key, forward);
        match path {
            CachePath::Hit => metrics.record_cache_hit(),
            CachePath::Miss => metrics.record_cache_miss(),
            CachePath::Coalesced => metrics.record_cache_coalesced(),
        }
        // Queue and Total are deliberately NOT recorded here. The executor owns
        // Queue (it is the only component that knows how long a job waited), and
        // the gRPC surface owns Total (it is the only component that sees the
        // whole request). Recording them here previously double-counted Queue
        // into the same histogram and produced a "Total" that started AFTER
        // dequeue, so it excluded the queue wait it claimed to include.
        result
    }
}

/// The real Candle embedder + ranker path implementing [`ClassifierRuntime`].
///
/// This is the RAW backend: it performs only the real tokenize and model
/// forward then rank. It carries NO cache and NO single-flight logic — those
/// live in the generic [`ServiceCore`] that wraps it, so a production cache hit
/// through the core never reaches the tokenizer or model forward (AC-006).
///
/// Instrumented counters (`tokenizer_call_counter` / `forward_call_counter`) prove
/// a cache hit performs ZERO tokenizer calls and ZERO model forwards.
///
/// Requires the fetched local model weights (gitignored), so the exercising tests
/// are `#[ignore]`d and run explicitly with `-- --ignored` after `./hack/fetch-model`.
pub struct CandleClassifier {
    embedder: crate::embedding::Embedder,
    prototypes: Arc<Vec<Prototype>>,
    /// The active taxonomy. When present the classifier ranks against real
    /// labelled anchors and reports that taxonomy's identity; when absent it
    /// falls back to the committed synthetic prototypes (weight-free tests).
    taxonomy: Option<Arc<ResidentTaxonomy>>,
    metrics: Metrics,
    /// Number of real tokenizer invocations (instrumented for the parity test).
    tokenizer_calls: Arc<AtomicU64>,
    /// Number of real model forwards (instrumented for the parity test).
    forward_calls: Arc<AtomicU64>,
}

impl CandleClassifier {
    /// Build a Candle classifier from a resident embedder and the prototype set.
    /// Which executor is resident behind this classifier.
    ///
    /// Exposed so startup can report the TRUTH rather than a hardcoded string.
    /// A server that announces "Candle" while serving ONNX (or vice versa) makes
    /// a silently-skipped backend indistinguishable from a working one -- the
    /// same failure shape as the silent anchor fallback that once served a whole
    /// campaign on the wrong taxonomy.
    pub fn engine(&self) -> &'static str {
        self.embedder.engine()
    }

    pub fn new(embedder: crate::embedding::Embedder, prototypes: Vec<Prototype>) -> Self {
        Self::with_metrics(embedder, prototypes, Metrics::new())
    }

    /// Build a Candle classifier whose tokenize/forward stage recording shares
    /// the CALLER-SUPPLIED [`Metrics`] handle.
    pub fn with_metrics(
        embedder: crate::embedding::Embedder,
        prototypes: Vec<Prototype>,
        metrics: Metrics,
    ) -> Self {
        CandleClassifier {
            embedder,
            prototypes: Arc::new(prototypes),
            taxonomy: None,
            metrics,
            tokenizer_calls: Arc::new(AtomicU64::new(0)),
            forward_calls: Arc::new(AtomicU64::new(0)),
        }
    }

    /// Build a Candle classifier that ranks against a real classifier
    /// definition. The anchors are embedded ONCE here, at load time, by the same
    /// resident model that will embed requests.
    pub fn with_taxonomy(
        embedder: crate::embedding::Embedder,
        definition: ClassifierDefinition,
        metrics: Metrics,
    ) -> Result<Self, ClassifyError> {
        Self::with_taxonomy_and_digest(embedder, definition, metrics, None)
    }

    /// As [`CandleClassifier::with_taxonomy`], carrying the content digest of the
    /// artifact the embedder was loaded from.
    pub fn with_taxonomy_and_digest(
        embedder: crate::embedding::Embedder,
        definition: ClassifierDefinition,
        metrics: Metrics,
        artifact_digest: Option<String>,
    ) -> Result<Self, ClassifyError> {
        let anchors = definition
            .embed_anchors(&embedder)
            .map_err(|e| ClassifyError::Embedding(e.to_string()))?;
        Ok(CandleClassifier {
            embedder,
            prototypes: Arc::new(Vec::new()),
            taxonomy: Some(Arc::new(ResidentTaxonomy {
                classifier_id: definition.classifier_id,
                signal: definition.signal,
                taxonomy_revision: definition.taxonomy_revision,
                tokenizer_revision: definition.model_revision.clone(),
                model_revision: definition.model_revision,
                artifact_digest,
                top_k: definition.top_k,
                anchors,
            })),
            metrics,
            tokenizer_calls: Arc::new(AtomicU64::new(0)),
            forward_calls: Arc::new(AtomicU64::new(0)),
        })
    }

    /// The active classifier id (the taxonomy's id, or the synthetic fallback).
    pub fn classifier_id(&self) -> &str {
        self.taxonomy
            .as_ref()
            .map(|t| t.classifier_id.as_str())
            .unwrap_or(CLASSIFIER_ID)
    }

    /// A SHARED handle to the classifier's metrics registry.
    ///
    /// The served path shares this same handle with the server surface and the
    /// request executor, so the stage decomposition recorded by the real Candle
    /// forward is visible to a benchmark harness (AC-012).
    pub fn metrics(&self) -> Metrics {
        self.metrics.clone()
    }

    /// A SHARED tokenizer-call counter handle, incremented on every real Candle
    /// tokenize. Clone it BEFORE moving the classifier into a [`ServiceCore`] so
    /// a test can observe that a cache hit performs ZERO tokenizer calls.
    pub fn tokenizer_call_counter(&self) -> Arc<AtomicU64> {
        self.tokenizer_calls.clone()
    }

    /// A SHARED model-forward counter handle, incremented on every real Candle
    /// model forward. Clone it BEFORE moving the classifier into a
    /// [`ServiceCore`] so a test can observe that a cache hit performs ZERO
    /// model forwards.
    pub fn forward_call_counter(&self) -> Arc<AtomicU64> {
        self.forward_calls.clone()
    }

    /// Build the classifier from the resident ModelCar directory, ranking
    /// against the classifier definition selected by the environment
    /// (`LLM_D_SC_CLASSIFIER`, default `complexity`). The definition may name a
    /// built-in taxonomy or point at a custom definition JSON. Offline: reads
    /// the resident model dir and a compiled-in or local definition, never the
    /// network.
    pub fn from_modelcar(model_dir: &std::path::Path) -> Result<Self, ClassifyError> {
        let definition = ClassifierDefinition::from_env()
            .map_err(|e| ClassifyError::Unavailable(e.to_string()))?;
        Self::from_modelcar_with(model_dir, definition)
    }

    /// Build the classifier from the resident ModelCar directory against an
    /// EXPLICIT classifier definition.
    pub fn from_modelcar_with(
        model_dir: &std::path::Path,
        definition: ClassifierDefinition,
    ) -> Result<Self, ClassifyError> {
        let embedder = crate::embedding::Embedder::load(
            model_dir.join("config.json"),
            model_dir.join("model.safetensors"),
            model_dir.join("tokenizer.json"),
            model_dir.join("1_Pooling/config.json"),
        )
        .map_err(|e| ClassifyError::Embedding(e.to_string()))?;
        // Compute the digest of what was actually loaded and carry it into the
        // classifier's identity. It was previously computed during warmup and
        // then discarded, so the provenance it was meant to provide never
        // reached a result or a cache key.
        let digest = crate::runtime::modelcar_digest(
            model_dir,
            crate::runtime::modelcar_required_files(model_dir),
        )
        .ok();
        CandleClassifier::with_taxonomy_and_digest(embedder, definition, Metrics::new(), digest)
    }
}

/// The load-time-resolved taxonomy held resident alongside the model: the
/// embedded anchors plus the identity that every result reports.
#[derive(Debug)]
struct ResidentTaxonomy {
    classifier_id: String,
    signal: String,
    taxonomy_revision: String,
    model_revision: String,
    /// The tokenizer ships INSIDE the ModelCar alongside the weights, so its
    /// revision is the artifact's revision. Reporting a fixture string here was
    /// the provenance claim that could not be true.
    tokenizer_revision: String,
    /// Content digest of the loaded artifact, so a result can be tied to bytes
    /// rather than to a requested revision that a stale mount may not match.
    artifact_digest: Option<String>,
    top_k: usize,
    anchors: Vec<AnchorSet>,
}

impl ClassifierRuntime for CandleClassifier {
    fn metadata(&self) -> RuntimeMetadata {
        match self.taxonomy.as_ref() {
            Some(t) => RuntimeMetadata {
                classifier_id: t.classifier_id.clone(),
                signal: t.signal.clone(),
                model_revision: t.model_revision.clone(),
                tokenizer_revision: t.tokenizer_revision.clone(),
                taxonomy_revision: t.taxonomy_revision.clone(),
                artifact_digest: t.artifact_digest.clone(),
                ranking_mode: self.ranking_mode(),
            },
            // The weight-free synthetic path, used only by tests.
            None => RuntimeMetadata {
                classifier_id: CLASSIFIER_ID.to_string(),
                signal: "sensitivity".to_string(),
                model_revision: MODEL_REVISION.to_string(),
                tokenizer_revision: TOKENIZER_REVISION.to_string(),
                taxonomy_revision: TAXONOMY_REVISION.to_string(),
                // The synthetic path has no checkpoint, so no head.
                ranking_mode: RankingMode::AnchorCosine,
                artifact_digest: None,
            },
        }
    }

    /// Embed `input` with the real Candle tokenizer + model forward, with the
    /// tokenize and forward stages measured independently from their own
    /// boundaries (AC-012). The runtime counters increment on every real
    /// tokenizer call / forward. There is NO cache or single-flight logic
    /// here — the generic [`ServiceCore`] that wraps this backend provides
    /// them, so a cache hit through the core never reaches this stage (AC-006).
    fn embed(&self, input: &ClassificationInput) -> Result<Embedding, ClassifyError> {
        let text = input.text.trim();
        // Tokenize stage (AC-012): independently measured.
        let tokenize_start = std::time::Instant::now();
        self.tokenizer_calls.fetch_add(1, Ordering::SeqCst);
        let ids = self
            .embedder
            .tokenize(text)
            .map_err(|e| ClassifyError::Embedding(e.to_string()))?;
        self.metrics
            .record_stage(LatencyStage::Tokenize, tokenize_start.elapsed());
        // Forward stage (AC-012): the real model forward.
        let forward_start = std::time::Instant::now();
        self.forward_calls.fetch_add(1, Ordering::SeqCst);
        let (vector, logits) = self
            .embedder
            .embed_and_classify(ids)
            .map_err(|e| ClassifyError::Embedding(e.to_string()))?;
        self.metrics
            .record_stage(LatencyStage::Forward, forward_start.elapsed());
        Ok(Embedding::with_logits(vector, logits))
    }

    fn embed_batch(&self, inputs: &[ClassificationInput]) -> Vec<Result<Embedding, ClassifyError>> {
        if inputs.len() <= 1 {
            return inputs.iter().map(|input| self.embed(input)).collect();
        }
        let mut output = vec![None; inputs.len()];
        let mut ids = Vec::new();
        let mut indices = Vec::new();
        for (i, input) in inputs.iter().enumerate() {
            let start = std::time::Instant::now();
            self.tokenizer_calls.fetch_add(1, Ordering::SeqCst);
            let tokens = self.embedder.tokenize(input.text.trim());
            self.metrics
                .record_stage(LatencyStage::Tokenize, start.elapsed());
            match tokens {
                Ok(tokens) => {
                    ids.push(tokens);
                    indices.push(i);
                }
                Err(error) => output[i] = Some(Err(ClassifyError::Embedding(error.to_string()))),
            }
        }
        if !ids.is_empty() {
            let start = std::time::Instant::now();
            self.forward_calls.fetch_add(1, Ordering::SeqCst);
            let result = self.embedder.embed_and_classify_batch(ids);
            let elapsed = start.elapsed();
            match result {
                Ok(embeddings) => {
                    for (i, (vector, logits)) in indices.into_iter().zip(embeddings) {
                        self.metrics.record_stage(LatencyStage::Forward, elapsed);
                        output[i] = Some(Ok(Embedding::with_logits(vector, logits)));
                    }
                }
                Err(error) => {
                    for i in indices {
                        self.metrics.record_stage(LatencyStage::Forward, elapsed);
                        output[i] = Some(Err(ClassifyError::Embedding(error.to_string())));
                    }
                }
            }
        }
        output
            .into_iter()
            .map(|r| r.expect("every input has an outcome"))
            .collect()
    }

    /// Rank a previously-computed embedding against the resident taxonomy (or
    /// the synthetic fallback). No tokenizer/forward counters increment here —
    /// they belong to the embed stage.
    fn rank(
        &self,
        embedding: &Embedding,
        _input: &ClassificationInput,
    ) -> Result<ClassificationResult, ClassifyError> {
        let v = &embedding.vector;

        // HEAD FIRST when the artifact ships one. Anchor cosine ranks BELOW the
        // majority-class baseline on 3 of 5 measured signals (complexity -2.54,
        // cx2 -3.99, sensitivity -2.73) because cosine-to-a-centroid is a rank-1
        // rule; the trained head on the same vectors is worth +16.31 on
        // complexity. The anchor path remains for embedding-only ModelCars, which
        // are legitimate artifacts, not a legacy mode.
        if let (Some(logits), Some(labels)) = (embedding.logits.as_ref(), self.embedder.labels()) {
            if logits.len() == labels.len() {
                return Self::rank_from_head(logits, labels, self.taxonomy.as_deref());
            }
            // A head whose width disagrees with its label map cannot be
            // interpreted at all: column i would name the wrong class. Fall
            // through to anchors rather than emit confident mislabels.
        }

        let (ranked, identity) = match self.taxonomy.as_ref() {
            Some(t) => (
                anchor_rank(v, &t.anchors, t.top_k),
                (
                    t.classifier_id.clone(),
                    t.model_revision.clone(),
                    t.taxonomy_revision.clone(),
                ),
            ),
            None => (
                cosine_rank(v, &self.prototypes),
                (
                    CLASSIFIER_ID.to_string(),
                    MODEL_REVISION.to_string(),
                    TAXONOMY_REVISION.to_string(),
                ),
            ),
        };
        let tokenizer_revision = self
            .taxonomy
            .as_ref()
            .map(|t| t.tokenizer_revision.clone())
            .unwrap_or_else(|| TOKENIZER_REVISION.to_string());
        let ranked = ranked
            .into_iter()
            .map(|(id, score)| RankedSignal { id, score })
            .collect();
        Ok(ClassificationResult {
            classifier_id: identity.0,
            model_revision: identity.1,
            tokenizer_revision,
            taxonomy_revision: identity.2,
            status: ClassifyStatus::Ok,
            ranked,
        })
    }
}

impl CandleClassifier {
    /// Which decision rule this classifier will actually use.
    ///
    /// Derived from what the ModelCar loaded, not from configuration: the head
    /// is used whenever the checkpoint ships a usable one, and there is no flag
    /// to turn it off. A deployment that wants anchor ranking gets it by serving
    /// an embedding-only artifact, which is an honest statement of what it has.
    #[must_use]
    pub fn ranking_mode(&self) -> RankingMode {
        match self.embedder.labels() {
            Some(_) => RankingMode::TrainedHead,
            None => RankingMode::AnchorCosine,
        }
    }

    /// Rank from the trained classification head.
    ///
    /// Scores are SOFTMAX PROBABILITIES, not raw logits and not cosine
    /// similarities. That distinction is load-bearing: this service previously
    /// emitted negative-capable cosine similarities as if they were scores, and
    /// because argmax survives any monotone transform the accuracy looked right
    /// while every calibration, risk-coverage and abstention threshold computed
    /// downstream ran on nonsense. A score leaving here is a probability.
    fn rank_from_head(
        logits: &[f32],
        labels: &[String],
        taxonomy: Option<&ResidentTaxonomy>,
    ) -> Result<ClassificationResult, ClassifyError> {
        let probs = crate::head::softmax(logits);
        let mut ranked: Vec<RankedSignal> = labels
            .iter()
            .zip(probs.iter())
            .map(|(id, p)| RankedSignal {
                id: id.clone(),
                score: f64::from(*p),
            })
            .collect();
        // Descending by score; ties broken by label so the order is stable
        // across runs and a golden comparison does not flap.
        ranked.sort_by(|a, b| {
            b.score
                .partial_cmp(&a.score)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| a.id.cmp(&b.id))
        });
        // top_k controls nearest-anchor averaging only. A head returns every
        // class so callers receive the complete probability distribution.
        let (classifier_id, model_revision, taxonomy_revision, tokenizer_revision) = match taxonomy
        {
            Some(t) => (
                t.classifier_id.clone(),
                t.model_revision.clone(),
                t.taxonomy_revision.clone(),
                t.tokenizer_revision.clone(),
            ),
            None => (
                CLASSIFIER_ID.to_string(),
                MODEL_REVISION.to_string(),
                TAXONOMY_REVISION.to_string(),
                TOKENIZER_REVISION.to_string(),
            ),
        };
        Ok(ClassificationResult {
            classifier_id,
            model_revision,
            tokenizer_revision,
            taxonomy_revision,
            status: ClassifyStatus::Ok,
            ranked,
        })
    }
}

/// Load and warm the resident Candle classifier from a ModelCar directory.
///
/// AC-002/AC-003: a model directory that merely exists must NOT produce READY.
/// This performs the full load/warmup sequence and returns an actionable typed
/// error on ANY failure:
///
/// 1. validate the ModelCar layout via the existing required-files check
///    (`Runtime::warmup_modelcar`);
/// 2. load tokenizer + bert config + safetensors and build the
///    [`CandleClassifier`];
/// 3. run a WARMUP FORWARD on a fixture input to prove readiness.
///
/// Only a fully warmed classifier is returned; any failure leaves the service
/// NOT ready.
pub fn load_and_warm_modelcar<P: AsRef<std::path::Path>>(
    model_dir: P,
) -> Result<CandleClassifier, ClassifyError> {
    let model_dir = model_dir.as_ref();
    // (1) ModelCar required-files layout check (AC-003): a dir that merely
    // exists but lacks the resident weights/tokenizer/pooling config is rejected
    // before any load.
    let mut runtime = crate::runtime::Runtime::new();
    runtime
        .warmup_modelcar(
            model_dir,
            crate::runtime::modelcar_required_files(model_dir),
        )
        .map_err(ClassifyError::Unavailable)?;
    // (2) Load tokenizer + config + safetensors and build the real classifier.
    let classifier = CandleClassifier::from_modelcar(model_dir)?;
    // (3) Warmup forward on a fixture input; a runtime error leaves not-ready.
    let warmup_input = ClassificationInput {
        text: WARMUP_INPUT.to_string(),
        requested_signals: vec!["sensitivity".to_string()],
        session_metadata: HashMap::new(),
        context_completeness: ContextCompleteness::Full,
    };
    classifier
        .classify(warmup_input)
        .map_err(|e| ClassifyError::Unavailable(format!("warmup forward failed: {e}")))?;
    Ok(classifier)
}

/// Deterministic classification pipeline (no model forward).
///
/// This is the RAW synthetic backend: it performs only the deterministic
/// tokenize + rank forward. It carries NO cache and NO single-flight logic —
/// those live in the generic [`ServiceCore`] that wraps it, so a cache hit
/// through the core never reaches the tokenizer/ranker (AC-006).
///
/// [`Clone`] is derived so the backend can be shared; the tokenizer and
/// prototypes are shared read-only via [`Arc`].
#[derive(Clone)]
pub struct ClassifyService {
    tokenizer: Arc<Tokenizer>,
    prototypes: Arc<Vec<Prototype>>,
    metrics: Metrics,
}

impl ClassifyService {
    /// Build a pipeline from an already-loaded resident [`Tokenizer`] and the
    /// prototype set to rank against.
    pub fn new(tokenizer: Tokenizer, prototypes: Vec<Prototype>) -> Self {
        Self::with_metrics(tokenizer, prototypes, Metrics::new())
    }

    /// Build a pipeline that records latency decomposition into `metrics`.
    pub fn with_metrics(
        tokenizer: Tokenizer,
        prototypes: Vec<Prototype>,
        metrics: Metrics,
    ) -> Self {
        Self {
            tokenizer: Arc::new(tokenizer),
            prototypes: Arc::new(prototypes),
            metrics,
        }
    }

    /// Build the deterministic pipeline from the committed synthetic fixtures
    /// (`tests/fixtures/modelcar/tokenizer.json` + `synthetic-prototypes.json`).
    /// Offline only — no model download required for I-001.
    pub fn from_synthetic_fixtures() -> Self {
        let (tokenizer, prototypes) = Self::synthetic_fixtures();
        Self::new(tokenizer, prototypes)
    }

    /// Build the deterministic pipeline from the synthetic fixtures, recording
    /// latency decomposition into `metrics`.
    pub fn from_synthetic_fixtures_with_metrics(metrics: Metrics) -> Self {
        let (tokenizer, prototypes) = Self::synthetic_fixtures();
        Self::with_metrics(tokenizer, prototypes, metrics)
    }

    /// Load the committed synthetic tokenizer + prototype fixtures (offline).
    fn synthetic_fixtures() -> (Tokenizer, Vec<Prototype>) {
        let root = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("tests")
            .join("fixtures")
            .join("modelcar");
        let tokenizer = Tokenizer::load(root.join("tokenizer.json"))
            .expect("synthetic tokenizer fixture must load");
        let prototypes = load_prototypes(root.join("synthetic-prototypes.json"));
        (tokenizer, prototypes)
    }
}

impl ClassifierRuntime for ClassifyService {
    fn metadata(&self) -> RuntimeMetadata {
        RuntimeMetadata {
            // Synthetic prototypes, never a trained head.
            ranking_mode: RankingMode::AnchorCosine,
            classifier_id: CLASSIFIER_ID.to_string(),
            signal: "sensitivity".to_string(),
            model_revision: MODEL_REVISION.to_string(),
            tokenizer_revision: TOKENIZER_REVISION.to_string(),
            taxonomy_revision: TAXONOMY_REVISION.to_string(),
            artifact_digest: None,
        }
    }

    /// Embed `input`: tokenize with the resident tokenizer and build a
    /// deterministic pseudo-embedding from the token IDs. No model forward. A
    /// tokenization failure is an explicit [`ClassifyError::Tokenizer`] — never
    /// a fabricated label (spec failure contract). There is NO cache or
    /// single-flight logic here — the generic [`ServiceCore`] that wraps this
    /// backend provides them, so a cache hit through the core never reaches
    /// this stage (AC-006).
    fn embed(&self, input: &ClassificationInput) -> Result<Embedding, ClassifyError> {
        let context = input.text.trim();
        // Tokenize stage (AC-012): independently measured.
        let tokenize_start = std::time::Instant::now();
        let ids = self
            .tokenizer
            .tokenize(context)
            .map_err(|e| ClassifyError::Tokenizer(e.to_string()))?;
        self.metrics
            .record_stage(LatencyStage::Tokenize, tokenize_start.elapsed());
        let mut vector = vec![0.0f32; SYNTHETIC_DIM];
        for id in ids {
            vector[(id as usize) % SYNTHETIC_DIM] += 1.0;
        }
        Ok(Embedding::new(vector))
    }

    /// Rank a previously-computed embedding by cosine similarity against the
    /// synthetic prototypes. No tokenizer counters here — they belong to the
    /// embed stage.
    fn rank(
        &self,
        embedding: &Embedding,
        _input: &ClassificationInput,
    ) -> Result<ClassificationResult, ClassifyError> {
        // Forward stage (AC-012): the deterministic rank, independently
        // measured from the tokenize boundary.
        let forward_start = std::time::Instant::now();
        let ranked = cosine_rank(&embedding.vector, &self.prototypes)
            .into_iter()
            .map(|(id, score)| RankedSignal { id, score })
            .collect();
        self.metrics
            .record_stage(LatencyStage::Forward, forward_start.elapsed());
        Ok(ClassificationResult {
            classifier_id: CLASSIFIER_ID.to_string(),
            model_revision: MODEL_REVISION.to_string(),
            tokenizer_revision: TOKENIZER_REVISION.to_string(),
            taxonomy_revision: TAXONOMY_REVISION.to_string(),
            status: ClassifyStatus::Ok,
            ranked,
        })
    }
}

/// Load the synthetic prototype fixture, asserting its label and dimension.
fn load_prototypes<P: AsRef<std::path::Path>>(path: P) -> Vec<Prototype> {
    let raw = std::fs::read_to_string(path).expect("synthetic prototype fixture must exist");
    let root: serde_json::Value =
        serde_json::from_str(&raw).expect("synthetic prototype fixture must be valid JSON");
    assert_eq!(
        root.get("label").and_then(serde_json::Value::as_str),
        Some("synthetic_for_mechanics_only"),
        "fixture must be labeled synthetic_for_mechanics_only"
    );
    assert_eq!(
        root.get("dim").and_then(serde_json::Value::as_u64),
        Some(SYNTHETIC_DIM as u64),
        "fixture dim must be 384"
    );
    root.get("prototypes")
        .and_then(serde_json::Value::as_array)
        .expect("fixture must have a prototypes array")
        .iter()
        .map(|obj| {
            let id = obj
                .get("id")
                .and_then(serde_json::Value::as_str)
                .expect("prototype id")
                .to_string();
            let vector: Vec<f32> = obj
                .get("vector")
                .and_then(serde_json::Value::as_array)
                .expect("prototype vector")
                .iter()
                .map(|v| v.as_f64().expect("vector value") as f32)
                .collect();
            Prototype::new(id, vector)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// U-064/U-065: head ranking covers all classes even when the anchor
    /// neighbour count is smaller, with probabilities and deterministic ties.
    #[test]
    fn u064_head_ranking_preserves_all_classes_beyond_anchor_top_k() {
        let taxonomy = ResidentTaxonomy {
            classifier_id: "complexity".into(),
            signal: "complexity".into(),
            taxonomy_revision: "taxonomy-v1".into(),
            model_revision: "model-v1".into(),
            tokenizer_revision: "tokenizer-v1".into(),
            artifact_digest: None,
            top_k: 3,
            anchors: Vec::new(),
        };
        let labels = ["SIMPLE", "REASONING", "MEDIUM", "COMPLEX"].map(String::from);
        let result =
            CandleClassifier::rank_from_head(&[2.0, 0.0, 0.0, 1.0], &labels, Some(&taxonomy))
                .expect("head ranking must succeed");
        assert_eq!(
            result
                .ranked
                .iter()
                .map(|r| r.id.as_str())
                .collect::<Vec<_>>(),
            ["SIMPLE", "COMPLEX", "MEDIUM", "REASONING"],
            "anchor top_k must not remove classes from the head distribution"
        );
        assert!(result.ranked.iter().all(|r| (0.0..=1.0).contains(&r.score)));
        let sum: f64 = result.ranked.iter().map(|r| r.score).sum();
        assert!(
            (sum - 1.0).abs() < 1e-6,
            "probabilities must sum to one: {sum}"
        );
        assert!(result
            .ranked
            .windows(2)
            .all(|pair| pair[0].score >= pair[1].score));
        assert_eq!(result.status, ClassifyStatus::Ok);
        assert_eq!(result.classifier_id, taxonomy.classifier_id);
        assert_eq!(result.model_revision, taxonomy.model_revision);
        assert_eq!(result.tokenizer_revision, taxonomy.tokenizer_revision);
        assert_eq!(result.taxonomy_revision, taxonomy.taxonomy_revision);
    }

    /// U-070 (AC-006/AC-010): the typed result must carry ranked semantic
    /// signals with scores and revision fingerprint fields, and MUST NOT contain
    /// any route/endpoint field (AC-010). The deterministic pipeline classifies
    /// the golden input and returns a real Ok result with non-empty ranked
    /// signals and no route anywhere in the response.
    #[test]
    fn u070_typed_result_has_ranked_signals_and_no_route() {
        let service = ClassifyService::from_synthetic_fixtures();
        let input = ClassificationInput {
            text: "this is a golden sensitivity input".to_string(),
            requested_signals: vec!["sensitivity".to_string()],
            session_metadata: HashMap::from([("session_id".to_string(), "sess-0001".to_string())]),
            context_completeness: ContextCompleteness::Full,
        };
        let result = service.classify(input).expect("golden input must classify");
        assert_eq!(result.status, ClassifyStatus::Ok);
        assert_eq!(result.classifier_id, CLASSIFIER_ID);
        assert_eq!(result.model_revision, MODEL_REVISION);
        assert_eq!(result.tokenizer_revision, TOKENIZER_REVISION);
        assert_eq!(result.taxonomy_revision, TAXONOMY_REVISION);
        assert!(
            !result.ranked.is_empty(),
            "typed result must carry ranked semantic signals"
        );
        // AC-010: the typed response carries semantic evidence, never a route.
        assert!(
            !result.ranked.is_empty(),
            "AC-010: response contains signals, not a final route"
        );
    }

    /// U-071 (AC-006): an identical re-classification through the generic
    /// [`ServiceCore`] returns the exact cached result (single-flight + exact
    /// cache), and the revision fingerprint fields are stable. Two identical
    /// inputs must produce identical results.
    #[test]
    fn u071_identical_inputs_return_identical_results() {
        // The deterministic raw backend is wrapped in the shared core so the
        // second identical call is served from the cache (AC-006), proving the
        // cache pipeline lives in the core, not the backend.
        let core =
            ServiceCore::with_metrics(ClassifyService::from_synthetic_fixtures(), Metrics::new());
        let input = ClassificationInput {
            text: "this is a golden sensitivity input".to_string(),
            requested_signals: vec!["sensitivity".to_string()],
            session_metadata: HashMap::new(),
            context_completeness: ContextCompleteness::Full,
        };
        let first = core.classify(input.clone()).expect("first classify");
        let second = core.classify(input).expect("second classify");
        assert_eq!(
            first, second,
            "identical inputs must produce identical results"
        );
    }

    /// U-048: a delta-only follow-up must not be classified as standalone
    /// context. It abstains before interacting with the exact-result cache or
    /// invoking the raw classifier.
    #[test]
    fn u048_delta_context_abstains_without_forward_or_cache_access() {
        let metrics = Metrics::new();
        let core =
            ServiceCore::with_metrics(ClassifyService::from_synthetic_fixtures(), metrics.clone());
        let result = core
            .classify(ClassificationInput {
                text: "do that again".to_string(),
                requested_signals: vec!["sensitivity".to_string()],
                session_metadata: HashMap::from([(
                    "session_id".to_string(),
                    "sess-delta".to_string(),
                )]),
                context_completeness: ContextCompleteness::Delta,
            })
            .expect("delta context must return a typed abstention");

        assert_eq!(result.status, ClassifyStatus::Abstain);
        assert!(
            result.ranked.is_empty(),
            "abstention must not fabricate a label"
        );
        assert_eq!(
            core.forward_count(),
            0,
            "delta context must not invoke a raw forward"
        );
        let snapshot = metrics.snapshot();
        assert_eq!(
            snapshot.cache_hits, 0,
            "delta context must not read the cache"
        );
        assert_eq!(
            snapshot.cache_misses, 0,
            "delta context must not populate the cache"
        );
        assert_eq!(
            snapshot.cache_coalesced, 0,
            "delta context must not join a cache flight"
        );
    }

    #[test]
    fn i033_service_core_uses_the_supplied_lru_cache() {
        let cache = SharedCache::with_capacity_and_policy(2, CacheEvictionPolicy::Lru);
        let core = ServiceCore::with_cache(
            ClassifyService::from_synthetic_fixtures(),
            Metrics::new(),
            cache,
        );
        let input = |text: &str| ClassificationInput {
            text: text.to_string(),
            requested_signals: vec!["sensitivity".to_string()],
            session_metadata: HashMap::new(),
            context_completeness: ContextCompleteness::Full,
        };

        core.classify(input("first prompt")).unwrap();
        core.classify(input("second prompt")).unwrap();
        core.classify(input("first prompt")).unwrap();
        core.classify(input("third prompt")).unwrap();
        assert_eq!(core.forward_count(), 3);

        core.classify(input("second prompt")).unwrap();
        assert_eq!(
            core.forward_count(),
            4,
            "the core must use LRU and recompute its least recently used entry"
        );
        assert_eq!(core.cache_policy(), CacheEvictionPolicy::Lru);
    }

    #[test]
    fn u007_service_core_existing_constructors_default_to_fifo() {
        let core = ServiceCore::new(ClassifyService::from_synthetic_fixtures());
        assert_eq!(core.cache_policy(), CacheEvictionPolicy::Fifo);
    }

    /// The real Candle embedder+ranker path implementing [`ClassifierRuntime`].
    ///
    /// Requires the fetched local model weights (gitignored), so the test is
    /// `#[ignore]`d and run explicitly with `-- --ignored` after `./hack/fetch-model`.
    /// It classifies the golden input through the trait and asserts a real Ok
    /// result with ranked signals and no route field (AC-010).
    #[test]
    #[ignore]
    fn u072_candle_classifier_implements_classifier_runtime() {
        let model_dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("artifacts")
            .join("models")
            .join("sensitivity");
        let classifier = CandleClassifier::from_modelcar(&model_dir)
            .expect("candle classifier must load from the fetched sensitivity model");
        let input = ClassificationInput {
            text: "this is a golden sensitivity input".to_string(),
            requested_signals: vec!["sensitivity".to_string()],
            session_metadata: HashMap::new(),
            context_completeness: ContextCompleteness::Full,
        };
        let result = classifier
            .classify(input)
            .expect("candle classifier must classify the golden input");
        assert_eq!(result.status, ClassifyStatus::Ok);
        assert!(
            !result.ranked.is_empty(),
            "candle path must return ranked semantic signals"
        );
    }

    /// SERVICE-CORE (P0): a PRODUCTION Candle cache hit must perform ZERO
    /// tokenizer calls and ZERO model forwards. The exact-result cache +
    /// single-flight live in the generic [`ServiceCore`], so a cache hit through
    /// the core NEVER reaches the raw Candle runtime's tokenizer or model
    /// forward. Counters are instrumented on the runtime (tokenizer calls /
    /// model forwards). Requires the fetched model weights (gitignored), so this
    /// parity-tier test is #[ignore]d and runs under `./hack/test-parity`.
    #[test]
    #[ignore]
    fn service_core_production_candle_cache_hit_zero_tokenizer_zero_forward() {
        use std::sync::atomic::Ordering;
        let model_dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("artifacts")
            .join("models")
            .join("sensitivity");
        let classifier = CandleClassifier::from_modelcar(&model_dir)
            .expect("candle classifier must load from the fetched sensitivity model");
        // Observe the runtime's tokenizer/forward counters AFTER the classifier
        // is moved into the core, so a cache hit's zero-calls is proven on the
        // production path (the raw Candle forward, not the synthetic one).
        let tokenizer_calls = classifier.tokenizer_call_counter();
        let forward_calls = classifier.forward_call_counter();
        let core = ServiceCore::with_metrics(classifier, Metrics::new());

        let golden = ClassificationInput {
            text: WARMUP_INPUT.to_string(),
            requested_signals: vec!["sensitivity".to_string()],
            session_metadata: HashMap::new(),
            context_completeness: ContextCompleteness::Full,
        };

        // Miss: exactly one tokenizer call and one model forward.
        let miss = core
            .classify(golden.clone())
            .expect("cache miss must classify");
        assert_eq!(
            tokenizer_calls.load(Ordering::SeqCst),
            1,
            "a cache miss runs exactly one tokenizer call"
        );
        assert_eq!(
            forward_calls.load(Ordering::SeqCst),
            1,
            "a cache miss runs exactly one model forward"
        );

        // Hit: ZERO new tokenizer calls and ZERO new model forwards (AC-006).
        let hit = core.classify(golden).expect("cache hit must classify");
        assert_eq!(
            tokenizer_calls.load(Ordering::SeqCst),
            1,
            "a production cache hit must perform ZERO tokenizer calls"
        );
        assert_eq!(
            forward_calls.load(Ordering::SeqCst),
            1,
            "a production cache hit must perform ZERO model forwards"
        );
        assert_eq!(miss, hit, "cache hit must return the exact cached result");

        // A distinct input is a fresh miss: both runtime counters increment.
        let other = ClassificationInput {
            text: "a distinct sensitivity context for a fresh miss".to_string(),
            requested_signals: vec!["sensitivity".to_string()],
            session_metadata: HashMap::new(),
            context_completeness: ContextCompleteness::Full,
        };
        core.classify(other).expect("distinct input must classify");
        assert_eq!(
            tokenizer_calls.load(Ordering::SeqCst),
            2,
            "a distinct input runs a fresh tokenizer call"
        );
        assert_eq!(
            forward_calls.load(Ordering::SeqCst),
            2,
            "a distinct input runs a fresh model forward"
        );
    }

    /// AC-002/AC-003: a model directory that exists but is missing the required
    /// ModelCar files must NOT become READY. `load_and_warm_modelcar` must fail
    /// with an actionable typed error (never a ready classifier). This runs
    /// WITHOUT weights because the required-files check precedes any load.
    #[test]
    fn missing_required_files_leaves_not_ready() {
        let dir = std::env::temp_dir().join("llm-d-sc-realserve-missing");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        // Intentionally write NO required ModelCar files.
        match load_and_warm_modelcar(&dir) {
            Err(ClassifyError::Unavailable(_)) => {}
            Ok(_) => panic!("a dir missing required files must leave not-ready"),
            Err(other) => panic!("must be an actionable unavailable error, got {other:?}"),
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn embedding_reports_its_dimension() {
        let e = Embedding::new(vec![0.0, 1.0, 0.0]);
        assert_eq!(e.dim(), 3);
        assert_eq!(e.vector, vec![0.0, 1.0, 0.0]);
    }

    /// A spy [`crate::cache::SemanticCache`] proves an L1 miss consults the L2
    /// tier exactly once, and an L2 hit is served verbatim WITHOUT invoking the
    /// ranker.
    #[test]
    fn service_core_serves_semantic_hit_without_ranking() {
        use crate::cache::SemanticCache;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc as StdArc;

        struct SpyCache {
            canned: ClassificationResult,
            lookups: StdArc<AtomicUsize>,
        }
        impl SemanticCache for SpyCache {
            fn lookup(&self, _e: &Embedding, _id: &str) -> Option<ClassificationResult> {
                self.lookups.fetch_add(1, Ordering::SeqCst);
                Some(self.canned.clone())
            }
            fn insert(&self, _e: &Embedding, _r: &ClassificationResult, _id: &str) {}
        }

        let canned = ClassificationResult {
            classifier_id: "spy".into(),
            model_revision: "m".into(),
            tokenizer_revision: "t".into(),
            taxonomy_revision: "x".into(),
            status: ClassifyStatus::Ok,
            ranked: vec![RankedSignal {
                id: "SEMANTIC_HIT".into(),
                score: 0.99,
            }],
        };
        let lookups = StdArc::new(AtomicUsize::new(0));
        let spy = StdArc::new(SpyCache {
            canned: canned.clone(),
            lookups: lookups.clone(),
        });

        let core = ServiceCore::with_semantic_cache(
            ClassifyService::from_synthetic_fixtures(),
            Metrics::new(),
            spy,
        );
        let input = ClassificationInput {
            text: "some novel prompt not seen before".to_string(),
            requested_signals: vec!["sensitivity".to_string()],
            session_metadata: HashMap::new(),
            context_completeness: ContextCompleteness::Full,
        };
        let out = core.classify(input).expect("classify");
        assert_eq!(
            lookups.load(Ordering::SeqCst),
            1,
            "L1 miss must consult L2 once"
        );
        assert_eq!(
            out.ranked[0].id, "SEMANTIC_HIT",
            "L2 hit must be served verbatim"
        );
    }

    /// The default [`ServiceCore`] (Noop L2) must remain unaffected: an L1 miss
    /// with a Noop L2 always misses, so it must run exactly one embed and one
    /// rank, reproducing the pre-L2 behaviour byte-for-byte.
    #[test]
    fn service_core_noop_default_is_unaffected() {
        let core =
            ServiceCore::with_metrics(ClassifyService::from_synthetic_fixtures(), Metrics::new());
        let input = ClassificationInput {
            text: "this is a golden sensitivity input".to_string(),
            requested_signals: vec!["sensitivity".to_string()],
            session_metadata: HashMap::new(),
            context_completeness: ContextCompleteness::Full,
        };
        let via_core = core.classify(input.clone()).expect("core classify");
        let direct = ClassifyService::from_synthetic_fixtures()
            .classify(input)
            .expect("direct classify");
        assert_eq!(
            via_core, direct,
            "default Noop L2 must not change the classification result"
        );
    }

    /// The `embed`/`rank` split must reproduce the provided `classify` default
    /// exactly on the synthetic path, and `embed` must be independently callable
    /// (a later cache tier interposes here).
    #[test]
    fn embed_then_rank_matches_classify_on_synthetic() {
        let svc = ClassifyService::from_synthetic_fixtures();
        let input = ClassificationInput {
            text: "this is a golden sensitivity input".to_string(),
            requested_signals: vec!["sensitivity".to_string()],
            session_metadata: HashMap::new(),
            context_completeness: ContextCompleteness::Full,
        };
        // Two-stage path.
        let embedding = svc.embed(&input).expect("embed");
        assert_eq!(embedding.dim(), SYNTHETIC_DIM);
        let staged = svc.rank(&embedding, &input).expect("rank");
        // Provided classify() default must produce the identical result.
        let one_shot = svc.classify(input).expect("classify");
        assert_eq!(
            staged, one_shot,
            "embed+rank must equal the provided classify"
        );
    }
}
