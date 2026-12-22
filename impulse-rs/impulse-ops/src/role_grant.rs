//! Role grants (ADR-0025 rules 12 to 14).
//!
//! A [`RoleGrant`] is what one role may use on one task: the tool
//! capabilities (from the same deny-by-default set as the daemon's remote tool
//! context), named credential references, the context scopes it may read, and
//! the verification profile. The daemon resolves it once, at registration,
//! from the task's role assignment and the project's `role_grants` policy, and
//! records it with the task. Nothing widens it afterwards (rule 13).
//!
//! A credential reference is a name, never a secret: the existing credential
//! providers turn it into a value at launch (rule 14). Orchestrator roles
//! (ADR-0024 rule 1) can never hold a file, shell, code, or network
//! capability, whatever the policy says.

use std::collections::BTreeMap;

use serde::de::Error as _;
use serde::{Deserialize, Serialize};

use crate::governed_task::GovernedVerificationProfile;
use crate::role_assignment::{AgentRoleAssignment, AgentRoleId};
use crate::ToolCapabilityId;

/// The per-user orchestrator above projects (ADR-0024 rule 1).
pub const SUPER_ORCHESTRATOR_ROLE_ID: &str = "super_orchestrator";
/// The orchestrator inside one workspace (ADR-0024 rule 1).
pub const WORKSPACE_ORCHESTRATOR_ROLE_ID: &str = "workspace_orchestrator";

/// Longest credential reference name, in bytes.
pub const MAX_CREDENTIAL_REF_BYTES: usize = 128;

/// True for the roles that rule 14 keeps away from files, shells, code, and
/// the network.
pub fn is_orchestrator_role(role: &AgentRoleId) -> bool {
    role.as_str() == SUPER_ORCHESTRATOR_ROLE_ID || role.as_str() == WORKSPACE_ORCHESTRATOR_ROLE_ID
}

/// True for a role id that differs from an orchestrator id only in case or in
/// `-` for `_`, such as `Super-Orchestrator`. Such an id is refused outright:
/// as an ordinary role it would escape rule 14.
pub fn is_orchestrator_look_alike(role: &AgentRoleId) -> bool {
    if is_orchestrator_role(role) {
        return false;
    }
    let normalized = role.as_str().to_ascii_lowercase().replace('-', "_");
    normalized == SUPER_ORCHESTRATOR_ROLE_ID || normalized == WORKSPACE_ORCHESTRATOR_ROLE_ID
}

/// Tool capabilities an orchestrator grant may never hold (rule 14): reading
/// or writing files, running code, and reaching the network.
pub fn forbidden_for_orchestrator(capability: ToolCapabilityId) -> bool {
    matches!(
        capability,
        ToolCapabilityId::FileSystemRead
            | ToolCapabilityId::FileSystemWrite
            | ToolCapabilityId::Network
            | ToolCapabilityId::PythonExec
    )
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum RoleGrantError {
    #[error(
        "invalid credential reference `{0}`: use 1 to {MAX_CREDENTIAL_REF_BYTES} letters, digits, `.`, `_` or `-`"
    )]
    InvalidCredentialRef(String),
    #[error("invalid role grant policy: {0}")]
    InvalidPolicy(String),
    #[error(
        "orchestrator role `{role}` cannot be granted the `{capability}` tool capability (ADR-0025 rule 14)"
    )]
    ForbiddenForOrchestrator { role: String, capability: String },
    #[error(
        "role `{0}` is too close to an orchestrator role id; use `{SUPER_ORCHESTRATOR_ROLE_ID}` or `{WORKSPACE_ORCHESTRATOR_ROLE_ID}` exactly, or another name"
    )]
    OrchestratorLookAlike(String),
    #[error("role grant is not in canonical form: {0}")]
    NotCanonical(&'static str),
}

/// A named credential, resolved to a secret only at launch by the configured
/// credential provider. It is the provider's key, never the secret itself.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(transparent)]
pub struct CredentialRef(String);

impl CredentialRef {
    pub fn try_new(value: impl Into<String>) -> Result<Self, RoleGrantError> {
        let value = value.into();
        let valid = !value.is_empty()
            && value.len() <= MAX_CREDENTIAL_REF_BYTES
            && value
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'));
        if !valid {
            return Err(RoleGrantError::InvalidCredentialRef(value));
        }
        Ok(Self(value))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl<'de> Deserialize<'de> for CredentialRef {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let value = String::deserialize(deserializer)?;
        Self::try_new(value).map_err(D::Error::custom)
    }
}

/// Project stores a role may read, sorted by wire name in a grant. Every one is partitioned by project
/// (ADR-0025 rule 11); workspace and global scopes are not grantable until
/// their stores exist.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ContextScope {
    ProjectMemory,
    ProjectBlackboard,
}

impl ContextScope {
    /// The wire name, which is also the canonical sort key: a stored grant's
    /// order must not depend on the order the variants are declared in.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ProjectMemory => "project_memory",
            Self::ProjectBlackboard => "project_blackboard",
        }
    }
}

/// Where a grant's sets came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RoleGrantSource {
    /// The role had no entry in the project's policy.
    Default,
    /// The project's `role_grants` policy named the role.
    ProjectPolicy,
}

/// What one role may use on one task, fixed for the run (rules 12 and 13).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RoleGrant {
    pub role: AgentRoleId,
    /// Sorted by name, no duplicates.
    pub tool_capabilities: Vec<ToolCapabilityId>,
    /// Sorted, no duplicates.
    pub credential_refs: Vec<CredentialRef>,
    /// Sorted, no duplicates.
    pub context_scopes: Vec<ContextScope>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verification_profile: Option<GovernedVerificationProfile>,
    pub source: RoleGrantSource,
}

impl RoleGrant {
    fn canonical(
        role: AgentRoleId,
        mut tool_capabilities: Vec<ToolCapabilityId>,
        mut credential_refs: Vec<CredentialRef>,
        mut context_scopes: Vec<ContextScope>,
        verification_profile: Option<GovernedVerificationProfile>,
        source: RoleGrantSource,
    ) -> Self {
        tool_capabilities.sort_by_key(|capability| capability.as_str());
        tool_capabilities.dedup();
        credential_refs.sort();
        credential_refs.dedup();
        context_scopes.sort_by_key(|scope| scope.as_str());
        context_scopes.dedup();
        Self {
            role,
            tool_capabilities,
            credential_refs,
            context_scopes,
            verification_profile,
            source,
        }
    }

    pub fn allows_tool_capability(&self, capability: ToolCapabilityId) -> bool {
        self.tool_capabilities.contains(&capability)
    }

    pub fn allows_credential(&self, reference: &CredentialRef) -> bool {
        self.credential_refs.contains(reference)
    }

    pub fn allows_context_scope(&self, scope: ContextScope) -> bool {
        self.context_scopes.contains(&scope)
    }

    /// True when every capability, credential, and scope in `self` is also in
    /// `parent`: a delegated grant must stay within the delegating role's
    /// grant (rule 13). The verification profile is not a permission, so it
    /// does not take part.
    pub fn is_within(&self, parent: &RoleGrant) -> bool {
        self.tool_capabilities
            .iter()
            .all(|capability| parent.allows_tool_capability(*capability))
            && self
                .credential_refs
                .iter()
                .all(|reference| parent.allows_credential(reference))
            && self
                .context_scopes
                .iter()
                .all(|scope| parent.allows_context_scope(*scope))
    }
    /// Check a stored grant's shape: canonical order and rule 14. This catches
    /// a grant no daemon could write; it cannot tell a hand edit that stays
    /// within those limits from the daemon's own record.
    pub fn validate(&self) -> Result<(), RoleGrantError> {
        if self
            .tool_capabilities
            .windows(2)
            .any(|pair| pair[0].as_str() >= pair[1].as_str())
        {
            return Err(RoleGrantError::NotCanonical("tool_capabilities"));
        }
        if self
            .credential_refs
            .windows(2)
            .any(|pair| pair[0] >= pair[1])
        {
            return Err(RoleGrantError::NotCanonical("credential_refs"));
        }
        if self
            .context_scopes
            .windows(2)
            .any(|pair| pair[0].as_str() >= pair[1].as_str())
        {
            return Err(RoleGrantError::NotCanonical("context_scopes"));
        }
        refuse_orchestrator_capabilities(&self.role, &self.tool_capabilities)
    }
}

fn refuse_orchestrator_capabilities(
    role: &AgentRoleId,
    capabilities: &[ToolCapabilityId],
) -> Result<(), RoleGrantError> {
    if is_orchestrator_look_alike(role) {
        return Err(RoleGrantError::OrchestratorLookAlike(role.to_string()));
    }
    if !is_orchestrator_role(role) {
        return Ok(());
    }
    match capabilities
        .iter()
        .find(|capability| forbidden_for_orchestrator(**capability))
    {
        Some(capability) => Err(RoleGrantError::ForbiddenForOrchestrator {
            role: role.to_string(),
            capability: wire_name(*capability),
        }),
        None => Ok(()),
    }
}

/// The name a capability has in JSON (`file_system_read`), which is what a
/// policy author wrote.
fn wire_name(capability: ToolCapabilityId) -> String {
    serde_json::to_value(capability)
        .ok()
        .and_then(|value| value.as_str().map(str::to_string))
        .unwrap_or_else(|| capability.as_str().to_string())
}

/// One role's entry in the project's policy. Every field replaces the default
/// for that field when present.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RoleGrantPolicyEntry {
    #[serde(default, deserialize_with = "present_list")]
    pub tool_capabilities: Option<Vec<ToolCapabilityId>>,
    #[serde(default, deserialize_with = "present_list")]
    pub credential_refs: Option<Vec<CredentialRef>>,
    #[serde(default, deserialize_with = "present_list")]
    pub context_scopes: Option<Vec<ContextScope>>,
}

/// A field that is present must be a list. `null` is refused rather than read
/// as "not named", which would give the role the default instead of nothing.
fn present_list<'de, D, T>(deserializer: D) -> Result<Option<Vec<T>>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    match Option::<Vec<T>>::deserialize(deserializer)? {
        Some(list) => Ok(Some(list)),
        None => Err(D::Error::custom(
            "a role grant field may not be null; write [] to grant nothing",
        )),
    }
}

/// The project's `role_grants` section of `.impulse/config.json`:
///
/// ```json
/// { "roles": { "builder": { "tool_capabilities": ["file_system_read"],
///                          "credential_refs": ["github-token"] } } }
/// ```
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RoleGrantPolicy {
    roles: BTreeMap<String, RoleGrantPolicyEntry>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RoleGrantPolicySection {
    #[serde(default)]
    roles: BTreeMap<String, RoleGrantPolicyEntry>,
}

impl RoleGrantPolicy {
    /// Parse the raw config section. `null` (no section) is the empty policy.
    /// Anything else must parse exactly, and an orchestrator entry may not
    /// name a capability rule 14 forbids, so a policy cannot ask for what it
    /// would never get.
    pub fn from_section(section: &serde_json::Value) -> Result<Self, RoleGrantError> {
        if section.is_null() {
            return Ok(Self::default());
        }
        // serde would also read a struct from a list, by position.
        let entries_are_objects = match section.get("roles") {
            None => true,
            Some(roles) => roles
                .as_object()
                .is_some_and(|roles| roles.values().all(serde_json::Value::is_object)),
        };
        if !section.is_object() || !entries_are_objects {
            return Err(RoleGrantError::InvalidPolicy(
                "the section, `roles`, and each role's entry must be objects".to_string(),
            ));
        }
        let parsed: RoleGrantPolicySection = serde_json::from_value(section.clone())
            .map_err(|error| RoleGrantError::InvalidPolicy(error.to_string()))?;
        for (role, entry) in &parsed.roles {
            let role = AgentRoleId::try_new(role.clone())
                .map_err(|error| RoleGrantError::InvalidPolicy(error.to_string()))?;
            refuse_orchestrator_capabilities(
                &role,
                entry.tool_capabilities.as_deref().unwrap_or(&[]),
            )?;
        }
        Ok(Self {
            roles: parsed.roles,
        })
    }

    pub fn entry(&self, role: &AgentRoleId) -> Option<&RoleGrantPolicyEntry> {
        self.roles.get(role.as_str())
    }
}

/// Tool capabilities a role gets when the policy does not name it: the
/// daemon's existing deny-by-default remote set for every role but an
/// orchestrator, which gets only system information.
pub fn default_tool_capabilities(role: &AgentRoleId) -> Vec<ToolCapabilityId> {
    if is_orchestrator_role(role) {
        vec![ToolCapabilityId::SystemInfo]
    } else {
        vec![
            ToolCapabilityId::FileSystemRead,
            ToolCapabilityId::SystemInfo,
        ]
    }
}

/// Context scopes a role gets when the policy does not name them: both
/// project stores.
pub fn default_context_scopes() -> Vec<ContextScope> {
    vec![ContextScope::ProjectBlackboard, ContextScope::ProjectMemory]
}

/// Resolve the grant for one role assignment on one task (rule 12).
pub fn resolve_role_grant(
    assignment: &AgentRoleAssignment,
    verification_profile: Option<GovernedVerificationProfile>,
    policy: &RoleGrantPolicy,
) -> Result<RoleGrant, RoleGrantError> {
    let role = assignment.role.clone();
    let entry = policy.entry(&role);
    let source = if entry.is_some() {
        RoleGrantSource::ProjectPolicy
    } else {
        RoleGrantSource::Default
    };
    let entry = entry.cloned().unwrap_or_default();
    let tool_capabilities = entry
        .tool_capabilities
        .unwrap_or_else(|| default_tool_capabilities(&role));
    refuse_orchestrator_capabilities(&role, &tool_capabilities)?;
    let grant = RoleGrant::canonical(
        role,
        tool_capabilities,
        entry.credential_refs.unwrap_or_default(),
        entry.context_scopes.unwrap_or_else(default_context_scopes),
        verification_profile,
        source,
    );
    grant.validate()?;
    Ok(grant)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::role_assignment::canonical_governed_builder_assignment;
    use serde_json::json;

    fn assignment(role: &str) -> AgentRoleAssignment {
        AgentRoleAssignment {
            role: AgentRoleId::try_new(role).unwrap(),
            requirements: Vec::new(),
        }
    }

    #[test]
    fn default_grant_is_the_deny_by_default_set() {
        let grant = resolve_role_grant(
            &canonical_governed_builder_assignment(),
            Some(GovernedVerificationProfile::RustWorkspaceV1),
            &RoleGrantPolicy::default(),
        )
        .unwrap();
        assert_eq!(grant.source, RoleGrantSource::Default);
        assert_eq!(
            grant.tool_capabilities,
            vec![
                ToolCapabilityId::FileSystemRead,
                ToolCapabilityId::SystemInfo
            ]
        );
        assert!(grant.credential_refs.is_empty());
        assert_eq!(grant.context_scopes, default_context_scopes());
        assert_eq!(
            grant.verification_profile,
            Some(GovernedVerificationProfile::RustWorkspaceV1)
        );
        grant.validate().unwrap();
    }

    #[test]
    fn policy_entry_replaces_defaults_and_is_canonical() {
        let policy = RoleGrantPolicy::from_section(&json!({
            "roles": {
                "builder": {
                    "tool_capabilities": ["system_info", "file_system_write", "filesystem_read", "system_info"],
                    "credential_refs": ["zeta", "github-token", "zeta"]
                }
            }
        }))
        .unwrap();
        let grant = resolve_role_grant(&assignment("builder"), None, &policy).unwrap();
        assert_eq!(grant.source, RoleGrantSource::ProjectPolicy);
        assert_eq!(
            grant.tool_capabilities,
            vec![
                ToolCapabilityId::FileSystemRead,
                ToolCapabilityId::FileSystemWrite,
                ToolCapabilityId::SystemInfo
            ]
        );
        assert_eq!(
            grant
                .credential_refs
                .iter()
                .map(CredentialRef::as_str)
                .collect::<Vec<_>>(),
            vec!["github-token", "zeta"]
        );
        // Context scopes were not named, so they keep the default.
        assert_eq!(grant.context_scopes, default_context_scopes());
        grant.validate().unwrap();
    }

    #[test]
    fn an_empty_list_in_policy_grants_nothing() {
        let policy = RoleGrantPolicy::from_section(&json!({
            "roles": { "reviewer": { "tool_capabilities": [], "context_scopes": [] } }
        }))
        .unwrap();
        let grant = resolve_role_grant(&assignment("reviewer"), None, &policy).unwrap();
        assert!(grant.tool_capabilities.is_empty());
        assert!(grant.context_scopes.is_empty());
        assert!(!grant.allows_tool_capability(ToolCapabilityId::SystemInfo));
    }

    #[test]
    fn orchestrators_never_get_files_shell_code_or_network() {
        let grant = resolve_role_grant(
            &assignment(SUPER_ORCHESTRATOR_ROLE_ID),
            None,
            &RoleGrantPolicy::default(),
        )
        .unwrap();
        assert_eq!(grant.tool_capabilities, vec![ToolCapabilityId::SystemInfo]);

        for capability in [
            "file_system_read",
            "file_system_write",
            "network",
            "python_exec",
        ] {
            let error = RoleGrantPolicy::from_section(&json!({
                "roles": { WORKSPACE_ORCHESTRATOR_ROLE_ID: { "tool_capabilities": [capability] } }
            }))
            .unwrap_err();
            assert!(
                matches!(error, RoleGrantError::ForbiddenForOrchestrator { .. }),
                "{capability}: {error}"
            );
        }

        let forged = RoleGrant {
            role: AgentRoleId::try_new(SUPER_ORCHESTRATOR_ROLE_ID).unwrap(),
            tool_capabilities: vec![ToolCapabilityId::Network],
            credential_refs: Vec::new(),
            context_scopes: Vec::new(),
            verification_profile: None,
            source: RoleGrantSource::Default,
        };
        assert!(matches!(
            forged.validate(),
            Err(RoleGrantError::ForbiddenForOrchestrator { .. })
        ));
    }

    #[test]
    fn policy_typos_and_bad_names_are_refused() {
        for section in [
            json!({ "role": {} }),
            json!({ "roles": { "builder": { "tool_capability": [] } } }),
            json!({ "roles": { "builder": { "tool_capabilities": ["shell"] } } }),
            json!({ "roles": { "builder": { "credential_refs": ["has space"] } } }),
            json!({ "roles": { "builder": { "credential_refs": [""] } } }),
            json!({ "roles": { "builder": { "context_scopes": ["global_memory"] } } }),
            json!({ "roles": { "bad role": {} } }),
            json!([]),
            json!({ "roles": { "builder": [] } }),
            json!({ "roles": { "builder": [["network"]] } }),
        ] {
            assert!(
                RoleGrantPolicy::from_section(&section).is_err(),
                "accepted {section}"
            );
        }
        assert!(CredentialRef::try_new("a".repeat(MAX_CREDENTIAL_REF_BYTES)).is_ok());
        assert!(CredentialRef::try_new("a".repeat(MAX_CREDENTIAL_REF_BYTES + 1)).is_err());
    }
    #[test]
    fn orchestrator_look_alikes_are_refused() {
        for role in [
            "Super_Orchestrator",
            "super-orchestrator",
            "WORKSPACE-ORCHESTRATOR",
        ] {
            let error = resolve_role_grant(&assignment(role), None, &RoleGrantPolicy::default())
                .unwrap_err();
            assert!(
                matches!(error, RoleGrantError::OrchestratorLookAlike(_)),
                "{role}: {error}"
            );
            assert!(RoleGrantPolicy::from_section(&json!({ "roles": { role: {} } })).is_err());
        }
        // An unrelated name that merely contains the word is an ordinary role.
        resolve_role_grant(
            &assignment("orchestrator_helper"),
            None,
            &RoleGrantPolicy::default(),
        )
        .unwrap();
    }

    #[test]
    fn a_null_field_is_refused_instead_of_meaning_the_default() {
        for field in ["tool_capabilities", "credential_refs", "context_scopes"] {
            let error = RoleGrantPolicy::from_section(&json!({
                "roles": { "builder": { field: null } }
            }))
            .unwrap_err();
            assert!(error.to_string().contains("null"), "{field}: {error}");
        }
    }

    #[test]
    fn canonical_order_is_by_wire_name() {
        assert_eq!(
            default_context_scopes()
                .iter()
                .map(|scope| scope.as_str())
                .collect::<Vec<_>>(),
            vec!["project_blackboard", "project_memory"]
        );
        let error = RoleGrantPolicy::from_section(&json!({
            "roles": { SUPER_ORCHESTRATOR_ROLE_ID: { "tool_capabilities": ["filesystem_read"] } }
        }))
        .unwrap_err();
        assert!(error.to_string().contains("`file_system_read`"), "{error}");
    }

    #[test]
    fn delegated_grant_must_stay_within_parent() {
        let parent = resolve_role_grant(
            &assignment("builder"),
            None,
            &RoleGrantPolicy::from_section(&json!({
                "roles": { "builder": {
                    "tool_capabilities": ["file_system_read", "file_system_write"],
                    "credential_refs": ["github-token"]
                } }
            }))
            .unwrap(),
        )
        .unwrap();
        let narrower = resolve_role_grant(
            &assignment("helper"),
            None,
            &RoleGrantPolicy::from_section(&json!({
                "roles": { "helper": {
                    "tool_capabilities": ["file_system_read"],
                    "context_scopes": ["project_memory"]
                } }
            }))
            .unwrap(),
        )
        .unwrap();
        assert!(narrower.is_within(&parent));
        let wider = resolve_role_grant(
            &assignment("helper"),
            None,
            &RoleGrantPolicy::from_section(&json!({
                "roles": { "helper": { "tool_capabilities": ["network"] } }
            }))
            .unwrap(),
        )
        .unwrap();
        assert!(!wider.is_within(&parent));
        let other_secret = resolve_role_grant(
            &assignment("helper"),
            None,
            &RoleGrantPolicy::from_section(&json!({
                "roles": { "helper": { "tool_capabilities": [], "credential_refs": ["aws-key"] } }
            }))
            .unwrap(),
        )
        .unwrap();
        assert!(!other_secret.is_within(&parent));
    }

    #[test]
    fn stored_grant_must_be_canonical_and_roundtrips() {
        let grant = resolve_role_grant(
            &canonical_governed_builder_assignment(),
            None,
            &RoleGrantPolicy::default(),
        )
        .unwrap();
        let text = serde_json::to_string(&grant).unwrap();
        let back: RoleGrant = serde_json::from_str(&text).unwrap();
        assert_eq!(back, grant);

        let mut unsorted = grant.clone();
        unsorted.tool_capabilities.reverse();
        assert_eq!(
            unsorted.validate(),
            Err(RoleGrantError::NotCanonical("tool_capabilities"))
        );
        let mut duplicate = grant;
        duplicate.context_scopes.push(ContextScope::ProjectMemory);
        assert_eq!(
            duplicate.validate(),
            Err(RoleGrantError::NotCanonical("context_scopes"))
        );
        assert!(serde_json::from_str::<RoleGrant>(
            r#"{"role":"builder","tool_capabilities":[],"credential_refs":[],"context_scopes":[],"source":"default","secret":"x"}"#
        )
        .is_err());
    }
}
