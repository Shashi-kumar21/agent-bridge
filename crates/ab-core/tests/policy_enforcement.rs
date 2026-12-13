//! End-to-end tests for per-session authorization policies.
//!
//! The daemon endpoint and the policy path are selected through process-wide
//! environment variables, so this binary serializes every test and restores the
//! environment afterwards.
//!
//! The design this exercises lives in `docs/policy.md`: bearer tokens map to a
//! single rule, a rule grants verbs for agent-name patterns, and anything a rule
//! does not grant falls back to the file's `default` verdict. Fail-closed
//! startup (missing, malformed, unreadable or loosely permissioned files) is
//! covered too.

use std::ffi::OsString;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use agent_bridge_core::client;
use agent_bridge_core::daemon::Daemon;
use agent_bridge_core::protocol::{ErrorCode, Request, Response};

static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Distinguishes two guards that start in the same millisecond, so a previous
/// test's state directory can never be reused.
static NEXT_ID: AtomicU64 = AtomicU64::new(0);

const ENV_KEYS: [&str; 5] = [
    "AGENT_BRIDGE_HOME",
    "AGENT_BRIDGE_PIPE",
    "AGENT_BRIDGE_POLICY",
    "AGENT_BRIDGE_TOKEN",
    "AGENT_BRIDGE_BUFFER_BYTES",
];

/// 64 lowercase hex characters, as the schema requires.
fn token(seed: char) -> String {
    format!("abt_{}", seed.to_string().repeat(64))
}

fn admin_token() -> String {
    token('a')
}

fn reader_token() -> String {
    token('b')
}

fn writer_token() -> String {
    token('c')
}

/// A policy that grants everything to `admin`, reads on `worker` to `reader`
/// (capped at two bytes per cursor read), and writes to `worker` to `writer`
/// (capped at eight bytes per message). Everything else is denied.
fn policy_json() -> String {
    format!(
        r#"{{
            "version": 1,
            "default": "deny",
            "rules": [
                {{
                    "name": "admin",
                    "token": "{}",
                    "allow": ["list", "read", "attach", "write", "create", "terminate", "log", "shutdown"],
                    "agents": ["*"]
                }},
                {{
                    "name": "reader",
                    "token": "{}",
                    "allow": ["read", "list"],
                    "agents": ["worker"],
                    "read_bytes": 2
                }},
                {{
                    "name": "writer",
                    "token": "{}",
                    "allow": ["write", "create"],
                    "agents": ["worker"],
                    "max_message_bytes": 8
                }}
            ]
        }}"#,
        admin_token(),
        reader_token(),
        writer_token()
    )
}

/// Isolated environment: unique state dir, unique pipe, no inherited policy or
/// token. Restored on drop.
struct EnvGuard {
    _serial: std::sync::MutexGuard<'static, ()>,
    home: PathBuf,
    previous: Vec<(&'static str, Option<OsString>)>,
}

impl EnvGuard {
    fn new() -> Self {
        let serial = SERIAL
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let previous: Vec<(&'static str, Option<OsString>)> = ENV_KEYS
            .iter()
            .map(|key| (*key, std::env::var_os(key)))
            .collect();

        let stamp = agent_bridge_core::now_ms();
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let home = std::env::temp_dir().join(format!("agent-bridge-policy-{stamp}-{id}"));
        std::fs::create_dir_all(&home).expect("temp dir");
        std::env::set_var("AGENT_BRIDGE_HOME", &home);
        std::env::set_var(
            "AGENT_BRIDGE_PIPE",
            format!("agent-bridge-policy-{stamp}-{id}"),
        );
        for key in [
            "AGENT_BRIDGE_POLICY",
            "AGENT_BRIDGE_TOKEN",
            "AGENT_BRIDGE_BUFFER_BYTES",
        ] {
            std::env::remove_var(key);
        }

        Self {
            _serial: serial,
            home,
            previous,
        }
    }

    /// Write the default `<state>/policy.json` used when no override is set.
    fn write_default_policy(&self, text: &str) -> PathBuf {
        let path = self.home.join("policy.json");
        write_policy_file(&path, text);
        path
    }
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.home);
        for (key, value) in self.previous.drain(..) {
            match value {
                Some(value) => std::env::set_var(key, value),
                None => std::env::remove_var(key),
            }
        }
    }
}

/// Write a policy file with the permissions the daemon expects.
///
/// Unix refuses a policy that group/other can read, and the process umask would
/// otherwise create one at `0644`, so tests chmod it to `0600`.
fn write_policy_file(path: &std::path::Path, text: &str) {
    std::fs::write(path, text).expect("write policy");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
            .expect("chmod policy");
    }
}

/// A running daemon; shuts down (with the admin token) before the environment
/// is restored.
struct RunningDaemon {
    // Kept alive for the daemon's lifetime; the environment is restored when
    // this field drops after the explicit `Drop` below shuts the daemon down.
    _env: EnvGuard,
    running: Option<thread::JoinHandle<()>>,
}

impl RunningDaemon {
    fn start(env: EnvGuard) -> Self {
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
        Self {
            _env: env,
            running: Some(running),
        }
    }
}

impl Drop for RunningDaemon {
    fn drop(&mut self) {
        if let Some(running) = self.running.take() {
            let _ = client::request_with_token(&Request::Shutdown, Some(&admin_token()));
            let _ = running.join();
        }
        // `self._env` drops next and restores the process environment.
    }
}

fn is_forbidden(response: &Response) -> bool {
    matches!(
        response,
        Response::Error {
            code: ErrorCode::Forbidden,
            ..
        }
    )
}

fn is_too_large(response: &Response) -> bool {
    matches!(
        response,
        Response::Error {
            code: ErrorCode::TooLarge,
            ..
        }
    )
}

fn new_request(name: &str) -> Request {
    Request::New {
        name: name.to_string(),
        command: None,
        cwd: None,
        cols: Some(100),
        rows: Some(40),
    }
}

fn send_request(target: &str, message: &str) -> Request {
    Request::Send {
        target: target.to_string(),
        message: message.to_string(),
        enter: Some(true),
        from: Some("qa".to_string()),
        queue_timeout_ms: Some(1000),
        write_timeout_ms: Some(5000),
        wait: Some(true),
        paste: None,
        require_ack: None,
        wait_idle: None,
        wait_reply: None,
        timeout_ms: None,
    }
}

#[test]
fn forbids_unlisted_verbs_and_ungranted_agents() {
    let env = EnvGuard::new();
    env.write_default_policy(&policy_json());
    let _daemon = RunningDaemon::start(env);

    // Ping and Version bypass matching so a client can discover a protocol
    // mismatch before it has a token.
    assert!(matches!(
        client::request_with_token(&Request::Ping, None).expect("ping"),
        Response::Pong
    ));
    assert!(matches!(
        client::request_with_token(&Request::Version, None).expect("version"),
        Response::Version { protocol: 10, .. }
    ));

    // `default: deny` rejects anonymous callers.
    let response = client::request_with_token(&Request::List, None).expect("list");
    assert!(is_forbidden(&response), "anonymous list: {response:?}");

    // A rule that includes `list` can see the roster.
    assert!(matches!(
        client::request_with_token(&Request::List, Some(&reader_token())).expect("list"),
        Response::Agents { .. }
    ));

    // `create` is not in the reader rule even though `worker` is.
    let response =
        client::request_with_token(&new_request("worker"), Some(&reader_token())).expect("create");
    assert!(is_forbidden(&response), "reader create: {response:?}");

    // The admin rule can create it.
    assert!(matches!(
        client::request_with_token(&new_request("worker"), Some(&admin_token())).expect("create"),
        Response::Agent { .. }
    ));

    // Reading a granted agent works.
    let response = client::request_with_token(
        &Request::Read {
            target: "worker".to_string(),
            lines: None,
            since: None,
            wait_ms: None,
        },
        Some(&reader_token()),
    )
    .expect("read worker");
    assert!(
        matches!(response, Response::Output { .. }),
        "reader read worker: {response:?}"
    );

    // Reading an ungranted agent is forbidden, not `not_found`: an unauthorized
    // caller must not learn whether the agent exists.
    let response = client::request_with_token(
        &Request::Read {
            target: "outsider".to_string(),
            lines: None,
            since: None,
            wait_ms: None,
        },
        Some(&reader_token()),
    )
    .expect("read outsider");
    assert!(
        is_forbidden(&response),
        "reader read outsider: {response:?}"
    );

    // The reader rule grants no write, terminate or log.
    for response in [
        client::request_with_token(&send_request("worker", "hi"), Some(&reader_token()))
            .expect("send"),
        client::request_with_token(
            &Request::Kill {
                name: "worker".to_string(),
                force: Some(false),
            },
            Some(&reader_token()),
        )
        .expect("kill"),
        client::request_with_token(&Request::Log { limit: None }, Some(&reader_token()))
            .expect("log"),
    ] {
        assert!(
            is_forbidden(&response),
            "reader ungranted verb: {response:?}"
        );
    }

    // Nor can a reader stop the daemon.
    let response =
        client::request_with_token(&Request::Shutdown, Some(&reader_token())).expect("shutdown");
    assert!(is_forbidden(&response), "reader shutdown: {response:?}");

    // A write grant without `terminate` still cannot kill the agent.
    let response = client::request_with_token(
        &Request::Kill {
            name: "worker".to_string(),
            force: Some(false),
        },
        Some(&writer_token()),
    )
    .expect("kill");
    assert!(is_forbidden(&response), "writer kill: {response:?}");
}

#[test]
fn attach_is_authorized_before_lookup() {
    let env = EnvGuard::new();
    env.write_default_policy(&policy_json());
    let _daemon = RunningDaemon::start(env);

    client::request_with_token(&new_request("worker"), Some(&admin_token())).expect("create");

    // An attach for an agent outside the rule's scope is rejected with the
    // policy's error, never a `not_found` for a name the caller may not see.
    for token in [Some(reader_token()), None] {
        let mut subscriber =
            client::Subscriber::attach_with_token("outsider", None, token.as_deref())
                .expect("connect");
        let err = subscriber.next_event().expect_err("attach must be denied");
        let text = err.to_string();
        assert!(
            text.contains("Forbidden"),
            "unexpected attach error: {text}"
        );
    }
}

#[test]
fn per_rule_caps_clamp_messages_and_reads() {
    let env = EnvGuard::new();
    env.write_default_policy(&policy_json());
    let _daemon = RunningDaemon::start(env);

    client::request_with_token(&new_request("worker"), Some(&admin_token())).expect("create");

    // `max_message_bytes: 8` rejects a longer payload before any write.
    let response = client::request_with_token(
        &send_request("worker", "this message is longer than eight bytes"),
        Some(&writer_token()),
    )
    .expect("send too large");
    assert!(is_too_large(&response), "oversize send: {response:?}");

    // The same rule can write a payload within the cap.
    let response = client::request_with_token(&send_request("worker", "hi"), Some(&writer_token()))
        .expect("send small");
    assert!(
        matches!(response, Response::Sent { .. }),
        "small send: {response:?}"
    );

    // `read_bytes: 2` limits each cursor read even when more is buffered.
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut saw_bytes = false;
    while Instant::now() < deadline {
        let response = client::request_with_token(
            &Request::Read {
                target: "worker".to_string(),
                lines: None,
                since: Some(0),
                wait_ms: Some(0),
            },
            Some(&reader_token()),
        )
        .expect("cursor read");
        match response {
            Response::Chunk { data, .. } => {
                use base64::Engine as _;
                let bytes = base64::engine::general_purpose::STANDARD
                    .decode(data)
                    .expect("base64 chunk");
                assert!(
                    bytes.len() <= 2,
                    "cursor read returned {} bytes, cap is 2",
                    bytes.len()
                );
                if !bytes.is_empty() {
                    saw_bytes = true;
                    break;
                }
            }
            other => panic!("expected a chunk, got {other:?}"),
        }
        thread::sleep(Duration::from_millis(25));
    }
    assert!(saw_bytes, "worker never produced output");
}

#[test]
fn broken_policies_refuse_to_start() {
    // Malformed JSON.
    let env = EnvGuard::new();
    env.write_default_policy("{ not json");
    assert!(
        Daemon::new().is_err(),
        "malformed policy must stop the daemon"
    );
    drop(env);

    // A schema violation (unknown field) is not silently ignored.
    let env = EnvGuard::new();
    env.write_default_policy(r#"{"version":1,"default":"deny","rules":[],"extra":true}"#);
    assert!(Daemon::new().is_err(), "unknown field must stop the daemon");
    drop(env);

    // `deny` is reserved and rejected in v1.
    let env = EnvGuard::new();
    env.write_default_policy(&format!(
        r#"{{"version":1,"default":"deny","rules":[{{"name":"a","token":"{}","deny":["read"]}}]}}"#,
        reader_token()
    ));
    assert!(Daemon::new().is_err(), "a deny rule must stop the daemon");
}

#[test]
fn explicit_policy_path_must_be_absolute_and_present() {
    let env = EnvGuard::new();

    // A relative override is a configuration error.
    std::env::set_var("AGENT_BRIDGE_POLICY", "policy.json");
    assert!(Daemon::new().is_err(), "relative path must be rejected");

    // A configured but missing file is fatal, unlike an absent default file.
    let missing = env.home.join("does-not-exist.json");
    std::env::set_var("AGENT_BRIDGE_POLICY", &missing);
    assert!(Daemon::new().is_err(), "missing override must be rejected");

    // An absolute path to a valid file works, even without a default policy.
    let alt = env.home.join("alt");
    std::fs::create_dir_all(&alt).expect("alt dir");
    let custom = alt.join("custom-policy.json");
    write_policy_file(&custom, &policy_json());
    std::env::set_var("AGENT_BRIDGE_POLICY", &custom);
    let daemon = Daemon::new().expect("absolute override should load");
    drop(daemon);
}

#[test]
fn absent_default_policy_keeps_allow_all() {
    let _env = EnvGuard::new();
    // No `policy.json` written: the historical behaviour is preserved.
    let daemon = Daemon::new().expect("no policy should not fail");
    drop(daemon);
}

#[cfg(unix)]
#[test]
fn unix_policy_must_not_be_group_or_world_readable() {
    use std::os::unix::fs::PermissionsExt;

    let env = EnvGuard::new();
    let path = env.write_default_policy(&policy_json());
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).expect("chmod 0644");
    assert!(
        Daemon::new().is_err(),
        "a group/world-readable policy must stop the daemon"
    );

    // 0600 is accepted.
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).expect("chmod 0600");
    let daemon = Daemon::new().expect("0600 policy should load");
    drop(daemon);
}
