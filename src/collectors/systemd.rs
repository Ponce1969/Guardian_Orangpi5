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

    /// Read the `Result` property of one oneshot unit.
    ///
    /// `Err` means the result could not be read and the collector reports it as
    /// down with an unknown state.
    async fn result(&self, unit: &str) -> Result<String, String>;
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

/// Map a raw oneshot `Result` to the alert scale (S11).
///
/// Only `success` is healthy; any other value (`exit-code`, `timeout`, …)
/// means the job that was supposed to run did not finish cleanly.
pub fn result_level(result: &str) -> f64 {
    if result == "success" {
        LEVEL_ACTIVE
    } else {
        LEVEL_DOWN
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
    result_units: Vec<String>,
    probe_timeout: Duration,
}

impl SystemdCollector {
    /// Build a collector from configuration.
    pub fn from_config(config: &crate::config::SystemdConfig) -> Self {
        Self {
            api: Box::new(DbusSystemd),
            units: config.units.clone(),
            result_units: config.result_units.clone(),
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
            result_units: Vec::new(),
            probe_timeout: DEFAULT_PROBE_TIMEOUT,
        }
    }

    /// Add oneshot units whose `Result` property is watched.
    pub fn with_result_units(mut self, result_units: &[&str]) -> Self {
        self.result_units = result_units
            .iter()
            .map(|unit| (*unit).to_string())
            .collect();
        self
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

    async fn result_snapshot_for(&self, unit: &str) -> MetricSnapshot {
        let result = match tokio::time::timeout(self.probe_timeout, self.api.result(unit)).await {
            Ok(Ok(result)) => result,
            Ok(Err(reason)) => {
                debug!(unit = %unit, reason = %reason, "systemd unit result unreadable");
                "unknown".to_string()
            }
            Err(_) => {
                debug!(
                    unit = %unit,
                    timeout_ms = self.probe_timeout.as_millis(),
                    "systemd unit result query timed out"
                );
                "unknown".to_string()
            }
        };

        let level = result_level(&result);
        if level >= LEVEL_DOWN {
            warn!(unit = %unit, result = %result, "systemd oneshot unit did not succeed");
        }

        MetricSnapshot::new(MetricKind::SystemdUnitState, level)
            .with_label("instance", unit.to_string())
            .with_label("state", result)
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
        let mut snapshots = Vec::with_capacity(self.units.len() + self.result_units.len());
        for unit in &self.units {
            snapshots.push(self.snapshot_for(unit).await);
        }
        for unit in &self.result_units {
            snapshots.push(self.result_snapshot_for(unit).await);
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

/// `Result` lives on the Service interface: the Unit interface has no such
/// property, and asking it there reads as unreadable instead of failed.
#[cfg(target_os = "linux")]
#[zbus::proxy(
    interface = "org.freedesktop.systemd1.Service",
    default_service = "org.freedesktop.systemd1"
)]
trait SystemdService {
    #[zbus(property)]
    fn result(&self) -> zbus::Result<String>;
}

#[cfg(target_os = "linux")]
async fn unit_path(
    connection: &zbus::Connection,
    unit: &str,
) -> Result<zbus::OwnedObjectPath, String> {
    let manager = SystemdManagerProxy::new(connection)
        .await
        .map_err(|e| format!("systemd manager proxy: {e}"))?;

    manager
        .get_unit(unit)
        .await
        .map_err(|e| format!("GetUnit({unit}): {e}"))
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

        let path = unit_path(&connection, unit).await?;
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

    async fn result(&self, unit: &str) -> Result<String, String> {
        let connection = zbus::Connection::system()
            .await
            .map_err(|e| format!("system bus unavailable: {e}"))?;

        let path = unit_path(&connection, unit).await?;
        let service_proxy = SystemdServiceProxy::builder(&connection)
            .path(path)
            .build()
            .await
            .map_err(|e| format!("service proxy for {unit}: {e}"))?;

        let result = service_proxy
            .result()
            .await
            .map_err(|e| format!("Result({unit}): {e}"))?;

        Ok(result)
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

    async fn result(&self, unit: &str) -> Result<String, String> {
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
        results: HashMap<String, String>,
    }

    impl FakeSystemd {
        fn new(states: &[(&str, &str)]) -> Self {
            Self {
                states: states
                    .iter()
                    .map(|(unit, state)| ((*unit).to_string(), (*state).to_string()))
                    .collect(),
                results: HashMap::new(),
            }
        }

        fn with_results(states: &[(&str, &str)], results: &[(&str, &str)]) -> Self {
            Self {
                states: states
                    .iter()
                    .map(|(unit, state)| ((*unit).to_string(), (*state).to_string()))
                    .collect(),
                results: results
                    .iter()
                    .map(|(unit, result)| ((*unit).to_string(), (*result).to_string()))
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

        async fn result(&self, unit: &str) -> Result<String, String> {
            self.results
                .get(unit)
                .cloned()
                .ok_or_else(|| format!("result for {unit} not found"))
        }
    }

    struct SlowSystemd;

    #[async_trait]
    impl SystemdApi for SlowSystemd {
        async fn active_state(&self, _unit: &str) -> Result<String, String> {
            tokio::time::sleep(Duration::from_secs(30)).await;
            Ok("active".to_string())
        }

        async fn result(&self, _unit: &str) -> Result<String, String> {
            tokio::time::sleep(Duration::from_secs(30)).await;
            Ok("success".to_string())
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

    #[test]
    fn result_level_maps_only_success_to_zero() {
        assert_eq!(result_level("success"), 0.0);
        assert_eq!(result_level("exit-code"), 2.0);
        assert_eq!(result_level("timeout"), 2.0);
        assert_eq!(result_level("whatever"), 2.0);
    }

    #[tokio::test]
    async fn a_failed_oneshot_reports_exit_code_and_the_unit_name() {
        let api = FakeSystemd::with_results(&[], &[("oranpi-backup-prune.service", "exit-code")]);
        let collector = SystemdCollector::with_api(Box::new(api), &[])
            .with_result_units(&["oranpi-backup-prune.service"]);

        let snapshots = collector.collect_all().await.expect("collector succeeds");

        assert_eq!(snapshots.len(), 1);
        assert_eq!(snapshots[0].value, 2.0);
        assert_eq!(snapshots[0].labels["state"], "exit-code");
        assert_eq!(
            snapshots[0].labels["instance"],
            "oranpi-backup-prune.service"
        );
    }

    #[tokio::test]
    async fn a_successful_oneshot_reports_zero() {
        let api = FakeSystemd::with_results(&[], &[("oranpi-backup.service", "success")]);
        let collector = SystemdCollector::with_api(Box::new(api), &[])
            .with_result_units(&["oranpi-backup.service"]);

        let snapshots = collector.collect_all().await.expect("collector succeeds");

        assert_eq!(snapshots.len(), 1);
        assert_eq!(snapshots[0].value, 0.0);
        assert_eq!(snapshots[0].labels["state"], "success");
        assert_eq!(snapshots[0].labels["instance"], "oranpi-backup.service");
    }

    #[tokio::test]
    async fn an_unreadable_oneshot_reports_unknown_down() {
        let api = FakeSystemd::with_results(&[], &[]);
        let collector =
            SystemdCollector::with_api(Box::new(api), &[]).with_result_units(&["ghost.service"]);

        let snapshots = collector.collect_all().await.expect("collector succeeds");

        assert_eq!(snapshots.len(), 1);
        assert_eq!(snapshots[0].value, 2.0);
        assert_eq!(snapshots[0].labels["state"], "unknown");
        assert_eq!(snapshots[0].labels["instance"], "ghost.service");
    }

    #[tokio::test]
    async fn active_state_and_result_units_each_get_a_snapshot_in_one_cycle() {
        let api = FakeSystemd::with_results(
            &[("docker.service", "active")],
            &[("oranpi-backup.service", "success")],
        );
        let collector = SystemdCollector::with_api(Box::new(api), &["docker.service"])
            .with_result_units(&["oranpi-backup.service"]);

        let snapshots = collector.collect_all().await.expect("collector succeeds");

        assert_eq!(snapshots.len(), 2);
        let docker = snapshots
            .iter()
            .find(|snapshot| snapshot.labels["instance"] == "docker.service")
            .expect("the active-state unit is present");
        let backup = snapshots
            .iter()
            .find(|snapshot| snapshot.labels["instance"] == "oranpi-backup.service")
            .expect("the result unit is present");
        assert_eq!(docker.value, 0.0);
        assert_eq!(docker.labels["state"], "active");
        assert_eq!(backup.value, 0.0);
        assert_eq!(backup.labels["state"], "success");
    }

    #[tokio::test]
    async fn collect_still_returns_the_first_snapshot_with_result_units() {
        let api = FakeSystemd::with_results(
            &[("docker.service", "active")],
            &[("oranpi-backup.service", "exit-code")],
        );
        let collector = SystemdCollector::with_api(Box::new(api), &["docker.service"])
            .with_result_units(&["oranpi-backup.service"]);

        let snapshot = collector.collect().await.expect("collector succeeds");

        assert_eq!(snapshot.labels["instance"], "docker.service");
        assert_eq!(snapshot.value, 0.0);
    }
}
