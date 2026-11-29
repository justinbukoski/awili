//! The feedback store: one SQLite file in a folder the owner named.
//!
//! Four kinds of rows, each with its own lifetime:
//!
//! - `eligibility` — a turn whose open was committed to its journal while
//!   capture was on, and that has not been captured yet. Short-lived
//!   ([`ELIGIBILITY_TTL_MS`]). A turn is captured only by consuming its row,
//!   so a turn that was never eligible, or whose row was retired or purged,
//!   can never enter the store later.
//! - `ops` — the payload: allowlisted job-operation rows of captured turns.
//!   Lives until a receipt is made from it, at most [`PAYLOAD_TTL_MS`].
//! - `settled` — the jobs of a decided episode, so a late repeat status for
//!   one of them is dropped instead of opening a new episode. Kept at least
//!   the payload lifetime, and for as long as its conversation has payload.
//! - `receipts` — the minimal result of an episode. Kept until purged.
//!
//! What can be written is typed, not filtered: a row is a kind, integers,
//! bits, digests this store computes, and [`Mark`]s (a closed enum). No
//! caller-supplied text is stored anywhere. Conversations, turns and jobs
//! are stored only as digests salted with a random value this store minted,
//! never as the IDs themselves. Purging mints a new salt.
//!
//! Every change is one `BEGIN IMMEDIATE` transaction. The receipts of a
//! conversation and the deletion of the payload they were made from commit
//! together, and each receipt is keyed by a unique source ID, so a crashed
//! or repeated drain can never make a second receipt. Draining additionally
//! takes an exclusive advisory lock on `drain.lock` (released by the OS when
//! the process ends, however it ends), so there is one consumer at a time.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::Duration;

use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use sha2::{Digest, Sha256};

use crate::evaluate::{
    walk, CaseResult, Facts, Mark, OpRow, RowKind, CASE_SINGLE_JOB_CHAIN, CASE_VERSION,
    REASON_LATE_CONTRADICTION,
};

/// The store's own schema version (`meta.schema_version`).
pub const STORE_SCHEMA_VERSION: i64 = 1;
/// The version stamped on every payload row.
pub const RECORD_VERSION: i64 = 1;
/// The payload lifetime. An episode takes no row captured more than this
/// after its first row, and an undecided episode older than this is expired:
/// its receipt is committed, then its rows go.
pub const PAYLOAD_TTL_MS: i64 = 72 * 60 * 60 * 1000;
/// A turn's eligibility lasts this long after it opened.
pub const ELIGIBILITY_TTL_MS: i64 = 60 * 60 * 1000;
/// The database file inside the store folder.
pub const DB_FILE: &str = "feedback.sqlite3";
/// The single-consumer lock file inside the store folder.
pub const LOCK_FILE: &str = "drain.lock";
/// The kind of every receipt this slice writes. Later kinds (preferences,
/// outcomes) are new values here, not new columns.
pub const RECEIPT_KIND_TOOL_BEHAVIOR: &str = "tool_behavior";
/// At most this many operation rows are stored for one turn.
pub const MAX_OPS_PER_TURN: usize = 128;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("feedback store: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("feedback store: {0}")]
    Io(#[from] std::io::Error),
    #[error("feedback store: another drain is running")]
    Busy,
    #[error("feedback store: the folder must be an absolute path")]
    RelativePath,
    #[error("feedback store: this file was written by a newer version (schema {0})")]
    NewerSchema(i64),
    #[error("feedback store: the store file could not be made readable by its owner alone")]
    NotPrivate,
}

/// Which purge generation a store is in. Opaque: it can only be read from a
/// store and handed back to it. Every purge starts a new generation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Generation(String);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OpKind {
    Launch,
    Status,
}

/// One job operation of a closed turn, as handed to the store. The job ID is
/// digested on the way in; it is never stored.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JobOp {
    pub order: u32,
    pub kind: OpKind,
    pub job_id: Option<String>,
    pub running: Option<bool>,
    pub exit_code: Option<i64>,
    pub marks: Vec<Mark>,
}

/// Everything the store takes about one closed turn.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct TurnObservation {
    pub ops: Vec<JobOp>,
    /// Marks about the turn as a whole.
    pub turn_marks: Vec<Mark>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaptureOutcome {
    /// The turn's eligibility was consumed; this many rows were stored.
    Captured { rows: usize },
    /// The turn has no live eligibility (never marked, already captured,
    /// retired, or purged). Nothing was stored.
    NotEligible,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Receipt {
    pub id: i64,
    pub source_id: String,
    pub version: i64,
    pub kind: String,
    pub case_name: String,
    pub scope_ref: String,
    pub result: String,
    pub reason: String,
    pub facts: serde_json::Value,
    pub created_at_ms: i64,
}

impl Receipt {
    pub fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "id": self.id,
            "source_id": self.source_id,
            "version": self.version,
            "kind": self.kind,
            "case": self.case_name,
            "scope_ref": self.scope_ref,
            "result": self.result,
            "reason": self.reason,
            "facts": self.facts,
            "created_at_ms": self.created_at_ms,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DrainLimits {
    /// Conversations examined in one drain.
    pub max_scopes: usize,
    /// Rows read for one conversation in one drain.
    pub max_ops_per_scope: usize,
}

impl Default for DrainLimits {
    fn default() -> Self {
        Self {
            max_scopes: 256,
            max_ops_per_scope: 2048,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct DrainReport {
    pub scopes_examined: usize,
    pub receipts: Vec<Receipt>,
    /// Receipts of an earlier drain changed from observed to not observed,
    /// because a later status contradicted the chain.
    pub receipts_revised: usize,
    /// Conversations whose newest episode is incomplete and not yet expired.
    pub scopes_pending: usize,
    /// Late repeat statuses for an already settled job, dropped.
    pub late_rows_dropped: usize,
    pub eligibility_retired: usize,
    /// A limit was reached; run again for the rest.
    pub more: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Status {
    pub schema_version: i64,
    pub eligible_turns: u64,
    pub payload_rows: u64,
    pub payload_scopes: u64,
    /// Payload rows already older than [`PAYLOAD_TTL_MS`] (the next drain or
    /// expiry pass removes them).
    pub payload_rows_expired: u64,
    pub oldest_payload_age_ms: Option<i64>,
    pub settled_jobs: u64,
    pub receipts_observed: u64,
    pub receipts_not_observed: u64,
    pub receipts_expired: u64,
    pub purges: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct PurgeReport {
    pub eligible_turns: u64,
    pub payload_rows: u64,
    pub settled_jobs: u64,
    pub receipts: u64,
    /// The file was compacted afterwards (freed pages are zero-filled either
    /// way; compaction can be refused while another process has it open).
    pub compacted: bool,
}

/// The exclusive consumer lock. Held for as long as the value lives.
#[derive(Debug)]
pub struct ConsumerLock(#[allow(dead_code)] std::fs::File);

impl ConsumerLock {
    /// One attempt; [`Error::Busy`] when another process or handle holds it.
    pub fn try_acquire(dir: &Path) -> Result<Self, Error> {
        let file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(dir.join(LOCK_FILE))?;
        private_file(&dir.join(LOCK_FILE));
        match file.try_lock() {
            Ok(()) => Ok(Self(file)),
            Err(std::fs::TryLockError::WouldBlock) => Err(Error::Busy),
            Err(std::fs::TryLockError::Error(e)) => Err(Error::Io(e)),
        }
    }
}

pub struct Store {
    conn: Connection,
    dir: PathBuf,
    #[cfg(test)]
    pub(crate) fail_after_receipt: bool,
}

impl std::fmt::Debug for Store {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Store").finish_non_exhaustive()
    }
}

fn private_file(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    }
    #[cfg(not(unix))]
    let _ = path;
}

fn digest(salt: &str, parts: &[&str]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(salt.as_bytes());
    for part in parts {
        hasher.update([0u8]);
        hasher.update((part.len() as u64).to_le_bytes());
        hasher.update(part.as_bytes());
    }
    let bytes = hasher.finalize();
    bytes[..16].iter().map(|b| format!("{b:02x}")).collect()
}

fn new_salt() -> String {
    format!(
        "{}{}",
        uuid::Uuid::new_v4().simple(),
        uuid::Uuid::new_v4().simple()
    )
}

/// The stored form of a set of marks: their fixed names, sorted, joined.
fn marks_text(marks: &[Mark]) -> String {
    marks
        .iter()
        .map(|mark| mark.as_str())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect::<Vec<_>>()
        .join(",")
}

/// Marks read back from a row. Text that is not exactly a mark's name (the
/// file was edited, or written by something else) is [`Mark::Invalid`]: it
/// is never passed on.
fn marks_from_text(text: &str) -> Vec<Mark> {
    text.split(',')
        .filter(|name| !name.is_empty())
        .map(Mark::from_name)
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

/// The eligible, not yet captured turns of one conversation, for the
/// worker's reconciliation against its journal.
#[derive(Debug, Clone)]
pub struct OpenTurns {
    salt: String,
    conversation: String,
    turn_refs: HashSet<String>,
    truncated: bool,
}

impl OpenTurns {
    /// More turns are eligible than the limit let through. Which ones are
    /// missing is not known, so a caller that must keep capture order
    /// cannot rely on [`Self::contains`] saying no.
    pub fn is_truncated(&self) -> bool {
        self.truncated
    }
    pub fn is_empty(&self) -> bool {
        self.turn_refs.is_empty()
    }
    pub fn len(&self) -> usize {
        self.turn_refs.len()
    }
    pub fn contains(&self, turn_id: &str) -> bool {
        self.turn_refs
            .contains(&digest(&self.salt, &["turn", &self.conversation, turn_id]))
    }
}

impl Store {
    /// Open the store in `dir`, creating the folder (owner-only) and the
    /// file when absent.
    pub fn open(dir: &Path) -> Result<Self, Error> {
        if !dir.is_absolute() {
            return Err(Error::RelativePath);
        }
        if !dir.exists() {
            let mut builder = std::fs::DirBuilder::new();
            builder.recursive(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt;
                builder.mode(0o700);
            }
            builder.create(dir)?;
        }
        Self::open_at(dir)
    }

    /// Open the store in `dir` only if it is already there.
    pub fn open_existing(dir: &Path) -> Result<Option<Self>, Error> {
        if !dir.is_absolute() {
            return Err(Error::RelativePath);
        }
        if !dir.join(DB_FILE).is_file() {
            return Ok(None);
        }
        Self::open_at(dir).map(Some)
    }

    fn open_at(dir: &Path) -> Result<Self, Error> {
        let path = dir.join(DB_FILE);
        // The file is owner-only before SQLite writes a byte to it, and it
        // is used only if it really is: a store that cannot be made private
        // is not opened at all (capture is then simply off). Only this file
        // is ever changed; the folder the owner named is left as it is.
        #[cfg(unix)]
        {
            use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
            let file = std::fs::OpenOptions::new()
                .create(true)
                .truncate(false)
                .write(true)
                .mode(0o600)
                .open(&path)?;
            let private = std::fs::Permissions::from_mode(0o600);
            if file.metadata()?.permissions().mode() & 0o777 != 0o600 {
                file.set_permissions(private)?;
            }
            if file.metadata()?.permissions().mode() & 0o077 != 0 {
                return Err(Error::NotPrivate);
            }
        }
        let conn = Connection::open(&path)?;
        // Short: a capture that cannot get in gives up (its turn stays
        // eligible for the next reconciliation) rather than hold a worker.
        conn.busy_timeout(Duration::from_millis(250))?;
        conn.execute_batch(
            "PRAGMA journal_mode = DELETE;
             PRAGMA synchronous = FULL;
             PRAGMA secure_delete = ON;",
        )?;
        let mut store = Self {
            conn,
            dir: dir.to_path_buf(),
            #[cfg(test)]
            fail_after_receipt: false,
        };
        store.init()?;
        Ok(store)
    }

    fn init(&mut self) -> Result<(), Error> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute_batch(
            "CREATE TABLE IF NOT EXISTS meta(
                 key TEXT PRIMARY KEY, value TEXT NOT NULL) WITHOUT ROWID;
             CREATE TABLE IF NOT EXISTS eligibility(
                 turn_ref TEXT PRIMARY KEY,
                 scope_ref TEXT NOT NULL,
                 opened_at_ms INTEGER NOT NULL) WITHOUT ROWID;
             CREATE TABLE IF NOT EXISTS ops(
                 seq INTEGER PRIMARY KEY,
                 scope_ref TEXT NOT NULL,
                 turn_ref TEXT NOT NULL,
                 op_order INTEGER NOT NULL,
                 kind TEXT NOT NULL CHECK (kind IN ('launch','status','turn')),
                 job_ref TEXT,
                 running INTEGER CHECK (running IN (0,1)),
                 exit_code INTEGER,
                 marks TEXT NOT NULL DEFAULT '',
                 version INTEGER NOT NULL,
                 captured_at_ms INTEGER NOT NULL,
                 UNIQUE (turn_ref, op_order));
             CREATE INDEX IF NOT EXISTS ops_scope ON ops(scope_ref, seq);
             CREATE TABLE IF NOT EXISTS settled(
                 scope_ref TEXT NOT NULL,
                 job_ref TEXT NOT NULL,
                 exit_code INTEGER,
                 receipt_source_id TEXT,
                 settled_at_ms INTEGER NOT NULL,
                 PRIMARY KEY (scope_ref, job_ref)) WITHOUT ROWID;
             CREATE TABLE IF NOT EXISTS receipts(
                 id INTEGER PRIMARY KEY,
                 source_id TEXT NOT NULL UNIQUE,
                 version INTEGER NOT NULL,
                 kind TEXT NOT NULL,
                 case_name TEXT NOT NULL,
                 scope_ref TEXT NOT NULL,
                 result TEXT NOT NULL,
                 reason TEXT NOT NULL,
                 facts TEXT NOT NULL,
                 created_at_ms INTEGER NOT NULL);",
        )?;
        let version: Option<String> = tx
            .query_row(
                "SELECT value FROM meta WHERE key = 'schema_version'",
                [],
                |r| r.get(0),
            )
            .optional()?;
        match version.as_deref().map(str::parse::<i64>) {
            None => {
                tx.execute(
                    "INSERT INTO meta(key, value) VALUES ('schema_version', ?1)",
                    params![STORE_SCHEMA_VERSION.to_string()],
                )?;
                tx.execute(
                    "INSERT INTO meta(key, value) VALUES ('salt', ?1)",
                    params![new_salt()],
                )?;
            }
            Some(Ok(v)) if v <= STORE_SCHEMA_VERSION => {}
            Some(Ok(v)) => return Err(Error::NewerSchema(v)),
            Some(Err(_)) => return Err(Error::NewerSchema(-1)),
        }
        tx.commit()?;
        Ok(())
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    fn salt(conn: &Connection) -> Result<String, Error> {
        Ok(
            conn.query_row("SELECT value FROM meta WHERE key = 'salt'", [], |r| {
                r.get(0)
            })?,
        )
    }

    /// The store's current purge generation.
    pub fn generation(&self) -> Result<Generation, Error> {
        Ok(Generation(digest(
            &Self::salt(&self.conn)?,
            &["generation"],
        )))
    }

    /// Mark turn `turn_id` of `conversation` eligible — if the store is
    /// still in generation `expected`. The generation is compared inside the
    /// transaction that writes the row, so a purge that got in between the
    /// caller's snapshot and this call leaves the turn NOT eligible (`false`,
    /// nothing written): a turn that was already open when the owner purged
    /// never enters the new generation.
    ///
    /// This is the live path: the caller snapshots [`Self::generation`]
    /// before the turn starts and calls this only once the turn's open is
    /// durably in its journal.
    pub fn mark_turn_eligible_in(
        &mut self,
        conversation: &str,
        turn_id: &str,
        expected: &Generation,
        now_ms: i64,
    ) -> Result<bool, Error> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let salt = Self::salt(&tx)?;
        if digest(&salt, &["generation"]) != expected.0 {
            return Ok(false);
        }
        tx.execute(
            "INSERT OR IGNORE INTO eligibility(turn_ref, scope_ref, opened_at_ms)
             VALUES (?1, ?2, ?3)",
            params![
                digest(&salt, &["turn", conversation, turn_id]),
                digest(&salt, &["scope", conversation]),
                now_ms
            ],
        )?;
        tx.commit()?;
        Ok(true)
    }

    /// Mark turn `turn_id` of `conversation` eligible in whatever generation
    /// the store is in now (snapshot and mark in one transaction). For
    /// fixtures and tools that have no turn in flight; a running worker uses
    /// [`Self::mark_turn_eligible_in`].
    pub fn mark_turn_eligible(
        &mut self,
        conversation: &str,
        turn_id: &str,
        now_ms: i64,
    ) -> Result<(), Error> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let salt = Self::salt(&tx)?;
        tx.execute(
            "INSERT OR IGNORE INTO eligibility(turn_ref, scope_ref, opened_at_ms)
             VALUES (?1, ?2, ?3)",
            params![
                digest(&salt, &["turn", conversation, turn_id]),
                digest(&salt, &["scope", conversation]),
                now_ms
            ],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// The live eligibility rows of `conversation` (at most `limit`), after
    /// retiring the ones older than [`ELIGIBILITY_TTL_MS`].
    pub fn open_turns(
        &mut self,
        conversation: &str,
        now_ms: i64,
        limit: usize,
    ) -> Result<OpenTurns, Error> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let salt = Self::salt(&tx)?;
        let scope = digest(&salt, &["scope", conversation]);
        tx.execute(
            "DELETE FROM eligibility WHERE scope_ref = ?1 AND opened_at_ms < ?2",
            params![scope, now_ms - ELIGIBILITY_TTL_MS],
        )?;
        let turn_refs = {
            let mut stmt = tx.prepare(
                "SELECT turn_ref FROM eligibility WHERE scope_ref = ?1
                 ORDER BY opened_at_ms LIMIT ?2",
            )?;
            let rows = stmt.query_map(params![scope, limit as i64], |r| r.get::<_, String>(0))?;
            rows.collect::<Result<HashSet<_>, _>>()?
        };
        let total: i64 = tx.query_row(
            "SELECT COUNT(*) FROM eligibility WHERE scope_ref = ?1",
            params![scope],
            |r| r.get(0),
        )?;
        tx.commit()?;
        Ok(OpenTurns {
            salt,
            conversation: conversation.to_string(),
            truncated: total as usize > turn_refs.len(),
            turn_refs,
        })
    }

    /// Store what a closed turn's journal showed, consuming the turn's
    /// eligibility. Without a live eligibility row nothing is stored.
    pub fn capture_closed_turn(
        &mut self,
        conversation: &str,
        turn_id: &str,
        observation: &TurnObservation,
        now_ms: i64,
    ) -> Result<CaptureOutcome, Error> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let salt = Self::salt(&tx)?;
        let scope = digest(&salt, &["scope", conversation]);
        let turn = digest(&salt, &["turn", conversation, turn_id]);
        let consumed = tx.execute(
            "DELETE FROM eligibility WHERE turn_ref = ?1 AND opened_at_ms >= ?2",
            params![turn, now_ms - ELIGIBILITY_TTL_MS],
        )?;
        if consumed == 0 {
            // An expired row, if any, is retired here too.
            tx.execute("DELETE FROM eligibility WHERE turn_ref = ?1", params![turn])?;
            tx.commit()?;
            return Ok(CaptureOutcome::NotEligible);
        }
        let mut turn_marks = observation.turn_marks.clone();
        if observation.ops.len() > MAX_OPS_PER_TURN {
            turn_marks.push(Mark::Truncated);
        }
        let mut rows = 0usize;
        {
            let mut insert = tx.prepare(
                "INSERT INTO ops(scope_ref, turn_ref, op_order, kind, job_ref, running,
                                 exit_code, marks, version, captured_at_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
            )?;
            // A mark about the turn as a whole (a dispatch that never
            // reported back, a journal that does not add up) is a mark on
            // every operation of that turn: no chain may complete through a
            // turn in which something unknown happened.
            for op in observation.ops.iter().take(MAX_OPS_PER_TURN) {
                let marks: Vec<Mark> = op.marks.iter().chain(&turn_marks).copied().collect();
                insert.execute(params![
                    scope,
                    turn,
                    i64::from(op.order),
                    match op.kind {
                        OpKind::Launch => "launch",
                        OpKind::Status => "status",
                    },
                    op.job_id
                        .as_deref()
                        .map(|id| digest(&salt, &["job", conversation, id])),
                    op.running,
                    op.exit_code,
                    marks_text(&marks),
                    RECORD_VERSION,
                    now_ms
                ])?;
                rows += 1;
            }
            // With no operation to carry them, the marks get a row of their
            // own.
            if rows == 0 && !turn_marks.is_empty() {
                insert.execute(params![
                    scope,
                    turn,
                    -1i64,
                    "turn",
                    None::<String>,
                    None::<bool>,
                    None::<i64>,
                    marks_text(&turn_marks),
                    RECORD_VERSION,
                    now_ms
                ])?;
                rows += 1;
            }
        }
        tx.commit()?;
        Ok(CaptureOutcome::Captured { rows })
    }

    /// Make receipts from decided episodes and expire old payload. One
    /// consumer at a time: [`Error::Busy`] when another drain holds the lock.
    pub fn drain(&mut self, now_ms: i64, limits: DrainLimits) -> Result<DrainReport, Error> {
        self.consume(now_ms, limits, false)
    }

    /// [`Self::drain`], limited to the conversations that hold a payload row
    /// older than [`PAYLOAD_TTL_MS`]. Each of those is processed in full,
    /// exactly as a drain would (what an episode is decided as never depends
    /// on which of the two ran).
    pub fn expire(&mut self, now_ms: i64, limits: DrainLimits) -> Result<DrainReport, Error> {
        self.consume(now_ms, limits, true)
    }

    fn consume(
        &mut self,
        now_ms: i64,
        limits: DrainLimits,
        only_expired: bool,
    ) -> Result<DrainReport, Error> {
        let _lock = ConsumerLock::try_acquire(&self.dir)?;
        let mut report = DrainReport::default();
        let payload_cutoff = now_ms - PAYLOAD_TTL_MS;

        // Housekeeping, then this pass's bounded list of conversations,
        // continuing after the one the last pass stopped at.
        let scopes: Vec<String> = {
            let tx = self
                .conn
                .transaction_with_behavior(TransactionBehavior::Immediate)?;
            report.eligibility_retired = tx.execute(
                "DELETE FROM eligibility WHERE opened_at_ms < ?1",
                params![now_ms - ELIGIBILITY_TTL_MS],
            )?;
            let cursor: String = tx
                .query_row(
                    "SELECT value FROM meta WHERE key = 'drain_cursor'",
                    [],
                    |r| r.get(0),
                )
                .optional()?
                .unwrap_or_default();
            // Every row qualifies for a drain; only rows past the lifetime
            // for an expiry pass.
            let newest_wanted = if only_expired {
                payload_cutoff
            } else {
                i64::MAX
            };
            let wanted = limits.max_scopes.saturating_add(1) as i64;
            let mut scopes: Vec<String> = Vec::new();
            for sql in [
                "SELECT DISTINCT scope_ref FROM ops
                 WHERE scope_ref > ?1 AND captured_at_ms < ?3 ORDER BY scope_ref LIMIT ?2",
                "SELECT DISTINCT scope_ref FROM ops
                 WHERE scope_ref <= ?1 AND captured_at_ms < ?3 ORDER BY scope_ref LIMIT ?2",
            ] {
                let mut stmt = tx.prepare(sql)?;
                let left = wanted - scopes.len() as i64;
                let rows = stmt.query_map(params![cursor, left, newest_wanted], |r| {
                    r.get::<_, String>(0)
                })?;
                for row in rows {
                    scopes.push(row?);
                }
            }
            if scopes.len() > limits.max_scopes {
                scopes.truncate(limits.max_scopes);
                report.more = true;
            }
            if let Some(last) = scopes.last() {
                tx.execute(
                    "INSERT INTO meta(key, value) VALUES ('drain_cursor', ?1)
                     ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                    params![last],
                )?;
            }
            tx.commit()?;
            scopes
        };

        for scope in scopes {
            report.scopes_examined += 1;
            self.consume_scope(&scope, now_ms, limits, &mut report)?;
        }

        // A settled job is forgotten once it is older than the payload
        // lifetime AND its conversation holds no payload any more: while a
        // row remains (a late repeat status not yet dropped, in a
        // conversation this pass did not reach), the marker that makes it
        // late must stay.
        self.conn.execute(
            "DELETE FROM settled WHERE settled_at_ms < ?1
             AND NOT EXISTS (SELECT 1 FROM ops WHERE ops.scope_ref = settled.scope_ref)",
            params![payload_cutoff],
        )?;
        Ok(report)
    }

    fn consume_scope(
        &mut self,
        scope: &str,
        now_ms: i64,
        limits: DrainLimits,
        report: &mut DrainReport,
    ) -> Result<(), Error> {
        #[cfg(test)]
        let fail_after_receipt = self.fail_after_receipt;
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut rows: Vec<OpRow> = {
            let mut stmt = tx.prepare(
                "SELECT seq, turn_ref, op_order, kind, job_ref, running, exit_code, marks,
                        captured_at_ms
                 FROM ops WHERE scope_ref = ?1 ORDER BY seq LIMIT ?2",
            )?;
            let mapped = stmt.query_map(
                params![scope, limits.max_ops_per_scope.saturating_add(1) as i64],
                |r| {
                    let kind: String = r.get(3)?;
                    let marks: String = r.get(7)?;
                    Ok(OpRow {
                        seq: r.get(0)?,
                        turn_ref: r.get(1)?,
                        op_order: r.get(2)?,
                        kind: match kind.as_str() {
                            "launch" => RowKind::Launch,
                            "status" => RowKind::Status,
                            _ => RowKind::Turn,
                        },
                        job_ref: r.get(4)?,
                        running: r.get(5)?,
                        exit_code: r.get(6)?,
                        marks: marks_from_text(&marks),
                        captured_at_ms: r.get(8)?,
                    })
                },
            )?;
            mapped.collect::<Result<_, _>>()?
        };
        let truncated = rows.len() > limits.max_ops_per_scope;
        rows.truncate(limits.max_ops_per_scope);
        let mut settled: HashMap<String, Option<i64>> = HashMap::new();
        // The receipt of each job whose chain was observed complete.
        let mut observed_receipt: HashMap<String, String> = HashMap::new();
        {
            let mut stmt = tx.prepare(
                "SELECT job_ref, exit_code, receipt_source_id FROM settled WHERE scope_ref = ?1",
            )?;
            let mut found = stmt.query(params![scope])?;
            while let Some(r) = found.next()? {
                let job: String = r.get(0)?;
                let exit: Option<i64> = r.get(1)?;
                if let (Some(_), Some(source)) = (exit, r.get::<_, Option<String>>(2)?) {
                    observed_receipt.insert(job.clone(), source);
                }
                settled.insert(job, exit);
            }
        }

        let walked = walk(&rows, &settled, now_ms, PAYLOAD_TTL_MS, truncated);
        report.more |= truncated;

        // The receipts first, then the payload they were made from — one
        // commit.
        let mut written: Vec<Receipt> = Vec::new();
        let mut insert = |source_id: String,
                          result: CaseResult,
                          reason: &'static str,
                          facts: &Facts|
         -> Result<(), Error> {
            let facts_json = facts.to_json();
            tx.execute(
                "INSERT OR IGNORE INTO receipts(source_id, version, kind, case_name, scope_ref,
                                                result, reason, facts, created_at_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                params![
                    source_id,
                    CASE_VERSION,
                    RECEIPT_KIND_TOOL_BEHAVIOR,
                    CASE_SINGLE_JOB_CHAIN,
                    scope,
                    result.as_str(),
                    reason,
                    facts_json.to_string(),
                    now_ms
                ],
            )?;
            if tx.changes() == 1 {
                written.push(Receipt {
                    id: tx.last_insert_rowid(),
                    source_id,
                    version: CASE_VERSION,
                    kind: RECEIPT_KIND_TOOL_BEHAVIOR.into(),
                    case_name: CASE_SINGLE_JOB_CHAIN.into(),
                    scope_ref: scope.to_string(),
                    result: result.as_str().into(),
                    reason: reason.into(),
                    facts: facts_json,
                    created_at_ms: now_ms,
                });
            }
            Ok(())
        };
        for decided in &walked.decided {
            let source_id = format!(
                "{CASE_SINGLE_JOB_CHAIN}/v{CASE_VERSION}:{scope}:{}:{}",
                decided.first_turn_ref, decided.first_op_order
            );
            if let (CaseResult::Observed, Some(job)) = (decided.result, &decided.facts.job_ref) {
                observed_receipt.insert(job.clone(), source_id.clone());
            }
            insert(source_id, decided.result, decided.reason, &decided.facts)?;
        }
        #[cfg(test)]
        if fail_after_receipt && !written.is_empty() {
            // Dropping the transaction rolls the receipts back with it.
            return Err(Error::Io(std::io::Error::other(
                "injected crash after receipt",
            )));
        }
        for seq in &walked.delete {
            tx.execute("DELETE FROM ops WHERE seq = ?1", params![seq])?;
        }
        for (job, exit) in &walked.settle {
            tx.execute(
                "INSERT INTO settled(scope_ref, job_ref, exit_code, receipt_source_id,
                                     settled_at_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5)
                 ON CONFLICT(scope_ref, job_ref) DO UPDATE
                 SET exit_code = excluded.exit_code,
                     receipt_source_id = excluded.receipt_source_id,
                     settled_at_ms = excluded.settled_at_ms",
                params![
                    scope,
                    job,
                    exit,
                    exit.and(observed_receipt.get(job)),
                    now_ms
                ],
            )?;
        }
        // A later status contradicted a chain already recorded as observed
        // (it ran again, or exited with another code): that receipt no
        // longer stands. It is revised in place — one receipt per episode,
        // the same final result whether the contradiction was drained with
        // the chain or after it — and the job has nothing left to
        // contradict.
        for job in &walked.late_contradictions {
            let Some(source_id) = observed_receipt.get(job) else {
                continue;
            };
            let revised = tx.execute(
                "UPDATE receipts SET result = ?1, reason = ?2
                 WHERE source_id = ?3 AND result = ?4",
                params![
                    CaseResult::NotObserved.as_str(),
                    REASON_LATE_CONTRADICTION,
                    source_id,
                    CaseResult::Observed.as_str()
                ],
            )?;
            tx.execute(
                "UPDATE settled SET exit_code = NULL, receipt_source_id = NULL
                 WHERE scope_ref = ?1 AND job_ref = ?2",
                params![scope, job],
            )?;
            if revised == 1 {
                match written.iter_mut().find(|r| &r.source_id == source_id) {
                    Some(receipt) => {
                        receipt.result = CaseResult::NotObserved.as_str().into();
                        receipt.reason = REASON_LATE_CONTRADICTION.into();
                    }
                    None => report.receipts_revised += 1,
                }
            }
        }
        tx.commit()?;
        report.receipts.extend(written);
        report.late_rows_dropped += walked.late_rows_dropped;
        if walked.pending {
            report.scopes_pending += 1;
        }
        Ok(())
    }

    /// Every receipt, oldest first.
    pub fn receipts(&self) -> Result<Vec<Receipt>, Error> {
        let mut stmt = self.conn.prepare(
            "SELECT id, source_id, version, kind, case_name, scope_ref, result, reason, facts,
                    created_at_ms
             FROM receipts ORDER BY id",
        )?;
        let rows = stmt.query_map([], |r| {
            let facts: String = r.get(8)?;
            Ok(Receipt {
                id: r.get(0)?,
                source_id: r.get(1)?,
                version: r.get(2)?,
                kind: r.get(3)?,
                case_name: r.get(4)?,
                scope_ref: r.get(5)?,
                result: r.get(6)?,
                reason: r.get(7)?,
                facts: serde_json::from_str(&facts).unwrap_or(serde_json::Value::Null),
                created_at_ms: r.get(9)?,
            })
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// Counts only.
    pub fn status(&self, now_ms: i64) -> Result<Status, Error> {
        let count = |sql: &str| -> Result<u64, Error> {
            Ok(self.conn.query_row(sql, [], |r| r.get::<_, i64>(0))? as u64)
        };
        let receipts = |result: &str| -> Result<u64, Error> {
            Ok(self.conn.query_row(
                "SELECT COUNT(*) FROM receipts WHERE result = ?1",
                params![result],
                |r| r.get::<_, i64>(0),
            )? as u64)
        };
        let meta = |key: &str| -> Result<i64, Error> {
            let value: Option<String> = self
                .conn
                .query_row("SELECT value FROM meta WHERE key = ?1", params![key], |r| {
                    r.get(0)
                })
                .optional()?;
            Ok(value.and_then(|v| v.parse().ok()).unwrap_or(0))
        };
        let oldest: Option<i64> =
            self.conn
                .query_row("SELECT MIN(captured_at_ms) FROM ops", [], |r| r.get(0))?;
        Ok(Status {
            schema_version: meta("schema_version")?,
            eligible_turns: count("SELECT COUNT(*) FROM eligibility")?,
            payload_rows: count("SELECT COUNT(*) FROM ops")?,
            payload_scopes: count("SELECT COUNT(DISTINCT scope_ref) FROM ops")?,
            payload_rows_expired: self.conn.query_row(
                "SELECT COUNT(*) FROM ops WHERE captured_at_ms < ?1",
                params![now_ms - PAYLOAD_TTL_MS],
                |r| r.get::<_, i64>(0),
            )? as u64,
            oldest_payload_age_ms: oldest.map(|at| now_ms - at),
            settled_jobs: count("SELECT COUNT(*) FROM settled")?,
            receipts_observed: receipts(CaseResult::Observed.as_str())?,
            receipts_not_observed: receipts(CaseResult::NotObserved.as_str())?,
            receipts_expired: receipts(CaseResult::Expired.as_str())?,
            purges: meta("purges")? as u64,
        })
    }

    /// Erase the feedback copy: every eligibility row, payload row, settled
    /// job and receipt, and the salt the identifiers were made with. Only
    /// this store is touched: the conversations and their journals stay as
    /// they are, under their own retention. Because a turn is captured only
    /// by consuming its eligibility row, nothing that was eligible before
    /// the purge can be captured after it.
    pub fn purge(&mut self) -> Result<PurgeReport, Error> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let count = |sql: &str| -> Result<u64, Error> {
            Ok(tx.query_row(sql, [], |r| r.get::<_, i64>(0))? as u64)
        };
        let mut report = PurgeReport {
            eligible_turns: count("SELECT COUNT(*) FROM eligibility")?,
            payload_rows: count("SELECT COUNT(*) FROM ops")?,
            settled_jobs: count("SELECT COUNT(*) FROM settled")?,
            receipts: count("SELECT COUNT(*) FROM receipts")?,
            compacted: false,
        };
        tx.execute_batch(
            "DELETE FROM eligibility;
             DELETE FROM ops;
             DELETE FROM settled;
             DELETE FROM receipts;
             DELETE FROM meta WHERE key = 'drain_cursor';
             INSERT INTO meta(key, value) VALUES ('purges', '1')
                 ON CONFLICT(key) DO UPDATE SET value = CAST(value AS INTEGER) + 1;",
        )?;
        tx.execute(
            "UPDATE meta SET value = ?1 WHERE key = 'salt'",
            params![new_salt()],
        )?;
        tx.commit()?;
        report.compacted = self.conn.execute_batch("VACUUM;").is_ok();
        Ok(report)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CONV: &str = "conversation-one";
    const JOB: &str = "j1795920760_5da41e";
    const JOB_B: &str = "j1795920999_abcdef";
    const T0: i64 = 1_800_000_000_000;

    fn op(
        order: u32,
        kind: OpKind,
        job: Option<&str>,
        running: Option<bool>,
        exit: Option<i64>,
    ) -> JobOp {
        JobOp {
            order,
            kind,
            job_id: job.map(str::to_string),
            running,
            exit_code: exit,
            marks: Vec::new(),
        }
    }
    fn launch(order: u32, job: &str) -> JobOp {
        op(order, OpKind::Launch, Some(job), None, None)
    }
    fn running(order: u32, job: &str) -> JobOp {
        op(order, OpKind::Status, Some(job), Some(true), None)
    }
    fn exited(order: u32, job: &str, code: i64) -> JobOp {
        op(order, OpKind::Status, Some(job), Some(false), Some(code))
    }
    fn obs(ops: Vec<JobOp>) -> TurnObservation {
        TurnObservation {
            ops,
            turn_marks: Vec::new(),
        }
    }
    fn capture(
        store: &mut Store,
        conv: &str,
        turn: &str,
        o: &TurnObservation,
        at: i64,
    ) -> CaptureOutcome {
        store.mark_turn_eligible(conv, turn, at).unwrap();
        store.capture_closed_turn(conv, turn, o, at).unwrap()
    }
    fn fresh() -> (tempfile::TempDir, Store) {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("feedback")).unwrap();
        (dir, store)
    }
    fn drain(store: &mut Store, at: i64) -> DrainReport {
        store.drain(at, DrainLimits::default()).unwrap()
    }
    /// What a receipt says, without the identifiers a store's salt decides.
    fn substance(receipts: &[Receipt]) -> Vec<(String, String, serde_json::Value)> {
        receipts
            .iter()
            .map(|r| {
                let mut facts = r.facts.clone();
                facts["job_ref"] = serde_json::json!(facts["job_ref"].is_string());
                (r.result.clone(), r.reason.clone(), facts)
            })
            .collect()
    }
    fn results(receipts: &[Receipt]) -> Vec<(&str, &str)> {
        receipts
            .iter()
            .map(|r| (r.result.as_str(), r.reason.as_str()))
            .collect()
    }

    #[test]
    fn a_turn_is_captured_once_and_only_while_eligible() {
        let (_dir, mut store) = fresh();
        let o = obs(vec![launch(0, JOB), running(1, JOB)]);
        // Never marked: nothing enters.
        assert_eq!(
            store.capture_closed_turn(CONV, "turn-0", &o, T0).unwrap(),
            CaptureOutcome::NotEligible
        );
        assert_eq!(store.status(T0).unwrap().payload_rows, 0);

        store.mark_turn_eligible(CONV, "turn-0", T0).unwrap();
        store.mark_turn_eligible(CONV, "turn-0", T0).unwrap();
        assert_eq!(store.status(T0).unwrap().eligible_turns, 1);
        // Another conversation's turn of the same name is another turn.
        assert_eq!(
            store
                .capture_closed_turn("conversation-two", "turn-0", &o, T0)
                .unwrap(),
            CaptureOutcome::NotEligible
        );
        assert_eq!(
            store
                .capture_closed_turn(CONV, "turn-0", &o, T0 + 5)
                .unwrap(),
            CaptureOutcome::Captured { rows: 2 }
        );
        // A retry of the same capture stores nothing more.
        assert_eq!(
            store
                .capture_closed_turn(CONV, "turn-0", &o, T0 + 6)
                .unwrap(),
            CaptureOutcome::NotEligible
        );
        let status = store.status(T0 + 6).unwrap();
        assert_eq!((status.payload_rows, status.eligible_turns), (2, 0));
    }

    #[test]
    fn a_purge_between_the_snapshot_and_the_mark_leaves_the_turn_ineligible() {
        let (_dir, mut store) = fresh();
        let before = store.generation().unwrap();
        assert_eq!(before, store.generation().unwrap(), "stable until a purge");
        // Marked in the generation it was snapshotted in.
        assert!(store
            .mark_turn_eligible_in(CONV, "turn-0", &before, T0)
            .unwrap());
        assert_eq!(store.status(T0).unwrap().eligible_turns, 1);

        // Snapshot, then the owner purges, then the turn's open commits.
        let snapshot = store.generation().unwrap();
        store.purge().unwrap();
        assert_ne!(snapshot, store.generation().unwrap());
        assert!(!store
            .mark_turn_eligible_in(CONV, "turn-1", &snapshot, T0 + 1)
            .unwrap());
        assert_eq!(store.status(T0 + 1).unwrap().eligible_turns, 0);
        assert_eq!(
            store
                .capture_closed_turn(CONV, "turn-1", &obs(vec![launch(0, JOB)]), T0 + 2)
                .unwrap(),
            CaptureOutcome::NotEligible
        );
        assert_eq!(store.status(T0 + 2).unwrap().payload_rows, 0);
        // A turn that starts after the purge snapshots the new generation.
        let after = store.generation().unwrap();
        assert!(store
            .mark_turn_eligible_in(CONV, "turn-2", &after, T0 + 3)
            .unwrap());
        // A generation of another store means nothing here.
        let (_other_dir, other) = fresh();
        assert!(!store
            .mark_turn_eligible_in(CONV, "turn-3", &other.generation().unwrap(), T0 + 4)
            .unwrap());
        assert_eq!(store.status(T0 + 4).unwrap().eligible_turns, 1);
    }

    #[test]
    fn the_open_turn_list_says_when_it_is_cut_short() {
        let (_dir, mut store) = fresh();
        for i in 0..3 {
            store
                .mark_turn_eligible(CONV, &format!("turn-{i}"), T0 + i)
                .unwrap();
        }
        let all = store.open_turns(CONV, T0 + 5, 3).unwrap();
        assert!(!all.is_truncated() && all.len() == 3);
        let some = store.open_turns(CONV, T0 + 5, 2).unwrap();
        assert!(some.is_truncated() && some.len() == 2);
    }

    #[cfg(unix)]
    #[test]
    fn a_store_file_left_readable_by_others_is_made_private_before_use() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("shared");
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(0o755)).unwrap();
        let db = folder.join(DB_FILE);
        std::fs::write(&db, b"").unwrap();
        std::fs::set_permissions(&db, std::fs::Permissions::from_mode(0o644)).unwrap();
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        let mut store = Store::open(&folder).unwrap();
        capture(&mut store, CONV, "turn-0", &obs(vec![launch(0, JOB)]), T0);
        assert_eq!(mode(&db), 0o600, "the store file is owner-only");
        assert_eq!(mode(&folder), 0o755, "the owner's folder is left as it was");
    }

    #[test]
    fn eligibility_is_short_lived() {
        let (_dir, mut store) = fresh();
        store.mark_turn_eligible(CONV, "turn-0", T0).unwrap();
        store
            .mark_turn_eligible(CONV, "turn-1", T0 + ELIGIBILITY_TTL_MS)
            .unwrap();
        let late = T0 + ELIGIBILITY_TTL_MS + 1;
        let open = store.open_turns(CONV, late, 64).unwrap();
        assert!(!open.contains("turn-0") && open.contains("turn-1"));
        assert_eq!(open.len(), 1);
        assert!(store
            .open_turns("conversation-two", late, 64)
            .unwrap()
            .is_empty());

        store.mark_turn_eligible(CONV, "turn-2", T0).unwrap();
        assert_eq!(
            store
                .capture_closed_turn(CONV, "turn-2", &obs(vec![launch(0, JOB)]), late)
                .unwrap(),
            CaptureOutcome::NotEligible
        );
        assert_eq!(store.status(late).unwrap().payload_rows, 0);
        // Exactly at the limit a turn is still eligible.
        store.mark_turn_eligible(CONV, "turn-3", T0).unwrap();
        assert_eq!(
            store
                .capture_closed_turn(
                    CONV,
                    "turn-3",
                    &obs(vec![launch(0, JOB)]),
                    T0 + ELIGIBILITY_TTL_MS
                )
                .unwrap(),
            CaptureOutcome::Captured { rows: 1 }
        );
    }

    #[test]
    fn the_store_holds_digests_and_typed_fields_only() {
        let (dir, mut store) = fresh();
        let mut marked = running(1, JOB);
        // The only way text reaches a mark is by name; a name that is not a
        // mark's is the fixed invalid mark.
        marked.marks = vec![
            Mark::ResponseIdMismatch,
            Mark::from_name("client_secret_canary"),
            Mark::from_name("rm -rf /Users/someone/secret && echo PROMPT"),
        ];
        let o = TurnObservation {
            ops: vec![launch(0, JOB), marked],
            turn_marks: vec![Mark::UnfinalizedDispatch],
        };
        capture(
            &mut store,
            "conv /Users/someone/private",
            "turn-awili-3",
            &o,
            T0,
        );
        let marks: Vec<String> = {
            let mut stmt = store
                .conn
                .prepare("SELECT marks FROM ops ORDER BY seq")
                .unwrap();
            let rows = stmt.query_map([], |r| r.get(0)).unwrap();
            rows.collect::<Result<_, _>>().unwrap()
        };
        assert_eq!(
            marks,
            vec![
                "unfinalized_dispatch",
                "invalid_mark,response_id_mismatch,unfinalized_dispatch"
            ]
        );
        let report = drain(&mut store, T0);
        assert_eq!(
            results(&report.receipts),
            vec![("not_observed", "unresolved_marks")]
        );
        assert_eq!(
            report.receipts[0].facts["marks"],
            serde_json::json!(["unfinalized_dispatch"])
        );
        drop(store);
        let bytes = std::fs::read(dir.path().join("feedback").join(DB_FILE)).unwrap();
        let text = String::from_utf8_lossy(&bytes);
        for secret in [
            JOB,
            "someone",
            "PROMPT",
            "turn-awili-3",
            "rm -rf",
            "canary",
            "client_secret",
        ] {
            assert!(
                !text.contains(secret),
                "{secret} must not be in the store file"
            );
        }
    }

    #[test]
    fn text_planted_in_a_row_never_reaches_a_receipt() {
        let (_dir, mut store) = fresh();
        capture(
            &mut store,
            CONV,
            "turn-0",
            &obs(vec![launch(0, JOB), running(1, JOB), exited(2, JOB, 7)]),
            T0,
        );
        // Someone (not this crate) writes lowercase text where marks go.
        store
            .conn
            .execute(
                "UPDATE ops SET marks = 'client_secret_canary,not_ok' WHERE op_order = 1",
                [],
            )
            .unwrap();
        let report = drain(&mut store, T0 + 1);
        assert_eq!(
            results(&report.receipts),
            vec![("not_observed", "unresolved_marks")]
        );
        assert_eq!(
            report.receipts[0].facts["marks"],
            serde_json::json!(["not_ok", "invalid_mark"])
        );
        let stored = store.receipts().unwrap();
        assert!(!stored[0].to_json().to_string().contains("canary"));
    }

    #[test]
    fn a_chain_across_turns_makes_exactly_one_receipt_however_often_it_is_drained() {
        let (dir, mut store) = fresh();
        capture(
            &mut store,
            CONV,
            "turn-0",
            &obs(vec![launch(0, JOB), running(1, JOB)]),
            T0,
        );
        let pending = drain(&mut store, T0 + 1);
        assert!(pending.receipts.is_empty());
        assert_eq!(pending.scopes_pending, 1);

        // A different process picks the conversation up later.
        drop(store);
        let mut store = Store::open(&dir.path().join("feedback")).unwrap();
        capture(
            &mut store,
            CONV,
            "turn-1",
            &obs(vec![exited(0, JOB, 7)]),
            T0 + 60_000,
        );

        // A drain that dies after writing its receipt leaves nothing behind.
        store.fail_after_receipt = true;
        assert!(store.drain(T0 + 60_001, DrainLimits::default()).is_err());
        assert!(store.receipts().unwrap().is_empty());
        assert_eq!(store.status(T0 + 60_001).unwrap().payload_rows, 3);
        store.fail_after_receipt = false;

        let done = drain(&mut store, T0 + 60_002);
        assert_eq!(done.receipts.len(), 1);
        let receipt = &done.receipts[0];
        assert_eq!(receipt.kind, RECEIPT_KIND_TOOL_BEHAVIOR);
        assert_eq!(receipt.case_name, CASE_SINGLE_JOB_CHAIN);
        assert_eq!(
            results(&done.receipts),
            vec![("observed", "launch_running_exit")]
        );
        assert_eq!(receipt.facts["exit_code"], 7);
        assert_eq!(receipt.facts["launches"], 1);
        assert_eq!(receipt.facts["running_seen"], true);
        assert_eq!(receipt.facts["turns"], 2);
        assert_eq!(store.receipts().unwrap(), done.receipts);

        // The payload went with the receipt; a retry finds nothing to do.
        assert_eq!(store.status(T0 + 60_003).unwrap().payload_rows, 0);
        for _ in 0..3 {
            assert!(drain(&mut store, T0 + 60_004).receipts.is_empty());
        }
        // A late repeat of the terminal status is dropped, not a new case.
        capture(
            &mut store,
            CONV,
            "turn-2",
            &obs(vec![exited(0, JOB, 7)]),
            T0 + 70_000,
        );
        let late = drain(&mut store, T0 + 70_001);
        assert_eq!((late.receipts.len(), late.late_rows_dropped), (0, 1));
        assert_eq!(store.receipts().unwrap().len(), 1);

        // A late status that contradicts the receipt is reported, once.
        capture(
            &mut store,
            CONV,
            "turn-3",
            &obs(vec![exited(0, JOB, 0), running(1, JOB)]),
            T0 + 80_000,
        );
        // A late status that contradicts the receipt revises it: the chain
        // no longer stands as observed. Still one receipt.
        let contradicted = drain(&mut store, T0 + 80_001);
        assert_eq!(
            (contradicted.receipts.len(), contradicted.receipts_revised),
            (0, 1)
        );
        assert_eq!(
            results(&store.receipts().unwrap()),
            vec![("not_observed", "late_contradiction")]
        );
        capture(
            &mut store,
            CONV,
            "turn-4",
            &obs(vec![exited(0, JOB, 3)]),
            T0 + 90_000,
        );
        let after = drain(&mut store, T0 + 90_001);
        assert_eq!((after.receipts.len(), after.receipts_revised), (0, 0));
        assert_eq!(store.receipts().unwrap().len(), 1);
        assert_eq!(store.status(T0 + 90_001).unwrap().receipts_observed, 0);
    }

    #[test]
    fn contradictory_exits_cannot_stand_as_observed_together_or_apart() {
        let run = |drain_between: bool| {
            let (_dir, mut store) = fresh();
            capture(
                &mut store,
                CONV,
                "turn-0",
                &obs(vec![launch(0, JOB), running(1, JOB), exited(2, JOB, 0)]),
                T0,
            );
            if drain_between {
                assert_eq!(
                    results(&drain(&mut store, T0 + 1).receipts),
                    vec![("observed", "launch_running_exit")]
                );
            }
            capture(
                &mut store,
                CONV,
                "turn-1",
                &obs(vec![exited(0, JOB, 7)]),
                T0 + 2,
            );
            let last = drain(&mut store, T0 + 3);
            if !drain_between {
                // Decided and contradicted in one pass: reported as it ends.
                assert_eq!(
                    results(&last.receipts),
                    vec![("not_observed", "late_contradiction")]
                );
            }
            assert!(drain(&mut store, T0 + 4).receipts.is_empty());
            substance(&store.receipts().unwrap())
        };
        let together = run(false);
        assert_eq!(together.len(), 1);
        assert_eq!(
            (together[0].0.as_str(), together[0].1.as_str()),
            ("not_observed", "late_contradiction")
        );
        assert_eq!(together, run(true));
    }

    #[test]
    fn a_turn_in_which_something_unknown_happened_completes_no_chain() {
        let (_dir, mut store) = fresh();
        // The whole chain sits in one turn, and so does a dispatch that
        // never reported back (it may have been a second launch).
        let o = TurnObservation {
            ops: vec![launch(0, JOB), running(1, JOB), exited(2, JOB, 7)],
            turn_marks: vec![Mark::UnfinalizedDispatch],
        };
        capture(&mut store, CONV, "turn-0", &o, T0);
        let report = drain(&mut store, T0 + 1);
        assert_eq!(
            results(&report.receipts),
            vec![("not_observed", "unresolved_marks")]
        );
        // The same when the marked turn only holds the exit.
        capture(
            &mut store,
            "conversation-two",
            "turn-0",
            &obs(vec![launch(0, JOB), running(1, JOB)]),
            T0,
        );
        let o = TurnObservation {
            ops: vec![exited(0, JOB, 7)],
            turn_marks: vec![Mark::JournalInconsistent],
        };
        capture(&mut store, "conversation-two", "turn-1", &o, T0 + 1);
        let report = drain(&mut store, T0 + 2);
        assert_eq!(
            results(&report.receipts),
            vec![("not_observed", "unresolved_marks")]
        );
        // A marked turn with no job operation still leaves its mark.
        let o = TurnObservation {
            ops: vec![],
            turn_marks: vec![Mark::UnfinalizedDispatch],
        };
        assert_eq!(
            capture(&mut store, "conversation-three", "turn-0", &o, T0),
            CaptureOutcome::Captured { rows: 1 }
        );
        assert_eq!(store.status(T0 + 3).unwrap().receipts_observed, 0);
    }

    /// Two independent jobs, each followed to its exit, one after the other.
    fn two_jobs(store: &mut Store, drain_between: bool) -> Vec<Receipt> {
        let mut receipts = Vec::new();
        capture(
            store,
            CONV,
            "turn-0",
            &obs(vec![launch(0, JOB), running(1, JOB)]),
            T0,
        );
        if drain_between {
            receipts.extend(drain(store, T0 + 1).receipts);
        }
        capture(
            store,
            CONV,
            "turn-1",
            &obs(vec![exited(0, JOB, 7)]),
            T0 + 10,
        );
        if drain_between {
            receipts.extend(drain(store, T0 + 11).receipts);
        }
        capture(
            store,
            CONV,
            "turn-2",
            &obs(vec![
                launch(0, JOB_B),
                running(1, JOB_B),
                exited(2, JOB, 7),
                exited(3, JOB_B, 0),
            ]),
            T0 + 20,
        );
        receipts.extend(drain(store, T0 + 21).receipts);
        receipts
    }

    /// The same conversation, but the second launch comes before the first
    /// job's exit was seen.
    fn relaunch(store: &mut Store, drain_between: bool) -> Vec<Receipt> {
        let mut receipts = Vec::new();
        capture(
            store,
            CONV,
            "turn-0",
            &obs(vec![launch(0, JOB), running(1, JOB)]),
            T0,
        );
        if drain_between {
            receipts.extend(drain(store, T0 + 1).receipts);
        }
        capture(
            store,
            CONV,
            "turn-1",
            &obs(vec![launch(0, JOB_B), running(1, JOB_B)]),
            T0 + 10,
        );
        if drain_between {
            receipts.extend(drain(store, T0 + 11).receipts);
        }
        capture(
            store,
            CONV,
            "turn-2",
            &obs(vec![exited(0, JOB_B, 0), exited(1, JOB, 7)]),
            T0 + 20,
        );
        receipts.extend(drain(store, T0 + 21).receipts);
        receipts
    }

    #[test]
    fn independent_jobs_pass_and_a_relaunch_fails_whether_drained_together_or_apart() {
        let (_a, mut together) = fresh();
        let (_b, mut apart) = fresh();
        let together_receipts = two_jobs(&mut together, false);
        let apart_receipts = two_jobs(&mut apart, true);
        assert_eq!(
            results(&together_receipts),
            vec![
                ("observed", "launch_running_exit"),
                ("observed", "launch_running_exit")
            ]
        );
        assert_eq!(substance(&together_receipts), substance(&apart_receipts));
        assert_eq!(
            together_receipts
                .iter()
                .map(|r| r.facts["exit_code"].clone())
                .collect::<Vec<_>>(),
            vec![serde_json::json!(7), serde_json::json!(0)]
        );
        for store in [&mut together, &mut apart] {
            let status = store.status(T0 + 30).unwrap();
            assert_eq!((status.payload_rows, status.receipts_observed), (0, 2));
            assert!(drain(store, T0 + 31).receipts.is_empty());
        }

        let (_c, mut together) = fresh();
        let (_d, mut apart) = fresh();
        let together_receipts = relaunch(&mut together, false);
        let apart_receipts = relaunch(&mut apart, true);
        assert_eq!(
            results(&together_receipts),
            vec![("not_observed", "multiple_launches")]
        );
        assert_eq!(substance(&together_receipts), substance(&apart_receipts));
        for store in [&mut together, &mut apart] {
            let status = store.status(T0 + 30).unwrap();
            assert_eq!((status.payload_rows, status.receipts_observed), (0, 0));
        }
    }

    #[test]
    fn another_conversations_job_cannot_pass() {
        let (_dir, mut store) = fresh();
        capture(
            &mut store,
            CONV,
            "turn-0",
            &obs(vec![launch(0, JOB), running(1, JOB)]),
            T0,
        );
        // Another conversation only ever polls the first one's job ID.
        capture(
            &mut store,
            "conversation-two",
            "turn-0",
            &obs(vec![running(0, JOB), exited(1, JOB, 7)]),
            T0 + 2,
        );
        let report = drain(&mut store, T0 + 3);
        assert_eq!(
            results(&report.receipts),
            vec![("not_observed", "status_without_launch")]
        );
        assert_eq!(
            report.scopes_pending, 1,
            "the launching conversation still waits"
        );
        assert_eq!(store.status(T0 + 3).unwrap().receipts_observed, 0);
    }

    #[test]
    fn old_payload_becomes_an_expired_receipt_before_it_is_removed() {
        let (_dir, mut store) = fresh();
        capture(
            &mut store,
            CONV,
            "turn-0",
            &obs(vec![launch(0, JOB), running(1, JOB)]),
            T0,
        );
        capture(
            &mut store,
            "conversation-two",
            "turn-0",
            &obs(vec![launch(0, JOB)]),
            T0 + PAYLOAD_TTL_MS,
        );
        // Exactly at the lifetime nothing is expired yet.
        let at_limit = T0 + PAYLOAD_TTL_MS;
        assert_eq!(store.status(at_limit).unwrap().payload_rows_expired, 0);
        let report = store.expire(at_limit, DrainLimits::default()).unwrap();
        assert_eq!((report.scopes_examined, report.receipts.len()), (0, 0));
        assert_eq!(drain(&mut store, at_limit).scopes_pending, 2);

        let now = at_limit + 1;
        let status = store.status(now).unwrap();
        assert_eq!((status.payload_rows, status.payload_rows_expired), (3, 2));
        assert_eq!(status.oldest_payload_age_ms, Some(PAYLOAD_TTL_MS + 1));

        // The expiry pass alone ends the old episode and leaves the young one.
        let report = store.expire(now, DrainLimits::default()).unwrap();
        assert_eq!(
            results(&report.receipts),
            vec![("expired", "no_terminal_exit")]
        );
        assert_eq!(report.scopes_examined, 1);
        let status = store.status(now).unwrap();
        assert_eq!(
            (
                status.payload_rows,
                status.payload_rows_expired,
                status.receipts_expired
            ),
            (1, 0, 1)
        );
        // An exit arriving after the episode expired does not revive it.
        capture(
            &mut store,
            CONV,
            "turn-1",
            &obs(vec![exited(0, JOB, 7)]),
            now + 1,
        );
        let late = drain(&mut store, now + 2);
        assert_eq!((late.receipts.len(), late.late_rows_dropped), (0, 1));
        assert_eq!(store.status(now + 2).unwrap().receipts_observed, 0);
    }

    #[test]
    fn an_exit_outside_the_launchs_lifetime_cannot_complete_it_even_undrained() {
        // Nothing drains for a long time; then everything is read at once.
        for (exit_at, want) in [
            (T0 + PAYLOAD_TTL_MS, ("observed", "launch_running_exit")),
            (T0 + PAYLOAD_TTL_MS + 1, ("expired", "no_terminal_exit")),
        ] {
            let (_dir, mut store) = fresh();
            capture(
                &mut store,
                CONV,
                "turn-0",
                &obs(vec![launch(0, JOB), running(1, JOB)]),
                T0,
            );
            capture(
                &mut store,
                CONV,
                "turn-1",
                &obs(vec![exited(0, JOB, 7)]),
                exit_at,
            );
            // The expiry pass and the drain decide alike.
            let report = store
                .expire(T0 + 10 * PAYLOAD_TTL_MS, DrainLimits::default())
                .unwrap();
            assert_eq!(results(&report.receipts), vec![want], "exit at {exit_at}");
            let status = store.status(T0 + 10 * PAYLOAD_TTL_MS).unwrap();
            assert_eq!(status.payload_rows, 0);
            assert!(drain(&mut store, T0 + 10 * PAYLOAD_TTL_MS + 1)
                .receipts
                .is_empty());
            assert_eq!(store.receipts().unwrap().len(), 1);
        }
    }

    #[test]
    fn a_late_repeat_status_never_becomes_a_fresh_receipt_after_the_lifetime() {
        let (_dir, mut store) = fresh();
        // Settle.
        capture(
            &mut store,
            CONV,
            "turn-0",
            &obs(vec![launch(0, JOB), running(1, JOB), exited(2, JOB, 7)]),
            T0,
        );
        assert_eq!(drain(&mut store, T0 + 1).receipts.len(), 1);
        // A late repeat status arrives and is not drained.
        capture(
            &mut store,
            CONV,
            "turn-1",
            &obs(vec![exited(0, JOB, 7)]),
            T0 + 2,
        );
        // Another conversation keeps the expiry pass busy first: with room
        // for one conversation per pass, the late row may not be reached.
        capture(
            &mut store,
            "conversation-two",
            "turn-0",
            &obs(vec![launch(0, JOB)]),
            T0 + 2,
        );
        let after = T0 + 2 + PAYLOAD_TTL_MS + 1;
        let one = DrainLimits {
            max_scopes: 1,
            ..DrainLimits::default()
        };
        let mut all = Vec::new();
        for pass in 0..4 {
            let report = store.expire(after + pass, one).unwrap();
            all.extend(report.receipts);
            // Whatever order the passes took, the late row never outlives
            // the marker that makes it late.
            let late_rows: i64 = store
                .conn
                .query_row("SELECT COUNT(*) FROM ops WHERE kind = 'status'", [], |r| {
                    r.get(0)
                })
                .unwrap();
            let markers = store.status(after + pass).unwrap().settled_jobs;
            assert!(late_rows == 0 || markers >= 1, "pass {pass}");
        }
        assert_eq!(
            results(&all),
            vec![("expired", "no_terminal_exit")],
            "conversation two's"
        );
        let status = store.status(after + 10).unwrap();
        assert_eq!((status.payload_rows, status.receipts_observed), (0, 1));
        assert_eq!(
            (status.receipts_not_observed, status.receipts_expired),
            (0, 1)
        );
        for pass in 0..2 {
            assert!(store
                .expire(after + 20 + pass, DrainLimits::default())
                .unwrap()
                .receipts
                .is_empty());
            assert!(drain(&mut store, after + 30 + pass).receipts.is_empty());
        }
        assert_eq!(store.receipts().unwrap().len(), 2);
    }

    #[test]
    fn purge_erases_the_feedback_copy_and_nothing_comes_back() {
        let (dir, mut store) = fresh();
        capture(
            &mut store,
            CONV,
            "turn-0",
            &obs(vec![launch(0, JOB), running(1, JOB)]),
            T0,
        );
        capture(
            &mut store,
            "conversation-two",
            "turn-0",
            &obs(vec![launch(0, JOB), running(1, JOB), exited(2, JOB, 7)]),
            T0,
        );
        drain(&mut store, T0 + 1);
        // A turn that is open (eligible) when the purge happens.
        store.mark_turn_eligible(CONV, "turn-1", T0 + 2).unwrap();
        let open_before = store.open_turns(CONV, T0 + 2, 64).unwrap();
        assert!(open_before.contains("turn-1"));

        let report = store.purge().unwrap();
        assert_eq!(
            (
                report.eligible_turns,
                report.payload_rows,
                report.settled_jobs,
                report.receipts
            ),
            (1, 2, 1, 1)
        );
        let status = store.status(T0 + 3).unwrap();
        assert_eq!(
            Status {
                schema_version: STORE_SCHEMA_VERSION,
                purges: 1,
                ..Status::default()
            },
            status
        );
        assert!(store.receipts().unwrap().is_empty());

        // The turn that was eligible before the purge closes after it: its
        // capture finds no eligibility and stores nothing. Reconciliation
        // finds nothing to reconcile.
        assert_eq!(
            store
                .capture_closed_turn(CONV, "turn-1", &obs(vec![exited(0, JOB, 7)]), T0 + 4)
                .unwrap(),
            CaptureOutcome::NotEligible
        );
        assert!(store.open_turns(CONV, T0 + 4, 64).unwrap().is_empty());
        assert_eq!(store.status(T0 + 4).unwrap().payload_rows, 0);
        assert!(drain(&mut store, T0 + 5).receipts.is_empty());

        // The store still works afterwards, under new identifiers.
        capture(
            &mut store,
            CONV,
            "turn-2",
            &obs(vec![launch(0, JOB)]),
            T0 + 6,
        );
        assert_eq!(store.status(T0 + 6).unwrap().payload_rows, 1);
        drop(store);
        assert!(dir.path().join("feedback").join(DB_FILE).is_file());
    }

    #[test]
    fn one_consumer_at_a_time_and_a_leftover_lock_file_blocks_nobody() {
        let (dir, mut store) = fresh();
        let folder = dir.path().join("feedback");
        capture(
            &mut store,
            CONV,
            "turn-0",
            &obs(vec![launch(0, JOB), running(1, JOB), exited(2, JOB, 7)]),
            T0,
        );
        let held = ConsumerLock::try_acquire(&folder).unwrap();
        assert!(matches!(
            store.drain(T0 + 1, DrainLimits::default()),
            Err(Error::Busy)
        ));
        assert!(matches!(
            store.expire(T0 + 1, DrainLimits::default()),
            Err(Error::Busy)
        ));
        assert_eq!(
            store.status(T0 + 1).unwrap().payload_rows,
            3,
            "a refused drain changed nothing"
        );
        // Capture is not a consumer: it goes on while a drain holds the lock.
        capture(
            &mut store,
            "conversation-two",
            "turn-0",
            &obs(vec![launch(0, JOB)]),
            T0 + 1,
        );
        // The holder goes away without tidying up; the file stays, the lock
        // does not.
        drop(held);
        assert!(folder.join(LOCK_FILE).is_file());
        assert_eq!(drain(&mut store, T0 + 2).receipts.len(), 1);
    }

    #[test]
    fn a_drain_is_bounded_and_the_next_one_continues() {
        let (_dir, mut store) = fresh();
        for i in 0..5 {
            let conv = format!("conversation-{i}");
            capture(
                &mut store,
                &conv,
                "turn-0",
                &obs(vec![launch(0, JOB), running(1, JOB), exited(2, JOB, 0)]),
                T0,
            );
        }
        let limits = DrainLimits {
            max_scopes: 2,
            ..DrainLimits::default()
        };
        let mut total = 0;
        let mut rounds = 0;
        loop {
            let report = store.drain(T0 + 1, limits).unwrap();
            assert!(report.scopes_examined <= 2);
            total += report.receipts.len();
            rounds += 1;
            if !report.more {
                break;
            }
        }
        assert_eq!((total, rounds), (5, 3));

        // More rows than one pass reads: the pass decides what it can and
        // says there is more; a conversation whose rows decide nothing
        // within the limit is ended rather than read forever.
        let small = DrainLimits {
            max_ops_per_scope: 4,
            ..DrainLimits::default()
        };
        capture(
            &mut store,
            "conversation-two-jobs",
            "turn-0",
            &obs(vec![
                launch(0, JOB),
                running(1, JOB),
                exited(2, JOB, 7),
                launch(3, JOB_B),
                running(4, JOB_B),
                exited(5, JOB_B, 0),
            ]),
            T0 + 2,
        );
        let first = store.drain(T0 + 3, small).unwrap();
        assert_eq!(
            results(&first.receipts),
            vec![("observed", "launch_running_exit")]
        );
        assert!(first.more);
        let second = store.drain(T0 + 4, small).unwrap();
        assert_eq!(
            results(&second.receipts),
            vec![("observed", "launch_running_exit")]
        );
        assert_eq!(store.status(T0 + 4).unwrap().payload_rows, 0);

        let many: Vec<JobOp> = std::iter::once(launch(0, JOB))
            .chain((1..7).map(|i| running(i, JOB)))
            .collect();
        capture(&mut store, "conversation-big", "turn-0", &obs(many), T0 + 5);
        let report = store.drain(T0 + 6, small).unwrap();
        assert_eq!(
            results(&report.receipts),
            vec![("not_observed", "window_too_large")]
        );
    }

    #[test]
    fn a_turn_with_too_many_operations_is_stored_cut_short_and_marked() {
        let (_dir, mut store) = fresh();
        let many: Vec<JobOp> = std::iter::once(launch(0, JOB))
            .chain((1..MAX_OPS_PER_TURN as u32 + 5).map(|i| running(i, JOB)))
            .collect();
        assert_eq!(
            capture(&mut store, CONV, "turn-0", &obs(many), T0),
            CaptureOutcome::Captured {
                rows: MAX_OPS_PER_TURN
            }
        );
        let report = drain(&mut store, T0 + 1);
        assert_eq!(report.receipts[0].reason, "unresolved_marks");
        assert_eq!(
            report.receipts[0].facts["marks"],
            serde_json::json!(["truncated"])
        );
    }

    #[test]
    fn the_folder_must_be_absolute_and_is_not_created_by_a_read() {
        assert!(matches!(
            Store::open(Path::new("relative/feedback")),
            Err(Error::RelativePath)
        ));
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("feedback");
        assert!(Store::open_existing(&folder).unwrap().is_none());
        assert!(!folder.exists());
        Store::open(&folder).unwrap();
        assert!(Store::open_existing(&folder).unwrap().is_some());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode(&folder), 0o700);
            assert_eq!(mode(&folder.join(DB_FILE)), 0o600);
        }
    }
}
