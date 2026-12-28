//! HTTP endpoint probe collector.
//!
//! Reports how many probe attempts failed per configured target. An endpoint that
//! does not answer has to become a *metric*, not a collector error: the orchestrator
//! treats an error as warm-up and the alert would never fire.
//!
//! Each cycle attempts a probe up to three times and stops at the first success, so
//! a single transient refusal does not raise an alarm and a healthy endpoint costs
//! one request.

use std::time::Duration;

use async_trait::async_trait;
use tracing::{debug, warn};

use crate::collectors::{Collector, CollectorError};
use crate::metrics::{MetricKind, MetricSnapshot};

/// Probes attempted per cycle before an endpoint is considered down.
pub const MAX_PROBES: usize = 3;

/// The HTTP operation this collector needs.
///
/// Kept as our own trait so the tests never open a socket.
#[async_trait]
pub trait HttpApi: Send + Sync {
    /// Request one URL. `Ok` carries the response status code; `Err` is a transport
    /// failure and counts as a failed attempt.
    async fn status(&self, url: &str) -> Result<u16, String>;
}

/// One configured endpoint.
#[derive(Debug, Clone)]
pub struct HttpTarget {
    /// Name carried into metric labels; the alert identity.
    pub name: String,
    /// URL to request. Never copied into a label.
    pub url: String,
    /// Status code that means healthy.
    pub expected_status: u16,
    /// Deadline for one attempt.
    pub timeout: Duration,
}

impl HttpTarget {
    /// Build a target from configuration.
    pub fn from_config(config: &crate::config::HttpTargetConfig) -> Self {
        Self {
            name: config.name.clone(),
            url: config.url.clone(),
            expected_status: config.expected_status,
            timeout: Duration::from_secs(config.timeout_secs),
        }
    }
}

/// Collects HTTP endpoint health as a failure count per target.
///
/// # Ownership Rules
///
/// This collector only gathers data. It does NOT evaluate alerts, send
/// notifications, or execute remediation.
pub struct HttpProbeCollector {
    api: Box<dyn HttpApi>,
    targets: Vec<HttpTarget>,
}

impl HttpProbeCollector {
    /// Build a collector from configuration.
    pub fn from_config(config: &crate::config::HttpConfig) -> Self {
        Self {
            api: Box::new(ReqwestHttp::new()),
            targets: config.targets.iter().map(HttpTarget::from_config).collect(),
        }
    }

    /// Build a collector over a custom [`HttpApi`].
    ///
    /// Exists for tests, which supply a scripted adapter and never open a socket.
    pub fn with_api(api: Box<dyn HttpApi>, targets: Vec<HttpTarget>) -> Self {
        Self { api, targets }
    }

    /// Probe until one attempt matches the expected status, or the budget is spent.
    async fn count_failed_probes(&self, target: &HttpTarget) -> f64 {
        for attempt in 0..MAX_PROBES {
            let outcome = tokio::time::timeout(target.timeout, self.api.status(&target.url)).await;
            match outcome {
                Ok(Ok(status)) if status == target.expected_status => return attempt as f64,
                Ok(Ok(status)) => {
                    debug!(
                        target = %target.name,
                        attempt = attempt + 1,
                        probes = MAX_PROBES,
                        status = status,
                        expected = target.expected_status,
                        "HTTP probe returned an unexpected status"
                    );
                }
                Ok(Err(reason)) => {
                    debug!(
                        target = %target.name,
                        attempt = attempt + 1,
                        probes = MAX_PROBES,
                        reason = %reason,
                        "HTTP probe failed"
                    );
                }
                Err(_) => {
                    debug!(
                        target = %target.name,
                        attempt = attempt + 1,
                        probes = MAX_PROBES,
                        timeout_ms = target.timeout.as_millis(),
                        "HTTP probe timed out"
                    );
                }
            }
        }

        MAX_PROBES as f64
    }

    fn snapshot(&self, target: &HttpTarget, failures: f64) -> MetricSnapshot {
        MetricSnapshot::new(MetricKind::HttpProbeFailures, failures)
            .with_label("instance", target.name.clone())
            .with_label("probes", MAX_PROBES.to_string())
    }
}

#[async_trait]
impl Collector for HttpProbeCollector {
    fn name(&self) -> &str {
        "http"
    }

    async fn collect(&self) -> Result<MetricSnapshot, CollectorError> {
        self.collect_all()
            .await?
            .into_iter()
            .next()
            .ok_or_else(|| CollectorError::Unavailable {
                name: "http".to_string(),
                reason: "http produced no metrics this cycle".to_string(),
            })
    }

    /// One snapshot per configured target.
    async fn collect_all(&self) -> Result<Vec<MetricSnapshot>, CollectorError> {
        let mut snapshots = Vec::with_capacity(self.targets.len());
        for target in &self.targets {
            let failures = self.count_failed_probes(target).await;
            if failures >= MAX_PROBES as f64 {
                warn!(
                    target = %target.name,
                    probes = MAX_PROBES,
                    "HTTP endpoint did not answer any probe this cycle"
                );
            }
            snapshots.push(self.snapshot(target, failures));
        }

        debug!(targets = snapshots.len(), "HTTP probes collected");

        Ok(snapshots)
    }
}

/// The only place that mentions `reqwest`.
struct ReqwestHttp {
    client: Result<reqwest::Client, String>,
}

impl ReqwestHttp {
    fn new() -> Self {
        // Redirects are not followed: a 3xx is a mismatch, and a redirect could
        // hide an endpoint that no longer answers where the configuration says.
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|e| e.to_string());
        Self { client }
    }
}

#[async_trait]
impl HttpApi for ReqwestHttp {
    async fn status(&self, url: &str) -> Result<u16, String> {
        let client = self.client.as_ref().map_err(Clone::clone)?;
        let response = client.get(url).send().await.map_err(|e| e.to_string())?;
        Ok(response.status().as_u16())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Answers a scripted sequence, one entry per attempt, then repeats the last.
    struct SequenceHttp {
        responses: std::sync::Mutex<Vec<Result<u16, String>>>,
        cursor: std::sync::atomic::AtomicUsize,
    }

    impl SequenceHttp {
        fn new(responses: &[Result<u16, String>]) -> Self {
            Self {
                responses: std::sync::Mutex::new(responses.to_vec()),
                cursor: std::sync::atomic::AtomicUsize::new(0),
            }
        }
    }

    #[async_trait]
    impl HttpApi for SequenceHttp {
        async fn status(&self, _url: &str) -> Result<u16, String> {
            let index = self
                .cursor
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let responses = self.responses.lock().expect("mutex not poisoned");
            responses.get(index).cloned().unwrap_or_else(|| {
                responses
                    .last()
                    .cloned()
                    .unwrap_or(Err("empty".to_string()))
            })
        }
    }

    struct SlowHttp;

    #[async_trait]
    impl HttpApi for SlowHttp {
        async fn status(&self, _url: &str) -> Result<u16, String> {
            tokio::time::sleep(Duration::from_secs(30)).await;
            Ok(200)
        }
    }

    fn target(name: &str, expected: u16) -> HttpTarget {
        HttpTarget {
            name: name.to_string(),
            url: "http://127.0.0.1:9/health".to_string(),
            expected_status: expected,
            timeout: Duration::from_millis(50),
        }
    }

    #[tokio::test]
    async fn a_healthy_endpoint_costs_one_probe() {
        let api = SequenceHttp::new(&[Ok(200), Ok(200), Ok(200)]);
        let collector = HttpProbeCollector::with_api(Box::new(api), vec![target("app", 200)]);

        let snapshots = collector.collect_all().await.expect("collector succeeds");

        assert_eq!(snapshots.len(), 1);
        assert_eq!(snapshots[0].value, 0.0);
        assert_eq!(snapshots[0].labels["instance"], "app");
        assert_eq!(snapshots[0].labels["probes"], "3");
    }

    #[tokio::test]
    async fn one_transient_failure_is_absorbed() {
        let api = SequenceHttp::new(&[Err("connection refused".to_string()), Ok(200), Ok(200)]);
        let collector = HttpProbeCollector::with_api(Box::new(api), vec![target("app", 200)]);

        let snapshots = collector.collect_all().await.expect("collector succeeds");

        assert_eq!(snapshots[0].value, 1.0);
    }

    #[tokio::test]
    async fn every_attempt_failing_reports_the_maximum() {
        let api = SequenceHttp::new(&[Err("connection refused".to_string())]);
        let collector = HttpProbeCollector::with_api(Box::new(api), vec![target("app", 200)]);

        let snapshots = collector.collect_all().await.expect("collector succeeds");

        assert_eq!(snapshots[0].value, MAX_PROBES as f64);
    }

    #[tokio::test]
    async fn a_wrong_status_is_a_failure_not_a_success() {
        let api = SequenceHttp::new(&[Ok(503)]);
        let collector = HttpProbeCollector::with_api(Box::new(api), vec![target("app", 200)]);

        let snapshots = collector.collect_all().await.expect("collector succeeds");

        assert_eq!(snapshots[0].value, MAX_PROBES as f64);
    }

    #[tokio::test]
    async fn a_redirect_is_not_followed_and_counts_as_a_failure() {
        let api = SequenceHttp::new(&[Ok(302)]);
        let collector = HttpProbeCollector::with_api(Box::new(api), vec![target("app", 200)]);

        let snapshots = collector.collect_all().await.expect("collector succeeds");

        assert_eq!(snapshots[0].value, MAX_PROBES as f64);
    }

    #[tokio::test]
    async fn a_hanging_endpoint_times_out_and_fails() {
        let collector = HttpProbeCollector::with_api(Box::new(SlowHttp), vec![target("app", 200)]);

        let snapshots = collector.collect_all().await.expect("collector succeeds");

        assert_eq!(snapshots[0].value, MAX_PROBES as f64);
    }

    #[tokio::test]
    async fn each_target_gets_its_own_snapshot() {
        let api = SequenceHttp::new(&[Ok(200), Ok(500)]);
        let collector = HttpProbeCollector::with_api(
            Box::new(api),
            vec![target("healthy", 200), target("broken", 200)],
        );

        let snapshots = collector.collect_all().await.expect("collector succeeds");

        assert_eq!(snapshots.len(), 2);
        assert_eq!(snapshots[0].value, 0.0);
        assert_eq!(snapshots[1].value, MAX_PROBES as f64);
        assert_eq!(snapshots[1].labels["instance"], "broken");
    }

    #[tokio::test]
    async fn the_url_never_reaches_the_labels() {
        let api = SequenceHttp::new(&[Ok(200)]);
        let collector = HttpProbeCollector::with_api(Box::new(api), vec![target("app", 200)]);

        let snapshots = collector.collect_all().await.expect("collector succeeds");

        for value in snapshots[0].labels.values() {
            assert!(!value.contains('/'), "label leaked a URL piece: {value}");
        }
    }

    #[tokio::test]
    async fn collect_returns_the_first_target() {
        let api = SequenceHttp::new(&[Ok(200)]);
        let collector = HttpProbeCollector::with_api(Box::new(api), vec![target("app", 200)]);

        let snapshot = collector.collect().await.expect("collector succeeds");

        assert_eq!(snapshot.value, 0.0);
    }
}
