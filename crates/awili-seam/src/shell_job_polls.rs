//! Pace confirmed running mac-shell jobs without delaying ordinary tools.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use awili_engine::ToolIdentity;
use awili_engine::events::{ToolCall, ToolResultRecord};

#[derive(Debug, Default)]
pub(crate) struct ShellJobPolls {
    running: HashMap<String, Cooldown>,
}

#[derive(Debug)]
struct Cooldown {
    next: Instant,
    checks: usize,
}

impl ShellJobPolls {
    pub(crate) fn job_id(identity: &ToolIdentity, call: &ToolCall) -> Option<String> {
        if identity.origin.origin != crate::LOCAL_SHELL_ORIGIN || identity.name != "job_status" {
            return None;
        }
        crate::recovery::shell_job_id(&call.arguments)
    }

    pub(crate) fn wait_until(&self, id: &str) -> Option<Instant> {
        self.running.get(id).map(|cooldown| cooldown.next)
    }

    pub(crate) fn observe(&mut self, id: String, result: &ToolResultRecord, now: Instant) -> bool {
        let running = !result.is_error
            && crate::recovery::shell_job_state(&id, &result.content)
                .is_some_and(|state| state["running"].as_bool() == Some(true));
        if running {
            let delay = match self.running.get(&id).map(|cooldown| cooldown.checks) {
                None => (5, 1),
                Some(1) => (15, 2),
                Some(_) => (60, 3),
            };
            self.running.insert(
                id,
                Cooldown {
                    next: now + Duration::from_secs(delay.0),
                    checks: delay.1,
                },
            );
        } else {
            self.running.remove(&id);
        }
        running
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use awili_engine::events::AwiliCallId;

    #[test]
    fn known_running_polls_back_off_per_job_and_release_on_exit() {
        let start = Instant::now();
        let mut polls = ShellJobPolls::default();
        let id = "j1795920760_5da41e";
        let mut result = ToolResultRecord {
            awili_call_id: AwiliCallId("call".into()),
            content: crate::recovery::tests::RUNNING.into(),
            is_error: false,
        };
        for (elapsed, delay) in [(0, 5), (5, 15), (20, 60), (80, 60)] {
            assert!(polls.observe(id.into(), &result, start + Duration::from_secs(elapsed)));
            assert_eq!(
                polls.wait_until(id),
                Some(start + Duration::from_secs(elapsed + delay))
            );
            assert_eq!(polls.wait_until("j1795920245_123abc"), None);
        }
        result.content = crate::recovery::tests::EXITED.into();
        assert!(!polls.observe(id.into(), &result, start + Duration::from_secs(140)));
        assert_eq!(polls.wait_until(id), None);
    }
}
