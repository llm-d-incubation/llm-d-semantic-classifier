//! Does micro-batching pay for an encoder classifier?
//!
//! The research reports recommend a batching scheduler for "+20-30% throughput",
//! citing vLLM's continuous batching -- which interleaves DECODE steps and has no
//! analogue here. This measures the actual ceiling on our graph, and also the
//! cost nobody quotes: right-padding to the longest row in the batch means short
//! prompts pay for long ones.
use std::path::Path;
use std::time::Instant;

fn main() {
    let mut a = std::env::args().skip(1);
    let dir = a
        .next()
        .expect("usage: onnx_batch <model-dir> <texts.json>");
    let texts_path = a.next().expect("texts.json");
    let iters: usize = a.next().unwrap_or_else(|| "8".into()).parse().unwrap();
    let dir = Path::new(&dir);

    let texts: Vec<String> =
        serde_json::from_str(&std::fs::read_to_string(&texts_path).unwrap()).unwrap();
    let tok = llm_d_sc::tokenizer::Tokenizer::load(dir.join("tokenizer.json")).unwrap();
    let mut ids: Vec<Vec<u32>> = texts.iter().map(|t| tok.tokenize(t).unwrap()).collect();
    // Length-bucketing is the obvious mitigation for padding waste and is what any
    // real micro-batcher would do, so measuring without it would be a straw man.
    if std::env::var("BATCH_SORT").is_ok() {
        ids.sort_by_key(|v| v.len());
        println!("(length-sorted batching)");
    }

    let be = llm_d_sc::onnx::OnnxBackbone::load_tuned(
        &dir.join("onnx").join("model.onnx"),
        1,
        1,
        llm_d_sc::onnx::Tuning::default(),
    )
    .expect("onnx");

    println!(
        "{:>5} {:>12} {:>10} {:>9} {:>12}",
        "batch", "rows/s", "vs b=1", "pad waste", "ms/batch"
    );
    let mut base = 0f64;
    for &b in &[1usize, 2, 4, 8, 16, 32] {
        let chunks: Vec<&[Vec<u32>]> = ids.chunks(b).collect();
        // Padding waste: tokens the model computes that carry no information.
        let (real, padded): (usize, usize) = chunks.iter().fold((0, 0), |(r, p), c| {
            let l = c.iter().map(|x| x.len()).max().unwrap_or(0);
            (
                r + c.iter().map(|x| x.len()).sum::<usize>(),
                p + l * c.len(),
            )
        });
        for c in &chunks {
            let _ = be.forward_batch(c).unwrap();
        }
        let t0 = Instant::now();
        let mut rows = 0usize;
        for _ in 0..iters {
            for c in &chunks {
                let _ = be.forward_batch(c).unwrap();
                rows += c.len();
            }
        }
        let wall = t0.elapsed().as_secs_f64();
        let rps = rows as f64 / wall;
        if b == 1 {
            base = rps;
        }
        println!(
            "{b:>5} {rps:>12.1} {:>9.2}x {:>8.0}% {:>11.2}",
            rps / base,
            100.0 * (1.0 - real as f64 / padded as f64),
            wall / (iters * chunks.len()) as f64 * 1000.0
        );
    }
}
