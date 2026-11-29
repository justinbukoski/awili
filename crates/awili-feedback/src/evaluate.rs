//! The one case this slice measures, over recorded facts only.
//!
//! `single_job_chain`: a job was launched, the same job was seen running,
//! and the same job was then seen exited with an integer exit code — with no
//! other launch in between. That is observed TOOL BEHAVIOR. Nothing here
//! reads or grades what a model wrote, and nothing here asks the shell
//! anything.
//!
//! A conversation's rows are walked in capture order and cut into
//! EPISODES. An episode begins at the first row that belongs to no finished
//! episode and ends at the first row that decides it: the launched job's
//! exit (the chain is complete), or the first row that makes the chain
//! impossible (a mark, a second launch, a status about another job or with
//! no launch). Where an episode ends depends only on the rows, never on when
//! or how often the store is drained, so two jobs run one after the other
//! are two episodes whether they are drained together or apart, and a second
//! launch before the first job's exit ends the episode as not observed
//! either way.
//!
//! Time is part of the evidence: an episode takes no row captured more than
//! the payload lifetime after its first row. A launch older than that can
//! never be completed by a later exit; it ends as expired.
//!
//! The evaluation is fail-closed. Evidence that is merely incomplete (no
//! exit yet) stays pending until it expires.

use std::collections::{BTreeSet, HashMap};

pub const CASE_SINGLE_JOB_CHAIN: &str = "single_job_chain";
pub const CASE_VERSION: i64 = 1;

/// Why something could not be established. A CLOSED set: this enum is the
/// only thing a "mark" can be anywhere in the store or in a receipt, so no
/// free text can travel as one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Mark {
    IdentityMismatch,
    NotOk,
    LaunchIdUnreadable,
    RequestIdUnreadable,
    ResponseIdMismatch,
    RunningUnreadable,
    ExitUnreadable,
    ExitUnknown,
    RunningWithExit,
    DuplicateFinalization,
    FinalizedWithoutStart,
    DuplicateStart,
    DuplicateIntent,
    OutsideTurn,
    UnfinalizedDispatch,
    JournalInconsistent,
    Truncated,
    /// Anything that is not one of the names above.
    Invalid,
}

impl Mark {
    pub const ALL: [Mark; 18] = [
        Mark::IdentityMismatch,
        Mark::NotOk,
        Mark::LaunchIdUnreadable,
        Mark::RequestIdUnreadable,
        Mark::ResponseIdMismatch,
        Mark::RunningUnreadable,
        Mark::ExitUnreadable,
        Mark::ExitUnknown,
        Mark::RunningWithExit,
        Mark::DuplicateFinalization,
        Mark::FinalizedWithoutStart,
        Mark::DuplicateStart,
        Mark::DuplicateIntent,
        Mark::OutsideTurn,
        Mark::UnfinalizedDispatch,
        Mark::JournalInconsistent,
        Mark::Truncated,
        Mark::Invalid,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Mark::IdentityMismatch => "identity_mismatch",
            Mark::NotOk => "not_ok",
            Mark::LaunchIdUnreadable => "launch_id_unreadable",
            Mark::RequestIdUnreadable => "request_id_unreadable",
            Mark::ResponseIdMismatch => "response_id_mismatch",
            Mark::RunningUnreadable => "running_unreadable",
            Mark::ExitUnreadable => "exit_unreadable",
            Mark::ExitUnknown => "exit_unknown",
            Mark::RunningWithExit => "running_with_exit",
            Mark::DuplicateFinalization => "duplicate_finalization",
            Mark::FinalizedWithoutStart => "finalized_without_start",
            Mark::DuplicateStart => "duplicate_start",
            Mark::DuplicateIntent => "duplicate_intent",
            Mark::OutsideTurn => "outside_turn",
            Mark::UnfinalizedDispatch => "unfinalized_dispatch",
            Mark::JournalInconsistent => "journal_inconsistent",
            Mark::Truncated => "truncated",
            Mark::Invalid => "invalid_mark",
        }
    }

    /// The mark with exactly this name; any other text is [`Mark::Invalid`].
    pub fn from_name(name: &str) -> Mark {
        Mark::ALL
            .into_iter()
            .find(|mark| mark.as_str() == name)
            .unwrap_or(Mark::Invalid)
    }
}

/// One stored operation row, as the evaluation sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpRow {
    pub seq: i64,
    pub turn_ref: String,
    pub op_order: i64,
    pub kind: RowKind,
    pub job_ref: Option<String>,
    pub running: Option<bool>,
    pub exit_code: Option<i64>,
    pub marks: Vec<Mark>,
    pub captured_at_ms: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RowKind {
    Launch,
    Status,
    /// Carries marks about the turn as a whole (no operation of its own).
    Turn,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaseResult {
    Observed,
    NotObserved,
    /// The evidence aged out before it was complete.
    Expired,
}

impl CaseResult {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Observed => "observed",
            Self::NotObserved => "not_observed",
            Self::Expired => "expired",
        }
    }
}

/// What was counted. Facts only: no weight, no label, no score. Every field
/// is a number, a bit, a digest the store made, or a [`Mark`].
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Facts {
    pub turns: u64,
    pub launches: u64,
    pub statuses: u64,
    pub running_seen: bool,
    /// The exit code of the launched job, when its exit was seen.
    pub exit_code: Option<i64>,
    /// The launched job, when a launch established one.
    pub job_ref: Option<String>,
    pub marks: Vec<Mark>,
}

impl Facts {
    pub fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "turns": self.turns,
            "launches": self.launches,
            "statuses": self.statuses,
            "running_seen": self.running_seen,
            "exit_code": self.exit_code,
            "job_ref": self.job_ref,
            "marks": self.marks.iter().map(|m| m.as_str()).collect::<Vec<_>>(),
        })
    }
}

pub const REASON_CHAIN_COMPLETE: &str = "launch_running_exit";
pub const REASON_UNRESOLVED_MARKS: &str = "unresolved_marks";
pub const REASON_MULTIPLE_LAUNCHES: &str = "multiple_launches";
pub const REASON_STATUS_WITHOUT_LAUNCH: &str = "status_without_launch";
pub const REASON_WRONG_JOB: &str = "wrong_job";
pub const REASON_NO_RUNNING_OBSERVATION: &str = "no_running_observation";
pub const REASON_NO_TERMINAL_EXIT: &str = "no_terminal_exit";
pub const REASON_WINDOW_TOO_LARGE: &str = "window_too_large";
/// After a job's chain was observed complete, a later status said it was
/// running, or reported another exit code.
pub const REASON_LATE_CONTRADICTION: &str = "late_contradiction";

/// One decided episode.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Decided {
    /// The episode's first row — its identity, whenever it is decided.
    pub first_turn_ref: String,
    pub first_op_order: i64,
    pub result: CaseResult,
    pub reason: &'static str,
    pub facts: Facts,
}

/// What walking one conversation's rows decided.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Walk {
    pub decided: Vec<Decided>,
    /// Jobs whose observed chain a later status contradicted.
    pub late_contradictions: Vec<String>,
    /// Rows (`seq`) that are finished with: decided episodes' and late ones.
    pub delete: Vec<i64>,
    /// Jobs of decided episodes; the exit code only for an observed chain.
    pub settle: Vec<(String, Option<i64>)>,
    /// Statuses about an already settled job, dropped.
    pub late_rows_dropped: usize,
    /// The last episode is neither decided nor expired.
    pub pending: bool,
}

struct Episode {
    first_turn_ref: String,
    first_op_order: i64,
    first_at_ms: i64,
    seqs: Vec<i64>,
    turns: BTreeSet<String>,
    jobs: BTreeSet<String>,
    marks: BTreeSet<Mark>,
    facts: Facts,
}

impl Episode {
    fn starting_at(row: &OpRow) -> Self {
        Self {
            first_turn_ref: row.turn_ref.clone(),
            first_op_order: row.op_order,
            first_at_ms: row.captured_at_ms,
            seqs: Vec::new(),
            turns: BTreeSet::new(),
            jobs: BTreeSet::new(),
            marks: BTreeSet::new(),
            facts: Facts::default(),
        }
    }

    /// Take `row`; `Some` when it decides the episode.
    fn push(&mut self, row: &OpRow) -> Option<(CaseResult, &'static str)> {
        let not = |reason| Some((CaseResult::NotObserved, reason));
        self.seqs.push(row.seq);
        self.turns.insert(row.turn_ref.clone());
        if let Some(job) = &row.job_ref {
            self.jobs.insert(job.clone());
        }
        match row.kind {
            RowKind::Launch => self.facts.launches += 1,
            RowKind::Status => self.facts.statuses += 1,
            RowKind::Turn => {}
        }
        if !row.marks.is_empty() {
            self.marks.extend(row.marks.iter().copied());
            return not(REASON_UNRESOLVED_MARKS);
        }
        match row.kind {
            // A turn row exists only to carry marks.
            RowKind::Turn => not(REASON_UNRESOLVED_MARKS),
            RowKind::Launch => {
                if self.facts.launches > 1 {
                    return not(REASON_MULTIPLE_LAUNCHES);
                }
                // An unmarked launch always names its job.
                let Some(job) = &row.job_ref else {
                    return not(REASON_UNRESOLVED_MARKS);
                };
                self.facts.job_ref = Some(job.clone());
                None
            }
            RowKind::Status => {
                let Some(launched) = &self.facts.job_ref else {
                    return not(REASON_STATUS_WITHOUT_LAUNCH);
                };
                if row.job_ref.as_ref() != Some(launched) {
                    return not(REASON_WRONG_JOB);
                }
                match (row.running, row.exit_code) {
                    (Some(true), None) => {
                        self.facts.running_seen = true;
                        None
                    }
                    (Some(false), Some(code)) => {
                        self.facts.exit_code = Some(code);
                        if self.facts.running_seen {
                            Some((CaseResult::Observed, REASON_CHAIN_COMPLETE))
                        } else {
                            not(REASON_NO_RUNNING_OBSERVATION)
                        }
                    }
                    // An unmarked status is one of the two shapes above.
                    _ => not(REASON_UNRESOLVED_MARKS),
                }
            }
        }
    }
}

/// Walk one conversation's rows (in `seq` order). `settled` holds the jobs
/// of episodes decided earlier (the exit code for an observed chain).
/// `ttl_ms` is the payload lifetime; `truncated` says more rows exist than
/// were read.
pub fn walk(
    rows: &[OpRow],
    settled: &HashMap<String, Option<i64>>,
    now_ms: i64,
    ttl_ms: i64,
    truncated: bool,
) -> Walk {
    let mut settled = settled.clone();
    let mut out = Walk::default();
    let mut current: Option<Episode> = None;

    fn decide(
        episode: Episode,
        result: CaseResult,
        reason: &'static str,
        settled: &mut HashMap<String, Option<i64>>,
        out: &mut Walk,
    ) {
        let mut facts = episode.facts;
        facts.turns = episode.turns.len() as u64;
        facts.marks = episode.marks.into_iter().collect();
        for job in episode.jobs {
            let exit = (result == CaseResult::Observed && facts.job_ref.as_ref() == Some(&job))
                .then_some(facts.exit_code)
                .flatten();
            settled.insert(job.clone(), exit);
            out.settle.push((job, exit));
        }
        out.delete.extend(episode.seqs);
        out.decided.push(Decided {
            first_turn_ref: episode.first_turn_ref,
            first_op_order: episode.first_op_order,
            result,
            reason,
            facts,
        });
    }

    for row in rows {
        // An episode takes nothing captured past its lifetime.
        if current
            .as_ref()
            .is_some_and(|ep| row.captured_at_ms - ep.first_at_ms > ttl_ms)
        {
            let episode = current.take().expect("checked above");
            decide(
                episode,
                CaseResult::Expired,
                REASON_NO_TERMINAL_EXIT,
                &mut settled,
                &mut out,
            );
        }
        // A status about a job whose episode is over opens no new one.
        if row.kind == RowKind::Status {
            if let Some(known) = row.job_ref.as_ref().and_then(|job| settled.get(job)) {
                let contradicts = row.marks.is_empty()
                    && known.is_some_and(|exit| {
                        row.running == Some(true) || row.exit_code.is_some_and(|code| code != exit)
                    });
                let job = row.job_ref.clone().expect("matched above");
                if contradicts && !out.late_contradictions.contains(&job) {
                    out.late_contradictions.push(job);
                }
                out.delete.push(row.seq);
                out.late_rows_dropped += 1;
                continue;
            }
        }
        let episode = current.get_or_insert_with(|| Episode::starting_at(row));
        if let Some((result, reason)) = episode.push(row) {
            let episode = current.take().expect("just used");
            decide(episode, result, reason, &mut settled, &mut out);
        }
    }

    if let Some(episode) = current {
        if now_ms - episode.first_at_ms > ttl_ms {
            decide(
                episode,
                CaseResult::Expired,
                REASON_NO_TERMINAL_EXIT,
                &mut settled,
                &mut out,
            );
        } else if truncated && out.delete.is_empty() {
            // More rows than one pass reads, and none of them decided
            // anything: end it rather than never make progress.
            decide(
                episode,
                CaseResult::NotObserved,
                REASON_WINDOW_TOO_LARGE,
                &mut settled,
                &mut out,
            );
        } else {
            out.pending = true;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const TTL: i64 = 1_000;

    fn row(seq: i64, turn: &str, kind: RowKind, job: Option<&str>) -> OpRow {
        OpRow {
            seq,
            turn_ref: turn.into(),
            op_order: seq,
            kind,
            job_ref: job.map(str::to_string),
            running: None,
            exit_code: None,
            marks: Vec::new(),
            captured_at_ms: 0,
        }
    }
    fn launch(seq: i64, turn: &str, job: &str) -> OpRow {
        row(seq, turn, RowKind::Launch, Some(job))
    }
    fn running(seq: i64, turn: &str, job: &str) -> OpRow {
        OpRow {
            running: Some(true),
            ..row(seq, turn, RowKind::Status, Some(job))
        }
    }
    fn exited(seq: i64, turn: &str, job: &str, code: i64) -> OpRow {
        OpRow {
            running: Some(false),
            exit_code: Some(code),
            ..row(seq, turn, RowKind::Status, Some(job))
        }
    }
    fn at(mut op: OpRow, ms: i64) -> OpRow {
        op.captured_at_ms = ms;
        op
    }
    fn go(rows: &[OpRow]) -> Walk {
        walk(rows, &HashMap::new(), 0, TTL, false)
    }
    fn results(w: &Walk) -> Vec<(&'static str, &'static str)> {
        w.decided
            .iter()
            .map(|d| (d.result.as_str(), d.reason))
            .collect()
    }

    #[test]
    fn mark_names_are_a_closed_set() {
        for mark in Mark::ALL {
            assert_eq!(Mark::from_name(mark.as_str()), mark);
        }
        for text in [
            "client_secret_canary",
            "",
            "not_ok ",
            "NOT_OK",
            "not_ok,exit_unknown",
            "rm -rf /",
        ] {
            assert_eq!(Mark::from_name(text), Mark::Invalid, "{text:?}");
        }
    }

    #[test]
    fn one_launch_seen_running_then_exited_is_observed_with_the_exact_exit() {
        let w = go(&[
            launch(1, "t0", "A"),
            running(2, "t0", "A"),
            exited(3, "t1", "A", 7),
            exited(4, "t1", "A", 7),
        ]);
        assert_eq!(results(&w), vec![("observed", REASON_CHAIN_COMPLETE)]);
        assert_eq!(
            w.decided[0].facts,
            Facts {
                turns: 2,
                launches: 1,
                statuses: 2,
                running_seen: true,
                exit_code: Some(7),
                job_ref: Some("A".into()),
                marks: vec![],
            }
        );
        // The repeat of the exit is a late row of a settled job.
        assert_eq!(w.delete, vec![1, 2, 3, 4]);
        assert_eq!(w.late_rows_dropped, 1);
        assert_eq!(w.settle, vec![("A".to_string(), Some(7))]);
        assert!(!w.pending && w.late_contradictions.is_empty());
    }

    #[test]
    fn two_jobs_one_after_the_other_are_two_episodes_however_they_are_drained() {
        let a = [
            launch(1, "t0", "A"),
            running(2, "t0", "A"),
            exited(3, "t1", "A", 7),
        ];
        let b = [
            launch(4, "t2", "B"),
            running(5, "t2", "B"),
            exited(6, "t3", "B", 0),
        ];
        let all: Vec<OpRow> = a.iter().chain(&b).cloned().collect();

        let together = go(&all);
        assert_eq!(
            results(&together),
            vec![
                ("observed", REASON_CHAIN_COMPLETE),
                ("observed", REASON_CHAIN_COMPLETE)
            ]
        );

        // Apart: A alone, then B with A settled; and cut at every row.
        for cut in 0..=all.len() {
            let first = go(&all[..cut]);
            let settled: HashMap<String, Option<i64>> = first.settle.iter().cloned().collect();
            let kept: Vec<OpRow> = all
                .iter()
                .filter(|op| !first.delete.contains(&op.seq))
                .cloned()
                .collect();
            let second = walk(&kept, &settled, 0, TTL, false);
            let mut decided = first.decided.clone();
            decided.extend(second.decided);
            assert_eq!(decided, together.decided, "cut at {cut}");
            assert!(!second.pending);
        }
    }

    #[test]
    fn a_second_launch_before_the_first_jobs_exit_fails_however_it_is_drained() {
        let all = [
            launch(1, "t0", "A"),
            running(2, "t0", "A"),
            launch(3, "t1", "B"),
            running(4, "t1", "B"),
            exited(5, "t1", "B", 0),
            exited(6, "t1", "A", 7),
        ];
        let together = go(&all);
        assert_eq!(
            results(&together),
            vec![("not_observed", REASON_MULTIPLE_LAUNCHES)]
        );
        assert_eq!(together.decided[0].facts.launches, 2);
        assert_eq!(
            together.delete.len(),
            6,
            "the later statuses of both jobs are dropped"
        );
        assert!(together.late_contradictions.is_empty());
        for cut in 0..=all.len() {
            let first = go(&all[..cut]);
            let settled: HashMap<String, Option<i64>> = first.settle.iter().cloned().collect();
            let kept: Vec<OpRow> = all
                .iter()
                .filter(|op| !first.delete.contains(&op.seq))
                .cloned()
                .collect();
            let second = walk(&kept, &settled, 0, TTL, false);
            let mut decided = first.decided.clone();
            decided.extend(second.decided);
            assert_eq!(decided, together.decided, "cut at {cut}");
        }
    }

    #[test]
    fn incomplete_evidence_waits() {
        let w = go(&[launch(1, "t0", "A"), running(2, "t0", "A")]);
        assert!(w.decided.is_empty() && w.pending && w.delete.is_empty());
        assert!(go(&[launch(1, "t0", "A")]).pending);
        assert!(!go(&[]).pending);
    }

    #[test]
    fn nothing_but_the_exact_chain_passes() {
        let cases: Vec<(Vec<OpRow>, &str)> = vec![
            (
                vec![launch(1, "t0", "A"), launch(2, "t1", "A")],
                REASON_MULTIPLE_LAUNCHES,
            ),
            (
                vec![running(1, "t0", "A"), exited(2, "t0", "A", 7)],
                REASON_STATUS_WITHOUT_LAUNCH,
            ),
            (
                vec![
                    launch(1, "t0", "A"),
                    running(2, "t0", "A"),
                    exited(3, "t0", "B", 7),
                ],
                REASON_WRONG_JOB,
            ),
            (
                vec![launch(1, "t0", "A"), exited(2, "t0", "A", 7)],
                REASON_NO_RUNNING_OBSERVATION,
            ),
            (
                vec![
                    launch(1, "t0", "A"),
                    row(2, "t0", RowKind::Status, Some("A")),
                ],
                REASON_UNRESOLVED_MARKS,
            ),
            (
                vec![row(1, "t0", RowKind::Launch, None)],
                REASON_UNRESOLVED_MARKS,
            ),
            (
                vec![row(1, "t0", RowKind::Turn, None)],
                REASON_UNRESOLVED_MARKS,
            ),
        ];
        for (rows, want) in cases {
            let w = go(&rows);
            assert_eq!(results(&w)[0], ("not_observed", want), "{rows:?}");
            assert!(w.decided.iter().all(|d| d.result != CaseResult::Observed));
        }
    }

    #[test]
    fn any_mark_ends_the_episode_and_only_the_mark_is_reported() {
        let mut marked = running(2, "t0", "A");
        marked.running = None;
        marked.marks = vec![Mark::ResponseIdMismatch];
        let w = go(&[
            launch(1, "t0", "A"),
            marked,
            running(3, "t0", "A"),
            exited(4, "t0", "A", 7),
        ]);
        assert_eq!(results(&w), vec![("not_observed", REASON_UNRESOLVED_MARKS)]);
        assert_eq!(w.decided[0].facts.marks, vec![Mark::ResponseIdMismatch]);
        assert_eq!(
            w.delete.len(),
            4,
            "the job's later statuses are dropped with it"
        );

        let mut turn = row(4, "t1", RowKind::Turn, None);
        turn.marks = vec![Mark::UnfinalizedDispatch];
        let w = go(&[
            launch(1, "t0", "A"),
            running(2, "t0", "A"),
            turn,
            exited(5, "t1", "A", 7),
        ]);
        assert_eq!(results(&w), vec![("not_observed", REASON_UNRESOLVED_MARKS)]);
        assert_eq!(w.decided[0].facts.exit_code, None);
    }

    #[test]
    fn a_late_status_is_dropped_and_a_contradicting_one_is_reported_once() {
        let chain = [
            launch(1, "t0", "A"),
            running(2, "t0", "A"),
            exited(3, "t0", "A", 7),
        ];
        let first = go(&chain);
        let settled: HashMap<String, Option<i64>> = first.settle.iter().cloned().collect();

        let same = walk(&[exited(4, "t1", "A", 7)], &settled, 0, TTL, false);
        assert_eq!((same.late_rows_dropped, same.delete.clone()), (1, vec![4]));
        assert!(same.decided.is_empty() && same.late_contradictions.is_empty());

        let other = walk(
            &[
                exited(4, "t1", "A", 0),
                running(5, "t1", "A"),
                exited(6, "t1", "A", 7),
            ],
            &settled,
            0,
            TTL,
            false,
        );
        assert_eq!(other.late_contradictions, vec!["A".to_string()]);
        assert_eq!(other.late_rows_dropped, 3);
        assert!(other.decided.is_empty());

        // A job settled without an observed chain has nothing to contradict.
        let failed: HashMap<String, Option<i64>> = [("A".to_string(), None)].into();
        let w = walk(&[running(4, "t1", "A")], &failed, 0, TTL, false);
        assert!(w.late_contradictions.is_empty() && w.late_rows_dropped == 1);

        // A new launch is never late.
        let w = walk(&[launch(4, "t1", "A")], &settled, 0, TTL, false);
        assert!(w.pending && w.late_rows_dropped == 0);
    }

    #[test]
    fn the_lifetime_is_enforced_at_its_exact_boundary() {
        let start = [
            at(launch(1, "t0", "A"), 100),
            at(running(2, "t0", "A"), 100),
        ];
        // Pending exactly at the limit, expired one millisecond past it.
        assert!(walk(&start, &HashMap::new(), 100 + TTL, TTL, false).pending);
        let w = walk(&start, &HashMap::new(), 100 + TTL + 1, TTL, false);
        assert_eq!(results(&w), vec![("expired", REASON_NO_TERMINAL_EXIT)]);

        // An exit captured exactly at the limit completes the chain — even
        // when the walk happens much later.
        let mut rows = start.to_vec();
        rows.push(at(exited(3, "t1", "A", 7), 100 + TTL));
        let w = walk(&rows, &HashMap::new(), 100 + 50 * TTL, TTL, false);
        assert_eq!(results(&w), vec![("observed", REASON_CHAIN_COMPLETE)]);

        // One millisecond later it cannot: the launch expired first, and the
        // exit is a late row of a job settled without a chain. Walking early
        // (before the exit) and late agree.
        let mut rows = start.to_vec();
        rows.push(at(exited(3, "t1", "A", 7), 100 + TTL + 1));
        let late = walk(&rows, &HashMap::new(), 100 + 50 * TTL, TTL, false);
        assert_eq!(results(&late), vec![("expired", REASON_NO_TERMINAL_EXIT)]);
        assert_eq!((late.late_rows_dropped, late.delete.len()), (1, 3));
        assert_eq!(late.decided[0].facts.exit_code, None);
        let early = walk(&start, &HashMap::new(), 100 + TTL + 1, TTL, false);
        assert_eq!(early.decided, late.decided);
    }

    #[test]
    fn a_truncated_read_makes_progress_without_guessing() {
        let rows = [launch(1, "t0", "A"), running(2, "t0", "A")];
        let w = walk(&rows, &HashMap::new(), 0, TTL, true);
        assert_eq!(results(&w), vec![("not_observed", REASON_WINDOW_TOO_LARGE)]);
        // When the read decided something, the tail simply waits for the
        // next pass.
        let rows = [
            launch(1, "t0", "A"),
            running(2, "t0", "A"),
            exited(3, "t0", "A", 7),
            launch(4, "t1", "B"),
        ];
        let w = walk(&rows, &HashMap::new(), 0, TTL, true);
        assert_eq!(results(&w), vec![("observed", REASON_CHAIN_COMPLETE)]);
        assert!(w.pending);
    }
}
