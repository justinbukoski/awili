//! RC5 (owner direction 2026-11-24: no caps for local models): what ends a
//! turn that is going nowhere. A flat round count failed a productive turn
//! live (31 varied steps — reads, web probes, a script and its tests — ended
//! "round bound (24) exceeded"), so the count is gone. A turn now pauses only
//! when the model has stopped making progress:
//!
//! - **Repeat**: the same round — the same tool calls (same names AND the same
//!   arguments) returning the same results — [`REPEAT_LIMIT`] times in a row.
//! - **Stall**: [`STALL_LIMIT`] rounds in a row that learned nothing: every
//!   call in them was already made this turn with the same arguments and
//!   returned the same result as then, and they wrote no new text. This
//!   catches a loop over two or three steps (read A, read B, read A …) that
//!   the repeat guard alone would not see.
//! - **Backstop**: [`ROUND_BACKSTOP`] rounds, however varied.
//!
//! None of them is a failure: the turn ends cleanly, its work kept in the
//! session's history, and the reply says plainly why it paused and that
//! "continue" goes on. A result that changed (a file re-read after an edit, a
//! job polled until it finishes) is progress, never a repeat.

use std::collections::HashSet;
use std::hash::{Hash, Hasher};

use awili_engine::events::{ToolCall, ToolResultRecord};

/// The same round four times in a row. Three is still plausible work (a
/// check, a fix elsewhere, the same check again; a poll that has not changed
/// yet — the live turn that motivated this repeated a call at most three
/// times, never in a row); by the fourth identical answer to an identical
/// question nothing new can come of a fifth.
pub const REPEAT_LIMIT: usize = 4;

/// Eight rounds in a row that only redid earlier steps with the same
/// results and said nothing new: twice the repeat limit, so a model that
/// re-reads a few files it already has before acting (common for local
/// models) is never stopped, while a two- or three-step loop is.
pub const STALL_LIMIT: usize = 8;

/// A very high bound kept only as a last resort. It pauses (never fails):
/// a varied turn this long is still asked whether to go on.
pub const ROUND_BACKSTOP: usize = 200;

const TOOL_FAILURE_LIMIT: usize = 6;

/// Why a turn paused. Carried on [`crate::TurnReport::pause`]; the turn
/// itself completed (closed `"paused"` in the log, its history kept).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TurnPause {
    /// The same round (calls, arguments and results) `times` in a row.
    Repeated { times: usize },
    /// `rounds` rounds in a row that only repeated earlier steps.
    Stalled { rounds: usize },
    /// Every call failed for this many consecutive tool rounds.
    ToolFailures { rounds: usize },
    /// The turn reached [`ROUND_BACKSTOP`] rounds.
    Backstop { rounds: usize },
    /// The turn's own steps filled the model's context window. A turn's
    /// newest part is never summarized, so it could not go on; the next turn
    /// ("continue") can summarize these steps to make room.
    ContextFull { window_tokens: u64 },
}

impl TurnPause {
    /// One plain sentence for the owner: why it paused, that the work is
    /// kept, and that "continue" goes on.
    pub fn plain(&self) -> String {
        let why = match self {
            TurnPause::Repeated { times } => format!(
                "the model repeated the same step {times} times in a row with the same result"
            ),
            TurnPause::Stalled { rounds } => format!(
                "the model's last {rounds} steps only repeated earlier steps with the same results"
            ),
            TurnPause::ToolFailures { rounds } => {
                format!("tool calls kept failing across {rounds} rounds")
            }
            TurnPause::Backstop { rounds } => format!("this turn reached {rounds} steps"),
            TurnPause::ContextFull { window_tokens } => format!(
                "this turn's steps filled the model's context window ({window_tokens} tokens)"
            ),
        };
        format!(
            "Paused: {why}, so the turn stopped here with its work kept; send \u{201C}continue\u{201D} to go on."
        )
    }
}

/// One executed call as the guard compares it: its name, and fingerprints of
/// its canonical arguments and its result (a long write's contents are not
/// kept for the whole turn).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct Step {
    name: String,
    arguments: u64,
    result: u64,
    is_error: bool,
}

/// Per-turn runaway detection. Fed once per completed tool round.
#[derive(Debug, Default)]
pub(crate) struct RunawayGuard {
    rounds: usize,
    /// The previous round, as the tools returned it and as the model saw it.
    last: Option<(Vec<Step>, Vec<Step>)>,
    repeat: usize,
    seen_raw: HashSet<Step>,
    seen_fitted: HashSet<Step>,
    seen_text: HashSet<u64>,
    stale: usize,
    failed_rounds: usize,
}

/// A round's calls joined to their results by call id (a call without a
/// result is compared as a missing result).
fn steps_of(calls: &[&ToolCall], results: &[ToolResultRecord]) -> Vec<Step> {
    calls
        .iter()
        .map(|c| {
            let r = results.iter().find(|r| r.awili_call_id == c.awili_call_id);
            Step {
                name: c.name.clone(),
                arguments: fingerprint(&canonical_arguments(&c.arguments)),
                result: r.map_or(0, |r| fingerprint(&r.content)),
                is_error: r.is_some_and(|r| r.is_error),
            }
        })
        .collect()
}

impl RunawayGuard {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// The tool rounds this turn completed so far.
    pub(crate) fn rounds(&self) -> usize {
        self.rounds
    }

    /// Record one completed tool round — the round's own text, its calls,
    /// and their results both as the tools returned them (`raw`) and as the
    /// model will see them (`fitted` to the window) — and say whether the
    /// turn should pause now. A step is the same when either view matches:
    /// a result that changed only past the cut is no news to the model, and
    /// an unchanged result cut at a different place (the window's room
    /// shrinks as the turn grows) is no news either.
    pub(crate) fn observe(
        &mut self,
        text: &str,
        calls: &[ToolCall],
        raw: &[ToolResultRecord],
        fitted: &[ToolResultRecord],
    ) -> Option<TurnPause> {
        self.observe_steps(text, calls.iter(), raw, fitted)
    }

    /// A broker-confirmed running status is evidence of an external wait.
    /// Exclude it from repeat/stall comparisons, while preserving the turn's
    /// accounting and guard for any ordinary calls in that same batch.
    pub(crate) fn observe_steps<'a>(
        &mut self,
        text: &str,
        calls: impl Iterator<Item = &'a ToolCall>,
        raw: &[ToolResultRecord],
        fitted: &[ToolResultRecord],
    ) -> Option<TurnPause> {
        self.rounds += 1;
        let calls: Vec<_> = calls.collect();
        if calls.is_empty() && !raw.is_empty() {
            // Only verified running polls were removed. Count the round
            // toward the backstop without resetting unrelated progress.
            return self.backstop();
        }
        let all_failed = !calls.is_empty()
            && calls.iter().all(|call| {
                raw.iter()
                    .find(|result| result.awili_call_id == call.awili_call_id)
                    .is_some_and(|result| result.is_error)
            });
        self.failed_rounds = if all_failed {
            self.failed_rounds + 1
        } else {
            0
        };
        let raw = steps_of(&calls, raw);
        let fitted = steps_of(&calls, fitted);

        self.repeat = match &self.last {
            Some((prev_raw, prev_fitted))
                if !raw.is_empty() && (*prev_raw == raw || *prev_fitted == fitted) =>
            {
                self.repeat + 1
            }
            _ => 1,
        };

        let text = text.trim();
        let new_text = !text.is_empty() && !self.seen_text.contains(&fingerprint(text));
        let learned = raw.is_empty()
            || raw
                .iter()
                .zip(&fitted)
                .any(|(r, f)| !self.seen_raw.contains(r) && !self.seen_fitted.contains(f));
        self.stale = if learned || new_text {
            0
        } else {
            self.stale + 1
        };

        if !text.is_empty() {
            self.seen_text.insert(fingerprint(text));
        }
        self.seen_raw.extend(raw.iter().cloned());
        self.seen_fitted.extend(fitted.iter().cloned());
        self.last = Some((raw, fitted));

        if self.repeat >= REPEAT_LIMIT {
            Some(TurnPause::Repeated { times: self.repeat })
        } else if self.failed_rounds >= TOOL_FAILURE_LIMIT {
            Some(TurnPause::ToolFailures {
                rounds: self.failed_rounds,
            })
        } else if self.stale >= STALL_LIMIT {
            Some(TurnPause::Stalled { rounds: self.stale })
        } else {
            self.backstop()
        }
    }

    fn backstop(&self) -> Option<TurnPause> {
        (self.rounds >= ROUND_BACKSTOP).then_some(TurnPause::Backstop {
            rounds: self.rounds,
        })
    }
}

/// Arguments compared by meaning, not spelling: JSON with object keys sorted
/// and no whitespace; text that is not JSON as it is.
fn canonical_arguments(raw: &str) -> String {
    fn write(v: &serde_json::Value, out: &mut String) {
        match v {
            serde_json::Value::Object(map) => {
                let mut keys: Vec<&String> = map.keys().collect();
                keys.sort();
                out.push('{');
                for (i, k) in keys.into_iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    out.push_str(&serde_json::Value::String(k.clone()).to_string());
                    out.push(':');
                    write(&map[k], out);
                }
                out.push('}');
            }
            serde_json::Value::Array(items) => {
                out.push('[');
                for (i, item) in items.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    write(item, out);
                }
                out.push(']');
            }
            other => out.push_str(&other.to_string()),
        }
    }
    match serde_json::from_str::<serde_json::Value>(raw) {
        Ok(v) => {
            let mut out = String::new();
            write(&v, &mut out);
            out
        }
        Err(_) => raw.to_string(),
    }
}

/// A stable in-process fingerprint (results can be whole files; only
/// equality within one turn matters).
fn fingerprint(text: &str) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    text.hash(&mut h);
    h.finish()
}

#[cfg(test)]
mod tests {
    use super::*;
    use awili_engine::events::AwiliCallId;

    fn round(n: usize, calls: &[(&str, &str, &str)]) -> (Vec<ToolCall>, Vec<ToolResultRecord>) {
        let mut cs = Vec::new();
        let mut rs = Vec::new();
        for (i, (name, args, result)) in calls.iter().enumerate() {
            let id = AwiliCallId(format!("r{n}-c{i}"));
            cs.push(ToolCall {
                awili_call_id: id.clone(),
                provider_call_id: Some(format!("p{n}-{i}")),
                name: (*name).into(),
                arguments: (*args).into(),
            });
            rs.push(ToolResultRecord {
                awili_call_id: id,
                content: (*result).into(),
                is_error: false,
            });
        }
        (cs, rs)
    }

    fn feed(
        g: &mut RunawayGuard,
        n: usize,
        text: &str,
        calls: &[(&str, &str, &str)],
    ) -> Option<TurnPause> {
        let (c, r) = round(n, calls);
        g.observe(text, &c, &r, &r)
    }

    #[test]
    fn confirmed_running_polls_do_not_trip_the_repeat_guard() {
        let mut guard = RunawayGuard::new();
        for n in 0..REPEAT_LIMIT + STALL_LIMIT {
            let (_, results) = round(n, &[("job_status", "{}", "running")]);
            assert_eq!(
                guard.observe_steps("", std::iter::empty(), &results, &results),
                None
            );
        }
        assert_eq!(guard.rounds(), REPEAT_LIMIT + STALL_LIMIT);
    }

    #[test]
    fn a_live_poll_does_not_clear_an_interleaved_repeat() {
        let mut guard = RunawayGuard::new();
        for n in 0..REPEAT_LIMIT {
            let (_, poll) = round(n, &[("job_status", "{}", "running")]);
            assert_eq!(
                guard.observe_steps("", std::iter::empty(), &poll, &poll),
                None
            );
            let pause = feed(&mut guard, n, "", &[("read", "{}", "same")]);
            assert_eq!(
                pause,
                (n + 1 == REPEAT_LIMIT).then_some(TurnPause::Repeated {
                    times: REPEAT_LIMIT
                }),
            );
        }
    }

    #[test]
    fn varied_tool_failures_pause_and_a_success_resets_the_streak() {
        let mut guard = RunawayGuard::new();
        for index in 0..=2 * TOOL_FAILURE_LIMIT {
            let args = format!(r#"{{"attempt":{index}}}"#);
            let (calls, mut results) = round(
                index,
                &[("read", &args, "lookup"), ("check", &args, "check")],
            );
            results[0].is_error = true;
            results[1].is_error = index != TOOL_FAILURE_LIMIT - 1;
            let expected =
                (index == 2 * TOOL_FAILURE_LIMIT - 1).then_some(TurnPause::ToolFailures {
                    rounds: TOOL_FAILURE_LIMIT,
                });
            assert_eq!(guard.observe(&args, &calls, &results, &results), expected);
            if expected.is_some() {
                break;
            }
        }
    }

    #[test]
    fn the_same_call_with_the_same_result_four_times_in_a_row_pauses() {
        let mut g = RunawayGuard::new();
        for n in 0..3 {
            assert_eq!(
                feed(&mut g, n, "", &[("fs.read", r#"{"path":"a"}"#, "hi")]),
                None
            );
        }
        assert_eq!(
            feed(&mut g, 3, "", &[("fs.read", r#"{"path":"a"}"#, "hi")]),
            Some(TurnPause::Repeated { times: 4 })
        );
    }

    #[test]
    fn argument_spelling_does_not_hide_a_repeat() {
        let mut g = RunawayGuard::new();
        let spellings = [
            r#"{"path":"a","limit":5}"#,
            r#"{"limit": 5, "path": "a"}"#,
            r#"{ "path" : "a", "limit" : 5 }"#,
            r#"{"limit":5,"path":"a"}"#,
        ];
        let mut last = None;
        for (n, args) in spellings.iter().enumerate() {
            last = feed(&mut g, n, "", &[("fs.read", args, "hi")]);
        }
        assert_eq!(last, Some(TurnPause::Repeated { times: 4 }));
    }

    /// Review round 6: the same file re-read while the window's room
    /// shrinks is cut at a different place each time (the model's view
    /// differs, the tool's does not), and a log that grew only past the cut
    /// differs to the tool but not to the model: either is a repeat.
    #[test]
    fn a_repeat_in_either_view_counts() {
        for raw_changes in [false, true] {
            let mut g = RunawayGuard::new();
            let mut last = None;
            for n in 0..4 {
                let (c, mut raw) = round(n, &[("fs.read", r#"{"path":"big"}"#, "whole file")]);
                let mut fitted = raw.clone();
                if raw_changes {
                    raw[0].content = format!("head ... tail {n}");
                    fitted[0].content = "head [cut]".into();
                } else {
                    fitted[0].content = format!("whole [cut at {}]", 100 - n);
                }
                last = g.observe("", &c, &raw, &fitted);
            }
            assert_eq!(
                last,
                Some(TurnPause::Repeated { times: 4 }),
                "{raw_changes}"
            );
        }
    }

    #[test]
    fn forty_rounds_of_distinct_calls_never_pause() {
        let mut g = RunawayGuard::new();
        for n in 0..40 {
            let args = format!(r#"{{"path":"f{n}.txt"}}"#);
            assert_eq!(
                feed(&mut g, n, "", &[("fs.read", &args, "same body")]),
                None,
                "round {n}"
            );
        }
    }

    #[test]
    fn a_repeat_whose_result_changed_is_progress() {
        let mut g = RunawayGuard::new();
        // A job polled until it finishes: same call, a different answer each
        // time, for far longer than either limit.
        for n in 0..30 {
            let result = format!("running {n}%");
            assert_eq!(
                feed(&mut g, n, "", &[("job_status", r#"{"id":"j1"}"#, &result)]),
                None,
                "round {n}"
            );
        }
        // Even an interrupted streak starts again: three repeats, a changed
        // result, three more.
        let mut g = RunawayGuard::new();
        for (n, result) in ["a", "a", "a", "b", "b", "b"].iter().enumerate() {
            assert_eq!(feed(&mut g, n, "", &[("t", "{}", result)]), None);
        }
    }

    #[test]
    fn three_repeats_between_other_work_never_pause() {
        let mut g = RunawayGuard::new();
        for n in 0..30 {
            let pause = if n % 2 == 0 {
                feed(&mut g, n, "", &[("run_tests", "{}", "1 failed")])
            } else {
                let args = format!(r#"{{"path":"x.py","find":"v{n}","replace":"v{}"}}"#, n + 1);
                feed(&mut g, n, "", &[("fs.edit", &args, "edited")])
            };
            assert_eq!(pause, None, "round {n}");
        }
    }

    #[test]
    fn a_two_step_loop_with_nothing_new_pauses_as_a_stall() {
        let mut g = RunawayGuard::new();
        let mut paused = None;
        for n in 0..20 {
            let call = if n % 2 == 0 {
                ("fs.read", r#"{"path":"a"}"#, "A")
            } else {
                ("fs.read", r#"{"path":"b"}"#, "B")
            };
            if let Some(p) = feed(&mut g, n, "", &[call]) {
                paused = Some((n, p));
                break;
            }
        }
        // Rounds 0 and 1 are new; rounds 2..=9 only repeat them.
        assert_eq!(
            paused,
            Some((
                9,
                TurnPause::Stalled {
                    rounds: STALL_LIMIT
                }
            ))
        );
    }

    #[test]
    fn new_text_is_progress_for_the_stall_guard() {
        let mut g = RunawayGuard::new();
        for n in 0..20 {
            let call = if n % 2 == 0 {
                ("fs.read", r#"{"path":"a"}"#, "A")
            } else {
                ("fs.read", r#"{"path":"b"}"#, "B")
            };
            let text = format!("step {n}");
            assert_eq!(feed(&mut g, n, &text, &[call]), None, "round {n}");
        }
    }

    #[test]
    fn a_batch_repeated_whole_is_a_repeat() {
        let mut g = RunawayGuard::new();
        let batch = [
            ("fs.read", r#"{"path":"a"}"#, "A"),
            ("fs.read", r#"{"path":"b"}"#, "B"),
        ];
        let mut last = None;
        for n in 0..4 {
            last = feed(&mut g, n, "", &batch);
        }
        assert_eq!(last, Some(TurnPause::Repeated { times: 4 }));
    }

    #[test]
    fn the_backstop_pauses_a_long_varied_turn() {
        let mut g = RunawayGuard::new();
        for n in 0..ROUND_BACKSTOP - 1 {
            let args = format!(r#"{{"n":{n}}}"#);
            assert_eq!(feed(&mut g, n, "", &[("t", &args, "ok")]), None);
        }
        let args = format!(r#"{{"n":{}}}"#, ROUND_BACKSTOP);
        assert_eq!(
            feed(&mut g, ROUND_BACKSTOP, "", &[("t", &args, "ok")]),
            Some(TurnPause::Backstop {
                rounds: ROUND_BACKSTOP
            })
        );
    }

    #[test]
    fn the_pause_says_why_in_one_plain_sentence() {
        let s = TurnPause::Repeated { times: 4 }.plain();
        assert_eq!(
            s,
            "Paused: the model repeated the same step 4 times in a row with the same result, so \
             the turn stopped here with its work kept; send \u{201C}continue\u{201D} to go on."
        );
        for p in [
            TurnPause::Repeated { times: 4 },
            TurnPause::Stalled { rounds: 8 },
            TurnPause::Backstop { rounds: 200 },
            TurnPause::ContextFull {
                window_tokens: 32_768,
            },
        ] {
            let s = p.plain();
            assert!(s.starts_with("Paused: "), "{s}");
            assert!(s.ends_with("to go on."), "{s}");
            assert_eq!(s.matches(". ").count(), 0, "one sentence: {s}");
            assert!(!s.contains('\n'), "{s}");
        }
    }
}
