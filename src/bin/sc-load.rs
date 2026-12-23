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

/// Minimal HTTP/1.1 POST over a kept-alive TCP connection.
///
/// Used for the gateway arms: Praxis speaks HTTP, and the same driver must
/// produce the arrival process for both transports or the gRPC and gateway
/// numbers are not comparable. Deliberately not a full client -- it issues one
/// request at a time on its own connection, which is what a load generator
/// worker does anyway.
struct HttpConn {
    stream: std::net::TcpStream,
    host: String,
    path: String,
}

impl HttpConn {
    fn connect(target: &str, path: &str) -> std::io::Result<Self> {
        let stream = std::net::TcpStream::connect(target)?;
        stream.set_nodelay(true)?;
        Ok(Self {
            stream,
            host: target.to_string(),
            path: path.to_string(),
        })
    }

    /// Returns (status, tier) where tier is the X-Tier header the endpoint
    /// simulators set. Without it the semantic-vs-static delta conflates two
    /// different things: the cost of CLASSIFYING, and the cost of having been
    /// routed to a slower tier. Counting the split separates them.
    fn post(&mut self, body: &str) -> std::io::Result<(u16, u8)> {
        use std::io::{Read, Write};
        let req = format!(
            "POST {} HTTP/1.1\r\nHost: {}\r\nContent-Type: application/json\r\n\
             Content-Length: {}\r\nConnection: keep-alive\r\n\r\n{}",
            self.path,
            self.host,
            body.len(),
            body
        );
        self.stream.write_all(req.as_bytes())?;
        self.stream.flush()?;
        let mut buf = [0u8; 4096];
        let n = self.stream.read(&mut buf)?;
        if n == 0 {
            return Err(std::io::Error::other("connection closed"));
        }
        let head = String::from_utf8_lossy(&buf[..n.min(64)]);
        let code = head
            .split_whitespace()
            .nth(1)
            .and_then(|c| c.parse::<u16>().ok())
            .unwrap_or(0);
        // Drain the body so the connection is reusable.
        let text = String::from_utf8_lossy(&buf[..n]);
        // Case-INSENSITIVE. Envoy normalises response headers to lowercase
        // (`x-tier:`) while Praxis preserves the case it was given, so a
        // case-sensitive match counted tiers correctly on the Praxis arms and
        // silently counted ZERO on every Envoy-fronted arm. The curl probes used
        // `grep -i` and passed, which is why this went unnoticed -- and the zero
        // counts were then misread as fail-open bypass.
        let lower = text.to_ascii_lowercase();
        let tier: u8 = if lower.contains("x-tier: large") {
            2
        } else if lower.contains("x-tier: small") {
            1
        } else {
            0
        };
        if let Some(cl) = text
            .split("\r\n")
            .find(|l| l.to_ascii_lowercase().starts_with("content-length:"))
            .and_then(|l| l.split(':').nth(1))
            .and_then(|v| v.trim().parse::<usize>().ok())
        {
            if let Some(hdr_end) = text.find("\r\n\r\n") {
                let have = n - (hdr_end + 4);
                let mut remaining = cl.saturating_sub(have);
                while remaining > 0 {
                    let got = self.stream.read(&mut buf)?;
                    if got == 0 {
                        break;
                    }
                    remaining = remaining.saturating_sub(got);
                }
            }
        }
        Ok((code, tier))
    }
}

/// Load the frozen corpus. Rounds 1-2 of the v0.2 campaign drove every arm with
/// one filler sentence repeated to a target length, which is deterministic and
/// useless as traffic: it exercises a single region of the embedding space, so
/// per-request inference variance -- the thing that actually drives queue
/// behaviour, and therefore the knee -- never appears.
fn load_corpus(path: &str, offset: usize) -> Vec<String> {
    let raw = std::fs::read_to_string(path).unwrap_or_else(|e| {
        eprintln!("sc-load: cannot read corpus {path}: {e}");
        std::process::exit(1);
    });
    let mut v: Vec<String> = raw
        .lines()
        .filter(|l| !l.trim().is_empty())
        .filter_map(|l| {
            serde_json::from_str::<serde_json::Value>(l)
                .ok()
                .and_then(|j| j.get("text").and_then(|t| t.as_str().map(String::from)))
        })
        .collect();
    if offset > 0 && offset < v.len() {
        v.rotate_left(offset);
    }
    v
}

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
    // Open-loop: a target arrival rate, not "as fast as the client can go".
    // Closed-loop cannot find a knee -- it backs off exactly when the server
    // slows down, so the offered load is defined by the server's own latency
    // and saturation is invisible.
    let rate: f64 = arg("--rate", "0").parse().expect("--rate");
    let corpus_path = arg("--corpus", "/work/corpus.jsonl");
    let corpus_offset: usize = arg("--corpus-offset", "0")
        .parse()
        .expect("--corpus-offset");
    // grpc (direct to llm-d-sc) | http (through a gateway such as Praxis).
    let mode = arg("--mode", "grpc");
    let path = arg("--path", "/v1/chat/completions");
    // The request body shape is a property of the STACK under test, not of the
    // driver. Praxis inspects an OpenAI chat-completions body to find the
    // prompt; the vLLM Semantic Router http_classify contract wants
    // {"inputs": "<text>"}. Hardcoding one shape made the vSR arm return a
    // well-formed HTTP 400 on every request -- an arm that "ran" 1366 times
    // and measured nothing. Making it an explicit flag means a shape mismatch
    // is a configuration error at the call site, not a silent zero.
    let body_shape = arg("--body", "chat");
    if mode == "http" && body_shape != "chat" && body_shape != "classify" {
        panic!("--body must be 'chat' (OpenAI chat-completions) or 'classify' (http_classify)");
    }
    // bool is Copy, so this moves into every worker closure without a clone.
    let body_http_classify = body_shape == "classify";
    // Prefix every request text with a unique nonce so llm-d-sc's exact-result
    // cache (LLM_D_SC_CACHE=exact) can never serve a measured request.
    //
    // Without this, a rate ladder measures a progressively warmer cache rather
    // than a progressively heavier load: the driver reuses corpus indices
    // across arms, so each rung is served more from cache than the last, and
    // the bias runs in the direction that makes the knee look later and softer
    // than it is. Measured on an idle classifier with an identical 250-char
    // corpus: 10.69ms p50 cold, 1.71-1.75ms p50 once cached -- a 6x gap, which
    // is larger than most of the effects this campaign is trying to resolve.
    //
    // Always-cold is the right default for a capacity number, because real
    // traffic cannot be assumed to repeat. The cache-warm figure is a separate,
    // strictly more optimistic measurement, so it gets a separate arm.
    let unique = std::env::args().any(|a| a == "--unique");
    // The nonce must be unique per PROCESS, not just per (worker, iteration).
    //
    // The first version used `u{w}i{i}`, which restarts from zero every run and
    // so produces the IDENTICAL text sequence in every arm. The discarded
    // warmup arm therefore populated the cache with exactly the texts the first
    // measured arm went on to request, and that arm came back at p50 1.34ms on
    // the candle fp32 engine -- a cache-hit figure, on a corpus whose mean text
    // is 1460 chars and whose cheapest possible cold classify is ~6ms.
    //
    // Nanoseconds since the epoch is unique per run without needing any
    // coordination, and it is recorded in the output so an arm's texts can be
    // told apart after the fact.
    let run_nonce: u64 = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    let reported_bad = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let corpus = std::sync::Arc::new(load_corpus(&corpus_path, corpus_offset));
    eprintln!("sc-load: corpus {} texts from {corpus_path}", corpus.len());

    // Shared epoch so every worker can stamp a request's START relative to the
    // same clock. Counting completions inside a window instead double-counts
    // the edges: a request begun during warmup but finished after measurement
    // starts is counted, and so is one begun before the window closes but
    // finished after. At low rates each worker only issues a handful of
    // requests per window, so those two edges dominate -- measured 149%
    // attainment at a requested 20 rps.
    let epoch = Instant::now();
    // ONE shared arrival schedule, not one per worker.
    //
    // Per-worker pacing divides the rate by the worker count, so at low rates
    // each worker draws only a handful of gaps and small-sample bias in those
    // few draws sets the achieved rate. A single schedule that every worker
    // pulls the next slot from makes the aggregate rate exact for any worker
    // count: the slots issued per second is a property of the schedule, not of
    // how many threads are consuming it.
    let next_slot_ns = Arc::new(AtomicU64::new(0));
    let sched_rng = Arc::new(std::sync::Mutex::new(0x2545_F491_4F6C_DD1Du64));
    let done = Arc::new(AtomicUsize::new(0));
    let small = Arc::new(AtomicUsize::new(0));
    let large = Arc::new(AtomicUsize::new(0));
    let errs = Arc::new(AtomicUsize::new(0));
    let nanos = Arc::new(AtomicU64::new(0));
    let measuring = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let lat: Arc<std::sync::Mutex<Vec<(f64, f64)>>> = Arc::new(std::sync::Mutex::new(Vec::new()));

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
        let corpus = corpus.clone();
        let mode = mode.clone();
        let small = small.clone();
        let large = large.clone();
        let path = path.clone();
        let next_slot_ns = next_slot_ns.clone();
        let sched_rng = sched_rng.clone();
        let reported_bad = reported_bad.clone();
        let body_shape_name = body_shape.clone();
        // `unique` (bool) and `run_nonce` (u64) are Copy, so the move closure
        // takes its own copy; there is deliberately no per-worker rate here.
        // Arrival pacing is ONE shared Poisson schedule (`next_slot_ns` +
        // `sched_rng`, below) because dividing the rate per worker measured
        // 144% attainment at 20 rps.
        handles.push(std::thread::spawn(move || {
            // One connection per worker: a shared multiplexed channel would
            // serialise at the HTTP/2 layer and measure the client, which is
            // the exact defect that made replicas look like they did not scale.
            let http = mode == "http";
            let mut client = if http {
                None
            } else {
                match ClassifyClient::connect(&target) {
                    Ok(c) => Some(c),
                    Err(e) => {
                        eprintln!("sc-load: worker {w} cannot reach {target}: {e}");
                        return;
                    }
                }
            };
            let mut hconn = if http {
                match HttpConn::connect(&target, &path) {
                    Ok(c) => Some(c),
                    Err(e) => {
                        eprintln!("sc-load: worker {w} cannot reach {target}: {e}");
                        return;
                    }
                }
            } else {
                None
            };
            // (start offset from epoch, latency ms) so the window filter can be
            // applied after the run rather than raced at request time.
            let mut local: Vec<(f64, f64)> = Vec::new();
            let mut i: u64 = 0;
            // Arrival schedule is absolute, not "sleep after the response".
            // Pacing relative to the previous RESPONSE makes inter-arrival
            // equal gap + service time, so offered load silently collapses as
            // the server slows -- closed-loop with think time wearing an
            // open-loop label, and every knee appears early. Measured: 79/s
            // achieved against 100/s offered before this fix.

            // (schedule RNG is shared; see next_slot_ns above)
            #[allow(unused_mut, unused_variables)]
            //
            // The previous version indexed a single LCG by the iteration
            // counter, so every worker drew the SAME sequence -- and at low
            // rates each worker only issues a handful of requests, sampling
            // just the first few values. Those happen to be short: the first
            // ten draws average 0.80 of the intended gap, a 1.25x rate
            // inflation that compounds across workers instead of averaging
            // out. Measured 144% attainment at a requested 20 rps.
            let mut rng: u64 = 0x9E37_79B9_7F4A_7C15u64
                .wrapping_mul(w as u64 + 1)
                .wrapping_add(0x2545_F491_4F6C_DD1D);
            while !stop.load(Ordering::Relaxed) {
                i += 1;
                // Distinct per worker AND per iteration, so the exact-match
                // cache never serves a measured request.
                // Distinct corpus row per worker per iteration, so the
                // exact-match cache can never serve a measured request and
                // every arm sees the same text distribution.
                let idx = (w.wrapping_mul(7919).wrapping_add(i as usize)) % corpus.len();
                // (worker, iteration) is unique for the whole run, so the nonce
                // needs no RNG and stays reproducible.
                let text = if unique {
                    format!("u{run_nonce}w{w}i{i} {}", corpus[idx])
                } else {
                    corpus[idx].clone()
                };
                let json_body = if http {
                    let esc = text
                        .replace('\\', "\\\\")
                        .replace('"', "\\\"")
                        .replace(['\n', '\r', '\t'], " ");
                    if body_http_classify {
                        // vSR http_classify contract.
                        format!("{{\"inputs\":\"{esc}\"}}")
                    } else {
                        // OpenAI chat-completions shape, which is what a gateway
                        // filter inspects to find the prompt.
                        format!(
                            "{{\"model\":\"tier-small\",\"messages\":[{{\"role\":\"user\",\"content\":\"{esc}\"}}]}}"
                        )
                    }
                } else {
                    String::new()
                };
                let req = ClassifyRequest {
                    request_id: format!("{label}-{w}-{i}"),
                    session_id: format!("s{w}"),
                    context: text,
                    signals: Vec::new(),
                    context_completeness: Default::default(),
                };
                // Wait until this request's SCHEDULED arrival, then advance the
                // schedule by an exponential gap (Poisson). If the server is
                // slow enough that we are already past the deadline, issue
                // immediately -- the backlog is the signal, not something to
                // smooth away.
                if rate > 0.0 {
                    // Claim the next slot on the SHARED schedule and wait for
                    // it. Per-worker pacing divides the rate by the worker
                    // count, so at low rates each worker draws only a handful
                    // of gaps and small-sample bias in those few draws sets the
                    // achieved rate -- measured 144% attainment at 20 rps. One
                    // schedule makes the aggregate exact for any worker count.
                    //
                    // Falling behind is NOT smoothed away: a worker past its
                    // slot issues immediately, because the backlog is the
                    // signal the knee is made of.
                    let gap_ns = {
                        let mut st = match sched_rng.lock() {
                            Ok(g) => g,
                            Err(p) => p.into_inner(),
                        };
                        *st = st.wrapping_add(0x9E37_79B9_7F4A_7C15);
                        let mut z = *st;
                        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
                        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
                        z ^= z >> 31;
                        let u: f64 = ((z >> 11) as f64) / ((1u64 << 53) as f64);
                        ((-(1.0 - u).max(1e-12).ln() / rate) * 1e9) as u64
                    }
                    .min(60_000_000_000);
                    let due_ns = next_slot_ns.fetch_add(gap_ns, Ordering::Relaxed) + gap_ns;
                    let due = Duration::from_nanos(due_ns);
                    let now = epoch.elapsed();
                    if due > now {
                        std::thread::sleep(due - now);
                    }
                }
                let t0 = Instant::now();
                let started = (t0 - epoch).as_secs_f64();
                let r: Result<(), ()> = if http {
                    match hconn.as_mut().unwrap().post(&json_body) {
                        Ok((code, tier)) if (200..300).contains(&code) => {
                            if tier == 2 {
                                large.fetch_add(1, Ordering::Relaxed);
                            } else if tier == 1 {
                                small.fetch_add(1, Ordering::Relaxed);
                            }
                            Ok(())
                        }
                        Ok((code, _)) => {
                            // Print the first non-2xx ONCE. A body-shape or
                            // path mismatch otherwise shows up only as a large
                            // `errors` count with null percentiles, which reads
                            // like server saturation rather than a 400.
                            if !reported_bad.swap(true, Ordering::Relaxed) {
                                eprintln!(
                                    "sc-load: first non-2xx from {target}{path}: HTTP {code} \
                                     (body shape '{body_shape_name}')"
                                );
                            }
                            Err(())
                        }
                        Err(_) => {
                            // Reconnect once; a gateway may close idle conns.
                            hconn = HttpConn::connect(&target, &path).ok();
                            Err(())
                        }
                    }
                } else {
                    client.as_mut().unwrap().classify(req).map(|_| ()).map_err(|_| ())
                };
                let ms = t0.elapsed().as_secs_f64() * 1000.0;
                match r {
                    Ok(_) => local.push((started, ms)),
                    Err(_) => {
                        errs.fetch_add(1, Ordering::Relaxed);
                    }
                }
            }
            if let Ok(mut g) = lat.lock() {
                g.extend(local);
            }
            let _ = (&done, &nanos, &measuring);
        }));
    }

    std::thread::sleep(Duration::from_secs(warmup));
    measuring.store(true, Ordering::Relaxed);
    let win_start = (Instant::now() - epoch).as_secs_f64();
    std::thread::sleep(Duration::from_secs(dur));
    let win_end = (Instant::now() - epoch).as_secs_f64();
    // Let in-flight requests finish so the window is not truncated by stop.
    std::thread::sleep(Duration::from_secs(2));
    stop.store(true, Ordering::Relaxed);
    for h in handles {
        let _ = h.join();
    }

    // Keep only requests that STARTED inside the window. Throughput is then
    // exactly count/window, with no edge double-counting at either end.
    let all = lat.lock().map(|g| g.clone()).unwrap_or_default();
    let wall = win_end - win_start;
    let mut v: Vec<f64> = all
        .iter()
        .filter(|(st, _)| *st >= win_start && *st < win_end)
        .map(|(_, ms)| *ms)
        .collect();
    let n = v.len();
    let e = errs.load(Ordering::Relaxed);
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
            "offered_rate": rate, "corpus_texts": corpus.len(),
            "body_shape": if mode == "http" { body_shape.as_str() } else { "grpc" },
            "unique_texts": unique,
            "run_nonce": if unique { Some(run_nonce) } else { None },
            "routed_small": small.load(Ordering::Relaxed),
            "routed_large": large.load(Ordering::Relaxed),
            "duration_secs": wall, "completed": n, "errors": e,
            "client_throughput_per_sec": n as f64 / wall,
            "p50_ms": q(0.50), "p90_ms": q(0.90), "p95_ms": q(0.95),
            "p99_ms": q(0.99), "max_ms": v.last().copied().unwrap_or(f64::NAN),
            "mean_ms": if n > 0 { v.iter().sum::<f64>() / n as f64 } else { f64::NAN },
        })
    );
}
