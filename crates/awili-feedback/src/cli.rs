//! The one-shot `awili-feedback` command: `status`, `drain`, `purge`.
//!
//! It works on the store folder it is given and nothing else: no network, no
//! chat, no journal, no shell. `status` and `drain` never create a store.

use std::io::Write;
use std::path::PathBuf;

use crate::store::{DrainLimits, Error, Store, PAYLOAD_TTL_MS};

pub const EXIT_OK: i32 = 0;
pub const EXIT_FAILED: i32 = 1;
pub const EXIT_USAGE: i32 = 2;
/// Another drain holds the consumer lock (`EX_TEMPFAIL`).
pub const EXIT_BUSY: i32 = 75;

const USAGE: &str = "\
awili-feedback — the local Awili feedback store (opt-in, this device only)

USAGE
  awili-feedback status --store <FOLDER> [--receipts] [--json]
  awili-feedback drain  --store <FOLDER> [--max-scopes <N>] [--json]
  awili-feedback purge  --store <FOLDER> --yes [--json]

  status   Counts of what the store holds. --receipts also lists the receipts.
  drain    Make receipts from finished cases and expire payload older than
           72 hours. Safe to repeat; one drain runs at a time.
  purge    Erase the feedback copy: payload, receipts and pending turns.
           Needs --yes. It erases this store ONLY. Your conversations and
           their engine journals are not touched and keep their own
           retention; purge does not remove anything from them.

<FOLDER> is the absolute path set as [work.feedback_capture] store_dir.
";

struct Args {
    command: String,
    store: PathBuf,
    json: bool,
    receipts: bool,
    yes: bool,
    max_scopes: Option<usize>,
}

fn parse(args: &[String]) -> Result<Args, String> {
    let mut it = args.iter();
    let command = it.next().ok_or("missing command")?.clone();
    if !matches!(command.as_str(), "status" | "drain" | "purge") {
        return Err(format!("unknown command: {command}"));
    }
    let mut parsed = Args {
        command,
        store: PathBuf::new(),
        json: false,
        receipts: false,
        yes: false,
        max_scopes: None,
    };
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--store" => parsed.store = PathBuf::from(it.next().ok_or("--store needs a folder")?),
            "--json" => parsed.json = true,
            "--receipts" if parsed.command == "status" => parsed.receipts = true,
            "--yes" if parsed.command == "purge" => parsed.yes = true,
            "--max-scopes" if parsed.command == "drain" => {
                let n = it.next().ok_or("--max-scopes needs a number")?;
                parsed.max_scopes = Some(
                    n.parse::<usize>()
                        .ok()
                        .filter(|n| *n > 0)
                        .ok_or("--max-scopes needs a number above zero")?,
                );
            }
            other => return Err(format!("unknown option for {}: {other}", parsed.command)),
        }
    }
    if parsed.store.as_os_str().is_empty() {
        return Err("--store <FOLDER> is required".into());
    }
    if !parsed.store.is_absolute() {
        return Err("--store must be an absolute path".into());
    }
    Ok(parsed)
}

/// Run the command with `args` (without the program name), writing results
/// to `out` and problems to `err`. Returns the process exit code.
pub fn run(args: &[String], now_ms: i64, out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    if args.is_empty() || args.iter().any(|a| a == "--help" || a == "-h") {
        let _ = out.write_all(USAGE.as_bytes());
        return if args.is_empty() { EXIT_USAGE } else { EXIT_OK };
    }
    let args = match parse(args) {
        Ok(args) => args,
        Err(message) => {
            let _ = writeln!(err, "awili-feedback: {message}\n\n{USAGE}");
            return EXIT_USAGE;
        }
    };
    match execute(&args, now_ms, out) {
        Ok(code) => code,
        Err(Error::Busy) => {
            let _ = writeln!(
                err,
                "awili-feedback: another drain is running; try again shortly"
            );
            EXIT_BUSY
        }
        Err(e) => {
            let _ = writeln!(err, "awili-feedback: {e}");
            EXIT_FAILED
        }
    }
}

fn emit(out: &mut dyn Write, json: bool, value: serde_json::Value, lines: &[(&str, String)]) {
    if json {
        let _ = writeln!(out, "{value}");
    } else {
        for (key, text) in lines {
            let _ = writeln!(out, "{key}: {text}");
        }
    }
}

fn execute(args: &Args, now_ms: i64, out: &mut dyn Write) -> Result<i32, Error> {
    if args.command == "purge" && !args.yes {
        let _ = writeln!(
            out,
            "purge erases the feedback payload, receipts and pending turns in {} \
             (this store only: your conversations and their engine journals are not \
             touched and keep their own retention). Run it again with --yes to do it.",
            args.store.display()
        );
        return Ok(EXIT_USAGE);
    }
    let Some(mut store) = Store::open_existing(&args.store)? else {
        emit(
            out,
            args.json,
            serde_json::json!({"store": "absent"}),
            &[("store", "absent (nothing has been captured here)".into())],
        );
        return Ok(EXIT_OK);
    };
    match args.command.as_str() {
        "status" => {
            let s = store.status(now_ms)?;
            let receipts = if args.receipts {
                store.receipts()?
            } else {
                Vec::new()
            };
            let hours = |ms: i64| format!("{:.1} h", ms as f64 / 3_600_000.0);
            let mut value = serde_json::json!({
                "store": "present",
                "schema_version": s.schema_version,
                "eligible_turns": s.eligible_turns,
                "payload_rows": s.payload_rows,
                "payload_conversations": s.payload_scopes,
                "payload_rows_expired": s.payload_rows_expired,
                "oldest_payload_age_ms": s.oldest_payload_age_ms,
                "payload_ttl_ms": PAYLOAD_TTL_MS,
                "settled_jobs": s.settled_jobs,
                "receipts": {
                    "observed": s.receipts_observed,
                    "not_observed": s.receipts_not_observed,
                    "expired": s.receipts_expired,
                },
                "purges": s.purges,
            });
            if args.receipts {
                value["receipt_list"] =
                    serde_json::Value::Array(receipts.iter().map(|r| r.to_json()).collect());
            }
            emit(
                out,
                args.json,
                value,
                &[
                    ("store", "present".into()),
                    ("turns waiting to close", s.eligible_turns.to_string()),
                    (
                        "payload rows",
                        format!(
                            "{} in {} conversation(s), {} past the {} limit",
                            s.payload_rows,
                            s.payload_scopes,
                            s.payload_rows_expired,
                            hours(PAYLOAD_TTL_MS)
                        ),
                    ),
                    (
                        "oldest payload",
                        s.oldest_payload_age_ms.map_or("none".into(), hours),
                    ),
                    (
                        "receipts",
                        format!(
                            "{} observed, {} not observed, {} expired",
                            s.receipts_observed, s.receipts_not_observed, s.receipts_expired
                        ),
                    ),
                    ("purges so far", s.purges.to_string()),
                ],
            );
            if args.receipts && !args.json {
                for r in &receipts {
                    let _ = writeln!(out, "receipt: {}", r.to_json());
                }
            }
        }
        "drain" => {
            let mut limits = DrainLimits::default();
            if let Some(n) = args.max_scopes {
                limits.max_scopes = n;
            }
            let report = store.drain(now_ms, limits)?;
            emit(
                out,
                args.json,
                serde_json::json!({
                    "conversations_examined": report.scopes_examined,
                    "receipts_written": report.receipts.iter().map(|r| r.to_json()).collect::<Vec<_>>(),
                    "conversations_pending": report.scopes_pending,
                    "receipts_revised": report.receipts_revised,
                    "late_rows_dropped": report.late_rows_dropped,
                    "eligibility_retired": report.eligibility_retired,
                    "more": report.more,
                }),
                &[
                    ("conversations examined", report.scopes_examined.to_string()),
                    ("receipts written", report.receipts.len().to_string()),
                    (
                        "conversations still pending",
                        report.scopes_pending.to_string(),
                    ),
                    (
                        "receipts revised (contradicted later)",
                        report.receipts_revised.to_string(),
                    ),
                    ("late rows dropped", report.late_rows_dropped.to_string()),
                    (
                        "stale turns retired",
                        report.eligibility_retired.to_string(),
                    ),
                    (
                        "more to do",
                        if report.more {
                            "yes, run drain again"
                        } else {
                            "no"
                        }
                        .into(),
                    ),
                ],
            );
            if !args.json {
                for r in &report.receipts {
                    let _ = writeln!(out, "receipt: {}", r.to_json());
                }
            }
        }
        _ => {
            let report = store.purge()?;
            emit(
                out,
                args.json,
                serde_json::json!({
                    "purged": {
                        "eligible_turns": report.eligible_turns,
                        "payload_rows": report.payload_rows,
                        "settled_jobs": report.settled_jobs,
                        "receipts": report.receipts,
                    },
                    "compacted": report.compacted,
                }),
                &[
                    (
                        "purged",
                        format!(
                            "{} payload row(s), {} receipt(s), {} pending turn(s), {} settled job(s)",
                            report.payload_rows,
                            report.receipts,
                            report.eligible_turns,
                            report.settled_jobs
                        ),
                    ),
                    (
                        "file compacted",
                        if report.compacted {
                            "yes"
                        } else {
                            "no (in use elsewhere; freed pages are zero-filled)"
                        }
                        .into(),
                    ),
                ],
            );
        }
    }
    Ok(EXIT_OK)
}
