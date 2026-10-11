//! `llm-d-sc-load`: concurrent open-ish-loop driver against a REMOTE llm-d-sc.
//!
//! `gateway-probe` is sequential, which measures latency but never saturation --
//! and saturation is the whole question when comparing executors, because an
//! unsaturated arm measures the driver.
//!
//! Deliberately mirrors the v0.2 campaign's shape (`llm-d-sc-v0.2-benchmarking`):
//! driver in its own Pod on a DIFFERENT node from the target, distinct text per
//! request so the result cache cannot serve it, a warmup that is discarded, and
//! throughput reported alongside latency percentiles.
//!
//! It reports what the CLIENT saw. The authoritative classifications/sec comes
//! from the server's own counters sampled as a RATE -- a delta over an assumed
//! window overstated throughput by up to 3.6x earlier in this project, so the
//! harness reads `served=` from the server rather than trusting this number.
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use llm_d_sc::grpc::classify::{ClassifyClient, ClassifyRequest};

fn arg(name: &str, default: &str) -> String {
    let a: Vec<String> = std::env::args().collect();
    a.iter()
        .position(|x| x == name)
        .and_then(|i| a.get(i + 1).cloned())
        .unwrap_or_else(|| default.to_string())
}

fn main() {
    let target = arg("--target", "127.0.0.1:50051");
    let conc: usize = arg("--concurrency", "64").parse().expect("--concurrency");
    let dur: u64 = arg("--duration-secs", "30")
        .parse()
        .expect("--duration-secs");
    let warmup: u64 = arg("--warmup-secs", "5").parse().expect("--warmup-secs");
    let label = arg("--label", "arm");

    let done = Arc::new(AtomicUsize::new(0));
    let errs = Arc::new(AtomicUsize::new(0));
    let nanos = Arc::new(AtomicU64::new(0));
    let measuring = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let lat: Arc<std::sync::Mutex<Vec<f64>>> = Arc::new(std::sync::Mutex::new(Vec::new()));

    let mut handles = Vec::with_capacity(conc);
    for w in 0..conc {
        let (done, errs, nanos, measuring, stop, lat) = (
            done.clone(),
            errs.clone(),
            nanos.clone(),
            measuring.clone(),
            stop.clone(),
            lat.clone(),
        );
        let target = target.clone();
        let label = label.clone();
        handles.push(std::thread::spawn(move || {
            // One connection per worker: a shared multiplexed channel would
            // serialise at the HTTP/2 layer and measure the client, which is
            // the exact defect that made replicas look like they did not scale.
            let mut client = match ClassifyClient::connect(&target) {
                Ok(c) => c,
                Err(e) => {
                    eprintln!("sc-load: worker {w} cannot reach {target}: {e}");
                    return;
                }
            };
            let mut local: Vec<f64> = Vec::new();
            let mut i: u64 = 0;
            while !stop.load(Ordering::Relaxed) {
                i += 1;
                // Distinct per worker AND per iteration, so the exact-match
                // cache never serves a measured request.
                let text = format!(
                    "w{w}-i{i} classify this prompt about deployment topology and \
                     capacity planning for request {i}"
                );
                let req = ClassifyRequest {
                    request_id: format!("{label}-{w}-{i}"),
                    session_id: format!("s{w}"),
                    context: text,
                    signals: Vec::new(),
                    context_completeness: Default::default(),
                };
                let t0 = Instant::now();
                let r = client.classify(req);
                let ms = t0.elapsed().as_secs_f64() * 1000.0;
                if !measuring.load(Ordering::Relaxed) {
                    continue;
                }
                match r {
                    Ok(_) => {
                        done.fetch_add(1, Ordering::Relaxed);
                        nanos.fetch_add(t0.elapsed().as_nanos() as u64, Ordering::Relaxed);
                        local.push(ms);
                    }
                    Err(_) => {
                        errs.fetch_add(1, Ordering::Relaxed);
                    }
                }
            }
            if let Ok(mut g) = lat.lock() {
                g.extend(local);
            }
        }));
    }

    std::thread::sleep(Duration::from_secs(warmup));
    measuring.store(true, Ordering::Relaxed);
    let t0 = Instant::now();
    std::thread::sleep(Duration::from_secs(dur));
    let wall = t0.elapsed().as_secs_f64();
    stop.store(true, Ordering::Relaxed);
    for h in handles {
        let _ = h.join();
    }

    let n = done.load(Ordering::Relaxed);
    let e = errs.load(Ordering::Relaxed);
    let mut v = lat.lock().map(|g| g.clone()).unwrap_or_default();
    v.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let q = |p: f64| {
        if v.is_empty() {
            f64::NAN
        } else {
            v[((v.len() - 1) as f64 * p) as usize]
        }
    };
    println!(
        "{}",
        serde_json::json!({
            "label": label, "target": target, "concurrency": conc,
            "duration_secs": wall, "completed": n, "errors": e,
            "client_throughput_per_sec": n as f64 / wall,
            "p50_ms": q(0.50), "p90_ms": q(0.90), "p99_ms": q(0.99),
            "mean_ms": if n > 0 { nanos.load(Ordering::Relaxed) as f64 / n as f64 / 1e6 } else { f64::NAN },
        })
    );
}
