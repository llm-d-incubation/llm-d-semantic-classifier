//! Prometheus text exposition of [`Metrics`].

use std::fmt::{self, Display, Formatter};
use std::time::Duration;

use super::{Histogram, Inner, Metrics};

pub const CONTENT_TYPE: &str = "text/plain; version=0.0.4; charset=utf-8";

// Every bound is an edge of the source histogram, so no count is estimated.
const BOUNDS_US: [u64; 40] = [
    8, 16, 32, 64, 128, 256, 512, 1024, 2048, 4096, 5120, 6144, 7168, 8192, 10240, 12288, 14336,
    16384, 20480, 24576, 28672, 32768, 40960, 49152, 57344, 65536, 81920, 98304, 114688, 131072,
    163840, 196608, 229376, 262144, 524288, 1048576, 2097152, 4194304, 8388608, 16777216,
];

type Label = (&'static str, &'static str);

pub fn render(metrics: &Metrics) -> String {
    let reading = metrics.inner.lock().unwrap().clone();
    Page(reading).to_string()
}

struct Page(Inner);

impl Display for Page {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        let m = &self.0;
        histogram(
            f,
            "llm_d_sc_request_duration_seconds",
            "Service latency of classify requests that returned a result, abstentions included. Failed requests are not observed.",
            &[(None, &m.hist_total, m.total)],
        )?;
        histogram(
            f,
            "llm_d_sc_stage_duration_seconds",
            "Latency by pipeline stage. Cache hits skip tokenize and forward; queue excludes discarded requests; failed calls may be omitted. Each batched request observes its whole batch's forward time.",
            &[
                (Some(("stage", "queue")), &m.hist_queue, m.queue),
                (Some(("stage", "tokenize")), &m.hist_tokenize, m.tokenize),
                (Some(("stage", "forward")), &m.hist_forward, m.forward),
            ],
        )?;
        counter(
            f,
            "llm_d_sc_cache_lookups_total",
            "Exact-result cache lookups, failed classifications included. A miss may still be answered by another cache tier.",
            &[
                (Some(("result", "hit")), m.cache_hits),
                (Some(("result", "miss")), m.cache_misses),
                (Some(("result", "coalesced")), m.cache_coalesced),
            ],
        )?;
        counter(
            f,
            "llm_d_sc_l2_cache_lookups_total",
            "Completed L2 cache lookups. Zero when L2 is disabled.",
            &[
                (Some(("result", "hit")), m.l2_hits),
                (Some(("result", "miss")), m.l2_misses),
            ],
        )?;
        counter(
            f,
            "llm_d_sc_l2_cache_degraded_operations_total",
            "L2 cache reads and writes that failed or were skipped. One request can count more than once.",
            &[(None, m.l2_degraded)],
        )?;
        counter(
            f,
            "llm_d_sc_queue_discarded_total",
            "Queued requests discarded before classification.",
            &[
                (Some(("reason", "expired")), m.queued_expired),
                (Some(("reason", "cancelled")), m.queued_cancelled),
            ],
        )
    }
}

fn header(f: &mut Formatter<'_>, name: &str, kind: &str, help: &str) -> fmt::Result {
    writeln!(f, "# HELP {name} {help}")?;
    writeln!(f, "# TYPE {name} {kind}")
}

fn counter(
    f: &mut Formatter<'_>,
    name: &str,
    help: &str,
    series: &[(Option<Label>, u64)],
) -> fmt::Result {
    header(f, name, "counter", help)?;
    for &(label, value) in series {
        sample(f, name, label, value)?;
    }
    Ok(())
}

fn histogram(
    f: &mut Formatter<'_>,
    name: &str,
    help: &str,
    series: &[(Option<Label>, &Histogram, Duration)],
) -> fmt::Result {
    header(f, name, "histogram", help)?;
    for &(label, source, sum) in series {
        let prefix = label.map_or_else(String::new, |(key, value)| format!("{key}=\"{value}\","));
        for us in BOUNDS_US {
            let le = Duration::from_micros(us).as_secs_f64();
            let count = source.count_below(us);
            writeln!(f, "{name}_bucket{{{prefix}le=\"{le}\"}} {count}")?;
        }
        let count = source.count;
        writeln!(f, "{name}_bucket{{{prefix}le=\"+Inf\"}} {count}")?;
        sample(f, &format!("{name}_sum"), label, sum.as_secs_f64())?;
        sample(f, &format!("{name}_count"), label, count)?;
    }
    Ok(())
}

fn sample(
    f: &mut Formatter<'_>,
    name: &str,
    label: Option<Label>,
    value: impl Display,
) -> fmt::Result {
    match label {
        Some((key, text)) => writeln!(f, "{name}{{{key}=\"{text}\"}} {value}"),
        None => writeln!(f, "{name} {value}"),
    }
}

#[cfg(test)]
mod tests {
    use super::render;
    use crate::metrics::{LatencyStage, Metrics};
    use std::time::Duration;

    const EXPECTED_PAGE: &str = include_str!("../../tests/fixtures/metrics.prom");

    fn record_all(metrics: &Metrics, stage: LatencyStage, latencies: &[Duration]) {
        for &latency in latencies {
            metrics.record_stage(stage, latency);
        }
    }

    fn repeat(times: usize, record: impl Fn()) {
        (0..times).for_each(|_| record());
    }

    fn samples(page: &str) -> impl Iterator<Item = (&str, &str)> {
        page.lines()
            .filter(|line| !line.starts_with('#'))
            .map(|line| line.rsplit_once(' ').unwrap())
    }

    fn request_bounds() -> Vec<(&'static str, Duration)> {
        EXPECTED_PAGE
            .lines()
            .filter_map(|line| {
                line.strip_prefix("llm_d_sc_request_duration_seconds_bucket{le=\"")?
                    .split_once('"')
            })
            .filter(|(le, _)| *le != "+Inf")
            .map(|(le, _)| (le, Duration::from_secs_f64(le.parse().unwrap())))
            .collect()
    }

    fn request_bucket(page: &str, le: &str) -> u64 {
        let prefix = format!("llm_d_sc_request_duration_seconds_bucket{{le=\"{le}\"}} ");
        page.lines()
            .find_map(|line| line.strip_prefix(&prefix))
            .unwrap_or_else(|| panic!("no bucket with le={le}"))
            .parse()
            .unwrap()
    }

    #[test]
    fn u140_page_matches_the_published_contract() {
        let us = Duration::from_micros;
        let metrics = Metrics::new();
        record_all(
            &metrics,
            LatencyStage::Total,
            &[us(100), us(5_000), us(30_000), us(20_000_000)],
        );
        record_all(
            &metrics,
            LatencyStage::Queue,
            &[Duration::from_nanos(1_500), us(10)],
        );
        record_all(&metrics, LatencyStage::Tokenize, &[us(30), us(60), us(120)]);
        record_all(
            &metrics,
            LatencyStage::Forward,
            &[us(4_500), us(11_000), us(19_000), us(25_000), us(90_000)],
        );
        repeat(6, || metrics.record_cache_hit());
        repeat(7, || metrics.record_cache_miss());
        repeat(8, || metrics.record_cache_coalesced());
        repeat(9, || metrics.record_l2_hit());
        repeat(10, || metrics.record_l2_miss());
        repeat(11, || metrics.record_l2_degraded());
        repeat(12, || metrics.record_queued_expired());
        repeat(13, || metrics.record_queued_cancelled());

        assert_eq!(render(&metrics), EXPECTED_PAGE);
    }

    #[test]
    fn u141_sample_on_a_bound_counts_in_the_next_bucket() {
        let bounds = request_bounds();
        let step = Duration::from_micros(1);
        for (i, &(le, bound)) in bounds.iter().enumerate() {
            let metrics = Metrics::new();
            record_all(
                &metrics,
                LatencyStage::Total,
                &[bound - step, bound, bound + step],
            );
            let page = render(&metrics);
            let next = bounds.get(i + 1).map_or("+Inf", |(le, _)| *le);
            assert_eq!(request_bucket(&page, le), 1, "samples below {le}");
            assert_eq!(request_bucket(&page, next), 3, "samples below {next}");
        }
    }

    #[test]
    fn u141_sample_above_the_last_bound_is_only_in_inf() {
        let metrics = Metrics::new();
        metrics.record_stage(LatencyStage::Total, Duration::from_secs(3600));
        let page = render(&metrics);
        let (last, _) = *request_bounds().last().unwrap();
        assert_eq!(request_bucket(&page, last), 0);
        assert_eq!(request_bucket(&page, "+Inf"), 1);
    }

    #[test]
    fn u142_empty_registry_exports_every_series_as_zero() {
        let page = render(&Metrics::new());
        let (names, values): (Vec<_>, Vec<_>) = samples(&page).unzip();
        let (expected_names, _): (Vec<_>, Vec<_>) = samples(EXPECTED_PAGE).unzip();
        assert_eq!(names, expected_names);
        assert!(values.iter().all(|value| *value == "0"));
    }
}
