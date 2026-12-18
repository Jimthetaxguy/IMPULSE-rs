#![cfg(unix)]

//! Real-process proof for the daemon-owned Builder claim and verification path.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::Duration;

use impulse_ops::agent_registry::{AgentPlatformId, AgentRegistry};
use impulse_ops::governed_task::{
    GovernedActor, GovernedActorKind, GovernedCommandEvidence, GovernedRequestId,
    GovernedReviewState, GovernedSupervisorReviewRequest, GovernedTaskMutation,
    GovernedTaskMutationRequest, GovernedTaskRegistration, GovernedTaskRun,
    GovernedVerificationInput, GovernedVerificationOutcome, GovernedVerificationProfile,
    OperatorDecisionInput, OperatorDecisionKind, SupervisorVerdictInput, SupervisorVerdictKind,
    WorkerCompletionClaimInput,
};
use impulse_ops::memory_candidate::{AcceptedRunSourceAssurance, MemoryCandidateStatus};
use impulse_ops::memory_wiring::{MemoryCandidateDecisionInput, MemoryCandidateDecisionKind};
use impulse_ops::role_assignment::canonical_governed_builder_assignment;
use impulse_ops::ProjectOpsSnapshot;
use impulse_rs::client::DaemonClient;
use impulse_rs::daemon::{DaemonRequest, DaemonResponse};
use serde::de::DeserializeOwned;

const IMPULSE_BIN: &str = env!("CARGO_BIN_EXE_impulse-rs");

struct DaemonGuard {
    child: Option<Child>,
}

impl DaemonGuard {
    fn stop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

impl Drop for DaemonGuard {
    fn drop(&mut self) {
        self.stop();
    }
}

fn run_git(root: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(args)
        .output()
        .expect("Git command must launch");
    assert!(output.status.success(), "git {args:?} failed");
    String::from_utf8(output.stdout)
        .expect("Git output must be UTF-8")
        .trim()
        .to_string()
}

fn init_rust_repo() -> (tempfile::TempDir, String, String) {
    init_rust_repo_with(|_| {})
}

/// `configure` runs after `impulse init` and before the initial commit, so
/// anything it writes to the tracked `.impulse/config.json` is part of the
/// clean Git subject rather than a later dirty change.
fn init_rust_repo_with(configure: impl FnOnce(&Path)) -> (tempfile::TempDir, String, String) {
    let repo = tempfile::Builder::new()
        .prefix("igp-")
        .tempdir_in("/tmp")
        .unwrap();
    std::fs::create_dir(repo.path().join("src")).unwrap();
    std::fs::write(
        repo.path().join("Cargo.toml"),
        "[package]\nname = \"governed_process_fixture\"\nversion = \"0.1.0\"\nedition = \"2021\"\nbuild = \"build.rs\"\n",
    )
    .unwrap();
    std::fs::write(
        repo.path().join("build.rs"),
        "fn main() {\n    assert!(!std::path::Path::new(\"ignored-poison\").exists());\n}\n",
    )
    .unwrap();
    std::fs::write(
        repo.path().join("src/lib.rs"),
        "pub fn governed_process_fixture() -> bool {\n    true\n}\n",
    )
    .unwrap();
    std::fs::write(repo.path().join(".gitignore"), "target/\nignored-poison\n").unwrap();
    let lock_status = Command::new("cargo")
        .arg("generate-lockfile")
        .current_dir(repo.path())
        .status()
        .expect("Cargo lockfile generation must launch");
    assert!(lock_status.success(), "Cargo lockfile generation failed");
    run_git(repo.path(), &["init", "--quiet"]);
    run_git(repo.path(), &["config", "user.email", "test@example.com"]);
    run_git(repo.path(), &["config", "user.name", "Impulse Test"]);
    let init = Command::new(IMPULSE_BIN)
        .arg("-c")
        .arg(repo.path().join(".impulse"))
        .arg("init")
        .current_dir(repo.path())
        .output()
        .expect("Impulse init must launch");
    assert!(
        init.status.success(),
        "Impulse init failed: {}",
        String::from_utf8_lossy(&init.stderr)
    );
    let gitignore = std::fs::read_to_string(repo.path().join(".gitignore")).unwrap();
    assert!(gitignore
        .lines()
        .any(|line| line == ".impulse/LIVE_STATE.json"));
    assert!(!gitignore.lines().any(|line| line == ".impulse/"));
    configure(repo.path());
    run_git(
        repo.path(),
        &[
            "add",
            ".gitignore",
            ".impulse/GENOME.md",
            ".impulse/config.json",
            ".impulse/impulse-capabilities.json",
            "Cargo.toml",
            "Cargo.lock",
            "build.rs",
            "src/lib.rs",
        ],
    );
    run_git(repo.path(), &["commit", "--quiet", "-m", "initial"]);
    assert_eq!(
        run_git(repo.path(), &["status", "--porcelain"]),
        "",
        "fresh init plus committed durable artifacts must leave a clean subject"
    );
    let oid = run_git(repo.path(), &["rev-parse", "HEAD"]);
    let project_id = impulse_ops::sanitize_id(
        &repo
            .path()
            .file_name()
            .expect("temporary repo has a name")
            .to_string_lossy(),
    );
    (repo, project_id, oid)
}

fn start_daemon(repo: &Path) -> (DaemonGuard, PathBuf) {
    let impulse_dir = repo.join(".impulse");
    let socket = impulse_dir.join("sockets").join("impulse.sock");
    let mut child = Command::new(IMPULSE_BIN)
        .args(["-c"])
        .arg(&impulse_dir)
        .arg("daemon")
        .current_dir(repo)
        .env("IMPULSE_TEST_MODE", "1")
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("daemon must launch");
    for _ in 0..200 {
        if std::os::unix::net::UnixStream::connect(&socket).is_ok() {
            return (DaemonGuard { child: Some(child) }, socket);
        }
        if let Some(status) = child.try_wait().expect("poll daemon child") {
            let mut stderr = String::new();
            if let Some(mut pipe) = child.stderr.take() {
                let _ = pipe.read_to_string(&mut stderr);
            }
            panic!("daemon exited as {status}: {stderr}");
        }
        thread::sleep(Duration::from_millis(25));
    }
    panic!("daemon socket did not become ready at {}", socket.display());
}

fn task_from_response(response: DaemonResponse) -> GovernedTaskRun {
    ok_from_response(response)
}

fn ok_from_response<T: DeserializeOwned>(response: DaemonResponse) -> T {
    match response {
        DaemonResponse::Ok { result } => serde_json::from_value(result).unwrap(),
        other => panic!("expected successful daemon response, received {other:?}"),
    }
}

fn request_id(value: &str) -> GovernedRequestId {
    GovernedRequestId::try_new(value).unwrap()
}

fn digest(character: char) -> String {
    format!("sha256:{}", character.to_string().repeat(64))
}

fn read_optional(path: &Path) -> Option<Vec<u8>> {
    match std::fs::read(path) {
        Ok(bytes) => Some(bytes),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => panic!("failed to read {}: {error}", path.display()),
    }
}

async fn mutate_task(
    client: &DaemonClient,
    task: &GovernedTaskRun,
    mutation_request_id: &str,
    mutation: GovernedTaskMutation,
) -> GovernedTaskRun {
    task_from_response(
        client
            .send(DaemonRequest::MutateGovernedTask {
                request: GovernedTaskMutationRequest {
                    request_id: request_id(mutation_request_id),
                    project_id: task.project_id.clone(),
                    task_id: task.id.clone(),
                    expected_revision: task.revision,
                    mutation,
                    fencing_generation: None,
                },
            })
            .await
            .unwrap(),
    )
}

#[tokio::test]
async fn real_daemon_builder_cli_verification_and_restart_preserve_evidence() {
    let (repo, project_id, oid) = init_rust_repo();
    let genome_path = repo.path().join(".impulse/GENOME.md");
    let history_path = repo.path().join(".impulse/HISTORY.jsonl");
    let genome_before = std::fs::read(&genome_path).unwrap();
    let history_before = read_optional(&history_path);
    let (mut daemon, socket) = start_daemon(repo.path());
    assert_eq!(
        run_git(repo.path(), &["status", "--porcelain"]),
        "",
        "daemon runtime artifacts must remain covered by init's exact ignores"
    );
    let client = DaemonClient::new(socket.clone());
    let assignment = canonical_governed_builder_assignment();
    let compatibility = AgentRegistry::builtin()
        .evaluate_role_compatibility(&AgentPlatformId::try_new("ion").unwrap(), &assignment)
        .unwrap();
    let registration = GovernedTaskRegistration::builder(
        "process-register",
        "process-task",
        project_id.clone(),
        repo.path().display().to_string(),
        "prove the process-level governed producer bridge",
        "process-builder",
        "ion",
    )
    .acceptance_criteria(vec!["the committed Rust workspace passes".to_string()])
    .verification_profile(GovernedVerificationProfile::RustWorkspaceV1)
    .initial_subject_revision(oid.clone())
    .role_assignment(assignment)
    .role_compatibility(compatibility)
    .build()
    .unwrap();
    let registered = task_from_response(
        client
            .send(DaemonRequest::RegisterGovernedTask { registration })
            .await
            .unwrap(),
    );
    let running = task_from_response(
        client
            .send(DaemonRequest::MutateGovernedTask {
                request: GovernedTaskMutationRequest {
                    request_id: request_id("process-running"),
                    project_id: project_id.clone(),
                    task_id: registered.id.clone(),
                    expected_revision: registered.revision,
                    mutation: GovernedTaskMutation::MarkRunning {
                        actor: GovernedActor {
                            kind: GovernedActorKind::System,
                            id: "process-test-desktop".to_string(),
                        },
                    },
                    fencing_generation: None,
                },
            })
            .await
            .unwrap(),
    );

    let claim = Command::new("sh")
        .args([
            "-c",
            "\"$IMPULSE_CONTROL_CLI\" --daemon governed-claim --summary 'real Builder child completed the committed fixture' --json",
        ])
        .current_dir(repo.path())
        .env("IMPULSE_CONTROL_CLI", IMPULSE_BIN)
        .env("IMPULSE_SOCKET_PATH", &socket)
        .env("IMPULSE_PROJECT_ID", &project_id)
        .env("IMPULSE_GOVERNED_TASK_ID", running.id.as_str())
        .output()
        .expect("Builder claim CLI must launch");
    assert!(
        claim.status.success(),
        "claim failed: {}",
        String::from_utf8_lossy(&claim.stderr)
    );
    let claimed: GovernedTaskRun = serde_json::from_slice(&claim.stdout).unwrap();
    assert_eq!(claimed.latest_claim().unwrap().actor.id, "process-builder");
    assert_eq!(claimed.latest_claim().unwrap().subject_revision, oid);

    // This ignored live-worktree input would make the committed build script
    // fail if verification reused Builder bytes. Detached subject materialization
    // deliberately excludes it.
    std::fs::write(repo.path().join("ignored-poison"), "must not be verified").unwrap();

    let verify = Command::new("sh")
        .args([
            "-c",
            "\"$IMPULSE_CONTROL_CLI\" --daemon governed-verify --json",
        ])
        .current_dir(repo.path())
        .env("IMPULSE_CONTROL_CLI", IMPULSE_BIN)
        .env("IMPULSE_SOCKET_PATH", &socket)
        .env("IMPULSE_PROJECT_ID", &project_id)
        .env("IMPULSE_GOVERNED_TASK_ID", running.id.as_str())
        .output()
        .expect("verification CLI must launch");
    assert!(
        verify.status.success(),
        "verification failed: {}",
        String::from_utf8_lossy(&verify.stderr)
    );
    let verified: GovernedTaskRun = serde_json::from_slice(&verify.stdout).unwrap();
    assert_eq!(
        verified.review_state,
        GovernedReviewState::AwaitingSupervisor
    );
    assert_eq!(verified.latest_verification().unwrap().commands.len(), 4);

    let review_error = client
        .run_governed_supervisor_review(GovernedSupervisorReviewRequest {
            request_id: request_id("process-supervisor-review"),
            project_id: project_id.clone(),
            task_id: verified.id.clone(),
            expected_revision: verified.revision,
        })
        .await
        .expect_err("profiled review must fail closed without a configured API Supervisor");
    assert!(
        review_error
            .to_string()
            .contains("Impulse Agent must be configured"),
        "unexpected Supervisor preflight error: {review_error:#}"
    );
    assert_eq!(
        client
            .get_governed_task(project_id.clone(), verified.id.clone())
            .await
            .unwrap(),
        Some(verified.clone()),
        "a failed Supervisor producer turn must not advance governed truth"
    );
    let before_restart: ProjectOpsSnapshot =
        ok_from_response(client.send(DaemonRequest::GetOpsSnapshot).await.unwrap());
    assert!(
        before_restart.memory_candidates.is_empty(),
        "verification alone must never stage a durable memory candidate"
    );

    daemon.stop();
    let (restarted, restarted_socket) = start_daemon(repo.path());
    let restarted_client = DaemonClient::new(restarted_socket);
    let persisted = restarted_client
        .get_governed_task(project_id, verified.id.clone())
        .await
        .unwrap()
        .expect("verified task must survive daemon restart");
    assert_eq!(persisted, verified);
    let restarted_snapshot: ProjectOpsSnapshot = ok_from_response(
        restarted_client
            .send(DaemonRequest::GetOpsSnapshot)
            .await
            .unwrap(),
    );
    assert!(restarted_snapshot.memory_candidates.is_empty());
    assert_eq!(std::fs::read(&genome_path).unwrap(), genome_before);
    assert_eq!(read_optional(&history_path), history_before);
    drop(restarted);
}

#[tokio::test]
async fn real_daemon_accepted_run_candidate_is_stable_across_replay_and_restart() {
    let (repo, project_id, oid) = init_rust_repo();
    let genome_path = repo.path().join(".impulse/GENOME.md");
    let history_path = repo.path().join(".impulse/HISTORY.jsonl");
    let genome_before = std::fs::read(&genome_path).unwrap();
    let history_before = read_optional(&history_path);
    let (mut daemon, socket) = start_daemon(repo.path());
    let client = DaemonClient::new(socket);

    let registration = GovernedTaskRegistration::builder(
        "candidate-register",
        "candidate-task",
        project_id.clone(),
        repo.path().display().to_string(),
        "preserve accepted evidence as a review-only memory candidate",
        "candidate-builder",
        "codex",
    )
    .acceptance_criteria(vec![
        "exactly one stable candidate survives replay and restart".to_string(),
    ])
    .initial_subject_revision(oid.clone())
    .build()
    .unwrap();
    let registered = task_from_response(
        client
            .send(DaemonRequest::RegisterGovernedTask { registration })
            .await
            .unwrap(),
    );
    let running = mutate_task(
        &client,
        &registered,
        "candidate-running",
        GovernedTaskMutation::MarkRunning {
            actor: GovernedActor {
                kind: GovernedActorKind::System,
                id: "candidate-process-test".to_string(),
            },
        },
    )
    .await;

    let worker_prose = "worker-private-prose-must-not-become-memory";
    let claimed = mutate_task(
        &client,
        &running,
        "candidate-claim",
        GovernedTaskMutation::SubmitClaim {
            claim: WorkerCompletionClaimInput {
                actor: GovernedActor {
                    kind: GovernedActorKind::Worker,
                    id: "candidate-builder".to_string(),
                },
                summary: worker_prose.to_string(),
                subject_revision: oid.clone(),
                artifact_ids: vec!["candidate-claim-artifact".to_string()],
                diff_ref: Some(format!("git:{oid}")),
            },
        },
    )
    .await;
    let verified = mutate_task(
        &client,
        &claimed,
        "candidate-verify",
        GovernedTaskMutation::RecordVerification {
            verification: GovernedVerificationInput {
                actor: GovernedActor {
                    kind: GovernedActorKind::Verifier,
                    id: "candidate-process-verifier".to_string(),
                },
                claim_id: claimed.latest_claim().unwrap().id.clone(),
                subject_revision: oid,
                policy: "process-caller-composed-v1".to_string(),
                outcome: GovernedVerificationOutcome::Passed,
                commands: vec![GovernedCommandEvidence {
                    name: "cargo test --locked".to_string(),
                    executable: "cargo".to_string(),
                    redacted_args: vec!["test".to_string(), "--locked".to_string()],
                    command_digest: digest('a'),
                    exit_code: Some(0),
                    success: true,
                    output_digest: digest('b'),
                    output_ref: Some("evidence/candidate-process-test.log".to_string()),
                    output_bytes: 128,
                    output_truncated: false,
                }],
                artifact_ids: vec!["candidate-verification-artifact".to_string()],
                notes: None,
            },
        },
    )
    .await;

    let supervisor_prose = "supervisor-private-rationale-must-not-become-memory";
    let reviewed = mutate_task(
        &client,
        &verified,
        "candidate-review",
        GovernedTaskMutation::RecordSupervisorVerdict {
            verdict: SupervisorVerdictInput {
                actor: GovernedActor {
                    kind: GovernedActorKind::Supervisor,
                    id: "candidate-process-supervisor".to_string(),
                },
                verification_id: verified.latest_verification().unwrap().id.clone(),
                verdict: SupervisorVerdictKind::RecommendAccept,
                rationale: supervisor_prose.to_string(),
            },
        },
    )
    .await;
    let before_approval: ProjectOpsSnapshot =
        ok_from_response(client.send(DaemonRequest::GetOpsSnapshot).await.unwrap());
    assert!(before_approval.memory_candidates.is_empty());

    let operator_prose = "operator-private-rationale-must-not-become-memory";
    let approval_request = GovernedTaskMutationRequest {
        request_id: request_id("candidate-approve"),
        project_id: project_id.clone(),
        task_id: reviewed.id.clone(),
        expected_revision: reviewed.revision,
        mutation: GovernedTaskMutation::RecordOperatorDecision {
            decision: OperatorDecisionInput {
                actor: GovernedActor {
                    kind: GovernedActorKind::Operator,
                    id: "candidate-process-operator".to_string(),
                },
                supervisor_verdict_id: reviewed.latest_supervisor_verdict().unwrap().id.clone(),
                decision: OperatorDecisionKind::Approve,
                rationale: operator_prose.to_string(),
            },
        },
        fencing_generation: None,
    };
    let accepted = task_from_response(
        client
            .send(DaemonRequest::MutateGovernedTask {
                request: approval_request.clone(),
            })
            .await
            .unwrap(),
    );
    assert_eq!(accepted.review_state, GovernedReviewState::Accepted);

    let accepted_snapshot: ProjectOpsSnapshot =
        ok_from_response(client.send(DaemonRequest::GetOpsSnapshot).await.unwrap());
    assert_eq!(accepted_snapshot.memory_candidates.len(), 1);
    let candidate = accepted_snapshot.memory_candidates[0].clone();
    candidate.validate_shape().unwrap();
    assert_eq!(candidate.status, MemoryCandidateStatus::PendingReview);
    assert_eq!(
        candidate.source_assurance,
        AcceptedRunSourceAssurance::CallerComposedEvidenceDeclaredOperator
    );
    assert_eq!(candidate.governed_task_id, accepted.id);
    assert_eq!(candidate.accepted_task_revision, accepted.revision);
    assert_eq!(
        candidate.operator_decision_id,
        accepted.operator_decisions.last().unwrap().id
    );
    let serialized_candidate = serde_json::to_string(&candidate).unwrap();
    for excluded_prose in [worker_prose, supervisor_prose, operator_prose] {
        assert!(
            !serialized_candidate.contains(excluded_prose),
            "review candidate leaked excluded semantic prose: {excluded_prose}"
        );
    }

    let replayed = task_from_response(
        client
            .send(DaemonRequest::MutateGovernedTask {
                request: approval_request,
            })
            .await
            .unwrap(),
    );
    assert_eq!(replayed, accepted);
    let replay_snapshot: ProjectOpsSnapshot =
        ok_from_response(client.send(DaemonRequest::GetOpsSnapshot).await.unwrap());
    assert_eq!(replay_snapshot.memory_candidates, vec![candidate.clone()]);

    daemon.stop();
    let (restarted, restarted_socket) = start_daemon(repo.path());
    let restarted_client = DaemonClient::new(restarted_socket);
    assert_eq!(
        restarted_client
            .get_governed_task(project_id.clone(), accepted.id.clone())
            .await
            .unwrap(),
        Some(accepted)
    );
    let restarted_snapshot: ProjectOpsSnapshot = ok_from_response(
        restarted_client
            .send(DaemonRequest::GetOpsSnapshot)
            .await
            .unwrap(),
    );
    assert_eq!(
        restarted_snapshot.memory_candidates,
        vec![candidate.clone()]
    );
    assert_eq!(std::fs::read(&genome_path).unwrap(), genome_before);
    assert_eq!(read_optional(&history_path), history_before);

    // ADR-0020: a decided candidate stops counting as pending review, which
    // is what the cockpit's Memory view and context tier read.
    let pending_before = restarted_snapshot.context.pending_review_count;
    assert!(pending_before >= 1);
    let review = restarted_client
        .list_memory_candidates(project_id.to_string())
        .await
        .unwrap();
    restarted_client
        .decide_memory_candidate(MemoryCandidateDecisionInput {
            request_id: GovernedRequestId::try_new("flow-dismiss-candidate").unwrap(),
            project_id: project_id.to_string(),
            candidate_id: candidate.id.clone(),
            decision: MemoryCandidateDecisionKind::Dismiss {
                reason: "process flow fixture is not worth remembering".to_string(),
            },
            actor: GovernedActor {
                kind: GovernedActorKind::Operator,
                id: "flow-operator".to_string(),
            },
            expected_ledger_revision: review.ledger_revision,
        })
        .await
        .unwrap();
    let decided_snapshot: ProjectOpsSnapshot = ok_from_response(
        restarted_client
            .send(DaemonRequest::GetOpsSnapshot)
            .await
            .unwrap(),
    );
    assert!(matches!(
        decided_snapshot.memory_candidates[0].status,
        MemoryCandidateStatus::Dismissed { .. }
    ));
    assert_eq!(
        decided_snapshot.context.pending_review_count,
        pending_before - 1
    );
    drop(restarted);
}

/// The API key the Supervisor stub accepts. It is a fixed test value, not a
/// credential, and only ever travels to the loopback stub below.
const STUB_SUPERVISOR_KEY: &str = "impulse-test-stub-key-not-a-credential";

/// What the loopback Supervisor stub saw. Requests carrying any other API key
/// are refused and counted, so a real key inherited from the developer's
/// environment would fail the test instead of being used.
#[derive(Default)]
struct StubSupervisorLog {
    calls: usize,
    paths: Vec<String>,
    foreign_keys: usize,
}

/// The payload text of the first user message of an Anthropic Messages body,
/// whether its content is a plain string or a list of text blocks.
fn first_user_text(body: &serde_json::Value) -> Option<String> {
    let message = body["messages"]
        .as_array()?
        .iter()
        .find(|m| m["role"] == "user")?;
    match &message["content"] {
        serde_json::Value::String(text) => Some(text.clone()),
        serde_json::Value::Array(blocks) => Some(
            blocks
                .iter()
                .filter_map(|block| block["text"].as_str())
                .collect::<Vec<_>>()
                .join(""),
        ),
        _ => None,
    }
}

/// Serves one HTTP/1.1 request on `stream`: an Anthropic Messages call whose
/// reply echoes the daemon's own bounded review payload as a strict
/// `recommend_accept` envelope. Only the Supervisor turn is stubbed; every
/// other step of the flow is a real producer in the real daemon binary.
fn serve_stub_supervisor_request(
    mut stream: std::net::TcpStream,
    log: &std::sync::Mutex<StubSupervisorLog>,
    rationale: &str,
) {
    use std::io::{BufRead, BufReader, Write};

    stream
        .set_read_timeout(Some(Duration::from_secs(30)))
        .unwrap();
    let mut reader = BufReader::new(stream.try_clone().unwrap());
    let mut request_line = String::new();
    if reader.read_line(&mut request_line).unwrap_or(0) == 0 {
        return;
    }
    let path = request_line
        .split_whitespace()
        .nth(1)
        .unwrap_or_default()
        .to_string();
    let mut content_length = 0usize;
    let mut api_key = None;
    loop {
        let mut header = String::new();
        if reader.read_line(&mut header).is_err() {
            return;
        }
        let header = header.trim_end();
        if header.is_empty() {
            break;
        }
        if let Some((name, value)) = header.split_once(':') {
            let value = value.trim();
            if name.eq_ignore_ascii_case("content-length") {
                content_length = value.parse().unwrap_or(0);
            } else if name.eq_ignore_ascii_case("x-api-key") {
                api_key = Some(value.to_string());
            }
        }
    }
    let mut body = vec![0u8; content_length];
    if reader.read_exact(&mut body).is_err() {
        return;
    }
    // Parsed before the log lock is taken, so bad input answers 400 instead
    // of panicking with the lock held and poisoning it.
    let parsed = serde_json::from_slice::<serde_json::Value>(&body)
        .ok()
        .and_then(|request| {
            let payload = first_user_text(&request)
                .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())?;
            Some((request, payload))
        });

    let (status, reply) = {
        let mut log = log.lock().unwrap();
        log.calls += 1;
        log.paths.push(path);
        if api_key.as_deref() != Some(STUB_SUPERVISOR_KEY) {
            log.foreign_keys += 1;
            (
                "401 Unauthorized",
                serde_json::json!({"type": "error", "error": {"type": "authentication_error", "message": "stub refuses any other key"}}),
            )
        } else if let Some((request, payload)) = parsed {
            let envelope = serde_json::json!({
                "contract_version": payload["contract_version"],
                "task_id": payload["task_id"],
                "task_revision": payload["task_revision"],
                "claim_id": payload["claim_id"],
                "verification_id": payload["verification_id"],
                "subject_revision": payload["subject_revision"],
                "acceptance_criteria_count": payload["acceptance_criteria_count"],
                "acceptance_criteria_digest": payload["acceptance_criteria_digest"],
                "verdict": "recommend_accept",
                "rationale": rationale,
            });
            (
                "200 OK",
                serde_json::json!({
                    "id": "msg_stub_supervisor",
                    "type": "message",
                    "role": "assistant",
                    "model": request["model"],
                    "content": [{"type": "text", "text": envelope.to_string()}],
                    "stop_reason": "end_turn",
                    "usage": {"input_tokens": 1, "output_tokens": 1}
                }),
            )
        } else {
            (
                "400 Bad Request",
                serde_json::json!({"type": "error", "error": {"type": "invalid_request_error", "message": "stub could not read the review payload"}}),
            )
        }
    };
    let reply = reply.to_string();
    let head = format!(
        "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
        reply.len()
    );
    let _ = stream.write_all(head.as_bytes());
    let _ = stream.write_all(reply.as_bytes());
    let _ = stream.flush();
}

/// Starts the loopback Supervisor stub and returns its base URL.
fn start_stub_supervisor(
    rationale: &'static str,
) -> (String, std::sync::Arc<std::sync::Mutex<StubSupervisorLog>>) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let base_url = format!("http://{}", listener.local_addr().unwrap());
    let log = std::sync::Arc::new(std::sync::Mutex::new(StubSupervisorLog::default()));
    let served = log.clone();
    thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(stream) = stream else { continue };
            serve_stub_supervisor_request(stream, &served, rationale);
        }
    });
    (base_url, log)
}

/// Starts the daemon with its API Supervisor pointed at the loopback stub.
/// Every provider key and proxy the developer's shell might carry is removed,
/// so the only key the daemon can send is the stub's test value and the only
/// place it can send it is the stub.
fn start_daemon_with_stub_supervisor(repo: &Path, base_url: &str) -> (DaemonGuard, PathBuf) {
    let impulse_dir = repo.join(".impulse");
    let socket = impulse_dir.join("sockets").join("impulse.sock");
    let mut command = Command::new(IMPULSE_BIN);
    command
        .args(["-c"])
        .arg(&impulse_dir)
        .arg("daemon")
        .current_dir(repo)
        .env("IMPULSE_TEST_MODE", "1")
        .env("ANTHROPIC_BASE_URL", base_url)
        .env("ANTHROPIC_API_KEY", STUB_SUPERVISOR_KEY)
        .env("NO_PROXY", "127.0.0.1,localhost")
        .env("no_proxy", "127.0.0.1,localhost");
    for inherited in [
        "CLAUDE_API_KEY",
        "OPENAI_API_KEY",
        "OPENAI_BASE_URL",
        "MINIMAX_API_KEY",
        "MINIMAX_BASE_URL",
        "IMPULSE_PROVIDER",
        "IMPULSE_MODEL",
        // Promotion reindexes memory; never run a developer's own embedder.
        "IMPULSE_EMBED_SCRIPT",
        "HTTP_PROXY",
        "http_proxy",
        "HTTPS_PROXY",
        "https_proxy",
        "ALL_PROXY",
        "all_proxy",
    ] {
        command.env_remove(inherited);
    }
    let mut child = command
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("daemon must launch");
    for _ in 0..200 {
        if std::os::unix::net::UnixStream::connect(&socket).is_ok() {
            return (DaemonGuard { child: Some(child) }, socket);
        }
        if let Some(status) = child.try_wait().expect("poll daemon child") {
            let mut stderr = String::new();
            if let Some(mut pipe) = child.stderr.take() {
                let _ = pipe.read_to_string(&mut stderr);
            }
            panic!("daemon exited as {status}: {stderr}");
        }
        thread::sleep(Duration::from_millis(25));
    }
    panic!("daemon socket did not become ready at {}", socket.display());
}

/// Runs one control-CLI command as the Builder child would, with the routing
/// environment a profiled launch hands it.
fn control_cli(repo: &Path, socket: &Path, project_id: &str, task_id: &str, args: &str) -> Vec<u8> {
    let output = Command::new("sh")
        .args(["-c", &format!("\"$IMPULSE_CONTROL_CLI\" --daemon {args}")])
        .current_dir(repo)
        .env("IMPULSE_CONTROL_CLI", IMPULSE_BIN)
        .env("IMPULSE_SOCKET_PATH", socket)
        .env("IMPULSE_PROJECT_ID", project_id)
        .env("IMPULSE_GOVERNED_TASK_ID", task_id)
        .output()
        .expect("control CLI must launch");
    assert!(
        output.status.success(),
        "`{args}` failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    output.stdout
}

/// Every daemon-owned producer in one process-level run: a real daemon binary
/// takes a profiled Builder task from claim (the test drives the control CLI
/// with a profiled launch's routing environment; no Builder agent process is
/// launched) through daemon-run verification, a Supervisor review by the
/// daemon's own configured API agent, and operator approval, and stages
/// exactly one daemon-profiled memory candidate, which the operator then
/// promotes from the CLI.
///
/// The Supervisor's provider is a loopback stub reached through
/// `ANTHROPIC_BASE_URL`, so no model call leaves the machine and nothing is
/// spent.
#[tokio::test]
async fn real_daemon_profiled_run_reaches_acceptance_with_one_daemon_profiled_candidate() {
    let supervisor_rationale = "stub-supervisor-rationale-must-not-become-memory";
    let (base_url, stub_log) = start_stub_supervisor(supervisor_rationale);
    let (repo, project_id, oid) = init_rust_repo_with(|root| {
        let configure = Command::new(IMPULSE_BIN)
            .arg("-c")
            .arg(root.join(".impulse"))
            .args(["agent-configure", "--provider", "anthropic"])
            .current_dir(root)
            .output()
            .expect("agent-configure must launch");
        assert!(
            configure.status.success(),
            "agent-configure failed: {}",
            String::from_utf8_lossy(&configure.stderr)
        );
    });
    let memory_path = repo.path().join(".impulse/MEMORY.jsonl");
    let genome_path = repo.path().join(".impulse/GENOME.md");
    let genome_before = std::fs::read(&genome_path).unwrap();
    let memory_before = read_optional(&memory_path);
    let (daemon, socket) = start_daemon_with_stub_supervisor(repo.path(), &base_url);
    let client = DaemonClient::new(socket.clone());

    let assignment = canonical_governed_builder_assignment();
    let compatibility = AgentRegistry::builtin()
        .evaluate_role_compatibility(&AgentPlatformId::try_new("ion").unwrap(), &assignment)
        .unwrap();
    let registration = GovernedTaskRegistration::builder(
        "proof-register",
        "proof-task",
        project_id.clone(),
        repo.path().display().to_string(),
        "prove one profiled run reaches acceptance through daemon-owned producers",
        "proof-builder",
        "ion",
    )
    .acceptance_criteria(vec!["the committed Rust workspace passes".to_string()])
    .verification_profile(GovernedVerificationProfile::RustWorkspaceV1)
    .initial_subject_revision(oid.clone())
    .role_assignment(assignment)
    .role_compatibility(compatibility)
    .build()
    .unwrap();
    let registered = task_from_response(
        client
            .send(DaemonRequest::RegisterGovernedTask { registration })
            .await
            .unwrap(),
    );
    let running = mutate_task(
        &client,
        &registered,
        "proof-running",
        GovernedTaskMutation::MarkRunning {
            actor: GovernedActor {
                kind: GovernedActorKind::System,
                id: "proof-process-test".to_string(),
            },
        },
    )
    .await;
    let task_id = running.id.as_str().to_string();

    let worker_prose = "proof-worker-prose-must-not-become-memory";
    let claimed: GovernedTaskRun = serde_json::from_slice(&control_cli(
        repo.path(),
        &socket,
        &project_id,
        &task_id,
        &format!("governed-claim --summary '{worker_prose}' --json"),
    ))
    .unwrap();
    assert_eq!(claimed.latest_claim().unwrap().actor.id, "proof-builder");

    let verified: GovernedTaskRun = serde_json::from_slice(&control_cli(
        repo.path(),
        &socket,
        &project_id,
        &task_id,
        "governed-verify --json",
    ))
    .unwrap();
    assert_eq!(
        verified.review_state,
        GovernedReviewState::AwaitingSupervisor
    );
    let verification = verified.latest_verification().unwrap();
    assert_eq!(verification.outcome, GovernedVerificationOutcome::Passed);
    assert!(!verification.commands.is_empty());
    assert!(verification.commands.iter().all(|command| command.success));
    assert_eq!(
        stub_log.lock().unwrap().calls,
        0,
        "verification is not a model turn"
    );

    let reviewed: GovernedTaskRun = serde_json::from_slice(&control_cli(
        repo.path(),
        &socket,
        &project_id,
        &task_id,
        "governed-review --json",
    ))
    .unwrap();
    {
        let log = stub_log.lock().unwrap();
        assert_eq!(
            log.calls, 1,
            "the Supervisor review is exactly one model turn"
        );
        assert_eq!(
            log.foreign_keys, 0,
            "the daemon sent a key other than the stub's"
        );
        assert_eq!(log.paths, vec!["/v1/messages".to_string()]);
    }
    assert_eq!(reviewed.review_state, GovernedReviewState::AwaitingOperator);
    let verdict = reviewed.latest_supervisor_verdict().unwrap();
    assert_eq!(verdict.verdict, SupervisorVerdictKind::RecommendAccept);
    assert_eq!(
        verdict.rationale, supervisor_rationale,
        "the recorded verdict must be the stub's reply"
    );
    assert_eq!(verdict.actor.kind, GovernedActorKind::Supervisor);
    assert!(
        verdict.actor.id.starts_with("impulse-agent:api:anthropic:"),
        "the verdict must be bound to the daemon's own API Supervisor, got {}",
        verdict.actor.id
    );
    let before_approval: ProjectOpsSnapshot =
        ok_from_response(client.send(DaemonRequest::GetOpsSnapshot).await.unwrap());
    assert!(
        before_approval.memory_candidates.is_empty(),
        "a model recommendation alone must never stage a candidate"
    );

    let operator_prose = "proof-operator-rationale-must-not-become-memory";
    let accepted = mutate_task(
        &client,
        &reviewed,
        "proof-approve",
        GovernedTaskMutation::RecordOperatorDecision {
            decision: OperatorDecisionInput {
                actor: GovernedActor {
                    kind: GovernedActorKind::Operator,
                    id: "proof-operator".to_string(),
                },
                supervisor_verdict_id: verdict.id.clone(),
                decision: OperatorDecisionKind::Approve,
                rationale: operator_prose.to_string(),
            },
        },
    )
    .await;
    assert_eq!(accepted.review_state, GovernedReviewState::Accepted);

    let snapshot: ProjectOpsSnapshot =
        ok_from_response(client.send(DaemonRequest::GetOpsSnapshot).await.unwrap());
    assert_eq!(
        snapshot.memory_candidates.len(),
        1,
        "one accepted run stages exactly one candidate"
    );
    let candidate = snapshot.memory_candidates[0].clone();
    candidate.validate_shape().unwrap();
    assert_eq!(candidate.status, MemoryCandidateStatus::PendingReview);
    // Daemon-run claim, verification and review label the evidence
    // daemon-profiled, and the client presented this daemon run's operator
    // capability with the approval (ADR-0018).
    assert_eq!(
        candidate.source_assurance,
        AcceptedRunSourceAssurance::DaemonProfiledEvidenceAuthenticatedOperator
    );
    assert_eq!(candidate.governed_task_id, accepted.id);
    assert_eq!(candidate.subject_revision, oid);
    let serialized = serde_json::to_string(&candidate).unwrap();
    for excluded in [worker_prose, supervisor_rationale, operator_prose] {
        assert!(
            !serialized.contains(excluded),
            "candidate leaked excluded prose: {excluded}"
        );
    }
    assert_eq!(read_optional(&memory_path), memory_before);

    let promote = Command::new(IMPULSE_BIN)
        .arg("-c")
        .arg(repo.path().join(".impulse"))
        .args(["--daemon", "memory-review", "promote"])
        .arg(candidate.id.as_str())
        .args(["--project-id", &project_id, "--actor", "proof-operator"])
        .current_dir(repo.path())
        .env("IMPULSE_SOCKET_PATH", &socket)
        .output()
        .expect("memory-review promote must launch");
    assert!(
        promote.status.success(),
        "promote failed: {}",
        String::from_utf8_lossy(&promote.stderr)
    );
    let promoted: ProjectOpsSnapshot =
        ok_from_response(client.send(DaemonRequest::GetOpsSnapshot).await.unwrap());
    assert_eq!(promoted.memory_candidates.len(), 1);
    let MemoryCandidateStatus::Promoted {
        record_id,
        decided_by,
        ..
    } = &promoted.memory_candidates[0].status
    else {
        panic!(
            "promotion must promote the one candidate, got {:?}",
            promoted.memory_candidates[0].status
        );
    };
    assert_eq!(decided_by.kind, GovernedActorKind::Operator);
    assert_eq!(decided_by.id, "proof-operator");
    let memory_after =
        std::fs::read_to_string(&memory_path).expect("promotion writes MEMORY.jsonl");
    assert!(memory_after.contains(record_id.as_str()));
    assert!(memory_after.contains(candidate.id.as_str()));
    for excluded in [worker_prose, supervisor_rationale, operator_prose] {
        assert!(!memory_after.contains(excluded));
    }
    assert_eq!(std::fs::read(&genome_path).unwrap(), genome_before);
    assert_eq!(stub_log.lock().unwrap().calls, 1);
    drop(daemon);
}
