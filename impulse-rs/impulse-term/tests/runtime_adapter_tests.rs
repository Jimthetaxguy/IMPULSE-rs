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
    assert!(matches!(
        seen.events.first(),
        Some(RuntimeEvent::Started { .. })
    ));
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
