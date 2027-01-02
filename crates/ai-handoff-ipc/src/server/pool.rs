//! The singleton dispatcher owns IPC files. Workers only call the handler.
//! Waiting requests stay on disk so client timeouts can still cancel them.
use super::{publish, read_request, request_paths, Handler, MAX_IDLE_POLL};
use crate::protocol::{degraded, Request, Response};
use sha2::{Digest, Sha256};
use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

const BASE: usize = 2;
const MAX: usize = 4;
const RETIRE_AFTER: Duration = Duration::from_secs(5);
// Longer than a CLI supply attempt plus its second request timeout.
const REPLAY_FOR: Duration = Duration::from_secs(10);
const REPLAY_LIMIT: usize = 64;

struct Job {
    path: PathBuf,
    id: String,
    session: Option<String>,
    digest: [u8; 32],
}

struct Worker {
    input: mpsc::Sender<Request>,
    job: Option<Job>,
    idle_since: Instant,
}

struct Completed {
    time: Instant,
    digest: [u8; 32],
    response: Response,
}

fn session(req: &Request) -> Option<&str> {
    // Follow the hook normalizer's raw fields and envelope fallback. Serialize
    // requests without a session conservatively in one lane.
    let raw = &req.raw_hook_input;
    raw.get("session_id")
        .and_then(|v| v.as_str())
        .or(req.session_id.as_deref())
        .or_else(|| raw.pointer("/session/id")?.as_str())
        .or_else(|| raw.get("sessionId")?.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn start<'scope>(
    scope: &'scope thread::Scope<'scope, '_>,
    handler: &'scope (dyn Handler + Sync),
    done: mpsc::Sender<Response>,
) -> Worker {
    let (input, rx) = mpsc::channel::<Request>();
    scope.spawn(move || {
        for req in rx {
            let response =
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| handler.handle(&req)))
                    .unwrap_or_else(|_| degraded(&req.request_id, "daemon_error"));
            if done.send(response).is_err() {
                break;
            }
        }
    });
    Worker {
        input,
        job: None,
        idle_since: Instant::now(),
    }
}

pub(super) fn serve(
    handler: &(dyn Handler + Sync),
    poll: Duration,
    idle: Option<Duration>,
) -> usize {
    thread::scope(|scope| {
        let (done, rx) = mpsc::channel();
        let spawn = || start(scope, handler, done.clone());
        let mut workers: Vec<_> = (0..BASE).map(|_| spawn()).collect();
        let mut recent = VecDeque::<Completed>::new();
        let mut total = 0;
        let mut last_active = Instant::now();
        let mut delay = poll;
        let mut ready = None;
        loop {
            let mut active = false;
            recent.retain(|item| item.time.elapsed() < REPLAY_FOR);
            for response in ready.take().into_iter().chain(rx.try_iter()) {
                let worker = workers
                    .iter_mut()
                    .find(|w| w.job.as_ref().is_some_and(|j| j.id == response.request_id))
                    .expect("completion belongs to an active worker");
                let job = worker.job.take().unwrap();
                worker.idle_since = Instant::now();
                active = true;
                // A client can remove and republish the same ID during
                // recovery. Never answer a replacement with different input.
                if std::fs::read(&job.path)
                    .is_ok_and(|bytes| Sha256::digest(bytes)[..] == job.digest)
                {
                    total += usize::from(publish(&job.path, &response));
                }
                recent.push_front(Completed {
                    time: Instant::now(),
                    digest: job.digest,
                    response,
                });
                recent.truncate(REPLAY_LIMIT);
            }
            for path in request_paths() {
                if workers
                    .iter()
                    .any(|w| w.job.as_ref().is_some_and(|j| j.path == path))
                {
                    continue;
                }
                let Some((req, bytes)) = read_request(&path) else {
                    continue;
                };
                if workers
                    .iter()
                    .any(|w| w.job.as_ref().is_some_and(|j| j.id == req.request_id))
                {
                    continue;
                }
                active = true;
                if req.kind == "ping" {
                    total += usize::from(publish(&path, &handler.handle(&req)));
                    continue;
                }
                if let Some(item) = recent
                    .iter()
                    .find(|item| item.response.request_id == req.request_id)
                {
                    if Sha256::digest(&bytes)[..] == item.digest {
                        total += usize::from(publish(&path, &item.response));
                    } else {
                        total += usize::from(publish(
                            &path,
                            &degraded(&req.request_id, "request_id_conflict"),
                        ));
                    }
                    continue;
                }
                let key = session(&req);
                if workers
                    .iter()
                    .any(|w| w.job.as_ref().is_some_and(|j| j.session.as_deref() == key))
                {
                    continue;
                }
                let index = match workers.iter().position(|w| w.job.is_none()) {
                    Some(i) => i,
                    None if workers.len() < MAX => {
                        workers.push(spawn());
                        workers.len() - 1
                    }
                    None => continue,
                };
                let worker = &mut workers[index];
                worker.job = Some(Job {
                    path,
                    id: req.request_id.clone(),
                    session: key.map(str::to_owned),
                    digest: Sha256::digest(&bytes).into(),
                });
                worker.input.send(req).expect("worker is alive");
            }
            // Dropping a spare worker's sender closes its receive loop.
            let mut keep = BASE;
            workers.retain(|w| {
                if keep > 0 {
                    keep -= 1;
                    true
                } else {
                    w.job.is_some() || w.idle_since.elapsed() < RETIRE_AFTER
                }
            });
            if active || workers.iter().any(|w| w.job.is_some()) {
                last_active = Instant::now();
                delay = poll;
            } else {
                delay = (delay * 2).min(MAX_IDLE_POLL.max(poll));
                if let Some(limit) = idle {
                    let left = limit.saturating_sub(last_active.elapsed());
                    if left.is_zero() {
                        return total;
                    }
                    delay = delay.min(left);
                }
            }
            // A completion wakes the dispatcher immediately, including when
            // all worker slots were busy on the preceding poll.
            ready = rx.recv_timeout(delay).ok();
        }
    })
}
