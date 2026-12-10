use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

const STORE_VERSION: u32 = 1;
const STORE_FILE: &str = "checkpoint-episodes.json";
const RESET_TOLERANCE_MS: u64 = 60_000;
const MIN_EARLY_RESET_DROP_PERCENT: f64 = 20.0;

pub(crate) fn same_usage_window(left: i64, right: i64) -> bool {
    left.abs_diff(right) <= RESET_TOLERANCE_MS
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EpisodeKey {
    pub agent: String,
    pub project_id: String,
    pub session_id: String,
    pub reset_at_ms: i64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EpisodeState {
    Detected,
    // Older releases reissued AskIssued after a 30-second lease.
    AskIssued,
    // The host owns the question and may deliver the reply in a later turn.
    AwaitingDecision,
    AwaitingCustomInput,
    CapsulePending,
    CapsuleCommitted,
    ResumeIssued,
    Completed,
    Skipped,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UserDecision {
    Save,
    Skip,
    Other,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Episode {
    pub episode_id: String,
    pub key: EpisodeKey,
    pub state: EpisodeState,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
    #[serde(default)]
    pub reset_estimated: bool,
    #[serde(default)]
    pub decision: Option<UserDecision>,
    #[serde(default)]
    pub custom_instruction: Option<String>,
    #[serde(default)]
    pub capsule_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub offer_cwd: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    superseded_by_rollover: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResumeInstruction {
    pub episode_id: String,
    pub skipped: bool,
    pub custom_instruction: Option<String>,
    pub capsule_id: Option<String>,
}

#[derive(Clone)]
pub struct EpisodeStore {
    home: PathBuf,
    gate: Arc<Mutex<()>>,
}

pub(crate) struct UsageObservation<'a> {
    pub stream_id: &'a str,
    pub captured_at_ms: i64,
    pub resets_at_ms: i64,
    pub used_percent: f64,
    pub threshold: f64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum UsageObservationOutcome {
    Accepted,
    Stale,
    RolledOver,
}

#[derive(Debug, Serialize, Deserialize)]
struct ObservedUsageWindow {
    stream_id: String,
    captured_at_ms: i64,
    resets_at_ms: i64,
    peak_percent: f64,
    rollover_at_ms: Option<i64>,
    retired_resets_at_ms: Vec<i64>,
}

impl ObservedUsageWindow {
    fn new(reading: &UsageObservation<'_>) -> Self {
        Self {
            stream_id: reading.stream_id.to_owned(),
            captured_at_ms: reading.captured_at_ms,
            resets_at_ms: reading.resets_at_ms,
            peak_percent: reading.used_percent,
            rollover_at_ms: None,
            retired_resets_at_ms: Vec::new(),
        }
    }

    fn is_live(&self, now_ms: i64) -> bool {
        self.resets_at_ms > now_ms
            || self
                .retired_resets_at_ms
                .iter()
                .any(|reset| *reset > now_ms)
    }

    fn early_rollover_reset(&self, now_ms: i64) -> Option<i64> {
        self.rollover_at_ms
            .filter(|_| self.resets_at_ms > now_ms)
            .map(|_| self.resets_at_ms)
    }

    fn is_retired_reset(&self, resets_at_ms: i64) -> bool {
        let current_distance = self.resets_at_ms.abs_diff(resets_at_ms);
        self.retired_resets_at_ms.iter().any(|reset| {
            let retired_distance = reset.abs_diff(resets_at_ms);
            retired_distance <= RESET_TOLERANCE_MS && retired_distance <= current_distance
        })
    }

    fn predates_rollover(&self, episode: &Episode) -> bool {
        self.rollover_at_ms.is_some_and(|rollover| {
            episode.created_at_ms < rollover
                || (episode.created_at_ms == rollover
                    && !same_usage_window(episode.key.reset_at_ms, self.resets_at_ms))
        })
    }
}

struct EpisodeScope<'a> {
    agent: &'a str,
    project_id: &'a str,
    session_id: &'a str,
    session_wide: bool,
}

pub(crate) fn supports_session_scope(agent: &str) -> bool {
    matches!(agent, "codex" | "claude-code")
}

impl<'a> EpisodeScope<'a> {
    fn new(agent: &'a str, project_id: &'a str, session_id: Option<&'a str>) -> Self {
        let session_id = if supports_session_scope(agent) {
            session_id.map(str::trim).filter(|id| !id.is_empty())
        } else {
            session_id
        };
        Self {
            agent,
            project_id,
            session_id: session_id.unwrap_or(project_id),
            session_wide: supports_session_scope(agent) && session_id.is_some(),
        }
    }

    fn matches(&self, episode: &Episode) -> bool {
        let episode_session = if episode.uses_project_as_session() {
            &episode.key.project_id
        } else if supports_session_scope(self.agent) {
            episode.key.session_id.trim()
        } else {
            &episode.key.session_id
        };
        episode.key.agent == self.agent
            && episode_session == self.session_id
            && (episode.key.project_id == self.project_id
                || (self.session_wide && !episode.uses_project_as_session()))
    }

    fn priority(&self, episode: &Episode) -> (bool, i64) {
        if self.session_wide {
            // Older stores may have several offers in one session. The
            // first issued question owns the window even after it is answered.
            (
                episode.state != EpisodeState::Detected,
                episode.created_at_ms.saturating_neg(),
            )
        } else {
            (false, episode.created_at_ms)
        }
    }

    fn usage_key(&self) -> Option<String> {
        (self.session_wide && self.session_id != self.project_id)
            .then(|| format!("{}:{}", self.agent, self.session_id))
    }
}

impl Episode {
    pub(crate) fn uses_project_as_session(&self) -> bool {
        let session_id = self.key.session_id.trim();
        supports_session_scope(&self.key.agent)
            && (session_id.is_empty() || session_id == self.key.project_id)
    }
}

#[derive(Debug, Serialize, Deserialize)]
struct EpisodeFile {
    version: u32,
    #[serde(default)]
    episodes: BTreeMap<String, Episode>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    question_guides: BTreeMap<String, i64>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    usage_windows: BTreeMap<String, ObservedUsageWindow>,
}

impl Default for EpisodeFile {
    fn default() -> Self {
        Self {
            version: STORE_VERSION,
            episodes: BTreeMap::new(),
            question_guides: BTreeMap::new(),
            usage_windows: BTreeMap::new(),
        }
    }
}

impl EpisodeStore {
    pub fn new(home: impl AsRef<Path>) -> Self {
        Self {
            home: home.as_ref().to_path_buf(),
            gate: Arc::new(Mutex::new(())),
        }
    }

    pub fn path(&self) -> PathBuf {
        self.home.join("store").join(STORE_FILE)
    }

    pub(crate) fn observe_usage(
        &self,
        agent: &str,
        project_id: &str,
        session_id: Option<&str>,
        reading: UsageObservation<'_>,
        now_ms: i64,
    ) -> anyhow::Result<UsageObservationOutcome> {
        use UsageObservationOutcome::{Accepted, RolledOver, Stale};

        let scope = EpisodeScope::new(agent, project_id, session_id);
        let Some(key) = scope.usage_key() else {
            return Ok(Accepted);
        };
        if reading.stream_id.is_empty()
            || reading.captured_at_ms > now_ms
            || reading.resets_at_ms <= now_ms
            || !(0.0..=100.0).contains(&reading.used_percent)
            || !(0.0..=100.0).contains(&reading.threshold)
        {
            return Ok(Stale);
        }
        let _guard = self.gate.lock().unwrap_or_else(|p| p.into_inner());
        let path = self.path();
        let mut data = read_file(&path)?;
        data.usage_windows
            .retain(|_, window| window.is_live(now_ms));
        let Some(window) = data.usage_windows.get_mut(&key) else {
            // The sample driving the first offer gives a later reset a trusted
            // baseline. Ordinary usage below the threshold needs no record.
            if reading.used_percent >= reading.threshold {
                data.usage_windows
                    .insert(key, ObservedUsageWindow::new(&reading));
                write_file(&path, &data)?;
            }
            return Ok(Accepted);
        };

        let matches_reset = same_usage_window(window.resets_at_ms, reading.resets_at_ms);
        let has_rollover = window.early_rollover_reset(now_ms).is_some();
        if window.is_retired_reset(reading.resets_at_ms) {
            return Ok(Stale);
        }
        if window.resets_at_ms <= now_ms {
            if reading.captured_at_ms < window.resets_at_ms {
                return Ok(Stale);
            }
            // The accepted window may end while an older, retired deadline
            // is still in the future. Carry that retirement forward.
            window.stream_id = reading.stream_id.to_owned();
            window.captured_at_ms = reading.captured_at_ms;
            window.resets_at_ms = reading.resets_at_ms;
            window.peak_percent = reading.used_percent;
            write_file(&path, &data)?;
            return Ok(Accepted);
        }
        let matching_offer = data.episodes.values().any(|episode| {
            scope.matches(episode)
                && !episode.superseded_by_rollover
                && episode.state != EpisodeState::Detected
                && !episode.reset_estimated
                && episode.key.reset_at_ms > now_ms
                && same_usage_window(episode.key.reset_at_ms, window.resets_at_ms)
        });
        if window.stream_id != reading.stream_id {
            // A different account or source cannot reset a question. Allow a
            // new baseline when the previous stream never issued a question.
            if has_rollover {
                return Ok(Stale);
            }
            if !matching_offer && reading.used_percent >= reading.threshold {
                *window = ObservedUsageWindow::new(&reading);
                write_file(&path, &data)?;
            }
            return Ok(Accepted);
        }
        if reading.captured_at_ms < window.captured_at_ms
            || (reading.captured_at_ms == window.captured_at_ms && !matches_reset)
        {
            return Ok(Stale);
        }
        if reading.captured_at_ms == window.captured_at_ms {
            return Ok(Accepted);
        }

        let rollover = matching_offer
            && !matches_reset
            && reading.used_percent < reading.threshold
            && window.peak_percent - reading.used_percent >= MIN_EARLY_RESET_DROP_PERCENT;
        if rollover {
            window.retired_resets_at_ms.retain(|reset| *reset > now_ms);
            window.retired_resets_at_ms.push(window.resets_at_ms);
            window.rollover_at_ms = Some(now_ms);
            window.resets_at_ms = reading.resets_at_ms;
            window.peak_percent = reading.used_percent;
        } else if matches_reset {
            window.peak_percent = window.peak_percent.max(reading.used_percent);
        } else if has_rollover {
            return Ok(Stale);
        } else if !matching_offer && reading.used_percent >= reading.threshold {
            *window = ObservedUsageWindow::new(&reading);
        }
        window.captured_at_ms = reading.captured_at_ms;
        write_file(&path, &data)?;
        Ok(if rollover { RolledOver } else { Accepted })
    }

    pub(crate) fn accepted_rollover_reset(
        &self,
        agent: &str,
        project_id: &str,
        session_id: Option<&str>,
        now_ms: i64,
    ) -> anyhow::Result<Option<i64>> {
        let scope = EpisodeScope::new(agent, project_id, session_id);
        let Some(key) = scope.usage_key() else {
            return Ok(None);
        };
        let _guard = self.gate.lock().unwrap_or_else(|p| p.into_inner());
        let file = read_file(&self.path())?;
        Ok(file
            .usage_windows
            .get(&key)
            .and_then(|window| window.early_rollover_reset(now_ms)))
    }

    /// Preserve the guide across a daemon restart between prompt and Stop.
    pub(crate) fn prepare_question_guide(
        &self,
        key: &str,
        now_ms: i64,
        refresh: bool,
    ) -> anyhow::Result<bool> {
        let _guard = self
            .gate
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let path = self.path();
        let mut data = read_file(&path)?;
        if !refresh
            && data
                .question_guides
                .get(key)
                .is_some_and(|until| *until > now_ms)
        {
            return Ok(false);
        }
        data.question_guides.retain(|_, until| *until > now_ms);
        data.question_guides.insert(
            key.to_owned(),
            now_ms.saturating_add(crate::trigger_mark::FIVE_HOUR_WINDOW_MS),
        );
        write_file(&path, &data)?;
        Ok(true)
    }

    pub(crate) fn has_question_guide(&self, key: &str, now_ms: i64) -> anyhow::Result<bool> {
        let _guard = self
            .gate
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        Ok(read_file(&self.path())?
            .question_guides
            .get(key)
            .is_some_and(|until| *until > now_ms))
    }

    pub fn begin_or_load(&self, key: EpisodeKey, now_ms: i64) -> anyhow::Result<Episode> {
        self.mutate(now_ms, |data| {
            let episode_id = episode_id(&key);
            let episode = data
                .episodes
                .entry(episode_id.clone())
                .or_insert_with(|| Episode {
                    episode_id,
                    key,
                    state: EpisodeState::Detected,
                    created_at_ms: now_ms,
                    updated_at_ms: now_ms,
                    reset_estimated: false,
                    decision: None,
                    custom_instruction: None,
                    capsule_id: None,
                    offer_cwd: None,
                    superseded_by_rollover: false,
                });
            Ok(episode.clone())
        })
    }

    /// Persist the offer before emitting hook output. An unanswered, cancelled
    /// or unobserved host question counts for the entire window, including
    /// after the daemon restarts. The singleton daemon serializes these writes.
    pub fn offer_question(
        &self,
        agent: &str,
        project_id: &str,
        session_id: Option<&str>,
        cwd: Option<&Path>,
        reported_reset: Option<i64>,
        now_ms: i64,
    ) -> anyhow::Result<(Episode, bool)> {
        let scope = EpisodeScope::new(agent, project_id, session_id);
        let mut reset = reported_reset.filter(|time| *time > now_ms);
        let _guard = self.gate.lock().unwrap_or_else(|p| p.into_inner());
        let path = self.path();
        let mut data = read_file(&path)?;
        let window = scope
            .usage_key()
            .and_then(|key| data.usage_windows.get(&key))
            .filter(|window| window.is_live(now_ms));
        if let Some(window) = window {
            let active_reset = window.early_rollover_reset(now_ms);
            let incompatible = active_reset
                .is_some_and(|active| reset.is_none_or(|reset| !same_usage_window(reset, active)));
            if incompatible || reset.is_some_and(|reset| window.is_retired_reset(reset)) {
                let active = data.episodes.values().filter(|episode| {
                    scope.matches(episode)
                        && !episode.superseded_by_rollover
                        && episode.key.reset_at_ms > now_ms
                });
                let episode = active
                    .max_by_key(|episode| scope.priority(episode))
                    .ok_or_else(|| {
                        anyhow::anyhow!("usage does not match the active checkpoint window")
                    })?;
                return Ok((episode.clone(), false));
            }
            // Reports within the tolerance still belong to the accepted
            // window. A rounded-down report must not expire its question early.
            reset = active_reset.or(reset);
        }
        data.episodes.retain(|_, episode| {
            // A reported reset more than five hours after our first offer
            // belongs to a later window. Allow one second for clock rounding.
            let next_window = episode.reset_estimated
                && !episode.superseded_by_rollover
                && scope.matches(episode)
                && reset.is_some_and(|reset| reset > episode.key.reset_at_ms.saturating_add(1000));
            episode.key.reset_at_ms > now_ms && !next_window
        });
        let active = data
            .episodes
            .values_mut()
            .filter(|episode| {
                scope.matches(episode)
                    && !episode.superseded_by_rollover
                    && window.is_none_or(|window| !window.predates_rollover(episode))
                    && (episode.state != EpisodeState::Detected
                        || episode.key.project_id == project_id)
            })
            .max_by_key(|episode| scope.priority(episode));
        let offer_cwd = cwd.filter(|_| scope.session_wide).map(Path::to_path_buf);
        let (episode, issued) = if let Some(episode) = active {
            let issue = episode.state == EpisodeState::Detected;
            let correct_reset = reset.filter(|_| episode.reset_estimated);
            if !issue && correct_reset.is_none() {
                return Ok((episode.clone(), false));
            }
            if let Some(reset) = correct_reset {
                episode.key.reset_at_ms = reset;
                episode.reset_estimated = false;
            }
            if issue {
                episode.state = EpisodeState::AwaitingDecision;
                if episode.key.project_id == project_id {
                    episode.offer_cwd = offer_cwd;
                }
            }
            episode.updated_at_ms = now_ms;
            (episode.clone(), issue)
        } else {
            let key = EpisodeKey {
                agent: agent.into(),
                project_id: project_id.into(),
                session_id: scope.session_id.into(),
                reset_at_ms: reset.unwrap_or_else(|| {
                    now_ms.saturating_add(crate::trigger_mark::FIVE_HOUR_WINDOW_MS)
                }),
            };
            let episode = Episode {
                episode_id: episode_id(&key),
                key,
                state: EpisodeState::AwaitingDecision,
                created_at_ms: now_ms,
                updated_at_ms: now_ms,
                reset_estimated: reset.is_none(),
                decision: None,
                custom_instruction: None,
                capsule_id: None,
                offer_cwd,
                superseded_by_rollover: false,
            };
            data.episodes
                .insert(episode.episode_id.clone(), episode.clone());
            (episode, true)
        };
        if issued {
            if let Some(window) = window {
                for older in data
                    .episodes
                    .values_mut()
                    .filter(|older| scope.matches(older) && window.predates_rollover(older))
                {
                    older.superseded_by_rollover = true;
                }
            }
        }
        write_file(&path, &data)?;
        Ok((episode, issued))
    }

    pub fn get(&self, episode_id: &str) -> anyhow::Result<Option<Episode>> {
        let _guard = self
            .gate
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        Ok(read_file(&self.path())?.episodes.get(episode_id).cloned())
    }

    pub(crate) fn active_episodes(
        &self,
        agent: &str,
        project_id: &str,
        session_id: Option<&str>,
        now_ms: i64,
    ) -> anyhow::Result<Vec<Episode>> {
        self.active_episodes_in_scope(EpisodeScope::new(agent, project_id, session_id), now_ms)
    }

    pub(crate) fn find_active_in_project(
        &self,
        agent: &str,
        project_id: &str,
        session_id: Option<&str>,
        now_ms: i64,
    ) -> anyhow::Result<Option<Episode>> {
        let mut scope = EpisodeScope::new(agent, project_id, session_id);
        scope.session_wide = false;
        Ok(self
            .active_episodes_in_scope(scope, now_ms)?
            .into_iter()
            .next())
    }

    fn active_episodes_in_scope(
        &self,
        scope: EpisodeScope<'_>,
        now_ms: i64,
    ) -> anyhow::Result<Vec<Episode>> {
        let _guard = self
            .gate
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let data = read_file(&self.path())?;
        let mut active: Vec<_> = data
            .episodes
            .into_values()
            .rev()
            .filter(|episode| {
                scope.matches(episode)
                    && !episode.superseded_by_rollover
                    && episode.key.reset_at_ms > now_ms
            })
            .collect();
        active.sort_by_key(|episode| std::cmp::Reverse(scope.priority(episode)));
        Ok(active)
    }

    pub fn record_decision(
        &self,
        episode_id: &str,
        decision: UserDecision,
        now_ms: i64,
    ) -> anyhow::Result<Episode> {
        self.mutate(now_ms, |data| {
            let episode = required_episode(data, episode_id)?;
            if let Some(existing) = episode.decision {
                anyhow::ensure!(
                    existing == decision,
                    "episode already has a different decision"
                );
                return Ok(episode.clone());
            }
            anyhow::ensure!(
                matches!(
                    episode.state,
                    EpisodeState::Detected
                        | EpisodeState::AskIssued
                        | EpisodeState::AwaitingDecision
                ),
                "episode is not awaiting a decision"
            );
            episode.decision = Some(decision);
            episode.state = match decision {
                UserDecision::Save => EpisodeState::CapsulePending,
                UserDecision::Skip => EpisodeState::Skipped,
                UserDecision::Other => EpisodeState::AwaitingCustomInput,
            };
            episode.updated_at_ms = now_ms;
            Ok(episode.clone())
        })
    }

    pub fn record_custom_instruction(
        &self,
        episode_id: &str,
        instruction: &str,
        now_ms: i64,
    ) -> anyhow::Result<Episode> {
        let instruction = instruction.trim();
        anyhow::ensure!(
            !instruction.is_empty(),
            "custom instruction cannot be empty"
        );
        self.mutate(now_ms, |data| {
            let episode = required_episode(data, episode_id)?;
            anyhow::ensure!(
                episode.state == EpisodeState::AwaitingCustomInput,
                "episode is not awaiting custom input"
            );
            episode.custom_instruction = Some(instruction.to_string());
            episode.state = EpisodeState::CapsulePending;
            episode.updated_at_ms = now_ms;
            Ok(episode.clone())
        })
    }

    pub fn commit_capsule(
        &self,
        episode_id: &str,
        capsule_id: &str,
        now_ms: i64,
    ) -> anyhow::Result<Episode> {
        anyhow::ensure!(!capsule_id.trim().is_empty(), "capsule id cannot be empty");
        self.mutate(now_ms, |data| {
            let episode = required_episode(data, episode_id)?;
            if let Some(existing) = &episode.capsule_id {
                anyhow::ensure!(
                    existing == capsule_id,
                    "episode already committed another capsule"
                );
                return Ok(episode.clone());
            }
            anyhow::ensure!(
                episode.state == EpisodeState::CapsulePending,
                "episode is not waiting for a capsule commit"
            );
            episode.capsule_id = Some(capsule_id.to_string());
            episode.state = EpisodeState::CapsuleCommitted;
            episode.updated_at_ms = now_ms;
            Ok(episode.clone())
        })
    }

    pub fn take_resume(
        &self,
        episode_id: &str,
        now_ms: i64,
    ) -> anyhow::Result<Option<ResumeInstruction>> {
        self.mutate(now_ms, |data| {
            let episode = required_episode(data, episode_id)?;
            if !matches!(
                episode.state,
                EpisodeState::CapsuleCommitted | EpisodeState::Skipped
            ) {
                return Ok(None);
            }
            let resume = ResumeInstruction {
                episode_id: episode.episode_id.clone(),
                skipped: episode.decision == Some(UserDecision::Skip),
                custom_instruction: episode.custom_instruction.clone(),
                capsule_id: episode.capsule_id.clone(),
            };
            episode.state = EpisodeState::ResumeIssued;
            episode.updated_at_ms = now_ms;
            Ok(Some(resume))
        })
    }

    pub fn complete_resume(&self, episode_id: &str, now_ms: i64) -> anyhow::Result<Episode> {
        self.mutate(now_ms, |data| {
            let episode = required_episode(data, episode_id)?;
            if episode.state == EpisodeState::Completed {
                return Ok(episode.clone());
            }
            anyhow::ensure!(
                episode.state == EpisodeState::ResumeIssued,
                "episode has not issued a resume instruction"
            );
            episode.state = EpisodeState::Completed;
            episode.updated_at_ms = now_ms;
            Ok(episode.clone())
        })
    }

    fn mutate<T>(
        &self,
        now_ms: i64,
        mutate: impl FnOnce(&mut EpisodeFile) -> anyhow::Result<T>,
    ) -> anyhow::Result<T> {
        let _guard = self
            .gate
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let path = self.path();
        let mut data = read_file(&path)?;
        data.episodes
            .retain(|_, episode| episode.key.reset_at_ms > now_ms);
        let result = mutate(&mut data)?;
        write_file(&path, &data)?;
        Ok(result)
    }
}

fn write_file(path: &Path, data: &EpisodeFile) -> anyhow::Result<()> {
    let bytes = serde_json::to_vec_pretty(data)?;
    Ok(write_atomic_with(path, &bytes, |from, to| {
        std::fs::rename(from, to)
    })?)
}

fn required_episode<'a>(
    data: &'a mut EpisodeFile,
    episode_id: &str,
) -> anyhow::Result<&'a mut Episode> {
    data.episodes
        .get_mut(episode_id)
        .ok_or_else(|| anyhow::anyhow!("checkpoint episode not found: {episode_id}"))
}

fn episode_id(key: &EpisodeKey) -> String {
    let mut hasher = Sha256::new();
    hasher.update(key.agent.as_bytes());
    hasher.update([0]);
    hasher.update(key.project_id.as_bytes());
    hasher.update([0]);
    hasher.update(key.session_id.as_bytes());
    hasher.update([0]);
    hasher.update(key.reset_at_ms.to_le_bytes());
    let digest = hasher.finalize();
    let mut id = String::from("episode-");
    for byte in &digest[..12] {
        use std::fmt::Write as _;
        let _ = write!(&mut id, "{byte:02x}");
    }
    id
}

fn read_file(path: &Path) -> anyhow::Result<EpisodeFile> {
    let backup = path.with_extension("json.bak");
    if !path.exists() && backup.exists() {
        std::fs::rename(&backup, path)?;
    }
    match std::fs::read(path) {
        Ok(bytes) => Ok(serde_json::from_slice(&bytes)?),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(EpisodeFile::default()),
        Err(error) => Err(error.into()),
    }
}

fn write_atomic_with<R>(path: &Path, bytes: &[u8], mut rename: R) -> std::io::Result<()>
where
    R: FnMut(&Path, &Path) -> std::io::Result<()>,
{
    if let Some(parent) = path.parent() {
        ai_handoff_core::secure_fs::ensure_private_dir(parent)?;
    }
    let temporary = path.with_extension("json.tmp");
    let backup = path.with_extension("json.bak");
    let _ = std::fs::remove_file(&temporary);
    if path.exists() {
        let _ = std::fs::remove_file(&backup);
    }
    ai_handoff_core::secure_fs::write_private_file(&temporary, bytes)?;

    if !path.exists() {
        return match rename(&temporary, path) {
            Ok(()) => Ok(()),
            Err(error) => {
                let _ = std::fs::remove_file(&temporary);
                Err(error)
            }
        };
    }

    if let Err(error) = rename(path, &backup) {
        let _ = std::fs::remove_file(&temporary);
        return Err(error);
    }
    match rename(&temporary, path) {
        Ok(()) => {
            let _ = std::fs::remove_file(&backup);
            Ok(())
        }
        Err(error) => {
            let _ = std::fs::remove_file(&temporary);
            if let Err(restore_error) = rename(&backup, path) {
                return Err(std::io::Error::other(format!(
                    "{error}; restoring prior checkpoint episodes failed: {restore_error}"
                )));
            }
            Err(error)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(project: &str, session: &str, reset_at_ms: i64) -> EpisodeKey {
        EpisodeKey {
            agent: "codex".into(),
            project_id: project.into(),
            session_id: session.into(),
            reset_at_ms,
        }
    }

    const OLD_RESET: i64 = 12_000_000;
    const NEW_RESET: i64 = 16_000_000;

    fn observe(
        store: &EpisodeStore,
        agent: &str,
        stream: &str,
        at: i64,
        reset: i64,
        used: f64,
    ) -> UsageObservationOutcome {
        store
            .observe_usage(
                agent,
                "p",
                Some("session"),
                UsageObservation {
                    stream_id: stream,
                    captured_at_ms: at,
                    resets_at_ms: reset,
                    used_percent: used,
                    threshold: 75.0,
                },
                at,
            )
            .unwrap()
    }

    #[test]
    fn early_rollover_survives_restart_and_preserves_the_prior_answer() {
        for agent in ["codex", "claude-code"] {
            let home = tempfile::tempdir().unwrap();
            let store = EpisodeStore::new(home.path());
            let offer = |store: &EpisodeStore, project, reset, now| {
                store
                    .offer_question(agent, project, Some("session"), None, reset, now)
                    .unwrap()
            };
            assert_eq!(
                observe(&store, agent, "stream", 1_000, OLD_RESET, 95.0),
                UsageObservationOutcome::Accepted
            );
            let (old, issued) = offer(&store, "p", Some(OLD_RESET), 1_000);
            assert!(issued);
            assert_eq!(
                observe(&store, agent, "stream", 2_000, NEW_RESET, 5.0),
                UsageObservationOutcome::RolledOver
            );

            let restarted = EpisodeStore::new(home.path());
            assert_eq!(
                restarted
                    .accepted_rollover_reset(agent, "other", Some("session"), 3_000)
                    .unwrap(),
                Some(NEW_RESET)
            );
            assert_eq!(
                restarted
                    .active_episodes(agent, "other", Some("session"), 3_000)
                    .unwrap(),
                vec![old.clone()]
            );
            assert_eq!(
                observe(&restarted, agent, "stream", 3_000, OLD_RESET, 99.0),
                UsageObservationOutcome::Stale
            );
            assert!(!offer(&restarted, "other", Some(OLD_RESET), 3_000).1);
            assert!(!offer(&restarted, "other", None, 3_000).1);

            assert_eq!(
                observe(&restarted, agent, "stream", 4_000, NEW_RESET, 85.0),
                UsageObservationOutcome::Accepted
            );
            let (new, issued) = offer(&restarted, "other", Some(NEW_RESET - 40_000), 4_000);
            assert!(issued);
            assert_eq!(new.key.project_id, "other");
            assert_eq!(new.key.reset_at_ms, NEW_RESET);
            assert_ne!(new.episode_id, old.episode_id);
            assert_eq!(
                restarted
                    .active_episodes(agent, "p", Some("session"), 4_001)
                    .unwrap(),
                vec![new]
            );
            assert_eq!(
                restarted
                    .record_decision(&old.episode_id, UserDecision::Save, 4_001)
                    .unwrap()
                    .state,
                EpisodeState::CapsulePending
            );
            let (same, issued) = offer(&restarted, "third", Some(NEW_RESET), NEW_RESET - 20_000);
            assert!(
                !issued,
                "rounding must not reissue before the accepted deadline"
            );
            assert_eq!(same.key.project_id, "other");
        }
    }

    #[test]
    fn early_rollover_requires_a_matching_confirmed_offer_and_a_fresh_drop() {
        let home = tempfile::tempdir().unwrap();
        let store = EpisodeStore::new(home.path());
        assert_eq!(
            observe(&store, "codex", "stream", 1_000, OLD_RESET, 92.0),
            UsageObservationOutcome::Accepted
        );
        assert_eq!(
            observe(&store, "codex", "stream", 2_000, NEW_RESET, 5.0),
            UsageObservationOutcome::Accepted
        );
        let (_, issued) = store
            .offer_question("codex", "p", Some("session"), None, Some(OLD_RESET), 2_001)
            .unwrap();
        assert!(issued);
        assert_eq!(
            observe(&store, "codex", "stream", 3_000, OLD_RESET, 92.0),
            UsageObservationOutcome::Accepted
        );
        for (stream, at, reset, used) in [
            ("stream", 4_000, OLD_RESET + 1_000, 5.0),
            ("stream", 5_000, NEW_RESET, 78.0),
            ("stream", 5_100, NEW_RESET, 74.0),
            ("other", 6_000, NEW_RESET, 6.0),
        ] {
            assert_eq!(
                observe(&store, "codex", stream, at, reset, used),
                UsageObservationOutcome::Accepted
            );
        }
        assert_eq!(
            observe(&store, "codex", "stream", 4_500, NEW_RESET, 6.0),
            UsageObservationOutcome::Stale
        );
        assert_eq!(
            store
                .accepted_rollover_reset("codex", "p", Some("session"), 7_000)
                .unwrap(),
            None
        );
        assert_eq!(
            observe(&store, "codex", "stream", 7_000, NEW_RESET, 6.0),
            UsageObservationOutcome::RolledOver
        );
    }

    #[test]
    fn early_rollover_orders_delayed_samples_by_capture_and_offers_by_delivery() {
        let home = tempfile::tempdir().unwrap();
        let store = EpisodeStore::new(home.path());
        assert_eq!(
            observe(&store, "codex", "stream", 1_000, OLD_RESET, 95.0),
            UsageObservationOutcome::Accepted
        );
        let offer = |reset| {
            store
                .offer_question("codex", "p", Some("session"), None, Some(reset), 3_000)
                .unwrap()
        };
        let (old, issued) = offer(OLD_RESET);
        assert!(issued);
        assert_eq!(
            store
                .observe_usage(
                    "codex",
                    "p",
                    Some("session"),
                    UsageObservation {
                        stream_id: "stream",
                        captured_at_ms: 2_000,
                        resets_at_ms: NEW_RESET,
                        used_percent: 5.0,
                        threshold: 75.0,
                    },
                    3_000,
                )
                .unwrap(),
            UsageObservationOutcome::RolledOver
        );
        let (new, issued) = offer(NEW_RESET);
        assert!(issued);
        assert_ne!(old.episode_id, new.episode_id);
        assert_eq!(
            store
                .active_episodes("codex", "p", Some("session"), 3_001)
                .unwrap(),
            vec![new]
        );
    }

    #[test]
    fn early_rollover_before_a_shorter_deadline_does_not_reactivate_the_old_offer() {
        let home = tempfile::tempdir().unwrap();
        let store = EpisodeStore::new(home.path());
        let early_reset = OLD_RESET - 600_000;
        let following_reset = OLD_RESET + 600_000;
        observe(&store, "codex", "old-stream", 1_000, OLD_RESET, 95.0);
        let (old, issued) = store
            .offer_question("codex", "p", Some("session"), None, Some(OLD_RESET), 1_000)
            .unwrap();
        assert!(issued);
        assert_eq!(
            observe(&store, "codex", "old-stream", 2_000, early_reset, 5.0),
            UsageObservationOutcome::RolledOver
        );

        // This window never crossed the threshold before it expired. A fresh
        // sample for the following window cannot resurrect the retired offer.
        let now = early_reset + 1;
        assert_eq!(
            observe(&store, "codex", "new-stream", now, following_reset, 80.0),
            UsageObservationOutcome::Accepted
        );
        let (new, issued) = store
            .offer_question(
                "codex",
                "p",
                Some("session"),
                None,
                Some(following_reset),
                now,
            )
            .unwrap();
        assert!(issued);
        assert_ne!(old.episode_id, new.episode_id);
    }

    #[test]
    fn separate_projects_and_sessions_get_separate_episodes() {
        let home = tempfile::tempdir().unwrap();
        let store = EpisodeStore::new(home.path());

        let first = store.begin_or_load(key("p1", "s1", 10_000), 100).unwrap();
        let other_session = store.begin_or_load(key("p1", "s2", 10_000), 100).unwrap();
        let other_project = store.begin_or_load(key("p2", "s1", 10_000), 100).unwrap();

        assert_ne!(first.episode_id, other_session.episode_id);
        assert_ne!(first.episode_id, other_project.episode_id);
        assert_eq!(store.get(&first.episode_id).unwrap().unwrap(), first);
    }

    #[test]
    fn question_survives_expired_lease_and_restart_until_window_reset() {
        let home = tempfile::tempdir().unwrap();
        let store = EpisodeStore::new(home.path());
        let offer = |store: &EpisodeStore, now, reset| {
            store
                .offer_question("claude-code", "p", Some("s"), None, reset, now)
                .unwrap()
        };
        let (first, fired) = offer(&store, 100, None);
        assert!(fired);
        assert_eq!(
            first.key.reset_at_ms,
            100 + crate::trigger_mark::FIVE_HOUR_WINDOW_MS
        );
        let reopened = EpisodeStore::new(home.path());
        let (same, fired) = offer(&reopened, 35_000, Some(50_000));
        assert!(!fired);
        assert_eq!(first.episode_id, same.episode_id);
        assert_eq!(same.key.reset_at_ms, 50_000);
        assert!(!offer(&reopened, 49_999, None).1);
        let (next, fired) = offer(&reopened, 50_000, Some(75_000));
        assert!(fired);
        assert_ne!(first.episode_id, next.episode_id);
    }

    #[test]
    fn offers_with_a_session_survive_project_changes_until_reset() {
        let home = tempfile::tempdir().unwrap();
        let store = EpisodeStore::new(home.path());
        for (agent, session, shares_across_projects) in [
            ("codex", Some("session"), true),
            ("codex", Some("  "), false),
            ("claude-code", Some("session"), true),
            ("claude-code", None, false),
        ] {
            let session_dir = tempfile::tempdir_in(home.path()).unwrap();
            let first_project = format!("{}-original", session_dir.path().display());
            let next_project = format!("{}-moved", session_dir.path().display());
            let (first, issued) = store
                .offer_question(
                    agent,
                    &first_project,
                    session,
                    Some(Path::new("original")),
                    Some(10_000),
                    1_000,
                )
                .unwrap();
            assert!(issued);
            store
                .record_decision(&first.episode_id, UserDecision::Skip, 1_001)
                .unwrap();
            let (after_move, issued) = store
                .offer_question(
                    agent,
                    &next_project,
                    session,
                    Some(Path::new("moved")),
                    Some(10_001),
                    2_000,
                )
                .unwrap();
            assert_eq!(issued, !shares_across_projects);
            if shares_across_projects {
                assert_eq!(after_move.episode_id, first.episode_id);
                assert_eq!(after_move.offer_cwd.as_deref(), Some(Path::new("original")));
                let (other_session, issued) = store
                    .offer_question(
                        agent,
                        &next_project,
                        Some("different-session"),
                        None,
                        Some(10_000),
                        2_001,
                    )
                    .unwrap();
                assert!(issued);
                assert_ne!(other_session.episode_id, first.episode_id);
            }
            let (new_window, issued) = store
                .offer_question(
                    agent,
                    &next_project,
                    session,
                    Some(Path::new("moved")),
                    Some(20_000),
                    11_000,
                )
                .unwrap();
            assert!(issued);
            assert_eq!(new_window.key.project_id, next_project);
        }
    }

    #[test]
    fn confirmed_new_window_replaces_an_estimated_expiry() {
        let home = tempfile::tempdir().unwrap();
        let store = EpisodeStore::new(home.path());
        let (old, _) = store
            .offer_question("codex", "p", Some("s"), None, None, 1_000)
            .unwrap();
        let next_reset = old.key.reset_at_ms + 60_000;
        let (new, issued) = store
            .offer_question("codex", "p", Some("s"), None, Some(next_reset), 70_000)
            .unwrap();
        assert!(issued);
        assert_ne!(old.episode_id, new.episode_id);
        assert!(
            !store
                .offer_question("codex", "p", Some("s"), None, Some(next_reset), 75_000)
                .unwrap()
                .1
        );
    }

    #[test]
    fn save_decision_commits_once_and_resumes_once() {
        let home = tempfile::tempdir().unwrap();
        let store = EpisodeStore::new(home.path());
        let episode = store.begin_or_load(key("p", "s", 10_000), 100).unwrap();

        let pending = store
            .record_decision(&episode.episode_id, UserDecision::Save, 110)
            .unwrap();
        assert_eq!(pending.state, EpisodeState::CapsulePending);
        let committed = store
            .commit_capsule(&episode.episode_id, "cap-1", 120)
            .unwrap();
        assert_eq!(committed.state, EpisodeState::CapsuleCommitted);
        assert_eq!(committed.capsule_id.as_deref(), Some("cap-1"));
        assert_eq!(
            store
                .commit_capsule(&episode.episode_id, "cap-1", 121)
                .unwrap(),
            committed
        );

        let resume = store
            .take_resume(&episode.episode_id, 130)
            .unwrap()
            .unwrap();
        assert!(!resume.skipped);
        assert_eq!(resume.capsule_id.as_deref(), Some("cap-1"));
        assert!(store
            .take_resume(&episode.episode_id, 131)
            .unwrap()
            .is_none());
        let completed = store.complete_resume(&episode.episode_id, 140).unwrap();
        assert_eq!(completed.state, EpisodeState::Completed);
    }

    #[test]
    fn skip_decision_resumes_without_a_capsule() {
        let home = tempfile::tempdir().unwrap();
        let store = EpisodeStore::new(home.path());
        let episode = store.begin_or_load(key("p", "s", 10_000), 100).unwrap();

        let skipped = store
            .record_decision(&episode.episode_id, UserDecision::Skip, 110)
            .unwrap();
        assert_eq!(skipped.state, EpisodeState::Skipped);
        let resume = store
            .take_resume(&episode.episode_id, 120)
            .unwrap()
            .unwrap();
        assert!(resume.skipped);
        assert!(resume.capsule_id.is_none());
    }

    #[test]
    fn other_decision_waits_for_custom_instruction_then_saves() {
        let home = tempfile::tempdir().unwrap();
        let store = EpisodeStore::new(home.path());
        let episode = store.begin_or_load(key("p", "s", 10_000), 100).unwrap();

        let awaiting = store
            .record_decision(&episode.episode_id, UserDecision::Other, 110)
            .unwrap();
        assert_eq!(awaiting.state, EpisodeState::AwaitingCustomInput);
        let pending = store
            .record_custom_instruction(&episode.episode_id, "include test logs", 120)
            .unwrap();
        assert_eq!(pending.state, EpisodeState::CapsulePending);
        assert_eq!(
            pending.custom_instruction.as_deref(),
            Some("include test logs")
        );
    }

    #[test]
    fn episodes_reload_from_json() {
        let home = tempfile::tempdir().unwrap();
        let first_store = EpisodeStore::new(home.path());
        let episode = first_store
            .begin_or_load(key("p", "s", 10_000), 100)
            .unwrap();
        first_store
            .record_decision(&episode.episode_id, UserDecision::Save, 110)
            .unwrap();

        let reloaded = EpisodeStore::new(home.path())
            .get(&episode.episode_id)
            .unwrap()
            .unwrap();
        assert_eq!(reloaded.state, EpisodeState::CapsulePending);
    }

    #[test]
    fn finds_the_active_episode_without_knowing_reset_time() {
        let home = tempfile::tempdir().unwrap();
        let store = EpisodeStore::new(home.path());
        let episode = store.begin_or_load(key("p", "s", 10_000), 100).unwrap();

        assert_eq!(
            store
                .find_active_in_project("codex", "p", Some("s"), 500)
                .unwrap(),
            Some(episode)
        );
        assert!(store
            .find_active_in_project("codex", "p", Some("other"), 500)
            .unwrap()
            .is_none());
        assert!(store
            .find_active_in_project("codex", "p", Some("s"), 10_000)
            .unwrap()
            .is_none());
    }

    #[test]
    fn failed_atomic_replace_restores_the_prior_file() {
        let home = tempfile::tempdir().unwrap();
        let path = home.path().join("checkpoint-episodes.json");
        std::fs::write(&path, b"prior").unwrap();
        let calls = std::cell::Cell::new(0);

        let error = write_atomic_with(&path, b"next", |from, to| {
            calls.set(calls.get() + 1);
            if calls.get() == 2 {
                Err(std::io::Error::other("simulated replace failure"))
            } else {
                std::fs::rename(from, to)
            }
        })
        .unwrap_err();

        assert!(error.to_string().contains("simulated replace failure"));
        assert_eq!(std::fs::read(&path).unwrap(), b"prior");
    }
}
