//! Awili overnight feedback pilot — the local store and its one case.
//!
//! What this crate is: a separate, opt-in, local SQLite store of allowlisted
//! observations about detached mac-shell jobs (did one conversation launch
//! one job and follow that same job to its exit), and the minimal receipts
//! made from them.
//!
//! What it is not: Interlock memory or recall, the conversation database,
//! `capture_outbox`, a service, a judge, or training data. It makes no
//! network call, reads no chat, runs no shell, and assigns no weight or
//! label. The engine worker writes to it only for turns that opened while
//! capture was switched on; the `awili-feedback` command reads, drains and
//! purges it.

mod cli;
mod evaluate;
mod store;

pub use cli::run as run_cli;
pub use evaluate::{
    walk, CaseResult, Decided, Facts, Mark, OpRow, RowKind, Walk, CASE_SINGLE_JOB_CHAIN,
    CASE_VERSION,
};
pub use store::{
    CaptureOutcome, ConsumerLock, DrainLimits, DrainReport, Error, Generation, JobOp, OpKind,
    OpenTurns, PurgeReport, Receipt, Status, Store, TurnObservation, DB_FILE, ELIGIBILITY_TTL_MS,
    LOCK_FILE, MAX_OPS_PER_TURN, PAYLOAD_TTL_MS, RECEIPT_KIND_TOOL_BEHAVIOR, RECORD_VERSION,
    STORE_SCHEMA_VERSION,
};

/// Milliseconds since the Unix epoch, now.
pub fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}
