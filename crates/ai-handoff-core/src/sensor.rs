use serde_json::Value;
use std::path::{Path, PathBuf};

/// Rate-limit sample used by the five-hour trigger.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TriggerUsage {
    pub used_percent: f64,
    /// Unix epoch milliseconds for the active window reset, when known.
    pub resets_at_ms: Option<i64>,
}

/// An observation of the five-hour allowance from the current hook session.
/// Unlike general trigger readings, these keep their original observation time.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ScopedFiveHourUsage {
    pub used_percent: f64,
    pub resets_at_ms: i64,
    pub captured_at_ms: i64,
}

const FIVE_HOUR_MS: i64 = 5 * 60 * 60 * 1000;
const RESET_CLOCK_TOLERANCE_MS: i64 = 1000;

pub fn used_percent_from_jsonl(path: &Path) -> Option<f64> {
    crate::rollout::latest(path, |row| {
        row.payload
            .rate_limits
            .pointer("/primary/used_percent")?
            .as_f64()
    })
}

pub fn codex_trigger_usage_from_jsonl(path: &Path, now_ms: i64) -> Option<TriggerUsage> {
    resolve_codex_trigger_usage(&Value::Null, Some(path), None, &[], None, now_ms).usage
}

fn trigger_window_usage(
    window: &Value,
    used_percent: f64,
    captured_at: i64,
    now_ms: i64,
) -> Option<TriggerUsage> {
    checked_trigger(
        used_percent,
        reset_at_ms(window, captured_at),
        captured_at,
        now_ms,
    )
}

fn checked_trigger(
    used_percent: f64,
    resets_at_ms: Option<i64>,
    captured_at: i64,
    now_ms: i64,
) -> Option<TriggerUsage> {
    if !used_percent.is_finite() || !(0.0..=100.0).contains(&used_percent) {
        return None;
    }
    // Even without a reported reset, a five-hour-old observation cannot
    // establish that the current window is over its threshold.
    let expires = resets_at_ms.unwrap_or_else(|| captured_at.saturating_add(FIVE_HOUR_MS));
    (expires > now_ms).then_some(TriggerUsage {
        used_percent,
        resets_at_ms,
    })
}

/// `rate_limits` carried directly by a Codex hook input, either under
/// `payload.rate_limits` (rollout record shape) or top-level `rate_limits`.
pub fn codex_trigger_usage_from_raw(raw: &Value, now_ms: i64) -> Option<TriggerUsage> {
    let window = raw_rate_limits(raw)?.get("primary")?;
    trigger_window_usage(
        window,
        window.get("used_percent")?.as_f64()?,
        now_ms,
        now_ms,
    )
}

/// `rate_limits` carried directly by a Claude hook/statusline-shaped payload.
/// Claude names the 5-hour window `five_hour` and the usage field
/// `used_percentage`, so it cannot share the Codex `primary.used_percent`
/// parser.
pub fn claude_trigger_usage_from_raw(raw: &Value, now_ms: i64) -> Option<TriggerUsage> {
    let window = raw_rate_limits(raw)?.get("five_hour")?;
    trigger_window_usage(window, claude_used_percent(window)?, now_ms, now_ms)
}

fn raw_rate_limits(raw: &Value) -> Option<&Value> {
    raw.pointer("/payload/rate_limits")
        .or_else(|| raw.get("rate_limits"))
}

fn claude_used_percent(window: &Value) -> Option<f64> {
    window
        .get("used_percentage")
        .or_else(|| window.get("used_percent"))?
        .as_f64()
}

fn observation_timestamp(raw: &Value) -> Option<i64> {
    raw.get("timestamp")
        .or_else(|| raw.pointer("/payload/timestamp"))
        .and_then(absolute_epoch_ms)
}

fn scoped_usage(
    used_percent: f64,
    resets_at_ms: i64,
    captured_at_ms: i64,
    now_ms: i64,
) -> Option<ScopedFiveHourUsage> {
    ((0.0..=100.0).contains(&used_percent)
        && captured_at_ms > 0
        && captured_at_ms <= now_ms
        && now_ms.saturating_sub(captured_at_ms) <= FIVE_HOUR_MS
        && resets_at_ms > now_ms
        && resets_at_ms.saturating_sub(captured_at_ms) <= FIVE_HOUR_MS + RESET_CLOCK_TOLERANCE_MS)
        .then_some(ScopedFiveHourUsage {
            used_percent,
            resets_at_ms,
            captured_at_ms,
        })
}

fn codex_main_five_hour(rate_limits: &Value) -> Option<&Value> {
    if rate_limits.get("limit_id")?.as_str()? != "codex" {
        return None;
    }
    let window = rate_limits.get("primary")?;
    (window.get("window_minutes")?.as_u64()? == 300).then_some(window)
}

fn codex_scoped_five_hour_usage(
    window: &Value,
    captured_at_ms: i64,
    now_ms: i64,
) -> Option<ScopedFiveHourUsage> {
    scoped_usage(
        window.get("used_percent")?.as_f64()?,
        absolute_reset_at_ms(window)?,
        captured_at_ms,
        now_ms,
    )
}

fn claude_scoped_five_hour_from_raw(raw: &Value, now_ms: i64) -> Option<ScopedFiveHourUsage> {
    let window = raw_rate_limits(raw)?.get("five_hour")?;
    scoped_usage(
        claude_used_percent(window)?,
        absolute_reset_at_ms(window)?,
        observation_timestamp(raw)?,
        now_ms,
    )
}

// Cache only numbers. Re-evaluate expiry on every hook, including on hits.
// An invalid latest sample shadows older samples of that kind.
#[derive(Clone, Copy)]
struct Reading {
    used: Option<f64>,
    timestamp: Option<i64>,
    absolute: Option<i64>,
    relative: Option<i64>,
}

impl Reading {
    fn new(row: &crate::rollout::Record, primary: &Value) -> Self {
        Self {
            used: primary.get("used_percent").and_then(Value::as_f64),
            timestamp: absolute_epoch_ms(&row.timestamp),
            absolute: absolute_reset_at_ms(primary),
            relative: reset_at_ms(primary, 0),
        }
    }

    fn trigger(self, meta: &std::fs::Metadata, now: i64) -> Option<TriggerUsage> {
        let captured = self
            .timestamp
            .or_else(|| {
                Some(
                    chrono::DateTime::<chrono::Utc>::from(meta.modified().ok()?).timestamp_millis(),
                )
            })?
            .min(now);
        let reset = self
            .absolute
            .or_else(|| self.relative.map(|ms| captured.saturating_add(ms)));
        checked_trigger(self.used?, reset, captured, now)
    }
}

#[derive(Clone, Copy, Default)]
struct Readings {
    general: Option<Reading>,
    scoped: Option<Reading>,
}

#[derive(Clone)]
struct Cursor {
    path: PathBuf,
    session: String,
    end: u64,
    created: Option<std::time::SystemTime>,
    modified: std::time::SystemTime,
    boundary: [u8; 32],
    readings: Readings,
}

/// Bounded per-daemon cache for append-only session logs. Never hold the
/// cache lock across file I/O or share a cursor across session headers.
#[derive(Default)]
pub struct CodexRolloutCache(std::sync::Mutex<std::collections::VecDeque<Cursor>>);

impl CodexRolloutCache {
    fn read(
        &self,
        file: &mut crate::rollout::Rollout,
        path: &Path,
        session: Option<&str>,
    ) -> std::io::Result<Readings> {
        let len = file.meta.len();
        let created = file.meta.created().ok();
        let modified = file.meta.modified().ok();
        let previous = session.and_then(|id| {
            self.0
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .iter()
                .find(|c| {
                    c.path == path
                        && c.session == id
                        && c.created == created
                        && c.end <= len
                        && modified.is_some_and(|m| {
                            if c.end == len {
                                m == c.modified
                            } else {
                                m >= c.modified
                            }
                        })
                })
                .cloned()
        });
        let mut floor = 0;
        let mut old = Readings::default();
        if let Some(c) = previous {
            if file.boundary(c.end)? == Some(c.boundary) {
                floor = c.end;
                old = c.readings;
            }
        }
        let mut found = Readings::default();
        file.visit(floor, |row| {
            let limits = &row.payload.rate_limits;
            if found.general.is_none() {
                if let Some(window) = limits
                    .get("primary")
                    .filter(|w| w.get("used_percent").is_some())
                {
                    found.general = Some(Reading::new(&row, window));
                }
            }
            if session.is_some()
                && found.scoped.is_none()
                && row.kind == "event_msg"
                && row.payload.kind == "token_count"
            {
                if let Some(window) = codex_main_five_hour(limits) {
                    found.scoped = Some(Reading::new(&row, window));
                }
            }
            found.general.is_some() && (session.is_none() || found.scoped.is_some())
        })?;
        found.general = found.general.or(old.general);
        found.scoped = found.scoped.or(old.scoped);
        if let (Some(id), Some(modified)) = (session, modified) {
            // An unfinished line can become valid on the next append.
            let boundary = file.boundary(len)?;
            let mut cache = self.0.lock().unwrap_or_else(|p| p.into_inner());
            cache.retain(|c| c.path != path);
            if let Some(boundary) = boundary {
                cache.push_front(Cursor {
                    path: path.to_owned(),
                    session: id.to_owned(),
                    end: len,
                    created,
                    modified,
                    boundary,
                    readings: found,
                });
                cache.truncate(64);
            }
        }
        Ok(found)
    }
}

/// The Codex rollout roots: `<CODEX_HOME>/sessions` and
/// `<CODEX_HOME>/archived_sessions`.
pub fn codex_sessions_dirs() -> Vec<PathBuf> {
    crate::account::codex_home()
        .map(|home| vec![home.join("sessions"), home.join("archived_sessions")])
        .unwrap_or_default()
}

/// Find the newest `rollout-*.jsonl` whose file name contains `session_id`
/// under the given roots. Only directory entries are inspected — no file
/// contents are read — so the walk stays cheap even on large session trees.
pub fn find_codex_rollout(roots: &[PathBuf], session_id: &str) -> Option<PathBuf> {
    if session_id.is_empty() {
        return None;
    }
    find_best_codex_rollout(roots, |name| name.contains(session_id))
}

/// Find the newest `rollout-*.jsonl` under the given roots, regardless of
/// session id. This is a best-effort fallback for hook payloads that do not
/// expose the session id shape used in the rollout file name.
pub fn find_latest_codex_rollout(roots: &[PathBuf]) -> Option<PathBuf> {
    find_best_codex_rollout(roots, |_| true)
}

fn find_best_codex_rollout<F>(roots: &[PathBuf], mut matches_name: F) -> Option<PathBuf>
where
    F: FnMut(&str) -> bool,
{
    let mut best: Option<(PathBuf, std::time::SystemTime)> = None;
    let mut stack: Vec<PathBuf> = roots.to_vec();
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            if file_type.is_dir() {
                stack.push(path);
                continue;
            }
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if !name.starts_with("rollout-") || !name.ends_with(".jsonl") || !matches_name(name) {
                continue;
            }
            let modified = entry
                .metadata()
                .and_then(|meta| meta.modified())
                .unwrap_or(std::time::UNIX_EPOCH);
            if best.as_ref().is_none_or(|(_, current)| modified > *current) {
                best = Some((path, modified));
            }
        }
    }
    best.map(|(path, _)| path)
}

/// Where a Codex usage sample came from, or why every source yielded nothing.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct CodexUsageResolution {
    pub usage: Option<TriggerUsage>,
    /// `"raw-rate-limits"`, `"transcript-path"`, `"session-rollout"`, or
    /// `"latest-rollout"`.
    pub source: Option<&'static str>,
    /// The rollout file that produced (or should have produced) the sample —
    /// cacheable by the caller to skip the directory walk next time.
    pub rollout_path: Option<PathBuf>,
    /// Why each source failed, in resolution order, when `usage` is `None`.
    pub unknown_reasons: Vec<&'static str>,
    /// A separately verified reading from the current session. The latest
    /// rollout fallback can provide trigger usage but cannot advance its window.
    pub scoped_five_hour: Option<ScopedFiveHourUsage>,
}

impl CodexUsageResolution {
    fn read_rollout(
        &mut self,
        cache: &CodexRolloutCache,
        path: &Path,
        source: &'static str,
        session_id: Option<&str>,
        now_ms: i64,
    ) -> bool {
        let Ok(mut file) = crate::rollout::Rollout::open(path) else {
            return false;
        };
        let session =
            session_id.filter(|id| file.session_id().ok().flatten().as_deref() == Some(*id));
        let Ok(samples) = cache.read(&mut file, path, session) else {
            return false;
        };
        if self.usage.is_none() {
            if let Some(usage) = samples
                .general
                .and_then(|sample| sample.trigger(&file.meta, now_ms))
            {
                self.usage = Some(usage);
                self.source = Some(source);
                self.rollout_path = Some(path.to_path_buf());
            }
        }
        if self.scoped_five_hour.is_none() {
            self.scoped_five_hour = samples.scoped.and_then(|sample| {
                scoped_usage(sample.used?, sample.absolute?, sample.timestamp?, now_ms)
            });
        }
        session.is_some()
    }

    fn complete(&self) -> bool {
        self.usage.is_some() && self.scoped_five_hour.is_some()
    }
}

/// Resolve the Codex five-hour usage for a hook event. The hook input is not
/// guaranteed to carry `transcript_path`, so this tries, in order:
/// 1. `rate_limits` embedded in the raw hook input (freshest, no I/O),
/// 2. the transcript JSONL the hook points at,
/// 3. the session's own rollout file located by `session_id` under
///    `sessions_dirs` (`cached_rollout` skips the walk when still valid),
/// 4. the newest rollout file under `sessions_dirs` as a last local fallback.
pub fn resolve_codex_trigger_usage(
    raw: &Value,
    transcript_path: Option<&Path>,
    session_id: Option<&str>,
    sessions_dirs: &[PathBuf],
    cached_rollout: Option<&Path>,
    now_ms: i64,
) -> CodexUsageResolution {
    CodexRolloutCache::default().resolve(
        raw,
        transcript_path,
        session_id,
        sessions_dirs,
        cached_rollout,
        now_ms,
    )
}

impl CodexRolloutCache {
    pub fn resolve(
        &self,
        raw: &Value,
        transcript_path: Option<&Path>,
        session_id: Option<&str>,
        sessions_dirs: &[PathBuf],
        cached_rollout: Option<&Path>,
        now_ms: i64,
    ) -> CodexUsageResolution {
        let session_id = session_id.map(str::trim).filter(|id| !id.is_empty());
        let usage = codex_trigger_usage_from_raw(raw, now_ms);
        let mut result = CodexUsageResolution {
            usage,
            source: usage.map(|_| "raw-rate-limits"),
            ..Default::default()
        };
        if session_id.is_some() {
            result.scoped_five_hour = raw_rate_limits(raw)
                .and_then(codex_main_five_hour)
                .zip(observation_timestamp(raw))
                .and_then(|(window, captured_at_ms)| {
                    codex_scoped_five_hour_usage(window, captured_at_ms, now_ms)
                });
        }
        if result.complete() || (result.usage.is_some() && session_id.is_none()) {
            return result;
        }

        let mut reasons = vec!["no-raw-rate-limits"];
        match transcript_path {
            Some(path) => {
                let scoped = result.read_rollout(self, path, "transcript-path", session_id, now_ms);
                if result.usage.is_some()
                    && (result.scoped_five_hour.is_some() || scoped || session_id.is_none())
                {
                    return result;
                }
                if result.usage.is_none() {
                    reasons.push("transcript-no-rate-limits");
                }
            }
            None => reasons.push("no-transcript-path"),
        }

        if let Some(session_id) = session_id {
            let rollout = cached_rollout
                .filter(|path| path.is_file())
                .map(Path::to_path_buf)
                .or_else(|| find_codex_rollout(sessions_dirs, session_id));
            match rollout {
                Some(path) => {
                    if Some(path.as_path()) != transcript_path {
                        result.read_rollout(
                            self,
                            &path,
                            "session-rollout",
                            Some(session_id),
                            now_ms,
                        );
                    }
                    if result.usage.is_none() {
                        reasons.push("rollout-no-rate-limits");
                    }
                }
                None => {
                    reasons.push("session-rollout-not-found");
                }
            }
        } else {
            reasons.push("no-session-id");
        }
        if result.usage.is_some() {
            return result;
        }

        match find_latest_codex_rollout(sessions_dirs) {
            Some(path) => {
                result.read_rollout(self, &path, "latest-rollout", None, now_ms);
                if result.usage.is_none() {
                    result.rollout_path = Some(path);
                    reasons.push("latest-rollout-no-rate-limits");
                }
            }
            None => reasons.push("latest-rollout-not-found"),
        }
        if result.usage.is_none() {
            result.unknown_reasons = reasons;
        }
        result
    }
}
fn absolute_reset_at_ms(window: &Value) -> Option<i64> {
    for key in [
        "resets_at_ms",
        "reset_at_ms",
        "resets_at_millis",
        "reset_at_millis",
    ] {
        if let Some(ms) = window.get(key).and_then(numeric_value) {
            return Some(ms.round() as i64);
        }
    }

    for key in ["resets_at", "reset_at"] {
        if let Some(value) = window.get(key) {
            if let Some(ms) = absolute_epoch_ms(value) {
                return Some(ms);
            }
        }
    }
    None
}

fn reset_at_ms(window: &Value, now_ms: i64) -> Option<i64> {
    if let Some(reset) = absolute_reset_at_ms(window) {
        return Some(reset);
    }
    for key in ["resets_in_ms", "reset_in_ms", "reset_after_ms"] {
        if let Some(ms) = window.get(key).and_then(numeric_value) {
            let delta = ms.max(0.0).round() as i64;
            return Some(now_ms.saturating_add(delta));
        }
    }

    for key in [
        "resets_in_seconds",
        "reset_in_seconds",
        "reset_after_seconds",
        "retry_after_seconds",
    ] {
        if let Some(seconds) = window.get(key).and_then(numeric_value) {
            let delta = (seconds.max(0.0) * 1000.0).round() as i64;
            return Some(now_ms.saturating_add(delta));
        }
    }

    None
}

fn numeric_value(value: &Value) -> Option<f64> {
    let number = value
        .as_f64()
        .or_else(|| value.as_str().and_then(|s| s.parse::<f64>().ok()))?;
    number.is_finite().then_some(number)
}

fn absolute_epoch_ms(value: &Value) -> Option<i64> {
    if let Some(number) = numeric_value(value) {
        if number <= 0.0 {
            return None;
        }
        return Some(if number >= 10_000_000_000.0 {
            number.round() as i64
        } else {
            (number * 1000.0).round() as i64
        });
    }
    let text = value.as_str()?;
    chrono::DateTime::parse_from_rfc3339(text)
        .ok()
        .map(|dt| dt.timestamp_millis())
}

// ---------------------------------------------------------------------------
// Claude rate-limit sensor
// ---------------------------------------------------------------------------

/// A Claude rate-limit sample captured from the statusline payload.
#[derive(Clone, Debug, PartialEq)]
pub struct ClaudeWindow {
    pub used_percent: f64,
    pub window_minutes: u32,
    pub resets_at: Option<f64>,
}

/// A Claude rate-limit sample captured from the statusline payload.
pub struct ClaudeUsage {
    pub used_percent: f64,
    pub window_minutes: u32,
    pub resets_at: Option<f64>,
    pub weekly: Option<ClaudeWindow>,
    pub source: &'static str,
    pub captured_at: i64,
}

/// Compute the lowercase-hex SHA-256 of the given bytes (full 64 hex chars).
fn sha256_hex(s: &str) -> String {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    h.update(s.as_bytes());
    let digest = h.finalize();
    let mut hex = String::with_capacity(64);
    for b in digest.iter() {
        use std::fmt::Write;
        let _ = write!(hex, "{b:02x}");
    }
    hex
}

fn statusline_window(
    input: &serde_json::Value,
    name: &str,
    window_minutes: u32,
) -> Option<ClaudeWindow> {
    let window = input.get("rate_limits").and_then(|rl| rl.get(name))?;
    let used_percent = window.get("used_percentage").and_then(|v| v.as_f64())?;
    if !used_percent.is_finite() || !(0.0..=100.0).contains(&used_percent) {
        return None;
    }
    let resets_at = window.get("resets_at").and_then(|v| v.as_f64());
    Some(ClaudeWindow {
        used_percent,
        window_minutes,
        resets_at,
    })
}

/// Record a Claude rate-limit sample from a statusline JSON payload.
///
/// Extracts `rate_limits.five_hour`, optional `rate_limits.seven_day`,
/// and `session_id` from `input`. Writes a sample JSON file under
/// `paths::rate_limits_dir()` atomically (tmp + rename). Returns `true`
/// iff the sample was written successfully.
///
/// Returns `false` (and writes nothing, never panics) when:
/// - `session_id` is absent or empty
/// - `used_percentage` is absent, non-finite, or outside [0.0, 100.0]
pub fn record_claude_rate_limit(input: &serde_json::Value, now_ms: i64) -> bool {
    // Extract and validate session_id.
    let session_id = match input.get("session_id").and_then(|v| v.as_str()) {
        Some(s) if !s.is_empty() => s,
        _ => return false,
    };

    let five_hour = match statusline_window(input, "five_hour", 300) {
        Some(window) => window,
        None => return false,
    };
    let weekly = statusline_window(input, "seven_day", 10080);

    // Ensure the directory exists.
    let dir = crate::paths::rate_limits_dir();
    if std::fs::create_dir_all(&dir).is_err() {
        return false;
    }

    // Build the target file path.
    let file_name = format!("{}.json", sha256_hex(session_id));
    let target = dir.join(&file_name);
    let tmp = dir.join(format!("{}.tmp", file_name));

    // Build the sample JSON.
    let sample = serde_json::json!({
        "session_id": session_id,
        "used_percent": five_hour.used_percent,
        "resets_at": five_hour.resets_at,
        "weekly": weekly.as_ref().map(|w| serde_json::json!({
            "used_percent": w.used_percent,
            "window_minutes": w.window_minutes,
            "resets_at": w.resets_at,
        })),
        "captured_at": now_ms,
    });
    let json = match serde_json::to_vec(&sample) {
        Ok(b) => b,
        Err(_) => return false,
    };

    // Atomic write: write to tmp then rename over target.
    if std::fs::write(&tmp, &json).is_err() {
        let _ = std::fs::remove_file(&tmp);
        return false;
    }
    match std::fs::rename(&tmp, &target) {
        Ok(()) => true,
        Err(_) => {
            let _ = std::fs::remove_file(&tmp);
            false
        }
    }
}

/// How old a sample without a `resets_at` may be and still drive the trigger.
const TRIGGER_STRICT_FRESHNESS_MS: i64 = 10 * 60 * 1000;

/// The Claude `used_percent` the five-hour trigger may act on, or `None` when
/// nothing trustworthy is recorded.
///
/// Within one five-hour window `used_percent` only ever grows, so any sample
/// whose `resets_at` is still in the future is a valid LOWER BOUND on the
/// current usage — a stale-but-unexpired sample that already crossed the
/// threshold means the live value has too. This keeps the trigger working
/// without any background polling or network fetches (deliberate: the daemon
/// must never burn CPU or call home while idle). Samples with no `resets_at`
/// carry no window proof, so they only count when captured recently.
pub fn claude_trigger_usage(now_ms: i64) -> Option<TriggerUsage> {
    // 24h scan window; read_claude_rate_limit already rejects expired resets_at.
    let usage = read_claude_rate_limit(24 * 60 * 60 * 1000, now_ms)?;
    match usage.resets_at {
        Some(resets_at) => Some(TriggerUsage {
            used_percent: usage.used_percent,
            resets_at_ms: Some((resets_at * 1000.0) as i64),
        }),
        None => {
            (now_ms - usage.captured_at <= TRIGGER_STRICT_FRESHNESS_MS).then_some(TriggerUsage {
                used_percent: usage.used_percent,
                resets_at_ms: None,
            })
        }
    }
}

pub fn claude_used_percent_for_trigger(now_ms: i64) -> Option<f64> {
    claude_trigger_usage(now_ms).map(|usage| usage.used_percent)
}

/// Read only the current Claude session's official five-hour observation.
/// The ordinary trigger may still use the freshest sample from any session.
pub fn claude_scoped_five_hour_usage(
    raw: &Value,
    session_id: Option<&str>,
    now_ms: i64,
) -> Option<ScopedFiveHourUsage> {
    let session_id = session_id.filter(|id| !id.trim().is_empty())?;
    let path = crate::paths::rate_limits_dir().join(format!("{}.json", sha256_hex(session_id)));
    let statusline = std::fs::read(&path)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
        .and_then(|sample| {
            if sample.get("session_id")?.as_str()? != session_id {
                return None;
            }
            scoped_usage(
                sample.get("used_percent")?.as_f64()?,
                sample.get("resets_at").and_then(absolute_epoch_ms)?,
                sample.get("captured_at")?.as_i64()?,
                now_ms,
            )
        });
    [claude_scoped_five_hour_from_raw(raw, now_ms), statusline]
        .into_iter()
        .flatten()
        .max_by_key(|sample| sample.captured_at_ms)
}

/// Scan all `*.json` files in `paths::rate_limits_dir()` and return the
/// freshest valid `ClaudeUsage` sample.
///
/// A sample is valid when:
/// - `now_ms - captured_at <= freshness_ms`
/// - `resets_at` is `None` OR `now_ms < (resets_at * 1000.0) as i64`
///
/// Unreadable or non-JSON files are silently skipped. Returns `None` when
/// the directory is missing or no valid samples exist.
pub fn read_claude_rate_limit(freshness_ms: i64, now_ms: i64) -> Option<ClaudeUsage> {
    let dir = crate::paths::rate_limits_dir();
    let entries = match std::fs::read_dir(&dir) {
        Ok(e) => e,
        Err(_) => return None,
    };

    let mut best: Option<ClaudeUsage> = None;

    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }

        // Parse the file; skip on any error.
        let bytes = match std::fs::read(&path) {
            Ok(b) => b,
            Err(_) => continue,
        };
        let v: serde_json::Value = match serde_json::from_slice(&bytes) {
            Ok(v) => v,
            Err(_) => continue,
        };

        let used_percent = match v.get("used_percent").and_then(|x| x.as_f64()) {
            Some(p) => p,
            None => continue,
        };
        let captured_at = match v.get("captured_at").and_then(|x| x.as_i64()) {
            Some(t) => t,
            None => continue,
        };
        let resets_at: Option<f64> = v.get("resets_at").and_then(|x| x.as_f64());
        let weekly = v.get("weekly").and_then(|weekly| {
            let used_percent = weekly.get("used_percent").and_then(|x| x.as_f64())?;
            if !used_percent.is_finite() || !(0.0..=100.0).contains(&used_percent) {
                return None;
            }
            let window_minutes = weekly
                .get("window_minutes")
                .and_then(|x| x.as_u64())
                .and_then(|x| u32::try_from(x).ok())
                .unwrap_or(10080);
            let resets_at = weekly.get("resets_at").and_then(|x| x.as_f64());
            if let Some(ra) = resets_at {
                if now_ms >= (ra * 1000.0) as i64 {
                    return None;
                }
            }
            Some(ClaudeWindow {
                used_percent,
                window_minutes,
                resets_at,
            })
        });

        // Validate freshness.
        if now_ms - captured_at > freshness_ms {
            continue;
        }
        // Validate resets_at: skip if already past.
        if let Some(ra) = resets_at {
            if now_ms >= (ra * 1000.0) as i64 {
                continue;
            }
        }

        // Keep the freshest (largest captured_at).
        let is_better = best
            .as_ref()
            .map(|b| captured_at > b.captured_at)
            .unwrap_or(true);
        if is_better {
            best = Some(ClaudeUsage {
                used_percent,
                window_minutes: 300,
                resets_at,
                weekly,
                source: "claude-statusline",
                captured_at,
            });
        }
    }

    best
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codex_scoped_usage_prefers_matching_main_five_hour_rollout() {
        let dir = tempfile::tempdir().unwrap();
        let now_ms = 1_750_000_100_000;
        let captured_at_ms = now_ms - 1000;
        let reset_at_ms = now_ms + 60_000;
        let transcript = dir.path().join("rollout-other.jsonl");
        let own = dir.path().join("rollout-current.jsonl");
        let rate_limit = |bucket, window, used| {
            serde_json::json!({
                "type": "event_msg", "timestamp": captured_at_ms,
                "payload": {"type": "token_count", "rate_limits": {
                    "limit_id": bucket,
                    "primary": {
                        "window_minutes": window, "used_percent": used,
                        "resets_at_ms": reset_at_ms,
                    },
                }},
            })
        };
        let write = |path: &Path, id, rows: Vec<Value>| {
            let mut lines =
                vec![serde_json::json!({"type":"session_meta", "payload":{"id":id}}).to_string()];
            lines.extend(rows.iter().map(Value::to_string));
            std::fs::write(path, lines.join("\n")).unwrap();
        };
        write(&transcript, "other", vec![rate_limit("codex", 300, 88)]);
        write(
            &own,
            "current",
            vec![
                rate_limit("codex", 300, 5),
                rate_limit("codex_model", 300, 91),
                rate_limit("codex", 10080, 93),
            ],
        );
        let raw = serde_json::json!({});
        let roots = [dir.path().to_path_buf()];
        let resolution = resolve_codex_trigger_usage(
            &raw,
            Some(&transcript),
            Some("current"),
            &roots,
            None,
            now_ms,
        );
        assert_eq!(resolution.source, Some("transcript-path"));
        assert_eq!(resolution.usage.unwrap().used_percent, 88.0);
        assert_eq!(
            resolution.scoped_five_hour,
            Some(ScopedFiveHourUsage {
                used_percent: 5.0,
                resets_at_ms: reset_at_ms,
                captured_at_ms,
            })
        );

        let resolution =
            resolve_codex_trigger_usage(&raw, Some(&own), Some("missing"), &roots, None, now_ms);
        assert_eq!(resolution.usage.unwrap().used_percent, 93.0);
        assert!(resolution.scoped_five_hour.is_none());
        let resolution = resolve_codex_trigger_usage(&raw, None, None, &roots, None, now_ms);
        assert_eq!(resolution.source, Some("latest-rollout"));
        assert!(resolution.usage.is_some());
        assert!(resolution.scoped_five_hour.is_none());

        for invalid_reset in [
            Value::Null,
            serde_json::json!(now_ms - 1),
            serde_json::json!(captured_at_ms + FIVE_HOUR_MS + RESET_CLOCK_TOLERANCE_MS + 1),
        ] {
            let mut latest = rate_limit("codex", 300, 1);
            latest["payload"]["rate_limits"]["primary"]["resets_at_ms"] = invalid_reset;
            write(&own, "current", vec![rate_limit("codex", 300, 89), latest]);
            let resolution =
                resolve_codex_trigger_usage(&raw, Some(&own), Some("current"), &[], None, now_ms);
            assert!(
                resolution.scoped_five_hour.is_none(),
                "an incomplete or invalid latest observation must not restore an older sample"
            );
        }
    }

    #[test]
    fn raw_scoped_usage_requires_explicit_capture_time_and_confirmed_bucket() {
        let now_ms = 1_750_000_100_000;
        let mut raw = serde_json::json!({
            "rate_limits": {"limit_id":"codex", "primary": {
                "window_minutes":300, "used_percent":4.0,
                "resets_at_ms":now_ms + 60_000,
            }},
        });
        let resolve = |raw: &Value, sid: Option<&str>| {
            resolve_codex_trigger_usage(raw, None, sid, &[], None, now_ms)
        };
        assert!(resolve(&raw, Some("session")).usage.is_some());
        assert!(resolve(&raw, Some("session")).scoped_five_hour.is_none());
        raw["timestamp"] = serde_json::json!(now_ms + 1);
        assert!(resolve(&raw, Some("session")).scoped_five_hour.is_none());
        raw["timestamp"] = serde_json::json!(now_ms - 1);
        assert_eq!(
            resolve(&raw, Some("session"))
                .scoped_five_hour
                .unwrap()
                .captured_at_ms,
            now_ms - 1
        );
        assert!(resolve(&raw, None).scoped_five_hour.is_none());
        raw["rate_limits"]["limit_id"] = serde_json::json!("codex_model");
        assert!(resolve(&raw, Some("session")).scoped_five_hour.is_none());
    }

    #[test]
    fn claude_scoped_usage_reads_only_the_matching_statusline_sample() {
        let _guard = crate::test_support::env_lock();
        let home = tempfile::tempdir().unwrap();
        std::env::set_var("AI_HANDOFF_HOME", home.path());
        let now_ms = 1_750_000_100_000;
        let resets_at = serde_json::json!((now_ms + 60_000) / 1000);
        let own = make_input(
            Some("current"),
            Some(serde_json::json!(5.0)),
            Some(resets_at.clone()),
        );
        let other = make_input(
            Some("other"),
            Some(serde_json::json!(91.0)),
            Some(resets_at),
        );
        assert!(record_claude_rate_limit(&own, now_ms - 2000));
        assert!(record_claude_rate_limit(&other, now_ms - 1000));
        let raw = serde_json::json!({});
        assert_eq!(claude_trigger_usage(now_ms).unwrap().used_percent, 91.0);
        assert_eq!(
            claude_scoped_five_hour_usage(&raw, Some("current"), now_ms),
            Some(ScopedFiveHourUsage {
                used_percent: 5.0,
                resets_at_ms: now_ms + 60_000,
                captured_at_ms: now_ms - 2000,
            })
        );
        assert!(claude_scoped_five_hour_usage(&raw, None, now_ms).is_none());
        assert!(claude_scoped_five_hour_usage(&raw, Some("unknown"), now_ms).is_none());
        let sample_file =
            |session| crate::paths::rate_limits_dir().join(format!("{}.json", sha256_hex(session)));
        std::fs::copy(sample_file("other"), sample_file("current")).unwrap();
        assert!(claude_scoped_five_hour_usage(&raw, Some("current"), now_ms).is_none());
        let delayed_reset = make_input(
            Some("delayed"),
            Some(serde_json::json!(6.0)),
            Some(serde_json::json!((now_ms + FIVE_HOUR_MS + 2000) / 1000)),
        );
        assert!(record_claude_rate_limit(&delayed_reset, now_ms));
        assert!(claude_scoped_five_hour_usage(&raw, Some("delayed"), now_ms).is_none());
        std::env::remove_var("AI_HANDOFF_HOME");
    }

    // -----------------------------------------------------------------------
    // Codex JSONL tests (unchanged)
    // -----------------------------------------------------------------------

    #[test]
    fn rollout_tail_handles_split_records_and_partial_writes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("rollout.jsonl");
        let now = 1_750_000_100_000_i64;
        let header = "\r\n{\"type\":\"session_meta\",\"payload\":{\"id\":\"own\"}}\r\n";
        let sample = serde_json::json!({
            "type":"event_msg", "timestamp":now, "payload":{"type":"token_count",
            "rate_limits":{"limit_id":"codex","primary":{"window_minutes":300,
            "used_percent":42.0,"resets_at_ms":now+5000}}}
        });
        let filler = serde_json::json!({"text":"한".repeat(70_000)});
        let text = format!(
            "{header}{sample}\r\n{filler}\r\n{}\r\n{{\"type\":",
            rate_limits_line(55.0)
        );
        std::fs::write(&path, text).unwrap();
        let r = resolve_codex_trigger_usage(&Value::Null, Some(&path), Some("own"), &[], None, now);
        assert_eq!(r.usage.unwrap().used_percent, 55.0);
        assert_eq!(r.scoped_five_hour.unwrap().used_percent, 42.0);
        assert_eq!(used_percent_from_jsonl(&path), Some(55.0));
    }

    #[test]
    fn rollout_cursor_keeps_latest_per_bucket_and_expires_on_cache_hit() {
        use std::io::Write;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("rollout.jsonl");
        let now = 1_750_000_100_000_i64;
        let sample = |pct| {
            serde_json::json!({
                "type":"event_msg", "timestamp":now, "payload":{"type":"token_count",
                "rate_limits":{"limit_id":"codex","primary":{"window_minutes":300,
                "used_percent":pct,"resets_at_ms":now+5000}}}
            })
        };
        let header = "{\"type\":\"session_meta\",\"payload\":{\"id\":\"own\"}}\n";
        let cache = CodexRolloutCache::default();
        let check = |time| {
            let args = (&Value::Null, Some(path.as_path()), Some("own"));
            let got = cache.resolve(args.0, args.1, args.2, &[], None, time);
            assert_eq!(
                got,
                resolve_codex_trigger_usage(args.0, args.1, args.2, &[], None, time)
            );
            got
        };
        let append = |s: &str| {
            std::fs::OpenOptions::new()
                .append(true)
                .open(&path)
                .unwrap()
                .write_all(s.as_bytes())
                .unwrap()
        };
        std::fs::write(&path, format!("{header}{}\n", sample(33))).unwrap();
        assert_eq!(check(now).scoped_five_hour.unwrap().used_percent, 33.0);
        assert_eq!(cache.0.lock().unwrap().len(), 1);
        assert!(check(now + 5000).usage.is_none());
        append(&rate_limits_line(77.0));
        let r = check(now);
        assert_eq!(r.usage.unwrap().used_percent, 77.0);
        assert_eq!(r.scoped_five_hour.unwrap().used_percent, 33.0);
        let next = sample(44).to_string();
        append(&next[..20]);
        check(now);
        append(&next[20..]);
        assert_eq!(check(now).scoped_five_hour.unwrap().used_percent, 44.0);
        append("\n");
        check(now);
        std::fs::write(&path, format!("{header}{}\n", sample(12))).unwrap();
        assert_eq!(check(now).usage.unwrap().used_percent, 12.0);
        std::fs::write(
            &path,
            format!("{header}{}\n{}\n", sample(99), "{}".repeat(300)),
        )
        .unwrap();
        assert_eq!(check(now).usage.unwrap().used_percent, 99.0);
        std::fs::write(
            &path,
            format!("{}{}\n", header.replace("own", "new"), sample(11)),
        )
        .unwrap();
        assert!(check(now).scoped_five_hour.is_none());
    }

    #[test]
    fn rollout_tail_does_not_decode_unrelated_history() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("rollout.jsonl");
        let mut bytes = vec![0xff; 256 * 1024];
        bytes.extend_from_slice(format!("\n{}", rate_limits_line(15.0)).as_bytes());
        std::fs::write(&path, bytes).unwrap();
        assert_eq!(used_percent_from_jsonl(&path), Some(15.0));
    }

    #[test]
    fn jsonl_missing_file_is_none() {
        assert!(used_percent_from_jsonl(std::path::Path::new("/no/such.jsonl")).is_none());
    }

    #[test]
    fn jsonl_reads_latest_used_percent() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("u.jsonl");
        std::fs::write(
            &p,
            "{\"payload\":{\"rate_limits\":{\"primary\":{\"used_percent\":12.5}}}}\n\
             {\"type\":\"x\"}\n\
             {\"payload\":{\"rate_limits\":{\"primary\":{\"used_percent\":42.5}}}}\n",
        )
        .unwrap();
        assert_eq!(used_percent_from_jsonl(&p), Some(42.5));
    }

    #[test]
    fn jsonl_ignores_non_primary_shapes() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("u.jsonl");
        std::fs::write(&p, "{\"used_percent\":42.5}\n").unwrap();
        assert!(used_percent_from_jsonl(&p).is_none());
    }

    #[test]
    fn jsonl_trigger_usage_reads_primary_reset_seconds() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("u.jsonl");
        std::fs::write(
            &p,
            "{\"payload\":{\"rate_limits\":{\"primary\":{\"used_percent\":60.0,\"resets_at\":1750001800}}}}\n",
        )
        .unwrap();
        let sample = codex_trigger_usage_from_jsonl(&p, 1_750_000_000_000).unwrap();
        assert_eq!(sample.used_percent, 60.0);
        assert_eq!(sample.resets_at_ms, Some(1_750_001_800_000));
    }

    #[test]
    fn reset_boundary_rejects_old_threshold_samples() {
        let now = 1_750_000_000_000_i64;
        let codex =
            serde_json::json!({"rate_limits":{"primary":{"used_percent":90,"resets_at_ms":now}}});
        let claude = serde_json::json!({"rate_limits":{"five_hour":{"used_percentage":90,"resets_at_ms":now}}});
        assert!(codex_trigger_usage_from_raw(&codex, now).is_none());
        assert!(claude_trigger_usage_from_raw(&claude, now).is_none());
        let file = tempfile::NamedTempFile::new().unwrap();
        let older = rate_limits_line(80.0);
        let latest = serde_json::json!({"timestamp":now-60_000,"payload":{
            "rate_limits":{"primary":{"used_percent":90,"resets_in_seconds":60}}
        }});
        std::fs::write(file.path(), format!("{older}{latest}\n")).unwrap();
        assert_eq!(
            codex_trigger_usage_from_jsonl(file.path(), now - 1)
                .unwrap()
                .resets_at_ms,
            Some(now)
        );
        assert!(codex_trigger_usage_from_jsonl(file.path(), now).is_none());
    }

    #[test]
    fn jsonl_trigger_usage_falls_back_when_reset_missing() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("u.jsonl");
        std::fs::write(
            &p,
            "{\"payload\":{\"rate_limits\":{\"primary\":{\"used_percent\":61.0}}}}\n",
        )
        .unwrap();
        let sample = codex_trigger_usage_from_jsonl(&p, 1_750_000_000_000).unwrap();
        assert_eq!(sample.used_percent, 61.0);
        assert_eq!(sample.resets_at_ms, None);
    }

    // -----------------------------------------------------------------------
    // Codex usage resolver tests
    // -----------------------------------------------------------------------

    fn rate_limits_line(used_percent: f64) -> String {
        format!(
            "{{\"payload\":{{\"rate_limits\":{{\"primary\":{{\"used_percent\":{used_percent}}}}}}}}}\n"
        )
    }

    #[test]
    fn raw_rate_limits_parsed_from_payload_and_top_level() {
        let now_ms = 1_750_000_000_000;
        let nested = serde_json::json!({
            "payload": { "rate_limits": { "primary": { "used_percent": 29.0 } } }
        });
        assert_eq!(
            codex_trigger_usage_from_raw(&nested, now_ms)
                .unwrap()
                .used_percent,
            29.0
        );
        let top_level = serde_json::json!({
            "rate_limits": { "primary": { "used_percent": 12.0 } }
        });
        assert_eq!(
            codex_trigger_usage_from_raw(&top_level, now_ms)
                .unwrap()
                .used_percent,
            12.0
        );
        assert!(codex_trigger_usage_from_raw(&serde_json::json!({}), now_ms).is_none());
    }

    #[test]
    fn find_codex_rollout_picks_newest_match_across_roots() {
        let sessions = tempfile::tempdir().unwrap();
        let archived = tempfile::tempdir().unwrap();
        let day_dir = sessions.path().join("2026").join("07").join("05");
        std::fs::create_dir_all(&day_dir).unwrap();
        let sid = "0197e5c3-aaaa-bbbb-cccc-1234567890ab";

        let old = archived
            .path()
            .join(format!("rollout-2026-07-01T01-00-00-{sid}.jsonl"));
        std::fs::write(&old, rate_limits_line(10.0)).unwrap();
        let newer = day_dir.join(format!("rollout-2026-07-05T03-00-00-{sid}.jsonl"));
        std::fs::write(&newer, rate_limits_line(29.0)).unwrap();
        // Deterministic mtimes (filesystem timestamps can tie within a test).
        let times = |secs: u64| filetime::FileTime::from_unix_time(1_750_000_000 + secs as i64, 0);
        filetime::set_file_mtime(&old, times(0)).unwrap();
        filetime::set_file_mtime(&newer, times(60)).unwrap();
        // Unrelated files never match.
        std::fs::write(day_dir.join("rollout-other.jsonl"), rate_limits_line(99.0)).unwrap();

        let roots = vec![sessions.path().to_path_buf(), archived.path().to_path_buf()];
        assert_eq!(find_codex_rollout(&roots, sid), Some(newer));
        assert_eq!(find_codex_rollout(&roots, "no-such-session"), None);
        assert_eq!(find_codex_rollout(&roots, ""), None);
    }

    #[test]
    fn resolver_prefers_raw_then_transcript_then_session_rollout() {
        let now_ms = 1_750_000_000_000;
        let dir = tempfile::tempdir().unwrap();
        let transcript = dir.path().join("transcript.jsonl");
        std::fs::write(&transcript, rate_limits_line(40.0)).unwrap();

        // Raw wins over transcript.
        let raw = serde_json::json!({
            "payload": { "rate_limits": { "primary": { "used_percent": 29.0 } } }
        });
        let r = resolve_codex_trigger_usage(&raw, Some(&transcript), None, &[], None, now_ms);
        assert_eq!(r.usage.unwrap().used_percent, 29.0);
        assert_eq!(r.source, Some("raw-rate-limits"));

        // Transcript wins when raw has nothing.
        let r = resolve_codex_trigger_usage(
            &serde_json::json!({}),
            Some(&transcript),
            None,
            &[],
            None,
            now_ms,
        );
        assert_eq!(r.usage.unwrap().used_percent, 40.0);
        assert_eq!(r.source, Some("transcript-path"));
        assert_eq!(r.rollout_path.as_deref(), Some(transcript.as_path()));
    }

    #[test]
    fn resolver_falls_back_to_session_rollout_without_transcript_path() {
        let now_ms = 1_750_000_000_000;
        let sessions = tempfile::tempdir().unwrap();
        let day_dir = sessions.path().join("2026").join("07").join("05");
        std::fs::create_dir_all(&day_dir).unwrap();
        let sid = "0197e5c3-dddd-eeee-ffff-1234567890ab";
        let rollout = day_dir.join(format!("rollout-2026-07-05T03-00-00-{sid}.jsonl"));
        std::fs::write(&rollout, rate_limits_line(29.0)).unwrap();

        let roots = vec![sessions.path().to_path_buf()];
        let r = resolve_codex_trigger_usage(
            &serde_json::json!({}),
            None,
            Some(sid),
            &roots,
            None,
            now_ms,
        );
        assert_eq!(r.usage.unwrap().used_percent, 29.0);
        assert_eq!(r.source, Some("session-rollout"));
        assert_eq!(r.rollout_path.as_deref(), Some(rollout.as_path()));

        // A valid cached path skips the walk entirely (empty roots).
        let r = resolve_codex_trigger_usage(
            &serde_json::json!({}),
            None,
            Some(sid),
            &[],
            Some(&rollout),
            now_ms,
        );
        assert_eq!(r.usage.unwrap().used_percent, 29.0);
        assert_eq!(r.source, Some("session-rollout"));
    }

    #[test]
    fn resolver_reports_unknown_reasons_per_missing_source() {
        let now_ms = 1_750_000_000_000;
        let r = resolve_codex_trigger_usage(&serde_json::json!({}), None, None, &[], None, now_ms);
        assert!(r.usage.is_none());
        assert_eq!(
            r.unknown_reasons,
            vec![
                "no-raw-rate-limits",
                "no-transcript-path",
                "no-session-id",
                "latest-rollout-not-found"
            ]
        );

        let sessions = tempfile::tempdir().unwrap();
        let r = resolve_codex_trigger_usage(
            &serde_json::json!({}),
            None,
            Some("sid-missing"),
            &[sessions.path().to_path_buf()],
            None,
            now_ms,
        );
        assert_eq!(
            r.unknown_reasons,
            vec![
                "no-raw-rate-limits",
                "no-transcript-path",
                "session-rollout-not-found",
                "latest-rollout-not-found"
            ]
        );
    }

    #[test]
    fn resolver_falls_back_to_latest_rollout_when_hook_lacks_session_match() {
        let now_ms = 1_750_000_000_000;
        let sessions = tempfile::tempdir().unwrap();
        let day_dir = sessions.path().join("2026").join("07").join("05");
        std::fs::create_dir_all(&day_dir).unwrap();
        let old = day_dir.join("rollout-2026-07-05T01-00-00-old-session.jsonl");
        let latest = day_dir.join("rollout-2026-07-05T03-00-00-current-session.jsonl");
        std::fs::write(&old, rate_limits_line(12.0)).unwrap();
        std::fs::write(&latest, rate_limits_line(78.0)).unwrap();
        let times = |secs: u64| filetime::FileTime::from_unix_time(1_750_000_000 + secs as i64, 0);
        filetime::set_file_mtime(&old, times(0)).unwrap();
        filetime::set_file_mtime(&latest, times(60)).unwrap();

        let r = resolve_codex_trigger_usage(
            &serde_json::json!({}),
            None,
            Some("session-id-not-in-filename"),
            &[sessions.path().to_path_buf()],
            None,
            now_ms,
        );
        assert_eq!(r.usage.unwrap().used_percent, 78.0);
        assert_eq!(r.source, Some("latest-rollout"));
        assert_eq!(r.rollout_path.as_deref(), Some(latest.as_path()));
    }

    // -----------------------------------------------------------------------
    // Claude sensor tests
    //
    // All env-mutating (AI_HANDOFF_HOME) tests are sequential in ONE #[test]
    // fn to avoid races with other tests in the workspace (mirrors the
    // approach in paths.rs::home_and_layout_paths).
    // -----------------------------------------------------------------------

    fn make_input(
        session_id: Option<&str>,
        used_percentage: Option<serde_json::Value>,
        resets_at: Option<serde_json::Value>,
    ) -> serde_json::Value {
        let mut obj = serde_json::json!({});
        if let Some(sid) = session_id {
            obj["session_id"] = serde_json::Value::String(sid.to_string());
        }
        let mut fh = serde_json::json!({});
        if let Some(up) = used_percentage {
            fh["used_percentage"] = up;
        }
        if let Some(ra) = resets_at {
            fh["resets_at"] = ra;
        }
        obj["rate_limits"] = serde_json::json!({ "five_hour": fh });
        obj
    }

    fn make_input_with_weekly(
        session_id: &str,
        five_used: f64,
        weekly_used: f64,
        weekly_resets_at: f64,
    ) -> serde_json::Value {
        serde_json::json!({
            "session_id": session_id,
            "rate_limits": {
                "five_hour": { "used_percentage": five_used },
                "seven_day": {
                    "used_percentage": weekly_used,
                    "resets_at": weekly_resets_at
                }
            }
        })
    }

    #[test]
    fn claude_raw_rate_limits_can_drive_trigger_usage() {
        let now_ms = 1_750_000_000_000;
        let raw = serde_json::json!({
            "rate_limits": {
                "five_hour": {
                    "used_percentage": 78.0,
                    "resets_at": 1_750_001_800.0
                }
            }
        });
        let sample = claude_trigger_usage_from_raw(&raw, now_ms).expect("raw usage");
        assert_eq!(sample.used_percent, 78.0);
        assert_eq!(sample.resets_at_ms, Some(1_750_001_800_000));
        assert!(claude_trigger_usage_from_raw(&serde_json::json!({}), now_ms).is_none());
    }

    #[test]
    fn claude_sensor_all_cases() {
        let _guard = crate::test_support::env_lock();
        let home = tempfile::tempdir().unwrap();
        std::env::set_var("AI_HANDOFF_HOME", home.path());

        let now_ms: i64 = 1_750_000_000_000;

        // --- record rejects: empty session_id ---
        let v = make_input(Some(""), Some(serde_json::json!(50.0)), None);
        assert!(
            !record_claude_rate_limit(&v, now_ms),
            "empty session_id must return false"
        );

        // --- record rejects: missing session_id ---
        let v = make_input(None, Some(serde_json::json!(50.0)), None);
        assert!(
            !record_claude_rate_limit(&v, now_ms),
            "missing session_id must return false"
        );

        // --- record rejects: used_percentage = 101 ---
        let v = make_input(Some("sid-A"), Some(serde_json::json!(101.0)), None);
        assert!(
            !record_claude_rate_limit(&v, now_ms),
            "used_percentage=101 must return false"
        );

        // --- record rejects: used_percentage = -1 ---
        let v = make_input(Some("sid-A"), Some(serde_json::json!(-1.0)), None);
        assert!(
            !record_claude_rate_limit(&v, now_ms),
            "used_percentage=-1 must return false"
        );

        // --- record rejects: NaN ---
        let v = make_input(Some("sid-A"), Some(serde_json::json!(f64::NAN)), None);
        assert!(
            !record_claude_rate_limit(&v, now_ms),
            "NaN used_percentage must return false"
        );

        // Verify nothing was written for any of those rejections.
        let dir = crate::paths::rate_limits_dir();
        let count = if dir.exists() {
            std::fs::read_dir(&dir).unwrap().count()
        } else {
            0
        };
        assert_eq!(count, 0, "no files should be written on rejection");

        // --- record then read returns the same used_percent ---
        let v = make_input(Some("sid-roundtrip"), Some(serde_json::json!(42.5)), None);
        assert!(record_claude_rate_limit(&v, now_ms));
        let usage = read_claude_rate_limit(60_000, now_ms).expect("should read back the sample");
        assert_eq!(usage.used_percent, 42.5);
        assert_eq!(usage.window_minutes, 300);
        assert_eq!(usage.source, "claude-statusline");
        assert_eq!(usage.captured_at, now_ms);
        assert!(usage.resets_at.is_none());
        assert!(usage.weekly.is_none());

        let v = make_input_with_weekly("sid-weekly", 12.0, 34.0, 1_750_700_000.0);
        assert!(record_claude_rate_limit(&v, now_ms + 500));
        let usage = read_claude_rate_limit(60_000, now_ms + 500).expect("weekly sample");
        let weekly = usage.weekly.expect("weekly window");
        assert_eq!(weekly.used_percent, 34.0);
        assert_eq!(weekly.window_minutes, 10080);
        assert_eq!(weekly.resets_at, Some(1_750_700_000.0));
        let _ = std::fs::remove_file(
            crate::paths::rate_limits_dir().join(format!("{}.json", sha256_hex("sid-weekly"))),
        );

        // --- resets_at in the past → read returns None ---
        // Write a new session with resets_at 1 second in the past (unix seconds).
        let past_resets = (now_ms as f64 / 1000.0) - 1.0; // 1 second ago
        let v = make_input(
            Some("sid-expired"),
            Some(serde_json::json!(30.0)),
            Some(serde_json::json!(past_resets)),
        );
        assert!(record_claude_rate_limit(&v, now_ms));
        // The only valid session is sid-roundtrip (no resets_at). The expired one is skipped.
        let usage = read_claude_rate_limit(60_000, now_ms).unwrap();
        // It should be from sid-roundtrip, not sid-expired (which has expired resets_at)
        assert_eq!(usage.used_percent, 42.5);

        // --- captured_at older than freshness_ms → None ---
        // Overwrite with a sample whose home is fresh but simulate a stale reading:
        // write a stale sample for a NEW session (won't overwrite sid-roundtrip).
        let stale_time = now_ms - 120_001; // older than 120_000 ms freshness
        let v = make_input(Some("sid-stale"), Some(serde_json::json!(99.0)), None);
        assert!(record_claude_rate_limit(&v, stale_time));
        // read with freshness_ms=120_000 — sid-stale is too old, sid-roundtrip still valid.
        let usage = read_claude_rate_limit(120_000, now_ms).unwrap();
        assert!(
            (usage.used_percent - 42.5).abs() < f64::EPSILON,
            "stale sample should be ignored, got {}",
            usage.used_percent
        );

        // --- two samples, freshest captured_at wins ---
        // Write a fresher sample for a new session.
        let fresher_time = now_ms + 1000;
        let v = make_input(Some("sid-fresh"), Some(serde_json::json!(77.0)), None);
        assert!(record_claude_rate_limit(&v, fresher_time));
        let usage = read_claude_rate_limit(120_000, fresher_time + 1000).unwrap();
        assert_eq!(usage.used_percent, 77.0, "freshest sample should win");
        assert_eq!(usage.captured_at, fresher_time);

        // --- garbage file in dir is skipped, valid one still read ---
        let garbage = crate::paths::rate_limits_dir().join("garbage.json");
        std::fs::write(&garbage, b"NOT JSON AT ALL!!!").unwrap();
        // Should still read the valid sample.
        let usage = read_claude_rate_limit(120_000, fresher_time + 1000);
        assert!(
            usage.is_some(),
            "garbage file should be skipped, valid sample still returned"
        );

        std::env::remove_var("AI_HANDOFF_HOME");

        // --- trigger helper: stale sample with an open window still counts ---
        {
            let trigger_home = tempfile::tempdir().unwrap();
            std::env::set_var("AI_HANDOFF_HOME", trigger_home.path());
            let now_ms: i64 = 1_750_000_000_000;
            let future_reset = (now_ms as f64 / 1000.0) + 3600.0;

            // 2h-old sample, resets_at 1h in the future → monotonic lower
            // bound, usable despite being far past the strict freshness.
            let stale_open = make_input(
                Some("sid-trigger-open"),
                Some(serde_json::json!(83.0)),
                Some(serde_json::json!(future_reset)),
            );
            assert!(record_claude_rate_limit(
                &stale_open,
                now_ms - 2 * 60 * 60 * 1000
            ));
            assert_eq!(claude_used_percent_for_trigger(now_ms), Some(83.0));
            let sample = claude_trigger_usage(now_ms).expect("trigger sample");
            assert_eq!(sample.used_percent, 83.0);
            assert_eq!(sample.resets_at_ms, Some((future_reset * 1000.0) as i64));

            // Without resets_at the same age is NOT trusted...
            let trigger_home2 = tempfile::tempdir().unwrap();
            std::env::set_var("AI_HANDOFF_HOME", trigger_home2.path());
            let no_reset = make_input(
                Some("sid-trigger-bare"),
                Some(serde_json::json!(90.0)),
                None,
            );
            assert!(record_claude_rate_limit(
                &no_reset,
                now_ms - 2 * 60 * 60 * 1000
            ));
            assert_eq!(claude_used_percent_for_trigger(now_ms), None);

            // ...but a recent capture without resets_at is.
            let trigger_home3 = tempfile::tempdir().unwrap();
            std::env::set_var("AI_HANDOFF_HOME", trigger_home3.path());
            let fresh_bare = make_input(
                Some("sid-trigger-fresh"),
                Some(serde_json::json!(70.0)),
                None,
            );
            assert!(record_claude_rate_limit(&fresh_bare, now_ms - 60_000));
            assert_eq!(claude_used_percent_for_trigger(now_ms), Some(70.0));
            let sample = claude_trigger_usage(now_ms).expect("recent trigger sample");
            assert_eq!(sample.used_percent, 70.0);
            assert_eq!(sample.resets_at_ms, None);

            // An expired window yields nothing (read layer drops it).
            let trigger_home4 = tempfile::tempdir().unwrap();
            std::env::set_var("AI_HANDOFF_HOME", trigger_home4.path());
            let expired = make_input(
                Some("sid-trigger-expired"),
                Some(serde_json::json!(99.0)),
                Some(serde_json::json!((now_ms as f64 / 1000.0) - 1.0)),
            );
            assert!(record_claude_rate_limit(&expired, now_ms - 60_000));
            assert_eq!(claude_used_percent_for_trigger(now_ms), None);
            std::env::remove_var("AI_HANDOFF_HOME");
        }

        // --- missing dir → read returns None ---
        // Point AI_HANDOFF_HOME to a directory with no rate-limits subdir.
        let empty_home = tempfile::tempdir().unwrap();
        std::env::set_var("AI_HANDOFF_HOME", empty_home.path());
        let result = read_claude_rate_limit(60_000, now_ms);
        assert!(result.is_none(), "missing dir must return None");

        std::env::remove_var("AI_HANDOFF_HOME");
    }
}
