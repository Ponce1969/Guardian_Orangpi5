use std::collections::HashSet;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};

/// Production configuration path installed by `scripts/deploy.sh`.
pub const PROD_CONFIG_PATH: &str = "/opt/guardianrs/guardian.yaml";

/// Production `.env` path paired with `PROD_CONFIG_PATH` (`I3.3`).
pub const PROD_ENV_PATH: &str = "/opt/guardianrs/.env";

/// Local/development configuration path.
pub const DEV_CONFIG_PATH: &str = "configs/guardian.yaml";

/// Local/development `.env` path.
pub const DEV_ENV_PATH: &str = ".env";

/// Default durable state path on production hosts (`/var/lib/guardianrs/state.json`).
pub const DEFAULT_PROD_STATE_PATH: &str = "/var/lib/guardianrs/state.json";

/// Default durable outbox path on production hosts (`/var/lib/guardianrs/outbox.json`).
pub const DEFAULT_PROD_OUTBOX_PATH: &str = "/var/lib/guardianrs/outbox.json";

use serde::Deserialize;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("Failed to read config file {path}: {source}")]
    ReadFailed {
        path: String,
        source: std::io::Error,
    },

    #[error("Failed to parse config file {path}: {details}")]
    ParseFailed { path: String, details: String },

    #[error("Missing required environment variable: {var}")]
    MissingEnv { var: String },

    #[error("Webhook URL was not resolved during config load")]
    WebhookNotResolved,

    #[error("Invalid configuration: {details}")]
    Invalid { details: String },
}

/// Top-level GuardianRS configuration.
///
/// Loaded from a YAML file with secrets sourced from environment variables.
/// No hardcoded values — all operational parameters are externalized.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GuardianConfig {
    pub daemon: DaemonConfig,
    pub thresholds: ThresholdsConfig,
    pub notification: NotificationConfig,
    /// Optional PostgreSQL health probe. An absent section means disabled.
    #[serde(default)]
    pub postgres: PostgresConfig,
    /// Docker monitoring. Reading the daemon socket grants a lot: a member of the
    /// docker group can start a privileged container and own the host, so a
    /// hardened deployment turns it off.
    #[serde(default)]
    pub docker: DockerConfig,
    /// Scheduled maintenance. An absent section means disabled.
    #[serde(default)]
    pub maintenance: MaintenanceConfig,
    /// Daily human liveness digest (`I4.2`). Enabled at `08:00` local time by
    /// default unless explicitly opted out with `digest.enabled: false`.
    #[serde(default)]
    pub digest: DigestConfig,
    /// systemd unit monitoring. An absent section means disabled.
    #[serde(default)]
    pub systemd: SystemdConfig,
    /// HTTP endpoint probes. An absent section means disabled.
    #[serde(default)]
    pub http: HttpConfig,
    /// Backup freshness monitoring. An absent section means disabled.
    #[serde(default)]
    pub backups: BackupsConfig,
}

/// systemd unit monitoring.
///
/// The collector reads `ActiveState` through systemd's D-Bus API, never through a
/// shell: `AGENTS.md` forbids shell execution inside collectors.
#[derive(Debug, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct SystemdConfig {
    /// Whether the systemd collector runs at all.
    #[serde(default)]
    pub enabled: bool,
    /// Units to watch, by unit name (for example `docker.service`).
    #[serde(default)]
    pub units: Vec<String>,
    /// Oneshot units whose `Result` property is watched instead of `ActiveState`.
    ///
    /// A failed oneshot transitions back to `inactive` and its timer stays active,
    /// so `ActiveState` cannot tell a successful run from a failed one.
    #[serde(default)]
    pub result_units: Vec<String>,
}

/// HTTP endpoint probes.
#[derive(Debug, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct HttpConfig {
    /// Whether the HTTP probe collector runs at all.
    #[serde(default)]
    pub enabled: bool,
    /// One entry per endpoint to probe.
    #[serde(default)]
    pub targets: Vec<HttpTargetConfig>,
}

/// One endpoint to probe.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HttpTargetConfig {
    /// What alerts call this endpoint. Unique across targets.
    pub name: String,
    /// Absolute `http://` or `https://` URL. Never copied into a metric label.
    pub url: String,
    /// Status code that means the endpoint is healthy.
    #[serde(default = "default_http_expected_status")]
    pub expected_status: u16,
    /// Deadline for one probe attempt, in seconds.
    #[serde(default = "default_http_timeout_secs")]
    pub timeout_secs: u64,
}

/// Backup freshness monitoring.
///
/// The collector only reads directory metadata: it never dumps, rotates or runs a
/// shell.
#[derive(Debug, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct BackupsConfig {
    /// Whether the backup freshness collector runs at all.
    #[serde(default)]
    pub enabled: bool,
    /// One entry per backup directory to watch.
    #[serde(default)]
    pub sources: Vec<BackupSourceConfig>,
}

/// One backup directory to watch.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BackupSourceConfig {
    /// What alerts call this source. Unique across sources.
    pub name: String,
    /// Absolute directory holding the backup artifacts.
    pub directory: String,
    /// Filename suffix identifying a complete artifact (for example `.dump`).
    pub suffix: String,
}

/// Daily human liveness digest configuration (`I4.2`).
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DigestConfig {
    /// Whether the daily digest is sent. Enabled by default; requires explicit
    /// `enabled: false` to opt out.
    #[serde(default = "default_digest_enabled")]
    pub enabled: bool,
    /// Host-local time of day (`HH:MM`), defaulting to `"08:00"` after the
    /// `03:30`–`03:40` maintenance window closes.
    #[serde(default = "default_digest_daily_at")]
    pub daily_at: String,
}

fn default_digest_enabled() -> bool {
    true
}

fn default_digest_daily_at() -> String {
    "08:00".to_string()
}

/// Status code an HTTP probe expects when the configuration does not say.
fn default_http_expected_status() -> u16 {
    200
}

/// Deadline for one HTTP probe attempt, in seconds.
fn default_http_timeout_secs() -> u64 {
    5
}

/// Default warning level for a systemd unit: transitional, not yet active.
fn default_systemd_unit_warning() -> f64 {
    1.0
}

/// Default critical level for a systemd unit: not active at all.
fn default_systemd_unit_critical() -> f64 {
    2.0
}

/// Default warning for failed HTTP probes. One failed probe out of three is
/// absorbed on purpose, like the PostgreSQL probe.
fn default_http_probe_warning() -> f64 {
    2.0
}

/// Default critical for failed HTTP probes: every probe failed.
fn default_http_probe_critical() -> f64 {
    3.0
}

/// Default warning for backup age in hours: a daily backup runs every 24h, so
/// 26h catches one missed run with a little margin.
fn default_backup_age_warning() -> f64 {
    26.0
}

/// Default critical for backup age in hours: two missed daily runs.
fn default_backup_age_critical() -> f64 {
    50.0
}

impl Default for DigestConfig {
    fn default() -> Self {
        Self {
            enabled: default_digest_enabled(),
            daily_at: default_digest_daily_at(),
        }
    }
}

/// Docker monitoring settings.
///
/// Disabled by default (`I5.1`): reading `/var/run/docker.sock` requires
/// root-equivalent `docker` group membership, so socket access must be opted into
/// explicitly rather than attempted whenever the `docker:` block is absent.
#[derive(Debug, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct DockerConfig {
    /// Whether the Docker collector runs at all.
    #[serde(default)]
    pub enabled: bool,
}

/// Scheduled maintenance, as it appears in the configuration file.
///
/// This is only the shape. Turning it into runnable tasks is the job of
/// `services::maintenance::from_config`, which is the one place allowed to know
/// both the configuration types and the task types.
#[derive(Debug, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct MaintenanceConfig {
    /// Whether the scheduler runs at all.
    #[serde(default)]
    pub enabled: bool,
    /// Where completed runs are recorded, so a restart does not repeat them.
    ///
    /// Absent keeps the record in memory, which means every restart re-runs every
    /// due task and the retention window fills with runs nobody scheduled.
    #[serde(default)]
    pub state_path: Option<String>,
    /// Tasks the scheduler may run.
    #[serde(default)]
    pub tasks: Vec<MaintenanceTaskConfig>,
}

/// One scheduled task.
///
/// The connection (host, port, user and the password variable) comes from the
/// `postgres` block, so a backup names only what is specific to it: the database
/// and where the file goes. Writing the credentials twice would create a second
/// place to keep in sync and a second place to leak.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MaintenanceTaskConfig {
    pub name: String,
    /// The operation to run. Unknown kinds are a startup error, never a silent
    /// skip: a typo must not look like a scheduled backup.
    pub kind: String,
    /// Interval in seconds. Mutually exclusive with `every_hours` and `daily_at`.
    #[serde(default)]
    pub every_secs: Option<u64>,
    /// Interval in hours. Mutually exclusive with the other two.
    #[serde(default)]
    pub every_hours: Option<u64>,
    /// Local time of day, `HH:MM`. Mutually exclusive with the intervals.
    #[serde(default)]
    pub daily_at: Option<String>,
    /// Which entry of `postgres.instances` this task backs up.
    ///
    /// By name, so the connection exists once in the file. A name that is not
    /// declared is a startup error rather than a task that fails at 03:30.
    pub instance: String,
    /// Database to back up, when it differs from the instance's own.
    #[serde(default)]
    pub database: Option<String>,
    /// Directory the dump is written to.
    #[serde(default = "default_destination_dir")]
    pub destination_dir: String,
    /// How many backups to keep, including the one just written.
    #[serde(default = "default_keep_backups")]
    pub keep_backups: usize,
    /// Deadline for the dump.
    #[serde(default = "default_task_timeout_secs")]
    pub timeout_secs: u64,
    /// Window between asking the process group to stop and forcing it.
    #[serde(default = "default_task_grace_secs")]
    pub grace_secs: u64,
    /// Deadline for `pg_restore --list`.
    #[serde(default = "default_verify_timeout_secs")]
    pub verify_timeout_secs: u64,
}

fn default_destination_dir() -> String {
    "/var/backups/guardianrs/postgres".to_string()
}

fn default_keep_backups() -> usize {
    7
}

fn default_task_timeout_secs() -> u64 {
    1800
}

fn default_task_grace_secs() -> u64 {
    30
}

fn default_verify_timeout_secs() -> u64 {
    120
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DaemonConfig {
    /// Seconds between each collection cycle.
    pub poll_interval_secs: u64,
    /// How long after start-up alerts are not evaluated.
    ///
    /// A host that just booted has PostgreSQL containers that are not answering
    /// yet, and reporting them every time trains the operator to ignore the
    /// channel. The window is bounded and it defers evaluation instead of
    /// discarding it, so an outage still present when it ends is reported.
    #[serde(default = "default_startup_grace_secs")]
    pub startup_grace_secs: u64,
}

fn default_startup_grace_secs() -> u64 {
    180
}

/// Default network warning threshold in MB/s.
///
/// Sized for a saturated 1 GbE link (~119 MB/s theoretical), so the warning
/// fires before the link is fully consumed. Override it in the configuration
/// once real traffic is measured.
fn default_network_warning() -> f64 {
    80.0
}

/// Default network critical threshold in MB/s.
fn default_network_critical() -> f64 {
    110.0
}

/// Default warning for unhealthy Docker containers.
///
/// One broken container is worth telling the operator about immediately, so the
/// warning sits at a single container.
fn default_docker_unhealthy_warning() -> f64 {
    1.0
}

/// Default critical for unhealthy Docker containers.
fn default_docker_unhealthy_critical() -> f64 {
    2.0
}

/// Default warning for total Docker disk usage in GB.
///
/// Placeholder sized for a 128 GB root device shared with images, containers,
/// volumes and the build cache. Re-measure it on the target host.
fn default_docker_disk_warning() -> f64 {
    40.0
}

/// Default critical for total Docker disk usage in GB.
fn default_docker_disk_critical() -> f64 {
    80.0
}

/// Default warning for failed PostgreSQL probes.
///
/// Two of three probes failing means the database is mostly unreachable, while
/// a single failure is a transient the retry already absorbed.
fn default_postgres_failures_warning() -> f64 {
    2.0
}

/// Default critical for failed PostgreSQL probes: every probe failed.
fn default_postgres_failures_critical() -> f64 {
    3.0
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ThresholdsConfig {
    /// CPU usage percent that triggers a warning alert.
    pub cpu_warning: f64,
    /// CPU usage percent that triggers a critical alert.
    pub cpu_critical: f64,
    /// Memory usage percent that triggers a warning alert.
    pub memory_warning: f64,
    /// Memory usage percent that triggers a critical alert.
    pub memory_critical: f64,
    /// Disk usage percent that triggers a warning alert.
    pub disk_warning: f64,
    /// Disk usage percent that triggers a critical alert.
    pub disk_critical: f64,
    /// SoC temperature (°C) that triggers a warning alert.
    pub temp_warning: f64,
    /// SoC temperature (°C) that triggers a critical alert.
    pub temp_critical: f64,
    /// Network throughput (MB/s) that triggers a warning alert.
    ///
    /// Defaulted so a configuration written before network monitoring existed
    /// keeps loading unchanged.
    #[serde(default = "default_network_warning")]
    pub network_warning: f64,
    /// Network throughput (MB/s) that triggers a critical alert.
    #[serde(default = "default_network_critical")]
    pub network_critical: f64,
    /// Unhealthy Docker containers that trigger a warning alert.
    ///
    /// A container counts as unhealthy when it reports a failing healthcheck
    /// or is stuck restarting. An `exited` container does not count: a job
    /// that finishes is not an incident.
    #[serde(default = "default_docker_unhealthy_warning")]
    pub docker_unhealthy_warning: f64,
    /// Unhealthy Docker containers that trigger a critical alert.
    #[serde(default = "default_docker_unhealthy_critical")]
    pub docker_unhealthy_critical: f64,
    /// Docker disk usage (GB) that triggers a warning alert.
    #[serde(default = "default_docker_disk_warning")]
    pub docker_disk_warning: f64,
    /// Docker disk usage (GB) that triggers a critical alert.
    #[serde(default = "default_docker_disk_critical")]
    pub docker_disk_critical: f64,
    /// Failed PostgreSQL probes that trigger a warning alert.
    ///
    /// One failed probe out of three is absorbed on purpose: the database still
    /// answered, so it is degraded but alive.
    #[serde(default = "default_postgres_failures_warning")]
    pub postgres_failures_warning: f64,
    /// Failed PostgreSQL probes that trigger a critical alert.
    #[serde(default = "default_postgres_failures_critical")]
    pub postgres_failures_critical: f64,
    /// systemd unit state level that triggers a warning alert.
    #[serde(default = "default_systemd_unit_warning")]
    pub systemd_unit_warning: f64,
    /// systemd unit state level that triggers a critical alert.
    #[serde(default = "default_systemd_unit_critical")]
    pub systemd_unit_critical: f64,
    /// Failed HTTP probes that trigger a warning alert.
    #[serde(default = "default_http_probe_warning")]
    pub http_probe_warning: f64,
    /// Failed HTTP probes that trigger a critical alert.
    #[serde(default = "default_http_probe_critical")]
    pub http_probe_critical: f64,
    /// Age in hours of the newest backup that triggers a warning alert.
    #[serde(default = "default_backup_age_warning")]
    pub backup_age_warning: f64,
    /// Age in hours of the newest backup that triggers a critical alert.
    #[serde(default = "default_backup_age_critical")]
    pub backup_age_critical: f64,
}

/// Default connect timeout for a single probe, in seconds.
///
/// Three failed probes are attempted per cycle, so this bounds the worst case
/// at three times this value and keeps it under the default poll interval.
fn default_postgres_connect_timeout_secs() -> u64 {
    3
}

/// PostgreSQL monitoring configuration.
///
/// The password is never part of the serialized form: each instance carries the
/// *name* of the environment variable that holds it, exactly like the Discord
/// webhook. A configuration file is therefore safe to commit.
#[derive(Debug, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct PostgresConfig {
    /// Whether the PostgreSQL probes run at all.
    #[serde(default)]
    pub enabled: bool,
    /// One entry per database to watch.
    ///
    /// Empty while `enabled` is true is a startup error: it would mean the operator
    /// asked for monitoring and configured nothing to monitor.
    #[serde(default)]
    pub instances: Vec<PostgresInstanceConfig>,
}

/// One database to watch.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PostgresInstanceConfig {
    /// What alerts call this database. Use the project name.
    ///
    /// Unique across instances: two entries sharing a name would produce alerts
    /// nobody can tell apart.
    pub name: String,
    /// Host of the server or container. Explicit, with no default: this decides a
    /// network destination, and an implicit destination is one nobody reviewed.
    pub host: String,
    /// TCP port.
    pub port: u16,
    /// Role used for the probe. It only needs permission to connect.
    pub user: String,
    /// Database the probe connects to.
    pub database: String,
    /// Name of the environment variable holding the password.
    pub password_env: String,
    /// Seconds to wait for a single connection attempt.
    #[serde(default = "default_postgres_connect_timeout_secs")]
    pub connect_timeout_secs: u64,
    /// Resolved password, populated from the environment during config load.
    #[serde(skip)]
    resolved_password: Option<String>,
}

impl std::fmt::Debug for PostgresInstanceConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PostgresInstanceConfig")
            .field("name", &self.name)
            .field("host", &self.host)
            .field("port", &self.port)
            .field("user", &self.user)
            .field("database", &self.database)
            .field("password_env", &self.password_env)
            .field("connect_timeout_secs", &self.connect_timeout_secs)
            .field("resolved_password", &"***")
            .finish()
    }
}

impl PostgresInstanceConfig {
    /// Returns the resolved password.
    ///
    /// # Errors
    ///
    /// Returns [`ConfigError::MissingEnv`] when the password was never resolved.
    /// [`load`] resolves it whenever the PostgreSQL probes are enabled.
    pub fn password(&self) -> Result<&str, ConfigError> {
        self.resolved_password
            .as_deref()
            .ok_or_else(|| ConfigError::MissingEnv {
                var: self.password_env.clone(),
            })
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NotificationConfig {
    pub discord: DiscordConfig,
}

pub struct DiscordConfig {
    /// Whether Discord notifications are enabled.
    pub enabled: bool,
    /// Name of the environment variable holding the webhook URL.
    /// The URL itself is never stored in YAML or code.
    pub webhook_url_env: String,
    /// Optional durable outbox path for queued notifications (`I2.2`).
    pub outbox_path: Option<String>,
    /// Resolved webhook URL, populated from the environment during config load.
    /// Not deserialized from YAML — secrets never touch the config file.
    resolved_webhook_url: Option<String>,
}

impl std::fmt::Debug for DiscordConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DiscordConfig")
            .field("enabled", &self.enabled)
            .field("webhook_url_env", &self.webhook_url_env)
            .field("outbox_path", &self.outbox_path)
            .field("resolved_webhook_url", &"***")
            .finish()
    }
}

impl<'de> Deserialize<'de> for DiscordConfig {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Raw {
            enabled: bool,
            webhook_url_env: String,
            #[serde(default)]
            outbox_path: Option<String>,
        }

        let raw = Raw::deserialize(deserializer)?;
        Ok(DiscordConfig {
            enabled: raw.enabled,
            webhook_url_env: raw.webhook_url_env,
            outbox_path: raw.outbox_path,
            resolved_webhook_url: None,
        })
    }
}

const ALLOWED_DISCORD_HOSTS: &[&str] = &[
    "discord.com",
    "discordapp.com",
    "ptb.discord.com",
    "canary.discord.com",
    "ptb.discordapp.com",
    "canary.discordapp.com",
];

fn validate_daily_at_format(field: &str, raw: &str) -> Result<(u32, u32), ConfigError> {
    let Some((hour_str, minute_str)) = raw.split_once(':') else {
        return Err(ConfigError::Invalid {
            details: format!("{field} {raw:?} must use HH:MM format"),
        });
    };
    let hour_trimmed = hour_str.trim();
    let min_trimmed = minute_str.trim();
    let Ok(hour) = hour_trimmed.parse::<u32>() else {
        return Err(ConfigError::Invalid {
            details: format!("{field} {raw:?} has an invalid hour"),
        });
    };
    let Ok(minute) = min_trimmed.parse::<u32>() else {
        return Err(ConfigError::Invalid {
            details: format!("{field} {raw:?} has an invalid minute"),
        });
    };
    if hour > 23 || minute > 59 {
        return Err(ConfigError::Invalid {
            details: format!("{field} {raw:?} is out of valid 00:00..23:59 range"),
        });
    }
    Ok((hour, minute))
}

fn validate_safe_identifier(field: &str, value: &str) -> Result<(), ConfigError> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Err(ConfigError::Invalid {
            details: format!("{field} must not be empty"),
        });
    }
    if value.contains('/')
        || value.contains('\\')
        || value.contains("..")
        || value.chars().any(char::is_control)
    {
        return Err(ConfigError::Invalid {
            details: format!(
                "{field} {:?} must not contain path separators, '..' or control characters",
                value
            ),
        });
    }
    Ok(())
}

/// Extract the host part of an authority (`user@host:port`, `[::1]:8080`).
fn http_authority_host(authority: &str) -> &str {
    let after_userinfo = authority
        .rsplit_once('@')
        .map(|(_, host)| host)
        .unwrap_or(authority);
    if let Some(bracketed) = after_userinfo.strip_prefix('[') {
        bracketed.split(']').next().unwrap_or("")
    } else {
        after_userinfo.split(':').next().unwrap_or("")
    }
}

/// An HTTP probe target must be an absolute `http://` or `https://` URL with a host.
///
/// The check is deliberately narrow: the URL goes to a request, and a target that
/// only fails at runtime would be a monitor that starts and silently probes nothing.
fn validate_http_target_url(name: &str, raw: &str) -> Result<(), ConfigError> {
    let trimmed = raw.trim();
    if trimmed != raw || raw.chars().any(char::is_whitespace) || raw.chars().any(char::is_control) {
        return Err(ConfigError::Invalid {
            details: format!(
                "http target {name:?}: url must not contain whitespace or control characters"
            ),
        });
    }

    let Some((scheme, rest)) = raw.split_once("://") else {
        return Err(ConfigError::Invalid {
            details: format!("http target {name:?}: url must start with http:// or https://"),
        });
    };

    if !scheme.eq_ignore_ascii_case("http") && !scheme.eq_ignore_ascii_case("https") {
        return Err(ConfigError::Invalid {
            details: format!("http target {name:?}: url scheme {scheme:?} must be http or https"),
        });
    }

    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    if http_authority_host(authority).is_empty() {
        return Err(ConfigError::Invalid {
            details: format!("http target {name:?}: url must name a host"),
        });
    }

    Ok(())
}

fn validate_threshold_pair(
    name: &str,
    warning: f64,
    critical: f64,
    is_percentage: bool,
    allow_negative: bool,
) -> Result<(), ConfigError> {
    if !warning.is_finite() || !critical.is_finite() {
        return Err(ConfigError::Invalid {
            details: format!("{name} thresholds must be finite numbers"),
        });
    }
    if !allow_negative && (warning < 0.0 || critical < 0.0) {
        return Err(ConfigError::Invalid {
            details: format!("{name} thresholds must be non-negative"),
        });
    }
    if is_percentage && (warning > 100.0 || critical > 100.0) {
        return Err(ConfigError::Invalid {
            details: format!("{name} percentage thresholds must not exceed 100"),
        });
    }
    if warning >= critical {
        return Err(ConfigError::Invalid {
            details: format!(
                "{name} warning threshold ({warning}) must be strictly less than critical ({critical})"
            ),
        });
    }
    Ok(())
}

fn validate_thresholds(thresholds: &ThresholdsConfig) -> Result<(), ConfigError> {
    validate_threshold_pair(
        "cpu",
        thresholds.cpu_warning,
        thresholds.cpu_critical,
        true,
        false,
    )?;
    validate_threshold_pair(
        "memory",
        thresholds.memory_warning,
        thresholds.memory_critical,
        true,
        false,
    )?;
    validate_threshold_pair(
        "disk",
        thresholds.disk_warning,
        thresholds.disk_critical,
        true,
        false,
    )?;
    validate_threshold_pair(
        "temperature",
        thresholds.temp_warning,
        thresholds.temp_critical,
        false,
        true,
    )?;
    validate_threshold_pair(
        "network",
        thresholds.network_warning,
        thresholds.network_critical,
        false,
        false,
    )?;
    validate_threshold_pair(
        "docker_unhealthy",
        thresholds.docker_unhealthy_warning,
        thresholds.docker_unhealthy_critical,
        false,
        false,
    )?;
    validate_threshold_pair(
        "docker_disk",
        thresholds.docker_disk_warning,
        thresholds.docker_disk_critical,
        false,
        false,
    )?;
    validate_threshold_pair(
        "postgres_failures",
        thresholds.postgres_failures_warning,
        thresholds.postgres_failures_critical,
        false,
        false,
    )?;
    validate_threshold_pair(
        "systemd_unit",
        thresholds.systemd_unit_warning,
        thresholds.systemd_unit_critical,
        false,
        false,
    )?;
    validate_threshold_pair(
        "http_probe",
        thresholds.http_probe_warning,
        thresholds.http_probe_critical,
        false,
        false,
    )?;
    validate_threshold_pair(
        "backup_age",
        thresholds.backup_age_warning,
        thresholds.backup_age_critical,
        false,
        false,
    )?;
    Ok(())
}

fn validate_discord_webhook_url(raw: &str) -> Result<String, ConfigError> {
    let trimmed = raw.trim();
    let Some(rest) = trimmed.strip_prefix("https://") else {
        return Err(ConfigError::Invalid {
            details: "Discord webhook URL must start with https://".to_string(),
        });
    };

    let Some((host, path_and_query)) = rest.split_once('/') else {
        return Err(ConfigError::Invalid {
            details: "Discord webhook URL is missing its path".to_string(),
        });
    };

    if host.contains('@') {
        return Err(ConfigError::Invalid {
            details: "Discord webhook URL must not contain userinfo (@)".to_string(),
        });
    }

    let host_lower = host.to_ascii_lowercase();
    if !ALLOWED_DISCORD_HOSTS.contains(&host_lower.as_str()) {
        return Err(ConfigError::Invalid {
            details: format!(
                "Discord webhook host {:?} is not an official discord.com/discordapp.com endpoint",
                host
            ),
        });
    }

    let path = path_and_query.split(['?', '#']).next().unwrap_or("");
    let Some(segments) = path.strip_prefix("api/webhooks/") else {
        return Err(ConfigError::Invalid {
            details: "Discord webhook URL path must begin with /api/webhooks/<id>/<token>"
                .to_string(),
        });
    };

    let mut parts = segments.split('/');
    let id = parts.next().unwrap_or("");
    let token = parts.next().unwrap_or("");
    if id.is_empty()
        || token.is_empty()
        || parts.next().is_some()
        || id.chars().any(char::is_whitespace)
        || token.chars().any(char::is_whitespace)
    {
        return Err(ConfigError::Invalid {
            details: "Discord webhook URL must carry non-empty /api/webhooks/<id>/<token> segments"
                .to_string(),
        });
    }

    Ok(trimmed.to_string())
}

/// Load configuration from a YAML file, then resolve secrets from environment variables.
///
/// # Errors
///
/// Returns `ConfigError::ReadFailed` if the file cannot be read.
/// Returns `ConfigError::ParseFailed` if the YAML is invalid.
/// Returns `ConfigError::MissingEnv` if a required environment variable is unset.
pub fn load(path: &str) -> Result<GuardianConfig, ConfigError> {
    let path = Path::new(path);
    let raw = fs::read_to_string(path).map_err(|e| ConfigError::ReadFailed {
        path: path.display().to_string(),
        source: e,
    })?;

    let mut config: GuardianConfig =
        serde_yaml::from_str(&raw).map_err(|e| ConfigError::ParseFailed {
            path: path.display().to_string(),
            details: e.to_string(),
        })?;

    if config.daemon.poll_interval_secs == 0 {
        return Err(ConfigError::Invalid {
            details: "daemon.poll_interval_secs must be greater than zero".to_string(),
        });
    }

    validate_thresholds(&config.thresholds)?;
    validate_daily_at_format("digest.daily_at", &config.digest.daily_at)?;

    // Resolve secrets from environment variables
    if config.notification.discord.enabled {
        let env_var = &config.notification.discord.webhook_url_env;
        let url = env::var(env_var).map_err(|_| ConfigError::MissingEnv {
            var: env_var.clone(),
        })?;
        let validated = validate_discord_webhook_url(&url)?;
        // Store the resolved URL inside the config for internal use.
        // This avoids repeated env lookups during dispatch.
        config.notification.discord.resolved_webhook_url = Some(validated);
    }

    // The password follows the same contract as the webhook: the file carries
    // the variable name, never the value, and a missing variable is an
    // explicit load error rather than a runtime surprise.
    if config.postgres.enabled {
        if config.postgres.instances.is_empty() {
            return Err(ConfigError::Invalid {
                details: "postgres.enabled is true but postgres.instances is empty".to_string(),
            });
        }

        let mut names: HashSet<String> = HashSet::new();

        for instance in &mut config.postgres.instances {
            validate_safe_identifier("postgres instance name", &instance.name)?;
            validate_safe_identifier("postgres instance database", &instance.database)?;
            if instance.connect_timeout_secs == 0 {
                return Err(ConfigError::Invalid {
                    details: format!(
                        "postgres instance {:?}: connect_timeout_secs must be greater than zero",
                        instance.name
                    ),
                });
            }

            if !names.insert(instance.name.clone()) {
                return Err(ConfigError::Invalid {
                    details: format!("postgres instance {:?} is declared twice", instance.name),
                });
            }

            let password =
                env::var(&instance.password_env).map_err(|_| ConfigError::MissingEnv {
                    var: instance.password_env.clone(),
                })?;
            if password.is_empty() {
                return Err(ConfigError::Invalid {
                    details: format!(
                        "postgres instance {:?}: environment variable {} must not be empty",
                        instance.name, instance.password_env
                    ),
                });
            }
            instance.resolved_password = Some(password);
        }
    }

    // Asking for systemd monitoring and naming nothing to watch would start a
    // daemon that reports healthy while the units went unwatched.
    if config.systemd.enabled {
        if config.systemd.units.is_empty() && config.systemd.result_units.is_empty() {
            return Err(ConfigError::Invalid {
                details: "systemd.enabled is true but systemd.units and systemd.result_units are both empty".to_string(),
            });
        }

        let mut seen: HashSet<&str> = HashSet::new();
        for unit in &config.systemd.units {
            validate_safe_identifier("systemd unit", unit)?;
            if !seen.insert(unit.as_str()) {
                return Err(ConfigError::Invalid {
                    details: format!("systemd unit {unit:?} is declared twice"),
                });
            }
        }
        for unit in &config.systemd.result_units {
            validate_safe_identifier("systemd result unit", unit)?;
            if !seen.insert(unit.as_str()) {
                return Err(ConfigError::Invalid {
                    details: format!("systemd result unit {unit:?} is declared twice"),
                });
            }
        }
    }

    if config.http.enabled {
        if config.http.targets.is_empty() {
            return Err(ConfigError::Invalid {
                details: "http.enabled is true but http.targets is empty".to_string(),
            });
        }

        let mut names: HashSet<&str> = HashSet::new();
        for target in &config.http.targets {
            validate_safe_identifier("http target name", &target.name)?;
            if !names.insert(target.name.as_str()) {
                return Err(ConfigError::Invalid {
                    details: format!("http target {:?} is declared twice", target.name),
                });
            }
            validate_http_target_url(&target.name, &target.url)?;
            if !(100..=599).contains(&target.expected_status) {
                return Err(ConfigError::Invalid {
                    details: format!(
                        "http target {:?}: expected_status {} is not an HTTP status code",
                        target.name, target.expected_status
                    ),
                });
            }
            if target.timeout_secs == 0 {
                return Err(ConfigError::Invalid {
                    details: format!(
                        "http target {:?}: timeout_secs must be greater than zero",
                        target.name
                    ),
                });
            }
        }
    }

    if config.backups.enabled {
        if config.backups.sources.is_empty() {
            return Err(ConfigError::Invalid {
                details: "backups.enabled is true but backups.sources is empty".to_string(),
            });
        }

        let mut names: HashSet<&str> = HashSet::new();
        for source in &config.backups.sources {
            validate_safe_identifier("backup source name", &source.name)?;
            if !names.insert(source.name.as_str()) {
                return Err(ConfigError::Invalid {
                    details: format!("backup source {:?} is declared twice", source.name),
                });
            }
            if !source.directory.starts_with('/') || source.directory.chars().any(char::is_control)
            {
                return Err(ConfigError::Invalid {
                    details: format!(
                        "backup source {:?}: directory {:?} must be absolute and free of control characters",
                        source.name, source.directory
                    ),
                });
            }
            if source.suffix.is_empty()
                || source.suffix.contains('/')
                || source.suffix.contains('\\')
                || source.suffix.chars().any(char::is_control)
            {
                return Err(ConfigError::Invalid {
                    details: format!(
                        "backup source {:?}: suffix {:?} must be non-empty and free of path separators and control characters",
                        source.name, source.suffix
                    ),
                });
            }
        }
    }

    // Referential check: a task naming an instance that does not exist would only
    // fail at 03:30, when nobody is awake to read it.
    let mut task_names: HashSet<&str> = HashSet::new();
    for task in &config.maintenance.tasks {
        if !task_names.insert(task.name.as_str()) {
            return Err(ConfigError::Invalid {
                details: format!("maintenance task {:?} is declared twice", task.name),
            });
        }
    }

    if config.maintenance.enabled && !config.maintenance.tasks.is_empty() {
        if !config.postgres.enabled {
            return Err(ConfigError::Invalid {
                details: "maintenance tasks take their connection from postgres.instances, so postgres.enabled must be true".to_string(),
            });
        }

        let declared: HashSet<&str> = config
            .postgres
            .instances
            .iter()
            .map(|instance| instance.name.as_str())
            .collect();

        for task in &config.maintenance.tasks {
            validate_safe_identifier("maintenance task name", &task.name)?;
            if task.destination_dir.trim().is_empty()
                || task.destination_dir.chars().any(char::is_control)
            {
                return Err(ConfigError::Invalid {
                    details: format!(
                        "task {:?}: destination_dir must be non-empty and free of control characters",
                        task.name
                    ),
                });
            }
            if let Some(database) = &task.database {
                validate_safe_identifier("maintenance task database", database)?;
            }
            if !declared.contains(task.instance.as_str()) {
                return Err(ConfigError::Invalid {
                    details: format!(
                        "task {:?}: instance {:?} is not declared in postgres.instances",
                        task.name, task.instance
                    ),
                });
            }
        }
    }

    Ok(config)
}

impl DiscordConfig {
    /// Returns the resolved webhook URL.
    ///
    /// # Errors
    ///
    /// Returns [`ConfigError::WebhookNotResolved`] when the URL was never
    /// resolved. [`load`] resolves it whenever `enabled` is set, so this case
    /// is only reachable through a hand-built configuration.
    pub fn webhook_url(&self) -> Result<&str, ConfigError> {
        self.resolved_webhook_url
            .as_deref()
            .ok_or(ConfigError::WebhookNotResolved)
    }
}

/// Select the `(config_path, env_path)` pair deterministically (`I3.3`).
///
/// When `/opt/guardianrs/guardian.yaml` exists, `.env` resolution is anchored to
/// `/opt/guardianrs/.env` rather than trusting the caller's working directory.
pub fn resolve_startup_files(prod_config_exists: bool) -> (&'static str, &'static str) {
    if prod_config_exists {
        (PROD_CONFIG_PATH, PROD_ENV_PATH)
    } else {
        (DEV_CONFIG_PATH, DEV_ENV_PATH)
    }
}

fn sibling_outbox_path(state_path: &Path) -> PathBuf {
    match state_path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.join("outbox.json"),
        _ => PathBuf::from("outbox.json"),
    }
}

/// Resolve `(state_path, outbox_path)` for maintenance/digest state and Discord
/// delivery spooling (`I2.2`, `I4.2`).
///
/// In production (`is_production == true`), omitted paths default to
/// `/var/lib/guardianrs/state.json` and `/var/lib/guardianrs/outbox.json` even
/// when the `maintenance` block is omitted from YAML. Bare relative filenames
/// such as `"state.json"` map cleanly to `"outbox.json"`.
pub fn resolve_persistence_paths(
    is_production: bool,
    config: &GuardianConfig,
) -> (Option<PathBuf>, Option<PathBuf>) {
    let state_path = config
        .maintenance
        .state_path
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .map(PathBuf::from)
        .or_else(|| is_production.then(|| PathBuf::from(DEFAULT_PROD_STATE_PATH)));

    let outbox_path = config
        .notification
        .discord
        .outbox_path
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .map(PathBuf::from)
        .or_else(|| state_path.as_deref().map(sibling_outbox_path))
        .or_else(|| is_production.then(|| PathBuf::from(DEFAULT_PROD_OUTBOX_PATH)));

    (state_path, outbox_path)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A configuration written before network monitoring existed: it has no
    /// `network_*` thresholds, which is exactly what makes it the backwards
    /// compatibility fixture for deployed files.
    const LEGACY_YAML: &str = r#"
daemon:
  poll_interval_secs: 30
thresholds:
  cpu_warning: 80
  cpu_critical: 95
  memory_warning: 85
  memory_critical: 95
  disk_warning: 80
  disk_critical: 90
  temp_warning: 70
  temp_critical: 80
notification:
  discord:
    enabled: false
    webhook_url_env: DISCORD_WEBHOOK_URL
"#;

    #[test]
    fn parse_minimal_yaml() {
        let config: GuardianConfig = serde_yaml::from_str(LEGACY_YAML).expect("valid YAML");
        assert_eq!(config.daemon.poll_interval_secs, 30);
        assert_eq!(config.thresholds.cpu_warning, 80.0);
        assert!(!config.notification.discord.enabled);
    }

    /// Network thresholds arrived after this fixture was written, so parsing it
    /// unchanged is the backwards compatibility proof for every deployed
    /// configuration that predates network monitoring.
    fn load_from_temp(yaml: &str) -> Result<GuardianConfig, ConfigError> {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static NEXT: AtomicUsize = AtomicUsize::new(0);

        let mut path = std::env::temp_dir();
        path.push(format!(
            "guardian-config-{}-{}.yaml",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::write(&path, yaml).expect("temp config written");

        let result = load(path.to_str().expect("utf-8 temp path"));
        let _ = std::fs::remove_file(&path);
        result
    }

    /// A configuration written before PostgreSQL existed must keep loading, and
    /// the probe must stay off instead of silently enabling itself.
    #[test]
    fn postgres_is_disabled_when_the_section_is_absent() {
        let config: GuardianConfig = serde_yaml::from_str(LEGACY_YAML).expect("legacy parses");

        assert!(!config.postgres.enabled);
        assert!(
            config.postgres.instances.is_empty(),
            "a disabled probe must declare no instances"
        );
    }

    /// The file carries the variable name, never the value, so parsing a
    /// configuration cannot produce a secret.
    #[test]
    fn postgres_yaml_cannot_carry_a_password() {
        let yaml = format!(
            "{LEGACY_YAML}\npostgres:\n  enabled: true\n  instances:\n    - name: principal\n      host: 127.0.0.1\n      port: 5432\n      database: guardian\n      user: guardian\n      password_env: GUARDIAN_UNUSED_PG_VAR\n"
        );

        let config: GuardianConfig = serde_yaml::from_str(&yaml).expect("parses");

        assert!(config.postgres.enabled);
        assert!(
            config.postgres.instances[0].password().is_err(),
            "reading YAML alone must never resolve a secret"
        );
    }

    #[test]
    fn load_resolves_the_postgres_password_from_the_environment() {
        const VAR: &str = "GUARDIAN_TEST_PG_PASSWORD_LOAD";
        std::env::set_var(VAR, "s3cret");

        let yaml = format!("{LEGACY_YAML}\npostgres:\n  enabled: true\n  instances:\n    - name: principal\n      host: 127.0.0.1\n      port: 5432\n      database: guardian\n      user: guardian\n      password_env: {VAR}\n");
        let config = load_from_temp(&yaml).expect("configuration loads");

        assert_eq!(config.postgres.instances[0].password().ok(), Some("s3cret"));

        std::env::remove_var(VAR);
    }

    #[test]
    fn load_fails_when_the_postgres_password_is_missing() {
        let yaml = format!(
            "{LEGACY_YAML}\npostgres:\n  enabled: true\n  instances:\n    - name: principal\n      host: 127.0.0.1\n      port: 5432\n      database: guardian\n      user: guardian\n      password_env: GUARDIAN_SURELY_UNSET_PG_VAR\n"
        );

        let result = load_from_temp(&yaml);

        assert!(
            matches!(result, Err(ConfigError::MissingEnv { .. })),
            "a missing password must fail the load, not the first probe"
        );
    }

    #[test]
    fn network_thresholds_default_when_absent() {
        let config: GuardianConfig = serde_yaml::from_str(LEGACY_YAML).expect("legacy YAML parses");

        assert_eq!(config.thresholds.network_warning, 80.0);
        assert_eq!(config.thresholds.network_critical, 110.0);
    }

    /// An unresolved webhook URL must be reported as a recoverable condition,
    /// never as a panic: AGENTS.md and SPEC_ENGINEERING forbid `unwrap()` and
    /// `expect()` in production code.
    #[test]
    fn webhook_url_unresolved_is_recoverable() {
        let config = DiscordConfig {
            enabled: false,
            webhook_url_env: "DISCORD_WEBHOOK_URL".to_string(),
            outbox_path: None,
            resolved_webhook_url: None,
        };

        let resolved = config.webhook_url();

        assert!(
            matches!(resolved, Err(ConfigError::WebhookNotResolved)),
            "webhook_url() must report the unresolved URL instead of panicking, got {resolved:?}"
        );
    }

    /// Asking for PostgreSQL monitoring and configuring nothing to monitor is an
    /// operator mistake that must stop the daemon, not a no-op that reports healthy
    /// monitoring forever.
    #[test]
    fn postgres_enabled_with_no_instances_is_rejected() {
        let yaml = format!(
            "{LEGACY_YAML}
postgres:
  enabled: true
  instances: []
"
        );

        let error = load_from_temp(&yaml).expect_err("no instances must be fatal");

        assert!(
            error.to_string().contains("instances"),
            "error was: {error}"
        );
    }

    /// Two instances sharing a name would produce alerts nobody can tell apart.
    #[test]
    fn duplicate_instance_names_are_rejected() {
        const VAR: &str = "GUARDIAN_TEST_DUPLICATE_PG";
        std::env::set_var(VAR, "s3cret");

        let yaml = format!(
            "{LEGACY_YAML}
postgres:
  enabled: true
  instances:
    - name: proyecto
      host: 127.0.0.1
      port: 5432
      database: uno
      user: guardian
      password_env: {VAR}
    - name: proyecto
      host: 127.0.0.1
      port: 5433
      database: dos
      user: guardian
      password_env: {VAR}
"
        );

        let error = load_from_temp(&yaml).expect_err("a duplicate name must be fatal");

        assert!(error.to_string().contains("twice"), "error was: {error}");

        std::env::remove_var(VAR);
    }

    #[test]
    fn duplicate_maintenance_task_names_are_rejected() {
        const VAR: &str = "GUARDIAN_TEST_DUPLICATE_TASK";
        std::env::set_var(VAR, "s3cret");

        let yaml = format!(
            "{LEGACY_YAML}
postgres:
  enabled: true
  instances:
    - name: auditor
      host: 127.0.0.1
      port: 5432
      database: auditor
      user: guardian
      password_env: {VAR}
maintenance:
  enabled: true
  tasks:
    - name: nightly
      kind: postgres_backup
      daily_at: '03:30'
      instance: auditor
    - name: nightly
      kind: postgres_backup
      daily_at: '03:40'
      instance: auditor
"
        );

        let error = load_from_temp(&yaml).expect_err("duplicate task names must be fatal");

        assert!(error.to_string().contains("twice"), "error was: {error}");

        std::env::remove_var(VAR);
    }

    /// A maintenance task whose instance nobody declared would only fail at 03:30,
    /// when nobody is awake to read the error.
    #[test]
    fn a_task_naming_an_undeclared_instance_is_rejected() {
        const VAR: &str = "GUARDIAN_TEST_TASK_INSTANCE_PG";
        std::env::set_var(VAR, "s3cret");

        let yaml = format!(
            "{LEGACY_YAML}
postgres:
  enabled: true
  instances:
    - name: auditor
      host: 127.0.0.1
      port: 5432
      database: auditor
      user: guardian
      password_env: {VAR}
maintenance:
  enabled: true
  tasks:
    - name: nocturno
      kind: postgres_backup
      daily_at: '03:30'
      instance: fantasma
"
        );

        let error = load_from_temp(&yaml).expect_err("an undeclared instance must be fatal");

        assert!(error.to_string().contains("fantasma"), "error was: {error}");

        std::env::remove_var(VAR);
    }

    /// A misspelled key under `maintenance` used to be swallowed: the daemon logged
    /// "Maintenance scheduled" and ran no backups at all, for as long as nobody looked.
    #[test]
    fn a_misspelled_maintenance_key_is_a_parse_error() {
        let yaml = format!(
            "{LEGACY_YAML}
maintenance:
  enabled: true
  task:
    - name: backup
      kind: postgres_backup
      daily_at: \"03:30\"
      database: db
"
        );

        let error = serde_yaml::from_str::<GuardianConfig>(&yaml)
            .expect_err("a misspelled tasks key must not be ignored");
        let message = error.to_string();

        assert!(
            message.contains("task"),
            "the error must name the offending key, got: {message}"
        );
    }

    #[test]
    fn docker_collector_is_disabled_by_default_when_omitted() {
        let config: GuardianConfig = serde_yaml::from_str(LEGACY_YAML).expect("legacy YAML parses");

        assert!(
            !config.docker.enabled,
            "omitting docker must default to disabled rather than probing the socket"
        );
    }

    #[test]
    fn debug_output_redacts_webhook_url_and_postgres_passwords() {
        const WEBHOOK_VAR: &str = "GUARDIAN_TEST_REDACT_WEBHOOK";
        const PG_VAR: &str = "GUARDIAN_TEST_REDACT_PG_PASS";
        const SECRET_URL: &str = "https://discord.com/api/webhooks/123456/super-secret-token";
        const SECRET_PASS: &str = "ultra-secret-pg-password";

        std::env::set_var(WEBHOOK_VAR, SECRET_URL);
        std::env::set_var(PG_VAR, SECRET_PASS);

        let yaml = format!(
            r#"
daemon:
  poll_interval_secs: 30
thresholds:
  cpu_warning: 80
  cpu_critical: 95
  memory_warning: 85
  memory_critical: 95
  disk_warning: 80
  disk_critical: 90
  temp_warning: 70
  temp_critical: 80
notification:
  discord:
    enabled: true
    webhook_url_env: {WEBHOOK_VAR}
postgres:
  enabled: true
  instances:
    - name: auditor
      host: 127.0.0.1
      port: 5432
      database: auditor_familiar
      user: guardian
      password_env: {PG_VAR}
"#
        );

        let config = load_from_temp(&yaml).expect("valid config");
        let rendered = format!("{config:?}");

        std::env::remove_var(WEBHOOK_VAR);
        std::env::remove_var(PG_VAR);

        assert!(
            !rendered.contains(SECRET_URL) && !rendered.contains("super-secret-token"),
            "Debug leaked webhook URL: {rendered}"
        );
        assert!(
            !rendered.contains(SECRET_PASS),
            "Debug leaked Postgres password: {rendered}"
        );
        assert!(rendered.contains("auditor"));
    }

    #[test]
    fn zero_poll_interval_is_rejected() {
        let yaml = LEGACY_YAML.replace("poll_interval_secs: 30", "poll_interval_secs: 0");

        let error = load_from_temp(&yaml).expect_err("zero poll interval panics tokio::time");

        assert!(
            error.to_string().contains("poll_interval_secs"),
            "error was: {error}"
        );
    }

    #[test]
    fn inverted_or_non_finite_thresholds_are_rejected() {
        let inverted = LEGACY_YAML
            .replace("cpu_warning: 80", "cpu_warning: 95")
            .replace("cpu_critical: 95", "cpu_critical: 80");
        assert!(load_from_temp(&inverted).is_err());

        let over_hundred = LEGACY_YAML.replace("disk_critical: 90", "disk_critical: 120");
        assert!(load_from_temp(&over_hundred).is_err());

        let nan_yaml = LEGACY_YAML.replace("memory_warning: 85", "memory_warning: .nan");
        assert!(load_from_temp(&nan_yaml).is_err());
    }

    #[test]
    fn path_separators_in_database_or_instance_are_rejected() {
        const VAR: &str = "GUARDIAN_TEST_PATH_SAFE_PG";
        std::env::set_var(VAR, "s3cret");

        let traversal_db = format!(
            "{LEGACY_YAML}\npostgres:\n  enabled: true\n  instances:\n    - name: auditor\n      host: 127.0.0.1\n      port: 5432\n      database: ../etc/passwd\n      user: guardian\n      password_env: {VAR}\n"
        );
        assert!(load_from_temp(&traversal_db).is_err());

        let slash_instance = format!(
            "{LEGACY_YAML}\npostgres:\n  enabled: true\n  instances:\n    - name: bad/name\n      host: 127.0.0.1\n      port: 5432\n      database: auditor\n      user: guardian\n      password_env: {VAR}\n"
        );
        assert!(load_from_temp(&slash_instance).is_err());

        std::env::remove_var(VAR);
    }

    #[test]
    fn webhook_url_rejects_non_https_or_foreign_hosts() {
        const VAR: &str = "GUARDIAN_TEST_WEBHOOK_VALIDATION";
        let enabled_yaml = LEGACY_YAML.replace(
            "enabled: false\n    webhook_url_env: DISCORD_WEBHOOK_URL",
            &format!("enabled: true\n    webhook_url_env: {VAR}"),
        );

        for invalid in [
            "http://discord.com/api/webhooks/123/token",
            "https://evil.example.com/api/webhooks/123/token",
            "https://discord.com/api/webhooks/123/",
            "https://discord.com/other/path",
            "https://user:secret@discord.com/api/webhooks/123/token",
        ] {
            std::env::set_var(VAR, invalid);
            let err = load_from_temp(&enabled_yaml)
                .expect_err(&format!("expected invalid webhook URL {invalid:?} to fail"));
            assert!(
                !err.to_string().contains("secret"),
                "webhook URL validation error must never echo userinfo secrets: {err}"
            );
        }

        std::env::set_var(
            VAR,
            "  https://discord.com/api/webhooks/123456789/valid-token  ",
        );
        let loaded = load_from_temp(&enabled_yaml).expect("valid Discord webhook URL loads");
        assert_eq!(
            loaded.notification.discord.webhook_url().ok(),
            Some("https://discord.com/api/webhooks/123456789/valid-token")
        );

        std::env::remove_var(VAR);
    }

    #[test]
    fn invalid_digest_daily_at_is_rejected() {
        for bad in ["25:00", "invalid", "08:60", ""] {
            let yaml = format!("{LEGACY_YAML}\ndigest:\n  enabled: true\n  daily_at: {bad:?}\n");
            let err = load_from_temp(&yaml).expect_err("invalid digest.daily_at must fail load");
            assert!(
                err.to_string().contains("digest.daily_at"),
                "error must name digest.daily_at for {bad:?}, got: {err}"
            );
        }
    }

    #[test]
    fn negative_non_temperature_thresholds_are_rejected() {
        let neg_cpu = LEGACY_YAML.replace("cpu_warning: 80", "cpu_warning: -5");
        let err = load_from_temp(&neg_cpu).expect_err("negative cpu_warning must fail");
        assert!(err.to_string().contains("non-negative"), "error was: {err}");

        // Ambient/board temperature sensors in cold rooms may legitimately use negative bounds.
        let neg_temp = LEGACY_YAML
            .replace("temp_warning: 70", "temp_warning: -10")
            .replace("temp_critical: 80", "temp_critical: 50");
        assert!(load_from_temp(&neg_temp).is_ok());
    }

    #[test]
    fn startup_and_persistence_paths_resolve_deterministically() {
        assert_eq!(
            resolve_startup_files(true),
            ("/opt/guardianrs/guardian.yaml", "/opt/guardianrs/.env")
        );
        assert_eq!(
            resolve_startup_files(false),
            ("configs/guardian.yaml", ".env")
        );

        // 1. Omitted `maintenance` block in production defaults both paths to /var/lib/guardianrs.
        let omitted: GuardianConfig = serde_yaml::from_str(LEGACY_YAML).expect("parses");
        assert_eq!(
            resolve_persistence_paths(true, &omitted),
            (
                Some(PathBuf::from("/var/lib/guardianrs/state.json")),
                Some(PathBuf::from("/var/lib/guardianrs/outbox.json"))
            )
        );
        assert_eq!(resolve_persistence_paths(false, &omitted), (None, None));

        // 2. Bare relative `"state.json"` whose `.parent()` is `Some("")` maps to `"outbox.json"`.
        let mut bare_state: GuardianConfig = serde_yaml::from_str(LEGACY_YAML).expect("parses");
        bare_state.maintenance.state_path = Some("state.json".to_string());
        assert_eq!(
            resolve_persistence_paths(false, &bare_state),
            (
                Some(PathBuf::from("state.json")),
                Some(PathBuf::from("outbox.json"))
            )
        );

        // 3. Explicit `discord.outbox_path` overrides sibling derivation.
        bare_state.notification.discord.outbox_path = Some("/custom/outbox.json".to_string());
        assert_eq!(
            resolve_persistence_paths(true, &bare_state),
            (
                Some(PathBuf::from("state.json")),
                Some(PathBuf::from("/custom/outbox.json"))
            )
        );
    }

    #[test]
    fn empty_postgres_password_or_destination_dir_is_rejected() {
        const VAR: &str = "GUARDIAN_TEST_EMPTY_PG_PASS";
        std::env::set_var(VAR, "");

        let empty_pass_yaml = format!(
            "{LEGACY_YAML}\npostgres:\n  enabled: true\n  instances:\n    - name: nutrition\n      host: 127.0.0.1\n      port: 5438\n      database: nutrition_udelar\n      user: nutrition_app\n      password_env: {VAR}\n"
        );
        let pass_err = load_from_temp(&empty_pass_yaml).expect_err("empty PG password must fail");
        assert!(
            pass_err.to_string().contains("must not be empty"),
            "error was: {pass_err}"
        );

        std::env::set_var(VAR, "s3cret");
        let empty_dir_yaml = format!(
            "{LEGACY_YAML}\npostgres:\n  enabled: true\n  instances:\n    - name: nutrition\n      host: 127.0.0.1\n      port: 5438\n      database: nutrition_udelar\n      user: nutrition_app\n      password_env: {VAR}\nmaintenance:\n  enabled: true\n  tasks:\n    - name: nutrition_nightly\n      kind: postgres_backup\n      daily_at: '03:45'\n      instance: nutrition\n      destination_dir: '   '\n"
        );
        let dir_err = load_from_temp(&empty_dir_yaml).expect_err("blank destination_dir must fail");
        assert!(
            dir_err.to_string().contains("destination_dir"),
            "error was: {dir_err}"
        );

        std::env::remove_var(VAR);
    }

    #[test]
    fn systemd_enabled_without_units_is_rejected() {
        let yaml = format!("{LEGACY_YAML}\nsystemd:\n  enabled: true\n  units: []\n");

        let error = load_from_temp(&yaml).expect_err("empty systemd.units must be fatal");

        assert!(error.to_string().contains("units"), "error was: {error}");
    }

    #[test]
    fn systemd_enabled_with_both_unit_lists_empty_is_rejected() {
        let yaml =
            format!("{LEGACY_YAML}\nsystemd:\n  enabled: true\n  units: []\n  result_units: []\n");

        let error = load_from_temp(&yaml).expect_err("both unit lists empty must be fatal");

        assert!(
            error.to_string().contains("result_units") && error.to_string().contains("units"),
            "error was: {error}"
        );
    }

    #[test]
    fn systemd_enabled_with_only_result_units_is_accepted() {
        let yaml = format!(
            "{LEGACY_YAML}\nsystemd:\n  enabled: true\n  result_units:\n    - oranpi-backup-prune.service\n"
        );

        let config = load_from_temp(&yaml).expect("only result units is a valid config");

        assert!(config.systemd.enabled);
        assert!(config.systemd.units.is_empty());
        assert_eq!(
            config.systemd.result_units,
            vec!["oranpi-backup-prune.service".to_string()]
        );
    }

    #[test]
    fn duplicate_systemd_units_are_rejected() {
        let yaml = format!(
            "{LEGACY_YAML}\nsystemd:\n  enabled: true\n  units:\n    - docker.service\n    - docker.service\n"
        );

        let error = load_from_temp(&yaml).expect_err("a duplicate unit must be fatal");

        assert!(error.to_string().contains("twice"), "error was: {error}");
    }

    #[test]
    fn duplicate_systemd_unit_across_lists_is_rejected() {
        let yaml = format!(
            "{LEGACY_YAML}\nsystemd:\n  enabled: true\n  units:\n    - oranpi-backup.service\n  result_units:\n    - oranpi-backup.service\n"
        );

        let error = load_from_temp(&yaml).expect_err("a unit in both lists must be fatal");

        assert!(error.to_string().contains("twice"), "error was: {error}");
    }

    #[test]
    fn duplicate_systemd_result_units_are_rejected() {
        let yaml = format!(
            "{LEGACY_YAML}\nsystemd:\n  enabled: true\n  result_units:\n    - oranpi-backup.service\n    - oranpi-backup.service\n"
        );

        let error = load_from_temp(&yaml).expect_err("a duplicate result unit must be fatal");

        assert!(error.to_string().contains("twice"), "error was: {error}");
    }

    #[test]
    fn http_enabled_without_targets_is_rejected() {
        let yaml = format!("{LEGACY_YAML}\nhttp:\n  enabled: true\n  targets: []\n");

        let error = load_from_temp(&yaml).expect_err("empty http.targets must be fatal");

        assert!(error.to_string().contains("targets"), "error was: {error}");
    }

    #[test]
    fn duplicate_http_target_names_are_rejected() {
        let yaml = format!(
            "{LEGACY_YAML}\nhttp:\n  enabled: true\n  targets:\n    - name: app\n      url: \"http://127.0.0.1:8550/\"\n    - name: app\n      url: \"http://127.0.0.1:8552/\"\n"
        );

        let error = load_from_temp(&yaml).expect_err("a duplicate target name must be fatal");

        assert!(error.to_string().contains("twice"), "error was: {error}");
    }

    #[test]
    fn http_target_urls_without_http_scheme_or_host_are_rejected() {
        for invalid in ["ftp://x/", "http://", "127.0.0.1:8550/health"] {
            let yaml = format!(
                "{LEGACY_YAML}\nhttp:\n  enabled: true\n  targets:\n    - name: bad\n      url: {invalid:?}\n"
            );

            let error =
                load_from_temp(&yaml).expect_err(&format!("url {invalid:?} must fail the load"));

            assert!(
                error.to_string().contains("url"),
                "error must mention the url for {invalid:?}, got: {error}"
            );
        }
    }

    #[test]
    fn http_expected_status_outside_http_range_is_rejected() {
        for status in [99, 600] {
            let yaml = format!(
                "{LEGACY_YAML}\nhttp:\n  enabled: true\n  targets:\n    - name: app\n      url: \"http://127.0.0.1:8550/\"\n      expected_status: {status}\n"
            );

            let error =
                load_from_temp(&yaml).expect_err("an out-of-range expected_status must be fatal");

            assert!(
                error.to_string().contains("expected_status"),
                "error was: {error}"
            );
        }
    }

    #[test]
    fn http_zero_timeout_is_rejected() {
        let yaml = format!(
            "{LEGACY_YAML}\nhttp:\n  enabled: true\n  targets:\n    - name: app\n      url: \"http://127.0.0.1:8550/\"\n      timeout_secs: 0\n"
        );

        let error = load_from_temp(&yaml).expect_err("timeout_secs: 0 must be fatal");

        assert!(
            error.to_string().contains("timeout_secs"),
            "error was: {error}"
        );
    }

    #[test]
    fn systemd_and_http_blocks_load_and_default_the_optional_fields() {
        let yaml = format!(
            "{LEGACY_YAML}\nsystemd:\n  enabled: true\n  units:\n    - docker.service\nhttp:\n  enabled: true\n  targets:\n    - name: auditor-app\n      url: \"http://127.0.0.1:8550/\"\n"
        );

        let config = load_from_temp(&yaml).expect("valid systemd and http blocks load");

        assert!(config.systemd.enabled);
        assert_eq!(config.systemd.units, vec!["docker.service".to_string()]);
        assert!(config.http.enabled);
        assert_eq!(config.http.targets.len(), 1);
        let target = &config.http.targets[0];
        assert_eq!(target.name, "auditor-app");
        assert_eq!(target.url, "http://127.0.0.1:8550/");
        assert_eq!(target.expected_status, 200);
        assert_eq!(target.timeout_secs, 5);
    }

    #[test]
    fn backups_enabled_without_sources_is_rejected() {
        let yaml = format!("{LEGACY_YAML}\nbackups:\n  enabled: true\n  sources: []\n");

        let error = load_from_temp(&yaml).expect_err("empty backups.sources must be fatal");

        assert!(error.to_string().contains("sources"), "error was: {error}");
    }

    #[test]
    fn duplicate_backup_source_names_are_rejected() {
        let yaml = format!(
            "{LEGACY_YAML}\nbackups:\n  enabled: true\n  sources:\n    - name: guardian-postgres\n      directory: /var/backups/guardianrs/postgres\n      suffix: .dump\n    - name: guardian-postgres\n      directory: /var/backups/other\n      suffix: .dump\n"
        );

        let error = load_from_temp(&yaml).expect_err("a duplicate source name must be fatal");

        assert!(error.to_string().contains("twice"), "error was: {error}");
    }

    #[test]
    fn a_relative_backup_directory_is_rejected() {
        let yaml = format!(
            "{LEGACY_YAML}\nbackups:\n  enabled: true\n  sources:\n    - name: guardian-postgres\n      directory: var/backups/guardianrs/postgres\n      suffix: .dump\n"
        );

        let error = load_from_temp(&yaml).expect_err("a relative directory must be fatal");

        assert!(
            error.to_string().contains("directory"),
            "error was: {error}"
        );
    }

    #[test]
    fn an_empty_backup_suffix_is_rejected() {
        let yaml = format!(
            "{LEGACY_YAML}\nbackups:\n  enabled: true\n  sources:\n    - name: guardian-postgres\n      directory: /var/backups/guardianrs/postgres\n      suffix: ''\n"
        );

        let error = load_from_temp(&yaml).expect_err("an empty suffix must be fatal");

        assert!(error.to_string().contains("suffix"), "error was: {error}");
    }

    #[test]
    fn backup_suffix_with_path_separator_is_rejected() {
        let yaml = format!(
            "{LEGACY_YAML}\nbackups:\n  enabled: true\n  sources:\n    - name: guardian-postgres\n      directory: /var/backups/guardianrs/postgres\n      suffix: ../.dump\n"
        );

        let error =
            load_from_temp(&yaml).expect_err("a suffix with a path separator must be fatal");

        assert!(error.to_string().contains("suffix"), "error was: {error}");
    }

    #[test]
    fn backups_block_loads_and_defaults_the_thresholds() {
        let yaml = format!(
            "{LEGACY_YAML}\nbackups:\n  enabled: true\n  sources:\n    - name: guardian-postgres\n      directory: /var/backups/guardianrs/postgres\n      suffix: .dump\n"
        );

        let config = load_from_temp(&yaml).expect("a valid backups block loads");

        assert!(config.backups.enabled);
        assert_eq!(config.backups.sources.len(), 1);
        let source = &config.backups.sources[0];
        assert_eq!(source.name, "guardian-postgres");
        assert_eq!(source.directory, "/var/backups/guardianrs/postgres");
        assert_eq!(source.suffix, ".dump");
        assert_eq!(config.thresholds.backup_age_warning, 26.0);
        assert_eq!(config.thresholds.backup_age_critical, 50.0);
    }

    #[test]
    fn inverted_backup_age_thresholds_are_rejected() {
        let yaml = LEGACY_YAML.replace(
            "  temp_critical: 80",
            "  temp_critical: 80\n  backup_age_warning: 60\n  backup_age_critical: 50",
        );

        let error = load_from_temp(&yaml).expect_err("inverted backup age thresholds must fail");

        assert!(
            error.to_string().contains("backup_age"),
            "error was: {error}"
        );
    }
}
