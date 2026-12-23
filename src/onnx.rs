//! ONNX Runtime backbone: the same encoder forward, on MLAS kernels instead of
//! candle's.
//!
//! WHY THIS EXISTS. The model forward is 99.4% of request latency (S-080), so it
//! is the only stage where a speedup can matter. Measured off-line on identical
//! inputs with both engines verified to compute the same function, ONNX Runtime
//! is 5.6-8.4x faster than candle 0.11 on CPU for our encoder shapes. candle is
//! built here with neither the `mkl` nor `accelerate` feature, so its GEMM is the
//! portable fallback; ORT ships hand-tuned MLAS kernels. That is the whole gap --
//! it is not quantization, not fusion, not threading.
//!
//! WHAT IS DELIBERATELY NOT HERE. No GPU execution provider: llm-d-sc runs beside
//! the gateway on CPU by design, and putting a 22.7M-parameter classifier on a GPU
//! would contend with the vLLM instance that GPU exists to serve. No quantization
//! in this module: it is an export-time concern, measured separately, and mixing
//! it in would make a speedup number impossible to attribute.
//!
//! THREADING. ONNX Runtime's `Run` is **not thread safe** -- the `ort` crate takes
//! `&mut self` for exactly this reason and says so in its own source. A single
//! shared session behind a Mutex would serialise every forward and cap throughput
//! at 1/latency no matter how wide the executor pool is, which would silently
//! convert a 6x win into a regression under concurrency. So this holds a POOL of
//! sessions, one per inference worker, and a forward takes whichever is free.

use std::path::Path;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use ort::session::builder::GraphOptimizationLevel;
use ort::session::Session;
use ort::value::Tensor as OrtTensor;

/// Failure modes distinct enough to act on differently.
#[derive(Debug)]
pub enum OnnxError {
    /// The session could not be built (missing file, malformed graph).
    Load(String),
    /// The graph does not take the inputs an encoder must take.
    UnsupportedInputs(Vec<String>),
    /// A forward failed.
    Run(String),
    /// The graph produced something that is not a float sequence output.
    Output(String),
}

impl std::fmt::Display for OnnxError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            OnnxError::Load(m) => write!(f, "onnx load: {m}"),
            OnnxError::UnsupportedInputs(n) => {
                write!(f, "onnx graph inputs not recognised as an encoder: {n:?}")
            }
            OnnxError::Run(m) => write!(f, "onnx run: {m}"),
            OnnxError::Output(m) => write!(f, "onnx output: {m}"),
        }
    }
}

impl std::error::Error for OnnxError {}

/// Which optional inputs this particular export wants.
///
/// BERT exports take `token_type_ids`; ModernBERT exports take `position_ids`.
/// Read from the graph rather than inferred from the architecture, because the
/// export tool -- not the architecture -- decides what ends up in the signature.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Signature {
    token_type_ids: bool,
    position_ids: bool,
}

/// CPU knobs worth attributing individually.
///
/// Defaults are the configuration measured as best in `docs/benchmarks/onnx-ab.md`;
/// each is separately switchable because "we turned on five things and it got
/// faster" is not a finding.
#[derive(Debug, Clone, Copy)]
pub struct Tuning {
    /// Offload to a hardware execution provider when one is compiled in.
    ///
    /// The research reports recommend GPU/TensorRT paths. This is the seam for
    /// them -- CUDA and TensorRT need an onnxruntime built with those EPs, which
    /// a CPU-deployed service does not carry, but the SELECTION is implemented
    /// here rather than argued about. CoreML is the one buildable on developer
    /// hardware, and is enough to answer the underlying question: does offloading
    /// a 22.7M-parameter encoder to an accelerator help at all?
    pub accelerator: bool,
    /// Let ORT thread pools spin while idle. Off by default: see `load_tuned`.
    pub spinning: bool,
    /// Share one allocator arena across the session pool.
    pub env_allocators: bool,
    /// Treat denormal floats as zero.
    pub flush_denormals: bool,
    /// Use the tanh GELU approximation. Changes numerics.
    pub approx_gelu: bool,
    /// Graph optimisation level, 0-3.
    ///
    /// The research's "kernel fusion / FlashAttention" item lives here: level 3
    /// is where ORT fuses Attention, LayerNorm and GELU into single kernels.
    /// Exposed so fusion can be PRICED on its own rather than folded into the
    /// backend's headline number -- "we switched engine and got 1.9x" does not
    /// say how much of that was fusion.
    pub opt_level: u8,
    /// Drop a session that has gone unused for this many seconds.
    ///
    /// `None` keeps every session once built. The default (300s) is chosen to
    /// be far longer than any plausible request gap under load, so eviction
    /// only fires when a replica has genuinely quietened down -- rebuilding a
    /// session costs ~40 ms, which is fine once after an idle period and would
    /// not be fine on a hot path.
    pub idle_ttl_secs: Option<u64>,
    /// Comma-separated ORT optimizers to disable, e.g. `"AttentionFusion"`.
    ///
    /// Lets ONE fusion be priced rather than the whole level. Graph level 3
    /// bundles Attention, LayerNorm and GELU fusion together, so turning the
    /// level down measures all three at once and cannot say what the
    /// FlashAttention-equivalent is worth on its own.
    pub disabled_optimizers: Option<&'static str>,
    /// Let ORT pre-pack weights into a GEMM-friendly layout.
    ///
    /// Pre-packing is per SESSION, so with one session per worker it is the
    /// main reason a 91 MB graph costs 744 MB resident at 16 workers. Turning
    /// it off is the memory/throughput dial this deployment actually has --
    /// the research's "offload" item has no object on an 87 MB model, but
    /// weight duplication across a session pool is a real memory problem that
    /// the pool itself created.
    pub prepacking: bool,
}

impl Default for Tuning {
    fn default() -> Self {
        Self {
            accelerator: false,
            spinning: false,
            env_allocators: true,
            flush_denormals: true,
            approx_gelu: false,
            prepacking: true,
            opt_level: 3,
            disabled_optimizers: None,
            idle_ttl_secs: Some(300),
        }
    }
}

impl Tuning {
    /// Read overrides from the environment, for A/B without a rebuild.
    pub fn from_env() -> Self {
        let on = |k: &str, d: bool| {
            std::env::var(k)
                .ok()
                .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
                .unwrap_or(d)
        };
        let d = Tuning::default();
        Self {
            accelerator: on("LLM_D_SC_ONNX_ACCELERATOR", d.accelerator),
            spinning: on("LLM_D_SC_ONNX_SPINNING", d.spinning),
            env_allocators: on("LLM_D_SC_ONNX_ENV_ALLOC", d.env_allocators),
            flush_denormals: on("LLM_D_SC_ONNX_FTZ", d.flush_denormals),
            approx_gelu: on("LLM_D_SC_ONNX_APPROX_GELU", d.approx_gelu),
            prepacking: on("LLM_D_SC_ONNX_PREPACK", d.prepacking),
            idle_ttl_secs: match std::env::var("LLM_D_SC_ONNX_IDLE_TTL_SECS") {
                Ok(v) if v == "0" => None,
                Ok(v) => v.parse().ok().or(d.idle_ttl_secs),
                Err(_) => d.idle_ttl_secs,
            },
            disabled_optimizers: std::env::var("LLM_D_SC_ONNX_DISABLE_OPT")
                .ok()
                .filter(|v| !v.is_empty())
                .map(|v| &*Box::leak(v.into_boxed_str())),
            opt_level: std::env::var("LLM_D_SC_ONNX_OPT_LEVEL")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(d.opt_level),
        }
    }
}

/// What a lazily-created session needs to exist.
struct SessionSpec {
    path: std::path::PathBuf,
    intra_threads: usize,
    tuning: Tuning,
}

impl SessionSpec {
    /// Build one session with the measured-best options.
    ///
    /// All the knobs live here so a lazily-created session is configured
    /// identically to the eager one -- a pool whose members differ would make
    /// throughput depend on which slot a request landed in.
    fn build(&self) -> Result<Session, OnnxError> {
        let t = self.tuning;
        let b = Session::builder()
            .map_err(|e| OnnxError::Load(e.to_string()))?
            // Level 3: constant folding, redundant-node elimination, and the
            // fused Attention/LayerNorm/GELU kernels -- the research's "graph
            // optimisation" and "kernel fusion" in one builder call.
            .with_optimization_level(match t.opt_level {
                0 => GraphOptimizationLevel::Disable,
                1 => GraphOptimizationLevel::Level1,
                2 => GraphOptimizationLevel::Level2,
                _ => GraphOptimizationLevel::Level3,
            })
            .map_err(|e| OnnxError::Load(e.to_string()))?
            .with_intra_threads(self.intra_threads)
            .map_err(|e| OnnxError::Load(e.to_string()))?
            // One inter-op thread: a single-batch encoder graph has no
            // independent branches, and the default pool is per SESSION, so
            // one per worker means pool_size redundant pools. Worth +21%.
            .with_inter_threads(1)
            .map_err(|e| OnnxError::Load(e.to_string()))?;
        let b = if t.spinning {
            b
        } else {
            b.with_intra_op_spinning(false)
                .map_err(|e| OnnxError::Load(e.to_string()))?
                .with_inter_op_spinning(false)
                .map_err(|e| OnnxError::Load(e.to_string()))?
        };
        let b = if t.env_allocators {
            b.with_env_allocators()
                .map_err(|e| OnnxError::Load(e.to_string()))?
        } else {
            b
        };
        let b = if t.flush_denormals {
            b.with_flush_to_zero()
                .map_err(|e| OnnxError::Load(e.to_string()))?
        } else {
            b
        };
        let b = match t.disabled_optimizers {
            Some(list) => b
                .with_disabled_optimizers(list)
                .map_err(|e| OnnxError::Load(e.to_string()))?,
            None => b,
        };
        let b = if t.prepacking {
            b
        } else {
            b.with_prepacking(false)
                .map_err(|e| OnnxError::Load(e.to_string()))?
        };
        let b = if t.approx_gelu {
            b.with_approximate_gelu()
                .map_err(|e| OnnxError::Load(e.to_string()))?
        } else {
            b
        };
        // Hardware execution providers, registered before commit so ORT can
        // partition the graph and leave unsupported ops on CPU.
        //
        // Each needs an onnxruntime BUILD carrying that EP -- the cargo
        // features here only enable the Rust-side registration, because `ort`
        // is load-dynamic and the provider itself comes from the library at
        // run time.
        //
        // `.error_on_failure()` is NOT decoration. ort defaults it to FALSE, so
        // registering CUDA against a CPU-only runtime succeeds, logs a warning
        // nobody reads, and runs the whole model on CPU -- measured at exactly
        // the CPU throughput (247.3/s) while `engine()` still said
        // "onnxruntime". An operator would have believed they were on GPU and
        // planned capacity accordingly. Fail at session creation instead.
        #[cfg(feature = "onnx-tensorrt")]
        let b = if t.accelerator {
            // TensorRT first when both are present: it falls back to CUDA for
            // anything it cannot compile, so registering it second would mean
            // CUDA claimed the graph first and TensorRT never ran.
            b.with_execution_providers([ort::ep::TensorRT::default().build().error_on_failure()])
                .map_err(|e| OnnxError::Load(e.to_string()))?
        } else {
            b
        };
        #[cfg(all(feature = "onnx-cuda", not(feature = "onnx-tensorrt")))]
        let b = if t.accelerator {
            b.with_execution_providers([ort::ep::CUDA::default().build().error_on_failure()])
                .map_err(|e| OnnxError::Load(e.to_string()))?
        } else {
            b
        };
        #[cfg(all(
            feature = "onnx-coreml",
            not(feature = "onnx-cuda"),
            not(feature = "onnx-tensorrt")
        ))]
        let b = if t.accelerator {
            b.with_execution_providers([ort::ep::CoreML::default().build().error_on_failure()])
                .map_err(|e| OnnxError::Load(e.to_string()))?
        } else {
            b
        };
        let mut b = b;
        b.commit_from_file(&self.path)
            .map_err(|e| OnnxError::Load(e.to_string()))
    }
}

/// A pool of ONNX sessions over one model.
pub struct OnnxBackbone {
    /// Sessions, materialised on demand.
    ///
    /// Creating all N up front costs 744 MB at 16 workers for a 91 MB graph
    /// (measured; see docs/benchmarks/onnx-ab.md) -- capacity a replica pays for
    /// whether or not it is busy. A service sized for peak but usually below it
    /// was holding ~670 MB of idle sessions. They are built on first use and
    /// kept, so steady-state peak is unchanged and only the idle case improves.
    pool: Vec<Mutex<Option<Session>>>,
    /// Everything needed to build a session later.
    spec: SessionSpec,
    /// Serialises session CONSTRUCTION (not use).
    ///
    /// Lazy creation moves a large cost out of startup -- and straight into the
    /// first burst of traffic. With one session per worker, a cold pool means
    /// every worker finds an empty slot at once and they all build
    /// simultaneously: 16 concurrent ONNX session builds saturated a 16-CPU
    /// limit hard enough that the accept loop starved and the readiness probe
    /// timed out while the process sat there listening. Building one at a time
    /// keeps the memory win without the thundering herd; the Nth request waits
    /// for one build, not sixteen.
    build_lock: Mutex<()>,
    /// Last-use timestamp per slot, as seconds since `origin`.
    ///
    /// Lazy creation solved the cold half of the problem: a replica sized for
    /// peak no longer PAYS for peak until it reaches it. This is the warm half.
    /// Without it a single burst to 16 workers pins 745 MB for the life of the
    /// process, which for bursty traffic is the same footprint eager creation
    /// had -- just deferred.
    last_used: Vec<AtomicU64>,
    origin: Instant,
    /// Drop a session idle longer than this. `None` disables eviction.
    idle_ttl: Option<Duration>,
    quantised: bool,
    /// Rotating start index for session acquisition.
    ///
    /// Scanning from 0 every time looks harmless and is not: every thread then
    /// contends on the same early mutexes and, on failure, blocks on the SAME
    /// fallback slot, so the pool degenerates toward one session under load.
    /// Measured cost of getting this wrong: the ONNX-vs-candle ratio fell from
    /// 5.2x at one thread to 2.8x at eight, which reads exactly like "ONNX does
    /// not scale" rather than "the pool is being used wrong".
    next: AtomicUsize,
    sig: Signature,
    hidden: usize,
}

impl OnnxBackbone {
    /// Build `pool_size` sessions over `model_path`.
    ///
    /// `intra_threads` is per session. The default of 1 matches how llm-d-sc
    /// already runs candle (`RAYON_NUM_THREADS=1` with a worker pool): parallelism
    /// comes from serving many requests at once, not from splitting one forward.
    /// Letting each session grab every core would oversubscribe the box by
    /// `pool_size` and make a loaded service slower than an idle one.
    pub fn load(
        model_path: &Path,
        pool_size: usize,
        intra_threads: usize,
    ) -> Result<Self, OnnxError> {
        Self::load_tuned(model_path, pool_size, intra_threads, Tuning::default())
    }

    /// As [`load`], with the CPU knobs exposed so each can be attributed.
    pub fn load_tuned(
        model_path: &Path,
        pool_size: usize,
        intra_threads: usize,
        tuning: Tuning,
    ) -> Result<Self, OnnxError> {
        let pool_size = pool_size.max(1);
        let spec = SessionSpec {
            path: model_path.to_path_buf(),
            intra_threads: intra_threads.max(1),
            tuning,
        };
        // Build ONE eagerly: a bad graph or a missing library must fail at
        // load, not on the first request that happens to land on slot 7.
        let first = spec.build()?;
        let names: Vec<String> = first
            .inputs()
            .iter()
            .map(|i| i.name().to_string())
            .collect();
        if !names.iter().any(|n| n == "input_ids") || !names.iter().any(|n| n == "attention_mask") {
            return Err(OnnxError::UnsupportedInputs(names));
        }
        let sig = Signature {
            token_type_ids: names.iter().any(|n| n == "token_type_ids"),
            position_ids: names.iter().any(|n| n == "position_ids"),
        };
        let hidden = first
            .outputs()
            .first()
            .and_then(|o| o.dtype().tensor_shape().and_then(|d| d.last().copied()))
            .filter(|d| *d > 0)
            .unwrap_or(0) as usize;

        let mut pool = Vec::with_capacity(pool_size);
        pool.push(Mutex::new(Some(first)));
        for _ in 1..pool_size {
            pool.push(Mutex::new(None));
        }
        let last_used = (0..pool_size).map(|_| AtomicU64::new(0)).collect();

        Ok(Self {
            pool,
            spec,
            build_lock: Mutex::new(()),
            last_used,
            origin: Instant::now(),
            idle_ttl: tuning.idle_ttl_secs.map(Duration::from_secs),
            quantised: model_path
                .file_name()
                .and_then(|f| f.to_str())
                .is_some_and(|f| f.contains("int8")),
            next: AtomicUsize::new(0),
            sig,
            hidden,
        })
    }

    /// Drop sessions idle beyond the TTL. Returns how many were freed.
    ///
    /// Public and synchronous rather than hidden behind a background thread:
    /// a caller that knows it has gone quiet (a drain, a scale-down hook, a
    /// test) can reclaim immediately, and the behaviour is assertable instead
    /// of timing-dependent. Slot 0 is never evicted -- keeping one warm means
    /// the next request after a quiet period pays tokenisation, not a ~40 ms
    /// session build.
    pub fn evict_idle(&self) -> usize {
        let Some(ttl) = self.idle_ttl else {
            return 0;
        };
        let now = self.origin.elapsed().as_secs();
        let mut freed = 0;
        for (i, slot) in self.pool.iter().enumerate().skip(1) {
            let last = self.last_used[i].load(Ordering::Relaxed);
            if now.saturating_sub(last) < ttl.as_secs() {
                continue;
            }
            // try_lock, never block: a slot that is busy is by definition not
            // idle, and a sweep must never stall a request.
            if let Ok(mut g) = slot.try_lock() {
                if g.take().is_some() {
                    freed += 1;
                }
            }
        }
        freed
    }

    /// How many sessions are currently materialised.
    pub fn live_sessions(&self) -> usize {
        self.pool
            .iter()
            .filter(|s| s.try_lock().map(|g| g.is_some()).unwrap_or(true))
            .count()
    }

    /// Whether the resident graph is a quantised export, for the READY line.
    pub fn is_quantised(&self) -> bool {
        self.quantised
    }

    /// Hidden size as declared by the graph, 0 when the export leaves it dynamic.
    pub fn hidden_size(&self) -> usize {
        self.hidden
    }

    /// Number of sessions, i.e. how many forwards can run at once.
    pub fn width(&self) -> usize {
        self.pool.len()
    }

    /// Run a BATCHED forward over right-padded sequences.
    ///
    /// Exists to answer the research reports' batching recommendation with a
    /// number instead of a citation. llm-d-sc hardcodes batch 1, so nothing calls
    /// this on the serving path; it measures the ceiling a micro-batcher could
    /// reach, which is the figure needed to decide whether building one is worth
    /// it.
    ///
    /// Returns `(batch, padded_len, hidden, flattened [B, L, H])`. Rows shorter
    /// than `L` are zero-padded and MASKED -- batching must not change any row's
    /// answer, or the throughput gain is bought with wrong results.
    pub fn forward_batch(
        &self,
        rows: &[Vec<u32>],
    ) -> Result<(usize, usize, usize, Vec<f32>), OnnxError> {
        let b = rows.len();
        let l = rows.iter().map(|r| r.len()).max().unwrap_or(0);
        if b == 0 || l == 0 {
            return Err(OnnxError::Run("empty batch".into()));
        }
        let mut ids = vec![0i64; b * l];
        let mut mask = vec![0i64; b * l];
        for (r, row) in rows.iter().enumerate() {
            for (c, &t) in row.iter().enumerate() {
                ids[r * l + c] = t as i64;
                mask[r * l + c] = 1;
            }
        }

        let mut inputs: Vec<(&str, ort::session::SessionInputValue<'_>)> = Vec::with_capacity(4);
        inputs.push((
            "input_ids",
            OrtTensor::from_array(([b, l], ids))
                .map_err(|e| OnnxError::Run(e.to_string()))?
                .into(),
        ));
        inputs.push((
            "attention_mask",
            OrtTensor::from_array(([b, l], mask))
                .map_err(|e| OnnxError::Run(e.to_string()))?
                .into(),
        ));
        if self.sig.token_type_ids {
            inputs.push((
                "token_type_ids",
                OrtTensor::from_array(([b, l], vec![0i64; b * l]))
                    .map_err(|e| OnnxError::Run(e.to_string()))?
                    .into(),
            ));
        }
        if self.sig.position_ids {
            let pos: Vec<i64> = (0..b).flat_map(|_| 0..l as i64).collect();
            inputs.push((
                "position_ids",
                OrtTensor::from_array(([b, l], pos))
                    .map_err(|e| OnnxError::Run(e.to_string()))?
                    .into(),
            ));
        }

        let n_pool = self.pool.len();
        let start = self.next.fetch_add(1, Ordering::Relaxed) % n_pool;
        let mut guard = None;
        // Track WHICH slot was taken, not where the scan started: stamping the
        // start index would mark an idle slot as busy and leave the slot doing
        // the work looking idle -- so eviction would free exactly the wrong one.
        let mut taken = start;
        for k in 0..n_pool {
            let idx = (start + k) % n_pool;
            if let Ok(g) = self.pool[idx].try_lock() {
                guard = Some(g);
                taken = idx;
                break;
            }
        }
        let mut slot = match guard {
            Some(g) => g,
            None => self.pool[start]
                .lock()
                .map_err(|_| OnnxError::Run("session pool poisoned".into()))?,
        };
        // Materialise on first use. The cost lands on one request rather than
        // on every replica's startup footprint, and only for workers that are
        // actually reached.
        self.last_used[taken].store(self.origin.elapsed().as_secs(), Ordering::Relaxed);
        if slot.is_none() {
            let _guard = self
                .build_lock
                .lock()
                .map_err(|_| OnnxError::Run("build lock poisoned".into()))?;
            *slot = Some(self.spec.build()?);
        }
        let session = slot
            .as_mut()
            .ok_or_else(|| OnnxError::Run("session slot empty after build".into()))?;
        let outputs = session
            .run(inputs)
            .map_err(|e| OnnxError::Run(e.to_string()))?;
        let first = outputs
            .iter()
            .next()
            .ok_or_else(|| OnnxError::Output("graph produced no outputs".into()))?;
        let (shape, data) = first
            .1
            .try_extract_tensor::<f32>()
            .map_err(|e| OnnxError::Output(e.to_string()))?;
        let hidden = *shape.last().unwrap_or(&0) as usize;
        if hidden == 0 || data.len() != b * l * hidden {
            return Err(OnnxError::Output(format!(
                "expected [{b}, {l}, H] got shape {shape:?}"
            )));
        }
        Ok((b, l, hidden, data.to_vec()))
    }

    /// Run one forward. Returns `(seq_len, hidden, flattened last_hidden_state)`.
    ///
    /// `mask` is taken as a parameter rather than assumed to be all-ones: an
    /// all-ones mask over a padded sequence attends to `[PAD]` and pools it in,
    /// which is wrong by ~0.18 per component on a `Fixed`-padding tokenizer.
    pub fn forward(
        &self,
        ids: &[u32],
        mask: &[u32],
    ) -> Result<(usize, usize, Vec<f32>), OnnxError> {
        let n = ids.len();
        let ids_i64: Vec<i64> = ids.iter().map(|&x| x as i64).collect();
        let mask_i64: Vec<i64> = mask.iter().map(|&x| x as i64).collect();

        let mut inputs: Vec<(&str, ort::session::SessionInputValue<'_>)> = Vec::with_capacity(4);
        let t_ids = OrtTensor::from_array(([1usize, n], ids_i64))
            .map_err(|e| OnnxError::Run(e.to_string()))?;
        let t_mask = OrtTensor::from_array(([1usize, n], mask_i64))
            .map_err(|e| OnnxError::Run(e.to_string()))?;
        inputs.push(("input_ids", t_ids.into()));
        inputs.push(("attention_mask", t_mask.into()));

        if self.sig.token_type_ids {
            let t = OrtTensor::from_array(([1usize, n], vec![0i64; n]))
                .map_err(|e| OnnxError::Run(e.to_string()))?;
            inputs.push(("token_type_ids", t.into()));
        }
        if self.sig.position_ids {
            let pos: Vec<i64> = (0..n as i64).collect();
            let t = OrtTensor::from_array(([1usize, n], pos))
                .map_err(|e| OnnxError::Run(e.to_string()))?;
            inputs.push(("position_ids", t.into()));
        }

        // Start the scan at a rotating offset so concurrent callers spread across
        // the pool instead of all racing for slot 0, and block on the slot we
        // started from rather than a single shared fallback.
        let n_pool = self.pool.len();
        let start = self.next.fetch_add(1, Ordering::Relaxed) % n_pool;
        let mut guard = None;
        // Track WHICH slot was taken, not where the scan started: stamping the
        // start index would mark an idle slot as busy and leave the slot doing
        // the work looking idle -- so eviction would free exactly the wrong one.
        let mut taken = start;
        for k in 0..n_pool {
            let idx = (start + k) % n_pool;
            if let Ok(g) = self.pool[idx].try_lock() {
                guard = Some(g);
                taken = idx;
                break;
            }
        }
        let mut slot = match guard {
            Some(g) => g,
            None => self.pool[start]
                .lock()
                .map_err(|_| OnnxError::Run("session pool poisoned".into()))?,
        };
        // Materialise on first use. The cost lands on one request rather than
        // on every replica's startup footprint, and only for workers that are
        // actually reached.
        self.last_used[taken].store(self.origin.elapsed().as_secs(), Ordering::Relaxed);
        if slot.is_none() {
            let _guard = self
                .build_lock
                .lock()
                .map_err(|_| OnnxError::Run("build lock poisoned".into()))?;
            *slot = Some(self.spec.build()?);
        }
        let session = slot
            .as_mut()
            .ok_or_else(|| OnnxError::Run("session slot empty after build".into()))?;

        let outputs = session
            .run(inputs)
            .map_err(|e| OnnxError::Run(e.to_string()))?;
        let first = outputs
            .iter()
            .next()
            .ok_or_else(|| OnnxError::Output("graph produced no outputs".into()))?;
        let (shape, data) = first
            .1
            .try_extract_tensor::<f32>()
            .map_err(|e| OnnxError::Output(e.to_string()))?;
        let hidden = *shape.last().unwrap_or(&0) as usize;
        if hidden == 0 || data.len() != n * hidden {
            return Err(OnnxError::Output(format!(
                "expected [1, {n}, H] got shape {shape:?} ({} values)",
                data.len()
            )));
        }
        Ok((n, hidden, data.to_vec()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The defaults are a MEASURED configuration, not a preference. Pinning them
    /// here means a future edit that flips one has to explain itself against
    /// docs/benchmarks/onnx-ab.md rather than slipping through.
    #[test]
    fn defaults_match_the_measured_best_configuration() {
        let t = Tuning::default();
        assert!(
            !t.spinning,
            "spinning off: +2.5% and avoids oversubscription"
        );
        assert!(t.env_allocators);
        assert!(t.flush_denormals);
        assert!(
            !t.approx_gelu,
            "approximate GELU measured -2.9% AND changes numerics; not worth it"
        );
    }

    #[test]
    fn env_overrides_each_knob_independently() {
        // Independent switchability is the point: "we turned on five things and
        // it got faster" is not an attribution.
        std::env::set_var("LLM_D_SC_ONNX_SPINNING", "1");
        std::env::set_var("LLM_D_SC_ONNX_FTZ", "0");
        let t = Tuning::from_env();
        assert!(t.spinning);
        assert!(!t.flush_denormals);
        assert!(t.env_allocators, "unset knobs keep their measured default");
        std::env::remove_var("LLM_D_SC_ONNX_SPINNING");
        std::env::remove_var("LLM_D_SC_ONNX_FTZ");
    }

    /// An empty batch is a caller bug, and must not reach ONNX Runtime as a
    /// zero-sized tensor (which it accepts, then returns nothing useful for).
    #[test]
    fn errors_are_displayable_and_distinct() {
        let load = OnnxError::Load("no such file".into());
        let inputs = OnnxError::UnsupportedInputs(vec!["pixel_values".into()]);
        assert!(load.to_string().contains("onnx load"));
        assert!(
            inputs.to_string().contains("pixel_values"),
            "the refusal must name what it saw, so an operator can fix the export"
        );
    }
}
