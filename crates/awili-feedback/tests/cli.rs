//! The real `awili-feedback` executable against a synthetic store.
//!
//! The store is seeded through the library (the same calls the engine
//! worker makes), then the built binary is run as a user would run it, with
//! the real clock.

use std::path::Path;
use std::process::{Command, Output};

use awili_feedback::{now_ms, ConsumerLock, JobOp, OpKind, Store, TurnObservation, PAYLOAD_TTL_MS};

const JOB: &str = "j1795920760_5da41e";

fn cli(args: &[&str], store: &Path) -> Output {
    Command::new(env!("CARGO_BIN_EXE_awili-feedback"))
        .args(args)
        .arg("--store")
        .arg(store)
        .output()
        .expect("the awili-feedback binary runs")
}

fn stdout_json(output: &Output) -> serde_json::Value {
    assert!(
        output.status.success(),
        "exit {:?}: {}",
        output.status.code(),
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).expect("one JSON value on stdout")
}

fn op(order: u32, kind: OpKind, running: Option<bool>, exit_code: Option<i64>) -> JobOp {
    JobOp {
        order,
        kind,
        job_id: Some(JOB.into()),
        running,
        exit_code,
        marks: Vec::new(),
    }
}

fn capture(store: &mut Store, conversation: &str, turn: &str, ops: Vec<JobOp>, at: i64) {
    store.mark_turn_eligible(conversation, turn, at).unwrap();
    store
        .capture_closed_turn(
            conversation,
            turn,
            &TurnObservation {
                ops,
                turn_marks: Vec::new(),
            },
            at,
        )
        .unwrap();
}

#[test]
fn status_drain_and_purge_work_end_to_end() {
    let dir = tempfile::tempdir().unwrap();
    let folder = dir.path().join("feedback");

    // Nothing there: every command says so and creates nothing.
    for command in ["status", "drain"] {
        let value = stdout_json(&cli(&[command, "--json"], &folder));
        assert_eq!(value, serde_json::json!({"store": "absent"}));
    }
    assert_eq!(
        stdout_json(&cli(&["purge", "--yes", "--json"], &folder)),
        serde_json::json!({"store": "absent"})
    );
    assert!(!folder.exists());

    let now = now_ms();
    {
        let mut store = Store::open(&folder).unwrap();
        // A finished chain across two turns: launch, running, then exit 7.
        capture(
            &mut store,
            "conversation-done",
            "turn-awili-0",
            vec![
                op(0, OpKind::Launch, None, None),
                op(1, OpKind::Status, Some(true), None),
            ],
            now - 60_000,
        );
        capture(
            &mut store,
            "conversation-done",
            "turn-awili-1",
            vec![op(0, OpKind::Status, Some(false), Some(7))],
            now - 30_000,
        );
        // A chain still waiting for its exit.
        capture(
            &mut store,
            "conversation-waiting",
            "turn-awili-0",
            vec![
                op(0, OpKind::Launch, None, None),
                op(1, OpKind::Status, Some(true), None),
            ],
            now - 10_000,
        );
        // A chain that waited longer than the payload lifetime.
        capture(
            &mut store,
            "conversation-old",
            "turn-awili-0",
            vec![
                op(0, OpKind::Launch, None, None),
                op(1, OpKind::Status, Some(true), None),
            ],
            now - PAYLOAD_TTL_MS - 60_000,
        );
        // A turn that is open right now.
        store
            .mark_turn_eligible("conversation-waiting", "turn-awili-1", now)
            .unwrap();
    }

    let status = stdout_json(&cli(&["status", "--json"], &folder));
    assert_eq!(status["store"], "present");
    assert_eq!(status["payload_rows"], 7);
    assert_eq!(status["payload_conversations"], 3);
    assert_eq!(status["payload_rows_expired"], 2);
    assert_eq!(status["eligible_turns"], 1);
    assert_eq!(
        status["receipts"],
        serde_json::json!({"observed": 0, "not_observed": 0, "expired": 0})
    );

    // One drain runs at a time: while another holds the lock, this one
    // refuses with its own exit code and changes nothing.
    let held = ConsumerLock::try_acquire(&folder).unwrap();
    let busy = cli(&["drain", "--json"], &folder);
    assert_eq!(busy.status.code(), Some(75));
    assert!(String::from_utf8_lossy(&busy.stderr).contains("another drain is running"));
    assert_eq!(
        stdout_json(&cli(&["status", "--json"], &folder))["payload_rows"],
        7
    );
    drop(held);

    let drained = stdout_json(&cli(&["drain", "--json"], &folder));
    assert_eq!(drained["conversations_examined"], 3);
    assert_eq!(drained["conversations_pending"], 1);
    let mut written: Vec<(String, String, serde_json::Value)> = drained["receipts_written"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| {
            (
                r["result"].as_str().unwrap().to_string(),
                r["reason"].as_str().unwrap().to_string(),
                r["facts"]["exit_code"].clone(),
            )
        })
        .collect();
    written.sort_by(|a, b| a.0.cmp(&b.0));
    assert_eq!(
        written,
        vec![
            (
                "expired".into(),
                "no_terminal_exit".into(),
                serde_json::Value::Null
            ),
            (
                "observed".into(),
                "launch_running_exit".into(),
                serde_json::json!(7)
            ),
        ]
    );

    // A retry writes nothing more; the receipts are still exactly two.
    let again = stdout_json(&cli(&["drain", "--json"], &folder));
    assert_eq!(again["receipts_written"], serde_json::json!([]));
    let status = stdout_json(&cli(&["status", "--receipts", "--json"], &folder));
    assert_eq!(
        status["receipts"],
        serde_json::json!({"observed": 1, "not_observed": 0, "expired": 1})
    );
    assert_eq!(status["receipt_list"].as_array().unwrap().len(), 2);
    assert_eq!(
        status["payload_rows"], 2,
        "only the chain still waiting keeps its payload"
    );
    assert_eq!(status["payload_rows_expired"], 0);

    // The plain-text form says the same, in words.
    let text = cli(&["status", "--receipts"], &folder);
    let text = String::from_utf8_lossy(&text.stdout).into_owned();
    assert!(
        text.contains("receipts: 1 observed, 0 not observed, 1 expired"),
        "{text}"
    );
    assert_eq!(text.matches("receipt: {").count(), 2, "{text}");

    // Purge asks for --yes, then erases the feedback copy.
    let refused = cli(&["purge"], &folder);
    assert_eq!(refused.status.code(), Some(2));
    assert_eq!(
        stdout_json(&cli(&["status", "--json"], &folder))["payload_rows"],
        2
    );
    let purged = stdout_json(&cli(&["purge", "--yes", "--json"], &folder));
    assert_eq!(
        purged["purged"],
        serde_json::json!({"eligible_turns": 1, "payload_rows": 2, "settled_jobs": 2, "receipts": 2})
    );
    let status = stdout_json(&cli(&["status", "--receipts", "--json"], &folder));
    assert_eq!(status["payload_rows"], 0);
    assert_eq!(status["eligible_turns"], 0);
    assert_eq!(status["receipt_list"], serde_json::json!([]));
    assert_eq!(status["purges"], 1);

    // The turn that was open at the purge closes afterwards: not captured.
    let mut store = Store::open(&folder).unwrap();
    let outcome = store
        .capture_closed_turn(
            "conversation-waiting",
            "turn-awili-1",
            &TurnObservation {
                ops: vec![op(0, OpKind::Status, Some(false), Some(7))],
                turn_marks: Vec::new(),
            },
            now_ms(),
        )
        .unwrap();
    assert_eq!(outcome, awili_feedback::CaptureOutcome::NotEligible);
    drop(store);
    let drained = stdout_json(&cli(&["drain", "--json"], &folder));
    assert_eq!(drained["receipts_written"], serde_json::json!([]));
    assert_eq!(drained["conversations_examined"], 0);
}

#[test]
fn bad_usage_is_refused_without_touching_anything() {
    let dir = tempfile::tempdir().unwrap();
    let folder = dir.path().join("feedback");
    let run = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_awili-feedback"))
            .args(args)
            .current_dir(dir.path())
            .output()
            .unwrap()
    };
    assert_eq!(run(&[]).status.code(), Some(2));
    assert_eq!(
        run(&["status"]).status.code(),
        Some(2),
        "--store is required"
    );
    assert_eq!(
        run(&["status", "--store", "relative"]).status.code(),
        Some(2)
    );
    assert_eq!(
        run(&["export", "--store", folder.to_str().unwrap()])
            .status
            .code(),
        Some(2)
    );
    assert_eq!(
        run(&["status", "--yes", "--store", folder.to_str().unwrap()])
            .status
            .code(),
        Some(2)
    );
    assert_eq!(
        run(&[
            "drain",
            "--max-scopes",
            "0",
            "--store",
            folder.to_str().unwrap()
        ])
        .status
        .code(),
        Some(2)
    );
    let help = run(&["--help"]);
    assert_eq!(help.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&help.stdout).contains("awili-feedback status --store"));
    assert!(!folder.exists() && !dir.path().join("relative").exists());
}
