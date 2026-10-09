//! Does the session pool duplicate the weights?
//!
//! The research's "memory offload" item targets models larger than device
//! memory, which an 87 MB encoder is not. But there IS a real memory question
//! here that the pool created: N sessions over one graph could mean N copies of
//! the weights, and at 16 workers that is the difference between 90 MB and
//! 1.4 GB per replica. Measured rather than assumed.
use std::path::Path;

#[cfg(target_os = "macos")]
fn rss_mb() -> f64 {
    let out = std::process::Command::new("ps")
        .args(["-o", "rss=", "-p", &std::process::id().to_string()])
        .output()
        .expect("ps");
    String::from_utf8_lossy(&out.stdout)
        .trim()
        .parse::<f64>()
        .unwrap_or(0.0)
        / 1024.0
}
#[cfg(not(target_os = "macos"))]
fn rss_mb() -> f64 {
    std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|s| {
            s.lines()
                .find(|l| l.starts_with("VmRSS:"))
                .and_then(|l| l.split_whitespace().nth(1)?.parse::<f64>().ok())
        })
        .unwrap_or(0.0)
        / 1024.0
}

fn main() {
    let dir = std::env::args()
        .nth(1)
        .expect("usage: onnx_mem <model-dir>");
    let p = Path::new(&dir).join("onnx");
    let model = [p.join("model_int8.onnx"), p.join("model.onnx")]
        .into_iter()
        .find(|p| p.exists())
        .expect("no onnx export");
    let on_disk = std::fs::metadata(&model).map(|m| m.len()).unwrap_or(0) as f64 / 1e6
        + std::fs::metadata(p.join("model.onnx.data"))
            .map(|m| m.len())
            .unwrap_or(0) as f64
            / 1e6;
    println!("graph on disk: {on_disk:.0} MB");
    println!(
        "{:>5} {:>12} {:>14} {:>16}",
        "pool", "RSS MB", "delta MB", "MB per session"
    );

    let base = rss_mb();
    let mut prev = base;
    let mut held = Vec::new();
    for &n in &[1usize, 2, 4, 8, 16] {
        while held.len() < n {
            held.push(
                llm_d_sc::onnx::OnnxBackbone::load_tuned(
                    &model,
                    1,
                    1,
                    llm_d_sc::onnx::Tuning::default(),
                )
                .expect("session"),
            );
        }
        // Touch each so lazily-mapped pages are actually resident.
        for b in &held {
            let _ = b.forward(&[2, 5, 6, 3], &[1, 1, 1, 1]).expect("forward");
        }
        let now = rss_mb();
        println!(
            "{n:>5} {now:>12.0} {:>14.0} {:>16.1}",
            now - base,
            (now - base) / n as f64
        );
        prev = now;
    }
    let _ = prev;
}
