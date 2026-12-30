use crate::daemon_supply::{diagnostic_ping, response_is_healthy};
use crate::DaemonAction;
use std::path::Path;

pub fn run(action: DaemonAction, stay_alive: bool, home: Option<&Path>) -> anyhow::Result<i32> {
    if let Some(home) = home {
        std::env::set_var("AI_HANDOFF_HOME", home);
    }

    match action {
        DaemonAction::Run => Ok(ai_handoff_daemon::run(stay_alive)),
        DaemonAction::Status => {
            let status = if response_is_healthy(&diagnostic_ping()) {
                "reachable"
            } else {
                "unreachable"
            };
            println!("daemon status: {status}");
            Ok(0)
        }
    }
}
