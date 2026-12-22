//! Role grants on governed tasks (ADR-0025 rules 12 to 14).
//!
//! The grant is resolved and recorded by [`State::register_governed_task`];
//! this module holds the tests for that path and for how a stored grant is
//! checked when the ledger loads.

#[cfg(test)]
mod tests {
    use impulse_ops::agent_registry::AgentPlatformId;
    use impulse_ops::governed_task::{GovernedTaskRegistration, GovernedTaskRun};
    use impulse_ops::role_assignment::{
        evaluate_role_compatibility, AgentRoleAssignment, AgentRoleId,
    };
    use impulse_ops::role_grant::{ContextScope, RoleGrantSource, SUPER_ORCHESTRATOR_ROLE_ID};
    use impulse_ops::ToolCapabilityId;
    use serde_json::{json, Value};

    use crate::state::governed_task::tests::state;
    use crate::state::State;

    const PLATFORM: &str = "codex";

    fn assignment(role: &str) -> AgentRoleAssignment {
        AgentRoleAssignment {
            role: AgentRoleId::try_new(role).unwrap(),
            requirements: Vec::new(),
        }
    }

    fn registration(state: &State, task: &str, role: Option<&str>) -> GovernedTaskRegistration {
        let workspace = state
            .canonical_project_root()
            .unwrap()
            .display()
            .to_string();
        let mut builder = GovernedTaskRegistration::builder(
            format!("register-{task}"),
            task,
            state.governed_project_id(),
            workspace,
            "Review the change",
            "worker-1",
            PLATFORM,
        );
        if let Some(role) = role {
            let assignment = assignment(role);
            let compatibility = evaluate_role_compatibility(
                &AgentPlatformId::try_new(PLATFORM).unwrap(),
                &[],
                &assignment,
            )
            .unwrap();
            builder = builder
                .role_assignment(assignment)
                .role_compatibility(compatibility);
        }
        builder.build().unwrap()
    }

    fn register(state: &State, task: &str, role: Option<&str>) -> anyhow::Result<GovernedTaskRun> {
        state.register_governed_task(registration(state, task, role))
    }

    fn set_policy(state: &State, policy: Value) {
        let path = state.storage().base_path().join("config.json");
        let mut config: Value = std::fs::read(&path)
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_else(|| json!({}));
        config["role_grants"] = policy;
        std::fs::write(&path, serde_json::to_vec(&config).unwrap()).unwrap();
    }

    fn ledger_path(state: &State) -> std::path::PathBuf {
        state.storage().base_path().join("GOVERNED_TASKS.json")
    }

    fn read_ledger(state: &State) -> Value {
        serde_json::from_slice(&std::fs::read(ledger_path(state)).unwrap()).unwrap()
    }

    fn reload_error(state: &State, ledger: &Value) -> String {
        std::fs::write(ledger_path(state), serde_json::to_vec(ledger).unwrap()).unwrap();
        match State::new(state.storage().base_path().to_path_buf()) {
            Ok(_) => panic!("a tampered ledger loaded"),
            Err(error) => format!("{error:#}"),
        }
    }

    #[test]
    fn a_task_without_a_role_gets_no_grant_and_keeps_the_old_schema() {
        let (_dir, state) = state();
        let task = register(&state, "task-plain", None).unwrap();
        assert!(task.role_grant.is_none());
        assert_eq!(read_ledger(&state)["schema_version"], 1);
    }

    #[test]
    fn registration_records_the_default_grant_for_an_unnamed_role() {
        let (_dir, state) = state();
        let task = register(&state, "task-default", Some("reviewer")).unwrap();
        let grant = task.role_grant.expect("a role gets a grant");
        assert_eq!(grant.role, "reviewer");
        assert_eq!(grant.source, RoleGrantSource::Default);
        assert_eq!(
            grant.tool_capabilities,
            vec![
                ToolCapabilityId::FileSystemRead,
                ToolCapabilityId::SystemInfo
            ]
        );
        assert!(grant.credential_refs.is_empty());

        let ledger = read_ledger(&state);
        assert_eq!(ledger["schema_version"], 4);
        // The grant survives a reload unchanged.
        let reloaded = State::new(state.storage().base_path().to_path_buf()).unwrap();
        let stored = reloaded
            .list_governed_tasks(&state.governed_project_id())
            .unwrap()
            .into_iter()
            .find(|stored| stored.id == task.id)
            .unwrap();
        assert_eq!(stored.role_grant, Some(grant));
    }

    #[test]
    fn the_project_policy_sets_the_grant_and_a_replay_keeps_the_first_one() {
        let (_dir, state) = state();
        set_policy(
            &state,
            json!({ "roles": { "reviewer": {
                "tool_capabilities": ["file_system_read"],
                "credential_refs": ["github-token"],
                "context_scopes": ["project_memory"]
            } } }),
        );
        let task = register(&state, "task-policy", Some("reviewer")).unwrap();
        let grant = task.role_grant.clone().unwrap();
        assert_eq!(grant.source, RoleGrantSource::ProjectPolicy);
        assert_eq!(
            grant.tool_capabilities,
            vec![ToolCapabilityId::FileSystemRead]
        );
        assert_eq!(grant.credential_refs[0].as_str(), "github-token");
        assert_eq!(grant.context_scopes, vec![ContextScope::ProjectMemory]);

        // Widening the policy afterwards changes nothing for this task: a
        // replay of the same registration returns the grant it already has.
        set_policy(
            &state,
            json!({ "roles": { "reviewer": { "tool_capabilities": ["network"] } } }),
        );
        let replay = register(&state, "task-policy", Some("reviewer")).unwrap();
        assert_eq!(replay.role_grant, Some(grant));

        // A new task picks up the new policy.
        let later = register(&state, "task-later", Some("reviewer")).unwrap();
        assert_eq!(
            later.role_grant.unwrap().tool_capabilities,
            vec![ToolCapabilityId::Network]
        );
    }

    #[test]
    fn a_policy_that_does_not_parse_refuses_registration_and_records_nothing() {
        let (_dir, state) = state();
        set_policy(
            &state,
            json!({ "roles": { "reviewer": { "tool_capability": ["network"] } } }),
        );
        let error = format!(
            "{:#}",
            register(&state, "task-typo", Some("reviewer")).unwrap_err()
        );
        assert!(error.contains("role_grants"), "{error}");
        assert!(state
            .list_governed_tasks(&state.governed_project_id())
            .unwrap()
            .is_empty());

        // A task with no role does not read the policy, so it still registers.
        register(&state, "task-plain", None).unwrap();
    }

    #[test]
    fn a_replay_succeeds_even_after_the_policy_stops_parsing() {
        let (_dir, state) = state();
        let task = register(&state, "task-replay", Some("reviewer")).unwrap();
        set_policy(
            &state,
            json!({ "roles": { "reviewer": { "tool_capabilities": null } } }),
        );
        let replay = register(&state, "task-replay", Some("reviewer")).unwrap();
        assert_eq!(replay.role_grant, task.role_grant);
    }

    #[test]
    fn an_orchestrator_cannot_be_granted_the_network() {
        let (_dir, state) = state();
        let task = register(
            &state,
            "task-orchestrator",
            Some(SUPER_ORCHESTRATOR_ROLE_ID),
        )
        .unwrap();
        assert_eq!(
            task.role_grant.unwrap().tool_capabilities,
            vec![ToolCapabilityId::SystemInfo]
        );

        set_policy(
            &state,
            json!({ "roles": { SUPER_ORCHESTRATOR_ROLE_ID: { "tool_capabilities": ["network"] } } }),
        );
        let error = format!(
            "{:#}",
            register(
                &state,
                "task-orchestrator-2",
                Some(SUPER_ORCHESTRATOR_ROLE_ID)
            )
            .unwrap_err()
        );
        assert!(error.contains("rule 14"), "{error}");
    }

    #[test]
    fn a_stored_grant_that_the_daemon_would_not_write_fails_closed() {
        let (_dir, state) = state();
        let task = register(&state, "task-tamper", Some(SUPER_ORCHESTRATOR_ROLE_ID)).unwrap();
        let ledger = read_ledger(&state);
        let id = task.id.as_str();

        let mut older = ledger.clone();
        older["schema_version"] = json!(3);
        let error = reload_error(&state, &older);
        assert!(error.contains("role grants"), "{error}");

        let mut widened = ledger.clone();
        widened["tasks"][id]["role_grant"]["tool_capabilities"] = json!(["network"]);
        let error = reload_error(&state, &widened);
        assert!(error.contains("rule 14"), "{error}");

        let mut other_role = ledger.clone();
        other_role["tasks"][id]["role_grant"]["role"] = json!("builder");
        let error = reload_error(&state, &other_role);
        assert!(error.contains("its role is"), "{error}");

        let mut orphan = ledger.clone();
        orphan["tasks"][id]
            .as_object_mut()
            .unwrap()
            .remove("role_assignment");
        orphan["tasks"][id]
            .as_object_mut()
            .unwrap()
            .remove("role_compatibility");
        let error = reload_error(&state, &orphan);
        assert!(error.contains("without a role assignment"), "{error}");

        let mut unsorted = ledger.clone();
        unsorted["tasks"][id]["role_grant"]["context_scopes"] =
            json!(["project_memory", "project_blackboard"]);
        let error = reload_error(&state, &unsorted);
        assert!(error.contains("canonical"), "{error}");

        // The untampered ledger still loads.
        std::fs::write(ledger_path(&state), serde_json::to_vec(&ledger).unwrap()).unwrap();
        State::new(state.storage().base_path().to_path_buf()).unwrap();
    }
}
