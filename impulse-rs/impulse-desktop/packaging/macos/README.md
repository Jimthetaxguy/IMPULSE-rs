# macOS packaging

Bundle metadata and the icon for the Dioxus cockpit `.app`. They moved here from the frozen
`impulse-gui` crate (EGUI decommission R1: "move bundle metadata/icon ownership out of
`impulse-gui`").

- `Info.plist`: template. `scripts/build-macos-app.sh` replaces `__VERSION__` and copies it to
  `Impulse.app/Contents/Info.plist`. The bundle identifier `com.impulse.ai` is carried over from
  the legacy bundle; change it here before the first Developer ID signed release if needed.
- `Impulse.icns`: app icon, copied from `impulse-gui/resources/Impulse.icns`.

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

The build does not sign or notarize. A downloaded DMG is quarantined by Gatekeeper until the
bundle is signed with a Developer ID and notarized; pass `--codesign-identity` once one is chosen.
