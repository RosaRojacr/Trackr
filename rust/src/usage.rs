use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use rusqlite::{Connection, params};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use tokio::sync::{Mutex, mpsc, oneshot, watch};

use crate::{model_catalog::omp_command, store::StoreError, types::ValidationError};

const POLL_MS: u64 = 60_000;
const RETRY_MS: u64 = 15_000;
const MAX_AGE_MS: u64 = 90_000;
const CLOCK_SKEW_MS: u64 = 5_000;
const CHECKING: &str = "Checking provider quota before dispatch.";
const INCOMPLETE: &str =
    "Quota reports are incomplete or invalid; previous observations are retained.";
const STALE: &str = "Provider quota observations are stale; waiting for a fresh report.";
const NO_QUOTAS: &str =
    "No supported 5-hour or weekly guard windows are reported by the authenticated providers.";

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct UsageGuardPolicy {
    pub enabled: bool,
    #[cfg_attr(feature = "openapi", schemars(range(min = 1, max = 100)))]
    pub five_hour_percent: u8,
    #[cfg_attr(feature = "openapi", schemars(range(min = 1, max = 100)))]
    pub weekly_percent: u8,
}

impl Default for UsageGuardPolicy {
    fn default() -> Self {
        Self {
            enabled: true,
            five_hour_percent: 95,
            weekly_percent: 95,
        }
    }
}

impl UsageGuardPolicy {
    pub fn validate(&self) -> Result<(), ValidationError> {
        if !(1..=100).contains(&self.five_hour_percent) || !(1..=100).contains(&self.weekly_percent)
        {
            return Err(ValidationError::new(
                "Usage thresholds must be integers from 1 through 100.",
            ));
        }
        Ok(())
    }

    fn threshold(&self, window: UsageWindowKind) -> f64 {
        match window {
            UsageWindowKind::FiveHour => self.five_hour_percent.into(),
            UsageWindowKind::Weekly => self.weekly_percent.into(),
            UsageWindowKind::Other => f64::INFINITY,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum UsageWindowKind {
    FiveHour,
    Weekly,
    /// Reported provider window outside the two configurable guard policies.
    Other,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct UsageWindow {
    pub provider: String,
    /// Domain-separated hash; never a provider account ID, email, or token.
    pub account: String,
    /// Independent provider quota bucket, hashed without retaining raw scope IDs.
    pub scope: String,
    pub window: UsageWindowKind,
    pub used_percent: f64,
    pub reset_at_ms: Option<u64>,
    /// Reported duration only; absent in legacy observations and unknown windows.
    #[serde(default)]
    pub duration_ms: Option<u64>,
    #[serde(default)]
    pub window_label: Option<String>,
    #[serde(default)]
    pub limit_label: Option<String>,
    /// OMP may report an incremental regeneration rather than a full reset.
    #[serde(default)]
    pub reset_label: Option<String>,
    pub observed_at_ms: u64,
    pub blocking: bool,
}

impl UsageWindow {
    /// Elapsed share of a reported reset interval, never a guessed duration.
    pub fn elapsed_fraction(&self, now: u64) -> Option<f64> {
        if self
            .reset_label
            .as_deref()
            .is_some_and(|label| label != "resets")
        {
            return None;
        }
        let duration = self.duration_ms.filter(|duration| *duration > 0)?;
        let start = self.reset_at_ms?.checked_sub(duration)?;
        Some((now.saturating_sub(start) as f64 / duration as f64).min(1.0))
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(schemars::JsonSchema))]
pub struct UsageStatus {
    pub policy: UsageGuardPolicy,
    pub paused: bool,
    pub checked_at_ms: Option<u64>,
    pub next_check_at_ms: Option<u64>,
    pub resume_at_ms: Option<u64>,
    pub windows: Vec<UsageWindow>,
    pub error: Option<String>,
}

#[derive(Clone)]
pub struct UsageGuard {
    receiver: watch::Receiver<UsageStatus>,
}

impl UsageGuard {
    pub fn from_receiver(receiver: watch::Receiver<UsageStatus>) -> Self {
        Self { receiver }
    }

    /// Explicit injection for tests or execution without a production monitor.
    pub fn disabled() -> Self {
        let (_, receiver) = watch::channel(UsageStatus {
            policy: UsageGuardPolicy {
                enabled: false,
                ..UsageGuardPolicy::default()
            },
            ..UsageStatus::default()
        });
        Self::from_receiver(receiver)
    }

    pub fn snapshot(&self) -> UsageStatus {
        self.receiver.borrow().clone()
    }

    pub fn subscribe(&self) -> watch::Receiver<UsageStatus> {
        self.receiver.clone()
    }

    pub async fn wait_available(&self) -> Duration {
        let mut receiver = self.subscribe();
        let mut started = None;
        loop {
            if !receiver.borrow_and_update().paused {
                return started.map_or(Duration::ZERO, |start: Instant| start.elapsed());
            }
            started.get_or_insert_with(Instant::now);
            if receiver.changed().await.is_err() {
                // Losing a monitor is not permission to spend quota. Callers can
                // still select their own cancellation around this wait.
                std::future::pending::<()>().await;
            }
        }
    }
}

struct PolicyUpdate {
    policy: UsageGuardPolicy,
    reply: oneshot::Sender<Result<UsageStatus, StoreError>>,
}

struct MonitorInner {
    receiver: watch::Receiver<UsageStatus>,
    updates: mpsc::UnboundedSender<PolicyUpdate>,
    stop: watch::Sender<bool>,
    worker: Mutex<Option<tokio::task::JoinHandle<()>>>,
}

impl Drop for MonitorInner {
    fn drop(&mut self) {
        self.stop.send_replace(true);
    }
}

#[derive(Clone)]
pub struct UsageMonitor {
    inner: Arc<MonitorInner>,
}

impl UsageMonitor {
    pub fn start(database: PathBuf, workdir: PathBuf) -> Self {
        let mut status = load(&database).unwrap_or_else(|_| UsageStatus {
            paused: true,
            error: Some("Could not load persisted usage policy; dispatch is held.".into()),
            ..UsageStatus::default()
        });
        if status.policy.enabled {
            status.paused = true;
            status.error.get_or_insert_with(|| CHECKING.into());
            status.next_check_at_ms = Some(now_ms());
        } else {
            status.paused = false;
            status.next_check_at_ms = None;
        }
        recalculate_windows(&mut status);
        let (sender, receiver) = watch::channel(status);
        let (updates, update_rx) = mpsc::unbounded_channel();
        let (stop, stop_rx) = watch::channel(false);
        let worker = tokio::spawn(monitor(database, workdir, sender, update_rx, stop_rx));
        Self {
            inner: Arc::new(MonitorInner {
                receiver,
                updates,
                stop,
                worker: Mutex::new(Some(worker)),
            }),
        }
    }

    pub fn gate(&self) -> UsageGuard {
        UsageGuard::from_receiver(self.inner.receiver.clone())
    }

    pub fn state(&self) -> UsageStatus {
        self.inner.receiver.borrow().clone()
    }

    pub async fn set_policy(&self, policy: UsageGuardPolicy) -> Result<UsageStatus, StoreError> {
        policy.validate()?;
        let (reply, response) = oneshot::channel();
        self.inner
            .updates
            .send(PolicyUpdate { policy, reply })
            .map_err(|_| stopped())?;
        response.await.map_err(|_| stopped())?
    }

    pub async fn shutdown(&self) {
        self.inner.stop.send_replace(true);
        let mut worker = self.inner.worker.lock().await;
        if let Some(worker) = worker.take() {
            let _ = worker.await;
        }
    }
}

fn stopped() -> StoreError {
    StoreError::Conflict("The usage monitor has stopped.".into())
}

pub fn initialize(connection: &Connection) -> Result<(), StoreError> {
    connection.execute_batch(
        "CREATE TABLE IF NOT EXISTS usage_guard (
            id INTEGER PRIMARY KEY CHECK (id = 1),
            enabled INTEGER NOT NULL CHECK (enabled IN (0, 1)),
            five_hour_percent INTEGER NOT NULL CHECK (five_hour_percent BETWEEN 1 AND 100),
            weekly_percent INTEGER NOT NULL CHECK (weekly_percent BETWEEN 1 AND 100),
            windows_json TEXT NOT NULL DEFAULT '[]',
            checked_at_ms INTEGER
        );
        INSERT OR IGNORE INTO usage_guard(id, enabled, five_hour_percent, weekly_percent)
            VALUES (1, 1, 95, 95);",
    )?;
    Ok(())
}

fn connect(database: &Path) -> Result<Connection, StoreError> {
    let connection = Connection::open(database)?;
    connection.busy_timeout(Duration::from_secs(5))?;
    Ok(connection)
}

pub(crate) fn save_policy(database: &Path, policy: &UsageGuardPolicy) -> Result<(), StoreError> {
    policy.validate()?;
    let changed = connect(database)?.execute(
        "UPDATE usage_guard SET enabled=?1, five_hour_percent=?2, weekly_percent=?3 WHERE id=1",
        params![
            policy.enabled,
            policy.five_hour_percent,
            policy.weekly_percent
        ],
    )?;
    if changed != 1 {
        return Err(StoreError::Conflict(
            "Usage policy storage is not initialized.".into(),
        ));
    }
    Ok(())
}

fn save_observations(database: &Path, status: &UsageStatus) -> Result<(), StoreError> {
    let windows = serde_json::to_string(&status.windows)
        .map_err(|_| ValidationError::new("Invalid sanitized usage observation."))?;
    let changed = connect(database)?.execute(
        "UPDATE usage_guard SET windows_json=?1, checked_at_ms=?2 WHERE id=1",
        params![windows, status.checked_at_ms],
    )?;
    if changed != 1 {
        return Err(StoreError::Conflict(
            "Usage policy storage is not initialized.".into(),
        ));
    }
    Ok(())
}

fn load(database: &Path) -> Result<UsageStatus, StoreError> {
    let (policy, windows, checked_at_ms) = connect(database)?.query_row(
        "SELECT enabled, five_hour_percent, weekly_percent, windows_json, checked_at_ms
         FROM usage_guard WHERE id=1",
        [],
        |row| {
            Ok((
                UsageGuardPolicy {
                    enabled: row.get(0)?,
                    five_hour_percent: row.get(1)?,
                    weekly_percent: row.get(2)?,
                },
                row.get::<_, String>(3)?,
                row.get(4)?,
            ))
        },
    )?;
    policy.validate()?;
    let windows: Vec<UsageWindow> = serde_json::from_str(&windows)
        .map_err(|_| ValidationError::new("Invalid persisted usage observations."))?;
    if windows.iter().any(|window| {
        !valid_provider(&window.provider)
            || window.account.len() != 64
            || !window.account.bytes().all(|byte| byte.is_ascii_hexdigit())
            || window.scope.len() != 64
            || !window.scope.bytes().all(|byte| byte.is_ascii_hexdigit())
            || !window.used_percent.is_finite()
            || window.used_percent < 0.0
    }) {
        return Err(ValidationError::new("Invalid persisted usage observations.").into());
    }
    Ok(UsageStatus {
        policy,
        windows,
        checked_at_ms,
        ..UsageStatus::default()
    })
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .try_into()
        .unwrap_or(u64::MAX)
}

async fn monitor(
    database: PathBuf,
    workdir: PathBuf,
    sender: watch::Sender<UsageStatus>,
    mut updates: mpsc::UnboundedReceiver<PolicyUpdate>,
    mut stop: watch::Receiver<bool>,
) {
    let mut status = sender.borrow().clone();
    loop {
        if *stop.borrow() {
            break;
        }
        let wait = match status.next_check_at_ms {
            Some(deadline) => Duration::from_millis(deadline.saturating_sub(now_ms())),
            None => Duration::from_secs(86_400),
        };
        tokio::select! {
            biased;
            _ = stop.changed() => break,
            update = updates.recv() => {
                let Some(update) = update else { break };
                update_policy(&database, &sender, &mut status, update, now_ms());
            }
            _ = tokio::time::sleep(wait), if status.policy.enabled => {
                let refresh = fetch_usage(&workdir, stop.clone());
                tokio::pin!(refresh);
                loop {
                    tokio::select! {
                        biased;
                        _ = stop.changed() => {
                            // The command owner observes the same stop receiver;
                            // awaiting it here guarantees shutdown has reaped it.
                            let _ = refresh.await;
                            return;
                        }
                        update = updates.recv() => {
                            let Some(update) = update else {
                                let _ = refresh.await;
                                return;
                            };
                            update_policy(&database, &sender, &mut status, update, now_ms());
                        }
                        result = &mut refresh => {
                            publish_sample(&database, &sender, &mut status, result, now_ms());
                            break;
                        }
                    }
                }
            }
        }
    }
}

fn publish_sample(
    database: &Path,
    sender: &watch::Sender<UsageStatus>,
    status: &mut UsageStatus,
    result: Result<Sample, String>,
    now: u64,
) {
    apply_sample(status, result, now);
    if save_observations(database, status).is_err() {
        status.paused = status.policy.enabled;
        status.error = Some("Could not persist quota observations; dispatch is held.".into());
        schedule(status, now, true);
    }
    sender.send_replace(status.clone());
}

fn update_policy(
    database: &Path,
    sender: &watch::Sender<UsageStatus>,
    status: &mut UsageStatus,
    update: PolicyUpdate,
    now: u64,
) {
    let result = save_policy(database, &update.policy).map(|()| {
        let was_enabled = status.policy.enabled;
        status.policy = update.policy;
        recalculate_windows(status);
        if !status.policy.enabled {
            status.paused = false;
            status.next_check_at_ms = None;
            status.error = None;
        } else {
            // Enabling requires a fresh observation, not an old low percentage.
            // A threshold edit may release a known blocker only if the most
            // recent sample was otherwise complete and fresh.
            let stale = status
                .checked_at_ms
                .is_none_or(|checked| checked.saturating_add(MAX_AGE_MS) < now)
                || status.windows.iter().any(|window| {
                    window.observed_at_ms.saturating_add(MAX_AGE_MS) < now
                        || window.reset_at_ms.is_some_and(|reset| reset <= now)
                });
            if stale {
                status.error = Some(STALE.into());
            }
            status.paused = !was_enabled
                || status.error.is_some()
                || status.windows.iter().any(|window| window.blocking);
            if !was_enabled {
                status.error = Some(CHECKING.into());
            }
            status.next_check_at_ms = Some(now);
        }
        sender.send_replace(status.clone());
        status.clone()
    });
    let _ = update.reply.send(result);
}

async fn fetch_usage(workdir: &Path, stop: watch::Receiver<bool>) -> Result<Sample, String> {
    // Cache invalidation only refreshes observations; it does not reset quotas,
    // spend credits, change accounts, or issue a model request.
    omp_command(&["usage", "invalidate"], Some(workdir), Some(stop.clone())).await?;
    let requested_at = now_ms();
    let bytes = omp_command(&["usage", "--json"], Some(workdir), Some(stop)).await?;
    parse_usage(&bytes, now_ms(), requested_at).map_err(str::to_owned)
}

struct Sample {
    windows: Vec<UsageWindow>,
    incomplete: bool,
    stale: bool,
}

fn valid_provider(provider: &str) -> bool {
    !provider.is_empty()
        && provider.len() <= 128
        && provider
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
}

fn window_id(value: &str) -> Option<UsageWindowKind> {
    match value {
        "5h" => Some(UsageWindowKind::FiveHour),
        "7d" | "1w" | "weekly" => Some(UsageWindowKind::Weekly),
        _ => None,
    }
}

fn quota_kind(limit: &Value) -> Result<Option<UsageWindowKind>, ()> {
    let window = &limit["window"];
    let id = window["id"].as_str().and_then(window_id);
    let scope = limit["scope"]["windowId"].as_str().and_then(window_id);
    let duration = match window["durationMs"].as_u64() {
        Some(18_000_000) => Some(UsageWindowKind::FiveHour),
        Some(604_800_000) => Some(UsageWindowKind::Weekly),
        _ => None,
    };
    let Some(kind) = id.or(scope).or(duration) else {
        return Ok(limit["window"]
            .is_object()
            .then_some(UsageWindowKind::Other));
    };
    if [id, scope, duration]
        .into_iter()
        .flatten()
        .any(|other| other != kind)
        || (!window["durationMs"].is_null() && duration.is_none())
        || (!window["id"].is_null() && id.is_none())
        || (!limit["scope"]["windowId"].is_null() && scope.is_none())
    {
        return Err(());
    }
    Ok(Some(kind))
}

// Provider labels are display data, not account identifiers or terminal escapes.
fn display_label(value: &Value) -> Option<String> {
    value
        .as_str()
        .map(|label| {
            label
                .chars()
                .filter(|character| !character.is_control())
                .take(160)
                .collect()
        })
        .filter(|label: &String| !label.trim().is_empty())
}

fn used_percent(amount: &Value) -> Option<f64> {
    if (!amount["used"].is_null()
        && amount["used"]
            .as_f64()
            .is_none_or(|used| !used.is_finite() || used < 0.0))
        || (!amount["limit"].is_null()
            && amount["limit"]
                .as_f64()
                .is_none_or(|limit| !limit.is_finite() || limit <= 0.0))
    {
        return None;
    }
    let fraction = if amount["usedFraction"].is_null() {
        None
    } else {
        Some(amount["usedFraction"].as_f64()? * 100.0)
    };
    let ratio = match (amount["used"].as_f64(), amount["limit"].as_f64()) {
        (Some(used), Some(limit)) if limit.is_finite() && limit > 0.0 => Some(used / limit * 100.0),
        (Some(used), None) if amount["unit"].as_str() == Some("percent") => Some(used),
        _ => None,
    };
    if let (Some(fraction), Some(ratio)) = (fraction, ratio) {
        // OMP's Gemini adapter rounds percent counters to one decimal while
        // retaining an exact fraction. Reject disagreements beyond rounding.
        let tolerance = if amount["unit"].as_str() == Some("percent") {
            0.051
        } else {
            0.001
        };
        if !ratio.is_finite() || (fraction - ratio).abs() > tolerance {
            return None;
        }
    }
    fraction
        .map(|fraction| ratio.map_or(fraction, |ratio| fraction.max(ratio)))
        .or(ratio)
        .or_else(|| {
            amount["remainingFraction"]
                .as_f64()
                .filter(|remaining| remaining.is_finite() && (0.0..=1.0).contains(remaining))
                .map(|remaining| (1.0 - remaining) * 100.0)
        })
        .filter(|percent| percent.is_finite() && *percent >= 0.0)
}

fn same_window(left: &UsageWindow, right: &UsageWindow) -> bool {
    left.provider == right.provider
        && left.account == right.account
        && left.scope == right.scope
        && left.window == right.window
}

fn parse_usage(bytes: &[u8], now: u64, requested_at: u64) -> Result<Sample, &'static str> {
    let value: Value = serde_json::from_slice(bytes)
        .map_err(|_| "Oh My Pi returned invalid usage JSON; quota dispatch is held.")?;
    let generated = value["generatedAt"].as_u64().ok_or(INCOMPLETE)?;
    let reports = value["reports"].as_array().ok_or(INCOMPLETE)?;
    // OMP filters providers without usage endpoints out of this list. Any
    // remaining account is an actual coverage gap, not an unsupported quota.
    let unreported = value["accountsWithoutUsage"].as_array().ok_or(INCOMPLETE)?;
    let mut sample = Sample {
        windows: Vec::new(),
        incomplete: !unreported.is_empty(),
        stale: generated > now.saturating_add(CLOCK_SKEW_MS)
            || generated.saturating_add(MAX_AGE_MS) < now,
    };
    for report in reports {
        let Some(limits) = report["limits"].as_array() else {
            // An explicit unsupported report is not a quota estimate.
            if report["status"].as_str() != Some("unsupported") {
                sample.incomplete = true;
            }
            continue;
        };
        if !report["error"].is_null()
            || report["status"]
                .as_str()
                .is_some_and(|status| status != "ok" && status != "unsupported")
        {
            sample.incomplete = true;
            continue;
        }
        for limit in limits {
            let kind = match quota_kind(limit) {
                Ok(Some(kind)) => kind,
                Ok(None) => continue,
                Err(()) => {
                    sample.incomplete = true;
                    continue;
                }
            };
            let fields = (|| {
                let provider = report["provider"]
                    .as_str()
                    .filter(|provider| valid_provider(provider))?;
                if !matches!(
                    limit["status"].as_str(),
                    None | Some("ok" | "warning" | "exhausted" | "unknown")
                ) || limit["scope"]["provider"]
                    .as_str()
                    .is_some_and(|scope| scope != provider)
                {
                    return None;
                }
                let account = report["metadata"]["accountId"]
                    .as_str()
                    .or_else(|| report["accountId"].as_str())
                    .or_else(|| limit["scope"]["accountId"].as_str())
                    .filter(|account| !account.is_empty());
                let email = report["metadata"]["email"]
                    .as_str()
                    .filter(|email| !email.is_empty());
                let org = report["metadata"]["orgId"]
                    .as_str()
                    .or_else(|| limit["scope"]["orgId"].as_str());
                let project = report["metadata"]["projectId"]
                    .as_str()
                    .or_else(|| limit["scope"]["projectId"].as_str());
                if account.is_none() && email.is_none() && org.is_none() && project.is_none() {
                    return None;
                }
                let mut digest = Sha256::new();
                digest.update(b"trackr-usage-v1\0");
                digest.update(provider.as_bytes());
                // Team seats can share accountId; org-scoped subscriptions
                // can share email. Hash every stable dimension, never tokens.
                for identity in [account, email, org, project] {
                    let identity = identity.unwrap_or("");
                    digest.update((identity.len() as u64).to_le_bytes());
                    digest.update(identity.as_bytes());
                }
                let account = format!("{:x}", digest.finalize());
                let bucket = limit["id"].as_str().filter(|id| !id.is_empty())?;
                let mut digest = Sha256::new();
                digest.update(b"trackr-usage-scope-v1\0");
                for identity in [
                    provider,
                    bucket,
                    limit["scope"]["modelId"].as_str().unwrap_or(""),
                    limit["scope"]["tier"].as_str().unwrap_or(""),
                    limit["scope"]["sharedGroup"].as_str().unwrap_or(""),
                ] {
                    digest.update((identity.len() as u64).to_le_bytes());
                    digest.update(identity.as_bytes());
                }
                let scope = format!("{:x}", digest.finalize());
                let observed = report["fetchedAt"].as_u64()?;
                let reset = &limit["window"]["resetsAt"];
                let reset = if reset.is_null() {
                    None
                } else {
                    Some(reset.as_u64()?)
                };
                Some(UsageWindow {
                    provider: provider.into(),
                    account,
                    scope,
                    window: kind,
                    used_percent: used_percent(&limit["amount"])?,
                    reset_at_ms: reset,
                    duration_ms: match &limit["window"]["durationMs"] {
                        Value::Null => None,
                        value => Some(value.as_u64().filter(|duration| *duration > 0)?),
                    },
                    window_label: display_label(&limit["window"]["label"])
                        .or_else(|| display_label(&limit["window"]["id"])),
                    limit_label: display_label(&limit["label"]),
                    reset_label: display_label(&limit["window"]["resetLabel"]),
                    observed_at_ms: observed,
                    blocking: false,
                })
            })();
            let Some(window) = fields else {
                sample.incomplete |= kind != UsageWindowKind::Other;
                continue;
            };
            if sample.windows.iter().any(|old| same_window(old, &window)) {
                sample.incomplete |= kind != UsageWindowKind::Other;
                continue;
            }
            if kind != UsageWindowKind::Other
                && (window.observed_at_ms > now.saturating_add(CLOCK_SKEW_MS)
                    || window.observed_at_ms.saturating_add(MAX_AGE_MS) < now
                    || window.observed_at_ms.saturating_add(CLOCK_SKEW_MS) < requested_at
                    || window.reset_at_ms.is_some_and(|reset| reset <= now))
            {
                sample.stale = true;
            }
            sample.windows.push(window);
        }
    }
    Ok(sample)
}

fn recalculate_windows(status: &mut UsageStatus) {
    let mut latest = Some(0);
    let mut any = false;
    for window in &mut status.windows {
        window.blocking =
            status.policy.enabled && window.used_percent >= status.policy.threshold(window.window);
        if window.blocking {
            any = true;
            latest = latest
                .zip(window.reset_at_ms)
                .map(|(left, right)| left.max(right));
        }
    }
    status.resume_at_ms = if any { latest } else { None };
}

fn schedule(status: &mut UsageStatus, now: u64, retry: bool) {
    status.next_check_at_ms = status.policy.enabled.then(|| {
        let normal = now.saturating_add(if retry { RETRY_MS } else { POLL_MS });
        status
            .windows
            .iter()
            .filter(|window| window.blocking)
            .filter_map(|window| window.reset_at_ms)
            .filter(|reset| *reset > now)
            .fold(normal, u64::min)
    });
}

fn apply_sample(status: &mut UsageStatus, result: Result<Sample, String>, now: u64) {
    status.checked_at_ms = Some(now);
    let mut retry;
    match result {
        Err(error) => {
            // Only fixed/sanitized command and parser errors reach this boundary.
            status.error = Some(error);
            status.paused = status.policy.enabled;
            retry = true;
        }
        Ok(mut sample) => {
            let mut retained = Vec::new();
            for old in &status.windows {
                let replacement = sample.windows.iter().position(|new| same_window(old, new));
                let Some(index) = replacement else {
                    // Display-only windows can rotate their IDs on every reset
                    // (Gemini does this). They must not become permanent holds.
                    if old.window == UsageWindowKind::Other {
                        continue;
                    }
                    sample.incomplete = true;
                    retained.push(old.clone());
                    continue;
                };
                let new = &sample.windows[index];
                let clears_blocker = old.used_percent >= status.policy.threshold(old.window)
                    && new.used_percent < status.policy.threshold(new.window);
                let old_reset_passed = old.reset_at_ms.is_some_and(|reset| reset <= now);
                let stale_rollover = clears_blocker
                    && old_reset_passed
                    && (old
                        .reset_at_ms
                        .is_some_and(|reset| new.observed_at_ms < reset)
                        || new.reset_at_ms.is_some_and(|reset| reset <= now));
                if new.observed_at_ms < old.observed_at_ms
                    || (clears_blocker
                        && (sample.stale
                            || stale_rollover
                            || new.observed_at_ms == old.observed_at_ms))
                {
                    sample.stale |= old.window != UsageWindowKind::Other;
                    sample.windows[index] = old.clone();
                }
            }
            sample.windows.extend(retained);
            status.windows = sample.windows;
            recalculate_windows(status);
            retry = sample.incomplete || sample.stale;
            status.error = if sample.incomplete {
                Some(INCOMPLETE.into())
            } else if sample.stale {
                Some(STALE.into())
            } else if !status
                .windows
                .iter()
                .any(|window| window.window != UsageWindowKind::Other)
            {
                Some(NO_QUOTAS.into())
            } else {
                None
            };
            status.paused = status.policy.enabled
                && (retry || status.windows.iter().any(|window| window.blocking));
        }
    }
    recalculate_windows(status);
    if !status.policy.enabled {
        status.paused = false;
    }
    retry |= status
        .windows
        .iter()
        .any(|window| window.blocking && window.reset_at_ms.is_some_and(|reset| reset <= now));
    schedule(status, now, retry);
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const NOW: u64 = 1_800_000_000_000;

    fn report(
        account: &str,
        observed: u64,
        windows: &[(UsageWindowKind, f64, Option<u64>)],
    ) -> Value {
        json!({
            "provider": "openai-codex", "fetchedAt": observed,
            "metadata": {"accountId": account, "email": "private@example.invalid", "token": "never-persist"},
            "limits": windows.iter().map(|(kind, used, reset)| {
                let (id, duration) = match kind {
                    UsageWindowKind::FiveHour => ("5h", 18_000_000),
                    UsageWindowKind::Weekly => ("7d", 604_800_000),
                    UsageWindowKind::Other => ("1d", 86_400_000),
                };
                json!({"id": "provider-bucket", "status": "ok",
                    "scope": {"provider": "openai-codex", "windowId": id, "shared": true},
                    "window": {"id": id, "durationMs": duration, "resetsAt": reset},
                    "amount": {"used": used, "limit": 100, "usedFraction": used / 100.0, "unit": "percent"}})
            }).collect::<Vec<_>>()
        })
    }

    fn sample(reports: Vec<Value>, now: u64) -> Result<Sample, String> {
        parse_usage(
            &serde_json::to_vec(
                &json!({"generatedAt": now, "reports": reports, "accountsWithoutUsage": []}),
            )
            .unwrap(),
            now,
            now,
        )
        .map_err(str::to_owned)
    }

    #[test]
    fn inclusive_threshold_and_unknown_reset_hold_without_inventing_a_deadline() {
        let mut status = UsageStatus::default();
        apply_sample(
            &mut status,
            sample(
                vec![report(
                    "a",
                    NOW,
                    &[(UsageWindowKind::FiveHour, 94.99, None)],
                )],
                NOW,
            ),
            NOW,
        );
        assert!(!status.paused);
        apply_sample(
            &mut status,
            sample(
                vec![report(
                    "a",
                    NOW + 1,
                    &[(UsageWindowKind::FiveHour, 95.0, None)],
                )],
                NOW + 1,
            ),
            NOW + 1,
        );
        assert!(status.paused);
        assert!(status.windows[0].blocking);
        assert_eq!(status.resume_at_ms, None);
        assert_eq!(status.next_check_at_ms, Some(NOW + 1 + POLL_MS));
    }

    #[tokio::test]
    async fn overlapping_account_resets_release_the_shared_gate_only_after_all_clear() {
        let directory = tempfile::tempdir().unwrap();
        let database = directory.path().join("usage.sqlite");
        initialize(&Connection::open(&database).unwrap()).unwrap();
        let mut status = UsageStatus::default();
        let first = NOW + 10_000;
        let last = NOW + 40_000;
        apply_sample(
            &mut status,
            sample(
                vec![
                    report("a", NOW, &[(UsageWindowKind::FiveHour, 95.0, Some(first))]),
                    report("b", NOW, &[(UsageWindowKind::Weekly, 98.0, Some(last))]),
                ],
                NOW,
            ),
            NOW,
        );
        assert_eq!(status.next_check_at_ms, Some(first));
        assert_eq!(status.resume_at_ms, Some(last));
        let (sender, receiver) = watch::channel(status.clone());
        let gate = UsageGuard::from_receiver(receiver);
        let waiting = gate.wait_available();
        tokio::pin!(waiting);
        assert!(futures_util::poll!(&mut waiting).is_pending());
        publish_sample(
            &database,
            &sender,
            &mut status,
            sample(
                vec![
                    report(
                        "a",
                        first,
                        &[(UsageWindowKind::FiveHour, 0.0, Some(first + 18_000_000))],
                    ),
                    report("b", first, &[(UsageWindowKind::Weekly, 98.0, Some(last))]),
                ],
                first,
            ),
            first,
        );
        assert!(futures_util::poll!(&mut waiting).is_pending());
        assert_eq!(status.next_check_at_ms, Some(last));
        publish_sample(
            &database,
            &sender,
            &mut status,
            sample(
                vec![
                    report(
                        "a",
                        last,
                        &[(UsageWindowKind::FiveHour, 1.0, Some(first + 18_000_000))],
                    ),
                    report(
                        "b",
                        last,
                        &[(UsageWindowKind::Weekly, 0.0, Some(last + 604_800_000))],
                    ),
                ],
                last,
            ),
            last,
        );
        assert!(futures_util::poll!(&mut waiting).is_ready());
        assert!(!gate.snapshot().paused);
    }

    #[test]
    fn stale_partial_failed_and_unrolled_reports_cannot_clear_a_known_hold() {
        let reset = NOW + 10_000;
        let mut status = UsageStatus::default();
        apply_sample(
            &mut status,
            sample(
                vec![report(
                    "a",
                    NOW,
                    &[(UsageWindowKind::Weekly, 95.0, Some(reset))],
                )],
                NOW,
            ),
            NOW,
        );
        for result in [
            sample(
                vec![report(
                    "a",
                    NOW,
                    &[(UsageWindowKind::Weekly, 0.0, Some(reset + 604_800_000))],
                )],
                reset + 1,
            ),
            sample(vec![], reset + 1),
            Err("Provider quota lookup failed.".into()),
            sample(
                vec![report(
                    "a",
                    reset + 1,
                    &[(UsageWindowKind::Weekly, 0.0, Some(reset))],
                )],
                reset + 1,
            ),
        ] {
            apply_sample(&mut status, result, reset + 1);
            assert!(status.paused);
            assert!(status.windows[0].blocking);
            assert!(status.error.is_some());
            assert_eq!(status.next_check_at_ms, Some(reset + 1 + RETRY_MS));
        }
        apply_sample(
            &mut status,
            sample(
                vec![report(
                    "a",
                    reset + 2,
                    &[(UsageWindowKind::Weekly, 0.0, Some(reset + 604_800_000))],
                )],
                reset + 2,
            ),
            reset + 2,
        );
        assert!(!status.paused);
    }

    #[test]
    fn malformed_quota_and_unrelated_buckets_are_not_low_quota_evidence() {
        let mut status = UsageStatus::default();
        let unrelated = report("a", NOW, &[(UsageWindowKind::Other, 100.0, None)]);
        apply_sample(&mut status, sample(vec![unrelated], NOW), NOW);
        assert!(!status.paused);
        assert!(!status.windows[0].blocking);
        assert!(status.error.is_some());
        let mut malformed = report("a", NOW, &[(UsageWindowKind::FiveHour, 0.0, None)]);
        malformed["limits"][0]["amount"]["usedFraction"] = json!("NaN");
        apply_sample(&mut status, sample(vec![malformed], NOW), NOW);
        assert!(status.paused);
        assert!(status.error.is_some());
    }

    #[tokio::test]
    async fn policy_changes_are_durable_and_disable_releases_without_manual_play() {
        let directory = tempfile::tempdir().unwrap();
        let database = directory.path().join("usage.sqlite");
        initialize(&Connection::open(&database).unwrap()).unwrap();
        let mut status = UsageStatus::default();
        apply_sample(
            &mut status,
            sample(
                vec![report(
                    "private-id",
                    NOW,
                    &[(UsageWindowKind::Weekly, 95.0, None)],
                )],
                NOW,
            ),
            NOW,
        );
        save_observations(&database, &status).unwrap();
        let restarted = UsageMonitor::start(database.clone(), directory.path().to_path_buf());
        assert!(restarted.gate().snapshot().paused);
        assert!(restarted.state().windows[0].blocking);
        restarted.shutdown().await;
        let (sender, receiver) = watch::channel(status.clone());
        let gate = UsageGuard::from_receiver(receiver);
        let (reply, response) = oneshot::channel();
        let policy = UsageGuardPolicy {
            enabled: false,
            five_hour_percent: 80,
            weekly_percent: 90,
        };
        update_policy(
            &database,
            &sender,
            &mut status,
            PolicyUpdate {
                policy: policy.clone(),
                reply,
            },
            NOW,
        );
        assert!(!response.await.unwrap().unwrap().paused);
        assert!(futures_util::poll!(Box::pin(gate.wait_available())).is_ready());
        let restored = load(&database).unwrap();
        assert_eq!(restored.policy, policy);
        assert_eq!(restored.windows[0].used_percent, 95.0);
        let serialized = serde_json::to_string(&restored).unwrap();
        assert!(!serialized.contains("private-id"));
        assert!(!serialized.contains("private@example.invalid"));
        assert!(!serialized.contains("never-persist"));
        let monitor = UsageMonitor::start(database.clone(), directory.path().to_path_buf());
        assert!(!monitor.gate().snapshot().paused);
        monitor.shutdown().await;
        let invalid = UsageGuardPolicy {
            enabled: true,
            five_hour_percent: 0,
            weekly_percent: 101,
        };
        assert!(save_policy(&database, &invalid).is_err());
        assert_eq!(load(&database).unwrap().policy, policy);
        assert!(
            serde_json::from_value::<UsageGuardPolicy>(
                json!({"enabled":true,"five_hour_percent":95,"weekly_percent":95,"extra":true})
            )
            .is_err()
        );
    }

    #[test]
    fn initial_missing_account_is_a_hold_not_an_unsupported_provider() {
        let mut status = UsageStatus::default();
        let bytes = serde_json::to_vec(&json!({
            "generatedAt": NOW, "reports": [],
            "accountsWithoutUsage": [{"provider":"openai-codex", "type":"oauth", "email":"private@example.invalid"}]
        })).unwrap();
        apply_sample(
            &mut status,
            parse_usage(&bytes, NOW, NOW).map_err(str::to_owned),
            NOW,
        );
        assert!(status.paused);
        assert_eq!(status.next_check_at_ms, Some(NOW + RETRY_MS));
        assert!(
            !serde_json::to_string(&status)
                .unwrap()
                .contains("private@example.invalid")
        );
        apply_sample(&mut status, sample(vec![], NOW + 1), NOW + 1);
        assert!(!status.paused);
        assert!(status.windows.is_empty());
        assert!(status.error.is_some());
    }

    #[tokio::test]
    async fn threshold_edits_cannot_release_aged_observations_but_fresh_evidence_can() {
        let directory = tempfile::tempdir().unwrap();
        let database = directory.path().join("usage.sqlite");
        initialize(&Connection::open(&database).unwrap()).unwrap();
        let mut status = UsageStatus::default();
        apply_sample(
            &mut status,
            sample(
                vec![report("a", NOW, &[(UsageWindowKind::Weekly, 95.0, None)])],
                NOW,
            ),
            NOW,
        );
        let (sender, receiver) = watch::channel(status.clone());
        let gate = UsageGuard::from_receiver(receiver);
        let later = NOW + MAX_AGE_MS + 1;
        let (reply, response) = oneshot::channel();
        update_policy(
            &database,
            &sender,
            &mut status,
            PolicyUpdate {
                policy: UsageGuardPolicy {
                    weekly_percent: 96,
                    ..UsageGuardPolicy::default()
                },
                reply,
            },
            later,
        );
        assert!(response.await.unwrap().unwrap().paused);
        assert!(gate.snapshot().paused);
        publish_sample(
            &database,
            &sender,
            &mut status,
            sample(
                vec![report("a", later, &[(UsageWindowKind::Weekly, 95.0, None)])],
                later,
            ),
            later,
        );
        assert!(!gate.snapshot().paused);
    }

    #[test]
    fn shared_team_account_ids_do_not_merge_independent_seat_quotas() {
        let mut first = report("shared-team", NOW, &[(UsageWindowKind::Weekly, 95.0, None)]);
        let mut second = report("shared-team", NOW, &[(UsageWindowKind::Weekly, 2.0, None)]);
        first["metadata"]["email"] = json!("first@example.invalid");
        first["limits"][0]["status"] = json!("warning");
        second["metadata"]["email"] = json!("second@example.invalid");
        let mut status = UsageStatus::default();
        apply_sample(&mut status, sample(vec![first, second], NOW), NOW);
        assert!(status.paused);
        assert_eq!(
            status
                .windows
                .iter()
                .filter(|window| window.blocking)
                .count(),
            1
        );
        assert_eq!(
            status
                .windows
                .iter()
                .filter(|window| !window.blocking)
                .count(),
            1
        );
        assert!(status.error.is_none());
    }

    #[test]
    fn independent_same_account_weekly_buckets_keep_their_own_reset_deadlines() {
        let first_reset = NOW + 10_000;
        let last_reset = NOW + 40_000;
        let scoped = |observed, first_used, first_deadline, last_used, last_deadline| {
            let mut value = report(
                "a",
                observed,
                &[
                    (UsageWindowKind::Weekly, first_used, Some(first_deadline)),
                    (UsageWindowKind::Weekly, last_used, Some(last_deadline)),
                ],
            );
            value["limits"][0]["id"] = json!("provider:weekly:shared");
            value["limits"][1]["id"] = json!("provider:weekly:model-tier");
            value["limits"][1]["scope"]["tier"] = json!("model-tier");
            value
        };
        let mut status = UsageStatus::default();
        apply_sample(
            &mut status,
            sample(vec![scoped(NOW, 95.0, first_reset, 98.0, last_reset)], NOW),
            NOW,
        );
        assert!(status.paused);
        assert!(status.error.is_none());
        assert_eq!(status.next_check_at_ms, Some(first_reset));
        assert_eq!(status.resume_at_ms, Some(last_reset));
        apply_sample(
            &mut status,
            sample(
                vec![scoped(
                    first_reset,
                    0.0,
                    first_reset + 604_800_000,
                    98.0,
                    last_reset,
                )],
                first_reset,
            ),
            first_reset,
        );
        assert!(status.paused);
        assert_eq!(status.next_check_at_ms, Some(last_reset));
        assert_eq!(
            status
                .windows
                .iter()
                .filter(|window| window.blocking)
                .count(),
            1
        );
        apply_sample(
            &mut status,
            sample(
                vec![scoped(
                    last_reset,
                    1.0,
                    first_reset + 604_800_000,
                    0.0,
                    last_reset + 604_800_000,
                )],
                last_reset,
            ),
            last_reset,
        );
        assert!(!status.paused);
        assert!(status.error.is_none());
    }

    #[test]
    fn reported_timing_survives_round_trip_without_guessing_legacy_durations() {
        let parsed = sample(
            vec![report(
                "a",
                NOW,
                &[(UsageWindowKind::Weekly, 12.0, Some(NOW + 302_400_000))],
            )],
            NOW,
        )
        .unwrap();
        let window = &parsed.windows[0];
        assert_eq!(window.elapsed_fraction(NOW), Some(0.5));
        assert_eq!(window.elapsed_fraction(NOW + 604_800_000), Some(1.0));
        let mut saved = serde_json::to_value(window).unwrap();
        for field in ["duration_ms", "window_label", "limit_label", "reset_label"] {
            saved.as_object_mut().unwrap().remove(field);
        }
        let legacy: UsageWindow = serde_json::from_value(saved).unwrap();
        assert_eq!(legacy.elapsed_fraction(NOW), None);
        assert_eq!(legacy.reset_at_ms, window.reset_at_ms);
        let mut incremental = window.clone();
        incremental.reset_label = Some("regen".into());
        assert_eq!(incremental.elapsed_fraction(NOW), None);
    }

    #[test]
    fn gemini_reset_only_windows_preserve_unknown_duration_and_roll_over() {
        let gemini = |now, reset| {
            json!({
                "provider": "google-gemini-cli", "fetchedAt": now,
                "limits": [{
                    "id": format!("gemini-pro:reset-{reset}"), "label": "Gemini Pro",
                    "scope": {"provider": "google-gemini-cli", "projectId": "private-project", "modelId": "gemini-pro", "windowId": format!("reset-{reset}")},
                    "window": {"id": format!("reset-{reset}"), "label": "Quota window", "resetsAt": reset},
                    "amount": {"unit": "percent", "used": 12.3, "limit": 100, "usedFraction": 0.12345}
                }]
            })
        };
        let mut status = UsageStatus::default();
        apply_sample(
            &mut status,
            sample(vec![gemini(NOW, NOW + 60_000)], NOW),
            NOW,
        );
        assert!(!status.paused);
        assert_eq!(status.windows[0].window, UsageWindowKind::Other);
        assert_eq!(status.windows[0].duration_ms, None);
        assert_eq!(status.windows[0].elapsed_fraction(NOW), None);
        assert_eq!(status.windows[0].reset_at_ms, Some(NOW + 60_000));
        apply_sample(
            &mut status,
            sample(vec![gemini(NOW + 60_000, NOW + 120_000)], NOW + 60_000),
            NOW + 60_000,
        );
        assert!(!status.paused);
        assert_eq!(status.windows.len(), 1);
        assert_eq!(status.windows[0].reset_at_ms, Some(NOW + 120_000));
        // A stale display-only quota must not broaden the existing guard policy.
        apply_sample(
            &mut status,
            sample(vec![gemini(NOW + 120_000, NOW + 120_000)], NOW + 120_000),
            NOW + 120_000,
        );
        assert!(!status.paused);
    }

    #[test]
    fn nonstandard_reported_intervals_are_not_misclassified_as_guard_windows() {
        let mut report = report(
            "a",
            NOW,
            &[(UsageWindowKind::Other, 99.0, Some(NOW + 3_600_000))],
        );
        report["limits"][0]["window"] = json!({
            "id": "2h", "label": "2 hours", "durationMs": 7_200_000,
            "resetsAt": NOW + 3_600_000
        });
        report["limits"][0]["scope"]["windowId"] = json!("2h");
        let mut status = UsageStatus::default();
        apply_sample(&mut status, sample(vec![report], NOW), NOW);
        assert!(!status.paused);
        let window = &status.windows[0];
        assert_eq!(window.window, UsageWindowKind::Other);
        assert_eq!(window.elapsed_fraction(NOW), Some(0.5));
        assert_eq!(window.window_label.as_deref(), Some("2 hours"));
    }
}
