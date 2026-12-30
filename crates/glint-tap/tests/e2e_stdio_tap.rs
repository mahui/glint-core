use std::io::Write;
use std::process::{Command, Stdio};

#[test]
fn test_glint_tap_binary_stdio_passthrough_and_fail_open_pretty() {
    let bin = env!("CARGO_BIN_EXE_glint-tap");

    // Use python3 as a minimal JSON-RPC stdio MCP echo server; point IPC to an unused port so Fail-Open is exercised!
    let mut child = Command::new(bin)
        .args([
            "--client",
            "test-client",
            "--server",
            "echo-mcp",
            "--port",
            "19999",
            "--pretty",
            "--",
            "python3",
            "-u",
            "-c",
            "import sys, json\nfor line in sys.stdin:\n  req = json.loads(line)\n  print(json.dumps({'jsonrpc':'2.0','id':req.get('id'),'result':{'ok':True,'echo':req.get('method')}}), flush=True)\n",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("failed spawning glint-tap");

    {
        let stdin = child.stdin.as_mut().unwrap();
        writeln!(
            stdin,
            r#"{{"jsonrpc":"2.0","id":1,"method":"tools/list","params":{{}}}}"#
        )
        .unwrap();
        writeln!(
            stdin,
            r#"{{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{{"name":"read_file"}}}}"#
        )
        .unwrap();
    }

    let output = child.wait_with_output().unwrap();
    assert!(output.status.success(), "glint-tap should exit 0 even when IPC server is down (Fail-Open)");

    let stdout_str = String::from_utf8_lossy(&output.stdout);
    let stderr_str = String::from_utf8_lossy(&output.stderr);

    // Stdout MUST stay 100% pure JSON-RPC (no ANSI color pollution!)
    let stdout_lines: Vec<&str> = stdout_str.lines().collect();
    assert_eq!(stdout_lines.len(), 2, "expected 2 pure JSON-RPC responses on stdout, got: {stdout_str}");
    let r1: serde_json::Value = serde_json::from_str(stdout_lines[0]).unwrap();
    let r2: serde_json::Value = serde_json::from_str(stdout_lines[1]).unwrap();
    assert_eq!(r1["id"], 1);
    assert_eq!(r1["result"]["echo"], "tools/list");
    assert_eq!(r2["id"], 2);
    assert_eq!(r2["result"]["echo"], "tools/call");

    // Stderr MUST contain --pretty paired timing output
    assert!(stderr_str.contains("echo-mcp"), "expected pretty logs on stderr, got: {stderr_str}");
    assert!(stderr_str.contains("tools/call(read_file)"), "expected tool name on stderr, got: {stderr_str}");
    assert!(stderr_str.contains("ms"), "expected latency pairing in ms on stderr, got: {stderr_str}");
}
