//! Daemon: owns every agent session and serves the local socket.

use std::collections::{BTreeMap, VecDeque};
use std::io::{BufRead, BufReader, Read, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use base64::Engine as _;
use crossbeam_channel::select;
use interprocess::local_socket::traits::{Listener, Stream as _};
use interprocess::local_socket::Stream;
use tracing::{debug, error, info};

use crate::agent::{Agent, SpawnConfig};
use crate::buffer::{CursorChunk, OutputBuffer};
use crate::delivery::{self, JobEvent};
use crate::error::{BridgeError, Result};
use crate::policy::{self, Grant, Policy, Verb};
use crate::protocol::{
    validate_name, Ack, AgentInfo, DeliveryStatus, ErrorCode, Event, Message, MessageId, Millis,
    Readiness, Reply, Request, Response, DEFAULT_COLS, DEFAULT_ROWS, PROTOCOL_VERSION,
};
use crate::transport;

const MAX_LOG: usize = 2000;

/// Cap for the free-text note stored with an acknowledgement, so the bounded
/// history stays bounded.
const MAX_ACK_NOTE: usize = 1024;
/// Hard cap for one request frame, in bytes, including its trailing newline.
///
/// A `Send` payload is capped at [`delivery::MAX_MESSAGE_BYTES_CAP`] (1 MiB),
/// and JSON string escaping can expand one byte to six (`\u00XX`), so 8 MiB
/// leaves room for the largest legal frame plus its envelope. A larger frame is
/// refused before it is parsed, which bounds the memory one connection can
/// grow.
pub const MAX_REQUEST_FRAME_BYTES: u64 = 8 * 1024 * 1024;
const HEARTBEAT: Duration = Duration::from_secs(10);
/// How long `wait_idle` sleeps between readiness checks.
const IDLE_POLL: Duration = Duration::from_millis(25);
/// How often the `wait_reply` collector wakes without output.
const REPLY_POLL: Duration = Duration::from_millis(25);
/// Retained bytes for one collected reply.
const MAX_REPLY_BYTES: usize = 64 * 1024;
/// Trailing lines returned for one collected reply.
const MAX_REPLY_LINES: usize = 200;
/// Largest raw byte span returned by one cursor read (64 KiB).
const MAX_READ_CHUNK: usize = policy::MAX_READ_BYTES;
/// Longest a single cursor request may block waiting for new bytes.
const MAX_FOLLOW_WAIT: Duration = Duration::from_secs(60);
/// Poll interval while a cursor request waits for new bytes.
const FOLLOW_POLL: Duration = Duration::from_millis(25);

/// Bounded, id-indexed message history.
struct MessageLog {
    entries: BTreeMap<MessageId, Message>,
    order: VecDeque<MessageId>,
}

impl MessageLog {
    fn new() -> Self {
        Self {
            entries: BTreeMap::new(),
            order: VecDeque::new(),
        }
    }

    fn insert(&mut self, message: Message) {
        let id = message.id;
        self.entries.insert(id, message);
        self.order.push_back(id);
        while self.order.len() > MAX_LOG {
            if let Some(oldest) = self.order.pop_front() {
                self.entries.remove(&oldest);
            }
        }
    }

    fn get(&self, id: MessageId) -> Option<&Message> {
        self.entries.get(&id)
    }

    fn recent(&self, limit: usize) -> Vec<Message> {
        let skip = self.order.len().saturating_sub(limit);
        self.order
            .iter()
            .skip(skip)
            .filter_map(|id| self.entries.get(id).cloned())
            .collect()
    }

    fn pending(&self, target: &str, limit: usize) -> Vec<Message> {
        let mut messages: Vec<Message> = self
            .entries
            .values()
            .filter(|message| message.target == target && message.status.is_pending())
            .cloned()
            .collect();
        let skip = messages.len().saturating_sub(limit);
        messages.drain(..skip);
        messages
    }
}

/// Why a caller stopped waiting for a write outcome.
enum WaitError {
    /// The write deadline expired.
    Timeout,
    /// The writer channel closed without an outcome.
    Closed,
}

struct Inner {
    agents: Mutex<BTreeMap<String, Arc<Agent>>>,
    messages: Arc<Mutex<MessageLog>>,
    started_at: Millis,
    shutdown: AtomicBool,
    endpoint: String,
    policy: Option<Policy>,
}

/// The daemon handle. Call [`Daemon::run`] to start serving.
pub struct Daemon {
    inner: Arc<Inner>,
}

impl Daemon {
    /// Create a daemon with default state dirs.
    ///
    /// # Errors
    ///
    /// Returns [`BridgeError::Policy`] when a configured policy file cannot be
    /// loaded, so a broken policy stops the daemon instead of reopening the
    /// endpoint.
    pub fn new() -> Result<Self> {
        Self::with_endpoint(transport::endpoint())
    }

    /// Create a daemon that reports `endpoint` over the wire (used by tests).
    ///
    /// # Errors
    ///
    /// Same as [`Daemon::new`].
    pub fn with_endpoint(endpoint: String) -> Result<Self> {
        let policy = Policy::load()?;
        Ok(Self {
            inner: Arc::new(Inner {
                agents: Mutex::new(BTreeMap::new()),
                messages: Arc::new(Mutex::new(MessageLog::new())),
                started_at: crate::now_ms(),
                shutdown: AtomicBool::new(false),
                endpoint,
                policy,
            }),
        })
    }

    /// Bind the socket and serve connections until shutdown.
    pub fn run(self, on_ready: impl FnOnce()) -> Result<()> {
        let listener = transport::create_listener()?;
        listener.set_nonblocking(interprocess::local_socket::ListenerNonblockingMode::Accept)?;
        on_ready();
        info!(endpoint = %self.inner.endpoint, "daemon listening");

        while !self.inner.shutdown.load(Ordering::SeqCst) {
            match listener.accept() {
                Ok(stream) => {
                    // BSD `accept()` inherits `O_NONBLOCK` from the listener
                    // (Linux does not), while `interprocess` only resets the
                    // mode for `ListenerNonblockingMode::Both`. Serve every
                    // connection in blocking mode explicitly; otherwise a
                    // request or response larger than the socket buffer can
                    // fail with `WouldBlock` on macOS.
                    if let Err(err) = stream.set_nonblocking(false) {
                        error!(error = %err, "could not make an accepted connection blocking");
                        continue;
                    }
                    let inner = Arc::clone(&self.inner);
                    thread::spawn(move || {
                        if let Err(err) = serve_connection(&inner, stream) {
                            debug!(error = %err, "connection closed");
                        }
                    });
                }
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(50));
                }
                Err(err) => {
                    error!(error = %err, "accept failed");
                    thread::sleep(Duration::from_millis(100));
                }
            }
        }

        self.inner.stop_agents();
        info!("daemon stopped");
        Ok(())
    }
}

impl Inner {
    fn stop_agents(&self) {
        let agents = self
            .agents
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for agent in agents.values() {
            // Ctrl-C first so shells/agents can flush state, then force.
            let _ = agent.kill(false);
        }
    }

    fn handle(&self, request: Request, token: Option<&str>) -> Response {
        match self.try_handle(request, token) {
            Ok(response) => response,
            Err(err) => Response::Error {
                code: err.code(),
                message: err.to_string(),
            },
        }
    }

    /// Authorize one request before any handler touches the agent map.
    ///
    /// Running this before `get(target)` is what stops `forbidden` versus
    /// `not_found` from enumerating agents a caller may not see.
    fn authorize(&self, verb: Verb, agent: Option<&str>, token: Option<&str>) -> Result<Grant> {
        let Some(policy) = &self.policy else {
            return Ok(Grant::default());
        };
        policy.authorize(token, verb, agent).map_err(|denial| {
            info!(
                verb = verb.label(),
                agent = agent.unwrap_or("-"),
                rule = denial.rule.unwrap_or("-"),
                "request denied by policy"
            );
            BridgeError::Forbidden
        })
    }

    #[allow(clippy::too_many_lines)]
    fn try_handle(&self, request: Request, token: Option<&str>) -> Result<Response> {
        let grant = match policy::subject(&request) {
            Some((verb, agent)) => self.authorize(verb, agent, token)?,
            None => Grant::default(),
        };
        match request {
            Request::Ping => Ok(Response::Pong),
            Request::Version => Ok(Response::Version {
                protocol: PROTOCOL_VERSION,
                daemon: env!("CARGO_PKG_VERSION").to_string(),
                pid: std::process::id(),
                socket: self.endpoint.clone(),
                started_at: self.started_at,
            }),
            Request::List => Ok(Response::Agents {
                agents: self.list(),
            }),
            Request::New {
                name,
                command,
                cwd,
                cols,
                rows,
            } => {
                if !validate_name(&name) {
                    return Err(BridgeError::InvalidName(name));
                }
                validate_cwd(cwd.as_deref())?;
                let mut agents = self
                    .agents
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if agents.contains_key(&name) {
                    return Err(BridgeError::AgentExists(name));
                }
                let argv = command.unwrap_or_else(default_command);
                let config = SpawnConfig {
                    name: name.clone(),
                    command: argv,
                    cwd,
                    cols: cols.unwrap_or(DEFAULT_COLS),
                    rows: rows.unwrap_or(DEFAULT_ROWS),
                };
                let agent = Agent::spawn(&config)?;
                agents.insert(name, Arc::clone(&agent));
                Ok(Response::Agent {
                    agent: agent.info(),
                })
            }
            Request::Send {
                target,
                message,
                enter,
                from,
                queue_timeout_ms,
                write_timeout_ms,
                wait,
                paste,
                require_ack,
                wait_idle,
                wait_reply,
                timeout_ms,
            } => {
                let agent = self.get(&target)?;
                let enter = enter.unwrap_or(true);
                let require_ack = require_ack.unwrap_or(false);
                let wait = wait.unwrap_or(true);
                let wait_idle = wait_idle.unwrap_or(false);
                let wait_reply = wait_reply.unwrap_or(false);
                if wait_reply && !wait {
                    return Err(BridgeError::Conflict(
                        "wait_reply requires waiting for the write".to_string(),
                    ));
                }
                let wait_timeout =
                    delivery::timeout_from_millis(timeout_ms, delivery::DEFAULT_WAIT_TIMEOUT);
                let payload = delivery::compose_payload(
                    &message,
                    enter,
                    paste.unwrap_or_default(),
                    agent.bracketed_paste(),
                );
                let limit = grant
                    .max_message_bytes
                    .map_or_else(delivery::max_message_bytes, |bytes| {
                        bytes.min(delivery::max_message_bytes())
                    });
                if payload.len() > limit {
                    return Err(BridgeError::MessageTooLarge {
                        bytes: payload.len(),
                        limit,
                        env: delivery::MAX_MESSAGE_ENV,
                    });
                }

                if wait_idle {
                    wait_until_ready(&agent, wait_timeout)?;
                }
                let reply_rx = wait_reply.then(|| agent.subscribe());

                let id = delivery::next_message_id();
                let now = crate::now_ms();
                let record = Message {
                    id,
                    target: target.clone(),
                    from,
                    text: message,
                    at: now,
                    updated_at: now,
                    bytes: 0,
                    status: DeliveryStatus::Queued,
                    ack: None,
                };
                self.store_message(record.clone());
                agent.record_message(record.clone());
                agent_publish(&agent, &record);

                let queue_timeout = delivery::timeout_from_millis(
                    queue_timeout_ms,
                    delivery::DEFAULT_QUEUE_TIMEOUT,
                );
                let write_timeout = delivery::timeout_from_millis(
                    write_timeout_ms,
                    delivery::DEFAULT_WRITE_TIMEOUT,
                );

                let (ack, ack_rx) = crossbeam_channel::unbounded();
                let observer = self.message_observer(&agent, &target, id, require_ack);
                if let Err(error) = agent.enqueue_message(
                    payload.clone(),
                    observer,
                    wait.then_some(ack),
                    queue_timeout,
                ) {
                    let status = delivery::admission_status(error);
                    self.set_status(&agent, &target, id, status.clone(), 0);
                    return Ok(Response::Sent {
                        target,
                        bytes: 0,
                        message_id: id,
                        status,
                        reply: None,
                    });
                }

                if !wait {
                    let status = self.current_status(id).unwrap_or(DeliveryStatus::Queued);
                    let bytes = if status.is_written() {
                        payload.len()
                    } else {
                        0
                    };
                    return Ok(Response::Sent {
                        target,
                        bytes,
                        message_id: id,
                        status,
                        reply: None,
                    });
                }

                let waited = if write_timeout.is_zero() {
                    // `0` means wait forever; a dropped ack means the writer
                    // stopped without reporting.
                    ack_rx.recv().map_or(Err(WaitError::Closed), Ok)
                } else {
                    match ack_rx.recv_timeout(write_timeout) {
                        Ok(outcome) => Ok(outcome),
                        Err(crossbeam_channel::RecvTimeoutError::Timeout) => {
                            Err(WaitError::Timeout)
                        }
                        Err(crossbeam_channel::RecvTimeoutError::Disconnected) => {
                            Err(WaitError::Closed)
                        }
                    }
                };
                match waited {
                    Ok(outcome) => {
                        let status = settle(outcome.status(), require_ack);
                        let reply = if matches!(&outcome, delivery::WriteOutcome::Written { .. }) {
                            reply_rx.map(|rx| {
                                collect_reply(&agent, rx, agent.readiness_quiet(), wait_timeout)
                            })
                        } else {
                            None
                        };
                        Ok(Response::Sent {
                            target,
                            bytes: outcome.bytes(),
                            message_id: id,
                            status,
                            reply,
                        })
                    }
                    Err(WaitError::Timeout) => {
                        let status =
                            settle(self.status_on_timeout(&agent, &target, id), require_ack);
                        // A `Done` that landed just after the deadline still
                        // carries its byte count; everything else is 0.
                        let bytes = if status.is_written() {
                            payload.len()
                        } else {
                            0
                        };
                        Ok(Response::Sent {
                            target,
                            bytes,
                            message_id: id,
                            status,
                            reply: None,
                        })
                    }
                    Err(WaitError::Closed) => {
                        let status =
                            self.current_status(id)
                                .unwrap_or_else(|| DeliveryStatus::Failed {
                                    code: ErrorCode::Conflict,
                                    detail: "writer stopped before reporting the result"
                                        .to_string(),
                                });
                        Ok(Response::Sent {
                            target,
                            bytes: 0,
                            message_id: id,
                            status,
                            reply: None,
                        })
                    }
                }
            }
            Request::Ack { target, id, note } => self.acknowledge(&target, id, note),
            Request::Read {
                target,
                lines,
                since,
                wait_ms,
            } => {
                let agent = self.get(&target)?;
                if let Some(since) = since {
                    let wait = follow_wait(wait_ms);
                    let deadline = Instant::now() + wait;
                    loop {
                        let limit = grant
                            .read_bytes
                            .unwrap_or(MAX_READ_CHUNK)
                            .min(MAX_READ_CHUNK);
                        let chunk = agent.read_since(since, limit).map_err(|total| {
                            BridgeError::CursorAhead {
                                target: target.clone(),
                                since,
                                total,
                            }
                        })?;
                        if !chunk.data.is_empty() || chunk.dropped {
                            return Ok(chunk_response(&agent, target, &chunk, false));
                        }
                        let remaining = deadline.saturating_duration_since(Instant::now());
                        if remaining.is_zero() {
                            return Ok(chunk_response(&agent, target, &chunk, !wait.is_zero()));
                        }
                        if !agent.is_running() {
                            // The process is gone, so no further bytes can arrive:
                            // fail instead of holding the connection for a window
                            // that can never be filled.
                            return Err(BridgeError::AgentExited(target));
                        }
                        thread::sleep(FOLLOW_POLL.min(remaining));
                    }
                }
                let (lines, truncated, next_offset, seq) = agent.tail_snapshot(lines.unwrap_or(40));
                Ok(Response::Output {
                    agent: target,
                    lines,
                    truncated,
                    seq,
                    next_offset,
                })
            }
            Request::Kill { name, force } => {
                let agent = self.get(&name)?;
                agent.kill(force.unwrap_or(false))?;
                Ok(Response::Ok)
            }
            Request::Input { target, data } => {
                let agent = self.get(&target)?;
                let raw = base64::engine::general_purpose::STANDARD
                    .decode(data)
                    .map_err(|err| BridgeError::Protocol(err.to_string()))?;
                agent.write_bytes(&raw)?;
                Ok(Response::Ok)
            }
            Request::Resize { target, cols, rows } => {
                let agent = self.get(&target)?;
                agent.resize(cols, rows)?;
                Ok(Response::Ok)
            }
            Request::Log { limit } => Ok(Response::Messages {
                messages: self.log(limit.unwrap_or(50)),
            }),
            Request::MessageStatus { id } => {
                let message = self
                    .messages
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .get(id)
                    .cloned();
                match message {
                    Some(message) => Ok(Response::Message { message }),
                    None => Err(BridgeError::MessageNotFound(id)),
                }
            }
            Request::Pending { target, limit } => {
                // An unknown agent is an error, matching `sendmessage`.
                let _ = self.get(&target)?;
                let messages = self
                    .messages
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .pending(&target, limit.unwrap_or(50));
                Ok(Response::Messages { messages })
            }
            Request::Shutdown => {
                self.shutdown.store(true, Ordering::SeqCst);
                Ok(Response::Ok)
            }
            Request::Attach { .. } => Err(BridgeError::Daemon(
                "attach must be handled on a streaming connection".to_string(),
            )),
        }
    }

    fn get(&self, name: &str) -> Result<Arc<Agent>> {
        let agents = self
            .agents
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        agents
            .get(name)
            .cloned()
            .ok_or_else(|| BridgeError::AgentNotFound(name.to_string()))
    }

    fn list(&self) -> Vec<AgentInfo> {
        let agents = self
            .agents
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        agents.values().map(|agent| agent.info()).collect()
    }

    fn store_message(&self, message: Message) {
        self.messages
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(message);
    }

    fn set_status(
        &self,
        agent: &Arc<Agent>,
        target: &str,
        id: MessageId,
        status: DeliveryStatus,
        bytes: usize,
    ) {
        let notify = |status: DeliveryStatus, bytes: usize, at: Millis| {
            agent.update_message(id, status.clone(), bytes, at);
            agent.publish(Event::MessageStatus {
                agent: target.to_string(),
                id,
                status,
                at,
            });
        };
        apply_status(&self.messages, id, status, bytes, &notify);
    }

    /// Status callback handed to the writer thread for one message job.
    ///
    /// The writer calls this from its own thread: `Started` publishes
    /// `writing`, `Done` publishes the terminal status. The job is already in
    /// the store, so an amended status (after a caller timeout) still lands.
    fn message_observer(
        &self,
        agent: &Arc<Agent>,
        target: &str,
        id: MessageId,
        require_ack: bool,
    ) -> delivery::JobObserver {
        let messages = Arc::clone(&self.messages);
        let agent = Arc::clone(agent);
        let target = target.to_string();
        Box::new(move |event| {
            let notify = |status: DeliveryStatus, bytes: usize, at: Millis| {
                agent.update_message(id, status.clone(), bytes, at);
                agent.publish(Event::MessageStatus {
                    agent: target.clone(),
                    id,
                    status,
                    at,
                });
            };
            match event {
                JobEvent::Started => apply_writing(&messages, id, &notify),
                JobEvent::Done(outcome) => {
                    let bytes = outcome.bytes();
                    let status = settle(outcome.status(), require_ack);
                    apply_status(&messages, id, status, bytes, &notify);
                }
            }
        })
    }

    /// Record an explicit acknowledgement from the receiving integration.
    ///
    /// Only the message's target may acknowledge it. A write that started
    /// (`written`, `awaiting_ack` or `unknown`) can be acknowledged; `unknown`
    /// is accepted because the acknowledgement itself proves the bytes
    /// arrived. Repeating the request returns the stored record so a retry
    /// cannot create a second acknowledgement or overwrite the note.
    fn acknowledge(&self, target: &str, id: MessageId, note: Option<String>) -> Result<Response> {
        let agent = self
            .agents
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(target)
            .cloned();
        let at = crate::now_ms();
        let mut log = self
            .messages
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(record) = log.entries.get_mut(&id) else {
            return Err(BridgeError::MessageNotFound(id));
        };
        if record.target != target {
            // An id that belongs to another agent is indistinguishable from an
            // unknown id: a caller cannot probe the global log through `ack`.
            return Err(BridgeError::MessageNotFound(id));
        }
        match record.status {
            DeliveryStatus::Acknowledged => {
                return Ok(Response::Message {
                    message: record.clone(),
                })
            }
            DeliveryStatus::Queued | DeliveryStatus::Writing => {
                return Err(BridgeError::Conflict(format!(
                    "message {id} has not been written yet ({})",
                    record.status.label()
                )))
            }
            DeliveryStatus::Failed { code, .. } => {
                return Err(BridgeError::Conflict(format!(
                    "message {id} was never written (failed: {})",
                    code.label()
                )))
            }
            DeliveryStatus::Written | DeliveryStatus::AwaitingAck | DeliveryStatus::Unknown => {}
        }
        if let Some(note) = &note {
            if note.len() > MAX_ACK_NOTE {
                return Err(BridgeError::Protocol(format!(
                    "ack note is {} bytes, limit is {MAX_ACK_NOTE}",
                    note.len()
                )));
            }
        }
        record.status = DeliveryStatus::Acknowledged;
        record.ack = Some(Ack { at, note });
        record.updated_at = at;
        let message = record.clone();
        drop(log);
        if let Some(agent) = agent {
            agent.update_message(id, DeliveryStatus::Acknowledged, message.bytes, at);
            agent.publish(Event::MessageStatus {
                agent: target.to_string(),
                id,
                status: DeliveryStatus::Acknowledged,
                at,
            });
        }
        Ok(Response::Message { message })
    }

    /// Current stored status for `id`.
    fn current_status(&self, id: MessageId) -> Option<DeliveryStatus> {
        self.messages
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(id)
            .map(|message| message.status.clone())
    }

    /// Status to report when the caller's write wait expires.
    ///
    /// Only a message whose write actually started becomes `unknown`: a message
    /// still waiting for a queue slot stays `queued`, and a terminal status is
    /// returned unchanged so a timeout can never downgrade a completed write.
    fn status_on_timeout(&self, agent: &Arc<Agent>, target: &str, id: MessageId) -> DeliveryStatus {
        let notify = |status: DeliveryStatus, bytes: usize, at: Millis| {
            agent.update_message(id, status.clone(), bytes, at);
            agent.publish(Event::MessageStatus {
                agent: target.to_string(),
                id,
                status,
                at,
            });
        };
        status_after_timeout(&self.messages, id, &notify)
    }

    fn log(&self, limit: usize) -> Vec<Message> {
        self.messages
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .recent(limit)
    }
}

type StatusNotify<'a> = &'a dyn Fn(DeliveryStatus, usize, Millis);

/// Publish `queued -> writing`.
///
/// Status writers serialize on the message-log lock, so the agent copy and the
/// event follow the same order as the daemon log. A caller timeout may already
/// have marked the record `unknown`; never downgrade that to `writing`.
fn apply_writing(messages: &Mutex<MessageLog>, id: MessageId, notify: StatusNotify<'_>) {
    let at = crate::now_ms();
    let mut log = messages
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some(record) = log.entries.get_mut(&id) else {
        return;
    };
    if !matches!(record.status, DeliveryStatus::Queued) {
        return;
    }
    record.status = DeliveryStatus::Writing;
    record.bytes = 0;
    record.updated_at = at;
    notify(DeliveryStatus::Writing, 0, at);
}

/// Block until the target is not `busy`, or the deadline expires.
///
/// `unknown` (no visible line yet) counts as ready so a fresh shell is not
/// blocked forever. A busy target that never settles fails the send instead of
/// typing into a running command.
fn wait_until_ready(agent: &Agent, timeout: Duration) -> Result<()> {
    let started = Instant::now();
    loop {
        match agent.readiness() {
            Readiness::Busy => {}
            _ => return Ok(()),
        }
        if started.elapsed() >= timeout {
            return Err(BridgeError::WaitIdleTimeout {
                target: agent.name().to_string(),
                millis: u64::try_from(timeout.as_millis()).unwrap_or(u64::MAX),
            });
        }
        if !agent.is_running() {
            return Err(BridgeError::AgentExited(agent.name().to_string()));
        }
        let remaining = timeout.saturating_sub(started.elapsed());
        thread::sleep(IDLE_POLL.min(remaining));
    }
}

/// Collect output published after the write until it settles or the deadline
/// expires. Best effort: bounded bytes and lines, ANSI stripped.
fn collect_reply(
    agent: &Agent,
    rx: crossbeam_channel::Receiver<Event>,
    quiet: Duration,
    timeout: Duration,
) -> Reply {
    let started = Instant::now();
    let deadline = started + timeout;
    let mut buffer = OutputBuffer::new(MAX_REPLY_BYTES);
    let mut last_output = started;
    let mut saw_output = false;
    let mut settled = false;
    let mut timed_out = false;
    loop {
        // Observe the close flag before draining: the pump publishes its last
        // chunk first and stores the flag second, so a `true` load here means
        // the drain below cannot miss that chunk. Draining first would leave a
        // window where `try_recv` is empty but the flag is already set.
        let closed = agent.output_closed();
        while let Ok(event) = rx.try_recv() {
            if let Event::Output { data, .. } = event {
                if let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(data) {
                    buffer.push(&bytes);
                }
                saw_output = true;
                last_output = Instant::now();
            }
        }
        let now = Instant::now();
        if closed {
            // The reader is gone, so nothing else can be published.
            settled = true;
            break;
        }
        if saw_output && now.duration_since(last_output) >= quiet {
            settled = true;
            break;
        }
        if now >= deadline {
            timed_out = true;
            break;
        }
        let wait = deadline.saturating_duration_since(now).min(REPLY_POLL);
        match rx.recv_timeout(wait) {
            Ok(Event::Output { data, .. }) => {
                if let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(data) {
                    buffer.push(&bytes);
                }
                saw_output = true;
                last_output = Instant::now();
            }
            Ok(_) | Err(crossbeam_channel::RecvTimeoutError::Timeout) => {}
            Err(crossbeam_channel::RecvTimeoutError::Disconnected) => {
                settled = true;
                break;
            }
        }
    }
    drop(rx);
    let lines = buffer.tail_lines(MAX_REPLY_LINES);
    Reply {
        lines,
        settled,
        timed_out,
        truncated: buffer.truncated(),
    }
}

/// Final status for a completed write.
///
/// A sender that asked for an acknowledgement sees `awaiting_ack` instead of
/// `written`; the bytes are on the wire either way.
fn settle(status: DeliveryStatus, require_ack: bool) -> DeliveryStatus {
    if require_ack && status == DeliveryStatus::Written {
        DeliveryStatus::AwaitingAck
    } else {
        status
    }
}

/// Clamp a requested long-poll window to the daemon cap.
fn follow_wait(wait_ms: Option<Millis>) -> Duration {
    wait_ms.map_or(Duration::ZERO, |ms| {
        Duration::from_millis(ms).min(MAX_FOLLOW_WAIT)
    })
}

/// Build the wire response for one cursor chunk.
fn chunk_response(agent: &Agent, target: String, chunk: &CursorChunk, timed_out: bool) -> Response {
    Response::Chunk {
        agent: target,
        data: base64::engine::general_purpose::STANDARD.encode(&chunk.data),
        offset: chunk.start_offset,
        next_offset: chunk.next_offset,
        dropped: chunk.dropped,
        timed_out,
        seq: agent.seq(),
    }
}

/// Publish the writer's terminal status (or amend an earlier `unknown`).
fn apply_status(
    messages: &Mutex<MessageLog>,
    id: MessageId,
    status: DeliveryStatus,
    bytes: usize,
    notify: StatusNotify<'_>,
) {
    let at = crate::now_ms();
    let mut log = messages
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(record) = log.entries.get_mut(&id) {
        if matches!(record.status, DeliveryStatus::Acknowledged) {
            // An explicit ack proves the bytes arrived, so a late `unknown`
            // amendment must not downgrade it. Keep the byte count it reports.
            if status.is_written() && bytes > 0 {
                record.bytes = bytes;
            }
            return;
        }
        record.status = status.clone();
        record.bytes = bytes;
        record.updated_at = at;
        notify(status, bytes, at);
    }
}

/// Status to report when the caller's write wait expires.
///
/// Only a message whose write actually started becomes `unknown`: a message
/// still waiting for a queue slot stays `queued`, and a terminal status is
/// returned unchanged so a timeout can never downgrade a completed write.
fn status_after_timeout(
    messages: &Mutex<MessageLog>,
    id: MessageId,
    notify: StatusNotify<'_>,
) -> DeliveryStatus {
    let at = crate::now_ms();
    let mut log = messages
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some(record) = log.entries.get_mut(&id) else {
        return DeliveryStatus::Unknown;
    };
    match record.status {
        DeliveryStatus::Queued => return DeliveryStatus::Queued,
        DeliveryStatus::Writing => {}
        _ => return record.status.clone(),
    }
    record.status = DeliveryStatus::Unknown;
    record.bytes = 0;
    record.updated_at = at;
    notify(DeliveryStatus::Unknown, 0, at);
    DeliveryStatus::Unknown
}

fn agent_publish(agent: &Arc<Agent>, message: &Message) {
    agent.publish(Event::Message {
        agent: message.target.clone(),
        id: message.id,
        from: message.from.clone(),
        text: message.text.clone(),
        at: message.at,
        status: message.status.clone(),
    });
}

fn default_command() -> Vec<String> {
    #[cfg(windows)]
    {
        vec!["cmd.exe".to_string()]
    }
    #[cfg(unix)]
    {
        let shell = std::env::var("SHELL").unwrap_or_else(|_| "/bin/sh".to_string());
        vec![shell]
    }
}

/// Reject a working directory that is empty, missing or not a directory.
///
/// The daemon spawns the child itself, so without this check a bad `cwd`
/// surfaces as an opaque `internal` spawn failure after the name was reserved.
/// Relative paths keep their historical meaning (resolved against the daemon's
/// cwd); the CLI sends an absolute path.
fn validate_cwd(cwd: Option<&str>) -> Result<()> {
    let Some(cwd) = cwd else {
        return Ok(());
    };
    if cwd.trim().is_empty() {
        return Err(BridgeError::InvalidCwd(cwd.to_string()));
    }
    match std::fs::metadata(cwd) {
        Ok(meta) if meta.is_dir() => Ok(()),
        _ => Err(BridgeError::InvalidCwd(cwd.to_string())),
    }
}

/// One request frame as read from a connection.
enum Frame {
    /// The peer closed the connection without sending anything.
    Empty,
    /// A complete frame, trimmed of its trailing newline.
    Line(String),
    /// The frame exceeded [`MAX_REQUEST_FRAME_BYTES`] and was not parsed.
    TooLarge,
    /// The frame was not valid UTF-8 and was not parsed.
    NotUtf8,
}

/// Read one bounded, UTF-8 request frame.
///
/// `read_until` is limited with [`Read::take`], so a peer that never sends a
/// newline cannot grow the buffer past the cap. Invalid UTF-8 is reported
/// instead of surfacing as a raw I/O error, so the client gets `bad_request`.
fn read_request_frame<R: BufRead>(reader: &mut R) -> std::io::Result<Frame> {
    let mut bytes = Vec::new();
    let read = reader
        .take(MAX_REQUEST_FRAME_BYTES + 1)
        .read_until(b'\n', &mut bytes)?;
    if read == 0 {
        return Ok(Frame::Empty);
    }
    if bytes.len() as u64 > MAX_REQUEST_FRAME_BYTES {
        return Ok(Frame::TooLarge);
    }
    match String::from_utf8(bytes) {
        Ok(line) => Ok(Frame::Line(line.trim().to_string())),
        Err(_) => Ok(Frame::NotUtf8),
    }
}

fn serve_connection(inner: &Inner, stream: Stream) -> std::io::Result<()> {
    let mut reader = BufReader::new(stream);
    let line = match read_request_frame(&mut reader)? {
        Frame::Empty => return Ok(()),
        Frame::Line(line) => line,
        Frame::TooLarge => {
            let mut stream = reader.into_inner();
            return write_frame(
                &mut stream,
                &Response::Error {
                    code: ErrorCode::TooLarge,
                    message: format!("request frame exceeds {MAX_REQUEST_FRAME_BYTES} bytes"),
                },
            );
        }
        Frame::NotUtf8 => {
            let mut stream = reader.into_inner();
            return write_frame(
                &mut stream,
                &Response::Error {
                    code: ErrorCode::BadRequest,
                    message: "request frame is not valid UTF-8".to_string(),
                },
            );
        }
    };

    let (request, token) = match crate::protocol::parse_request_frame(&line) {
        Ok(frame) => frame,
        Err(err) => {
            let mut stream = reader.into_inner();
            return write_frame(
                &mut stream,
                &Response::Error {
                    code: ErrorCode::BadRequest,
                    message: err.to_string(),
                },
            );
        }
    };
    let token = token.as_deref();

    if let Request::Attach { target, from_seq } = request {
        // Authorize before `stream_attach` looks the agent up, so an
        // unauthorized caller cannot tell "forbidden" from "not found".
        if let Err(err) = inner.authorize(Verb::Attach, Some(&target), token) {
            let mut stream = reader.into_inner();
            return write_frame(
                &mut stream,
                &Response::Error {
                    code: err.code(),
                    message: err.to_string(),
                },
            );
        }
        return stream_attach(inner, reader.into_inner(), &target, from_seq);
    }

    let response = inner.handle(request, token);
    let mut stream = reader.into_inner();
    write_frame(&mut stream, &response)
}

fn stream_attach(
    inner: &Inner,
    mut stream: Stream,
    target: &str,
    from_seq: Option<u64>,
) -> std::io::Result<()> {
    let agent = match inner.get(target) {
        Ok(agent) => agent,
        Err(err) => {
            return write_frame(
                &mut stream,
                &Response::Error {
                    code: err.code(),
                    message: err.to_string(),
                },
            );
        }
    };

    let receiver = agent.subscribe();
    write_frame(
        &mut stream,
        &Event::Hello {
            agent: target.to_string(),
            protocol: PROTOCOL_VERSION,
        },
    )?;

    let should_replay = from_seq.is_none_or(|seq| seq < agent.seq());
    if should_replay {
        let replay = agent.buffer_bytes();
        if !replay.is_empty() {
            write_frame(
                &mut stream,
                &Event::Output {
                    agent: target.to_string(),
                    seq: agent.seq(),
                    data: base64::engine::general_purpose::STANDARD.encode(replay),
                },
            )?;
        }
    }

    // An already exited agent must not wait for the heartbeat tick.
    if !agent.is_running() {
        let code = agent.info().exit_code;
        write_frame(
            &mut stream,
            &Event::Exit {
                agent: target.to_string(),
                code,
            },
        )?;
        return Ok(());
    }

    let ticker = crossbeam_channel::tick(HEARTBEAT);
    let mut abandon = false;
    loop {
        select! {
            recv(receiver) -> event => {
                match event {
                    Ok(event) => {
                        let exiting = matches!(event, Event::Exit { .. });
                        if write_frame(&mut stream, &event).is_err() {
                            break;
                        }
                        if exiting {
                            break;
                        }
                    }
                    Err(_) => break,
                }
            }
            recv(ticker) -> _ => {
                if !agent.is_running() {
                    break;
                }
                if write_frame(&mut stream, &Event::Heartbeat { at: crate::now_ms() }).is_err() {
                    abandon = true;
                    break;
                }
            }
        }
    }
    debug!(agent = %target, abandon, "attach stream closed");
    Ok(())
}

fn write_frame<W: Write, T: serde::Serialize>(writer: &mut W, value: &T) -> std::io::Result<()> {
    // Build the whole frame first: NDJSON framing must never interleave a
    // newline with a partially written frame.
    let mut frame = serde_json::to_vec(value).map_err(std::io::Error::other)?;
    frame.push(b'\n');
    writer.write_all(&frame)?;
    writer.flush()
}

#[cfg(test)]
mod tests {
    use super::{
        apply_status, apply_writing, follow_wait, read_request_frame, settle, status_after_timeout,
        validate_cwd, DeliveryStatus, Frame, Message, MessageLog, Millis, Mutex, MAX_FOLLOW_WAIT,
        MAX_LOG, MAX_REQUEST_FRAME_BYTES,
    };
    use std::io::Cursor;
    use std::time::Duration;

    fn record(id: u64, target: &str, status: DeliveryStatus) -> Message {
        Message {
            id,
            target: target.to_string(),
            from: None,
            text: format!("m{id}"),
            at: id,
            updated_at: id,
            bytes: 0,
            status,
            ack: None,
        }
    }

    #[test]
    fn follow_wait_clamps_to_the_cap() {
        assert_eq!(follow_wait(None), Duration::ZERO);
        assert_eq!(follow_wait(Some(0)), Duration::ZERO);
        assert_eq!(follow_wait(Some(1_500)), Duration::from_millis(1_500));
        assert_eq!(follow_wait(Some(u64::MAX)), MAX_FOLLOW_WAIT);
    }

    /// The frame reader stops at the cap, reports non-UTF-8 input, and trims a
    /// normal line, so a peer cannot grow the buffer without a newline.
    #[test]
    fn request_frames_are_bounded_and_utf8_checked() {
        let mut empty = Cursor::new(Vec::new());
        assert!(matches!(
            read_request_frame(&mut empty).expect("read"),
            Frame::Empty
        ));

        let mut line = Cursor::new(b"{\"cmd\":\"ping\"}\n".to_vec());
        if let Frame::Line(text) = read_request_frame(&mut line).expect("read") {
            assert_eq!(text, "{\"cmd\":\"ping\"}");
        } else {
            panic!("expected a line");
        }

        let mut oversized = Cursor::new(vec![b'x'; MAX_REQUEST_FRAME_BYTES as usize + 1]);
        assert!(matches!(
            read_request_frame(&mut oversized).expect("read"),
            Frame::TooLarge
        ));

        let mut invalid = Cursor::new(vec![0xff, 0xfe, b'\n']);
        assert!(matches!(
            read_request_frame(&mut invalid).expect("read"),
            Frame::NotUtf8
        ));
    }

    #[test]
    fn cwd_must_be_a_non_empty_directory() {
        assert!(validate_cwd(None).is_ok());
        assert!(validate_cwd(Some("")).is_err());
        assert!(validate_cwd(Some("   ")).is_err());

        let dir = std::env::temp_dir();
        let dir_path = dir.display().to_string();
        assert!(validate_cwd(Some(&dir_path)).is_ok());
        let missing = dir.join("agent-bridge-cwd-that-does-not-exist");
        let missing_path = missing.display().to_string();
        assert!(validate_cwd(Some(&missing_path)).is_err());
    }

    #[test]
    fn recent_returns_the_last_entries_in_order() {
        let mut log = MessageLog::new();
        log.insert(record(1, "dev", DeliveryStatus::Written));
        log.insert(record(2, "dev", DeliveryStatus::Queued));
        log.insert(record(3, "dev", DeliveryStatus::Writing));

        let recent: Vec<u64> = log.recent(2).iter().map(|m| m.id).collect();
        assert_eq!(recent, [2, 3]);
        assert_eq!(log.recent(10).len(), 3);
    }

    #[test]
    fn pending_filters_by_target_and_status() {
        let mut log = MessageLog::new();
        log.insert(record(1, "dev", DeliveryStatus::Written));
        log.insert(record(2, "dev", DeliveryStatus::Queued));
        log.insert(record(3, "dev", DeliveryStatus::Writing));
        log.insert(record(4, "qa", DeliveryStatus::Queued));
        log.insert(record(5, "dev", DeliveryStatus::Unknown));

        let pending: Vec<u64> = log.pending("dev", 10).iter().map(|m| m.id).collect();
        assert_eq!(pending, [2, 3, 5], "unknown is still in flight");
        assert_eq!(log.pending("dev", 1).len(), 1);
        assert_eq!(log.pending("qa", 10).len(), 1);
        assert!(log.pending("nobody", 10).is_empty());
    }

    /// Timeout transitions: only a started write becomes `unknown`; a queued
    /// one stays queued and a terminal one is never downgraded.
    #[test]
    fn timeout_only_marks_a_started_write_unknown() {
        let log = Mutex::new(MessageLog::new());
        log.lock()
            .expect("log")
            .insert(record(1, "dev", DeliveryStatus::Queued));

        let seen: Mutex<Vec<(DeliveryStatus, usize)>> = Mutex::new(Vec::new());
        let notify = |status: DeliveryStatus, bytes: usize, _at: Millis| {
            seen.lock().expect("seen").push((status, bytes));
        };

        assert_eq!(
            status_after_timeout(&log, 1, &notify),
            DeliveryStatus::Queued,
            "a message that never started must not be reported unknown"
        );
        assert!(seen.lock().expect("seen").is_empty());

        apply_writing(&log, 1, &notify);
        assert_eq!(
            status_after_timeout(&log, 1, &notify),
            DeliveryStatus::Unknown
        );
        assert_eq!(
            *seen.lock().expect("seen"),
            [(DeliveryStatus::Writing, 0), (DeliveryStatus::Unknown, 0)]
        );

        // The writer finishing later amends the unknown record.
        apply_status(&log, 1, DeliveryStatus::Written, 7, &notify);
        assert_eq!(
            log.lock().expect("log").get(1).expect("record").status,
            DeliveryStatus::Written
        );
        assert_eq!(
            status_after_timeout(&log, 1, &notify),
            DeliveryStatus::Written,
            "a timeout must never downgrade a completed write"
        );
        assert_eq!(log.lock().expect("log").get(1).expect("record").bytes, 7);
    }

    #[test]
    fn the_log_is_bounded() {
        let mut log = MessageLog::new();
        for id in 1..=(MAX_LOG as u64 + 5) {
            log.insert(record(id, "dev", DeliveryStatus::Written));
        }
        assert_eq!(log.recent(MAX_LOG + 100).len(), MAX_LOG);
        assert!(log.get(1).is_none());
        assert!(log.get(MAX_LOG as u64 + 5).is_some());
    }

    #[test]
    fn settle_maps_a_completed_write_to_awaiting_ack_when_requested() {
        assert_eq!(
            settle(DeliveryStatus::Written, true),
            DeliveryStatus::AwaitingAck
        );
        assert_eq!(
            settle(DeliveryStatus::Written, false),
            DeliveryStatus::Written
        );
        let failed = DeliveryStatus::Failed {
            code: crate::protocol::ErrorCode::Conflict,
            detail: "gone".to_string(),
        };
        assert_eq!(
            settle(failed.clone(), true),
            failed,
            "a failed write never becomes awaiting_ack"
        );
        assert_eq!(
            settle(DeliveryStatus::Unknown, true),
            DeliveryStatus::Unknown
        );
    }

    /// An explicit ack is stronger than the write outcome: a late `done`
    /// event must not downgrade it, but may fill in the byte count.
    #[test]
    fn an_acknowledgement_survives_a_late_write_outcome() {
        let log = Mutex::new(MessageLog::new());
        log.lock()
            .expect("log")
            .insert(record(1, "dev", DeliveryStatus::Acknowledged));
        let seen = std::sync::atomic::AtomicUsize::new(0);
        let notify = |_status: DeliveryStatus, _bytes: usize, _at: Millis| {
            seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        };

        apply_status(&log, 1, DeliveryStatus::Written, 9, &notify);
        let guard = log.lock().expect("log");
        let message = guard.get(1).expect("record");
        assert_eq!(message.status, DeliveryStatus::Acknowledged);
        assert_eq!(message.bytes, 9, "the confirmed byte count is kept");
        drop(guard);
        assert_eq!(
            seen.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "no status event is emitted for a downgrade that did not happen"
        );
    }
}
