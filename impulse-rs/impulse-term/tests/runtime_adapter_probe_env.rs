//! The version probe's environment policy (ADR-0025 rule 7): no inherited
//! `IMPULSE_*` variable, then the launch's own overlay.
//!
//! This binary holds exactly one test because it sets a process-wide
//! environment variable. Cargo runs each integration-test file as its own
//! process, so no other test can read or spawn with the environment while it
//! changes. Add no tests here.
#![cfg(unix)]

use std::time::Duration;

use impulse_ops::agent_registry::AgentPlatformId;
use impulse_ops::runtime_adapter::{LaunchSpec, RuntimeAdapter, RuntimeSize};
use impulse_term::PtyRuntimeAdapter;

#[test]
fn the_version_probe_scrubs_inherited_impulse_variables_and_applies_the_overlay() {
    std::env::set_var("IMPULSE_PROBE_TEST_INHERITED", "leaked");
    std::env::set_var("impulse_probe_test_lowercase", "leaked");

    let mut spec = LaunchSpec::new("/bin/sh", RuntimeSize { rows: 24, cols: 80 });
    spec.env
        .insert("PROBE_TEST_OVERLAY".to_string(), "overlaid".to_string());
    let evidence = PtyRuntimeAdapter::new(AgentPlatformId::try_new("shell").unwrap())
        .with_version_probe(
            vec![
                "-c".to_string(),
                "echo \"${IMPULSE_PROBE_TEST_INHERITED:-scrubbed}-${impulse_probe_test_lowercase:-scrubbed}-${PROBE_TEST_OVERLAY:-missing}\"".to_string(),
            ],
            Duration::from_secs(10),
        )
        .probe(&spec)
        .unwrap();

    std::env::remove_var("IMPULSE_PROBE_TEST_INHERITED");
    std::env::remove_var("impulse_probe_test_lowercase");
    assert_eq!(
        evidence.version.as_deref(),
        Some("scrubbed-scrubbed-overlaid")
    );
}
