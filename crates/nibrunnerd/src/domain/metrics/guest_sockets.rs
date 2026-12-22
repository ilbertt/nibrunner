use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use super::{Histogram, Kind, Metric, Page};

// The control plane reserves this port for SQLite. All other ports share one series.
pub(crate) const SQLITE_PORT: u32 = 51005;
const BOUNDS_SECONDS: &[f64] = &[
    0.0001, 0.001, 0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0,
];

#[derive(Clone, Copy)]
pub(crate) enum ConnectPhase {
    Total,
    Wake,
    Vsock,
}

impl ConnectPhase {
    const ALL: [Self; 3] = [Self::Total, Self::Wake, Self::Vsock];

    const fn label(self) -> &'static str {
        match self {
            Self::Total => "total",
            Self::Wake => "wake",
            Self::Vsock => "vsock",
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) enum ConnectOutcome {
    Ok,
    Error,
    Timeout,
    Cancelled,
}

impl ConnectOutcome {
    const ALL: [Self; 4] = [Self::Ok, Self::Error, Self::Timeout, Self::Cancelled];

    const fn label(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Error => "error",
            Self::Timeout => "timeout",
            Self::Cancelled => "cancelled",
        }
    }
}

#[derive(Debug)]
pub(crate) struct GuestSocketServiceMetrics {
    connect: [[Histogram; ConnectOutcome::ALL.len()]; ConnectPhase::ALL.len()],
    active: AtomicU64,
    to_guest: AtomicU64,
    from_guest: AtomicU64,
}

impl Default for GuestSocketServiceMetrics {
    fn default() -> Self {
        Self {
            connect: std::array::from_fn(|_| std::array::from_fn(|_| Histogram::over(BOUNDS_SECONDS))),
            active: AtomicU64::default(),
            to_guest: AtomicU64::default(),
            from_guest: AtomicU64::default(),
        }
    }
}

impl GuestSocketServiceMetrics {
    pub(crate) fn connecting(&self) -> GuestSocketConnect<'_> {
        GuestSocketConnect {
            metrics: self,
            started: Instant::now(),
            phase: None,
            outcome: ConnectOutcome::Cancelled,
        }
    }

    fn observe(&self, phase: ConnectPhase, outcome: ConnectOutcome, elapsed: Duration) {
        self.connect[phase as usize][outcome as usize].observe(elapsed);
    }

    pub(crate) fn tunnel(&self) -> ActiveTunnel<'_> {
        self.active.fetch_add(1, Ordering::Relaxed);
        ActiveTunnel(self)
    }
}

#[derive(Debug, Default)]
pub(crate) struct GuestSocketMetrics {
    sqlite: GuestSocketServiceMetrics,
    other: GuestSocketServiceMetrics,
}

impl GuestSocketMetrics {
    pub(crate) fn service(&self, port: u32) -> &GuestSocketServiceMetrics {
        match port {
            SQLITE_PORT => &self.sqlite,
            _ => &self.other,
        }
    }
}

#[must_use]
pub(crate) struct GuestSocketConnect<'a> {
    metrics: &'a GuestSocketServiceMetrics,
    started: Instant,
    phase: Option<(ConnectPhase, Instant)>,
    outcome: ConnectOutcome,
}

impl GuestSocketConnect<'_> {
    pub(crate) fn begin(&mut self, phase: ConnectPhase) {
        debug_assert!(self.phase.is_none());
        self.phase = Some((phase, Instant::now()));
    }

    pub(crate) fn phase_succeeded(&mut self) {
        self.observe_phase(ConnectOutcome::Ok);
    }

    pub(crate) fn finish(mut self, outcome: ConnectOutcome) {
        self.outcome = outcome;
    }

    fn observe_phase(&mut self, outcome: ConnectOutcome) {
        if let Some((phase, started)) = self.phase.take() {
            self.metrics.observe(phase, outcome, started.elapsed());
        }
    }
}

impl Drop for GuestSocketConnect<'_> {
    fn drop(&mut self) {
        self.observe_phase(self.outcome);
        self.metrics
            .observe(ConnectPhase::Total, self.outcome, self.started.elapsed());
    }
}

#[must_use]
pub(crate) struct ActiveTunnel<'a>(&'a GuestSocketServiceMetrics);

impl ActiveTunnel<'_> {
    pub(crate) fn to_guest_bytes(&self) -> &AtomicU64 {
        &self.0.to_guest
    }

    pub(crate) fn guest_to_host_bytes(&self) -> &AtomicU64 {
        &self.0.from_guest
    }
}

impl Drop for ActiveTunnel<'_> {
    fn drop(&mut self) {
        self.0.active.fetch_sub(1, Ordering::Relaxed);
    }
}

static CONNECT_SECONDS: Metric = Metric {
    name: "nibrunner_guest_socket_connect_seconds",
    help: "Private guest socket setup latency by service, phase and outcome. Total includes admission and validation; wake and vsock are recorded only when reached.",
    kind: Kind::Histogram,
    labels: &["service", "phase", "outcome"],
};

static ACTIVE: Metric = Metric {
    name: "nibrunner_guest_socket_tunnels_active",
    help: "Private guest socket tunnels currently relaying bytes, by service.",
    kind: Kind::Gauge,
    labels: &["service"],
};

static RELAYED_BYTES: Metric = Metric {
    name: "nibrunner_guest_socket_relayed_bytes_total",
    help: "Bytes written to the destination by private guest socket tunnels, by service and direction. Excludes connection handshakes.",
    kind: Kind::Counter,
    labels: &["service", "direction"],
};

pub(super) static DECLARED: &[&Metric] = &[&CONNECT_SECONDS, &ACTIVE, &RELAYED_BYTES];

pub(super) fn render(page: &mut Page, metrics: &GuestSocketMetrics) {
    let services = [("sqlite", &metrics.sqlite), ("other", &metrics.other)];
    page.declare(&CONNECT_SECONDS);
    for (service, metrics) in services {
        for (phase, histograms) in ConnectPhase::ALL.into_iter().zip(&metrics.connect) {
            for (outcome, histogram) in ConnectOutcome::ALL.into_iter().zip(histograms) {
                page.histogram(
                    &CONNECT_SECONDS,
                    &[
                        ("service", service),
                        ("phase", phase.label()),
                        ("outcome", outcome.label()),
                    ],
                    histogram,
                );
            }
        }
    }
    page.declare(&ACTIVE);
    for (service, metrics) in services {
        page.value(
            &ACTIVE,
            &[("service", service)],
            metrics.active.load(Ordering::Relaxed),
        );
    }
    page.declare(&RELAYED_BYTES);
    for (service, metrics) in services {
        for (direction, counter) in [
            ("to_guest", &metrics.to_guest),
            ("from_guest", &metrics.from_guest),
        ] {
            page.value(
                &RELAYED_BYTES,
                &[("service", service), ("direction", direction)],
                counter.load(Ordering::Relaxed),
            );
        }
    }
}

#[cfg(test)]
pub(crate) fn test_page(metrics: &GuestSocketMetrics) -> String {
    let mut page = Page::new();
    render(&mut page, metrics);
    page.0
}
