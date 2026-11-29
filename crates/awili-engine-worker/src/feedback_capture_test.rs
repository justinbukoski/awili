// Overnight feedback pilot — the capture boundary's acceptance tests.
// Included at the crate root (like executor_seam_test.rs, whose scripted
// runtime, SSE helpers and roots fixtures these reuse).
//
// Everything here is synthetic: scripted model replies, a scripted mac-shell
// runtime, journals written into temp folders. No real chat, config or shell
// is read or run. The job strings are the real-shaped fixture also used by
// awili-seam's recovery tests (a job that slept briefly and exited with 7).

const FB_JOB: &str = "j1795920760_5da41e";
const FB_LAUNCH: &str = r#"{"job_id":"j1795920760_5da41e","spool_path":"/home/redacted/.mac-shell/jobs/j1795920760_5da41e.log"}"#;
const FB_RUNNING: &str = r#"{"exit_code":null,"interactive":false,"job_id":"j1795920760_5da41e","log_bytes":0,"log_capped":false,"running":true,"runtime_s":5.54,"spool_path":"/home/redacted/.mac-shell/jobs/j1795920760_5da41e.log","tail":"TAIL-OUTPUT-MARKER","woke":"none"}"#;
const FB_EXITED: &str = r#"{"exit_code":7,"interactive":false,"job_id":"j1795920760_5da41e","log_bytes":0,"log_capped":false,"running":false,"runtime_s":51.3,"spool_path":"/home/redacted/.mac-shell/jobs/j1795920760_5da41e.log","tail":"TAIL-OUTPUT-MARKER","woke":"none"}"#;
const FB_QUERY: &str = r#"{"job_id":"j1795920760_5da41e","tail_lines":1}"#;
const FB_COMMAND: &str = r#"{"command":"sleep 25; exit 7 # SHELL-COMMAND-MARKER"}"#;
const FB_CONV: &str = "conv-feedback-fixture";
const FB_T0: i64 = 1_800_000_000_000;

fn fb_clock(at: i64) -> Arc<dyn Fn() -> i64 + Send + Sync> {
    Arc::new(move || at)
}

// The scripted mac-shell: what it answers, and how many launches really
// reached it.
#[derive(Clone, Default)]
struct FbShell {
    launches: Arc<std::sync::atomic::AtomicUsize>,
    statuses: Arc<Mutex<VecDeque<String>>>,
}

impl FbShell {
    fn answering(statuses: &[&str]) -> Self {
        let shell = Self::default();
        shell.then(statuses);
        shell
    }
    fn then(&self, statuses: &[&str]) {
        self.statuses
            .lock()
            .unwrap()
            .extend(statuses.iter().map(|s| s.to_string()));
    }
    fn launches(&self) -> usize {
        self.launches.load(AtomicOrdering::SeqCst)
    }
}

fn fb_job_tool(name: &str) -> awili_tools::ToolDef {
    awili_tools::ToolDef::from_parts(
        awili_tools::ToolOrigin::new("mcp:mac-shell"),
        name,
        awili_tools::CanonicalDescriptor {
            schema: serde_json::json!({"type": "object"}),
            side_effect: "privileged".into(),
            required_capabilities: vec![],
            executor: "mcp:mac-shell".into(),
        },
    )
}

struct FbWorker {
    cmd_tx: Option<std::sync::mpsc::Sender<WorkCmd>>,
    events: async_channel::Receiver<WorkEvent>,
    handle: Option<std::thread::JoinHandle<()>>,
    player: Option<std::thread::JoinHandle<()>>,
}

impl FbWorker {
    // A real worker over `dir`'s log, with scripted model replies; with
    // `shell`, composed with a scripted mac-shell runtime as well.
    fn start(
        dir: &std::path::Path,
        capture: Option<crate::FeedbackCapture>,
        bodies: Vec<String>,
        shell: Option<&FbShell>,
    ) -> Self {
        Self::start_with_log_fault(dir, capture, bodies, shell, None)
    }

    // `start`, with the worker's one-shot journal fault: the first append
    // whose record holds `fault` fails cleanly (nothing is written).
    fn start_with_log_fault(
        dir: &std::path::Path,
        capture: Option<crate::FeedbackCapture>,
        bodies: Vec<String>,
        shell: Option<&FbShell>,
        fault: Option<&'static str>,
    ) -> Self {
        let cfg = crate::AwiliEngineConfig::new(
            "http://unused",
            "test-model",
            dir.join("b2.jsonl"),
            dir.join("grants.jsonl"),
        );
        let mut worker = crate::AwiliEngineWorker::with_transport(
            cfg,
            authority().expect("worker authority"),
            Box::new(Script {
                bodies: bodies.into(),
            }),
        )
        .unwrap();
        if let Some(capture) = capture {
            worker = worker.with_feedback_capture(capture);
        }
        if let Some(fault) = fault {
            worker = worker.with_log_fault(fault);
        }
        let mut player = None;
        if let Some(shell) = shell {
            let origin = awili_tools::ToolOrigin::new("mcp:mac-shell");
            let facts = awili_tools::attest::SetupRecordFacts {
                origin: origin.clone(),
                setup_id: awili_tools::attest::SetupIdentityId::parse("setup-fb").unwrap(),
                pinned_requirement: "cdhash H\"00\"".into(),
                expected_protocol_name: "srv".into(),
                launch_kind: awili_tools::attest::LaunchKind::Direct,
                program: "/usr/local/lib/awili/srv".into(),
            };
            let (coordinator, facade, cmds, events) = scripted_runtime(8);
            let mut roots = RootsAcceptance::default();
            bring_up_roots(
                &facade,
                &mut roots,
                &mac_observation(&facts, Some(7)),
                &HostRootProposal {
                    origin,
                    proposed_roots: vec!["/work".into()],
                },
                &AllowRoots,
            )
            .expect("bring-up accepts");
            let shell = shell.clone();
            player = Some(std::thread::spawn(move || loop {
                match cmds.recv_blocking() {
                    Ok(McpCommand::CallTool {
                        ticket,
                        intent_id,
                        call,
                        ..
                    }) => {
                        let content = match call.name.as_str() {
                            "run_job" => {
                                shell.launches.fetch_add(1, AtomicOrdering::SeqCst);
                                FB_LAUNCH.to_string()
                            }
                            "job_status" => shell
                                .statuses
                                .lock()
                                .unwrap()
                                .pop_front()
                                .expect("a scripted status answer"),
                            other => panic!("unexpected tool {other}"),
                        };
                        events
                            .send_blocking(McpEvent::CallFinished {
                                ticket,
                                intent_id,
                                disposition: CallDisposition::Completed,
                                result: ToolResultRecord {
                                    awili_call_id: call.awili_call_id.clone(),
                                    content,
                                    is_error: false,
                                },
                            })
                            .expect("emit terminal");
                    }
                    Ok(McpCommand::Shutdown) | Err(_) => break,
                    Ok(_) => continue,
                }
            }));
            let tools = vec![fb_job_tool("run_job"), fb_job_tool("job_status")];
            worker = worker.with_mcp(crate::WorkerMcp {
                executors: Executors::mcp(facade),
                turn_open: Box::new(move || {
                    (tools.clone(), roots.clone(), Vec::new(), None, Vec::new())
                }),
                install_authority: std::sync::Arc::new(awili_engine_authz::NoInstallAuthority),
                coordinator,
            });
        }
        let (cmd_tx, cmd_rx) = std::sync::mpsc::channel();
        let (ev_tx, events) = async_channel::unbounded();
        let handle = awili_work::spawn_worker(
            Box::new(worker),
            WorkerContext {
                workdir: dir.display().to_string(),
                cmd_rx,
                cancel: Arc::new(AtomicBool::new(false)),
                events: ev_tx,
            },
        );
        Self {
            cmd_tx: Some(cmd_tx),
            events,
            handle: Some(handle),
            player,
        }
    }

    // One prompt to its turn boundary, approving every card; the turn's
    // status and output.
    fn prompt(&self, text: &str) -> (RunStatus, Option<String>) {
        let cmd_tx = self.cmd_tx.as_ref().expect("running");
        cmd_tx
            .send(WorkCmd::Prompt {
                text: text.into(),
                system: None,
            })
            .unwrap();
        let mut done = None;
        loop {
            match self.events.recv_blocking().expect("worker alive") {
                WorkEvent::ApprovalRequested { approval_id, .. } => cmd_tx
                    .send(WorkCmd::Approval {
                        id: approval_id,
                        choice: "once".into(),
                    })
                    .unwrap(),
                WorkEvent::TurnCompleted { status, output, .. } => done = Some((status, output)),
                WorkEvent::TurnComplete => return done.expect("a status before the boundary"),
                WorkEvent::Failed(m) => panic!("worker failed: {m}"),
                _ => {}
            }
        }
    }

    // The worker goes away (the app closed the conversation, or quit).
    fn stop(mut self) {
        drop(self.cmd_tx.take());
        self.handle.take().unwrap().join().unwrap();
        if let Some(player) = self.player.take() {
            player.join().unwrap();
        }
    }
}

fn fb_capture(store: &std::path::Path, at: i64) -> crate::FeedbackCapture {
    crate::FeedbackCapture::new(store, FB_CONV).with_clock(fb_clock(at))
}

fn fb_store_text(store: &std::path::Path) -> String {
    let bytes = std::fs::read(store.join(awili_feedback::DB_FILE)).unwrap();
    String::from_utf8_lossy(&bytes).into_owned()
}

// ---- synthetic journals -----------------------------------------------------

fn fb_dispatch(
    turn_id: &str,
    intent: &str,
    origin: &str,
    name: &str,
    arguments: &str,
    ok: bool,
    result: &str,
) -> Vec<awili_engine_log::schema::LogRecordV1> {
    use awili_engine::identity::{DescriptorDigest, ToolIdentity, ToolOrigin};
    use awili_engine_log::schema::LogRecordV1;
    let tool = ToolIdentity::new(ToolOrigin::new(origin), name, DescriptorDigest([0; 32]));
    let intent_record = serde_json::from_value(serde_json::json!({
        "t": "intent",
        "turn_id": turn_id,
        "intent_id": intent,
        "awili_call_id": intent,
        "tool": name,
        "raw_arguments": arguments,
        "canonical_args": arguments,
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

fn fb_turn(
    turn_id: &str,
    closed: bool,
    body: Vec<awili_engine_log::schema::LogRecordV1>,
) -> Vec<awili_engine_log::schema::LogRecordV1> {
    use awili_engine_log::schema::LogRecordV1;
    let mut records = vec![LogRecordV1::TurnOpened {
        turn_id: turn_id.into(),
        provider: "chat-completions".into(),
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

// Append `records` to the conversation's journal file in `dir`, framed as
// the engine frames them.
fn fb_write_journal(dir: &std::path::Path, records: &[awili_engine_log::schema::LogRecordV1]) {
    use awili_engine_log::storage::{AppendOnlyLog as _, FileLog};
    let path = dir.join("b2.jsonl");
    drop(ExecutionLog::open(FileLog::open(&path).unwrap(), "sess-synthetic").unwrap());
    let mut file = FileLog::open(&path).unwrap();
    for record in records {
        let payload = serde_json::to_vec(record).unwrap();
        file.append(&awili_engine_log::frame::encode(&payload), true)
            .unwrap();
    }
}

// A journal an earlier worker left behind, whose turns were eligible (they
// opened with capture on) but not captured yet; then a real worker starts
// over it with capture on, and the store is drained. Returns the store's
// status before the drain and the receipts the drain wrote.
fn fb_reconciled(
    records: &[awili_engine_log::schema::LogRecordV1],
    eligible_turns: &[&str],
) -> (awili_feedback::Status, Vec<awili_feedback::Receipt>) {
    let dir = tempfile::tempdir().unwrap();
    let store_dir = dir.path().join("feedback");
    fb_write_journal(dir.path(), records);
    {
        let mut store = awili_feedback::Store::open(&store_dir).unwrap();
        for turn in eligible_turns {
            store.mark_turn_eligible(FB_CONV, turn, FB_T0).unwrap();
        }
    }
    FbWorker::start(
        dir.path(),
        Some(fb_capture(&store_dir, FB_T0 + 1_000)),
        Vec::new(),
        None,
    )
    .stop();
    let mut store = awili_feedback::Store::open(&store_dir).unwrap();
    let status = store.status(FB_T0 + 2_000).unwrap();
    let report = store
        .drain(FB_T0 + 2_000, awili_feedback::DrainLimits::default())
        .unwrap();
    for secret in [
        FB_JOB,
        "redacted",
        "TAIL-OUTPUT-MARKER",
        "spool_path",
        "turn-awili",
    ] {
        assert!(
            !fb_store_text(&store_dir).contains(secret),
            "{secret} must not reach the feedback store"
        );
    }
    (status, report.receipts)
}

fn fb_result(receipts: &[awili_feedback::Receipt]) -> Vec<(&str, &str)> {
    receipts
        .iter()
        .map(|r| (r.result.as_str(), r.reason.as_str()))
        .collect()
}

fn fb_status_op(
    turn: &str,
    intent: &str,
    arguments: &str,
    result: &str,
) -> Vec<awili_engine_log::schema::LogRecordV1> {
    fb_dispatch(
        turn,
        intent,
        "mcp:mac-shell",
        "job_status",
        arguments,
        true,
        result,
    )
}

fn fb_launch_op(turn: &str, intent: &str) -> Vec<awili_engine_log::schema::LogRecordV1> {
    fb_dispatch(
        turn,
        intent,
        "mcp:mac-shell",
        "run_job",
        FB_COMMAND,
        true,
        FB_LAUNCH,
    )
}

// ---- the tests --------------------------------------------------------------

// Off by default: a worker built without the opt-in opens and creates
// nothing, and switching capture on later does not reach back for turns that
// closed before it (the launch below is never in the store).
#[test]
fn feedback_capture_is_off_by_default_and_never_backfills() {
    let dir = tempfile::tempdir().unwrap();
    let store_dir = dir.path().join("feedback");
    let shell = FbShell::answering(&[FB_RUNNING]);
    let off = FbWorker::start(
        dir.path(),
        None,
        vec![
            sse_tool_round("c1", "run_job", FB_COMMAND),
            sse_tool_round("c2", "job_status", FB_QUERY),
            sse_text_final("started"),
        ],
        Some(&shell),
    );
    assert_eq!(off.prompt("start the job").0, RunStatus::Completed);
    off.stop();
    assert_eq!(shell.launches(), 1);
    assert!(!store_dir.exists(), "no store without the opt-in");

    shell.then(&[FB_EXITED]);
    let on = FbWorker::start(
        dir.path(),
        Some(fb_capture(&store_dir, FB_T0)),
        vec![
            sse_tool_round("c3", "job_status", FB_QUERY),
            sse_text_final("it exited with 7"),
        ],
        Some(&shell),
    );
    // Starting with capture on reconciles nothing: no turn was eligible.
    assert_eq!(on.prompt("how did it go?").0, RunStatus::Completed);
    on.stop();

    let mut store = awili_feedback::Store::open(&store_dir).unwrap();
    assert_eq!(
        store.status(FB_T0).unwrap().payload_rows,
        1,
        "only the live turn's status"
    );
    let report = store
        .drain(FB_T0 + 1, awili_feedback::DrainLimits::default())
        .unwrap();
    assert_eq!(
        fb_result(&report.receipts),
        vec![("not_observed", "status_without_launch")],
        "the earlier launch was not backfilled, so the chain cannot pass"
    );
}

// The slice's proof: one real-shaped job chain, through two real workers
// (the second starts after the first is gone), with the journal written by
// the real seam. Turn 1 launches the job and sees it running; turn 2, on the
// new worker, asks about the SAME job ID and sees exit 7. Exactly one launch
// reached the shell, exactly one receipt is made however often the drain is
// repeated, and nothing but allowlisted fields is in the store.
#[test]
fn feedback_job_chain_across_a_worker_restart_is_observed_once_with_exit_7() {
    let dir = tempfile::tempdir().unwrap();
    let store_dir = dir.path().join("feedback");
    let shell = FbShell::answering(&[FB_RUNNING]);
    let first = FbWorker::start(
        dir.path(),
        Some(fb_capture(&store_dir, FB_T0)),
        vec![
            sse_tool_round("c1", "run_job", FB_COMMAND),
            sse_tool_round("c2", "job_status", FB_QUERY),
            sse_text_final("MODEL-PROSE-MARKER the job is running"),
        ],
        Some(&shell),
    );
    let (status, output) = first.prompt("USER-PROMPT-MARKER start the long job");
    assert_eq!(status, RunStatus::Completed);
    assert!(output.unwrap_or_default().contains("MODEL-PROSE-MARKER"));
    first.stop();

    {
        // Between the workers: the evidence is incomplete, so a drain makes
        // no receipt and keeps the payload.
        let mut store = awili_feedback::Store::open(&store_dir).unwrap();
        let report = store
            .drain(FB_T0 + 10, awili_feedback::DrainLimits::default())
            .unwrap();
        assert!(report.receipts.is_empty());
        assert_eq!(report.scopes_pending, 1);
        assert_eq!(store.status(FB_T0 + 10).unwrap().payload_rows, 2);
    }

    shell.then(&[FB_EXITED]);
    let second = FbWorker::start(
        dir.path(),
        Some(fb_capture(&store_dir, FB_T0 + 60_000)),
        vec![
            sse_tool_round("c3", "job_status", FB_QUERY),
            sse_text_final("MODEL-PROSE-MARKER it failed, I think it exited 0"),
        ],
        Some(&shell),
    );
    assert_eq!(
        second.prompt("USER-PROMPT-MARKER did it finish?").0,
        RunStatus::Completed
    );
    second.stop();
    assert_eq!(
        shell.launches(),
        1,
        "the job was launched once and never relaunched"
    );

    // The journal the real seam wrote holds the chain across both turns.
    let journal = {
        use awili_engine_log::storage::FileLog;
        let log = ExecutionLog::open(
            FileLog::open(dir.path().join("b2.jsonl")).unwrap(),
            "reader",
        )
        .unwrap();
        log.read_records().unwrap().0
    };
    let t0 = awili_seam::job_facts::closed_turn_job_facts(&journal, "turn-awili-0").unwrap();
    let t1 = awili_seam::job_facts::closed_turn_job_facts(&journal, "turn-awili-1").unwrap();
    assert_eq!((t0.ops.len(), t1.ops.len()), (2, 1));
    assert!(t0
        .ops
        .iter()
        .chain(&t1.ops)
        .all(|op| op.marks.is_empty() && op.job_id.as_deref() == Some(FB_JOB)));

    let mut store = awili_feedback::Store::open(&store_dir).unwrap();
    let report = store
        .drain(FB_T0 + 60_010, awili_feedback::DrainLimits::default())
        .unwrap();
    assert_eq!(report.receipts.len(), 1);
    let receipt = &report.receipts[0];
    assert_eq!(
        (receipt.result.as_str(), receipt.reason.as_str()),
        ("observed", "launch_running_exit")
    );
    assert_eq!(receipt.kind, "tool_behavior");
    assert_eq!(receipt.case_name, "single_job_chain");
    assert_eq!(
        receipt.facts,
        serde_json::json!({
            "turns": 2, "launches": 1, "statuses": 2, "running_seen": true,
            "exit_code": 7, "job_ref": receipt.facts["job_ref"], "marks": [],
        }),
        "the model's wrong prose about the exit code changed nothing: only the tool result counts"
    );
    // A repeated drain, and a third worker starting, make nothing more.
    for _ in 0..2 {
        assert!(store
            .drain(FB_T0 + 60_020, awili_feedback::DrainLimits::default())
            .unwrap()
            .receipts
            .is_empty());
    }
    drop(store);
    FbWorker::start(
        dir.path(),
        Some(fb_capture(&store_dir, FB_T0 + 60_030)),
        Vec::new(),
        None,
    )
    .stop();
    let mut store = awili_feedback::Store::open(&store_dir).unwrap();
    assert!(store
        .drain(FB_T0 + 60_040, awili_feedback::DrainLimits::default())
        .unwrap()
        .receipts
        .is_empty());
    assert_eq!(store.receipts().unwrap().len(), 1);
    assert_eq!(store.status(FB_T0 + 60_040).unwrap().payload_rows, 0);

    // The journal (the source) holds all of this; the feedback store none.
    let source =
        String::from_utf8_lossy(&std::fs::read(dir.path().join("b2.jsonl")).unwrap()).into_owned();
    let text = fb_store_text(&store_dir);
    for secret in [
        FB_JOB,
        "SHELL-COMMAND-MARKER",
        "sleep 25",
        "MODEL-PROSE-MARKER",
        "TAIL-OUTPUT-MARKER",
        "redacted",
        "spool_path",
        "turn-awili",
    ] {
        assert!(
            source.contains(secret),
            "the fixture journal holds {secret}"
        );
        assert!(
            !text.contains(secret),
            "{secret} must not reach the feedback store"
        );
    }
    for secret in ["USER-PROMPT-MARKER", FB_CONV] {
        assert!(
            !text.contains(secret),
            "{secret} must not reach the feedback store"
        );
    }
}

// A turn the earlier worker closed in the journal but never captured (it
// stopped in between) enters through the starting worker's reconciliation —
// once. Synthetic journal records, the real worker start.
#[test]
fn feedback_reconciles_a_closed_turn_after_a_restart_exactly_once() {
    let mut body = fb_launch_op("turn-awili-0", "i0");
    body.extend(fb_status_op("turn-awili-0", "i1", FB_QUERY, FB_RUNNING));
    body.extend(fb_status_op("turn-awili-0", "i2", FB_QUERY, FB_EXITED));
    let records = fb_turn("turn-awili-0", true, body);

    let dir = tempfile::tempdir().unwrap();
    let store_dir = dir.path().join("feedback");
    fb_write_journal(dir.path(), &records);
    awili_feedback::Store::open(&store_dir)
        .unwrap()
        .mark_turn_eligible(FB_CONV, "turn-awili-0", FB_T0)
        .unwrap();
    // Two workers start one after the other; only the first has anything to do.
    for _ in 0..2 {
        FbWorker::start(
            dir.path(),
            Some(fb_capture(&store_dir, FB_T0 + 1_000)),
            Vec::new(),
            None,
        )
        .stop();
    }
    let mut store = awili_feedback::Store::open(&store_dir).unwrap();
    let status = store.status(FB_T0 + 2_000).unwrap();
    assert_eq!((status.payload_rows, status.eligible_turns), (3, 0));
    let report = store
        .drain(FB_T0 + 2_000, awili_feedback::DrainLimits::default())
        .unwrap();
    assert_eq!(
        fb_result(&report.receipts),
        vec![("observed", "launch_running_exit")]
    );
    assert_eq!(report.receipts[0].facts["exit_code"], 7);
    assert_eq!(store.receipts().unwrap().len(), 1);
}

// A closed turn that was NOT eligible (capture was off when it opened) is
// not reconciled, and neither is one whose eligibility has aged out.
#[test]
fn feedback_reconciliation_needs_live_eligibility() {
    let records = fb_turn("turn-awili-0", true, fb_launch_op("turn-awili-0", "i0"));
    let (status, receipts) = fb_reconciled(&records, &[]);
    assert_eq!((status.payload_rows, receipts.len()), (0, 0));

    let dir = tempfile::tempdir().unwrap();
    let store_dir = dir.path().join("feedback");
    fb_write_journal(dir.path(), &records);
    awili_feedback::Store::open(&store_dir)
        .unwrap()
        .mark_turn_eligible(FB_CONV, "turn-awili-0", FB_T0)
        .unwrap();
    let too_late = FB_T0 + awili_feedback::ELIGIBILITY_TTL_MS + 1;
    FbWorker::start(
        dir.path(),
        Some(fb_capture(&store_dir, too_late)),
        Vec::new(),
        None,
    )
    .stop();
    let status = awili_feedback::Store::open(&store_dir)
        .unwrap()
        .status(too_late)
        .unwrap();
    assert_eq!(
        (status.payload_rows, status.eligible_turns),
        (0, 0),
        "retired, not captured"
    );
}

// A journal that stops before the turn's close is not evidence: nothing is
// captured, and the turn stays eligible until its short lifetime ends.
#[test]
fn feedback_a_partial_journal_is_not_captured() {
    let mut body = fb_launch_op("turn-awili-0", "i0");
    body.extend(fb_status_op("turn-awili-0", "i1", FB_QUERY, FB_RUNNING));
    body.extend(fb_status_op("turn-awili-0", "i2", FB_QUERY, FB_EXITED));
    let (status, receipts) =
        fb_reconciled(&fb_turn("turn-awili-0", false, body), &["turn-awili-0"]);
    assert_eq!((status.payload_rows, status.eligible_turns), (0, 1));
    assert!(receipts.is_empty());
}

// Evidence that does not hold cannot pass, whatever else the journal says.
#[test]
fn feedback_invalid_evidence_cannot_pass() {
    let chain = |extra: Vec<awili_engine_log::schema::LogRecordV1>,
                 tamper: fn(&mut Vec<awili_engine_log::schema::LogRecordV1>)| {
        let mut body = fb_launch_op("turn-awili-0", "i0");
        body.extend(fb_status_op("turn-awili-0", "i1", FB_QUERY, FB_RUNNING));
        body.extend(extra);
        body.extend(fb_status_op("turn-awili-0", "i9", FB_QUERY, FB_EXITED));
        tamper(&mut body);
        fb_reconciled(&fb_turn("turn-awili-0", true, body), &["turn-awili-0"]).1
    };
    let marks = |receipts: &[awili_feedback::Receipt]| receipts[0].facts["marks"].clone();

    // The untampered chain passes — the control for every case below.
    assert_eq!(
        fb_result(&chain(vec![], |_| {})),
        vec![("observed", "launch_running_exit")]
    );

    // The launch's intent carries another tool identity digest.
    let receipts = chain(vec![], |body| {
        if let awili_engine_log::schema::LogRecordV1::Intent {
            identity_digest, ..
        } = &mut body[0]
        {
            *identity_digest = "ab".repeat(32);
        }
    });
    // (The statuses that follow have no launch in evidence either.)
    assert_eq!(
        fb_result(&receipts),
        vec![
            ("not_observed", "unresolved_marks"),
            ("not_observed", "status_without_launch")
        ]
    );
    assert_eq!(marks(&receipts), serde_json::json!(["identity_mismatch"]));

    // The launch's result is in the journal without its start record.
    let receipts = chain(vec![], |body| {
        body.remove(1);
    });
    assert_eq!(
        marks(&receipts),
        serde_json::json!(["finalized_without_start"])
    );
    assert!(receipts.iter().all(|r| r.result == "not_observed"));

    // The exit's result is recorded twice.
    let receipts = chain(vec![], |body| {
        let again = body.last().unwrap().clone();
        body.push(again);
    });
    assert_eq!(
        fb_result(&receipts),
        vec![("not_observed", "unresolved_marks")]
    );
    assert_eq!(
        marks(&receipts),
        serde_json::json!(["duplicate_finalization"])
    );

    // The launch came from another server that only claims the tool name:
    // it establishes no launch at all.
    let receipts = chain(vec![], |body| {
        let foreign = fb_dispatch(
            "turn-awili-0",
            "i0",
            "mcp:other",
            "run_job",
            FB_COMMAND,
            true,
            FB_LAUNCH,
        );
        body.splice(0..3, foreign);
    });
    assert_eq!(
        fb_result(&receipts),
        vec![("not_observed", "status_without_launch")]
    );

    // A status asked about one job and answered about another.
    let receipts = chain(
        fb_status_op(
            "turn-awili-0",
            "i2",
            r#"{"job_id":"j1795920245_123abc"}"#,
            FB_EXITED,
        ),
        |_| {},
    );
    assert_eq!(
        fb_result(&receipts),
        vec![("not_observed", "unresolved_marks")]
    );
    assert_eq!(
        marks(&receipts),
        serde_json::json!(["response_id_mismatch"])
    );

    // A status about a job this conversation never launched.
    let receipts = chain(
        fb_status_op(
            "turn-awili-0",
            "i2",
            r#"{"job_id":"j1795920245_123abc"}"#,
            r#"{"job_id":"j1795920245_123abc","running":false,"exit_code":7}"#,
        ),
        |_| {},
    );
    assert_eq!(fb_result(&receipts), vec![("not_observed", "wrong_job")]);

    // Not running, and the exit code is null: the process vanished.
    let receipts = chain(
        fb_status_op(
            "turn-awili-0",
            "i2",
            FB_QUERY,
            r#"{"job_id":"j1795920760_5da41e","running":false,"exit_code":null}"#,
        ),
        |_| {},
    );
    assert_eq!(
        fb_result(&receipts),
        vec![("not_observed", "unresolved_marks")]
    );
    assert_eq!(marks(&receipts), serde_json::json!(["exit_unknown"]));

    // Running and exited at once.
    let receipts = chain(
        fb_status_op(
            "turn-awili-0",
            "i2",
            FB_QUERY,
            r#"{"job_id":"j1795920760_5da41e","running":true,"exit_code":7}"#,
        ),
        |_| {},
    );
    assert_eq!(marks(&receipts), serde_json::json!(["running_with_exit"]));

    // Two different exit codes for one job.
    let receipts = chain(
        fb_status_op(
            "turn-awili-0",
            "i2",
            FB_QUERY,
            r#"{"job_id":"j1795920760_5da41e","running":false,"exit_code":0}"#,
        ),
        |_| {},
    );
    assert_eq!(
        fb_result(&receipts),
        vec![("not_observed", "late_contradiction")]
    );

    // A second launch in the same conversation.
    let receipts = chain(
        fb_dispatch(
            "turn-awili-0",
            "i2",
            "mcp:mac-shell",
            "run_job",
            FB_COMMAND,
            true,
            r#"{"job_id":"j1795920999_abcdef","spool_path":"/home/redacted/x.log"}"#,
        ),
        |_| {},
    );
    assert_eq!(
        fb_result(&receipts),
        vec![("not_observed", "multiple_launches")]
    );

    // A dispatch that started and never reported back (it may have been a
    // second launch).
    let receipts = chain(
        vec![
            fb_launch_op("turn-awili-0", "i2")[0].clone(),
            awili_engine_log::schema::LogRecordV1::DispatchStarted {
                intent_id: "i2".into(),
            },
        ],
        |_| {},
    );
    assert_eq!(
        marks(&receipts),
        serde_json::json!(["unfinalized_dispatch"])
    );

    // The exit never arrives: no receipt, the evidence waits (and would
    // expire, never pass).
    let mut body = fb_launch_op("turn-awili-0", "i0");
    body.extend(fb_status_op("turn-awili-0", "i1", FB_QUERY, FB_RUNNING));
    let (status, receipts) = fb_reconciled(&fb_turn("turn-awili-0", true, body), &["turn-awili-0"]);
    assert_eq!((status.payload_rows, receipts.len()), (2, 0));
}

// The consent boundary. A turn becomes eligible only once its `turn_opened`
// is durably in the journal:
//
// 1. capture ON — the turn's open fails to commit (the journal append
//    fails; the worker ends). No eligibility may exist for that turn number.
// 2. capture OFF — a new worker reuses the uncommitted turn number and
//    launches a job in it. That turn was never consented to.
// 3. capture ON again — the restart's reconciliation finds turn 0 closed in
//    the journal. It must not ingest it. Its own next turn (which polls the
//    job) IS eligible and is captured through the normal close path.
//
// So the store ends with the opted-in status alone and no launch.
#[test]
fn feedback_an_uncommitted_opt_in_turn_never_lends_its_number_to_an_opt_out_turn() {
    let dir = tempfile::tempdir().unwrap();
    let store_dir = dir.path().join("feedback");
    let turn_opens = |dir: &std::path::Path, turn: &str| {
        use awili_engine_log::storage::FileLog;
        let log =
            ExecutionLog::open(FileLog::open(dir.join("b2.jsonl")).unwrap(), "reader").unwrap();
        log.read_records()
            .unwrap()
            .0
            .iter()
            .filter(|r| {
                matches!(r, awili_engine_log::schema::LogRecordV1::TurnOpened { turn_id, .. }
                    if turn_id == turn)
            })
            .count()
    };

    // 1. Opted in; the open does not commit.
    let crashed = FbWorker::start_with_log_fault(
        dir.path(),
        Some(fb_capture(&store_dir, FB_T0)),
        vec![sse_text_final("never sent")],
        None,
        Some("turn_opened"),
    );
    crashed
        .cmd_tx
        .as_ref()
        .unwrap()
        .send(WorkCmd::Prompt {
            text: "start the job".into(),
            system: None,
        })
        .unwrap();
    loop {
        match crashed.events.recv_blocking().expect("worker alive") {
            WorkEvent::Failed(message) => {
                assert_eq!(message, crate::LOG_WRITE_FAILED);
                break;
            }
            WorkEvent::TurnComplete => panic!("the turn must not complete"),
            _ => {}
        }
    }
    crashed.stop();
    assert_eq!(
        turn_opens(dir.path(), "turn-awili-0"),
        0,
        "the open never committed"
    );
    if let Some(store) = awili_feedback::Store::open_existing(&store_dir).unwrap() {
        assert_eq!(
            store.status(FB_T0).unwrap().eligible_turns,
            0,
            "no eligibility for a turn whose open did not commit"
        );
    }

    // 2. Opted out; the same turn number, now really used.
    let shell = FbShell::answering(&[FB_RUNNING]);
    let off = FbWorker::start(
        dir.path(),
        None,
        vec![
            sse_tool_round("c1", "run_job", FB_COMMAND),
            sse_tool_round("c2", "job_status", FB_QUERY),
            sse_text_final("started"),
        ],
        Some(&shell),
    );
    assert_eq!(off.prompt("start the job").0, RunStatus::Completed);
    off.stop();
    assert_eq!(shell.launches(), 1);
    assert_eq!(
        turn_opens(dir.path(), "turn-awili-0"),
        1,
        "the opt-out turn reused the uncommitted number"
    );

    // 3. Opted in again: the restart reconciles nothing of turn 0.
    shell.then(&[FB_EXITED]);
    let on = FbWorker::start(
        dir.path(),
        Some(fb_capture(&store_dir, FB_T0 + 1_000)),
        vec![
            sse_tool_round("c3", "job_status", FB_QUERY),
            sse_text_final("exit 7"),
        ],
        Some(&shell),
    );
    {
        // Wait for the worker's start (its reconciliation precedes the
        // first prompt's turn) by running the opted-in turn.
        assert_eq!(on.prompt("did it finish?").0, RunStatus::Completed);
    }
    on.stop();
    assert_eq!(turn_opens(dir.path(), "turn-awili-1"), 1);

    let mut store = awili_feedback::Store::open(&store_dir).unwrap();
    let status = store.status(FB_T0 + 2_000).unwrap();
    assert_eq!(
        (status.payload_rows, status.eligible_turns),
        (1, 0),
        "only the opted-in turn's one status; nothing of the opt-out turn"
    );
    let report = store
        .drain(FB_T0 + 2_000, awili_feedback::DrainLimits::default())
        .unwrap();
    assert_eq!(
        fb_result(&report.receipts),
        vec![("not_observed", "status_without_launch")],
        "the opt-out launch is not in evidence"
    );
    // And a further opted-in restart still finds nothing to reconcile.
    drop(store);
    FbWorker::start(
        dir.path(),
        Some(fb_capture(&store_dir, FB_T0 + 3_000)),
        Vec::new(),
        None,
    )
    .stop();
    let mut store = awili_feedback::Store::open(&store_dir).unwrap();
    assert_eq!(store.status(FB_T0 + 4_000).unwrap().payload_rows, 0);
    assert!(store
        .drain(FB_T0 + 4_000, awili_feedback::DrainLimits::default())
        .unwrap()
        .receipts
        .is_empty());
    assert_eq!(store.receipts().unwrap().len(), 1);
}

// A worker that stops after a turn's open committed but before its
// eligibility was written leaves a committed turn that is never captured
// (fail closed): eligibility is the only way in, on the live close path and
// on the reconciled one.
#[test]
fn feedback_a_committed_turn_without_eligibility_is_never_ingested() {
    let mut body = fb_launch_op("turn-awili-0", "i0");
    body.extend(fb_status_op("turn-awili-0", "i1", FB_QUERY, FB_RUNNING));
    body.extend(fb_status_op("turn-awili-0", "i2", FB_QUERY, FB_EXITED));
    let records = fb_turn("turn-awili-0", true, body);
    // Reconciled path: eligibility exists for ANOTHER turn only.
    let (status, receipts) = fb_reconciled(&records, &["turn-awili-1"]);
    assert_eq!((status.payload_rows, status.eligible_turns), (0, 1));
    assert!(receipts.is_empty());

    // Live close path: the seam's hook is what writes eligibility. A host
    // that is never told the open committed captures nothing at the close.
    let dir = tempfile::tempdir().unwrap();
    let store_dir = dir.path().join("feedback");
    let mut capturer = crate::feedback_capture::Capturer::new(fb_capture(&store_dir, FB_T0));
    capturer.turn_ended("turn-awili-0", || Some(records.clone()));
    let store = awili_feedback::Store::open(&store_dir).unwrap();
    assert_eq!(store.status(FB_T0).unwrap().payload_rows, 0);
    drop(store);
    // Told without a generation snapshot from before the turn, still not.
    capturer.turn_open_committed("turn-awili-0");
    capturer.turn_ended("turn-awili-0", || Some(records.clone()));
    let store = awili_feedback::Store::open(&store_dir).unwrap();
    assert_eq!(store.status(FB_T0).unwrap().payload_rows, 0);
    assert_eq!(store.status(FB_T0).unwrap().eligible_turns, 0);
    drop(store);
    // Snapshotted before the turn and told its open committed, it does.
    capturer.before_turn(|| None);
    capturer.turn_open_committed("turn-awili-0");
    capturer.turn_ended("turn-awili-0", || Some(records.clone()));
    let store = awili_feedback::Store::open(&store_dir).unwrap();
    assert_eq!(store.status(FB_T0).unwrap().payload_rows, 3);
}

// Capture order through real SQLite contention. Turn A (launch, running)
// closes while another connection holds the store: its capture fails, and
// so does turn B's pre-turn reconciliation. B (the exit) then runs and
// closes with the store free again. B's close must not be written ahead of
// A: from its one read of the journal the close hook captures A, then B.
// Each blocked call gives up after the store's short busy timeout.
#[test]
fn feedback_capture_order_survives_store_contention() {
    let mut a = fb_launch_op("turn-awili-0", "i0");
    a.extend(fb_status_op("turn-awili-0", "i1", FB_QUERY, FB_RUNNING));
    let after_a = fb_turn("turn-awili-0", true, a);
    let mut after_b = after_a.clone();
    after_b.extend(fb_turn(
        "turn-awili-1",
        true,
        fb_status_op("turn-awili-1", "i2", FB_QUERY, FB_EXITED),
    ));
    let counts = |store_dir: &std::path::Path| {
        let status = awili_feedback::Store::open(store_dir)
            .unwrap()
            .status(FB_T0)
            .unwrap();
        (status.payload_rows, status.eligible_turns)
    };
    let hold = |store_dir: &std::path::Path| {
        let blocker = rusqlite::Connection::open(store_dir.join(awili_feedback::DB_FILE)).unwrap();
        blocker.execute_batch("BEGIN EXCLUSIVE").unwrap();
        blocker
    };

    let dir = tempfile::tempdir().unwrap();
    let store_dir = dir.path().join("feedback");
    let mut capturer = crate::feedback_capture::Capturer::new(fb_capture(&store_dir, FB_T0));
    // Turn A opens (eligible) and closes while the store is held.
    capturer.before_turn(|| None);
    capturer.turn_open_committed("turn-awili-0");
    let blocker = hold(&store_dir);
    let blocked_from = Instant::now();
    capturer.turn_ended("turn-awili-0", || Some(after_a.clone()));
    // Turn B's pre-turn pass cannot get in either (nor read a generation:
    // the one read before turn A stands).
    capturer.before_turn(|| Some(after_a.clone()));
    assert!(
        blocked_from.elapsed() < Duration::from_secs(5),
        "a blocked capture gives up; it never holds the worker"
    );
    blocker.execute_batch("COMMIT").unwrap();
    drop(blocker);
    assert_eq!(
        counts(&store_dir),
        (0, 1),
        "A is closed, eligible, not captured"
    );

    // Turn B opens and closes with the store free.
    capturer.turn_open_committed("turn-awili-1");
    capturer.turn_ended("turn-awili-1", || Some(after_b.clone()));
    assert_eq!(counts(&store_dir), (3, 0), "A's rows, then B's");
    let mut store = awili_feedback::Store::open(&store_dir).unwrap();
    let report = store
        .drain(FB_T0 + 1, awili_feedback::DrainLimits::default())
        .unwrap();
    assert_eq!(
        fb_result(&report.receipts),
        vec![("observed", "launch_running_exit")],
        "the exit was not captured ahead of its launch"
    );
    assert_eq!(report.receipts[0].facts["exit_code"], 7);
    assert_eq!(report.receipts[0].facts["turns"], 2);

    // The same, with the store still held when B closes: nothing of B is
    // written while A waits. Both stay eligible, and the next worker's start
    // takes them in order.
    let dir = tempfile::tempdir().unwrap();
    let store_dir = dir.path().join("feedback");
    let mut capturer = crate::feedback_capture::Capturer::new(fb_capture(&store_dir, FB_T0));
    capturer.before_turn(|| None);
    capturer.turn_open_committed("turn-awili-0");
    let blocker = hold(&store_dir);
    capturer.turn_ended("turn-awili-0", || Some(after_a.clone()));
    blocker.execute_batch("COMMIT").unwrap();
    capturer.before_turn(|| None);
    capturer.turn_open_committed("turn-awili-1");
    blocker.execute_batch("BEGIN EXCLUSIVE").unwrap();
    capturer.turn_ended("turn-awili-1", || Some(after_b.clone()));
    blocker.execute_batch("COMMIT").unwrap();
    drop(blocker);
    assert_eq!(
        counts(&store_dir),
        (0, 2),
        "neither is written out of order"
    );
    let mut restarted = crate::feedback_capture::Capturer::new(fb_capture(&store_dir, FB_T0 + 5));
    restarted.worker_started(&after_b);
    assert_eq!(counts(&store_dir), (3, 0));
    let mut store = awili_feedback::Store::open(&store_dir).unwrap();
    let report = store
        .drain(FB_T0 + 6, awili_feedback::DrainLimits::default())
        .unwrap();
    assert_eq!(
        fb_result(&report.receipts),
        vec![("observed", "launch_running_exit")]
    );

    // An older eligible turn that never closed holds nothing back.
    let dir = tempfile::tempdir().unwrap();
    let store_dir = dir.path().join("feedback");
    let mut capturer = crate::feedback_capture::Capturer::new(fb_capture(&store_dir, FB_T0));
    capturer.before_turn(|| None);
    capturer.turn_open_committed("turn-awili-crashed");
    capturer.turn_open_committed("turn-awili-0");
    capturer.turn_ended("turn-awili-0", || Some(after_a.clone()));
    assert_eq!(counts(&store_dir), (2, 1));
}

// The owner purges after a turn's generation was snapshotted and before its
// open commits to the journal (or in the instant after): that turn was open
// across the purge and is not eligible in the new generation. The next turn
// is.
#[test]
fn feedback_a_purge_between_the_snapshot_and_the_open_commit_leaves_the_turn_out() {
    let mut body = fb_launch_op("turn-awili-0", "i0");
    body.extend(fb_status_op("turn-awili-0", "i1", FB_QUERY, FB_RUNNING));
    let mut records = fb_turn("turn-awili-0", true, body);
    let dir = tempfile::tempdir().unwrap();
    let store_dir = dir.path().join("feedback");
    let status = |at: i64| {
        awili_feedback::Store::open(&store_dir)
            .unwrap()
            .status(at)
            .unwrap()
    };
    let mut capturer = crate::feedback_capture::Capturer::new(fb_capture(&store_dir, FB_T0));

    capturer.before_turn(|| None);
    awili_feedback::Store::open(&store_dir)
        .unwrap()
        .purge()
        .unwrap();
    capturer.turn_open_committed("turn-awili-0");
    assert_eq!(status(FB_T0).eligible_turns, 0, "open across the purge");
    capturer.turn_ended("turn-awili-0", || Some(records.clone()));
    assert_eq!(status(FB_T0).payload_rows, 0);

    // The next turn starts after the purge: it snapshots the new generation
    // and is captured. The purged turn is not reconciled back with it.
    capturer.before_turn(|| Some(records.clone()));
    capturer.turn_open_committed("turn-awili-1");
    assert_eq!(status(FB_T0).eligible_turns, 1);
    records.extend(fb_turn(
        "turn-awili-1",
        true,
        fb_status_op("turn-awili-1", "i2", FB_QUERY, FB_EXITED),
    ));
    capturer.turn_ended("turn-awili-1", || Some(records.clone()));
    let after = status(FB_T0);
    assert_eq!(
        (after.payload_rows, after.eligible_turns, after.purges),
        (1, 0, 1)
    );
}

// A capture that cannot work changes nothing about the turn: here the
// "folder" is a file, so the store can never open.
#[test]
fn feedback_capture_failure_never_changes_the_turn() {
    let dir = tempfile::tempdir().unwrap();
    let blocked = dir.path().join("not-a-folder");
    std::fs::write(&blocked, b"x").unwrap();
    for store_dir in [
        blocked.clone(),
        std::path::PathBuf::from("relative/feedback"),
    ] {
        let worker = FbWorker::start(
            dir.path(),
            Some(crate::FeedbackCapture::new(&store_dir, FB_CONV)),
            vec![sse_text_final("fine")],
            None,
        );
        let (status, output) = worker.prompt("hello");
        assert_eq!(status, RunStatus::Completed);
        assert_eq!(output.as_deref(), Some("fine"));
        worker.stop();
    }
    assert_eq!(std::fs::read(&blocked).unwrap(), b"x");
    assert!(!std::path::Path::new("relative/feedback").exists());
}

// A purge while a turn is open: the turn was eligible when it started, but
// its close after the purge stores nothing, and a later restart reconciles
// nothing back.
#[test]
fn feedback_a_purge_is_not_undone_by_a_turn_that_was_already_open() {
    let dir = tempfile::tempdir().unwrap();
    let store_dir = dir.path().join("feedback");
    let shell = FbShell::answering(&[FB_RUNNING]);
    let worker = FbWorker::start(
        dir.path(),
        Some(fb_capture(&store_dir, FB_T0)),
        vec![
            sse_tool_round("c1", "run_job", FB_COMMAND),
            sse_tool_round("c2", "job_status", FB_QUERY),
            sse_text_final("running"),
        ],
        Some(&shell),
    );
    // The turn runs up to its first approval card and waits there, open.
    let cmd_tx = worker.cmd_tx.as_ref().unwrap();
    cmd_tx
        .send(WorkCmd::Prompt {
            text: "start it".into(),
            system: None,
        })
        .unwrap();
    let first_card = loop {
        if let WorkEvent::ApprovalRequested { approval_id, .. } =
            worker.events.recv_blocking().expect("worker alive")
        {
            break approval_id;
        }
    };
    let mut store = awili_feedback::Store::open(&store_dir).unwrap();
    assert_eq!(
        store.status(FB_T0).unwrap().eligible_turns,
        1,
        "eligible since it opened"
    );
    let purged = store.purge().unwrap();
    assert_eq!(purged.eligible_turns, 1);
    drop(store);

    // The turn goes on and closes normally.
    cmd_tx
        .send(WorkCmd::Approval {
            id: first_card,
            choice: "once".into(),
        })
        .unwrap();
    let mut status = None;
    loop {
        match worker.events.recv_blocking().expect("worker alive") {
            WorkEvent::ApprovalRequested { approval_id, .. } => cmd_tx
                .send(WorkCmd::Approval {
                    id: approval_id,
                    choice: "once".into(),
                })
                .unwrap(),
            WorkEvent::TurnCompleted { status: s, .. } => status = Some(s),
            WorkEvent::TurnComplete => break,
            WorkEvent::Failed(m) => panic!("worker failed: {m}"),
            _ => {}
        }
    }
    assert_eq!(status, Some(RunStatus::Completed));
    worker.stop();
    assert_eq!(shell.launches(), 1);

    // A new worker over the same journal (which holds the closed turn).
    FbWorker::start(
        dir.path(),
        Some(fb_capture(&store_dir, FB_T0 + 5_000)),
        Vec::new(),
        None,
    )
    .stop();
    let mut store = awili_feedback::Store::open(&store_dir).unwrap();
    let status = store.status(FB_T0 + 6_000).unwrap();
    assert_eq!(
        (status.payload_rows, status.eligible_turns, status.purges),
        (0, 0, 1)
    );
    assert!(store
        .drain(FB_T0 + 6_000, awili_feedback::DrainLimits::default())
        .unwrap()
        .receipts
        .is_empty());
    assert!(store.receipts().unwrap().is_empty());
}
