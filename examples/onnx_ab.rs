//! A/B the candle and ONNX backends on ONE ModelCar, in ONE process.
//!
//! Parity is checked BEFORE timing and the run aborts if it fails, because a
//! faster engine that computes a different function is not a faster engine. Both
//! sides go through `Embedder::embed_ids`, so tokenisation, pooling,
//! normalisation and error handling are shared and only the forward differs.
use std::path::Path;
use std::time::Instant;

fn load(dir: &Path, onnx: bool) -> llm_d_sc::embedding::Embedder {
    if onnx {
        std::env::remove_var("LLM_D_SC_DISABLE_ONNX");
    } else {
        std::env::set_var("LLM_D_SC_DISABLE_ONNX", "1");
    }
    llm_d_sc::embedding::Embedder::load(
        dir.join("config.json"),
        dir.join("model.safetensors"),
        dir.join("tokenizer.json"),
        dir.join("1_Pooling/config.json"),
    )
    .expect("embedder")
}

fn pct(v: &mut [f64], q: f64) -> f64 {
    v.sort_by(|a, b| a.partial_cmp(b).unwrap());
    v[(((v.len() - 1) as f64) * q) as usize]
}

fn main() {
    let mut a = std::env::args().skip(1);
    let dir = a
        .next()
        .expect("usage: onnx_ab <model-dir> <texts.json> [iters]");
    let texts_path = a.next().expect("texts.json");
    let iters: usize = a.next().unwrap_or_else(|| "10".into()).parse().unwrap();
    let dir = Path::new(&dir);

    let texts: Vec<String> =
        serde_json::from_str(&std::fs::read_to_string(&texts_path).unwrap()).unwrap();
    let tok = llm_d_sc::tokenizer::Tokenizer::load(dir.join("tokenizer.json")).unwrap();
    let ids: Vec<Vec<u32>> = texts.iter().map(|t| tok.tokenize(t).unwrap()).collect();
    let lens: Vec<usize> = ids.iter().map(|i| i.len()).collect();
    println!(
        "corpus: {} texts, {}-{} tokens (median {})",
        ids.len(),
        lens.iter().min().unwrap(),
        lens.iter().max().unwrap(),
        {
            let mut l = lens.clone();
            l.sort_unstable();
            l[l.len() / 2]
        }
    );

    let candle = load(dir, false);
    let onnx = load(dir, true);
    println!("engine A: {}", candle.engine());
    println!("engine B: {}\n", onnx.engine());
    assert_ne!(
        candle.engine(),
        onnx.engine(),
        "both loads picked the same engine"
    );

    // ---- parity gate -----------------------------------------------------
    let mut worst = 0f32;
    for i in &ids {
        let a = candle.embed_ids(i.clone()).unwrap();
        let b = onnx.embed_ids(i.clone()).unwrap();
        assert_eq!(a.len(), b.len(), "dimension mismatch");
        let d = a
            .iter()
            .zip(&b)
            .map(|(x, y)| (x - y).abs())
            .fold(0f32, f32::max);
        worst = worst.max(d);
    }
    println!("PARITY  max |delta| over {} texts = {worst:.3e}", ids.len());
    assert!(
        worst < 1e-3,
        "engines disagree by {worst:.3e}; a timing comparison would be meaningless"
    );
    println!("PARITY  OK (< 1e-3)\n");

    // ---- timing ----------------------------------------------------------
    for (name, e) in [("candle", &candle), ("onnx  ", &onnx)] {
        for i in &ids {
            let _ = e.embed_ids(i.clone()).unwrap(); // warm
        }
        let mut per = Vec::with_capacity(iters * ids.len());
        let t0 = Instant::now();
        for _ in 0..iters {
            for i in &ids {
                let s = Instant::now();
                let _ = e.embed_ids(i.clone()).unwrap();
                per.push(s.elapsed().as_secs_f64() * 1000.0);
            }
        }
        let wall = t0.elapsed().as_secs_f64();
        let n = per.len();
        let mean = per.iter().sum::<f64>() / n as f64;
        println!(
            "{name}  n={n}  {:.1}/s  p50={:.2}ms p90={:.2}ms p99={:.2}ms mean={:.2}ms",
            n as f64 / wall,
            pct(&mut per, 0.50),
            pct(&mut per, 0.90),
            pct(&mut per, 0.99),
            mean
        );
    }

    // ---- concurrency ------------------------------------------------------
    // The decisive test for the ONNX path. ORT's `Run` is not thread safe, so a
    // naive single-session backend would serialise here and the single-stream
    // win would evaporate exactly when the service is busy -- the one condition
    // under which throughput matters.
    let threads: usize = std::env::var("AB_THREADS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(4);
    println!("\nconcurrent, {threads} threads:");
    for (name, e) in [("candle", &candle), ("onnx  ", &onnx)] {
        let t0 = Instant::now();
        let done = std::sync::atomic::AtomicUsize::new(0);
        std::thread::scope(|sc| {
            for _ in 0..threads {
                sc.spawn(|| {
                    for _ in 0..iters {
                        for i in &ids {
                            let _ = e.embed_ids(i.clone()).unwrap();
                            done.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        }
                    }
                });
            }
        });
        let wall = t0.elapsed().as_secs_f64();
        let n = done.load(std::sync::atomic::Ordering::Relaxed);
        println!("{name}  n={n}  {:.1}/s aggregate", n as f64 / wall);
    }
}
