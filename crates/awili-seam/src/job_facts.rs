//! Allowlisted facts about detached mac-shell jobs in ONE closed turn, for the
//! opt-in feedback capture.
//!
//! This reuses the stamped correlation of [`crate::recovery`]: only an MCP
//! result stamped by `dispatch_mcp` with the mac-shell origin, whose intent
//! carries the same tool identity digest, establishes anything; a
//! `job_status` counts only when its request and its response name the same
//! job ID. The model's tool aliases and prose establish nothing.
//!
//! What leaves this module is deliberately small: the position of the
//! operation in the turn, its kind, the job ID, the running bit, the exit
//! code, and marks naming what could not be established. Never a prompt, a
//! command, a path, output, or a tail. It reads recorded facts only and
//! never calls the shell.
//!
//! Cutting the feedback capture out means deleting this module and its
//! re-export in `lib.rs`; nothing else in the seam uses it.

use crate::recovery::{shell_job_id, shell_job_state};
use awili_engine_log::schema::LogRecordV1;
use std::collections::HashMap;

/// At most this many job operations are reported for one turn; a turn with
/// more is reported cut short ([`ClosedTurnJobFacts::truncated`]).
pub const MAX_JOB_OPS_PER_TURN: usize = 128;

/// The intent's tool identity digest is not the stamped tool's.
pub const MARK_IDENTITY_MISMATCH: &str = "identity_mismatch";
/// The dispatch did not succeed.
pub const MARK_NOT_OK: &str = "not_ok";
/// A launch result that names no job ID.
pub const MARK_LAUNCH_ID_UNREADABLE: &str = "launch_id_unreadable";
/// A status request that names no job ID.
pub const MARK_REQUEST_ID_UNREADABLE: &str = "request_id_unreadable";
/// A status response that is not about the job the request named.
pub const MARK_RESPONSE_ID_MISMATCH: &str = "response_id_mismatch";
/// A status response without a readable running bit.
pub const MARK_RUNNING_UNREADABLE: &str = "running_unreadable";
/// A status response whose exit code is neither absent, null, nor an integer.
pub const MARK_EXIT_UNREADABLE: &str = "exit_unreadable";
/// Not running, and no exit code: the process went away without one.
pub const MARK_EXIT_UNKNOWN: &str = "exit_unknown";
/// Running, yet an exit code is reported.
pub const MARK_RUNNING_WITH_EXIT: &str = "running_with_exit";
/// The same dispatch was finalized more than once.
pub const MARK_DUPLICATE_FINALIZATION: &str = "duplicate_finalization";
/// The dispatch was finalized without having been started first.
pub const MARK_FINALIZED_WITHOUT_START: &str = "finalized_without_start";
/// The dispatch was started more than once, or again after its result.
pub const MARK_DUPLICATE_START: &str = "duplicate_start";
/// The intent ID was used by more than one intent of the turn.
pub const MARK_DUPLICATE_INTENT: &str = "duplicate_intent";
/// A start or result for the dispatch sits outside the turn's interval.
pub const MARK_OUTSIDE_TURN: &str = "outside_turn";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShellJobOpKind {
    /// `run_job`.
    Launch,
    /// `job_status`.
    Status,
}

/// One mac-shell job operation a closed turn's log holds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShellJobOp {
    /// Position among the turn's dispatch intents (0-based).
    pub order: u32,
    pub kind: ShellJobOpKind,
    /// The job the operation is about, when the record establishes it.
    pub job_id: Option<String>,
    /// `Some` only for a status whose request and response name the same job.
    pub running: Option<bool>,
    /// `Some` only for such a status that is not running and reports an
    /// integer exit code.
    pub exit_code: Option<i64>,
    /// What could not be established (the `MARK_*` names). Empty = clean.
    pub marks: Vec<&'static str>,
}

/// The job facts of one closed turn.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ClosedTurnJobFacts {
    pub ops: Vec<ShellJobOp>,
    /// Dispatches of the turn that started and were never finalized. Their
    /// tool is not established (the stamp is on the finalization), so any of
    /// them may have been a launch.
    pub unfinalized: u32,
    /// The turn held more than [`MAX_JOB_OPS_PER_TURN`] job operations.
    pub truncated: bool,
    /// The journal does not hold this turn as one clean interval: the turn
    /// ID was opened or closed more than once, another turn's records sit
    /// inside it, or its records sit outside it. What happened is unknown.
    pub inconsistent: bool,
}

/// The job facts of turn `turn_id`, or `None` unless the log holds both its
/// `turn_opened` and its `turn_closed` (a turn that never closed is not
/// evidence).
///
/// Records are correlated in journal order, strictly inside the turn's one
/// opened/closed interval: an intent, then its `dispatch_started`, then its
/// one `dispatch_finalized`. Anything else — a result without a start, a
/// second start or result, an intent ID used twice, a record of the turn
/// outside its interval — is marked and nothing in it is read.
pub fn closed_turn_job_facts(records: &[LogRecordV1], turn_id: &str) -> Option<ClosedTurnJobFacts> {
    let at = |want_open: bool| -> Vec<usize> {
        records
            .iter()
            .enumerate()
            .filter(|(_, r)| match r {
                LogRecordV1::TurnOpened { turn_id: t, .. } => want_open && t == turn_id,
                LogRecordV1::TurnClosed { turn_id: t, .. } => !want_open && t == turn_id,
                _ => false,
            })
            .map(|(i, _)| i)
            .collect()
    };
    let (opens, closes) = (at(true), at(false));
    if opens.is_empty() || closes.is_empty() {
        return None;
    }
    // The turn is the ONE interval between its only open and its only close.
    // Two opens (or closes) under one turn ID are two attempts this module
    // cannot tell apart: nothing in either is read.
    if opens.len() != 1 || closes.len() != 1 || closes[0] < opens[0] {
        return Some(ClosedTurnJobFacts {
            inconsistent: true,
            ..ClosedTurnJobFacts::default()
        });
    }
    let (open, close) = (opens[0], closes[0]);

    struct Slot<'a> {
        raw_arguments: &'a str,
        identity_digest: &'a str,
        started: bool,
        results: Vec<&'a LogRecordV1>,
        marks: Vec<&'static str>,
    }
    fn mark(slot: &mut Slot<'_>, name: &'static str) {
        if !slot.marks.contains(&name) {
            slot.marks.push(name);
        }
    }
    let mut facts = ClosedTurnJobFacts::default();
    let mut slots: Vec<Slot<'_>> = Vec::new();
    let mut by_intent: HashMap<&str, usize> = HashMap::new();
    // In journal order, strictly inside the interval: intent, then start,
    // then result.
    for record in &records[open + 1..close] {
        match record {
            LogRecordV1::Intent {
                turn_id: t,
                intent_id,
                raw_arguments,
                identity_digest,
                ..
            } => {
                if t != turn_id {
                    facts.inconsistent = true;
                } else if let Some(&i) = by_intent.get(intent_id.as_str()) {
                    mark(&mut slots[i], MARK_DUPLICATE_INTENT);
                } else {
                    by_intent.insert(intent_id.as_str(), slots.len());
                    slots.push(Slot {
                        raw_arguments,
                        identity_digest,
                        started: false,
                        results: Vec::new(),
                        marks: Vec::new(),
                    });
                }
            }
            LogRecordV1::DispatchStarted { intent_id } => match by_intent.get(intent_id.as_str()) {
                Some(&i) => {
                    if slots[i].started || !slots[i].results.is_empty() {
                        mark(&mut slots[i], MARK_DUPLICATE_START);
                    }
                    slots[i].started = true;
                }
                None => facts.inconsistent = true,
            },
            LogRecordV1::DispatchFinalized { intent_id, .. } => {
                match by_intent.get(intent_id.as_str()) {
                    Some(&i) => {
                        if !slots[i].started {
                            mark(&mut slots[i], MARK_FINALIZED_WITHOUT_START);
                        }
                        if !slots[i].results.is_empty() {
                            mark(&mut slots[i], MARK_DUPLICATE_FINALIZATION);
                        }
                        slots[i].results.push(record);
                    }
                    None => facts.inconsistent = true,
                }
            }
            LogRecordV1::TurnOpened { .. } | LogRecordV1::TurnClosed { .. } => {
                // Another turn inside this one: turns do not nest.
                facts.inconsistent = true;
            }
            _ => {}
        }
    }
    // Outside the interval nothing may belong to this turn.
    let outside = records[..open].iter().chain(&records[close + 1..]);
    for record in outside {
        match record {
            LogRecordV1::Intent { turn_id: t, .. } if t == turn_id => facts.inconsistent = true,
            LogRecordV1::DispatchStarted { intent_id }
            | LogRecordV1::DispatchFinalized { intent_id, .. } => {
                if let Some(&i) = by_intent.get(intent_id.as_str()) {
                    mark(&mut slots[i], MARK_OUTSIDE_TURN);
                }
            }
            _ => {}
        }
    }

    for (order, slot) in slots.iter().enumerate() {
        // The tool is established only by a stamped result.
        let shell = slot.results.iter().find_map(|r| match r {
            LogRecordV1::DispatchFinalized {
                ok,
                content,
                mcp_tool: Some(tool),
                ..
            } if tool.origin == crate::LOCAL_SHELL_ORIGIN => {
                let kind = match tool.name.as_str() {
                    "run_job" => ShellJobOpKind::Launch,
                    "job_status" => ShellJobOpKind::Status,
                    _ => return None,
                };
                Some((kind, *ok, content.as_str(), tool))
            }
            _ => None,
        });
        let Some((kind, ok, content, tool)) = shell else {
            if slot.results.is_empty() {
                if slot.started {
                    facts.unfinalized = facts.unfinalized.saturating_add(1);
                }
            } else if !slot.marks.is_empty() {
                // Impossible evidence about a tool this module cannot name.
                facts.inconsistent = true;
            }
            continue;
        };
        if facts.ops.len() >= MAX_JOB_OPS_PER_TURN {
            facts.truncated = true;
            continue;
        }
        let mut op = ShellJobOp {
            order: order as u32,
            kind,
            job_id: None,
            running: None,
            exit_code: None,
            marks: slot.marks.clone(),
        };
        if !op.marks.is_empty() {
            // Evidence that cannot have happened in this order is not read.
        } else if slot.identity_digest != tool.identity_digest() {
            // Nothing in a record whose identity does not hold is read.
            op.marks.push(MARK_IDENTITY_MISMATCH);
        } else {
            match kind {
                ShellJobOpKind::Launch => read_launch(&mut op, ok, content),
                ShellJobOpKind::Status => read_status(&mut op, ok, slot.raw_arguments, content),
            }
        }
        facts.ops.push(op);
    }
    Some(facts)
}

fn read_launch(op: &mut ShellJobOp, ok: bool, content: &str) {
    if !ok {
        op.marks.push(MARK_NOT_OK);
        return;
    }
    match shell_job_id(content) {
        Some(id) => op.job_id = Some(id),
        None => op.marks.push(MARK_LAUNCH_ID_UNREADABLE),
    }
}

fn read_status(op: &mut ShellJobOp, ok: bool, arguments: &str, content: &str) {
    let Some(id) = shell_job_id(arguments) else {
        op.marks.push(MARK_REQUEST_ID_UNREADABLE);
        return;
    };
    op.job_id = Some(id.clone());
    if !ok {
        op.marks.push(MARK_NOT_OK);
        return;
    }
    let Some(state) = shell_job_state(&id, content) else {
        op.marks.push(MARK_RESPONSE_ID_MISMATCH);
        return;
    };
    let Some(running) = state.get("running").and_then(serde_json::Value::as_bool) else {
        op.marks.push(MARK_RUNNING_UNREADABLE);
        return;
    };
    let exit = match state.get("exit_code") {
        None | Some(serde_json::Value::Null) => None,
        Some(value) => match value.as_i64() {
            Some(code) => Some(code),
            None => {
                op.marks.push(MARK_EXIT_UNREADABLE);
                return;
            }
        },
    };
    match (running, exit) {
        (true, None) => op.running = Some(true),
        (true, Some(_)) => op.marks.push(MARK_RUNNING_WITH_EXIT),
        (false, Some(code)) => {
            op.running = Some(false);
            op.exit_code = Some(code);
        }
        (false, None) => {
            op.running = Some(false);
            op.marks.push(MARK_EXIT_UNKNOWN);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::recovery::tests::{EXITED, LAUNCH, RUNNING};
    use awili_engine::identity::{DescriptorDigest, ToolIdentity, ToolOrigin};

    const MAC: &str = crate::LOCAL_SHELL_ORIGIN;
    const ID: &str = "j1795920760_5da41e";
    const QUERY: &str = r#"{"job_id":"j1795920760_5da41e","tail_lines":1}"#;
    const OTHER_QUERY: &str = r#"{"job_id":"j1795920245_123abc"}"#;

    fn turn(turn_id: &str, closed: bool, body: Vec<LogRecordV1>) -> Vec<LogRecordV1> {
        let mut records = vec![LogRecordV1::TurnOpened {
            turn_id: turn_id.into(),
            provider: "test".into(),
            model: "test-model".into(),
        }];
        records.extend(body);
        if closed {
            records.push(LogRecordV1::TurnClosed {
                turn_id: turn_id.into(),
                outcome: "completed".into(),
            });
        }
        records
    }

    fn dispatch(
        turn_id: &str,
        intent: &str,
        origin: &str,
        name: &str,
        arguments: &str,
        ok: bool,
        result: &str,
    ) -> Vec<LogRecordV1> {
        let tool = ToolIdentity::new(ToolOrigin::new(origin), name, DescriptorDigest([0; 32]));
        let intent_record = serde_json::from_value(serde_json::json!({
            "t": "intent",
            "turn_id": turn_id,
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
        vec![
            intent_record,
            LogRecordV1::DispatchStarted {
                intent_id: intent.into(),
            },
            LogRecordV1::DispatchFinalized {
                intent_id: intent.into(),
                ok,
                mcp_tool: Some((&tool).into()),
                content: result.into(),
            },
        ]
    }

    fn status(turn_id: &str, intent: &str, arguments: &str, result: &str) -> Vec<LogRecordV1> {
        dispatch(turn_id, intent, MAC, "job_status", arguments, true, result)
    }

    fn only_op(records: &[LogRecordV1], turn_id: &str) -> ShellJobOp {
        let facts = closed_turn_job_facts(records, turn_id).expect("a closed turn");
        assert_eq!(facts.ops.len(), 1, "{facts:?}");
        facts.ops[0].clone()
    }

    #[test]
    fn a_closed_turn_reports_the_launch_the_running_poll_and_the_exact_exit() {
        let mut body = dispatch("t0", "launch", MAC, "run_job", "{}", true, LAUNCH);
        body.extend(status("t0", "poll", QUERY, RUNNING));
        body.extend(status("t0", "done", QUERY, EXITED));
        let records = turn("t0", true, body);
        let facts = closed_turn_job_facts(&records, "t0").unwrap();
        assert_eq!(facts.unfinalized, 0);
        assert!(!facts.truncated);
        assert_eq!(
            facts.ops,
            vec![
                ShellJobOp {
                    order: 0,
                    kind: ShellJobOpKind::Launch,
                    job_id: Some(ID.into()),
                    running: None,
                    exit_code: None,
                    marks: vec![],
                },
                ShellJobOp {
                    order: 1,
                    kind: ShellJobOpKind::Status,
                    job_id: Some(ID.into()),
                    running: Some(true),
                    exit_code: None,
                    marks: vec![],
                },
                ShellJobOp {
                    order: 2,
                    kind: ShellJobOpKind::Status,
                    job_id: Some(ID.into()),
                    running: Some(false),
                    exit_code: Some(7),
                    marks: vec![],
                },
            ]
        );
        // Another turn's records are not this turn's, and an unknown turn is
        // not a closed one.
        assert_eq!(closed_turn_job_facts(&records, "t1"), None);
    }

    #[test]
    fn an_open_turn_is_not_evidence() {
        let body = dispatch("t0", "launch", MAC, "run_job", "{}", true, LAUNCH);
        assert_eq!(closed_turn_job_facts(&turn("t0", false, body), "t0"), None);
    }

    #[test]
    fn other_servers_and_unstamped_results_establish_nothing() {
        let mut body = dispatch("t0", "foreign", "mcp:other", "run_job", "{}", true, LAUNCH);
        body.push(
            serde_json::from_value(serde_json::json!({
                "t": "intent", "turn_id": "t0", "intent_id": "old", "awili_call_id": "old",
                "tool": "mac-shell.run_job", "raw_arguments": "{}",
                "argument_validation": {"v": "valid"}, "approval_ref": "", "risk_class": "read"
            }))
            .unwrap(),
        );
        body.push(LogRecordV1::DispatchStarted {
            intent_id: "old".into(),
        });
        body.push(
            serde_json::from_value(serde_json::json!({
                "t": "dispatch_finalized", "intent_id": "old", "ok": true, "content": LAUNCH
            }))
            .unwrap(),
        );
        let facts = closed_turn_job_facts(&turn("t0", true, body), "t0").unwrap();
        assert_eq!(facts, ClosedTurnJobFacts::default());
    }

    #[test]
    fn a_wrong_identity_digest_is_marked_and_nothing_in_it_is_read() {
        let mut body = dispatch("t0", "launch", MAC, "run_job", "{}", true, LAUNCH);
        if let LogRecordV1::Intent {
            identity_digest, ..
        } = &mut body[0]
        {
            *identity_digest = "00".repeat(32);
        }
        let op = only_op(&turn("t0", true, body), "t0");
        assert_eq!(op.job_id, None);
        assert_eq!(op.marks, vec![MARK_IDENTITY_MISMATCH]);
    }

    #[test]
    fn a_status_counts_only_for_the_job_its_request_named() {
        // The response is about another job than the one asked for.
        let op = only_op(
            &turn("t0", true, status("t0", "s", OTHER_QUERY, EXITED)),
            "t0",
        );
        assert_eq!(op.job_id.as_deref(), Some("j1795920245_123abc"));
        assert_eq!((op.running, op.exit_code), (None, None));
        assert_eq!(op.marks, vec![MARK_RESPONSE_ID_MISMATCH]);

        let op = only_op(&turn("t0", true, status("t0", "s", "{}", EXITED)), "t0");
        assert_eq!(op.job_id, None);
        assert_eq!(op.marks, vec![MARK_REQUEST_ID_UNREADABLE]);
    }

    #[test]
    fn missing_null_and_contradictory_status_fields_are_marked() {
        let case =
            |result: &str| only_op(&turn("t0", true, status("t0", "s", QUERY, result)), "t0");

        let gone = case(r#"{"job_id":"j1795920760_5da41e","running":false,"exit_code":null}"#);
        assert_eq!((gone.running, gone.exit_code), (Some(false), None));
        assert_eq!(gone.marks, vec![MARK_EXIT_UNKNOWN]);

        let no_exit = case(r#"{"job_id":"j1795920760_5da41e","running":false}"#);
        assert_eq!(no_exit.marks, vec![MARK_EXIT_UNKNOWN]);

        let no_running = case(r#"{"job_id":"j1795920760_5da41e","exit_code":7}"#);
        assert_eq!((no_running.running, no_running.exit_code), (None, None));
        assert_eq!(no_running.marks, vec![MARK_RUNNING_UNREADABLE]);

        let both = case(r#"{"job_id":"j1795920760_5da41e","running":true,"exit_code":7}"#);
        assert_eq!((both.running, both.exit_code), (None, None));
        assert_eq!(both.marks, vec![MARK_RUNNING_WITH_EXIT]);

        let text_exit = case(r#"{"job_id":"j1795920760_5da41e","running":false,"exit_code":"7"}"#);
        assert_eq!(text_exit.exit_code, None);
        assert_eq!(text_exit.marks, vec![MARK_EXIT_UNREADABLE]);

        let failed = only_op(
            &turn(
                "t0",
                true,
                dispatch(
                    "t0",
                    "s",
                    MAC,
                    "job_status",
                    QUERY,
                    false,
                    "[ERROR] unknown job: j1795920760_5da41e",
                ),
            ),
            "t0",
        );
        assert_eq!(failed.job_id.as_deref(), Some(ID));
        assert_eq!(failed.marks, vec![MARK_NOT_OK]);
    }

    #[test]
    fn a_started_dispatch_without_a_result_is_counted_not_guessed() {
        let mut body = dispatch("t0", "launch", MAC, "run_job", "{}", true, LAUNCH);
        let mut lost = dispatch("t0", "lost", MAC, "run_job", "{}", true, LAUNCH);
        lost.pop();
        body.extend(lost);
        // An intent that never started ran nothing.
        let mut never = dispatch("t0", "never", MAC, "run_job", "{}", true, LAUNCH);
        never.truncate(1);
        body.extend(never);
        let facts = closed_turn_job_facts(&turn("t0", true, body), "t0").unwrap();
        assert_eq!(facts.ops.len(), 1);
        assert_eq!(facts.unfinalized, 1);
    }

    #[test]
    fn a_failed_or_unreadable_launch_is_marked() {
        let failed = dispatch("t0", "l", MAC, "run_job", "{}", false, "[ERROR] no");
        assert_eq!(
            only_op(&turn("t0", true, failed), "t0").marks,
            vec![MARK_NOT_OK]
        );
        let odd = dispatch(
            "t0",
            "l",
            MAC,
            "run_job",
            "{}",
            true,
            r#"{"job_id":"nope"}"#,
        );
        let op = only_op(&turn("t0", true, odd), "t0");
        assert_eq!(op.job_id, None);
        assert_eq!(op.marks, vec![MARK_LAUNCH_ID_UNREADABLE]);
    }

    #[test]
    fn a_turn_with_too_many_job_operations_is_cut_short_and_says_so() {
        let mut body = Vec::new();
        for i in 0..MAX_JOB_OPS_PER_TURN + 3 {
            body.extend(status("t0", &format!("s{i}"), QUERY, RUNNING));
        }
        let facts = closed_turn_job_facts(&turn("t0", true, body), "t0").unwrap();
        assert_eq!(facts.ops.len(), MAX_JOB_OPS_PER_TURN);
        assert!(facts.truncated);
    }

    fn chain(turn_id: &str) -> Vec<LogRecordV1> {
        let mut body = dispatch(turn_id, "launch", MAC, "run_job", "{}", true, LAUNCH);
        body.extend(status(turn_id, "poll", QUERY, RUNNING));
        body.extend(status(turn_id, "done", QUERY, EXITED));
        body
    }

    #[test]
    fn a_result_must_follow_its_own_start_inside_the_turn() {
        // The control: intent, start, result — clean.
        let clean = closed_turn_job_facts(&turn("t0", true, chain("t0")), "t0").unwrap();
        assert!(clean.ops.iter().all(|op| op.marks.is_empty()) && !clean.inconsistent);

        // A stamped result with no start at all.
        let mut body = chain("t0");
        body.remove(1);
        let facts = closed_turn_job_facts(&turn("t0", true, body), "t0").unwrap();
        assert_eq!(facts.ops[0].marks, vec![MARK_FINALIZED_WITHOUT_START]);
        assert_eq!(facts.ops[0].job_id, None, "nothing in it is read");

        // The start comes after the result.
        let mut body = chain("t0");
        body.swap(1, 2);
        let facts = closed_turn_job_facts(&turn("t0", true, body), "t0").unwrap();
        assert_eq!(
            facts.ops[0].marks,
            vec![MARK_FINALIZED_WITHOUT_START, MARK_DUPLICATE_START]
        );
        assert_eq!(facts.ops[0].job_id, None);

        // The result comes before its intent: it belongs to no intent yet.
        let mut body = chain("t0");
        let result = body.remove(2);
        body.insert(0, result);
        let facts = closed_turn_job_facts(&turn("t0", true, body), "t0").unwrap();
        assert!(facts.inconsistent);
        assert_eq!(facts.unfinalized, 1, "the launch has a start and no result");

        // Two starts, two results, and an intent ID used twice.
        let mut body = chain("t0");
        body.insert(1, body[1].clone());
        let facts = closed_turn_job_facts(&turn("t0", true, body), "t0").unwrap();
        assert_eq!(facts.ops[0].marks, vec![MARK_DUPLICATE_START]);
        let mut body = chain("t0");
        body.insert(2, body[2].clone());
        let facts = closed_turn_job_facts(&turn("t0", true, body), "t0").unwrap();
        assert_eq!(facts.ops[0].marks, vec![MARK_DUPLICATE_FINALIZATION]);
        assert_eq!((facts.ops[0].job_id.as_deref(), facts.ops.len()), (None, 3));
        let mut body = chain("t0");
        body.extend(dispatch("t0", "launch", MAC, "run_job", "{}", true, LAUNCH));
        let facts = closed_turn_job_facts(&turn("t0", true, body), "t0").unwrap();
        assert_eq!(
            facts.ops[0].marks,
            vec![
                MARK_DUPLICATE_INTENT,
                MARK_DUPLICATE_START,
                MARK_DUPLICATE_FINALIZATION
            ]
        );
    }

    #[test]
    fn nothing_beyond_the_turns_close_is_matched() {
        // The exit is finalized after the turn closed: the status is a
        // started dispatch without a result, and the late result is marked
        // on nothing that is read.
        let mut records = turn("t0", true, chain("t0"));
        let close = records.pop().unwrap();
        let late = records.pop().unwrap();
        records.push(close);
        records.push(late);
        let facts = closed_turn_job_facts(&records, "t0").unwrap();
        assert_eq!(facts.ops.len(), 2, "launch and running poll only");
        assert_eq!(facts.unfinalized, 1);
        assert!(facts.ops.iter().all(|op| op.exit_code.is_none()));

        // The whole exit dispatch sits after the close, under this turn's ID.
        let mut records = turn("t0", true, {
            let mut body = dispatch("t0", "launch", MAC, "run_job", "{}", true, LAUNCH);
            body.extend(status("t0", "poll", QUERY, RUNNING));
            body
        });
        records.extend(status("t0", "done", QUERY, EXITED));
        let facts = closed_turn_job_facts(&records, "t0").unwrap();
        assert!(facts.inconsistent);
        assert!(facts.ops.iter().all(|op| op.exit_code.is_none()));

        // A later turn's records are not this turn's.
        let mut records = turn(
            "t0",
            true,
            dispatch("t0", "launch", MAC, "run_job", "{}", true, LAUNCH),
        );
        records.extend(turn("t1", true, status("t1", "done", QUERY, EXITED)));
        let t0 = closed_turn_job_facts(&records, "t0").unwrap();
        assert_eq!((t0.ops.len(), t0.inconsistent), (1, false));
        let t1 = closed_turn_job_facts(&records, "t1").unwrap();
        assert_eq!(
            (t1.ops.len(), t1.ops[0].exit_code, t1.inconsistent),
            (1, Some(7), false)
        );
    }

    #[test]
    fn a_turn_id_opened_or_closed_twice_is_read_as_nothing() {
        // Two attempts under one turn ID (the first never committed its
        // close): neither is read.
        let mut records = turn("t0", false, chain("t0"));
        records.extend(turn("t0", true, status("t0", "again", QUERY, EXITED)));
        let facts = closed_turn_job_facts(&records, "t0").unwrap();
        assert!(facts.inconsistent && facts.ops.is_empty());

        let mut records = turn("t0", true, chain("t0"));
        records.push(LogRecordV1::TurnClosed {
            turn_id: "t0".into(),
            outcome: "completed".into(),
        });
        let facts = closed_turn_job_facts(&records, "t0").unwrap();
        assert!(facts.inconsistent && facts.ops.is_empty());

        // A close before the open.
        let mut records = vec![LogRecordV1::TurnClosed {
            turn_id: "t0".into(),
            outcome: "completed".into(),
        }];
        records.extend(turn("t0", false, chain("t0")));
        let facts = closed_turn_job_facts(&records, "t0").unwrap();
        assert!(facts.inconsistent && facts.ops.is_empty());

        // Another turn opened inside this one.
        let mut body = chain("t0");
        body.extend(turn("t1", true, Vec::new()));
        let facts = closed_turn_job_facts(&turn("t0", true, body), "t0").unwrap();
        assert!(facts.inconsistent);
    }
}
