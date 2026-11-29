//! RC1-N-FIX3: crash recovery from the durable log — separable on purpose.
//!
//! A worker starts from the model history the app kept. That history carries
//! its checkpoint, [`ContextHistory::log_turn`]: the seam stamps it when a
//! turn's history is kept, after placing every call the turn finalized in it
//! (`run_turn`), so the stamp says exactly which logged turns the history
//! holds. Recovery reads that stamp; it never infers coverage:
//!
//! - stamped: every call finalized in a turn logged AFTER the stamp;
//! - not stamped (a history saved before RC1-N-FIX3, or none kept yet), or a
//!   stamp this log does not hold: every call finalized anywhere in the log
//!   that the history does not hold (conservative: a call compaction folded
//!   away is listed again rather than risk a repeat).
//!
//! Cutting crash recovery out means deleting this module, its re-export in
//! `lib.rs`, and the worker's one call at startup; `run_turn`'s keep/drop
//! decision and the stamp do not depend on it.

use crate::{ContextGroup, ContextHistory, finalized_calls, step_result_text};
use awili_engine_log::schema::LogRecordV1;

/// RC1-N-FIX2: the label of recovered steps that ran.
pub const RECOVERED_WORK_LABEL: &str = "[Steps you already completed earlier in this conversation, \
recovered from Awili's log because the model history of their turn was not kept (the app was stopped \
or closed first). They ran; do not repeat them.]";

/// RC1-N-FIX2: the label of recovered steps that ended with an error — a
/// failed step, or one that never reached its tool.
pub const RECOVERED_FAILED_LABEL: &str = "[Steps from earlier in this conversation, recovered \
from Awili's log, that ended with an error; they may not have run. Check before trying them again.]";

/// The calls finalized in the log that `history` does not hold, as one note
/// for the model in log order (consecutive steps of one kind share a
/// label), or `None`. See the module docs for which turns are read.
pub fn recovered_work_note(records: &[LogRecordV1], history: &ContextHistory) -> Option<String> {
    let opened: Vec<&str> = records
        .iter()
        .filter_map(|r| match r {
            LogRecordV1::TurnOpened { turn_id, .. } => Some(turn_id.as_str()),
            _ => None,
        })
        .collect();
    let after_stamp: Option<&[&str]> = history
        .log_turn()
        .and_then(|stamp| opened.iter().position(|t| *t == stamp))
        .map(|i| &opened[i + 1..]);
    let held: std::collections::HashSet<&str> = history
        .groups()
        .iter()
        .flat_map(|g| match g {
            ContextGroup::Exchange { calls, .. } => {
                calls.iter().map(|c| c.awili_call_id.0.as_str()).collect()
            }
            _ => Vec::new(),
        })
        .collect();
    let mut groups: Vec<(bool, Vec<String>)> = Vec::new();
    for f in finalized_calls(records) {
        let in_scope = match after_stamp {
            Some(turns) => turns.contains(&f.turn_id.as_str()),
            None => true,
        };
        if !in_scope || held.contains(f.call.awili_call_id.0.as_str()) {
            continue;
        }
        let shown = step_result_text(&f.content);
        let line = if f.ok {
            format!("- {} {}\n  result: {shown}", f.call.name, f.call.arguments)
        } else {
            format!("- {} {}\n  error: {shown}", f.call.name, f.call.arguments)
        };
        match groups.last_mut() {
            Some((kind, lines)) if *kind == f.ok => lines.push(line),
            _ => groups.push((f.ok, vec![line])),
        }
    }
    if groups.is_empty() {
        return None;
    }
    Some(
        groups
            .iter()
            .map(|(ok, lines)| {
                let label = if *ok {
                    RECOVERED_WORK_LABEL
                } else {
                    RECOVERED_FAILED_LABEL
                };
                format!("{label}\n{}", lines.join("\n"))
            })
            .collect::<Vec<_>>()
            .join("\n\n"),
    )
}

/// At a worker's start: add [`recovered_work_note`] to `history` (one user
/// message) and stamp `history` with the newest logged turn — every call
/// finalized up to there is now in it, as an exchange or in the note.
/// Returns whether a note was added.
pub fn recover_completed_work(records: &[LogRecordV1], history: &mut ContextHistory) -> bool {
    let note = recovered_work_note(records, history);
    let added = note.map(|n| history.push_user(n)).is_some();
    let newest = records.iter().rev().find_map(|r| match r {
        LogRecordV1::TurnOpened { turn_id, .. } => Some(turn_id.clone()),
        _ => None,
    });
    if let Some(turn_id) = newest {
        history.set_log_turn(turn_id);
    }
    added
}

/// Mac-shell owns the process lifecycle. Recover the IDs from authenticated
/// dispatch records, and leave their current state to a fresh job_status call.
pub fn recovered_shell_jobs(records: &[LogRecordV1]) -> Vec<String> {
    use std::collections::{HashMap, HashSet};

    // Only MCP results stamped by dispatch_mcp can establish an ID. The
    // model's tool aliases and text can never establish server identity.
    let mut intents = HashMap::new();
    let mut pending = Vec::new();
    let mut no_longer_pending = HashSet::new();
    for record in records {
        match record {
            LogRecordV1::Intent {
                intent_id,
                raw_arguments,
                identity_digest,
                ..
            } => {
                intents.insert(
                    intent_id.as_str(),
                    (raw_arguments.as_str(), identity_digest),
                );
            }
            LogRecordV1::DispatchFinalized {
                intent_id,
                ok,
                content,
                mcp_tool: Some(tool),
            } if tool.origin == crate::LOCAL_SHELL_ORIGIN => {
                let Some(&(arguments, digest)) = intents.get(intent_id.as_str()) else {
                    continue;
                };
                if *digest != tool.identity_digest() {
                    continue;
                }
                match tool.name.as_str() {
                    "run_job" if *ok => {
                        if let Some(id) = shell_job_id(content) {
                            pending.push(id);
                        }
                    }
                    "job_status" => {
                        if let Some(id) = shell_job_id(arguments) {
                            // mac-shell reports running=false both on exit and when a process
                            // disappeared before writing its exit file. Neither is a live wait.
                            // An exact missing-ID response also retires the pending hint.
                            let no_running_job = if *ok {
                                shell_job_state(&id, content)
                                    .is_some_and(|state| state["running"].as_bool() == Some(false))
                            } else {
                                *content == format!("[ERROR] unknown job: {id}")
                                    || *content
                                        == format!(
                                            "[ERROR] unsafe or invalid metadata for job: {id}"
                                        )
                            };
                            if no_running_job {
                                no_longer_pending.insert(id);
                            }
                        }
                    }
                    _ => {}
                }
            }
            _ => {}
        }
    }
    let mut seen = HashSet::new();
    pending.retain(|id| !no_longer_pending.contains(id) && seen.insert(id.clone()));
    pending
}

pub(crate) fn shell_job_id(json: &str) -> Option<String> {
    let value = serde_json::from_str::<serde_json::Value>(json).ok()?;
    let id = value.get("job_id")?.as_str()?;
    mac_shell_job_id(id).then(|| id.to_string())
}

pub(crate) fn shell_job_state(id: &str, json: &str) -> Option<serde_json::Value> {
    let state = serde_json::from_str::<serde_json::Value>(json).ok()?;
    (state["job_id"].as_str() == Some(id)).then_some(state)
}

fn mac_shell_job_id(id: &str) -> bool {
    let Some((timestamp, suffix)) = id.strip_prefix('j').and_then(|rest| rest.split_once('_'))
    else {
        return false;
    };
    (1..=20).contains(&timestamp.len())
        && timestamp.bytes().all(|byte| byte.is_ascii_digit())
        && suffix.len() == 6
        && suffix.bytes().all(|byte| byte.is_ascii_hexdigit())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use awili_engine::identity::{DescriptorDigest, ToolIdentity, ToolOrigin};

    fn dispatch(
        intent: &str,
        origin: &str,
        name: &str,
        arguments: &str,
        result: &str,
    ) -> [LogRecordV1; 2] {
        let tool = ToolIdentity::new(ToolOrigin::new(origin), name, DescriptorDigest([0; 32]));
        let intent_record = serde_json::from_value(serde_json::json!({
            "t": "intent",
            "turn_id": "replay-test",
            "intent_id": intent,
            "awili_call_id": intent,
            "tool": "aliased_name",
            "raw_arguments": arguments,
            "argument_validation": {"v": "valid"},
            "approval_ref": "",
            "risk_class": "read",
            "identity_digest": tool.digest_hex()
        }))
        .expect("a valid intent fixture");
        [
            intent_record,
            LogRecordV1::DispatchFinalized {
                intent_id: intent.into(),
                ok: true,
                mcp_tool: Some((&tool).into()),
                content: result.into(),
            },
        ]
    }

    // Captured from mac-shell on 2026-11-28. Only the home directory in the
    // spool path is redacted. The test job slept briefly and exited with 7.
    const ID: &str = "j1795920760_5da41e";
    pub(crate) const LAUNCH: &str = r#"{"job_id":"j1795920760_5da41e","spool_path":"/home/redacted/.mac-shell/jobs/j1795920760_5da41e.log"}"#;
    pub(crate) const RUNNING: &str = r#"{"exit_code":null,"interactive":false,"job_id":"j1795920760_5da41e","log_bytes":0,"log_capped":false,"running":true,"runtime_s":5.54,"spool_path":"/home/redacted/.mac-shell/jobs/j1795920760_5da41e.log","tail":"","woke":"none"}"#;
    pub(crate) const EXITED: &str = r#"{"exit_code":7,"interactive":false,"job_id":"j1795920760_5da41e","log_bytes":0,"log_capped":false,"running":false,"runtime_s":51.3,"spool_path":"/home/redacted/.mac-shell/jobs/j1795920760_5da41e.log","tail":"","woke":"none"}"#;

    #[test]
    fn recovered_jobs_require_origin_bound_receipts_and_definite_exit() {
        const MAC: &str = crate::LOCAL_SHELL_ORIGIN;
        const QUERY: &str = r#"{"job_id":"j1795920760_5da41e","tail_lines":1}"#;
        // Synthetic ID for a different server or a mismatching response.
        const FOREIGN: &str = r#"{"job_id":"j1795920245_123abc"}"#;
        let mut records = Vec::from(dispatch("launch", MAC, "run_job", "{}", LAUNCH));
        records.extend(dispatch("foreign", "mcp:other", "run_job", "{}", FOREIGN));
        records.extend(dispatch("mismatch", MAC, "job_status", FOREIGN, EXITED));
        records.extend(dispatch("active", MAC, "job_status", QUERY, RUNNING));
        assert_eq!(recovered_shell_jobs(&records), vec![ID]);

        // The persisted DTO must survive a journal round-trip.
        let encoded = serde_json::to_string(&records).unwrap();
        let records_read: Vec<LogRecordV1> = serde_json::from_str(&encoded).unwrap();
        assert_eq!(records_read, records);
        assert_eq!(recovered_shell_jobs(&records_read), vec![ID]);

        let mut wrong_digest = records.clone();
        if let LogRecordV1::Intent {
            identity_digest, ..
        } = &mut wrong_digest[0]
        {
            identity_digest.clear();
        }
        assert!(recovered_shell_jobs(&wrong_digest).is_empty());

        let mut untagged = records.clone();
        let old_record = serde_json::json!({
            "t": "dispatch_finalized", "intent_id": "launch", "ok": true, "content": LAUNCH
        });
        untagged[1] = serde_json::from_value(old_record).unwrap();
        assert!(recovered_shell_jobs(&untagged).is_empty());

        let mut forgotten = records.clone();
        let mut absent = dispatch(
            "absent",
            MAC,
            "job_status",
            QUERY,
            "[ERROR] unknown job: j1795920760_5da41e",
        );
        if let LogRecordV1::DispatchFinalized { ok, .. } = &mut absent[1] {
            *ok = false;
        }
        forgotten.extend(absent);
        assert!(recovered_shell_jobs(&forgotten).is_empty());

        let mut interrupted = records.clone();
        interrupted.extend(dispatch(
            "interrupted",
            MAC,
            "job_status",
            QUERY,
            r#"{"job_id":"j1795920760_5da41e","running":false,"exit_code":null}"#,
        ));
        assert!(recovered_shell_jobs(&interrupted).is_empty());

        records.extend(dispatch("ended", MAC, "job_status", QUERY, EXITED));
        assert!(recovered_shell_jobs(&records).is_empty());
    }
}
