use ai_handoff_core::capsule::AgentKind;
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

pub const FIVE_HOUR_WINDOW_MS: i64 = 5 * 60 * 60 * 1000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TriggerMarkOutcome {
    pub fired: bool,
    pub expires_at_ms: i64,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
struct TriggerMark {
    fired_at_ms: i64,
    expires_at_ms: i64,
}

type TriggerMarks = BTreeMap<String, TriggerMark>;

pub fn mark_path(home: &Path) -> PathBuf {
    home.join("store").join("trigger-marks.json")
}

pub fn check_and_record(
    agent: &AgentKind,
    now_ms: i64,
    resets_at_ms: Option<i64>,
) -> TriggerMarkOutcome {
    check_and_record_at(&ai_handoff_core::paths::home(), agent, now_ms, resets_at_ms)
}

pub fn check_and_record_at(
    home: &Path,
    agent: &AgentKind,
    now_ms: i64,
    resets_at_ms: Option<i64>,
) -> TriggerMarkOutcome {
    // Both agents share the same file and temporary path. Guard the entire
    // read/check/write, including the decision to fire.
    static MARKS: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _guard = MARKS.lock().unwrap_or_else(|p| p.into_inner());
    let path = mark_path(home);
    let mut marks = read_marks(&path).unwrap_or_default();
    let key = agent_key(agent);

    if let Some(existing) = marks.get(key) {
        if now_ms < existing.expires_at_ms {
            return TriggerMarkOutcome {
                fired: false,
                expires_at_ms: existing.expires_at_ms,
            };
        }
    }

    let expires_at_ms = resets_at_ms
        .filter(|reset| *reset > now_ms)
        .unwrap_or_else(|| now_ms.saturating_add(FIVE_HOUR_WINDOW_MS));
    marks.insert(
        key.to_string(),
        TriggerMark {
            fired_at_ms: now_ms,
            expires_at_ms,
        },
    );
    let _ = write_marks(&path, &marks);

    TriggerMarkOutcome {
        fired: true,
        expires_at_ms,
    }
}

fn agent_key(agent: &AgentKind) -> &'static str {
    match agent {
        AgentKind::ClaudeCode => "claude-code",
        AgentKind::Codex => "codex",
    }
}

fn read_marks(path: &Path) -> Option<TriggerMarks> {
    let bytes = std::fs::read(path).ok()?;
    serde_json::from_slice(&bytes).ok()
}

fn write_marks(path: &Path, marks: &TriggerMarks) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension("json.tmp");
    let json = serde_json::to_vec_pretty(marks)?;
    std::fs::write(&tmp, json)?;
    match std::fs::rename(&tmp, path) {
        Ok(()) => Ok(()),
        Err(err) => {
            let _ = std::fs::remove_file(&tmp);
            Err(err)
        }
    }
}

#[test]
fn racing_sessions_fire_once_per_agent_without_losing_other_marks() {
    use std::sync::Barrier;
    let home = tempfile::tempdir().unwrap();
    let gate = Barrier::new(8);
    let mut fired = [0; 2];
    std::thread::scope(|scope| {
        let threads: Vec<_> = (0..8)
            .map(|i| {
                let gate = &gate;
                let path = home.path();
                scope.spawn(move || {
                    let agent = if i % 2 == 0 {
                        AgentKind::Codex
                    } else {
                        AgentKind::ClaudeCode
                    };
                    gate.wait();
                    check_and_record_at(path, &agent, 100, None).fired
                })
            })
            .collect();
        for (i, thread) in threads.into_iter().enumerate() {
            fired[i % 2] += usize::from(thread.join().unwrap());
        }
    });
    assert_eq!(fired, [1, 1]);
    assert_eq!(read_marks(&mark_path(home.path())).unwrap().len(), 2);
}
