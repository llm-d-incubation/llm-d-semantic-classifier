//! Blocking classification server and client over a persistent gRPC channel.
//!
//! AC-009 requires the dummy gateway client to consume the classification
//! response over a PERSISTENT gRPC channel. This slice (I-001/I-002) pins the
//! round-trip contract: a real tonic client/server exchange a request and a
//! response carrying ranked semantic signals, and multi-turn requests reuse one
//! HTTP/2 channel without reconnecting per call (I-008).
//!
//! The generated protobuf/tonic items live in [`generated`]. This module wraps
//! them in blocking APIs so tests and the dummy gateway can call classify without
//! touching an async runtime directly. A private Tokio runtime owns the network
//! I/O; the client holds exactly one [`tonic::transport::Channel`] and reuses it
//! for every turn (no reconnect per call).
//!
//! IMPORTANT (slice scope): the classify handler runs the deterministic
//! classification pipeline (tokenizer -> versioned cache -> single-flight ->
//! ranker over synthetic prototypes) WITHOUT running the Candle model forward.
//! This respects the hard rule "no unrestricted model forward from Tokio request
//! workers" and keeps the slice minimal: I-001 pins the RPC contract, not the
//! model. The response never sets `final_route` (AC-010).

use crate::classify::ClassifyError;
use crate::handoff::{ExecutorShutdownHandle, InferenceExecutor, QueueAdmissionError};
use crate::metrics::{Metrics, MetricsSnapshot};
use crate::telemetry::{RequestEvent, Telemetry, TraceEvent};
use std::collections::HashMap;
use std::io;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tonic::transport::Endpoint;

use crate::cache::CacheEvictionPolicy;

/// Default bound on total admitted (in-flight + queued) inference work.
///
/// AC-008 / ADR-0002: the queue is IN the request path, and in-flight + queued
/// work never exceeds this bound. Generous enough that normal local benchmark
/// concurrency (P-020 concurrency 1 / P-021 concurrency 4) is never rejected.
pub const DEFAULT_QUEUE_BOUND: usize = 256;

/// Generated protobuf messages and tonic service/client code (from
/// `proto/classify.proto`, produced by `build.rs`).
pub mod generated {
    tonic::include_proto!("classify");
}

pub use generated::{ClassifyRequest, ClassifyResponse};

/// The fully-qualified gRPC service name served by [`ClassifyServiceImpl`]
/// (proto package `classify`, service `Classify`). The standard health service
/// ([`crate::grpc::health`]) reports this name's serving status in addition to
/// the whole-server (empty-name) status.
pub const SERVICE_NAME: &str = "classify.Classify";

#[derive(Clone, Copy)]
struct RequestDeadline(Instant);

fn request_deadline<T>(request: &tonic::Request<T>) -> Option<Instant> {
    if let Some(deadline) = request.extensions().get::<RequestDeadline>() {
        return Some(deadline.0);
    }

    request
        .metadata()
        .get("grpc-timeout")
        .and_then(|value| value.to_str().ok())
        .and_then(parse_grpc_timeout)
        .and_then(|timeout| Instant::now().checked_add(timeout))
}

fn parse_grpc_timeout(value: &str) -> Option<Duration> {
    if value.len() < 2 {
        return None;
    }
    let (number, unit) = value.split_at(value.len() - 1);
    if number.is_empty() || number.len() > 8 {
        return None;
    }
    let value = number.parse::<u64>().ok()?;
    match unit {
        "H" => Some(Duration::from_secs(value.checked_mul(60 * 60)?)),
        "M" => Some(Duration::from_secs(value.checked_mul(60)?)),
        "S" => Some(Duration::from_secs(value)),
        "m" => Some(Duration::from_millis(value)),
        "u" => Some(Duration::from_micros(value)),
        "n" => Some(Duration::from_nanos(value)),
        _ => None,
    }
}

use crate::grpc::health::{HealthService, HealthState};
/// The generated tonic (async) service trait.
pub use generated::classify_server::Classify as ClassifyTrait;

/// Blocking classify server.
///
/// Binds a real TCP listener (an ephemeral port when given `:0`), serves the
/// tonic classify service on a private Tokio runtime in the background, and
/// reports the actual bound address via [`ClassifyServer::local_addr`].
pub struct ClassifyServer {
    /// Private runtime that owns the tonic server task.
    runtime: Option<tokio::runtime::Runtime>,
    /// The tonic serve future, retained so graceful shutdown can await it.
    serve_task: Option<tokio::task::JoinHandle<Result<(), tonic::transport::Error>>>,
    /// Triggers tonic's graceful stop accepting connections.
    shutdown_tx: Option<tokio::sync::oneshot::Sender<()>>,
    /// Coordinates admission closure and worker joining after the RPC drain.
    executor_shutdown: ExecutorShutdownHandle,
    addr: std::net::SocketAddr,
    metrics: Metrics,
    telemetry: Telemetry,
    readiness: tokio::sync::watch::Sender<HealthState>,
    accepted: std::sync::Arc<std::sync::atomic::AtomicU64>,
    shutdown_started: bool,
}

/// Outcome of a bounded graceful shutdown.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ShutdownReport {
    /// Whether tonic stopped accepting connections and completed its RPC drain.
    pub server_stopped: bool,
    /// Whether every inference worker finished queued work and was joined.
    pub workers_joined: bool,
}

impl ShutdownReport {
    /// True when both the gRPC server and inference executor drained cleanly.
    pub fn completed(self) -> bool {
        self.server_stopped && self.workers_joined
    }
}

/// The runtime-backed tonic classify service.
///
/// Serves ANY [`ClassifierRuntime`] — the deterministic synthetic pipeline (for
/// tests that must run without weights) or the resident Candle classifier (the
/// production served path). It returns ranked semantic signals, never a final
/// route (AC-010).
///
/// AC-008 / ADR-0002: the model forward does NOT run on a Tokio network worker.
/// Every classify request is handed over a BOUNDED handoff to a dedicated
/// inference executor thread ([`InferenceExecutor`]) that performs the forward
/// and returns the result via a oneshot. Queue-full admission is rejected
/// explicitly with tonic `resource_exhausted`; in-flight + queued work never
/// exceeds the configured bound.
pub struct ClassifyServiceImpl<R> {
    telemetry: Telemetry,
    executor: Arc<InferenceExecutor<crate::classify::ServiceCore<R>>>,
    /// Shared metrics handle, so the surface that sees the WHOLE request can
    /// record end-to-end latency.
    metrics: Metrics,
}

impl<R> Clone for ClassifyServiceImpl<R> {
    /// Clone shares the same telemetry recorder and the SAME dedicated inference
    /// executor (via [`Arc`]) — cloning never spawns another executor thread.
    fn clone(&self) -> Self {
        Self {
            telemetry: self.telemetry.clone(),
            metrics: self.metrics.clone(),
            executor: self.executor.clone(),
        }
    }
}

impl<R> ClassifyServiceImpl<R>
where
    R: crate::classify::ClassifierRuntime + Send + Sync + 'static,
{
    /// Build a classify service backed by the given raw backend and telemetry
    /// recorder (AC-014), with a dedicated inference executor and the default
    /// queue bound. The raw backend is wrapped in the generic [`ServiceCore`],
    /// so EVERY backend (synthetic or Candle) inherits the exact-result cache,
    /// single-flight coalescing, metrics, and error behaviour.
    pub fn new(service: R, telemetry: Telemetry) -> Self {
        Self::with_executor(service, telemetry, Metrics::new(), DEFAULT_QUEUE_BOUND)
    }

    /// Build a classify service whose dedicated inference executor records
    /// queue wait into `metrics` and bounds total admitted (in-flight + queued)
    /// work to `bound`.
    ///
    /// The raw backend `service` is wrapped in the shared [`ServiceCore`], which
    /// owns the exact-result cache and the hit/miss/total/queue metrics. The
    /// caller supplies the [`Metrics`] handle so the core's cache counters and
    /// the executor's queue-wait recording are the SAME registry the server
    /// snapshots (AC-008/AC-012). The raw backend must share that registry for
    /// its tokenize/forward stage recording.
    pub fn with_executor(service: R, telemetry: Telemetry, metrics: Metrics, bound: usize) -> Self {
        Self::with_executor_and_cache_policy(
            service,
            telemetry,
            metrics,
            bound,
            CacheEvictionPolicy::Fifo,
        )
    }

    /// Build a classify service with an explicit stored-entry cache policy.
    /// The policy does not alter the executor bound or single-flight behavior.
    pub fn with_executor_and_cache_policy(
        service: R,
        telemetry: Telemetry,
        metrics: Metrics,
        bound: usize,
        cache_policy: CacheEvictionPolicy,
    ) -> Self {
        Self::with_executor_and_caches(
            service,
            telemetry,
            metrics,
            bound,
            cache_policy,
            Arc::new(crate::cache::NoopSemanticCache),
        )
    }

    /// Like [`ClassifyServiceImpl::with_executor`] but wraps the backend in a
    /// [`crate::classify::ServiceCore`] carrying an explicit L2 semantic cache
    /// tier (production opt-in). The synthetic/test paths keep using
    /// `with_executor` (Noop L2).
    pub fn with_executor_and_cache(
        service: R,
        telemetry: Telemetry,
        metrics: Metrics,
        bound: usize,
        semantic: Arc<dyn crate::cache::SemanticCache>,
    ) -> Self {
        Self::with_executor_and_caches(
            service,
            telemetry,
            metrics,
            bound,
            CacheEvictionPolicy::Fifo,
            semantic,
        )
    }

    /// Build a classify service with explicit L1 eviction and L2 semantic-cache
    /// policies. The cache tiers share the existing executor and metrics path.
    pub fn with_executor_and_caches(
        service: R,
        telemetry: Telemetry,
        metrics: Metrics,
        bound: usize,
        cache_policy: CacheEvictionPolicy,
        semantic: Arc<dyn crate::cache::SemanticCache>,
    ) -> Self {
        let core = crate::classify::ServiceCore::with_cache_and_semantic(
            service,
            metrics.clone(),
            crate::cache::SharedCache::with_policy(cache_policy),
            semantic,
        );
        let executor = InferenceExecutor::spawn(core, metrics.clone(), bound);
        Self {
            telemetry,
            metrics,
            executor: Arc::new(executor),
        }
    }

    /// The configured bound on total admitted (in-flight + queued) work.
    pub fn queue_bound(&self) -> usize {
        self.executor.bound()
    }

    /// The observed maximum total admitted (in-flight + queued) work. AC-008:
    /// this must never exceed [`ClassifyServiceImpl::queue_bound`].
    pub fn max_admitted(&self) -> usize {
        self.executor.max_admitted()
    }

    fn shutdown_handle(&self) -> ExecutorShutdownHandle {
        self.executor.shutdown_handle()
    }
}

#[tonic::async_trait]
impl<R> generated::classify_server::Classify for ClassifyServiceImpl<R>
where
    R: crate::classify::ClassifierRuntime + Send + Sync + 'static,
{
    async fn classify(
        &self,
        request: tonic::Request<generated::ClassifyRequest>,
    ) -> Result<tonic::Response<generated::ClassifyResponse>, tonic::Status> {
        let deadline = request_deadline(&request);
        let req = request.into_inner();
        // AC-014: record request telemetry with the context/session hashed, so
        // default telemetry and trace capture never carry raw prompt/session text.
        // Recorded before the request fields are moved into the pipeline input.
        self.telemetry.record_request(RequestEvent {
            request_id: req.request_id.clone(),
            session_id: req.session_id.clone(),
            context: req.context.clone(),
        });
        // U-011: a requested signal must match what the LOADED runtime actually
        // produces. This previously compared against a hardcoded "sensitivity",
        // so a service serving complexity rejected the only correct signal name
        // and accepted a wrong one. Asking the runtime means the check stays
        // true when the classifier changes, and a second backend needs no edit
        // here at all.
        let supported = self.executor.metadata().signal;
        for signal in &req.signals {
            if signal != &supported {
                return Err(tonic::Status::invalid_argument(format!(
                    "unsupported signal '{signal}'; this instance serves '{supported}'"
                )));
            }
        }
        // AC-012: TOTAL service latency, measured across the whole request
        // including admission and queue wait. It was previously started inside
        // ServiceCore, after the executor had already dequeued the job, so it
        // excluded exactly the wait it was supposed to account for.
        let total_start = std::time::Instant::now();
        // Build the typed input; session/signals are passthrough metadata, the
        // context is what gets classified. Never a route in the response (AC-010).
        let input = crate::classify::ClassificationInput {
            text: req.context,
            requested_signals: req.signals,
            session_metadata: HashMap::from([("session_id".to_string(), req.session_id)]),
            context_completeness: match generated::ContextCompleteness::try_from(
                req.context_completeness,
            )
            .unwrap_or(generated::ContextCompleteness::Unspecified)
            {
                generated::ContextCompleteness::Full => crate::classify::ContextCompleteness::Full,
                generated::ContextCompleteness::Delta => {
                    crate::classify::ContextCompleteness::Delta
                }
                generated::ContextCompleteness::Unspecified => {
                    crate::classify::ContextCompleteness::Unspecified
                }
            },
        };
        // AC-008 / ADR-0002: hand the job to the dedicated inference executor
        // over a BOUNDED handoff. The model forward does NOT run on this Tokio
        // network worker. A full queue rejects admission explicitly with
        // resource_exhausted (never unboundedly buffered).
        let respond = self
            .executor
            .try_enqueue_with_deadline(input, deadline)
            .map_err(|error| match error {
                QueueAdmissionError::Full => {
                    tonic::Status::resource_exhausted("inference queue is full")
                }
                QueueAdmissionError::ShuttingDown => {
                    tonic::Status::unavailable("classifier is shutting down")
                }
            })?;
        // Await the dedicated executor's forward result (returned via oneshot).
        let result = respond
            .await
            .map_err(|_| tonic::Status::unavailable("inference executor stopped"))?;
        // Runtime errors map to an explicit gRPC status (never a fabricated
        // label). The served runtime is whichever was bound (the resident Candle
        // classifier in production, the deterministic synthetic pipeline in
        // weight-free tests). A pipeline-reported resource exhaustion is explicit
        // resource_exhausted, not a generic unavailable.
        let result = match result {
            Err(e) => {
                return Err(match e {
                    ClassifyError::ResourceExhausted => {
                        tonic::Status::resource_exhausted("inference queue is full")
                    }
                    ClassifyError::RequestExpired => {
                        tonic::Status::deadline_exceeded("request deadline expired")
                    }
                    _ => tonic::Status::unavailable(e.to_string()),
                })
            }
            Ok(result) => {
                self.metrics
                    .record_stage(crate::metrics::LatencyStage::Total, total_start.elapsed());
                result
            }
        };
        // Map the typed result's status onto the wire ClassificationStatus.
        let status = match result.status {
            crate::classify::ClassifyStatus::Ok => generated::ClassificationStatus::Ok,
            crate::classify::ClassifyStatus::Abstain => generated::ClassificationStatus::Abstain,
            crate::classify::ClassifyStatus::Error => generated::ClassificationStatus::Unavailable,
        };
        // The response carries request_id, classifier_id, the exact revision
        // fingerprint fields, the status, and the ranked signals with scores. It
        // has no route field at all (ADR-0001, AC-010), so a route is
        // unrepresentable on the wire.
        let ranked = result
            .ranked
            .iter()
            .map(|s| generated::RankedSignal {
                label: s.id.clone(),
                score: s.score as f32,
            })
            .collect();
        let response = generated::ClassifyResponse {
            request_id: req.request_id,
            classifier_id: result.classifier_id,
            model_revision: result.model_revision,
            tokenizer_revision: result.tokenizer_revision,
            taxonomy_revision: result.taxonomy_revision,
            status: status as i32,
            ranked,
        };
        Ok(tonic::Response::new(response))
    }
}

impl ClassifyServer {
    /// Bind a classify server on the given address (`127.0.0.1:0` for an
    /// ephemeral port) and begin serving in the background.
    ///
    /// TEST-ONLY synthetic path: serves the deterministic pipeline so tests that
    /// must run without model weights can exercise the full gRPC contract. The
    /// production binary uses [`ClassifyServer::bind_with_classifier`] instead.
    pub fn bind(addr: impl AsRef<str>) -> io::Result<ClassifyServer> {
        let metrics = Metrics::new();
        let telemetry = Telemetry::new();
        let service = ClassifyServiceImpl::with_executor(
            crate::classify::ClassifyService::from_synthetic_fixtures_with_metrics(metrics.clone()),
            telemetry.clone(),
            metrics.clone(),
            DEFAULT_QUEUE_BOUND,
        );
        Self::serve(
            addr,
            service,
            metrics,
            telemetry,
            crate::runtime::Readiness::Ready,
        )
    }

    /// Bind a classify server that records its latency/cache counters into the
    /// CALLER-SUPPLIED [`Metrics`] handle.
    ///
    /// TEST-ONLY synthetic path (deterministic pipeline, no model forward). The
    /// benchmark harness shares this same [`Metrics`] clone so it can PROVE its
    /// own methodology: capturing the service's `cache_hits`/`cache_misses`
    /// deltas around a measured window and asserting they equal the measured
    /// request count (see `llm_d_sc::bench`).
    pub fn bind_with_metrics(
        addr: impl AsRef<str>,
        metrics: Metrics,
    ) -> io::Result<ClassifyServer> {
        let telemetry = Telemetry::new();
        let service = ClassifyServiceImpl::with_executor(
            crate::classify::ClassifyService::from_synthetic_fixtures_with_metrics(metrics.clone()),
            telemetry.clone(),
            metrics.clone(),
            DEFAULT_QUEUE_BOUND,
        );
        Self::serve(
            addr,
            service,
            metrics,
            telemetry,
            crate::runtime::Readiness::Ready,
        )
    }

    /// Bind a classify server serving the RESIDENT Candle classifier.
    ///
    /// Production served path (AC-002/AC-003): the classifier must already be
    /// loaded AND warmed (via [`crate::classify::load_and_warm_modelcar`]) —
    /// a directory that merely exists never reaches here because warmup fails
    /// first. The server therefore reports READY. It begins serving in the
    /// background and returns on an ephemeral port when given `:0`.
    pub fn bind_with_classifier(
        addr: impl AsRef<str>,
        classifier: crate::classify::CandleClassifier,
    ) -> io::Result<ClassifyServer> {
        Self::bind_with_classifier_and_cache_policy(addr, classifier, CacheEvictionPolicy::Fifo)
    }

    /// Bind the production Candle classifier with an explicit stored-entry
    /// cache eviction policy. FIFO remains the default wrapper above.
    pub fn bind_with_classifier_and_cache_policy(
        addr: impl AsRef<str>,
        classifier: crate::classify::CandleClassifier,
        cache_policy: CacheEvictionPolicy,
    ) -> io::Result<ClassifyServer> {
        // The server surface shares the classifier's own metrics handle, so the
        // cache-hit/miss counters and the tokenize/forward stages recorded by the
        // real Candle forward are visible to a benchmark harness (AC-012).
        let metrics = classifier.metrics();
        let telemetry = Telemetry::new();
        // Select the L2 cache strategy from the environment (off by default:
        // `LLM_D_SC_CACHE` unset resolves to "exact", i.e. Noop). Any
        // misconfiguration or a Redis that cannot be reached falls back to
        // the exact-only cache rather than failing to start (fail-open).
        let cache_cfg = crate::config::CacheConfig::from_env().unwrap_or_else(|e| {
            eprintln!("llm-d-sc: invalid cache config ({e:?}); falling back to exact cache");
            crate::config::CacheConfig {
                strategy: "exact".into(),
                redis_url: None,
                threshold: 0.90,
                ttl_secs: 86_400,
                timeout_ms: 50,
            }
        });
        let semantic: Arc<dyn crate::cache::SemanticCache> = if cache_cfg.strategy
            == "redis-semantic"
        {
            #[cfg(feature = "redis-semantic")]
            {
                match crate::cache::redis::RedisSemanticCache::connect(&cache_cfg, metrics.clone())
                {
                    Ok(rc) => {
                        eprintln!(
                            "llm-d-sc: semantic cache enabled (redis-semantic, threshold {})",
                            cache_cfg.threshold
                        );
                        Arc::new(rc)
                    }
                    Err(e) => {
                        eprintln!(
                            "llm-d-sc: redis-semantic unavailable ({e}); falling back to exact cache"
                        );
                        Arc::new(crate::cache::NoopSemanticCache)
                    }
                }
            }
            // Built without the `redis-semantic` feature: the strategy was
            // requested but the backend is not compiled in. Fail open to the
            // exact-only cache rather than refusing to start.
            #[cfg(not(feature = "redis-semantic"))]
            {
                eprintln!(
                    "llm-d-sc: LLM_D_SC_CACHE=redis-semantic requested but this binary was \
                     built without the `redis-semantic` feature; falling back to exact cache"
                );
                Arc::new(crate::cache::NoopSemanticCache)
            }
        } else {
            Arc::new(crate::cache::NoopSemanticCache)
        };
        let service = ClassifyServiceImpl::with_executor_and_caches(
            classifier,
            telemetry.clone(),
            metrics.clone(),
            DEFAULT_QUEUE_BOUND,
            cache_policy,
            semantic,
        );
        Self::serve(
            addr,
            service,
            metrics,
            telemetry,
            crate::runtime::Readiness::Ready,
        )
    }

    /// Bind and serve any tonic classify service on a private Tokio runtime.
    fn serve<R>(
        addr: impl AsRef<str>,
        service: ClassifyServiceImpl<R>,
        metrics: Metrics,
        telemetry: Telemetry,
        readiness: crate::runtime::Readiness,
    ) -> io::Result<ClassifyServer>
    where
        R: crate::classify::ClassifierRuntime + Send + Sync + 'static,
    {
        let addr_str = addr.as_ref();
        let executor_shutdown = service.shutdown_handle();
        // Multi-thread, but ONE worker. The default spawns a worker per CPU
        // per client: on a 32-core node a caller holding 64 clients -- a load
        // driver, or a fan-out gateway filter -- spawns ~2,048 threads and dies
        // with `failed to spawn thread: Resource temporarily unavailable`.
        //
        // It must stay MULTI-thread, though. tonic drives the HTTP/2
        // connection on a background task; under a current-thread runtime that
        // task is only polled inside `block_on`, so the channel stalls and
        // every request hangs. One worker thread is the smallest setting that
        // still gives the connection somewhere to run.
        //
        // The graceful-drain path added by PR #46 is compatible with one
        // worker: `finish_shutdown` calls `runtime.block_on` from the CALLER's
        // thread, so the worker stays free to drive the serve task to
        // completion while the caller waits on it. It never blocks on itself.
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .map_err(io::Error::other)?;

        // Bind a TOKIO listener inside the runtime (an ephemeral port when the
        // address is `:0`). Registering a blocking std socket with tokio is
        // unsupported (tokio-rs/tokio#7172), so the socket is created by tokio.
        let listener = runtime
            .block_on(tokio::net::TcpListener::bind(addr_str))
            .map_err(io::Error::other)?;
        let bound = listener.local_addr()?;

        let service = generated::classify_server::ClassifyServer::new(service);
        // The standard gRPC health service (grpc.health.v1.Health) rides the
        // SAME listener as classify, so an orchestrator probes ONE port with a
        // STANDARD protocol (e.g. a Kubernetes `grpc:` readiness probe) instead
        // of inferring readiness from a bare TCP dial. It fronts the whole
        // server plus the classify service. It shares the lifecycle readiness
        // state so health clients see the transition to NOT_SERVING on drain.
        let (readiness_state, health_readiness) =
            tokio::sync::watch::channel(HealthState::from_readiness(readiness));
        let health = HealthService::with_readiness(health_readiness, &[SERVICE_NAME]);
        // I-008 evidence: count every ACCEPTED TCP connection. A client that
        // reuses one persistent HTTP/2 channel across N calls produces exactly
        // ONE accept; a client that reconnects per call produces N. Measuring
        // this at the accept boundary observes the property from OUTSIDE the
        // client, so the client cannot assert its own good behaviour.
        let accepted = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
        let accept_counter = accepted.clone();
        let incoming = tokio_stream::StreamExt::map(
            tokio_stream::wrappers::TcpListenerStream::new(listener),
            move |conn| {
                if let Ok(ref stream) = conn {
                    // Disable Nagle on every ACCEPTED connection.
                    //
                    // `Server::builder().tcp_nodelay(..)` only applies when tonic
                    // owns the listener; with `serve_with_incoming` (used here so
                    // accepted connections can be counted for I-008) tonic never
                    // touches the socket, so accepted sockets keep Nagle on.
                    //
                    // The symptom is unmistakable and expensive: a small fraction
                    // of responses stall on the peer's 40 ms delayed-ACK timer, so
                    // the latency distribution is bimodal -- ~0.28 ms for most
                    // requests and a hard cluster at 40-42 ms with essentially
                    // nothing in between. That tail alone set p99 for the whole
                    // service. `ClassifyClient::connect` already sets nodelay on
                    // the client side; this is the missing server half.
                    let _ = stream.set_nodelay(true);
                    accept_counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                }
                conn
            },
        );
        let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel();
        let serve = tonic::transport::Server::builder()
            .add_service(service)
            .add_service(crate::grpc::health::health_server::HealthServer::new(
                health,
            ))
            .serve_with_incoming_shutdown(incoming, async move {
                let _ = shutdown_rx.await;
            });

        let serve_task = runtime.spawn(serve);

        Ok(ClassifyServer {
            runtime: Some(runtime),
            serve_task: Some(serve_task),
            shutdown_tx: Some(shutdown_tx),
            executor_shutdown,
            addr: bound,
            metrics,
            telemetry,
            readiness: readiness_state,
            accepted,
            shutdown_started: false,
        })
    }

    /// Current readiness.
    ///
    /// A successfully bound server reports READY; a real model dir that fails
    /// load/warmup never constructs a server, so readiness is never claimed for
    /// a directory that merely exists (AC-002).
    pub fn readiness(&self) -> crate::runtime::Readiness {
        if self.readiness.borrow().serving {
            crate::runtime::Readiness::Ready
        } else {
            crate::runtime::Readiness::NotReady
        }
    }

    /// Mark the server unready, reject new inference work, and ask tonic to
    /// stop accepting connections. Calls admitted before this returns remain
    /// eligible to complete during [`ClassifyServer::finish_shutdown`].
    pub fn begin_shutdown(&mut self) {
        if self.shutdown_started {
            return;
        }
        self.shutdown_started = true;
        self.readiness.send_replace(HealthState::draining());
        self.executor_shutdown.stop_admission();
        if let Some(shutdown_tx) = self.shutdown_tx.take() {
            let _ = shutdown_tx.send(());
        }
    }

    /// Begin and finish a bounded graceful shutdown.
    pub fn shutdown(mut self, grace: Duration) -> ShutdownReport {
        self.begin_shutdown();
        self.finish_shutdown(grace)
    }

    /// Finish the graceful shutdown after [`ClassifyServer::begin_shutdown`].
    /// The same `grace` bounds the total time spent waiting for tonic and for
    /// inference workers to finish; unfinished native forwards cannot be
    /// interrupted and are abandoned when the process exits after the bound.
    pub fn finish_shutdown(mut self, grace: Duration) -> ShutdownReport {
        self.begin_shutdown();
        let deadline = Instant::now().checked_add(grace);

        let server_stopped = match (self.runtime.as_ref(), self.serve_task.as_mut()) {
            (Some(runtime), Some(serve_task)) => {
                match runtime.block_on(async {
                    tokio::time::timeout(remaining_until(deadline), &mut *serve_task).await
                }) {
                    Ok(Ok(Ok(()))) => true,
                    Ok(Ok(Err(error))) => {
                        eprintln!("llm-d-sc: gRPC server stopped with error: {error}");
                        false
                    }
                    Ok(Err(error)) => {
                        eprintln!("llm-d-sc: gRPC server task failed: {error}");
                        false
                    }
                    Err(_) => {
                        serve_task.abort();
                        let _ = runtime.block_on(&mut *serve_task);
                        false
                    }
                }
            }
            _ => true,
        };

        let workers_joined = self
            .executor_shutdown
            .drain_and_join(remaining_until(deadline));

        // `Runtime::drop` can wait for spawned tasks. Use the remaining grace
        // budget so a stuck connection task cannot extend shutdown indefinitely.
        if let Some(runtime) = self.runtime.take() {
            runtime.shutdown_timeout(remaining_until(deadline));
        }

        ShutdownReport {
            server_stopped,
            workers_joined,
        }
    }

    /// Wait for SIGTERM or Ctrl-C, then perform a bounded graceful shutdown.
    /// This is used by the production binary; tests can trigger the same path
    /// directly with [`ClassifyServer::begin_shutdown`].
    pub fn wait_for_shutdown_signal(self, grace: Duration) -> io::Result<ShutdownReport> {
        let runtime = self
            .runtime
            .as_ref()
            .ok_or_else(|| io::Error::other("server runtime already stopped"))?;
        match runtime.block_on(wait_for_shutdown_signal()) {
            Ok(()) => Ok(self.shutdown(grace)),
            Err(error) => {
                // Avoid dropping a live runtime with the server task still
                // serving if signal registration fails.
                let _ = self.shutdown(grace);
                Err(error)
            }
        }
    }

    /// The actual bound address (resolved after an ephemeral `:0` bind).
    pub fn local_addr(&self) -> String {
        self.addr.to_string()
    }

    /// A snapshot of the server's latency-decomposition and cache counters.
    ///
    /// The returned [`MetricsSnapshot`] exposes the accumulated
    /// queue/tokenize/forward/total latency and the cache hit/miss counters
    /// recorded by every classification the server has served (AC-012).
    pub fn metrics_snapshot(&self) -> MetricsSnapshot {
        self.metrics.snapshot()
    }

    /// A SHARED handle to the server's metrics registry.
    ///
    /// Cloning the handle shares the same counters/accumulators, so a caller
    /// (e.g. the benchmark runner) can pass it to [`BenchmarkRun::with_metrics`]
    /// to prove its own methodology and capture the stage decomposition over a
    /// measured window.
    pub fn metrics(&self) -> Metrics {
        self.metrics.clone()
    }

    /// The number of TCP connections this server has ACCEPTED.
    ///
    /// I-008 is the claim that multi-turn requests do not reconnect per call.
    /// That claim is about the transport, so it is measured at the transport:
    /// N classify calls over one persistent channel must accept exactly ONE
    /// connection.
    pub fn accepted_connection_count(&self) -> u64 {
        self.accepted.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// A copy of the captured trace events recorded by served classifications.
    ///
    /// Each [`TraceEvent`] carries the request id and context/session hashes but
    /// never the raw prompt or session text (AC-014).
    pub fn trace_capture(&self) -> Vec<TraceEvent> {
        self.telemetry.trace_capture()
    }
}

fn remaining_until(deadline: Option<Instant>) -> Duration {
    deadline
        .map(|deadline| deadline.saturating_duration_since(Instant::now()))
        .unwrap_or(Duration::MAX)
}

#[cfg(unix)]
async fn wait_for_shutdown_signal() -> io::Result<()> {
    let mut terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    tokio::select! {
        result = tokio::signal::ctrl_c() => result,
        _ = terminate.recv() => Ok(()),
    }
}

#[cfg(not(unix))]
async fn wait_for_shutdown_signal() -> io::Result<()> {
    tokio::signal::ctrl_c().await
}

/// Blocking classify client over a persistent HTTP/2 channel.
///
/// Connects once and reuses the single [`tonic::transport::Channel`] for every
/// [`ClassifyClient::classify`] call. The no-reconnect claim (I-008) is proven
/// SERVER-side by [`ClassifyServer::accepted_connection_count`], not by a
/// counter this client keeps about itself.
pub struct ClassifyClient {
    runtime: tokio::runtime::Runtime,
    channel: tonic::transport::Channel,
}

impl ClassifyClient {
    /// Connect to the server at `addr` and keep the resulting channel persistent.
    pub fn connect(addr: impl AsRef<str>) -> io::Result<ClassifyClient> {
        let addr_str = addr.as_ref();
        // Multi-thread, but ONE worker. The default spawns a worker per CPU
        // per client: on a 32-core node a caller holding 64 clients -- a load
        // driver, or a fan-out gateway filter -- spawns ~2,048 threads and dies
        // with `failed to spawn thread: Resource temporarily unavailable`.
        //
        // It must stay MULTI-thread, though. tonic drives the HTTP/2
        // connection on a background task; under a current-thread runtime that
        // task is only polled inside `block_on`, so the channel stalls and
        // every request hangs. One worker thread is the smallest setting that
        // still gives the connection somewhere to run.
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .map_err(io::Error::other)?;

        let endpoint = Endpoint::from_shared(format!("http://{addr_str}"))
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?
            .connect_timeout(std::time::Duration::from_secs(5))
            .tcp_nodelay(true);

        let channel = runtime
            .block_on(endpoint.connect())
            .map_err(io::Error::other)?;

        Ok(ClassifyClient { runtime, channel })
    }

    /// Send one classify request over the persistent channel and return the
    /// ranked signals (never a final route).
    pub fn classify(
        &mut self,
        request: ClassifyRequest,
    ) -> Result<ClassifyResponse, tonic::Status> {
        let mut client = generated::classify_client::ClassifyClient::new(self.channel.clone());
        let response = self.runtime.block_on(client.classify(request))?;
        Ok(response.into_inner())
    }
}

#[cfg(test)]
mod tests {
    use super::{parse_grpc_timeout, ClassifyServer, ClassifyServiceImpl};
    use crate::classify::{
        ClassificationInput, ClassificationResult, ClassifierRuntime, ClassifyStatus, Embedding,
        RankedSignal, RankingMode, RuntimeMetadata,
    };
    use crate::metrics::Metrics;
    use crate::runtime::Readiness;
    use crate::telemetry::Telemetry;
    use std::net::{SocketAddr, TcpStream};
    use std::sync::{mpsc, Arc, Condvar, Mutex};
    use std::time::{Duration, Instant};

    #[test]
    fn parses_grpc_timeout_units() {
        assert_eq!(parse_grpc_timeout("1S"), Some(Duration::from_secs(1)));
        assert_eq!(parse_grpc_timeout("250m"), Some(Duration::from_millis(250)));
        assert_eq!(parse_grpc_timeout("10u"), Some(Duration::from_micros(10)));
        assert_eq!(parse_grpc_timeout("10n"), Some(Duration::from_nanos(10)));
    }

    #[test]
    fn rejects_invalid_grpc_timeout_values() {
        assert_eq!(parse_grpc_timeout(""), None);
        assert_eq!(parse_grpc_timeout("1"), None);
        assert_eq!(parse_grpc_timeout("1x"), None);
        assert_eq!(parse_grpc_timeout("123456789S"), None);
        assert_eq!(parse_grpc_timeout("abcS"), None);
    }

    struct ShutdownGate {
        started: Mutex<Option<mpsc::Sender<()>>>,
        released: Mutex<bool>,
        release: Condvar,
    }

    struct ShutdownClassifier {
        gate: Arc<ShutdownGate>,
    }

    impl ClassifierRuntime for ShutdownClassifier {
        fn metadata(&self) -> RuntimeMetadata {
            RuntimeMetadata {
                classifier_id: "shutdown-test".into(),
                signal: "test".into(),
                model_revision: "test-model".into(),
                tokenizer_revision: "test-tokenizer".into(),
                taxonomy_revision: "test-taxonomy".into(),
                artifact_digest: None,
                ranking_mode: RankingMode::AnchorCosine,
            }
        }

        fn embed(
            &self,
            input: &ClassificationInput,
        ) -> Result<Embedding, crate::classify::ClassifyError> {
            if input.text == "hold-forward" {
                if let Some(started) = self
                    .gate
                    .started
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .take()
                {
                    let _ = started.send(());
                }
                let mut released = self
                    .gate
                    .released
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                while !*released {
                    released = self
                        .gate
                        .release
                        .wait(released)
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                }
            }
            Ok(Embedding::new(vec![1.0]))
        }

        fn rank(
            &self,
            _embedding: &Embedding,
            _input: &ClassificationInput,
        ) -> Result<ClassificationResult, crate::classify::ClassifyError> {
            let metadata = self.metadata();
            Ok(ClassificationResult {
                classifier_id: metadata.classifier_id,
                model_revision: metadata.model_revision,
                tokenizer_revision: metadata.tokenizer_revision,
                taxonomy_revision: metadata.taxonomy_revision,
                status: ClassifyStatus::Ok,
                ranked: vec![RankedSignal {
                    id: "result".into(),
                    score: 1.0,
                }],
            })
        }
    }

    fn request(context: &str) -> super::generated::ClassifyRequest {
        super::generated::ClassifyRequest {
            request_id: context.into(),
            session_id: "shutdown-test-session".into(),
            context: context.into(),
            signals: vec![],
            context_completeness: super::generated::ContextCompleteness::Full as i32,
        }
    }

    #[test]
    fn u035_shutdown_admission_maps_to_unavailable() {
        let service = ClassifyServiceImpl::with_executor(
            ShutdownClassifier {
                gate: Arc::new(ShutdownGate {
                    started: Mutex::new(None),
                    released: Mutex::new(false),
                    release: Condvar::new(),
                }),
            },
            Telemetry::new(),
            Metrics::new(),
            1,
        );
        let shutdown = service.shutdown_handle();
        shutdown.stop_admission();

        let client_runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("client runtime");
        let result = client_runtime.block_on(super::ClassifyTrait::classify(
            &service,
            tonic::Request::new(request("during-shutdown")),
        ));
        assert!(
            matches!(result, Err(ref status) if status.code() == tonic::Code::Unavailable),
            "closed inference admission must map to UNAVAILABLE: {result:?}"
        );
        assert!(shutdown.drain_and_join(Duration::from_secs(1)));
    }

    #[test]
    fn i013_shutdown_marks_unready_and_drains_active_rpc() {
        let (started_tx, started_rx) = mpsc::channel();
        let gate = Arc::new(ShutdownGate {
            started: Mutex::new(Some(started_tx)),
            released: Mutex::new(false),
            release: Condvar::new(),
        });
        let metrics = Metrics::new();
        let service = ClassifyServiceImpl::with_executor(
            ShutdownClassifier { gate: gate.clone() },
            Telemetry::new(),
            metrics.clone(),
            4,
        );
        let mut server = ClassifyServer::serve(
            "127.0.0.1:0",
            service,
            metrics,
            Telemetry::new(),
            Readiness::Ready,
        )
        .expect("server must bind");
        let addr = server.local_addr();

        let client_runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .expect("client runtime");
        let mut active_client = client_runtime
            .block_on(super::generated::classify_client::ClassifyClient::connect(
                format!("http://{addr}"),
            ))
            .expect("active client must connect");
        let active_call = client_runtime
            .spawn(async move { active_client.classify(request("hold-forward")).await });
        started_rx
            .recv_timeout(Duration::from_secs(1))
            .expect("active forward must start");

        server.begin_shutdown();
        assert_eq!(server.readiness(), Readiness::NotReady);

        let socket_addr: SocketAddr = addr.parse().expect("server address must parse");
        let listener_closed_by = Instant::now() + Duration::from_secs(1);
        loop {
            if TcpStream::connect_timeout(&socket_addr, Duration::from_millis(20)).is_err() {
                break;
            }
            assert!(
                Instant::now() < listener_closed_by,
                "shutdown must close the listener so the TCP readiness probe fails"
            );
            std::thread::sleep(Duration::from_millis(5));
        }

        {
            let mut released = gate
                .released
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            *released = true;
            gate.release.notify_all();
        }

        let response = client_runtime
            .block_on(active_call)
            .expect("active RPC task must finish")
            .expect("accepted RPC must drain successfully")
            .into_inner();
        assert_eq!(
            response.status,
            super::generated::ClassificationStatus::Ok as i32
        );

        let report = server.finish_shutdown(Duration::from_secs(2));
        assert!(
            report.completed(),
            "shutdown did not drain cleanly: {report:?}"
        );
    }

    #[test]
    fn r015_repeated_server_shutdown_does_not_deadlock() {
        for _ in 0..3 {
            let server = ClassifyServer::bind("127.0.0.1:0").expect("server must bind");
            let report = server.shutdown(Duration::from_secs(1));
            assert!(
                report.completed(),
                "server did not stop cleanly: {report:?}"
            );
        }
    }
}
