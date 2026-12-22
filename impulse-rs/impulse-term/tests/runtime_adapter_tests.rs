//! The PTY runtime adapter against real PTYs running `/bin/sh` stubs
//! (ADR-0025 rules 4 and 5). No agent CLI is launched.
//!
//! Every wait polls with a generous bound instead of sleeping a fixed time, so
//! a slow CI runner only makes the tests slower, not flaky.
#![cfg(unix)]

use std::sync::mpsc::RecvTimeoutError;
use std::time::{Duration, Instant};

use impulse_ops::agent_registry::AgentPlatformId;
use impulse_ops::runtime_adapter::{
    LaunchSpec, OptionalOperation, RuntimeAdapter, RuntimeAdapterError, RuntimeEvent,
    RuntimeEventReceiver, RuntimeExit, RuntimeInstanceId, RuntimeSize, RuntimeStatus,
    RuntimeTermination, RuntimeTransport,
};
use impulse_term::PtyRuntimeAdapter;

const WAIT: Duration = Duration::from_secs(20);

fn adapter() -> PtyRuntimeAdapter {
    PtyRuntimeAdapter::new(AgentPlatformId::try_new("shell").unwrap())
}

fn sh(script: &str) -> LaunchSpec {
    let mut spec = LaunchSpec::new("/bin/sh", RuntimeSize { rows: 24, cols: 80 });
    spec.args = vec!["-c".to_string(), script.to_string()];
    spec
}

/// Collects a stream's events and the text of its output.
struct Observed {
    receiver: RuntimeEventReceiver,
    events: Vec<RuntimeEvent>,
    output: String,
}

impl Observed {
    fn new(receiver: RuntimeEventReceiver) -> Self {
        Self {
            receiver,
            events: Vec::new(),
            output: String::new(),
        }
    }

    fn record(&mut self, event: RuntimeEvent) {
        if let RuntimeEvent::Output { bytes } = &event {
            self.output.push_str(&String::from_utf8_lossy(bytes));
        }
        self.events.push(event);
    }

    /// Receive until `done` holds or [`WAIT`] passes.
    fn until(&mut self, what: &str, done: impl Fn(&Self) -> bool) {
        let deadline = Instant::now() + WAIT;
        while !done(self) {
            let left = deadline.saturating_duration_since(Instant::now());
            match self.receiver.recv_timeout(left) {
                Ok(event) => self.record(event),
                Err(error) => panic!(
                    "waiting for {what}: {error:?}; output so far: {:?}",
                    self.output
                ),
            }
        }
    }

    fn until_output(&mut self, needle: &str) {
        self.until(&format!("output {needle:?}"), |seen| {
            seen.output.contains(needle)
        });
    }

    fn until_exited(&mut self) -> RuntimeExit {
        self.until("Exited", |seen| {
            matches!(seen.events.last(), Some(RuntimeEvent::Exited(_)))
        });
        match self.events.last() {
            Some(RuntimeEvent::Exited(exit)) => exit.clone(),
            _ => unreachable!(),
        }
    }

    /// Output bytes delivered, and the chunks and bytes reported dropped.
    fn output_accounting(&self) -> (u64, u64, u64) {
        let mut delivered = 0;
        let (mut dropped_chunks, mut dropped_bytes) = (0, 0);
        for event in &self.events {
            match event {
                RuntimeEvent::Output { bytes } => delivered += bytes.len() as u64,
                RuntimeEvent::OutputDropped { chunks, bytes } => {
                    assert!(*chunks > 0 && *bytes > 0, "empty marker {event:?}");
                    dropped_chunks += chunks;
                    dropped_bytes += bytes;
                }
                _ => {}
            }
        }
        (delivered, dropped_chunks, dropped_bytes)
    }

    /// `Started` first, `Exited` last, and only output in between.
    fn assert_shape(&self) {
        assert!(
            matches!(self.events.first(), Some(RuntimeEvent::Started { .. })),
            "the first event must be Started, got {:?}",
            self.events.first()
        );
        assert!(matches!(self.events.last(), Some(RuntimeEvent::Exited(_))));
        let middle = &self.events[1..self.events.len() - 1];
        assert!(
            middle.iter().all(|event| matches!(
                event,
                RuntimeEvent::Output { .. } | RuntimeEvent::OutputDropped { .. }
            )),
            "only output between Started and Exited"
        );
        // Markers are coalesced: two never follow each other.
        assert!(!middle.windows(2).any(|pair| matches!(
            pair,
            [
                RuntimeEvent::OutputDropped { .. },
                RuntimeEvent::OutputDropped { .. }
            ]
        )));
    }

    /// The stream ends after `Exited`: nothing else arrives.
    fn assert_ends(&self) {
        match self.receiver.recv_timeout(WAIT) {
            Err(RecvTimeoutError::Disconnected) => {}
            other => panic!("expected the stream to end after Exited, got {other:?}"),
        }
    }
}

#[test]
fn describe_reports_a_pty_runtime_with_no_optional_operations() {
    let adapter = adapter();
    let descriptor = adapter.describe();
    assert_eq!(descriptor.platform.as_str(), "shell");
    assert_eq!(descriptor.transport, RuntimeTransport::Pty);
    assert_eq!(descriptor.version, None);
    assert!(descriptor.optional_operations.is_empty());
    let id = RuntimeInstanceId::try_new("not-launched").unwrap();
    assert_eq!(
        adapter.resume(&id),
        Err(RuntimeAdapterError::Unsupported(OptionalOperation::Resume))
    );
}

#[test]
fn launch_write_resize_observe_and_exit() {
    let adapter = adapter();
    let mut spec = sh(r#"printf 'ready:%s\n' "$ADAPTER_PROBE"
read -r line
printf 'got:%s\n' "$line"
read -r _
printf 'size:%s\n' "$(stty size)"
exit 3"#);
    spec.env.insert("ADAPTER_PROBE".into(), "on".into());
    let id = adapter.launch(spec).expect("launch sh");
    let mut seen = Observed::new(adapter.observe(&id).expect("observe"));
    assert!(matches!(
        adapter.observe(&id),
        Err(RuntimeAdapterError::AlreadyObserved(_))
    ));

    seen.until_output("ready:on");
    let pid = match seen.events.first() {
        Some(RuntimeEvent::Started { pid }) => *pid,
        other => panic!("the first event must be Started, got {other:?}"),
    };
    assert!(pid.is_some());
    assert_eq!(adapter.status(&id).unwrap(), RuntimeStatus::Running { pid });

    adapter.write_input(&id, b"hello\n").expect("write");
    seen.until_output("got:hello");

    adapter
        .resize(
            &id,
            RuntimeSize {
                rows: 40,
                cols: 100,
            },
        )
        .expect("resize");
    adapter.write_input(&id, b"\n").expect("write");
    seen.until_output("size:40 100");

    let exit = seen.until_exited();
    assert_eq!(
        exit,
        RuntimeExit {
            code: Some(3),
            signal: None
        }
    );
    seen.assert_ends();
    assert_eq!(adapter.status(&id).unwrap(), RuntimeStatus::Exited(exit));
    assert_eq!(
        RuntimeStatus::from_events(&seen.events),
        adapter.status(&id).unwrap(),
        "status is the fold of the observed events"
    );
    assert_eq!(
        adapter.terminate(&id, Duration::from_secs(1)).unwrap(),
        RuntimeTermination::AlreadyExited
    );
}

#[test]
fn terminate_is_graceful_when_the_runtime_honours_sigterm() {
    let adapter = adapter();
    let id = adapter
        .launch(sh("echo ready; while read -r line; do :; done"))
        .expect("launch sh");
    let mut seen = Observed::new(adapter.observe(&id).expect("observe"));
    seen.until_output("ready");

    assert_eq!(
        adapter.terminate(&id, WAIT).expect("terminate"),
        RuntimeTermination::Graceful
    );
    let exit = seen.until_exited();
    assert_eq!(exit.code, None);
    assert!(exit.signal.is_some(), "{exit:?}");
    seen.assert_ends();
}

#[test]
fn terminate_forces_a_runtime_that_ignores_sigterm_after_the_grace_period() {
    let adapter = adapter();
    let id = adapter
        .launch(sh(
            "trap '' TERM; echo ready; while read -r line; do :; done",
        ))
        .expect("launch sh");
    let mut seen = Observed::new(adapter.observe(&id).expect("observe"));
    // The trap is installed before `ready` is printed.
    seen.until_output("ready");

    let grace = Duration::from_millis(300);
    let started = Instant::now();
    assert_eq!(
        adapter.terminate(&id, grace).expect("terminate"),
        RuntimeTermination::Forced
    );
    assert!(
        started.elapsed() >= grace,
        "SIGKILL must wait for the grace period"
    );
    let exit = seen.until_exited();
    assert_eq!(exit.code, None);
    assert!(exit.signal.is_some(), "{exit:?}");
    assert!(adapter.status(&id).unwrap().is_exited());
    seen.assert_ends();
}

#[test]
fn status_is_kept_without_an_observer() {
    let adapter = adapter();
    let id = adapter.launch(sh("exit 0")).expect("launch sh");
    let deadline = Instant::now() + WAIT;
    while !adapter.status(&id).unwrap().is_exited() {
        assert!(Instant::now() < deadline, "no exit within {WAIT:?}");
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(
        adapter.status(&id).unwrap(),
        RuntimeStatus::Exited(RuntimeExit {
            code: Some(0),
            signal: None
        })
    );
    // The stream was buffered all along and can still be taken.
    let mut seen = Observed::new(adapter.observe(&id).unwrap());
    seen.until_exited();
    seen.assert_shape();
    assert_eq!(seen.output_accounting().1, 0, "nothing was dropped");
}

/// Wait until `status` reads `Exited`.
fn until_status_exited(adapter: &PtyRuntimeAdapter, id: &RuntimeInstanceId) -> RuntimeExit {
    let deadline = Instant::now() + WAIT;
    loop {
        if let RuntimeStatus::Exited(exit) = adapter.status(id).unwrap() {
            return exit;
        }
        assert!(Instant::now() < deadline, "no exit within {WAIT:?}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// About 60 KiB in 2000 separate writes: far more than a four-event queue
/// holds, however the reads split it (a read takes at most 4 KiB).
const FLOOD: &str = r#"i=0
while [ "$i" -lt 2000 ]; do
  echo "flood line $i ........................"
  i=$((i + 1))
done
echo flood-done"#;

#[test]
fn an_unobserved_instance_that_floods_its_output_still_exits_and_a_late_observer_sees_the_loss() {
    let adapter = adapter().with_event_buffer(4);
    let id = adapter.launch(sh(FLOOD)).expect("launch sh");
    // Nobody reads. The child must still be able to finish.
    let exit = until_status_exited(&adapter, &id);
    assert_eq!(
        exit,
        RuntimeExit {
            code: Some(0),
            signal: None
        }
    );
    assert_eq!(
        adapter.terminate(&id, Duration::from_secs(1)).unwrap(),
        RuntimeTermination::AlreadyExited
    );

    let mut seen = Observed::new(adapter.observe(&id).unwrap());
    assert_eq!(seen.until_exited(), exit);
    seen.assert_ends();
    seen.assert_shape();
    let (delivered, dropped_chunks, dropped_bytes) = seen.output_accounting();
    assert!(
        dropped_chunks > 0,
        "a four-event queue cannot hold the flood"
    );
    // Every byte the terminal read was either delivered or counted.
    let read = adapter.backend(&id).unwrap().output_bytes();
    assert_eq!(delivered + dropped_bytes, read);
    assert!(read > 50_000, "{read}");
}

#[test]
fn an_unobserved_instance_flooding_forever_can_be_terminated_and_reports_exited() {
    let adapter = adapter().with_event_buffer(4);
    let id = adapter
        .launch(sh("while :; do echo spam spam spam spam; done"))
        .expect("launch sh");
    // Let it overflow the queue well before terminating.
    let backend = adapter.backend(&id).unwrap();
    let deadline = Instant::now() + WAIT;
    while backend.output_bytes() < 100_000 {
        assert!(Instant::now() < deadline, "the unobserved child stalled");
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(matches!(
        adapter.status(&id).unwrap(),
        RuntimeStatus::Running { .. }
    ));

    assert_eq!(
        adapter.terminate(&id, WAIT).expect("terminate"),
        RuntimeTermination::Graceful
    );
    let exit = until_status_exited(&adapter, &id);
    assert_eq!(exit.code, None);
    assert!(exit.signal.is_some(), "{exit:?}");

    let mut seen = Observed::new(adapter.observe(&id).unwrap());
    assert_eq!(seen.until_exited(), exit);
    seen.assert_ends();
    seen.assert_shape();
    assert!(seen.output_accounting().1 > 0, "a marker reports the loss");
}

#[test]
fn an_observed_instance_loses_no_output_even_with_a_tiny_queue() {
    let adapter = adapter().with_event_buffer(4);
    // The flood waits for a line, so it starts only once the stream is taken.
    let id = adapter
        .launch(sh(&format!("read -r _\n{FLOOD}")))
        .expect("launch sh");
    let mut seen = Observed::new(adapter.observe(&id).unwrap());
    adapter.write_input(&id, b"\n").expect("write");
    // Read late, so the queue is full while the child writes.
    std::thread::sleep(Duration::from_millis(200));
    seen.until_exited();
    seen.assert_ends();
    seen.assert_shape();
    let (delivered, dropped_chunks, _) = seen.output_accounting();
    assert_eq!(dropped_chunks, 0, "an observed stream drops nothing");
    assert_eq!(delivered, adapter.backend(&id).unwrap().output_bytes());
    assert_eq!(seen.output.matches("flood line ").count(), 2000);
    assert!(seen.output.contains("flood-done"));
}

#[test]
fn launch_refuses_bad_specs_and_missing_working_directories() {
    let adapter = adapter();
    let mut forbidden = sh("true");
    forbidden
        .env
        .insert("IMPULSE_OPERATOR_CAPABILITY".into(), "x".into());
    assert!(matches!(
        adapter.launch(forbidden),
        Err(RuntimeAdapterError::InvalidLaunchSpec(_))
    ));

    let mut missing = sh("true");
    missing.cwd = Some("/nonexistent/impulse-runtime-adapter-test".into());
    assert!(matches!(
        adapter.launch(missing),
        Err(RuntimeAdapterError::LaunchFailed(_))
    ));
}

#[test]
fn unknown_and_released_instances_are_refused() {
    let adapter = adapter();
    let unknown = RuntimeInstanceId::try_new("pty-unknown").unwrap();
    assert!(matches!(
        adapter.write_input(&unknown, b"x"),
        Err(RuntimeAdapterError::UnknownInstance(_))
    ));
    assert!(matches!(
        adapter.status(&unknown),
        Err(RuntimeAdapterError::UnknownInstance(_))
    ));

    let id = adapter
        .launch(sh("echo ready; while read -r line; do :; done"))
        .expect("launch sh");
    let backend = adapter.backend(&id).expect("backend");
    assert!(adapter.release(&id));
    assert!(!adapter.release(&id));
    assert!(matches!(
        adapter.resize(&id, RuntimeSize { rows: 10, cols: 10 }),
        Err(RuntimeAdapterError::UnknownInstance(_))
    ));
    // The caller's handle kept the backend alive; terminating through it
    // still works after the release.
    assert!(backend.is_alive());
    backend.kill().expect("kill the released child");
    assert!(!backend.is_alive());
}

// ---------------------------------------------------------------------------
// Version probe (ADR-0025 rule 7). Stub programs only, each bounded.

use impulse_ops::capability_evidence::{lowered_requirements, run_probe, ProbeOutcome};
use impulse_ops::role_assignment::{
    AgentRoleId, CapabilityCompatibility, EnforcementStrength, RoleCompatibility,
    RuntimeCapabilityId,
};
use impulse_ops::runtime_adapter::OperationSupport;

const PROBE_TIMEOUT: Duration = Duration::from_secs(10);

fn probing(args: &[&str], timeout: Duration) -> PtyRuntimeAdapter {
    adapter().with_version_probe(args.iter().map(|arg| arg.to_string()).collect(), timeout)
}

fn now() -> String {
    "2026-12-22T00:00:00+00:00".to_string()
}

fn failure_reason(adapter: &PtyRuntimeAdapter, spec: &LaunchSpec) -> String {
    let evidence = adapter.probe(spec).expect("probe failures are evidence");
    evidence.validate().unwrap();
    assert_eq!(evidence.version, None);
    assert!(evidence.observations.is_empty());
    match evidence.outcome {
        ProbeOutcome::Failed { reason } => reason,
        other => panic!("expected a failed probe, got {other:?}"),
    }
}

#[test]
fn an_unconfigured_adapter_declares_no_probe_and_records_unavailable() {
    let adapter = adapter();
    assert_eq!(
        adapter.probe(&sh("echo 1.0")),
        Err(RuntimeAdapterError::Unsupported(OptionalOperation::Probe))
    );
    let evidence = run_probe(&adapter, &sh("echo 1.0"), &now);
    assert_eq!(evidence.outcome, ProbeOutcome::Unavailable);
}

#[test]
fn the_version_probe_reads_the_first_nonblank_line_and_observes_no_levels() {
    let adapter = probing(
        &["-c", "printf '\\n  stub-cli 1.2.3 \\nsecond line\\n'"],
        PROBE_TIMEOUT,
    );
    let descriptor = adapter.describe();
    assert_eq!(
        descriptor.support_for(OptionalOperation::Probe),
        Some(OperationSupport::Native)
    );
    descriptor.validate().unwrap();
    let started = Instant::now();
    let evidence = adapter.probe(&sh("ignored by the probe")).unwrap();
    assert!(started.elapsed() < PROBE_TIMEOUT);
    evidence.validate().unwrap();
    assert_eq!(evidence.outcome, ProbeOutcome::Ok);
    assert_eq!(evidence.version.as_deref(), Some("stub-cli 1.2.3"));
    assert!(
        evidence.observations.is_empty(),
        "a version probe observes no level"
    );
    assert_eq!(evidence.platform.as_str(), "shell");

    // Its evidence lowers nothing and raises nothing.
    let role = RoleCompatibility {
        platform: AgentPlatformId::try_new("shell").unwrap(),
        role: AgentRoleId::try_new("builder").unwrap(),
        checks: vec![CapabilityCompatibility {
            capability: RuntimeCapabilityId::try_new("workspace.target").unwrap(),
            required: EnforcementStrength::Mediated,
            available: EnforcementStrength::Mediated,
            mandatory: true,
        }],
    };
    assert!(lowered_requirements(&role, &evidence).is_empty());
    assert_eq!(
        evidence.effective_level(
            &RuntimeCapabilityId::try_new("workspace.target").unwrap(),
            EnforcementStrength::Advisory
        ),
        EnforcementStrength::Advisory
    );
}

#[test]
fn the_version_probe_times_out_within_its_bound_and_lowers_nothing() {
    let adapter = probing(&["-c", "sleep 30"], Duration::from_millis(300));
    let started = Instant::now();
    let reason = failure_reason(&adapter, &sh(""));
    assert!(reason.contains("timed out"), "{reason}");
    assert!(
        started.elapsed() < Duration::from_secs(10),
        "took {:?}",
        started.elapsed()
    );
}

/// Whether `pid` has ended: no such process, or only a zombie waiting for
/// whichever process adopted it to reap it.
fn process_ended(pid: i32) -> bool {
    let output = std::process::Command::new("ps")
        .args(["-o", "stat=", "-p", &pid.to_string()])
        .output()
        .expect("run ps");
    let stat = String::from_utf8_lossy(&output.stdout);
    let stat = stat.trim();
    stat.is_empty() || stat.starts_with('Z')
}

#[test]
fn the_version_probe_keeps_its_version_and_ends_a_background_child_holding_stdout() {
    let pid_file = std::env::temp_dir().join(format!(
        "impulse-probe-background-{}-{:?}",
        std::process::id(),
        Instant::now()
    ));
    // Prints the version, leaves a background `sleep` holding stdout open,
    // and exits successfully at once.
    let script = format!(
        "echo 'stub-cli 4.5.6'; sleep 30 & echo $! > '{}'; exit 0",
        pid_file.display()
    );
    let started = Instant::now();
    let evidence = probing(&["-c", &script], PROBE_TIMEOUT)
        .probe(&sh("ignored by the probe"))
        .unwrap();
    let elapsed = started.elapsed();
    let pid: i32 = std::fs::read_to_string(&pid_file)
        .expect("the stub wrote its background pid")
        .trim()
        .parse()
        .expect("a pid");
    let _ = std::fs::remove_file(&pid_file);

    let deadline = Instant::now() + WAIT;
    while !process_ended(pid) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    let ended = process_ended(pid);
    if !ended {
        // Do not leave it behind when the assertion below fails.
        let _ = std::process::Command::new("kill")
            .args(["-9", &pid.to_string()])
            .status();
    }

    assert_eq!(evidence.outcome, ProbeOutcome::Ok, "{evidence:?}");
    assert_eq!(evidence.version.as_deref(), Some("stub-cli 4.5.6"));
    assert!(
        elapsed < Duration::from_secs(5),
        "the version waited on the background child: {elapsed:?}"
    );
    assert!(ended, "the background child outlived the probe");
}

#[test]
fn the_version_probe_records_nonzero_exits_silence_and_missing_programs_as_failures() {
    let reason = failure_reason(
        &probing(&["-c", "echo 9.9; exit 3"], PROBE_TIMEOUT),
        &sh(""),
    );
    assert!(reason.contains("exited with status 3"), "{reason}");
    let reason = failure_reason(&probing(&["-c", "true"], PROBE_TIMEOUT), &sh(""));
    assert!(reason.contains("printed no version"), "{reason}");
    let missing = LaunchSpec::new(
        "/nonexistent/impulse-probe-stub",
        RuntimeSize { rows: 24, cols: 80 },
    );
    let reason = failure_reason(&probing(&["--version"], PROBE_TIMEOUT), &missing);
    assert!(reason.contains("could not start"), "{reason}");
    let mut no_dir = sh("");
    no_dir.cwd = Some("/nonexistent/impulse-probe-dir".into());
    let reason = failure_reason(&probing(&["-c", "echo 1"], PROBE_TIMEOUT), &no_dir);
    assert!(reason.contains("working directory"), "{reason}");
}

#[test]
fn the_version_probe_runs_no_shell_and_refuses_the_forbidden_key() {
    // Arguments reach the program verbatim: nothing expands `$HOME` or `;`.
    let echo = LaunchSpec::new("/bin/echo", RuntimeSize { rows: 24, cols: 80 });
    let evidence = probing(&["$HOME;", "`id`"], PROBE_TIMEOUT)
        .probe(&echo)
        .unwrap();
    assert_eq!(evidence.version.as_deref(), Some("$HOME; `id`"));

    // The `IMPULSE_*` scrub and the overlay are checked in
    // `tests/runtime_adapter_probe_env.rs`, a binary of its own: that test
    // sets a process-wide variable, which would race the tests here.

    // The forbidden key is refused before anything runs.
    let mut forbidden = sh("");
    forbidden.env.insert(
        impulse_ops::runtime_adapter::FORBIDDEN_LAUNCH_ENV_KEY.to_string(),
        "x".to_string(),
    );
    assert!(matches!(
        probing(&["-c", "echo 1"], PROBE_TIMEOUT).probe(&forbidden),
        Err(RuntimeAdapterError::InvalidLaunchSpec(_))
    ));
}
