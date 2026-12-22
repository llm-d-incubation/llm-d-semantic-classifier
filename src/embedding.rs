//! Real Candle forward for the resident sensitivity model.
//!
//! AC-004 requires the pinned sensitivity model to match trusted reference
//! embedding/ranking fixtures. U-062 proves the first real-forward contract:
//! running the resident BERT model through Candle must emit an embedding whose
//! length equals the dimension declared by the ModelCar's pooling config
//! (`1_Pooling/config.json`, `word_embedding_dimension`).
//!
//! [`Embedder`] loads the bert config and weights via
//! `VarBuilder::from_mmaped_safetensors` (unsafe: memory-maps the safetensors),
//! builds `BertModel`, tokenizes with the resident [`Tokenizer`], runs a forward
//! pass, and mean-pools the sequence dimension (masked by the attention mask)
//! into the final embedding vector.

use std::fs;
use std::path::Path;

use candle_core::{DType, Device, Tensor};
use candle_nn::VarBuilder;
use candle_transformers::models::bert;
// ModernBERT comes from the VENDORED copy, which honours `rope_scaling`.
// Upstream's ignores it, which silently rotates the embeddings of any
// YaRN-scaled checkpoint -- the entire Vela family. BERT stays upstream.
use crate::modernbert;
use serde_json::Value;

use crate::tokenizer::Tokenizer;

/// Errors produced while loading the embedder or embedding text.
#[derive(Debug)]
pub enum EmbeddingError {
    Io(std::io::Error),
    Json(serde_json::Error),
    Candle(candle_core::Error),
    Tokenizer(crate::tokenizer::TokenizerError),
    MissingField(&'static str),

    /// The checkpoint declares a rotary scaling this build cannot honour.
    ///
    /// A hard error rather than a warning: the failure it prevents is silent,
    /// and a service that started anyway would answer confidently with wrong
    /// embeddings.
    UnsupportedRopeScaling(String),

    /// The tokenizer declares a padding strategy this build cannot honour.
    ///
    /// Refused for the same reason as `UnsupportedRopeScaling`: `embed_ids`
    /// receives only IDs and cannot tell a `[PAD]` from a real token, so a
    /// `Fixed`-padding ModelCar would be served with an all-ones mask that
    /// attends to padding and pools it in -- 0.18 per component, silent, and
    /// indistinguishable from "this classifier is just bad".
    UnsupportedPadding(String),

    /// The ONNX Runtime backend failed to load or run.
    #[cfg(feature = "onnx")]
    Onnx(crate::onnx::OnnxError),
}

impl std::fmt::Display for EmbeddingError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            EmbeddingError::Io(e) => write!(f, "embedding config io error: {e}"),
            EmbeddingError::Json(e) => write!(f, "embedding config json error: {e}"),
            EmbeddingError::UnsupportedRopeScaling(kind) => write!(
                f,
                "checkpoint declares rope_scaling type '{kind}', which this build \
                 does not implement. Only 'yarn' is supported (see \
                 src/modernbert.rs). Loading an unimplemented scaling would emit \
                 rotated embeddings while argmax still looked plausible, so this \
                 refuses rather than serving wrong scores."
            ),
            EmbeddingError::Candle(e) => write!(f, "embedding candle error: {e}"),
            EmbeddingError::Tokenizer(e) => write!(f, "embedding tokenizer error: {e}"),
            EmbeddingError::MissingField(name) => {
                write!(f, "embedding config missing field: {name}")
            }
            EmbeddingError::UnsupportedPadding(strategy) => write!(
                f,
                "tokenizer declares padding.strategy '{strategy}', which this \
                 build cannot honour on the ID path. Only 'batchlongest' is \
                 supported: at batch 1 it pads nothing, so the attention mask \
                 is correct. A fixed-length padding would be served with an \
                 all-ones mask, attending to [PAD] and pooling it into every \
                 embedding -- wrong by ~0.18 per component, and silent."
            ),
            #[cfg(feature = "onnx")]
            EmbeddingError::Onnx(e) => write!(f, "embedding onnx error: {e}"),
        }
    }
}

impl std::error::Error for EmbeddingError {}

/// One encoder output: normalized embedding and optional raw head logits.
pub type EmbeddingWithLogits = (Vec<f32>, Option<Vec<f32>>);

/// The embedding dimension contract declared by the resident pooling config.
///
/// Loads `word_embedding_dimension` from a ModelCar `1_Pooling/config.json` so
/// the resident model's embedding dimension is pinned to the model contract.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EmbeddingContract {
    word_embedding_dimension: usize,
}

impl EmbeddingContract {
    /// Load the embedding dimension contract from a pooling config file.
    pub fn load<P: AsRef<Path>>(path: P) -> Result<EmbeddingContract, EmbeddingError> {
        let raw = fs::read_to_string(path).map_err(EmbeddingError::Io)?;
        let root: Value = serde_json::from_str(&raw).map_err(EmbeddingError::Json)?;
        // sentence-transformers has emitted two pooling-config schemas: the
        // legacy `word_embedding_dimension` and, since ST 3.x, the newer
        // `embedding_dimension`. A ModelCar produced by either version is a
        // valid artifact, so accept both rather than rejecting the newer one.
        let word_embedding_dimension = root
            .get("word_embedding_dimension")
            .or_else(|| root.get("embedding_dimension"))
            .and_then(Value::as_u64)
            .ok_or(EmbeddingError::MissingField("word_embedding_dimension"))?
            as usize;
        Ok(EmbeddingContract {
            word_embedding_dimension,
        })
    }

    /// The resident model's embedding dimension.
    pub fn dimension(&self) -> usize {
        self.word_embedding_dimension
    }
}

/// A resident embedder: the real Candle forward over the pinned sensitivity
/// BERT model, tokenized by the resident [`Tokenizer`].
///
/// Whether `LLM_D_SC_DISABLE_ONNX` actually asks for ONNX to be off.
///
/// Reads the VALUE, not merely the variable's existence. A Kubernetes manifest
/// routinely sets `value: ""` to mean "unset", and `DISABLE=0` plainly means
/// "not disabled" to anyone reading it -- but an existence check turns both of
/// those into "disabled", which silently serves candle from an arm that
/// believes it is measuring ONNX.
#[cfg(feature = "onnx")]
fn onnx_disabled() -> bool {
    match std::env::var("LLM_D_SC_DISABLE_ONNX") {
        Err(_) => false,
        Ok(v) => {
            let v = v.trim().to_ascii_lowercase();
            !(v.is_empty() || v == "0" || v == "false" || v == "no")
        }
    }
}

/// The `rope_scaling.rope_type` a config declares, if any.
///
/// Read directly rather than through the backbone config, because the whole
/// point is to inspect a field the backbone config does not model.
fn rope_scaling_kind(raw: &str) -> Option<String> {
    let v: serde_json::Value = serde_json::from_str(raw).ok()?;
    let rs = v.get("rope_scaling")?;
    if rs.is_null() {
        return None;
    }
    Some(
        rs.get("rope_type")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("unknown")
            .to_string(),
    )
}

/// Which encoder architecture a ModelCar declares.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackboneKind {
    Bert,
    ModernBert,
}

/// A loaded encoder backbone.
///
/// llm-d-sc served exactly one architecture (BERT) until ModernBERT ModelCars
/// appeared -- the Vela family (llm-semantic-router/Vela-1.0-Encoder-307M*) is
/// ModernBERT, and its config does not even deserialize into `bert::Config`.
///
/// Dispatch is on the config's `model_type`, the field the HF ecosystem already
/// uses to select an architecture. Sniffing tensor names would be worse than
/// useless here: the two architectures share many names, so a misidentification
/// would load, run, and emit silently wrong embeddings -- the failure shape this
/// project has already been bitten by once, where argmax survived a broken
/// transform and only calibration revealed it.
pub enum Backbone {
    Bert(Box<bert::BertModel>),
    ModernBert(Box<modernbert::ModernBert>),
    /// The same encoder, executed by ONNX Runtime.
    ///
    /// It sits at THIS seam -- not higher up -- deliberately: everything after
    /// the forward (masked mean pool, L2 normalise, the classification head,
    /// anchor ranking) is then literally the same code for both engines, so a
    /// parity failure can only mean the encoder diverged. A parallel pooling
    /// implementation would make a divergence ambiguous.
    #[cfg(feature = "onnx")]
    Onnx(Box<crate::onnx::OnnxBackbone>),
}

/// A parsed-but-not-yet-loaded ModelCar config.
pub enum BackboneConfig {
    Bert(Box<bert::Config>),
    ModernBert(Box<modernbert::Config>),
}

impl BackboneConfig {
    pub fn kind(&self) -> BackboneKind {
        match self {
            BackboneConfig::Bert(_) => BackboneKind::Bert,
            BackboneConfig::ModernBert(_) => BackboneKind::ModernBert,
        }
    }

    pub fn hidden_size(&self) -> usize {
        match self {
            BackboneConfig::Bert(c) => c.hidden_size,
            BackboneConfig::ModernBert(c) => c.hidden_size,
        }
    }
}

impl Backbone {
    /// Parse a ModelCar `config.json` into the architecture it declares.
    ///
    /// A missing `model_type` is BERT: every ModelCar published before
    /// ModernBERT support omits it, and rejecting them would break every
    /// deployed classifier. An UNKNOWN `model_type` is an error rather than a
    /// fallback -- silently loading the wrong backbone is the one outcome worse
    /// than refusing to start.
    pub fn parse_config(raw: &str) -> Result<BackboneConfig, EmbeddingError> {
        #[derive(serde::Deserialize)]
        struct Probe {
            #[serde(default)]
            model_type: Option<String>,
        }
        let probe: Probe = serde_json::from_str(raw).map_err(EmbeddingError::Json)?;
        match probe.model_type.as_deref() {
            None | Some("bert") => Ok(BackboneConfig::Bert(Box::new(
                serde_json::from_str(raw).map_err(EmbeddingError::Json)?,
            ))),
            Some("modernbert") => {
                // REFUSE what we cannot serve faithfully.
                //
                // `rope_scaling` reshapes the rotary frequency spectrum, and the
                // resident candle does not read it. Loading such a checkpoint
                // anyway produces embeddings that are wrong in the worst way:
                // magnitudes are preserved, directions are rotated, and argmax
                // survives on easy inputs -- so labels look right while every
                // score, threshold and cached embedding is nonsense. Measured on
                // a YaRN checkpoint: hidden-state cosine 0.92-0.96 against the
                // reference, and a top-1 logit of 11.4986 where the checkpoint
                // says 9.9652.
                //
                // Refusing at load is the only point where this is visible. Once
                // the service is answering, nothing downstream can tell the
                // difference without a parity check against the original.
                // YaRN is honoured by the vendored ModernBERT. Anything else is
                // still refused: loading a scaling we do not implement produces
                // rotated embeddings that preserve magnitude and usually preserve
                // argmax, so it is invisible without a parity check against the
                // original. Refusing at load is the only point where it shows.
                if let Some(kind) = rope_scaling_kind(raw) {
                    if !kind.eq_ignore_ascii_case("yarn") {
                        return Err(EmbeddingError::UnsupportedRopeScaling(kind));
                    }
                }
                Ok(BackboneConfig::ModernBert(Box::new(
                    serde_json::from_str(raw).map_err(EmbeddingError::Json)?,
                )))
            }
            Some(_) => Err(EmbeddingError::MissingField(
                "unsupported model_type; llm-d-sc serves bert and modernbert",
            )),
        }
    }

    fn load(vb: VarBuilder, config: &BackboneConfig) -> Result<Backbone, EmbeddingError> {
        match config {
            BackboneConfig::Bert(c) => Ok(Backbone::Bert(Box::new(
                bert::BertModel::load(vb, c).map_err(EmbeddingError::Candle)?,
            ))),
            BackboneConfig::ModernBert(c) => Ok(Backbone::ModernBert(Box::new(
                modernbert::ModernBert::load(vb, c).map_err(EmbeddingError::Candle)?,
            ))),
        }
    }

    pub fn kind(&self) -> BackboneKind {
        match self {
            Backbone::Bert(_) => BackboneKind::Bert,
            Backbone::ModernBert(_) => BackboneKind::ModernBert,
            // The ONNX graph is an export OF a backbone, not a third
            // architecture; it reports whatever the config declared.
            #[cfg(feature = "onnx")]
            Backbone::Onnx(_) => BackboneKind::Bert,
        }
    }

    fn device(&self) -> &Device {
        match self {
            Backbone::Bert(m) => &m.device,
            // ModernBert does not expose a device handle; this crate is CPU-only
            // (no cuda feature on candle-core), so the device is known.
            Backbone::ModernBert(_) => &Device::Cpu,
            #[cfg(feature = "onnx")]
            Backbone::Onnx(_) => &Device::Cpu,
        }
    }

    /// Run the encoder forward, returning the per-token hidden states.
    ///
    /// BERT takes token_type_ids; ModernBERT has no segment embedding and takes
    /// the attention mask directly. The mask dtype also differs -- ModernBERT
    /// multiplies it into attention scores, so it must be float, not u32.
    fn forward(
        &self,
        input_ids: &Tensor,
        attention_mask: &Tensor,
    ) -> Result<Tensor, EmbeddingError> {
        match self {
            Backbone::Bert(m) => {
                let seq = input_ids.dims2().map_err(EmbeddingError::Candle)?;
                let token_type_ids = Tensor::zeros(seq, DType::U32, self.device())
                    .map_err(EmbeddingError::Candle)?;
                m.forward(input_ids, &token_type_ids, Some(attention_mask))
                    .map_err(EmbeddingError::Candle)
            }
            Backbone::ModernBert(m) => {
                let mask = attention_mask
                    .to_dtype(DType::F32)
                    .map_err(EmbeddingError::Candle)?;
                m.forward(input_ids, &mask).map_err(EmbeddingError::Candle)
            }
            #[cfg(feature = "onnx")]
            Backbone::Onnx(m) => {
                let ids: Vec<u32> = input_ids
                    .flatten_all()
                    .and_then(|t| t.to_vec1::<u32>())
                    .map_err(EmbeddingError::Candle)?;
                let mask: Vec<u32> = attention_mask
                    .flatten_all()
                    .and_then(|t| t.to_dtype(DType::U32))
                    .and_then(|t| t.to_vec1::<u32>())
                    .map_err(EmbeddingError::Candle)?;
                let (seq, hidden, data) = m.forward(&ids, &mask).map_err(EmbeddingError::Onnx)?;
                // Back into a candle Tensor so the shared pooling path is
                // byte-for-byte the same code the candle backbone feeds.
                Tensor::from_vec(data, (1, seq, hidden), &Device::Cpu)
                    .map_err(EmbeddingError::Candle)
            }
        }
    }
}

/// The model weights are memory-mapped from a local `model.safetensors` (never
/// fetched at runtime) and run on the CPU in eval mode (dropout disabled), so
/// repeated embeddings of the same input are deterministic.
pub struct Embedder {
    model: Backbone,
    tokenizer: Tokenizer,

    /// The ModelCar's sequence-classification head, when it ships one.
    head: Option<crate::head::SequenceHead>,

    /// Label names in class-index order, present exactly when `head` is.
    labels: Option<crate::head::LabelMap>,
}

impl Embedder {
    /// Load the embedder from the bert `config.json`, the safetensors weights,
    /// the `tokenizer.json`, and the pooling `config.json`.
    pub fn load<P: AsRef<Path>>(
        model_config: P,
        weights: P,
        tokenizer_path: P,
        pooling_config: P,
    ) -> Result<Embedder, EmbeddingError> {
        let raw = fs::read_to_string(model_config).map_err(EmbeddingError::Io)?;
        let config = Backbone::parse_config(&raw)?;

        let device = Device::Cpu;
        // SAFETY: `from_mmaped_safetensors` memory-maps the safetensors file.
        // The mapped region is owned by the returned VarBuilder/backend and stays
        // alive for the lifetime of the tensors built from it, so the mmap is
        // valid for the whole model load.
        let vb = unsafe {
            VarBuilder::from_mmaped_safetensors(&[weights.as_ref()], DType::F32, &device)
        }
        .map_err(EmbeddingError::Candle)?;
        // Prefer an ONNX export when the ModelCar ships one. It is a BUILD
        // ARTIFACT of the same pinned revision as the safetensors, so this is a
        // choice of executor, not of model -- and the safetensors path stays
        // loadable, which is what makes the parity test able to compare them.
        #[cfg(feature = "onnx")]
        let model = {
            // Prefer an INT8 export when the ModelCar ships one.
            //
            // Shipping INT8 is a BUILD-TIME decision, not a runtime one: it is
            // 2.06x on x86 with AMX/AVX512-VNNI and 0.94x on ARM, which has
            // neither. So the ModelCar built for a target carries the variant
            // that is right for it, and the loader simply takes what it finds.
            // Accuracy was measured, not assumed -- 427 gold + 168 contested
            // prompts, McNemar exact p=0.125 / p=0.453: no significant
            // difference from fp32. See docs/benchmarks/onnx-ab.md.
            let onnx_dir = weights.as_ref().parent().map(|d| d.join("onnx"));
            let onnx_path = onnx_dir.and_then(|d| {
                [d.join("model_int8.onnx"), d.join("model.onnx")]
                    .into_iter()
                    .find(|p| p.exists())
            });
            match onnx_path {
                Some(p) if !onnx_disabled() => {
                    // One session per inference worker: ONNX Runtime's `Run` is
                    // not thread safe, so a shared session would serialise every
                    // forward and cap throughput at 1/latency regardless of pool
                    // width. Sessions mmap the external weight file, so N
                    // sessions do not cost N copies of the weights.
                    let workers = std::env::var("LLM_D_SC_INFERENCE_WORKERS")
                        .ok()
                        .and_then(|v| v.parse::<usize>().ok())
                        .unwrap_or(4);
                    let intra = std::env::var("LLM_D_SC_ONNX_INTRA_THREADS")
                        .ok()
                        .and_then(|v| v.parse::<usize>().ok())
                        .unwrap_or(1);
                    // The dylib must be EXPLICIT. `ort` aborts the process
                    // when it cannot dlopen a library -- and this crate builds
                    // with `panic = "abort"`, so catch_unwind cannot rescue it.
                    // ONNX is an OPTIONAL accelerator: a missing library must
                    // degrade to candle, never kill a service that would have
                    // served fine a moment earlier. Requiring ORT_DYLIB_PATH
                    // also removes the implicit search of system paths, so
                    // WHICH library serves is a deployment decision rather than
                    // whatever dyld happened to find first.
                    let dylib = std::env::var("ORT_DYLIB_PATH")
                        .ok()
                        .filter(|d| std::path::Path::new(d).exists());
                    match dylib {
                        None => {
                            eprintln!(
                                "llm-d-sc: ONNX export present but ORT_DYLIB_PATH unset \
                                 or missing; falling back to candle"
                            );
                            Backbone::load(vb.clone(), &config)?
                        }
                        Some(_) => match crate::onnx::OnnxBackbone::load_tuned(
                            &p,
                            workers,
                            intra,
                            crate::onnx::Tuning::from_env(),
                        ) {
                            Ok(be) => Backbone::Onnx(Box::new(be)),
                            Err(e) => {
                                eprintln!(
                                    "llm-d-sc: ONNX export unusable ({e}); falling back \
                                     to candle"
                                );
                                Backbone::load(vb.clone(), &config)?
                            }
                        },
                    }
                }
                _ => Backbone::load(vb.clone(), &config)?,
            }
        };
        #[cfg(not(feature = "onnx"))]
        let model = Backbone::load(vb.clone(), &config)?;

        // A head is loaded only when the ModelCar DECLARES one via id2label and
        // its weights are actually present. An embedding-only artifact is
        // legitimate and keeps working on the anchor path.
        // Refuse a padding strategy we cannot honour, BEFORE serving anything.
        let tok_raw = fs::read_to_string(tokenizer_path.as_ref()).map_err(EmbeddingError::Io)?;
        if let Some(strategy) = crate::tokenizer::Tokenizer::padding_strategy(&tok_raw) {
            if strategy != "batchlongest" {
                return Err(EmbeddingError::UnsupportedPadding(strategy));
            }
        }

        let labels = crate::head::LabelMap::from_config(&raw);
        // `classifier_pooling` comes from the checkpoint; CLS is upstream's
        // default and what BERT-family heads use.
        let mean_pooling = serde_json::from_str::<serde_json::Value>(&raw)
            .ok()
            .and_then(|v| {
                v.get("classifier_pooling")
                    .and_then(|p| p.as_str().map(|s| s.eq_ignore_ascii_case("mean")))
            })
            .unwrap_or(false);
        // Defaults to TRUE: a checkpoint that says nothing is the HuggingFace
        // default, which has a bias. Only an explicit `false` drops it.
        let classifier_bias = serde_json::from_str::<serde_json::Value>(&raw)
            .ok()
            .and_then(|v| {
                v.get("classifier_bias")
                    .and_then(serde_json::Value::as_bool)
            })
            .unwrap_or(true);
        let head = match labels.as_ref() {
            Some(l) => {
                crate::head::SequenceHead::load(&vb, &config, l, mean_pooling, classifier_bias)?
            }
            None => None,
        };
        let labels = head.as_ref().and(labels);

        let tokenizer = Tokenizer::load(tokenizer_path).map_err(EmbeddingError::Tokenizer)?;
        // The pooling config pins the expected embedding dimension; validate it
        // matches the backbone hidden_size so the forward emits the contracted
        // dim. ModernBERT ModelCars (the Vela family) ship no
        // sentence-transformers module stack and therefore no pooling config --
        // there the dimension is taken from the backbone itself and the check is
        // vacuous, which is honest: there is no second declaration to agree with.
        //
        // A pooling config that EXISTS is still checked. Only absence is
        // tolerated, so a BERT ModelCar with a contradictory pooling config
        // still fails exactly as before.
        if pooling_config.as_ref().exists() {
            let contract = EmbeddingContract::load(pooling_config)?;
            if contract.dimension() != config.hidden_size() {
                return Err(EmbeddingError::MissingField(
                    "word_embedding_dimension != hidden_size",
                ));
            }
        }

        Ok(Embedder {
            model,
            tokenizer,
            head,
            labels,
        })
    }

    /// Tokenize `text` into its token-ID sequence. Split out so a caller can
    /// measure the tokenize stage independently from the model forward (AC-012).
    pub fn tokenize(&self, text: &str) -> Result<Vec<u32>, EmbeddingError> {
        self.tokenizer
            .tokenize(text)
            .map_err(EmbeddingError::Tokenizer)
    }

    /// Embed an already-tokenized ID sequence: run the model forward and
    /// mean-pool the sequence dimension (masked by the attention mask) into the
    /// final embedding vector.
    /// Name of the executor actually resident, for A/B and for startup logs.
    ///
    /// Without this an operator cannot tell from the outside whether the ONNX
    /// export was picked up or silently skipped, which is the same class of
    /// silent fallback that served a whole campaign on the wrong taxonomy.
    pub fn engine(&self) -> &'static str {
        match &self.model {
            Backbone::Bert(_) => "candle/bert",
            Backbone::ModernBert(_) => "candle/modernbert",
            #[cfg(feature = "onnx")]
            Backbone::Onnx(b) => {
                if b.is_quantised() {
                    "onnxruntime/int8"
                } else {
                    "onnxruntime"
                }
            }
        }
    }

    pub fn embed_ids(&self, ids: Vec<u32>) -> Result<Vec<f32>, EmbeddingError> {
        let seq_len = ids.len();
        let device = self.model.device();

        let input_ids =
            Tensor::from_vec(ids, (1, seq_len), device).map_err(EmbeddingError::Candle)?;
        let attention_mask =
            Tensor::ones((1, seq_len), DType::U32, device).map_err(EmbeddingError::Candle)?;

        let sequence = self.model.forward(&input_ids, &attention_mask)?;
        pool_and_normalize(&sequence, &attention_mask)
    }

    /// Embed many texts in one call, length-bucketed.
    ///
    /// NOT on the per-request serving path, and deliberately so: measured at
    /// 0.24x naive and +6% at its length-sorted ceiling (docs/benchmarks/
    /// onnx-ab.md), batching a single-forward encoder pays padding for a
    /// throughput gain that is not there. An online coalescer would also have
    /// to HOLD a request waiting for same-length peers, adding latency to a
    /// routing decision that sits in front of generation.
    ///
    /// It is a real API because BULK callers -- eval harnesses, anchor
    /// prototyping, offline re-scoring -- have no latency budget and do get the
    /// +6%. Results come back in input order regardless of how they were
    /// bucketed; a batch API that permuted its output would be a trap.
    ///
    /// Falls back to one-at-a-time on the candle backbone, which has no batched
    /// forward: correctness first, and the caller's loop is no slower than
    /// their own would have been.
    pub fn embed_many(&self, texts: &[&str]) -> Result<Vec<Vec<f32>>, EmbeddingError> {
        #[cfg(feature = "onnx")]
        if let Backbone::Onnx(be) = &self.model {
            let mut enc: Vec<(usize, Vec<u32>, Vec<u32>)> = texts
                .iter()
                .enumerate()
                .map(|(i, t)| {
                    let (ids, mask) = self
                        .tokenizer
                        .tokenize_with_mask(t)
                        .map_err(EmbeddingError::Tokenizer)?;
                    Ok((i, ids, mask))
                })
                .collect::<Result<_, EmbeddingError>>()?;
            // Bucket by length so a short prompt does not pay for a long one.
            enc.sort_by_key(|(_, ids, _)| ids.len());
            let mut out = vec![Vec::new(); texts.len()];
            for chunk in enc.chunks(BATCH_WIDTH) {
                let rows: Vec<Vec<u32>> = chunk.iter().map(|(_, i, _)| i.clone()).collect();
                let (_, l, hidden, data) = be.forward_batch(&rows).map_err(EmbeddingError::Onnx)?;
                for (slot, (orig, ids, mask)) in chunk.iter().enumerate() {
                    // Pool only this row's real tokens: the batch was padded to
                    // `l`, and pooling the padding is the exact defect the
                    // single-item path was fixed for.
                    let base = slot * l * hidden;
                    let mut acc = vec![0f32; hidden];
                    let mut n = 0f32;
                    for (t, &m) in mask.iter().enumerate().take(ids.len()) {
                        if m == 0 {
                            continue;
                        }
                        n += 1.0;
                        for k in 0..hidden {
                            acc[k] += data[base + t * hidden + k];
                        }
                    }
                    let norm = (acc.iter().map(|x| x * x).sum::<f32>()).sqrt().max(1e-12);
                    out[*orig] = acc.iter().map(|x| x / n / (norm / n)).collect();
                }
            }
            return Ok(out);
        }
        texts.iter().map(|t| self.embed(t)).collect()
    }

    /// As [`embed_ids`], with an explicit attention mask.
    ///
    /// Exists because `embed_ids` cannot know which of its IDs are padding --
    /// an ID vector is just numbers. The text path has the mask and should pass
    /// it; this is the seam that lets it.
    pub fn embed_ids_masked(
        &self,
        ids: Vec<u32>,
        mask: &[u32],
    ) -> Result<Vec<f32>, EmbeddingError> {
        let seq_len = ids.len();
        if mask.len() != seq_len {
            return Err(EmbeddingError::MissingField("attention_mask length"));
        }
        let device = self.model.device();
        let input_ids =
            Tensor::from_vec(ids, (1, seq_len), device).map_err(EmbeddingError::Candle)?;
        let attention_mask = Tensor::from_vec(mask.to_vec(), (1, seq_len), device)
            .map_err(EmbeddingError::Candle)?;
        let sequence = self.model.forward(&input_ids, &attention_mask)?;
        pool_and_normalize(&sequence, &attention_mask)
    }

    /// The head's label set, when this ModelCar ships a usable head.
    pub fn labels(&self) -> Option<&[String]> {
        self.labels.as_ref().map(crate::head::LabelMap::labels)
    }

    /// The raw encoder output for one tokenized input: `[seq_len, hidden]`,
    /// flattened row-major.
    ///
    /// Exists to BISECT a parity gap, not to serve traffic. When Rust and
    /// PyTorch agree on token IDs but disagree on logits, the question is
    /// whether the encoder or the head diverged, and only the pre-head hidden
    /// states answer it. Without this the investigation is guesswork -- which is
    /// how a wrong hypothesis (`classifier_bias`) consumed a cycle.
    pub fn hidden_states(&self, ids: Vec<u32>) -> Result<(usize, Vec<f32>), EmbeddingError> {
        let seq_len = ids.len();
        let device = self.model.device();
        let input_ids =
            Tensor::from_vec(ids, (1, seq_len), device).map_err(EmbeddingError::Candle)?;
        let attention_mask =
            Tensor::ones((1, seq_len), DType::U32, device).map_err(EmbeddingError::Candle)?;
        let seq = self.model.forward(&input_ids, &attention_mask)?;
        let flat = seq
            .squeeze(0)
            .map_err(EmbeddingError::Candle)?
            .flatten_all()
            .map_err(EmbeddingError::Candle)?;
        let v = flat.to_vec1::<f32>().map_err(EmbeddingError::Candle)?;
        Ok((seq_len, v))
    }

    /// Embed AND classify in one forward.
    ///
    /// One forward, two outputs. Running the encoder again to get logits would
    /// double the cost of the single most expensive stage in the service -- the
    /// model forward is 99.4% of request latency (S-080).
    pub fn embed_and_classify(&self, ids: Vec<u32>) -> Result<EmbeddingWithLogits, EmbeddingError> {
        let seq_len = ids.len();
        let device = self.model.device();
        let input_ids =
            Tensor::from_vec(ids, (1, seq_len), device).map_err(EmbeddingError::Candle)?;
        let attention_mask =
            Tensor::ones((1, seq_len), DType::U32, device).map_err(EmbeddingError::Candle)?;

        let sequence = self.model.forward(&input_ids, &attention_mask)?;
        let embedding = pool_and_normalize(&sequence, &attention_mask)?;

        let logits = match self.head.as_ref() {
            Some(h) => Some(h.logits(&self.model, &input_ids, &attention_mask, &sequence)?),
            None => None,
        };
        Ok((embedding, logits))
    }

    /// Run one encoder forward for a batch of tokenized inputs. Right padding
    /// is masked in both attention and pooling; head outputs retain row order.
    /// Padding uses an existing valid token ID whose value is masked out.
    pub fn embed_and_classify_batch(
        &self,
        inputs: Vec<Vec<u32>>,
    ) -> Result<Vec<EmbeddingWithLogits>, EmbeddingError> {
        if inputs.is_empty() {
            return Ok(Vec::new());
        }
        if inputs.len() == 1 {
            return self
                .embed_and_classify(inputs.into_iter().next().unwrap())
                .map(|r| vec![r]);
        }
        // The ONNX backbone's serving `forward` is batch-1 (`[1, n]`): a
        // `(B, W)` tensor reaching it is flattened into ONE sequence of `B*W`
        // tokens. Its `forward_batch` is a measurement path with no serving
        // parity evidence, so keep ONNX serial here, as the trait promises for
        // backends without a batch implementation.
        #[cfg(feature = "onnx")]
        if matches!(self.model, Backbone::Onnx(_)) {
            return inputs
                .into_iter()
                .map(|ids| self.embed_and_classify(ids))
                .collect();
        }
        let batch = inputs.len();
        let width = inputs.iter().map(Vec::len).max().unwrap();
        if inputs.iter().any(Vec::is_empty) {
            return Err(EmbeddingError::MissingField("nonempty token sequence"));
        }
        let mut ids = Vec::with_capacity(batch * width);
        let mut masks = Vec::with_capacity(batch * width);
        for row in &inputs {
            ids.extend_from_slice(row);
            ids.extend(std::iter::repeat_n(row[0], width - row.len()));
            masks.extend(std::iter::repeat_n(1u32, row.len()));
            masks.extend(std::iter::repeat_n(0u32, width - row.len()));
        }
        let device = self.model.device();
        let ids = Tensor::from_vec(ids, (batch, width), device).map_err(EmbeddingError::Candle)?;
        let mask =
            Tensor::from_vec(masks, (batch, width), device).map_err(EmbeddingError::Candle)?;
        let sequence = self.model.forward(&ids, &mask)?;
        // Pool and normalize each row using the exact single-input routine.
        let mut output = Vec::with_capacity(batch);
        for i in 0..batch {
            let hidden = sequence.narrow(0, i, 1).map_err(EmbeddingError::Candle)?;
            let row_mask = mask.narrow(0, i, 1).map_err(EmbeddingError::Candle)?;
            let row_ids = ids.narrow(0, i, 1).map_err(EmbeddingError::Candle)?;
            let vector = pool_and_normalize(&hidden, &row_mask)?;
            let logits = match &self.head {
                Some(head) => Some(head.logits(&self.model, &row_ids, &row_mask, &hidden)?),
                None => None,
            };
            output.push((vector, logits));
        }
        Ok(output)
    }

    /// Embed `text`: tokenize, run the model forward, and mean-pool the
    /// sequence dimension (masked by the attention mask) into the final
    /// embedding vector.
    pub fn embed(&self, text: &str) -> Result<Vec<f32>, EmbeddingError> {
        // Use the tokenizer's OWN mask rather than assuming all-ones. On a
        // BatchLongest ModelCar the two are identical; on a Fixed-padding one
        // they are not, and the difference is a silently wrong embedding.
        let (ids, mask) = self
            .tokenizer
            .tokenize_with_mask(text)
            .map_err(EmbeddingError::Tokenizer)?;
        self.embed_ids_masked(ids, &mask)
    }
}

/// Rows per batched forward in [`Embedder::embed_many`].
///
/// 8 because the measured curve peaks at 2-4 and is still break-even at 8,
/// while larger batches lose to padding even after length-sorting (0.73x at 16).
#[cfg(feature = "onnx")]
const BATCH_WIDTH: usize = 8;

/// Masked mean-pool then L2-normalize, as `modules.json` declares.
///
/// Shared by `embed_ids` and `embed_and_classify` so the two cannot drift: an
/// embedding that differed between the head path and the anchor path would make
/// every A/B between them measure the pooling, not the head.
fn pool_and_normalize(
    sequence: &Tensor,
    attention_mask: &Tensor,
) -> Result<Vec<f32>, EmbeddingError> {
    let pooled = mean_pool(sequence, attention_mask).map_err(EmbeddingError::Candle)?;
    let flat = pooled.squeeze(0).map_err(EmbeddingError::Candle)?;
    let norm = flat.norm().map_err(EmbeddingError::Candle)?;
    let normalized = flat
        .broadcast_div(&norm.unsqueeze(0).map_err(EmbeddingError::Candle)?)
        .map_err(EmbeddingError::Candle)?;
    normalized.to_vec1::<f32>().map_err(EmbeddingError::Candle)
}

/// Masked mean-pool over the sequence dimension (dim 1), matching the
/// sentence-transformers `MeanPooling` operator: sum of non-pad token
/// embeddings divided by the number of non-pad tokens.
fn mean_pool(sequence: &Tensor, attention_mask: &Tensor) -> candle_core::Result<Tensor> {
    let mask = attention_mask.unsqueeze(2)?.to_dtype(DType::F32)?; // [1, seq_len, 1]
    let masked = sequence.broadcast_mul(&mask)?; // [1, seq_len, hidden]
    let sum = masked.sum(1)?; // [1, hidden]
    let denom = mask.sum(1)?; // [1, 1]
    sum.broadcast_div(&denom)
}

#[cfg(test)]
mod tests {
    use super::*;

    const GOLDEN_INPUT: &str = "this is a golden sensitivity input";

    /// Vela (llm-semantic-router/Vela-1.0-Encoder-307M*) is ModernBERT, not
    /// BERT. The Embedder hardcoded `bert::Config`/`bert::BertModel`, so a
    /// ModernBERT ModelCar could not load at all -- serde rejects the config
    /// before any weight is touched, because ModernBERT has no
    /// `type_vocab_size` and carries fields BERT's Config does not model.
    ///
    /// Detection is on `model_type`, the field the HF ecosystem already uses to
    /// pick an architecture, rather than on sniffing tensor names: a
    /// misidentified backbone would still load many shared tensors and then emit
    /// silently wrong embeddings, which is the failure mode this project can
    /// least afford (see the cosine-similarity normalisation incident).
    #[test]
    fn u070_modernbert_config_is_detected_and_accepted() {
        let vela = r#"{
          "model_type": "modernbert",
          "architectures": ["ModernBertForSequenceClassification"],
          "vocab_size": 256000, "hidden_size": 768, "num_hidden_layers": 22,
          "num_attention_heads": 12, "intermediate_size": 1152,
          "max_position_embeddings": 32768, "layer_norm_eps": 1e-5,
          "pad_token_id": 1, "global_attn_every_n_layers": 3,
          "global_rope_theta": 160000.0, "local_attention": 128,
          "local_rope_theta": 10000.0
        }"#;
        let parsed = Backbone::parse_config(vela).expect("ModernBERT config must parse");
        assert_eq!(parsed.kind(), BackboneKind::ModernBert);
        assert_eq!(parsed.hidden_size(), 768);
    }

    /// The existing BERT path must keep working unchanged -- detection must not
    /// regress every classifier already deployed.
    #[test]
    fn u071_bert_config_still_detected() {
        let bert = r#"{
          "model_type": "bert", "vocab_size": 30522, "hidden_size": 384,
          "num_hidden_layers": 6, "num_attention_heads": 12,
          "intermediate_size": 1536, "max_position_embeddings": 512,
          "type_vocab_size": 2, "layer_norm_eps": 1e-12,
          "hidden_act": "gelu", "hidden_dropout_prob": 0.1,
          "initializer_range": 0.02, "pad_token_id": 0,
          "classifier_dropout": null
        }"#;
        let parsed = Backbone::parse_config(bert).expect("BERT config must parse");
        assert_eq!(parsed.kind(), BackboneKind::Bert);
        assert_eq!(parsed.hidden_size(), 384);
    }

    /// A config with no `model_type` must be treated as BERT, not rejected:
    /// every ModelCar published before this change omits it.
    #[test]
    fn u072_missing_model_type_defaults_to_bert() {
        let legacy = r#"{
          "vocab_size": 30522, "hidden_size": 384,
          "num_hidden_layers": 6, "num_attention_heads": 12,
          "intermediate_size": 1536, "max_position_embeddings": 512,
          "type_vocab_size": 2, "layer_norm_eps": 1e-12,
          "hidden_act": "gelu", "hidden_dropout_prob": 0.1,
          "initializer_range": 0.02, "pad_token_id": 0,
          "classifier_dropout": null
        }"#;
        let parsed = Backbone::parse_config(legacy).expect("legacy config must parse");
        assert_eq!(parsed.kind(), BackboneKind::Bert);
    }

    /// An unknown architecture must FAIL rather than fall back to BERT. Falling
    /// back would load a wrong backbone and serve plausible-looking embeddings.
    #[test]
    fn u073_unknown_model_type_is_rejected() {
        let alien = r#"{"model_type": "t5", "hidden_size": 768}"#;
        assert!(
            Backbone::parse_config(alien).is_err(),
            "an unknown model_type must be rejected, never silently treated as BERT"
        );
    }

    /// YaRN is now HONOURED by the vendored ModernBERT, so a Vela checkpoint
    /// must load. Before vendoring this was refused; the refusal was correct
    /// then and would be wrong now.
    /// A `Fixed`-padding tokenizer must be REFUSED, not served.
    ///
    /// Stock `sentence-transformers/all-MiniLM-L6-v2` ships exactly this, so
    /// the hazard is one `hack/fetch-model` away rather than hypothetical.
    #[test]
    fn u120_fixed_padding_tokenizer_is_refused() {
        let strategy = crate::tokenizer::Tokenizer::padding_strategy(
            r#"{"padding":{"strategy":{"Fixed":128},"pad_id":0}}"#,
        );
        assert_eq!(strategy.as_deref(), Some("fixed"));
        assert!(
            strategy.as_deref() != Some("batchlongest"),
            "a Fixed strategy must not be mistaken for the one we can honour"
        );
    }

    /// `BatchLongest` is the configuration every production ModelCar uses and
    /// the only one the ID path can serve correctly. It must keep loading.
    #[test]
    fn u121_batchlongest_is_accepted() {
        assert_eq!(
            crate::tokenizer::Tokenizer::padding_strategy(
                r#"{"padding":{"strategy":"BatchLongest","pad_id":0}}"#
            )
            .as_deref(),
            Some("batchlongest")
        );
        // No padding block at all is also fine: nothing to honour.
        assert!(crate::tokenizer::Tokenizer::padding_strategy(r#"{}"#).is_none());
        assert!(crate::tokenizer::Tokenizer::padding_strategy(r#"{"padding":null}"#).is_none());
    }

    /// A mask of the wrong length must be rejected rather than silently
    /// broadcast or truncated -- a mask that does not line up with the IDs
    /// pools the wrong tokens.
    #[test]
    fn u122_mask_length_must_match_ids() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/onnx-mini");
        if !dir.join("model.safetensors").exists() {
            return;
        }
        let e = Embedder::load(
            dir.join("config.json"),
            dir.join("model.safetensors"),
            dir.join("tokenizer.json"),
            dir.join("1_Pooling/config.json"),
        )
        .expect("fixture");
        assert!(e.embed_ids_masked(vec![2, 5, 3], &[1, 1]).is_err());
        assert!(e.embed_ids_masked(vec![2, 5, 3], &[1, 1, 1]).is_ok());
    }

    #[test]
    fn u077b_yarn_checkpoints_now_load() {
        let vela = r#"{
          "model_type": "modernbert",
          "rope_scaling": {"rope_type": "yarn", "factor": 4.0,
                           "original_max_position_embeddings": 8192},
          "vocab_size": 256000, "hidden_size": 768, "num_hidden_layers": 22,
          "num_attention_heads": 12, "intermediate_size": 1152,
          "max_position_embeddings": 32768, "layer_norm_eps": 1e-5,
          "pad_token_id": 1, "global_attn_every_n_layers": 3,
          "global_rope_theta": 160000.0, "local_attention": 128,
          "local_rope_theta": 160000.0
        }"#;
        match Backbone::parse_config(vela) {
            Ok(c) => assert_eq!(c.kind(), BackboneKind::ModernBert),
            Err(e) => panic!("a YaRN checkpoint must load now that it is honoured: {e}"),
        }
    }

    /// A checkpoint we cannot serve faithfully must be REFUSED, not loaded.
    ///
    /// All twelve models in the Vela family declare `rope_scaling.rope_type:
    /// "yarn"`. The resident candle ignores it, so the encoder emits rotated
    /// embeddings -- measured hidden-state cosine 0.92-0.96 against the
    /// reference, and a top-1 logit of 11.4986 where the checkpoint says 9.9652.
    /// Magnitudes survive and argmax usually survives, so labels look right
    /// while every score and cached embedding is wrong.
    ///
    /// Load time is the only place this is visible. Once the service is
    /// answering, nothing downstream can tell without a parity check.
    #[test]
    fn u077_unimplemented_rope_scaling_is_refused() {
        // longrope is a real HuggingFace scaling type this build does not
        // implement. Loading one would emit rotated embeddings that preserve
        // magnitude and usually preserve argmax, so it is invisible without a
        // parity check. Load time is the only place it shows.
        let unimplemented = r#"{
          "model_type": "modernbert",
          "rope_scaling": {"rope_type": "longrope", "factor": 8.0,
                           "original_max_position_embeddings": 4096},
          "vocab_size": 256000, "hidden_size": 768, "num_hidden_layers": 22,
          "num_attention_heads": 12, "intermediate_size": 1152,
          "max_position_embeddings": 32768, "layer_norm_eps": 1e-5,
          "pad_token_id": 1, "global_attn_every_n_layers": 3,
          "global_rope_theta": 160000.0, "local_attention": 128,
          "local_rope_theta": 160000.0
        }"#;
        let msg = match Backbone::parse_config(unimplemented) {
            Err(e) => format!("{e}"),
            Ok(_) => panic!("an unimplemented scaling must be refused, not loaded"),
        };
        assert!(
            msg.contains("longrope"),
            "the error must name the scaling type: {msg}"
        );
        assert!(
            msg.contains("yarn"),
            "the error should say which scaling IS supported: {msg}"
        );
    }

    /// An unscaled ModernBERT must still load. `answerdotai/ModernBERT-base` has
    /// no rope_scaling and reproduces the reference to 5 decimal places, so
    /// refusing it would reject a checkpoint this build serves exactly.
    #[test]
    fn u078_modernbert_without_rope_scaling_still_loads() {
        let base = r#"{
          "model_type": "modernbert",
          "vocab_size": 50368, "hidden_size": 768, "num_hidden_layers": 22,
          "num_attention_heads": 12, "intermediate_size": 1152,
          "max_position_embeddings": 8192, "layer_norm_eps": 1e-5,
          "pad_token_id": 50283, "global_attn_every_n_layers": 3,
          "global_rope_theta": 160000.0, "local_attention": 128,
          "local_rope_theta": 10000.0
        }"#;
        match Backbone::parse_config(base) {
            Ok(c) => assert_eq!(c.kind(), BackboneKind::ModernBert),
            Err(e) => panic!("an unscaled ModernBERT must load: {e}"),
        }
    }

    /// An explicit null must be treated as absent, not as an unknown scaling.
    #[test]
    fn u079_null_rope_scaling_is_absent() {
        let base = r#"{
          "model_type": "modernbert", "rope_scaling": null,
          "vocab_size": 50368, "hidden_size": 768, "num_hidden_layers": 22,
          "num_attention_heads": 12, "intermediate_size": 1152,
          "max_position_embeddings": 8192, "layer_norm_eps": 1e-5,
          "pad_token_id": 50283, "global_attn_every_n_layers": 3,
          "global_rope_theta": 160000.0, "local_attention": 128,
          "local_rope_theta": 10000.0
        }"#;
        assert!(Backbone::parse_config(base).is_ok());
    }

    fn artifact(name: &str) -> std::path::PathBuf {
        std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("artifacts")
            .join("models")
            .join("sensitivity")
            .join(name)
    }

    fn fixture(name: &str) -> std::path::PathBuf {
        std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("tests")
            .join("fixtures")
            .join("modelcar")
            .join(name)
    }

    #[test]
    #[ignore]
    fn u062_real_candle_forward_matches_embedding_dimension() {
        // U-062 (AC-004): the resident model's real Candle forward must emit an
        // embedding of exactly the dimension declared by the ModelCar pooling
        // config (`word_embedding_dimension`). This requires the local model
        // weights (gitignored), so the test is #[ignore]d and run explicitly
        // with `-- --ignored` after `./hack/fetch-model`.
        let embedder = Embedder::load(
            artifact("config.json"),
            artifact("model.safetensors"),
            fixture("tokenizer.json"),
            artifact("1_Pooling/config.json"),
        )
        .expect("embedder must load from the fetched sensitivity model");
        let contract = EmbeddingContract::load(artifact("1_Pooling/config.json"))
            .expect("pooling config must load");
        let vec = embedder
            .embed(GOLDEN_INPUT)
            .expect("golden input must embed");
        assert_eq!(
            vec.len(),
            contract.dimension(),
            "real forward embedding length must match word_embedding_dimension"
        );
    }

    #[test]
    #[ignore]
    fn u061_pooling_output_matches_trusted_reference() {
        // U-061 (AC-004): the resident model's real pooling output must match the
        // trusted reference embedding fixture (`tests/fixtures/modelcar/golden-embedding.json`,
        // produced by `artifacts/u061_tight.sh`) within tight tolerance. This requires
        // the local model weights (gitignored), so the test is #[ignore]d and run
        // explicitly with `-- --ignored` after `./hack/fetch-model`.
        let embedder = Embedder::load(
            artifact("config.json"),
            artifact("model.safetensors"),
            fixture("tokenizer.json"),
            artifact("1_Pooling/config.json"),
        )
        .expect("embedder must load from the fetched sensitivity model");

        let raw = std::fs::read_to_string(fixture("golden-embedding.json"))
            .expect("golden embedding fixture must exist");
        let root: serde_json::Value =
            serde_json::from_str(&raw).expect("golden embedding fixture must be valid JSON");
        let input = root
            .get("input")
            .and_then(serde_json::Value::as_str)
            .expect("fixture input");
        let first16: Vec<f64> = root
            .get("first16")
            .and_then(serde_json::Value::as_array)
            .expect("fixture first16")
            .iter()
            .map(|v| v.as_f64().expect("first16 value"))
            .collect();
        assert_eq!(
            first16.len(),
            16,
            "reference fixture must have exactly 16 dims"
        );
        let l2_norm = root
            .get("l2_norm")
            .and_then(serde_json::Value::as_f64)
            .expect("fixture l2_norm");
        let dim = root
            .get("dim")
            .and_then(serde_json::Value::as_u64)
            .expect("fixture dim") as usize;

        let vec = embedder.embed(input).expect("fixture input must embed");
        assert_eq!(
            vec.len(),
            dim,
            "embedding dim must match the fixture's declared dim"
        );

        // First 16 dims each within 1e-4 of the trusted reference.
        for (i, (got, want)) in vec.iter().zip(first16.iter()).enumerate() {
            let diff = (f64::from(*got) - want).abs();
            assert!(
                diff <= 1e-4,
                "dim {i} diff {diff} exceeds 1e-4 (got {got}, want {want})"
            );
        }

        // Full-vector L2 norm within 1e-3 of the trusted reference.
        let norm: f64 = vec
            .iter()
            .map(|v| f64::from(*v) * f64::from(*v))
            .sum::<f64>()
            .sqrt();
        let norm_diff = (norm - l2_norm).abs();
        assert!(
            norm_diff <= 1e-3,
            "l2 norm diff {norm_diff} exceeds 1e-3 (got {norm}, want {l2_norm})"
        );
    }

    fn synthetic_prototypes() -> Vec<crate::ranker::Prototype> {
        let raw = std::fs::read_to_string(fixture("synthetic-prototypes.json"))
            .expect("synthetic prototype fixture must exist");
        let root: serde_json::Value =
            serde_json::from_str(&raw).expect("synthetic prototype fixture must be valid JSON");
        assert_eq!(
            root.get("label").and_then(serde_json::Value::as_str),
            Some("synthetic_for_mechanics_only")
        );
        root.get("prototypes")
            .and_then(serde_json::Value::as_array)
            .expect("prototypes array")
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
                crate::ranker::Prototype::new(id, vector)
            })
            .collect()
    }

    #[test]
    #[ignore]
    fn u067_golden_fixture_ranking_matches_reference() {
        // U-067 (AC-004): the resident model's real forward, embedded with the
        // same golden input used by the golden embedding fixture, must cosine-rank
        // the synthetic prototypes in EXACTLY the reference order, and each score
        // must be within 1e-4 of the reference fixture
        // (`tests/fixtures/modelcar/golden-ranking.json`, produced by the pinned
        // sentence-transformers stack). Requires the local model weights
        // (gitignored), so the test is #[ignore]d and run explicitly with
        // `-- --ignored` after `./hack/fetch-model`.
        let embedder = Embedder::load(
            artifact("config.json"),
            artifact("model.safetensors"),
            fixture("tokenizer.json"),
            artifact("1_Pooling/config.json"),
        )
        .expect("embedder must load from the fetched sensitivity model");

        let raw = std::fs::read_to_string(fixture("golden-ranking.json"))
            .expect("golden ranking fixture must exist");
        let root: serde_json::Value =
            serde_json::from_str(&raw).expect("golden ranking fixture must be valid JSON");
        assert_eq!(
            root.get("input").and_then(serde_json::Value::as_str),
            Some(GOLDEN_INPUT),
            "fixture input must be the golden input"
        );
        let want: Vec<(String, f64)> = root
            .get("ranking")
            .and_then(serde_json::Value::as_array)
            .expect("ranking array")
            .iter()
            .map(|obj| {
                let id = obj
                    .get("id")
                    .and_then(serde_json::Value::as_str)
                    .expect("ranking id")
                    .to_string();
                let score = obj
                    .get("score")
                    .and_then(serde_json::Value::as_f64)
                    .expect("ranking score");
                (id, score)
            })
            .collect();
        assert_eq!(want.len(), 4, "fixture must rank 4 prototypes");

        let vec = embedder
            .embed(GOLDEN_INPUT)
            .expect("golden input must embed");
        let prototypes = synthetic_prototypes();
        let got = crate::ranker::cosine_rank(&vec, &prototypes);

        // Exact order must match the reference ranking.
        let got_ids: Vec<&str> = got.iter().map(|(id, _)| id.as_str()).collect();
        let want_ids: Vec<&str> = want.iter().map(|(id, _)| id.as_str()).collect();
        assert_eq!(
            got_ids, want_ids,
            "ranking order must match the golden fixture exactly"
        );

        // Each score within 1e-4 of the reference.
        for (i, ((gid, gscore), (wid, wscore))) in got.iter().zip(want.iter()).enumerate() {
            assert_eq!(gid, wid, "rank {i} id mismatch");
            let diff = (gscore - wscore).abs();
            assert!(
                diff <= 1e-4,
                "rank {i} ({gid}) score diff {diff} exceeds 1e-4 (got {gscore}, want {wscore})"
            );
        }
    }

    #[test]
    #[ignore]
    fn u063_embedding_normalization_matches_classifier_definition() {
        // U-063 (AC-004): the resident model's `modules.json` (pinned HF rev
        // 43f21d2...) declares a `sentence_transformers.models.Normalize` module
        // at idx 2, so the classifier definition is L2-NORMALIZED embeddings.
        // `embed()` must therefore emit an embedding whose L2 norm is ~1.0, NOT
        // the raw masked-mean-pooled vector (which has norm ~5.76). Requires the
        // local weights (gitignored), so the test is #[ignore]d and run
        // explicitly with `-- --ignored` after `./hack/fetch-model`.
        let embedder = Embedder::load(
            artifact("config.json"),
            artifact("model.safetensors"),
            fixture("tokenizer.json"),
            artifact("1_Pooling/config.json"),
        )
        .expect("embedder must load from the fetched sensitivity model");

        let vec = embedder
            .embed(GOLDEN_INPUT)
            .expect("golden input must embed");
        let norm: f64 = vec
            .iter()
            .map(|v| f64::from(*v) * f64::from(*v))
            .sum::<f64>()
            .sqrt();
        assert!(
            (norm - 1.0).abs() <= 1e-3,
            "embed() must emit an L2-normalized embedding per the classifier's Normalize \
             module (got norm {norm}, want ~1.0)"
        );
    }
}
