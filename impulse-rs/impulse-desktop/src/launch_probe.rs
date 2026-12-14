//! Opt-in launch probe for packaged-app smoke tests.
//!
//! When [`LAUNCH_PROBE_ENV`] names a file, the cockpit waits inside the real
//! webview for the live host bridge status and the vendored xterm assets, then
//! writes one JSON [`LaunchProbeFile`] there. `scripts/smoke-macos-app.sh`
//! launches the packaged `.app` with the variable set and fails when no report
//! appears, a check is false, or the process exits. With the variable unset
//! (every normal launch) the hook returns immediately and does nothing.

use std::path::{Path, PathBuf};

use dioxus::prelude::*;
use serde::{Deserialize, Serialize};

use crate::host_bridge::LIVE_HOST_BRIDGE_STATUS;

/// Environment variable naming the file the probe report is written to.
pub const LAUNCH_PROBE_ENV: &str = "IMPULSE_DESKTOP_LAUNCH_PROBE";

/// How long the in-webview probe waits for every check to pass before it
/// reports whatever it observed.
pub const LAUNCH_PROBE_DEADLINE_MS: u64 = 20_000;

/// The in-webview probe. It polls until the live bridge has replaced the
/// manifest-only stubs and the local xterm script, addon, and stylesheet have
/// loaded, or until the deadline passes, then sends one observation back.
///
/// The script pins its eval channel on `window` before it sends. Dioxus frees an
/// eval's Rust side when the webview garbage-collects the JS channel, and that
/// free can be handled before the Rust task reads the message already queued,
/// so an unpinned probe could lose its report ("eval has already ran"). The
/// probe runs once per opted-in launch, so the pinned channel costs nothing.
pub const LAUNCH_PROBE_SCRIPT: &str = concat!(
    r#"
await (async () => {
  const started = Date.now();
  const deadline = started + "#,
    "20000",
    r#";
  const expectedStatus = ""#,
    "dioxus-eval-bridge-ready",
    r#"";
  const cssLoaded = () => {
    const link = document.querySelector('link[data-impulse-terminal-asset="xterm-css"]');
    if (!link || !link.sheet) { return false; }
    try { return link.sheet.cssRules.length > 0; } catch (_) { return true; }
  };
  const sample = () => {
    const root = document.documentElement;
    return {
      host_status: root?.getAttribute("data-impulse-host-status") ?? "",
      host_kind: root?.getAttribute("data-impulse-host-kind") ?? "",
      xterm_terminal: typeof window.Terminal === "function",
      xterm_fit_addon: typeof window.FitAddon?.FitAddon === "function",
      xterm_css: cssLoaded(),
      page_url: String(window.location?.href ?? ""),
      elapsed_ms: Date.now() - started,
    };
  };
  for (;;) {
    const observed = sample();
    const ready = observed.host_status === expectedStatus
      && observed.xterm_terminal
      && observed.xterm_fit_addon
      && observed.xterm_css;
    if (ready || Date.now() >= deadline) {
      window.__impulseLaunchProbeChannel = dioxus;
      dioxus.send(observed);
      return;
    }
    await new Promise((resolve) => setTimeout(resolve, 100));
  }
})();
"#
);

/// What the probe observed inside the webview.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LaunchProbeObservation {
    pub host_status: String,
    pub host_kind: String,
    pub xterm_terminal: bool,
    pub xterm_fit_addon: bool,
    pub xterm_css: bool,
    pub page_url: String,
    pub elapsed_ms: u64,
}

impl LaunchProbeObservation {
    /// True when the live bridge is installed and every local xterm asset loaded.
    pub fn passed(&self) -> bool {
        self.host_status == LIVE_HOST_BRIDGE_STATUS
            && self.xterm_terminal
            && self.xterm_fit_addon
            && self.xterm_css
    }
}

/// The JSON document written to the probe file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LaunchProbeFile {
    pub passed: bool,
    pub observation: Option<LaunchProbeObservation>,
    pub error: Option<String>,
}

impl LaunchProbeFile {
    pub fn from_observation(observation: LaunchProbeObservation) -> Self {
        Self {
            passed: observation.passed(),
            observation: Some(observation),
            error: None,
        }
    }

    pub fn from_error(error: impl Into<String>) -> Self {
        Self {
            passed: false,
            observation: None,
            error: Some(error.into()),
        }
    }
}

/// The probe file named by [`LAUNCH_PROBE_ENV`], if any.
pub fn launch_probe_path() -> Option<PathBuf> {
    let value = std::env::var_os(LAUNCH_PROBE_ENV)?;
    if value.is_empty() {
        return None;
    }
    Some(PathBuf::from(value))
}

/// Write the report atomically (temp file, then rename) so a polling smoke
/// script never reads a partial document.
pub fn write_launch_probe_file(path: &Path, report: &LaunchProbeFile) -> std::io::Result<()> {
    let body = serde_json::to_string(report).map_err(std::io::Error::other)?;
    let mut temp = path.as_os_str().to_owned();
    temp.push(".partial");
    let temp = PathBuf::from(temp);
    std::fs::write(&temp, body)?;
    std::fs::rename(&temp, path)
}

/// Mount the probe. A no-op unless [`LAUNCH_PROBE_ENV`] is set.
pub fn use_launch_probe() {
    use_future(move || async move {
        let Some(path) = launch_probe_path() else {
            return;
        };
        let mut eval = document::eval(LAUNCH_PROBE_SCRIPT);
        let report = match eval.recv::<LaunchProbeObservation>().await {
            Ok(observation) => LaunchProbeFile::from_observation(observation),
            Err(error) => LaunchProbeFile::from_error(format!("launch probe eval failed: {error}")),
        };
        if let Err(error) = write_launch_probe_file(&path, &report) {
            eprintln!("failed to write launch probe {}: {error}", path.display());
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn observation() -> LaunchProbeObservation {
        LaunchProbeObservation {
            host_status: LIVE_HOST_BRIDGE_STATUS.to_string(),
            host_kind: "dioxus".to_string(),
            xterm_terminal: true,
            xterm_fit_addon: true,
            xterm_css: true,
            page_url: "dioxus://index.html/".to_string(),
            elapsed_ms: 120,
        }
    }

    #[test]
    fn probe_script_tracks_the_live_bridge_and_shell_asset_contract() {
        assert!(LAUNCH_PROBE_SCRIPT.contains(LIVE_HOST_BRIDGE_STATUS));
        assert!(LAUNCH_PROBE_SCRIPT.contains(&LAUNCH_PROBE_DEADLINE_MS.to_string()));
        assert!(LAUNCH_PROBE_SCRIPT.contains("data-impulse-host-status"));
        assert!(LAUNCH_PROBE_SCRIPT.contains("window.Terminal"));
        assert!(LAUNCH_PROBE_SCRIPT.contains("window.FitAddon?.FitAddon"));
        assert!(LAUNCH_PROBE_SCRIPT.contains("dioxus.send(observed)"));
        // The loop is awaited and the channel pinned, so a garbage
        // collection cannot free the eval before Rust reads the report.
        assert!(LAUNCH_PROBE_SCRIPT.contains("await (async () => {"));
        assert!(LAUNCH_PROBE_SCRIPT.contains("window.__impulseLaunchProbeChannel = dioxus;"));
        // The stylesheet check keys off the shell's own asset tag.
        assert!(LAUNCH_PROBE_SCRIPT.contains(r#"data-impulse-terminal-asset="xterm-css""#));
    }

    #[test]
    fn observation_passes_only_with_live_bridge_and_every_xterm_asset() {
        assert!(observation().passed());

        let pending = LaunchProbeObservation {
            host_status: crate::host_commands::PENDING_HOST_BOOTSTRAP_STATUS.to_string(),
            ..observation()
        };
        assert!(!pending.passed());

        for broken in [
            LaunchProbeObservation {
                xterm_terminal: false,
                ..observation()
            },
            LaunchProbeObservation {
                xterm_fit_addon: false,
                ..observation()
            },
            LaunchProbeObservation {
                xterm_css: false,
                ..observation()
            },
        ] {
            assert!(!broken.passed());
            assert!(!LaunchProbeFile::from_observation(broken).passed);
        }
    }

    #[test]
    fn report_file_is_written_whole_and_round_trips() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("launch-probe.json");

        let report = LaunchProbeFile::from_observation(observation());
        write_launch_probe_file(&path, &report).expect("write report");

        let body = std::fs::read_to_string(&path).expect("read report");
        assert!(body.contains(r#""passed":true"#));
        let parsed: LaunchProbeFile = serde_json::from_str(&body).expect("parse report");
        assert_eq!(parsed, report);
        assert!(!dir.path().join("launch-probe.json.partial").exists());

        let failed = LaunchProbeFile::from_error("eval channel closed");
        write_launch_probe_file(&path, &failed).expect("overwrite report");
        let body = std::fs::read_to_string(&path).expect("read report");
        assert!(body.contains(r#""passed":false"#));
        assert!(body.contains("eval channel closed"));
    }
}
