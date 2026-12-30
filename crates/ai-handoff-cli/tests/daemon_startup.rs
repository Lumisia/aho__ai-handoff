use std::io::Write;
use std::process::Stdio;
use std::time::{Duration, Instant};

#[test]
fn concurrent_cold_hooks_get_real_responses_from_one_host() {
    let home = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    std::fs::write(
        home.path().join("config.toml"),
        "[daemon]\nidle_timeout_seconds = 1\n[triggers.five_hour]\nmode = \"ask\"\n",
    )
    .unwrap();

    // Exercise the installed layout (CLI and native host side by side) with
    // no installer state, so a test never addresses a user's scheduled task.
    let start = |session: &str| {
        let mut child =
            ai_handoff_core::process::no_window_command(env!("CARGO_BIN_EXE_ai-handoff"))
                .args(["hook", "session-start", "--agent", "codex"])
                .current_dir(project.path())
                .env("AI_HANDOFF_HOME", home.path())
                .env("CODEX_HOME", home.path().join("codex"))
                .env_remove("AI_HANDOFF_NO_DAEMON_AUTOSTART")
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap();
        let input = serde_json::json!({"session_id": session, "cwd": project.path()});
        child
            .stdin
            .take()
            .unwrap()
            .write_all(input.to_string().as_bytes())
            .unwrap();
        child
    };
    let hooks = [start("cold-a"), start("cold-b")];
    for hook in hooks {
        let result = hook.wait_with_output().unwrap();
        // Degraded hooks also exit successfully, so verify the replayed
        // session-start payload and the absence of fallback warnings.
        assert!(result.status.success());
        let response: serde_json::Value = serde_json::from_slice(&result.stdout).unwrap();
        assert!(
            response["hookSpecificOutput"]["additionalContext"]
                .as_str()
                .is_some_and(|s| !s.is_empty()),
            "{response}, stderr: {}",
            String::from_utf8_lossy(&result.stderr)
        );
        assert!(result.stderr.is_empty());
    }

    let log = home.path().join("logs/daemon.log");
    let deadline = Instant::now() + Duration::from_secs(8);
    loop {
        let events = std::fs::read_to_string(&log).unwrap();
        if events.contains("daemon idle exit") {
            assert_eq!(events.matches("daemon started").count(), 1, "{events}");
            break;
        }
        assert!(Instant::now() < deadline, "host did not idle out: {events}");
        std::thread::sleep(Duration::from_millis(50));
    }
}
