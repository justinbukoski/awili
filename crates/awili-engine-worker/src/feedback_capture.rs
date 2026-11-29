//! Opt-in feedback capture — the worker's one boundary into the local
//! feedback store (`awili-feedback`). Off unless the worker was built with
//! [`crate::AwiliEngineWorker::with_feedback_capture`].
//!
//! Three moments, all on the worker thread and all from the worker's own
//! execution log:
//!
//! - a turn's `turn_opened` has been durably committed (the seam's
//!   `TurnHost::turn_opened` hook): it is marked eligible. Only turns whose
//!   open committed while capture was on can ever be captured — there is no
//!   backfill, and a turn number whose open never committed carries no
//!   eligibility over to whoever uses that number next. Whether capture is
//!   on is fixed when the worker is built, before any turn;
//! - a turn has ended: if the log holds its committed `turn_closed`, the
//!   allowlisted job facts of that turn (`awili_seam::job_facts`) are stored
//!   and the eligibility is consumed;
//! - a worker starts: eligible turns the log shows closed (the earlier
//!   worker stopped between the close and the capture) are captured now,
//!   within the store's short eligibility lifetime.
//!
//! Nothing here can change a turn: every entry point swallows its own
//! errors and panics, returns nothing, and says at most one line on stderr.
//! No prompt, command, path, output or model text is read into the store.
//!
//! Cutting it out means deleting this module, the `feedback` field and its
//! builder, and the three calls in `run`.

use std::path::PathBuf;
use std::sync::Arc;

use awili_engine_log::schema::LogRecordV1;
use awili_feedback::{DrainLimits, Generation, JobOp, Mark, OpKind, Store, TurnObservation};
use awili_seam::job_facts::{closed_turn_job_facts, ClosedTurnJobFacts, ShellJobOpKind};

/// Eligible turns looked at in one reconciliation.
const RECONCILE_LIMIT: usize = 1024;

/// The owner's opt-in: where the feedback store lives and which
/// conversation this worker serves.
#[derive(Clone)]
pub struct FeedbackCapture {
    store_dir: PathBuf,
    conversation: String,
    clock: Arc<dyn Fn() -> i64 + Send + Sync>,
}

impl std::fmt::Debug for FeedbackCapture {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FeedbackCapture").finish_non_exhaustive()
    }
}

impl FeedbackCapture {
    /// `store_dir` is the absolute folder the owner chose; `conversation`
    /// identifies this conversation (it is stored only as a salted digest).
    pub fn new(store_dir: impl Into<PathBuf>, conversation: impl Into<String>) -> Self {
        Self {
            store_dir: store_dir.into(),
            conversation: conversation.into(),
            clock: Arc::new(awili_feedback::now_ms),
        }
    }

    /// Tests: the time the capture believes it is.
    #[cfg(test)]
    pub(crate) fn with_clock(mut self, clock: Arc<dyn Fn() -> i64 + Send + Sync>) -> Self {
        self.clock = clock;
        self
    }
}

/// What the store is told about one closed turn.
fn observation(facts: &ClosedTurnJobFacts) -> TurnObservation {
    let mut turn_marks = Vec::new();
    if facts.unfinalized > 0 {
        turn_marks.push(Mark::UnfinalizedDispatch);
    }
    if facts.truncated {
        turn_marks.push(Mark::Truncated);
    }
    if facts.inconsistent {
        turn_marks.push(Mark::JournalInconsistent);
    }
    TurnObservation {
        ops: facts
            .ops
            .iter()
            .map(|op| JobOp {
                order: op.order,
                kind: match op.kind {
                    ShellJobOpKind::Launch => OpKind::Launch,
                    ShellJobOpKind::Status => OpKind::Status,
                },
                job_id: op.job_id.clone(),
                running: op.running,
                exit_code: op.exit_code,
                // By exact name into the store's closed set; a name the
                // store does not know becomes its fixed invalid mark.
                marks: op.marks.iter().map(|m| Mark::from_name(m)).collect(),
            })
            .collect(),
        turn_marks,
    }
}

/// The live half: owned by one running worker.
pub(crate) struct Capturer {
    cfg: FeedbackCapture,
    store: Option<Store>,
    /// The store's purge generation as last read before a turn started.
    generation: Option<Generation>,
}

impl Capturer {
    pub(crate) fn new(cfg: FeedbackCapture) -> Self {
        Self {
            cfg,
            store: None,
            generation: None,
        }
    }

    /// Run `work` against the store. Whatever goes wrong stays here.
    fn guarded(
        &mut self,
        what: &str,
        work: impl FnOnce(&mut Store, &FeedbackCapture) -> Result<(), awili_feedback::Error>,
    ) {
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            if self.store.is_none() {
                self.store = Some(Store::open(&self.cfg.store_dir)?);
            }
            let store = self.store.as_mut().expect("opened above");
            work(store, &self.cfg)
        }));
        match outcome {
            Ok(Ok(())) => {}
            Ok(Err(e)) => {
                eprintln!("awili-engine-worker: feedback capture skipped ({what}): {e}");
            }
            Err(_) => {
                // A store that panicked is not used again by this worker.
                self.store = None;
                eprintln!("awili-engine-worker: feedback capture skipped ({what}): internal error");
            }
        }
    }

    /// Capture every eligible turn of this conversation that `records`
    /// shows closed, OLDEST FIRST. `records` is the worker's own execution
    /// log, and its order is the order turns are captured in — the store
    /// evaluates rows in the order they arrive, so a newer turn must never
    /// get in ahead of an older one that is still waiting. The first capture
    /// that fails ends the pass: everything newer stays eligible and is
    /// taken, in order, by a later pass. An eligible turn the log does not
    /// show closed is simply not matched; it holds nothing back.
    fn reconcile_with(
        store: &mut Store,
        cfg: &FeedbackCapture,
        records: &[LogRecordV1],
    ) -> Result<(), awili_feedback::Error> {
        let now = (cfg.clock)();
        let open = store.open_turns(&cfg.conversation, now, RECONCILE_LIMIT)?;
        if open.is_empty() {
            return Ok(());
        }
        if open.is_truncated() {
            // More turns are waiting than one pass looks at, so "not in the
            // list" no longer means "not eligible" and order could not be
            // kept. Capture nothing now; eligibility is short-lived, so the
            // backlog retires itself.
            eprintln!("awili-engine-worker: feedback capture skipped (too many turns waiting)");
            return Ok(());
        }
        for record in records {
            let LogRecordV1::TurnClosed { turn_id, .. } = record else {
                continue;
            };
            if !open.contains(turn_id) {
                continue;
            }
            if let Some(facts) = closed_turn_job_facts(records, turn_id) {
                store.capture_closed_turn(&cfg.conversation, turn_id, &observation(&facts), now)?;
            }
        }
        Ok(())
    }

    /// At the worker's start, with the log as found.
    pub(crate) fn worker_started(&mut self, records: &[LogRecordV1]) {
        self.guarded("start", |store, cfg| {
            Self::reconcile_with(store, cfg, records)?;
            // No daemon expires old payload; a starting worker does a
            // bounded pass. Another drain running is not a problem.
            match store.expire(
                (cfg.clock)(),
                DrainLimits {
                    max_scopes: 16,
                    ..DrainLimits::default()
                },
            ) {
                Ok(_) | Err(awili_feedback::Error::Busy) => Ok(()),
                Err(e) => Err(e),
            }
        });
    }

    /// A turn is about to run; nothing about THAT turn is written here.
    /// `read_log` is called only when an earlier turn of this worker is
    /// still waiting to be captured (its capture could not get into the
    /// store at the time).
    ///
    /// It also snapshots the store's purge generation for the turn's
    /// eligibility (see [`Self::turn_open_committed`]). When the store
    /// cannot be read just now, the last generation this worker read stands:
    /// an older snapshot can only be more conservative.
    pub(crate) fn before_turn(&mut self, read_log: impl FnOnce() -> Option<Vec<LogRecordV1>>) {
        let mut snapshot = None;
        self.guarded("before turn", |store, _cfg| {
            snapshot = Some(store.generation()?);
            Ok(())
        });
        if snapshot.is_some() {
            self.generation = snapshot;
        }
        self.guarded("before turn", |store, cfg| {
            let now = (cfg.clock)();
            if !store
                .open_turns(&cfg.conversation, now, RECONCILE_LIMIT)?
                .is_empty()
            {
                if let Some(records) = read_log() {
                    Self::reconcile_with(store, cfg, &records)?;
                }
            }
            Ok(())
        });
    }

    /// The turn's `turn_opened` is durably in the journal (the seam calls
    /// this right after that append succeeded): only now is the turn
    /// eligible. A worker that stops between the two leaves a committed turn
    /// with no eligibility — never captured — and a turn whose open did not
    /// commit never gets here, so its number can be used again by a later
    /// worker (capture on or off) without inheriting anything.
    ///
    /// The row is written only in the purge generation snapshotted before
    /// the turn started, checked inside the writing transaction. If the
    /// owner purged in between — even in the instant between the journal
    /// commit and this call — or no generation could be read, this turn is
    /// not eligible. Only this turn: the next one snapshots afresh.
    pub(crate) fn turn_open_committed(&mut self, turn_id: &str) {
        let Some(generation) = self.generation.clone() else {
            eprintln!("awili-engine-worker: feedback capture skipped (turn open): no snapshot");
            return;
        };
        self.guarded("turn open", |store, cfg| {
            store
                .mark_turn_eligible_in(&cfg.conversation, turn_id, &generation, (cfg.clock)())
                .map(|_| ())
        });
    }

    /// A turn has ended, however it ended. From ONE read of the log, every
    /// eligible turn it shows closed — this one and any earlier one whose
    /// capture could not get into the store at the time — is captured in
    /// journal order ([`Self::reconcile_with`]). This turn is never written
    /// ahead of an older one: if the older capture fails again, this one
    /// stays eligible too and both wait for the next pass.
    pub(crate) fn turn_ended(
        &mut self,
        _turn_id: &str,
        read_log: impl FnOnce() -> Option<Vec<LogRecordV1>>,
    ) {
        self.guarded("turn end", |store, cfg| {
            let Some(records) = read_log() else {
                return Ok(());
            };
            Self::reconcile_with(store, cfg, &records)
        });
    }
}
