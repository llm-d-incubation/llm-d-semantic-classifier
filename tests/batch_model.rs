//! Real small Candle checkpoints exercise attention masking, pooling and heads
//! in the default test suite, without downloading production weights.
use candle_core::{DType, Device};
use candle_nn::{VarBuilder, VarMap};
use llm_d_sc::embedding::{BackboneConfig, Embedder};
use llm_d_sc::head::{LabelMap, SequenceHead};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};

struct ModelDir(PathBuf);
impl Drop for ModelDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}
fn tiny_model(modern: bool, head: bool, mean: bool) -> ModelDir {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let dir = ModelDir(std::env::temp_dir().join(format!(
        "llm-d-sc-batch-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    )));
    std::fs::create_dir_all(&dir.0).unwrap();
    let mut config = serde_json::json!({
        "model_type": if modern { "modernbert" } else { "bert" },
        "vocab_size": 30522, "hidden_size": 16, "num_hidden_layers": 2,
        "num_attention_heads": 2, "intermediate_size": 32,
        "max_position_embeddings": 512, "layer_norm_eps": 1e-5,
        "pad_token_id": 0, "global_attn_every_n_layers": 2,
        "global_rope_theta": 10000.0, "local_attention": 8,
        "local_rope_theta": 10000.0, "type_vocab_size": 2,
        "hidden_act": "gelu", "hidden_dropout_prob": 0.0,
        "initializer_range": 0.02, "classifier_dropout": null,
        "classifier_pooling": if mean { "mean" } else { "cls" }
    });
    if head {
        config["id2label"] =
            serde_json::json!({"0":"SIMPLE", "1":"MEDIUM", "2":"COMPLEX", "3":"REASONING"});
    }
    let raw = config.to_string();
    let parsed = llm_d_sc::embedding::Backbone::parse_config(&raw).unwrap();
    let vars = VarMap::new();
    let vb = VarBuilder::from_varmap(&vars, DType::F32, &Device::Cpu);
    match &parsed {
        BackboneConfig::Bert(c) => {
            candle_transformers::models::bert::BertModel::load(vb.clone(), c).unwrap();
        }
        BackboneConfig::ModernBert(c) => {
            llm_d_sc::modernbert::ModernBert::load(vb.clone(), c).unwrap();
        }
    }
    if head {
        SequenceHead::load(
            &vb,
            &parsed,
            &LabelMap::from_config(&raw).unwrap(),
            mean,
            true,
        )
        .unwrap()
        .expect("head must load");
    }
    vars.save(dir.0.join("model.safetensors")).unwrap();
    std::fs::write(dir.0.join("config.json"), raw).unwrap();
    dir
}
fn load(dir: &ModelDir) -> Embedder {
    Embedder::load(
        dir.0.join("config.json"),
        dir.0.join("model.safetensors"),
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/modelcar/tokenizer.json"),
        dir.0.join("pooling.json"),
    )
    .unwrap()
}
fn assert_close(a: &[f32], b: &[f32]) {
    assert_eq!(a.len(), b.len());
    let max = a
        .iter()
        .zip(b)
        .map(|(a, b)| (a - b).abs())
        .fold(0f32, f32::max);
    assert!(max <= 2e-3, "max component error {max}");
}
/// U-061/U-063/U-064/I-025: changing neighbours or padding does not change
/// one input's embedding or logits. Both global/local attention and head
/// pooling modes are exercised with actual Candle forwards.
#[test]
fn u061_padded_batches_match_individual_forwards_for_both_backbones_and_heads() {
    for (modern, head, mean) in [
        (false, false, false),
        (false, true, false),
        (true, false, false),
        (true, true, false),
        (true, true, true),
    ] {
        let dir = tiny_model(modern, head, mean);
        let embedder = load(&dir);
        assert_eq!(embedder.labels().is_some(), head);
        let tokens: Vec<_> = ["hi", "this is a golden sensitivity input", "a much longer input with several repeated words and enough tokens to exercise local attention windows"].iter().map(|s| embedder.tokenize(s).unwrap()).collect();
        let singles: Vec<_> = tokens
            .iter()
            .map(|t| embedder.embed_and_classify(t.clone()).unwrap())
            .collect();
        let batched = embedder.embed_and_classify_batch(tokens.clone()).unwrap();
        assert_eq!(batched.len(), singles.len());
        for ((a, la), (b, lb)) in singles.iter().zip(&batched) {
            assert_close(a, b);
            let cosine: f32 = a.iter().zip(b).map(|(a, b)| a * b).sum();
            assert!(cosine >= 0.9999, "cosine {cosine}");
            match (la, lb) {
                (Some(a), Some(b)) => assert_close(a, b),
                (None, None) => {}
                _ => panic!("head presence changed"),
            }
        }
        assert!(embedder
            .embed_and_classify_batch(vec![])
            .unwrap()
            .is_empty());
        let singleton = embedder
            .embed_and_classify_batch(vec![tokens[0].clone()])
            .unwrap();
        assert_eq!(singleton, vec![singles[0].clone()]);
        assert!(embedder
            .embed_and_classify_batch(vec![vec![], tokens[0].clone()])
            .is_err());
        // Exercise the production runtime adapter too: several inputs must
        // count as one real encoder call, not a serial loop with a batch API.
        use llm_d_sc::classify::{CandleClassifier, ClassificationInput, ClassifierRuntime};
        let classifier = CandleClassifier::with_taxonomy(
            embedder,
            llm_d_sc::taxonomy::ClassifierDefinition::built_in("complexity")
                .unwrap()
                .unwrap(),
            llm_d_sc::metrics::Metrics::new(),
        )
        .unwrap();
        let inputs: Vec<_> = ["hi", "this is a golden sensitivity input"]
            .iter()
            .map(|text| ClassificationInput {
                text: text.to_string(),
                requested_signals: vec![],
                session_metadata: Default::default(),
                context_completeness: Default::default(),
            })
            .collect();
        let outputs = classifier.embed_batch(&inputs);
        assert_eq!(outputs.len(), inputs.len());
        assert!(outputs.iter().all(Result::is_ok));
        assert_eq!(classifier.forward_call_counter().load(Ordering::SeqCst), 1);
        assert_eq!(
            classifier.tokenizer_call_counter().load(Ordering::SeqCst),
            2
        );
        for (input, output) in inputs.iter().zip(outputs) {
            let batched = classifier.rank(&output.unwrap(), input).unwrap();
            let single = classifier.classify(input.clone()).unwrap();
            assert_eq!(batched.classifier_id, single.classifier_id);
            assert_eq!(batched.ranked.len(), single.ranked.len());
            for (a, b) in batched.ranked.iter().zip(&single.ranked) {
                assert_eq!(a.id, b.id);
                assert!((a.score - b.score).abs() <= 2e-3);
            }
        }
    }
}

/// I-025: production complexity checkpoint, including the committed Python
/// reference. Requires ./hack/fetch-model --classifier complexity.
#[test]
#[ignore]
fn i025_production_complexity_batch_matches_python_reference() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let dir = root.join("artifacts/models/complexity");
    let embedder = Embedder::load(
        dir.join("config.json"),
        dir.join("model.safetensors"),
        dir.join("tokenizer.json"),
        dir.join("1_Pooling/config.json"),
    )
    .unwrap();
    let fixture: serde_json::Value = serde_json::from_slice(
        &std::fs::read(root.join("tests/fixtures/python-reference-embeddings.json")).unwrap(),
    )
    .unwrap();
    let texts = fixture["texts"].as_array().unwrap();
    let tokens = texts
        .iter()
        .map(|v| embedder.tokenize(v.as_str().unwrap()).unwrap())
        .collect();
    let batched = embedder.embed_and_classify_batch(tokens).unwrap();
    assert_eq!(batched.len(), texts.len());
    for (i, (got, _)) in batched.iter().enumerate() {
        let raw: Vec<f32> = fixture["embeddings"]["complexity"][i]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_f64().unwrap() as f32)
            .collect();
        let norm = raw
            .iter()
            .map(|v| f64::from(*v).powi(2))
            .sum::<f64>()
            .sqrt();
        let want: Vec<_> = raw.iter().map(|v| (f64::from(*v) / norm) as f32).collect();
        assert_close(got, &want);
        let cosine: f32 = got.iter().zip(&want).map(|(a, b)| a * b).sum();
        assert!(cosine >= 0.9999, "production/reference cosine {cosine}");
        let (single, _) = embedder
            .embed_and_classify(embedder.tokenize(texts[i].as_str().unwrap()).unwrap())
            .unwrap();
        assert_close(got, &single);
    }
}
