//! Backup freshness collector.
//!
//! Reports how old the newest backup artifact is per configured source. A backup
//! directory that is empty, missing, or unreadable has to become a *metric*, not a
//! collector error: the orchestrator treats an error as warm-up and the alert would
//! never fire.
//!
//! The collector is read-only: it never dumps, never rotates, never runs a shell,
//! and reads the filesystem only through `spawn_blocking` so the async runtime is
//! never blocked.

use std::time::SystemTime;

use async_trait::async_trait;
use tracing::{debug, warn};

use crate::collectors::{Collector, CollectorError};
use crate::metrics::{MetricKind, MetricSnapshot};

/// Hours reported when a source has no matching artifact or cannot be read.
///
/// One year is well above any sane critical threshold, so a missing backup lands
/// as critical without needing an `Option` in the metric value.
pub const NO_ARTIFACT_HOURS: f64 = 8760.0;

/// The filesystem operation this collector needs.
///
/// Kept as our own trait so tests never touch the filesystem.
#[async_trait]
pub trait BackupFs: Send + Sync {
    /// Return the modification time of the newest non-directory entry in `dir`
    /// whose name ends with `suffix`.
    ///
    /// `Ok(None)` means the directory is readable but holds no matching file;
    /// `Err` means the directory (or an entry) could not be read.
    async fn newest_mtime(&self, dir: &str, suffix: &str) -> Result<Option<SystemTime>, String>;
}

/// One configured backup source.
#[derive(Debug, Clone)]
pub struct BackupSource {
    /// Name carried into metric labels; the alert identity.
    pub name: String,
    /// Directory that holds the backup artifacts.
    pub directory: String,
    /// Filename suffix that identifies a complete artifact (for example `.dump`).
    pub suffix: String,
}

impl BackupSource {
    /// Build a source from configuration.
    pub fn from_config(config: &crate::config::BackupSourceConfig) -> Self {
        Self {
            name: config.name.clone(),
            directory: config.directory.clone(),
            suffix: config.suffix.clone(),
        }
    }
}

/// Collects backup freshness as the age in hours of the newest artifact per source.
///
/// # Ownership Rules
///
/// This collector only gathers data. It does NOT evaluate alerts, send
/// notifications, dump databases, rotate files, or execute remediation.
pub struct BackupCollector {
    api: Box<dyn BackupFs>,
    sources: Vec<BackupSource>,
}

impl BackupCollector {
    /// Build a collector from configuration.
    pub fn from_config(config: &crate::config::BackupsConfig) -> Self {
        Self {
            api: Box::new(FsBackups),
            sources: config
                .sources
                .iter()
                .map(BackupSource::from_config)
                .collect(),
        }
    }

    /// Build a collector over a custom [`BackupFs`].
    ///
    /// Exists for tests, which supply a fake adapter and never touch the disk.
    pub fn with_api(api: Box<dyn BackupFs>, sources: Vec<BackupSource>) -> Self {
        Self { api, sources }
    }

    fn age_hours(mtime: SystemTime) -> f64 {
        SystemTime::now()
            .duration_since(mtime)
            .map(|age| age.as_secs_f64() / 3600.0)
            .unwrap_or(0.0)
    }

    async fn snapshot_for(&self, source: &BackupSource) -> MetricSnapshot {
        let (age_hours, state) = match self
            .api
            .newest_mtime(&source.directory, &source.suffix)
            .await
        {
            Ok(Some(mtime)) => (Self::age_hours(mtime), "ok"),
            Ok(None) => {
                warn!(
                    source = %source.name,
                    directory = %source.directory,
                    suffix = %source.suffix,
                    "no backup artifact matches this source"
                );
                (NO_ARTIFACT_HOURS, "missing")
            }
            Err(reason) => {
                warn!(
                    source = %source.name,
                    directory = %source.directory,
                    reason = %reason,
                    "backup directory unreadable"
                );
                (NO_ARTIFACT_HOURS, "missing")
            }
        };

        MetricSnapshot::new(MetricKind::BackupAgeHours, age_hours)
            .with_label("instance", source.name.clone())
            .with_label("state", state)
    }
}

#[async_trait]
impl Collector for BackupCollector {
    fn name(&self) -> &str {
        "backups"
    }

    async fn collect(&self) -> Result<MetricSnapshot, CollectorError> {
        self.collect_all()
            .await?
            .into_iter()
            .next()
            .ok_or_else(|| CollectorError::Unavailable {
                name: "backups".to_string(),
                reason: "backups produced no metrics this cycle".to_string(),
            })
    }

    /// One snapshot per configured source.
    async fn collect_all(&self) -> Result<Vec<MetricSnapshot>, CollectorError> {
        let mut snapshots = Vec::with_capacity(self.sources.len());
        for source in &self.sources {
            snapshots.push(self.snapshot_for(source).await);
        }

        debug!(sources = snapshots.len(), "backup freshness collected");

        Ok(snapshots)
    }
}

/// The only place that touches the filesystem.
struct FsBackups;

#[async_trait]
impl BackupFs for FsBackups {
    async fn newest_mtime(&self, dir: &str, suffix: &str) -> Result<Option<SystemTime>, String> {
        let dir = dir.to_string();
        let suffix = suffix.to_string();

        tokio::task::spawn_blocking(move || {
            let entries =
                std::fs::read_dir(&dir).map_err(|e| format!("cannot read directory {dir}: {e}"))?;

            let mut newest: Option<SystemTime> = None;
            for entry in entries {
                let entry =
                    entry.map_err(|e| format!("cannot read an entry in directory {dir}: {e}"))?;
                let name = entry.file_name();
                let name = name.to_string_lossy();
                if !name.ends_with(&suffix) {
                    continue;
                }
                let metadata = entry
                    .metadata()
                    .map_err(|e| format!("cannot stat {}: {e}", entry.path().display()))?;
                if !metadata.is_file() {
                    continue;
                }
                let modified = metadata
                    .modified()
                    .map_err(|e| format!("cannot read mtime of {}: {e}", entry.path().display()))?;
                if newest.map(|current| modified > current).unwrap_or(true) {
                    newest = Some(modified);
                }
            }

            Ok(newest)
        })
        .await
        .map_err(|e| format!("backup scan task failed: {e}"))?
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::time::Duration;

    type FakeEntry<'a> = (&'a str, &'a str, Result<Option<SystemTime>, String>);

    struct FakeBackups {
        results: HashMap<(String, String), Result<Option<SystemTime>, String>>,
    }

    impl FakeBackups {
        fn new(entries: &[FakeEntry<'_>]) -> Self {
            Self {
                results: entries
                    .iter()
                    .map(|(dir, suffix, result)| {
                        (((*dir).to_string(), (*suffix).to_string()), result.clone())
                    })
                    .collect(),
            }
        }
    }

    #[async_trait]
    impl BackupFs for FakeBackups {
        async fn newest_mtime(
            &self,
            dir: &str,
            suffix: &str,
        ) -> Result<Option<SystemTime>, String> {
            self.results
                .get(&(dir.to_string(), suffix.to_string()))
                .cloned()
                .unwrap_or_else(|| Err(format!("unexpected lookup {dir} {suffix}")))
        }
    }

    fn source(name: &str, dir: &str, suffix: &str) -> BackupSource {
        BackupSource {
            name: name.to_string(),
            directory: dir.to_string(),
            suffix: suffix.to_string(),
        }
    }

    fn hours_ago(hours: u64) -> SystemTime {
        SystemTime::now() - Duration::from_secs(hours * 3600)
    }

    #[test]
    fn collector_name_is_backups() {
        let collector = BackupCollector::with_api(Box::new(FakeBackups::new(&[])), Vec::new());

        assert_eq!(collector.name(), "backups");
    }

    #[tokio::test]
    async fn a_recent_artifact_reports_its_age_in_hours() {
        let api = FakeBackups::new(&[(
            "/var/backups/guardianrs/postgres",
            ".dump",
            Ok(Some(hours_ago(2))),
        )]);
        let collector = BackupCollector::with_api(
            Box::new(api),
            vec![source(
                "guardian-postgres",
                "/var/backups/guardianrs/postgres",
                ".dump",
            )],
        );

        let snapshots = collector.collect_all().await.expect("collector succeeds");

        assert_eq!(snapshots.len(), 1);
        assert_eq!(snapshots[0].kind, MetricKind::BackupAgeHours);
        assert_eq!(snapshots[0].labels["instance"], "guardian-postgres");
        assert_eq!(snapshots[0].labels["state"], "ok");
        assert!(
            (snapshots[0].value - 2.0).abs() < 0.05,
            "expected ~2.0 hours, got {}",
            snapshots[0].value
        );
    }

    #[tokio::test]
    async fn a_missing_artifact_reports_a_year_and_missing_state() {
        let api = FakeBackups::new(&[(
            "/var/backups/oranpi/bookgraph/graph",
            ".meta.json",
            Ok(None),
        )]);
        let collector = BackupCollector::with_api(
            Box::new(api),
            vec![source(
                "oranpi-bookgraph",
                "/var/backups/oranpi/bookgraph/graph",
                ".meta.json",
            )],
        );

        let snapshots = collector.collect_all().await.expect("collector succeeds");

        assert_eq!(snapshots.len(), 1);
        assert_eq!(snapshots[0].value, NO_ARTIFACT_HOURS);
        assert_eq!(snapshots[0].labels["state"], "missing");
    }

    #[tokio::test]
    async fn an_unreadable_directory_reports_a_year_and_missing_state() {
        let api = FakeBackups::new(&[(
            "/var/backups/guardianrs/postgres",
            ".dump",
            Err("permission denied".to_string()),
        )]);
        let collector = BackupCollector::with_api(
            Box::new(api),
            vec![source(
                "guardian-postgres",
                "/var/backups/guardianrs/postgres",
                ".dump",
            )],
        );

        let snapshots = collector.collect_all().await.expect("collector succeeds");

        assert_eq!(snapshots.len(), 1);
        assert_eq!(snapshots[0].value, NO_ARTIFACT_HOURS);
        assert_eq!(snapshots[0].labels["state"], "missing");
    }

    #[tokio::test]
    async fn every_source_gets_its_own_snapshot_with_its_instance_label() {
        let api = FakeBackups::new(&[
            (
                "/var/backups/guardianrs/postgres",
                ".dump",
                Ok(Some(hours_ago(2))),
            ),
            (
                "/var/backups/oranpi/web_2r/primary",
                ".meta.json",
                Ok(Some(hours_ago(4))),
            ),
        ]);
        let collector = BackupCollector::with_api(
            Box::new(api),
            vec![
                source(
                    "guardian-postgres",
                    "/var/backups/guardianrs/postgres",
                    ".dump",
                ),
                source(
                    "oranpi-web-2r",
                    "/var/backups/oranpi/web_2r/primary",
                    ".meta.json",
                ),
            ],
        );

        let snapshots = collector.collect_all().await.expect("collector succeeds");

        assert_eq!(snapshots.len(), 2);
        assert_eq!(snapshots[0].labels["instance"], "guardian-postgres");
        assert_eq!(snapshots[1].labels["instance"], "oranpi-web-2r");
        assert!(snapshots[0].value < snapshots[1].value);
    }

    #[tokio::test]
    async fn each_source_reports_its_own_age_independently() {
        let api = FakeBackups::new(&[
            ("/var/backups/fresh", ".dump", Ok(Some(hours_ago(1)))),
            ("/var/backups/stale", ".dump", Ok(Some(hours_ago(60)))),
        ]);
        let collector = BackupCollector::with_api(
            Box::new(api),
            vec![
                source("fresh", "/var/backups/fresh", ".dump"),
                source("stale", "/var/backups/stale", ".dump"),
            ],
        );

        let snapshots = collector.collect_all().await.expect("collector succeeds");

        let fresh = snapshots
            .iter()
            .find(|snapshot| snapshot.labels["instance"] == "fresh")
            .expect("fresh source snapshot");
        let stale = snapshots
            .iter()
            .find(|snapshot| snapshot.labels["instance"] == "stale")
            .expect("stale source snapshot");

        assert!((fresh.value - 1.0).abs() < 0.05);
        assert!((stale.value - 60.0).abs() < 0.05);
        assert_eq!(fresh.labels["state"], "ok");
        assert_eq!(stale.labels["state"], "ok");
    }

    #[tokio::test]
    async fn collect_returns_the_first_source() {
        let api = FakeBackups::new(&[(
            "/var/backups/guardianrs/postgres",
            ".dump",
            Ok(Some(hours_ago(2))),
        )]);
        let collector = BackupCollector::with_api(
            Box::new(api),
            vec![source(
                "guardian-postgres",
                "/var/backups/guardianrs/postgres",
                ".dump",
            )],
        );

        let snapshot = collector.collect().await.expect("collector succeeds");

        assert_eq!(snapshot.labels["instance"], "guardian-postgres");
        assert!((snapshot.value - 2.0).abs() < 0.05);
    }
}
