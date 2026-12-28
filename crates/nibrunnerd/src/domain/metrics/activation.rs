use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use tokio::time::Instant;

use super::{Histogram, Kind, Metric, Page};

const WAIT_BOUNDS_SECONDS: &[f64] = &[0.001, 0.01, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0, 30.0, 60.0];

#[derive(Debug)]
struct WaitMetrics {
    queued: AtomicU64,
    duration: Histogram,
}

impl Default for WaitMetrics {
    fn default() -> Self {
        Self {
            queued: AtomicU64::new(0),
            duration: Histogram::over(WAIT_BOUNDS_SECONDS),
        }
    }
}

#[derive(Debug, Default)]
pub(crate) struct ActivationMetrics {
    waits: Arc<WaitMetrics>,
}

impl ActivationMetrics {
    pub(crate) fn depth(&self) -> u64 {
        self.waits.queued.load(Ordering::Relaxed)
    }

    pub(crate) fn waiting(&self) -> WaitGuard {
        self.waits.queued.fetch_add(1, Ordering::Relaxed);
        WaitGuard {
            metrics: self.waits.clone(),
            started: Instant::now(),
        }
    }
}

#[must_use]
#[derive(Debug)]
pub(crate) struct WaitGuard {
    metrics: Arc<WaitMetrics>,
    started: Instant,
}

impl Drop for WaitGuard {
    fn drop(&mut self) {
        self.metrics.duration.observe(self.started.elapsed());
        self.metrics.queued.fetch_sub(1, Ordering::Relaxed);
    }
}

static HOST_ACTIVATION_QUEUE_DEPTH: Metric = Metric {
    name: "nibrunner_host_activation_queue_depth",
    help: "Distinct app activations currently queued for activation group capacity, across all groups.",
    kind: Kind::Gauge,
    labels: &[],
};

static HOST_ACTIVATION_CAPACITY_WAIT_SECONDS: Metric = Metric {
    name: "nibrunner_host_activation_capacity_wait_seconds",
    help: "Time each queued app activation spent waiting for activation group capacity, including waits that timed out or were cancelled.",
    kind: Kind::Histogram,
    labels: &[],
};

pub(super) static DECLARED: &[&Metric] = &[
    &HOST_ACTIVATION_QUEUE_DEPTH,
    &HOST_ACTIVATION_CAPACITY_WAIT_SECONDS,
];

pub(super) fn render(page: &mut Page, metrics: &ActivationMetrics) {
    page.declare(&HOST_ACTIVATION_QUEUE_DEPTH);
    page.value(&HOST_ACTIVATION_QUEUE_DEPTH, &[], metrics.depth());
    page.declare(&HOST_ACTIVATION_CAPACITY_WAIT_SECONDS);
    page.histogram(
        &HOST_ACTIVATION_CAPACITY_WAIT_SECONDS,
        &[],
        &metrics.waits.duration,
    );
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    fn page(metrics: &ActivationMetrics) -> String {
        let mut page = Page::new();
        render(&mut page, metrics);
        page.0
    }

    #[tokio::test(start_paused = true)]
    async fn leaving_the_activation_queue_records_the_elapsed_wait_even_on_cancellation() {
        let metrics = ActivationMetrics::default();
        let first = metrics.waiting();
        let second = metrics.waiting();
        let waiting = tokio::spawn(async move {
            let _waiting = second;
            std::future::pending::<()>().await;
        });

        let queued = page(&metrics);
        assert!(queued.contains("nibrunner_host_activation_queue_depth 2\n"));
        assert!(queued.contains("nibrunner_host_activation_capacity_wait_seconds_count 0\n"));

        tokio::time::advance(Duration::from_millis(250)).await;
        drop(first);
        let queued = page(&metrics);
        assert!(queued.contains("nibrunner_host_activation_queue_depth 1\n"));
        assert!(queued.contains("nibrunner_host_activation_capacity_wait_seconds_count 1\n"));
        assert!(queued.contains("nibrunner_host_activation_capacity_wait_seconds_sum 0.25\n"));

        tokio::time::advance(Duration::from_millis(750)).await;
        waiting.abort();
        assert!(waiting.await.unwrap_err().is_cancelled());
        let queued = page(&metrics);
        assert!(queued.contains("nibrunner_host_activation_queue_depth 0\n"));
        assert!(queued.contains("nibrunner_host_activation_capacity_wait_seconds_count 2\n"));
        assert!(queued.contains("nibrunner_host_activation_capacity_wait_seconds_sum 1.25\n"));
    }
}
