//! End-to-end test: real daemon, real PTY, real local socket.

use std::path::PathBuf;
use std::thread;
use std::time::{Duration, Instant};

use agent_bridge_core::client;
use agent_bridge_core::daemon::Daemon;
use agent_bridge_core::protocol::{AgentStatus, DeliveryStatus, ErrorCode, Request, Response};
use agent_bridge_core::Event;

/// Command that echoes whatever is typed into its PTY.
fn agent_command() -> Vec<String> {
    if cfg!(windows) {
        let shell = std::env::var("ComSpec").unwrap_or_else(|_| "cmd.exe".to_string());
        vec![shell]
    } else {
        vec!["/bin/sh".to_string(), "-c".to_string(), "cat".to_string()]
    }
}

fn spawn_request(name: &str, cols: Option<u16>, rows: Option<u16>) -> Request {
    Request::New {
        name: name.to_string(),
        command: Some(agent_command()),
        cwd: None,
        cols,
        rows,
    }
}

fn spawn_request_with_cwd(name: &str, cwd: String) -> Request {
    Request::New {
        name: name.to_string(),
        command: Some(agent_command()),
        cwd: Some(cwd),
        cols: None,
        rows: None,
    }
}

/// Point every client at an isolated socket, then serve until shutdown.
fn start_daemon() -> (thread::JoinHandle<()>, PathBuf) {
    let stamp = agent_bridge_core::now_ms();
    let home = std::env::temp_dir().join(format!("agent-bridge-test-{stamp}"));
    std::fs::create_dir_all(&home).expect("temp dir");
    std::env::set_var("AGENT_BRIDGE_HOME", &home);
    std::env::set_var("AGENT_BRIDGE_PIPE", format!("agent-bridge-test-{stamp}"));
    // A policy or token inherited from the developer's shell would change what
    // this suite is allowed to do; the suite tests the default allow-all mode.
    for key in ["AGENT_BRIDGE_POLICY", "AGENT_BRIDGE_TOKEN"] {
        std::env::remove_var(key);
    }

    let daemon = Daemon::new().expect("daemon config");
    let (ready_tx, ready_rx) = std::sync::mpsc::channel();
    let running = thread::spawn(move || {
        daemon
            .run(move || {
                let _ = ready_tx.send(());
            })
            .expect("daemon run");
    });
    ready_rx
        .recv_timeout(Duration::from_secs(10))
        .expect("daemon became ready");
    (running, home)
}

/// First contact with a freshly started daemon.
///
/// `start_daemon` returns after the listener is bound, but `macos-latest` has
/// twice failed the very first `Ping` and passed on a rerun. Retry briefly and
/// carry the last error into the panic, so a real regression is still visible
/// instead of being retried away.
///
/// The deadline bounds the *retries*, not one call: `client::request` has no
/// read timeout, so an accepted connection that never answers would block here
/// instead of hitting the deadline. That mode has not been seen (the flake
/// returned an error), but it is why this is not a general timeout.
fn wait_for_ping() {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        match client::request(&Request::Ping) {
            Ok(Response::Pong) => return,
            other => assert!(
                Instant::now() < deadline,
                "the daemon never answered the first ping: {other:?}"
            ),
        }
        thread::sleep(Duration::from_millis(100));
    }
}

fn send_message(target: &str, message: &str) -> u64 {
    let sent = client::request(&Request::Send {
        target: target.to_string(),
        message: message.to_string(),
        enter: Some(true),
        from: Some("qa".to_string()),
        queue_timeout_ms: None,
        write_timeout_ms: None,
        wait: None,
        paste: None,
        require_ack: None,
        wait_idle: None,
        wait_reply: None,
        timeout_ms: None,
    })
    .expect("send message");
    match sent {
        Response::Sent {
            message_id,
            status,
            bytes,
            ..
        } => {
            assert!(message_id > 0, "message ids start at 1");
            assert_eq!(status, DeliveryStatus::Written);
            assert!(bytes > 0);
            message_id
        }
        other => panic!("expected a sent response, got {other:?}"),
    }
}

fn assert_message_status(id: u64) {
    match client::request(&Request::MessageStatus { id }).expect("message status") {
        Response::Message { message } => {
            assert_eq!(message.id, id);
            assert_eq!(message.target, "e2e");
            assert_eq!(message.status, DeliveryStatus::Written);
            assert!(message.bytes > 0);
            assert!(message.updated_at >= message.at);
            assert!(message.text.contains("bridge-ping"));
        }
        other => panic!("unexpected status response: {other:?}"),
    }

    match client::request(&Request::Pending {
        target: "e2e".to_string(),
        limit: None,
    })
    .expect("pending")
    {
        Response::Messages { messages } => {
            assert!(
                messages.is_empty(),
                "nothing should stay queued: {messages:?}"
            );
        }
        other => panic!("unexpected pending response: {other:?}"),
    }

    match client::request(&Request::MessageStatus { id: u64::MAX }).expect("missing status") {
        Response::Error { code, .. } => assert_eq!(code, ErrorCode::NotFound),
        other => panic!("unexpected missing-status response: {other:?}"),
    }
}

/// The daemon rejects an oversized payload before recording it.
fn assert_oversize_rejected() {
    let before = message_count();
    std::env::set_var("AGENT_BRIDGE_MAX_MESSAGE", "1024");
    let response = client::request(&Request::Send {
        target: "e2e".to_string(),
        message: "x".repeat(2048),
        enter: Some(true),
        from: None,
        queue_timeout_ms: None,
        write_timeout_ms: None,
        wait: None,
        paste: None,
        require_ack: None,
        wait_idle: None,
        wait_reply: None,
        timeout_ms: None,
    })
    .expect("oversize send");
    std::env::remove_var("AGENT_BRIDGE_MAX_MESSAGE");
    match response {
        Response::Error { code, .. } => assert_eq!(code, ErrorCode::TooLarge),
        other => panic!("unexpected oversize response: {other:?}"),
    }
    assert_eq!(
        message_count(),
        before,
        "a rejected payload must not create a message record"
    );
}

fn message_count() -> usize {
    match client::request(&Request::Log { limit: Some(10) }).expect("log") {
        Response::Messages { messages } => messages.len(),
        other => panic!("unexpected log response: {other:?}"),
    }
}

/// Poll `read` until the PTY echoes `needle`.
fn wait_for_echo(target: &str, needle: &str) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        if let Ok(Response::Output { lines, .. }) = client::request(&Request::Read {
            target: target.to_string(),
            lines: Some(50),
            since: None,
            wait_ms: None,
        }) {
            if lines.iter().any(|line| line.contains(needle)) {
                return;
            }
        }
        thread::sleep(Duration::from_millis(100));
    }
    panic!("the PTY should echo {needle:?}");
}

fn assert_create_rules() {
    let created = client::request(&spawn_request("e2e", Some(80), Some(24))).expect("create agent");
    assert!(matches!(created, Response::Agent { .. }), "got {created:?}");

    let duplicate = client::request(&spawn_request("e2e", None, None)).expect("duplicate create");
    assert!(matches!(duplicate, Response::Error { .. }));

    let invalid = client::request(&spawn_request("bad name!", None, None)).expect("invalid create");
    assert!(matches!(invalid, Response::Error { .. }));
}

fn assert_list_and_log() {
    match client::request(&Request::List).expect("list") {
        Response::Agents { agents } => {
            assert_eq!(agents.len(), 1);
            assert_eq!(agents[0].name, "e2e");
            assert_eq!(agents[0].status, AgentStatus::Running);
            assert_eq!(agents[0].message_count, 2);
        }
        other => panic!("unexpected list response: {other:?}"),
    }

    match client::request(&Request::Log { limit: Some(10) }).expect("log") {
        Response::Messages { messages } => {
            assert_eq!(messages.len(), 2);
            assert!(messages.iter().all(|m| m.from.as_deref() == Some("qa")));
            assert!(messages.iter().all(|m| m.id > 0));
            assert!(messages.iter().all(|m| m.status == DeliveryStatus::Written));
        }
        other => panic!("unexpected log response: {other:?}"),
    }
}

/// A frame that is not valid UTF-8 must be refused with `bad_request` instead
/// of surfacing as an I/O error or a panic.
fn assert_invalid_utf8_frame_is_refused() {
    use std::io::{BufRead, BufReader, Write};

    let mut stream = agent_bridge_core::transport::connect().expect("connect for raw frame");
    stream
        .write_all(&[0xff, 0xfe, b'\n'])
        .expect("write raw frame");
    stream.flush().expect("flush raw frame");

    // The response is valid JSON, so reading it as a line is safe even though
    // the request was not UTF-8.
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    reader.read_line(&mut line).expect("read raw response");
    let response: Response = serde_json::from_str(line.trim()).expect("parse raw response");
    match response {
        Response::Error { code, .. } => assert_eq!(code, ErrorCode::BadRequest),
        other => panic!("unexpected raw-frame response: {other:?}"),
    }
}

/// A working directory must exist and be a directory. A bad one is refused with
/// `bad_request` before the agent name is reserved; a valid one still spawns.
fn assert_cwd_rules(home: &std::path::Path) {
    let missing = home.join("cwd-does-not-exist");
    match client::request(&spawn_request_with_cwd(
        "cwdmissing",
        missing.display().to_string(),
    ))
    .expect("missing cwd")
    {
        Response::Error { code, .. } => assert_eq!(code, ErrorCode::BadRequest),
        other => panic!("unexpected missing-cwd response: {other:?}"),
    }

    let file = home.join("cwd-is-a-file");
    std::fs::write(&file, b"not a directory").expect("write cwd file");
    match client::request(&spawn_request_with_cwd(
        "cwdfile",
        file.display().to_string(),
    ))
    .expect("file cwd")
    {
        Response::Error { code, .. } => assert_eq!(code, ErrorCode::BadRequest),
        other => panic!("unexpected file-cwd response: {other:?}"),
    }

    let valid = client::request(&spawn_request_with_cwd("cwdok", home.display().to_string()))
        .expect("valid cwd");
    assert!(matches!(valid, Response::Agent { .. }), "got {valid:?}");
    assert!(matches!(
        client::request(&Request::Kill {
            name: "cwdok".to_string(),
            force: Some(true),
        })
        .expect("kill cwdok"),
        Response::Ok
    ));
}

/// Attach must stream `Hello`, then the `Message` and the echoed `Output`.
fn assert_attach_stream() {
    let mut subscriber = client::Subscriber::attach("e2e", None).expect("attach");
    assert!(matches!(
        subscriber.next_event().expect("hello").as_ref(),
        Some(Event::Hello { .. })
    ));

    send_message("e2e", "attach-ping");

    let mut saw_message = false;
    let mut saw_output = false;
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline && !(saw_message && saw_output) {
        match subscriber.next_event() {
            Ok(Some(Event::Message { text, .. })) if text.contains("attach-ping") => {
                saw_message = true;
            }
            Ok(Some(Event::Output { .. })) => saw_output = true,
            Ok(Some(_)) => {}
            Ok(None) | Err(_) => break,
        }
    }
    assert!(
        saw_message,
        "attach stream should deliver the message event"
    );
    assert!(saw_output, "attach stream should deliver output events");
}

fn shutdown(running: thread::JoinHandle<()>, home: &std::path::Path) {
    let killed = client::request(&Request::Kill {
        name: "e2e".to_string(),
        force: Some(true),
    })
    .expect("kill");
    assert!(matches!(killed, Response::Ok));

    assert!(matches!(
        client::request(&Request::Shutdown).expect("shutdown"),
        Response::Ok
    ));
    running.join().expect("daemon exits");
    let _ = std::fs::remove_dir_all(home);
}

#[test]
fn daemon_lists_sends_and_reads() {
    let (running, home) = start_daemon();

    wait_for_ping();

    assert_create_rules();
    let id = send_message("e2e", "bridge-ping");
    wait_for_echo("e2e", "bridge-ping");
    assert_message_status(id);
    assert_oversize_rejected();
    assert_attach_stream();
    assert_list_and_log();
    assert_invalid_utf8_frame_is_refused();
    assert_cwd_rules(&home);

    shutdown(running, &home);
}
