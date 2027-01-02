use ai_handoff_core::paths::{requests_dir, responses_dir};
use ai_handoff_ipc::{
    protocol::{ClientInfo, Request, Response, Status, VERSION},
    server::{serve_until_idle_prepared, Handler},
};
use serde_json::json;
use std::sync::{
    atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst},
    mpsc,
};
use std::time::{Duration, Instant};
use std::{fs, thread};

struct Gate {
    release: AtomicBool,
    started: mpsc::Sender<String>,
    calls: AtomicUsize,
}

impl Handler for Gate {
    fn handle(&self, req: &Request) -> Response {
        let count = self.calls.fetch_add(1, SeqCst);
        let _ = self.started.send(req.request_id.clone());
        if req.kind != "ping" {
            let start = Instant::now();
            while !self.release.load(SeqCst) && start.elapsed() < Duration::from_secs(4) {
                thread::sleep(Duration::from_millis(1));
            }
        }
        Response {
            version: VERSION,
            request_id: req.request_id.clone(),
            status: Status::Ok,
            hook_stdout: json!({"count":count}),
            warnings: vec![],
            diagnostics: json!({}),
        }
    }
}

fn submit(id: &str, session: &str) {
    let req = Request {
        version: VERSION,
        request_id: id.into(),
        kind: if id == "health" { "ping" } else { "hook_event" }.into(),
        agent: "codex".into(),
        event: "stop".into(),
        received_at: "2026-12-01T00:00:00Z".into(),
        cwd: "/repo".into(),
        session_id: Some(session.into()),
        turn_id: None,
        raw_hook_input: json!({}),
        client: ClientInfo {
            binary_version: "test".into(),
            pid: 1,
            platform: "test".into(),
        },
    };
    let tmp = requests_dir().join(format!("{id}.tmp"));
    fs::write(&tmp, serde_json::to_vec(&req).unwrap()).unwrap();
    fs::rename(tmp, requests_dir().join(format!("{id}.json"))).unwrap();
}

fn response(id: &str) -> Response {
    let start = Instant::now();
    let path = responses_dir().join(format!("{id}.json"));
    loop {
        if !requests_dir().join(format!("{id}.json")).exists() && path.is_file() {
            let bytes = fs::read(&path).unwrap();
            fs::remove_file(&path).unwrap();
            return serde_json::from_slice(&bytes).unwrap();
        }
        assert!(start.elapsed() < Duration::from_secs(2), "missing {id}");
        thread::sleep(Duration::from_millis(2));
    }
}

#[test]
fn saturated_workers_leave_ping_responsive_and_replay_the_original_result() {
    let home = tempfile::tempdir().unwrap();
    std::env::set_var("AI_HANDOFF_HOME", home.path());
    fs::create_dir_all(requests_dir()).unwrap();
    fs::create_dir_all(responses_dir()).unwrap();
    let (started, rx) = mpsc::channel();
    let gate = Gate {
        release: AtomicBool::new(false),
        started,
        calls: AtomicUsize::new(0),
    };
    let next = || {
        rx.recv_timeout(Duration::from_secs(1))
            .expect("request blocked")
    };
    submit("a", "s1");
    thread::scope(|scope| {
        let server = scope.spawn(|| {
            serve_until_idle_prepared(&gate, Duration::from_millis(3), Duration::from_millis(300))
        });
        assert_eq!(next(), "a");
        submit("same", "s1");
        for id in ["b", "c", "d"] {
            submit(id, id);
            assert_eq!(next(), id);
        }
        // A fifth independent request must wait; even the idle timer must
        // not shut down the server while the original four handlers run.
        submit("extra", "s5");
        assert!(rx.recv_timeout(Duration::from_millis(350)).is_err());
        fs::remove_file(requests_dir().join("extra.json")).unwrap();
        fs::remove_file(requests_dir().join("a.json")).unwrap();
        submit("a", "s1");
        submit("health", "s1");
        assert_eq!(next(), "health");
        assert_eq!(response("health").status, Status::Ok);
        assert!(!responses_dir().join("a.json").exists());
        gate.release.store(true, SeqCst);
        assert_eq!(next(), "same");
        let original = response("a");
        submit("a", "s1");
        assert_eq!(response("a"), original);
        submit("a", "different-session");
        let conflict = response("a");
        assert_eq!(conflict.status, Status::Degraded);
        assert_eq!(conflict.hook_stdout, json!({}));
        assert_eq!(server.join().unwrap(), 8);
        assert_eq!(gate.calls.load(SeqCst), 6);
        assert!(fs::read_dir(requests_dir()).unwrap().next().is_none());
    });
    std::env::remove_var("AI_HANDOFF_HOME");
}
