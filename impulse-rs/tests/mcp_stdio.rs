//! End-to-end check of `impulse-rs mcp serve --transport stdio` as a real MCP
//! client sees it: stdout carries nothing but one JSON-RPC message per line,
//! notifications get no reply, and both the legacy `initialize` handshake and
//! the stateless 2026-07-28 `server/discover` probe work on one connection.

use std::io::Write;
use std::process::{Command, Stdio};

#[test]
fn stdio_server_speaks_only_json_rpc_on_stdout() {
    let home = tempfile::tempdir().unwrap();
    let impulse_dir = home.path().join(".impulse");
    std::fs::create_dir_all(&impulse_dir).unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_impulse-rs"))
        .arg("--impulse-dir")
        .arg(&impulse_dir)
        .args(["mcp", "serve", "--transport", "stdio"])
        .env("HOME", home.path())
        .current_dir(home.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn impulse-rs mcp serve");

    let requests = [
        r#"{"jsonrpc":"2.0","id":0,"method":"initialize","params":{"protocolVersion":"2025-11-25","capabilities":{},"clientInfo":{"name":"e2e","version":"0"}}}"#,
        r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
        "",
        r#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#,
        r#"{"jsonrpc":"2.0","id":"discover","method":"server/discover","params":{"_meta":{"io.modelcontextprotocol/protocolVersion":"2026-07-28","io.modelcontextprotocol/clientCapabilities":{}}}}"#,
    ];
    {
        let mut stdin = child.stdin.take().unwrap();
        for request in requests {
            writeln!(stdin, "{request}").unwrap();
        }
        // Dropping stdin ends the session; the server exits on EOF.
    }
    let output = child.wait_with_output().unwrap();
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(
        output.status.success(),
        "server must exit cleanly on EOF; stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let replies: Vec<serde_json::Value> = stdout
        .lines()
        .map(|line| {
            serde_json::from_str(line)
                .unwrap_or_else(|e| panic!("stdout line is not JSON ({e}): {line:?}"))
        })
        .collect();
    assert_eq!(
        replies.len(),
        3,
        "one reply per request and none for the notification: {stdout}"
    );
    for reply in &replies {
        assert_eq!(reply["jsonrpc"], "2.0", "{reply}");
        assert!(reply.get("error").is_none(), "{reply}");
    }
    assert_eq!(replies[0]["id"], 0);
    assert_eq!(replies[0]["result"]["protocolVersion"], "2025-11-25");
    assert_eq!(replies[1]["id"], 1);
    assert!(!replies[1]["result"]["tools"].as_array().unwrap().is_empty());
    // A handshake-era session gets handshake-era results.
    assert!(replies[1]["result"].get("resultType").is_none());
    assert_eq!(replies[2]["id"], "discover");
    let discover = &replies[2]["result"];
    assert_eq!(discover["resultType"], "complete");
    assert_eq!(
        discover["supportedVersions"],
        serde_json::json!(["2026-07-28"])
    );
    assert!(discover["ttlMs"].is_u64());
    assert_eq!(discover["cacheScope"], "private");
}

/// An MCP client can launch the server from a directory that has no Impulse
/// folder. The server still answers, says why it has no capabilities manifest
/// on stderr, and leaves the client's directory as it found it.
#[test]
fn stdio_server_runs_without_an_impulse_folder_and_does_not_create_one() {
    let home = tempfile::tempdir().unwrap();
    let impulse_dir = home.path().join(".impulse");
    let mut child = Command::new(env!("CARGO_BIN_EXE_impulse-rs"))
        .arg("--impulse-dir")
        .arg(&impulse_dir)
        .args(["mcp", "serve", "--transport", "stdio"])
        .env("HOME", home.path())
        .current_dir(home.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn impulse-rs mcp serve");
    {
        let mut stdin = child.stdin.take().unwrap();
        writeln!(
            stdin,
            r#"{{"jsonrpc":"2.0","id":0,"method":"initialize","params":{{"protocolVersion":"2025-11-25","capabilities":{{}},"clientInfo":{{"name":"e2e","version":"0"}}}}}}"#
        )
        .unwrap();
        writeln!(
            stdin,
            r#"{{"jsonrpc":"2.0","id":1,"method":"resources/list"}}"#
        )
        .unwrap();
    }
    let output = child.wait_with_output().unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "stderr: {stderr}");
    assert!(stderr.contains("does not exist"), "stderr: {stderr}");

    let replies: Vec<serde_json::Value> = String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(replies.len(), 2, "{replies:?}");
    assert_eq!(replies[0]["result"]["protocolVersion"], "2025-11-25");
    assert_eq!(replies[1]["result"]["resources"], serde_json::json!([]));
    assert!(
        !impulse_dir.exists(),
        "mcp serve must not create an Impulse folder"
    );
}

/// `--daemon` is accepted and the server runs locally, as `mcp serve` never
/// talks to the daemon. Before, the daemon dispatcher printed "Use direct
/// mode" on stdout, which an MCP client reads as a broken JSON-RPC message.
#[test]
fn daemon_flag_still_serves_json_rpc_on_stdout() {
    let home = tempfile::tempdir().unwrap();
    let impulse_dir = home.path().join(".impulse");
    std::fs::create_dir_all(&impulse_dir).unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_impulse-rs"))
        .arg("--impulse-dir")
        .arg(&impulse_dir)
        // No daemon listens here; the server must not need one.
        .arg("--socket")
        .arg(home.path().join("no-daemon.sock"))
        .args(["--daemon", "mcp", "serve", "--transport", "stdio"])
        .env("HOME", home.path())
        .env_remove("IMPULSE_SOCKET_PATH")
        .current_dir(home.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn impulse-rs --daemon mcp serve");
    {
        let mut stdin = child.stdin.take().unwrap();
        writeln!(
            stdin,
            r#"{{"jsonrpc":"2.0","id":0,"method":"initialize","params":{{"protocolVersion":"2025-11-25","capabilities":{{}},"clientInfo":{{"name":"e2e","version":"0"}}}}}}"#
        )
        .unwrap();
    }
    let output = child.wait_with_output().unwrap();
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let replies: Vec<serde_json::Value> = stdout
        .lines()
        .map(|line| {
            serde_json::from_str(line)
                .unwrap_or_else(|e| panic!("stdout line is not JSON ({e}): {line:?}"))
        })
        .collect();
    assert_eq!(replies.len(), 1, "{stdout}");
    assert_eq!(replies[0]["result"]["protocolVersion"], "2025-11-25");
}
