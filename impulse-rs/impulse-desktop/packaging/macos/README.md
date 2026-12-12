# macOS packaging

Bundle metadata and the icon for the Dioxus cockpit `.app`. They moved here from the frozen
`impulse-gui` crate (EGUI decommission R1: "move bundle metadata/icon ownership out of
`impulse-gui`").

- `Info.plist`: template. `scripts/build-macos-app.sh` replaces `__VERSION__` and copies it to
  `Impulse.app/Contents/Info.plist`. The bundle identifier `com.impulse.ai` is carried over from
  the legacy bundle; change it here before the first Developer ID signed release if needed.
- `Impulse.icns`: app icon, copied from `impulse-gui/resources/Impulse.icns`.
- `Impulse.entitlements`: hardened runtime entitlements for Developer ID signing (empty on
  purpose; the file says why).

Build and smoke-test from `impulse-rs/`:

```bash
scripts/build-macos-app.sh                    # Impulse.app + Impulse-macos-<arch>.dmg
scripts/smoke-macos-app.sh target/macos-bundle/<target>/Impulse.app
```

Bundle layout:

```
Impulse.app/Contents/
  Info.plist
  MacOS/impulse-desktop        Dioxus cockpit (CFBundleExecutable)
  MacOS/impulse-rs             control CLI and daemon, found beside the cockpit by daemon_ops
  MacOS/ion                    native runtime, found beside the cockpit by runtime.rs
  Resources/Impulse.icns
  Resources/assets/vendor/xterm/   served by dioxus-desktop from Contents/Resources on macOS
```

Locally the build does not sign unless you pass `--codesign-identity` (`-` for ad-hoc, or a
Developer ID Application identity, which also applies `Impulse.entitlements` and signs the DMG).
In CI, `release.yml` signs, notarizes and staples when the Apple secrets exist; see
[`SIGNING.md`](SIGNING.md) for the secrets and how to make them. Without them the DMG is
unsigned and Gatekeeper quarantines a downloaded copy.
