use crate::protocol::{Request, Response};
use ai_handoff_core::paths::{dead_letter_dir, requests_dir, responses_dir};
use std::path::Path;
use std::time::Duration;

pub trait Handler {
    fn handle(&self, req: &Request) -> Response;
}

mod pool;

pub fn serve_once(handler: &dyn Handler) -> usize {
    let mut processed = 0;
    for path in request_paths() {
        let Some((req, _)) = read_request(&path) else {
            continue;
        };
        if publish(&path, &handler.handle(&req)) {
            processed += 1;
        }
    }
    processed
}

fn request_paths() -> Vec<std::path::PathBuf> {
    let Ok(entries) = std::fs::read_dir(requests_dir()) else {
        let _ = ensure_ipc_dirs();
        return Vec::new();
    };
    // read_dir order is unspecified. Older submissions go first, with a
    // deterministic tie-break for filesystems with coarse timestamps.
    let mut paths: Vec<_> = entries
        .flatten()
        .filter_map(|entry| {
            let path = entry.path();
            is_request_file(&path).then(|| (entry.metadata().and_then(|m| m.modified()).ok(), path))
        })
        .collect();
    paths.sort_unstable();
    paths.into_iter().map(|(_, path)| path).collect()
}

fn read_request(path: &Path) -> Option<(Request, Vec<u8>)> {
    let bytes = std::fs::read(path).ok()?;
    // The id is used as a response filename by the unsandboxed daemon.
    match serde_json::from_slice::<Request>(&bytes) {
        Ok(req) if valid_request_id(&req.request_id) => Some((req, bytes)),
        _ => {
            move_to_dead_letter(path);
            None
        }
    }
}

fn publish(path: &Path, response: &Response) -> bool {
    if write_response(response).is_err() {
        return false;
    }
    let _ = std::fs::remove_file(path);
    true
}

/// The idle-poll ceiling for [`serve_forever`]'s adaptive backoff. Clients wait
/// up to 1.5s for a response by default, so a 400ms worst-case pickup delay
/// stays well inside that budget while keeping the idle daemon near-silent.
const MAX_IDLE_POLL: Duration = Duration::from_millis(400);

pub fn serve_forever(handler: &(dyn Handler + Sync), poll: Duration) -> ! {
    let _ = ensure_ipc_dirs();
    serve_forever_prepared(handler, poll)
}

/// The daemon already prepared the directories before taking its singleton lock.
pub fn serve_forever_prepared(handler: &(dyn Handler + Sync), poll: Duration) -> ! {
    pool::serve(handler, poll, None);
    unreachable!("a persistent server has no idle deadline")
}

pub fn serve_until_idle(
    handler: &(dyn Handler + Sync),
    poll: Duration,
    idle_timeout: Duration,
) -> usize {
    let _ = ensure_ipc_dirs();
    serve_until_idle_prepared(handler, poll, idle_timeout)
}

/// Like [`serve_until_idle`] after [`ensure_ipc_dirs`] has already run.
pub fn serve_until_idle_prepared(
    handler: &(dyn Handler + Sync),
    poll: Duration,
    idle_timeout: Duration,
) -> usize {
    pool::serve(handler, poll, Some(idle_timeout))
}

/// Create the IPC tree. Called once at daemon startup and again only if the
/// request dir disappears — never in the hot poll loop.
///
/// Only the HOME and IPC ROOT are hardened private. The subdirectories must
/// INHERIT the root ACL: on Windows the Codex sandbox grants its restricted
/// token an ACE on the IPC root (a configured writable root), and hardening
/// the subdirs with `/inheritance:r` stripped that ACE — sandboxed hooks then
/// could not write requests or read responses, and every hook degraded to
/// `daemon_unavailable` even with the daemon running. ensure_inherited_subdir
/// also repairs dirs broken by older versions.
pub fn ensure_ipc_dirs() -> std::io::Result<()> {
    use ai_handoff_core::{paths, secure_fs};
    secure_fs::ensure_private_dir(&paths::home())?;
    secure_fs::ensure_private_dir(&paths::ipc_dir())?;
    secure_fs::ensure_inherited_subdir(&requests_dir())?;
    secure_fs::ensure_inherited_subdir(&responses_dir())?;
    secure_fs::ensure_inherited_subdir(&dead_letter_dir())
}

/// A request id must be a plain token (UUIDs and the test ids qualify): it is
/// used verbatim as a file name under `responses/`.
fn valid_request_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

fn is_request_file(path: &Path) -> bool {
    path.is_file() && path.extension().and_then(|ext| ext.to_str()) == Some("json")
}

fn write_response(resp: &Response) -> std::io::Result<()> {
    let dir = responses_dir();
    let path = dir.join(format!("{}.json", resp.request_id));
    let tmp = dir.join(format!("{}.json.tmp", resp.request_id));
    let bytes = serde_json::to_vec(resp)?;
    // Shared (inheriting) write: a response hardened with an explicit private
    // ACL cannot be READ by a sandboxed hook, so the client would time out
    // and report daemon_unavailable even though we answered.
    ai_handoff_core::secure_fs::write_shared_atomic(&path, &tmp, &bytes)?;
    Ok(())
}

fn move_to_dead_letter(path: &Path) {
    let _ = ai_handoff_core::secure_fs::ensure_inherited_subdir(&dead_letter_dir());
    if let Some(name) = path.file_name() {
        let dest = dead_letter_dir().join(name);
        let _ = std::fs::remove_file(&dest);
        if std::fs::rename(path, &dest).is_err() {
            let _ = std::fs::remove_file(path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::{ClientInfo, Request, Response, Status, VERSION};
    use crate::test_support::env_lock;
    use ai_handoff_core::paths::{dead_letter_dir, requests_dir, responses_dir};
    use serde_json::json;

    struct EchoHandler;
    impl Handler for EchoHandler {
        fn handle(&self, req: &Request) -> Response {
            Response {
                version: VERSION,
                request_id: req.request_id.clone(),
                status: Status::Ok,
                hook_stdout: json!({ "ok": true }),
                warnings: vec![],
                diagnostics: json!({}),
            }
        }
    }

    fn sample_request(id: &str) -> Request {
        Request {
            version: VERSION,
            request_id: id.into(),
            kind: "hook_event".into(),
            agent: "codex".into(),
            event: "stop".into(),
            received_at: "2026-06-25T12:34:56Z".into(),
            cwd: "/repo".into(),
            session_id: None,
            turn_id: None,
            raw_hook_input: json!({}),
            client: ClientInfo {
                binary_version: "2.0.0-mvp".into(),
                pid: 1,
                platform: "windows".into(),
            },
        }
    }

    #[test]
    fn serve_once_writes_response_and_deletes_request() {
        let _guard = env_lock();
        let home = tempfile::tempdir().unwrap();
        std::env::set_var("AI_HANDOFF_HOME", home.path());
        std::fs::create_dir_all(requests_dir()).unwrap();
        std::fs::create_dir_all(responses_dir()).unwrap();
        let req = sample_request("req-server");
        let req_path = requests_dir().join("req-server.json");
        std::fs::write(&req_path, serde_json::to_vec(&req).unwrap()).unwrap();

        assert_eq!(serve_once(&EchoHandler), 1);
        assert!(!req_path.exists());
        let resp: Response = serde_json::from_slice(
            &std::fs::read(responses_dir().join("req-server.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(resp.request_id, "req-server");
        assert_eq!(resp.hook_stdout["ok"], true);
        std::env::remove_var("AI_HANDOFF_HOME");
    }

    #[test]
    fn serve_once_dead_letters_path_traversal_request_ids() {
        let _guard = env_lock();
        let home = tempfile::tempdir().unwrap();
        std::env::set_var("AI_HANDOFF_HOME", home.path());
        std::fs::create_dir_all(requests_dir()).unwrap();
        std::fs::create_dir_all(responses_dir()).unwrap();
        // A well-formed request whose id tries to escape the responses dir.
        let req = sample_request("../../escape");
        let req_path = requests_dir().join("evil.json");
        std::fs::write(&req_path, serde_json::to_vec(&req).unwrap()).unwrap();

        assert_eq!(serve_once(&EchoHandler), 0);
        assert!(!req_path.exists(), "request must be consumed");
        assert!(
            dead_letter_dir().join("evil.json").exists(),
            "invalid ids go to dead-letter"
        );
        // Nothing may be written outside responses/ — the traversal target
        // would land at <home>/escape.json.
        assert!(!home.path().join("escape.json").exists());
        assert_eq!(
            std::fs::read_dir(responses_dir()).unwrap().count(),
            0,
            "no response file for a rejected id"
        );
        std::env::remove_var("AI_HANDOFF_HOME");
    }

    #[test]
    fn valid_request_id_accepts_uuid_and_rejects_separators() {
        assert!(valid_request_id("0197e5c3-1111-2222-3333-444455556666"));
        assert!(valid_request_id("req-server_1"));
        assert!(!valid_request_id(""));
        assert!(!valid_request_id("../../escape"));
        assert!(!valid_request_id("a/b"));
        assert!(!valid_request_id("a\\b"));
        assert!(!valid_request_id("a.b"));
        assert!(!valid_request_id(&"x".repeat(65)));
    }

    #[test]
    fn serve_once_moves_malformed_requests_to_dead_letter() {
        let _guard = env_lock();
        let home = tempfile::tempdir().unwrap();
        std::env::set_var("AI_HANDOFF_HOME", home.path());
        std::fs::create_dir_all(requests_dir()).unwrap();
        let req_path = requests_dir().join("bad.json");
        std::fs::write(&req_path, b"not json").unwrap();

        assert_eq!(serve_once(&EchoHandler), 0);
        assert!(!req_path.exists());
        assert!(dead_letter_dir().join("bad.json").exists());
        std::env::remove_var("AI_HANDOFF_HOME");
    }

    #[test]
    fn serve_until_idle_returns_after_timeout_without_requests() {
        let _guard = env_lock();
        let home = tempfile::tempdir().unwrap();
        std::env::set_var("AI_HANDOFF_HOME", home.path());

        let started = std::time::Instant::now();
        let processed = serve_until_idle(
            &EchoHandler,
            Duration::from_millis(1),
            Duration::from_millis(20),
        );

        assert_eq!(processed, 0);
        assert!(started.elapsed() >= Duration::from_millis(20));
        assert!(started.elapsed() < Duration::from_secs(1));
        std::env::remove_var("AI_HANDOFF_HOME");
    }
}
