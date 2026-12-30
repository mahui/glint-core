use glint_protocol::{HookEventType, IpcEnvelope};
use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::process::{Command, Stdio};
use std::time::Duration;

#[test]
fn test_glint_hook_binary_fail_open_and_ipc_delivery() {
    let bin = env!("CARGO_BIN_EXE_glint-hook");

    // 1. Fail-Open: even when no IPC server is listening, glint-hook MUST exit 0 rapidly
    let mut child_offline = Command::new(bin)
        .args(["--client", "claude-code", "--event", "Stop", "--port", "19998"])
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    {
        let stdin = child_offline.stdin.as_mut().unwrap();
        write!(stdin, r#"{{"session_id":"s-offline"}}"#).unwrap();
    }
    assert!(child_offline.wait().unwrap().success());

    // 2. Live IPC delivery to loopback TCP server
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    listener.set_nonblocking(false).unwrap();

    let server_thread = std::thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        stream.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        let mut reader = BufReader::new(stream);
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        line
    });

    let mut child_online = Command::new(bin)
        .args([
            "--client",
            "antigravity",
            "--event",
            "PreToolUse",
            "--port",
            &port.to_string(),
        ])
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    {
        let stdin = child_online.stdin.as_mut().unwrap();
        write!(
            stdin,
            r#"{{"session_id":"ag-42","tool_name":"fetch_page","tool_call_id":"tc_99","cwd":"/workspace/glint"}}"#
        )
        .unwrap();
    }
    assert!(child_online.wait().unwrap().success());

    let received = server_thread.join().unwrap();
    let env = IpcEnvelope::from_ndjson_line(&received).unwrap();
    match env {
        IpcEnvelope::Hook(h) => {
            assert_eq!(h.client, "antigravity");
            assert_eq!(h.event_type, HookEventType::PreToolUse);
            assert_eq!(h.session_id.as_deref(), Some("ag-42"));
            assert_eq!(h.tool_name.as_deref(), Some("fetch_page"));
            assert_eq!(h.tool_call_id.as_deref(), Some("tc_99"));
        }
        other => panic!("expected Hook envelope, got {other:?}"),
    }
}
