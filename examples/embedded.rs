//! I-104: the import set an EMBEDDING consumer uses, built with
//! `--no-default-features` (no gRPC/HTTP server stack, no protobuf codegen).
//!
//! Mirrors the `use llm_d_sc::...` set of the Praxis `semantic_classifier`
//! filter (praxis-proxy/ai#2583). If a change makes any of these items depend
//! on the `server` feature again, `tests/embedded_build.sh` fails here.
//!
//! Run against a real ModelCar:
//!   cargo run --no-default-features --example embedded -- <model_dir> <definition.json>

use std::path::Path;

use llm_d_sc::classify::{
    CandleClassifier, ClassificationInput, ClassificationResult, ClassifierRuntime, ClassifyError,
    ClassifyStatus, ContextCompleteness, Embedding, RankedSignal, RankingMode, RuntimeMetadata,
    ServiceCore,
};
use llm_d_sc::metrics::{LatencyStage, Metrics};
use llm_d_sc::taxonomy::ClassifierDefinition;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args().skip(1);
    let (Some(model_dir), Some(definition)) = (args.next(), args.next()) else {
        eprintln!("usage: embedded <model_dir> <definition.json>");
        return Ok(());
    };
    let model_dir = Path::new(&model_dir);

    let files = llm_d_sc::runtime::modelcar_required_files(model_dir);
    let digest = llm_d_sc::runtime::modelcar_digest(model_dir, files)?;
    let definition = ClassifierDefinition::load(definition)?;
    let classifier = CandleClassifier::from_modelcar_with(model_dir, definition)?;

    let meta: RuntimeMetadata = classifier.metadata();
    assert_eq!(meta.ranking_mode, RankingMode::AnchorCosine);

    let metrics = Metrics::new();
    let core = ServiceCore::with_metrics(classifier, metrics.clone());
    let input = ClassificationInput {
        text: "summarise this paragraph".into(),
        requested_signals: Vec::new(),
        session_metadata: Default::default(),
        context_completeness: ContextCompleteness::Full,
    };
    let result: Result<ClassificationResult, ClassifyError> = core.classify(input);
    let result = result?;
    let top: Option<&RankedSignal> = result.ranked.first();
    let _ok = result.status == ClassifyStatus::Ok;
    let _unused: Option<Embedding> = None;
    println!(
        "digest {digest} top {:?} forward p50 {:?}",
        top.map(|s| &s.id),
        metrics.stage_percentiles(LatencyStage::Forward).p50
    );
    Ok(())
}
