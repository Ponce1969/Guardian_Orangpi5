//! systemd unit state collector.
//!
//! Reports one state level per watched unit. A stopped unit has to become a
//! *metric*, not a collector error: the orchestrator treats an error as warm-up
//! and the alert would never fire.
//!
//! The state is read through systemd's D-Bus API. `AGENTS.md` forbids shell
//! execution inside collectors, so `systemctl` is not an option.

use std::time::Duration;

use async_trait::async_trait;
use tracing::{debug, warn};

use crate::collectors::{Collector, CollectorError};
use crate::metrics::{MetricKind, MetricSnapshot};

/// Deadline for one unit query.
pub const DEFAULT_PROBE_TIMEOUT: Duration = Duration::from_secs(3);

/// `ActiveState` that means everything is fine.
const LEVEL_ACTIVE: f64 = 0.0;
/// `ActiveState` that means the unit is transitioning.
const LEVEL_TRANSITIONAL: f64 = 1.0;
/// Everything else: the unit is not active, or its state could not be read.
const LEVEL_DOWN: f64 = 2.0;

/// The single systemd operation this collector needs.
///
/// Kept as our own trait so the collector never depends on a D-Bus client and the
/// unit tests need no running systemd.
#[async_trait]
pub trait SystemdApi: Send + Sync {
    /// Read the `ActiveState` property of one unit.
    ///
    /// `Err` means the state could not be read — no bus, unknown unit — and the
    /// collector reports it as down.
    async fn active_state(&self, unit: &str) -> Result<String, String>;
}

/// Map a raw `ActiveState` to the alert scale (S8).
///
/// `active` is healthy, the transitional states are a warning, and anything else —
/// including a unit systemd does not know — is down.
pub fn state_level(active_state: &str) -> f64 {
    match active_state {
        "active" => LEVEL_ACTIVE,
        "activating" | "reloading" | "deactivating" => LEVEL_TRANSITIONAL,
        _ => LEVEL_DOWN,
    }
}

/// Collects systemd unit state as a per-unit level.
///
/// # Ownership Rules
///
/// This collector only gathers data. It does NOT evaluate alerts, send
/// notifications, or execute remediation. It never starts, stops or restarts a unit.
pub struct SystemdCollector {
    api: Box<dyn SystemdApi>,
    units: Vec<String>,
    probe_timeout: Duration,
}

impl SystemdCollector {
    /// Build a collector from configuration.
    pub fn from_config(config: &crate::config::SystemdConfig) -> Self {
        Self {
            api: Box::new(DbusSystemd),
            units: config.units.clone(),
            probe_timeout: DEFAULT_PROBE_TIMEOUT,
        }
    }

    /// Build a collector over a custom [`SystemdApi`].
    ///
    /// Exists for tests, which supply a scripted adapter and never open a bus.
    pub fn with_api(api: Box<dyn SystemdApi>, units: &[&str]) -> Self {
        Self {
            api,
            units: units.iter().map(|unit| (*unit).to_string()).collect(),
            probe_timeout: DEFAULT_PROBE_TIMEOUT,
        }
    }

    /// Override the per-unit query deadline.
    pub fn with_probe_timeout(mut self, timeout: Duration) -> Self {
        self.probe_timeout = timeout;
        self
    }

    async fn snapshot_for(&self, unit: &str) -> MetricSnapshot {
        let state =
            match tokio::time::timeout(self.probe_timeout, self.api.active_state(unit)).await {
                Ok(Ok(state)) => state,
                Ok(Err(reason)) => {
                    debug!(unit = %unit, reason = %reason, "systemd unit state unreadable");
                    "unknown".to_string()
                }
                Err(_) => {
                    debug!(
                        unit = %unit,
                        timeout_ms = self.probe_timeout.as_millis(),
                        "systemd unit query timed out"
                    );
                    "unknown".to_string()
                }
            };

        let level = state_level(&state);
        if level >= LEVEL_DOWN {
            warn!(unit = %unit, state = %state, "systemd unit is not active");
        }

        MetricSnapshot::new(MetricKind::SystemdUnitState, level)
            .with_label("instance", unit.to_string())
            .with_label("state", state)
    }
}

#[async_trait]
impl Collector for SystemdCollector {
    fn name(&self) -> &str {
        "systemd"
    }

    async fn collect(&self) -> Result<MetricSnapshot, CollectorError> {
        self.collect_all()
            .await?
            .into_iter()
            .next()
            .ok_or_else(|| CollectorError::Unavailable {
                name: "systemd".to_string(),
                reason: "systemd produced no metrics this cycle".to_string(),
            })
    }

    /// One snapshot per watched unit, all from one cycle.
    async fn collect_all(&self) -> Result<Vec<MetricSnapshot>, CollectorError> {
        let mut snapshots = Vec::with_capacity(self.units.len());
        for unit in &self.units {
            snapshots.push(self.snapshot_for(unit).await);
        }

        debug!(units = snapshots.len(), "systemd unit states collected");

        Ok(snapshots)
    }
}

/// The only place that mentions `zbus`.
///
/// The system bus only exists on Linux; on any other target every unit reads as
/// unreadable, which the collector reports as down instead of panicking.
#[cfg(target_os = "linux")]
#[zbus::proxy(
    interface = "org.freedesktop.systemd1.Manager",
    default_service = "org.freedesktop.systemd1",
    default_path = "/org/freedesktop/systemd1"
)]
trait SystemdManager {
    fn get_unit(&self, name: &str) -> zbus::Result<zbus::OwnedObjectPath>;
}

#[cfg(target_os = "linux")]
#[zbus::proxy(
    interface = "org.freedesktop.systemd1.Unit",
    default_service = "org.freedesktop.systemd1"
)]
trait SystemdUnit {
    #[zbus(property)]
    fn active_state(&self) -> zbus::Result<String>;
}

#[cfg(target_os = "linux")]
struct DbusSystemd;

#[cfg(target_os = "linux")]
#[async_trait]
impl SystemdApi for DbusSystemd {
    async fn active_state(&self, unit: &str) -> Result<String, String> {
        let connection = zbus::Connection::system()
            .await
            .map_err(|e| format!("system bus unavailable: {e}"))?;

        let manager = SystemdManagerProxy::new(&connection)
            .await
            .map_err(|e| format!("systemd manager proxy: {e}"))?;

        let path = manager
            .get_unit(unit)
            .await
            .map_err(|e| format!("GetUnit({unit}): {e}"))?;

        let unit_proxy = SystemdUnitProxy::builder(&connection)
            .path(path)
            .build()
            .await
            .map_err(|e| format!("unit proxy for {unit}: {e}"))?;

        let state = unit_proxy
            .active_state()
            .await
            .map_err(|e| format!("ActiveState({unit}): {e}"))?;

        Ok(state)
    }
}

#[cfg(not(target_os = "linux"))]
struct DbusSystemd;

#[cfg(not(target_os = "linux"))]
#[async_trait]
impl SystemdApi for DbusSystemd {
    async fn active_state(&self, unit: &str) -> Result<String, String> {
        Err(format!(
            "systemd D-Bus is only available on Linux (asked for {unit})"
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    struct FakeSystemd {
        states: HashMap<String, String>,
    }

    impl FakeSystemd {
        fn new(states: &[(&str, &str)]) -> Self {
            Self {
                states: states
                    .iter()
                    .map(|(unit, state)| ((*unit).to_string(), (*state).to_string()))
                    .collect(),
            }
        }
    }

    #[async_trait]
    impl SystemdApi for FakeSystemd {
        async fn active_state(&self, unit: &str) -> Result<String, String> {
            self.states
                .get(unit)
                .cloned()
                .ok_or_else(|| format!("unit {unit} not found"))
        }
    }

    struct SlowSystemd;

    #[async_trait]
    impl SystemdApi for SlowSystemd {
        async fn active_state(&self, _unit: &str) -> Result<String, String> {
            tokio::time::sleep(Duration::from_secs(30)).await;
            Ok("active".to_string())
        }
    }

    #[test]
    fn active_state_maps_to_the_documented_levels() {
        assert_eq!(state_level("active"), 0.0);
        assert_eq!(state_level("activating"), 1.0);
        assert_eq!(state_level("reloading"), 1.0);
        assert_eq!(state_level("deactivating"), 1.0);
        assert_eq!(state_level("failed"), 2.0);
        assert_eq!(state_level("inactive"), 2.0);
        assert_eq!(state_level("dead"), 2.0);
        assert_eq!(state_level("whatever"), 2.0);
    }

    #[tokio::test]
    async fn each_watched_unit_gets_its_own_snapshot() {
        let api = FakeSystemd::new(&[
            ("docker.service", "active"),
            ("oranpi-backup-prune.timer", "failed"),
            ("tailscaled.service", "activating"),
        ]);
        let collector = SystemdCollector::with_api(
            Box::new(api),
            &[
                "docker.service",
                "oranpi-backup-prune.timer",
                "tailscaled.service",
            ],
        );

        let snapshots = collector.collect_all().await.expect("collector succeeds");

        assert_eq!(snapshots.len(), 3);
        let by_unit: HashMap<&str, &MetricSnapshot> = snapshots
            .iter()
            .map(|snapshot| {
                (
                    snapshot
                        .labels
                        .get("instance")
                        .map(String::as_str)
                        .unwrap_or(""),
                    snapshot,
                )
            })
            .collect();

        assert_eq!(by_unit["docker.service"].value, 0.0);
        assert_eq!(by_unit["docker.service"].labels["state"], "active");
        assert_eq!(by_unit["oranpi-backup-prune.timer"].value, 2.0);
        assert_eq!(
            by_unit["oranpi-backup-prune.timer"].labels["state"],
            "failed"
        );
        assert_eq!(by_unit["tailscaled.service"].value, 1.0);
        assert_eq!(by_unit["tailscaled.service"].labels["state"], "activating");
    }

    #[tokio::test]
    async fn an_unknown_unit_reads_as_down() {
        let api = FakeSystemd::new(&[("docker.service", "active")]);
        let collector =
            SystemdCollector::with_api(Box::new(api), &["docker.service", "ghost.service"]);

        let snapshots = collector.collect_all().await.expect("collector succeeds");

        let ghost = snapshots
            .iter()
            .find(|snapshot| snapshot.labels["instance"] == "ghost.service")
            .expect("the unknown unit still produces a snapshot");
        assert_eq!(ghost.value, 2.0);
        assert_eq!(ghost.labels["state"], "unknown");
    }

    #[tokio::test]
    async fn a_stuck_query_does_not_stall_the_cycle() {
        let collector = SystemdCollector::with_api(Box::new(SlowSystemd), &["docker.service"])
            .with_probe_timeout(Duration::from_millis(20));

        let snapshots = collector.collect_all().await.expect("collector succeeds");

        assert_eq!(snapshots.len(), 1);
        assert_eq!(snapshots[0].value, 2.0);
        assert_eq!(snapshots[0].labels["state"], "unknown");
    }

    #[tokio::test]
    async fn collect_returns_the_first_unit() {
        let api = FakeSystemd::new(&[("docker.service", "active")]);
        let collector = SystemdCollector::with_api(Box::new(api), &["docker.service"]);

        let snapshot = collector.collect().await.expect("collector succeeds");

        assert_eq!(snapshot.value, 0.0);
    }
}
