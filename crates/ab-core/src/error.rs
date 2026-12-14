//! Error types shared by the agent-bridge core and CLI.

use crate::protocol::ErrorCode;

/// Result alias used across the crate.
pub type Result<T> = std::result::Result<T, BridgeError>;

/// Every failure mode the bridge can report.
#[derive(Debug, thiserror::Error)]
pub enum BridgeError {
    /// Underlying OS / socket / PTY failure.
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),

    /// A frame could not be encoded or decoded.
    #[error("protocol error: {0}")]
    Protocol(String),

    /// A command line was internally inconsistent.
    #[error("{0}")]
    Usage(String),

    /// The daemon socket could not be reached.
    #[error("daemon is not running (expected socket at {0})")]
    DaemonNotRunning(String),

    /// No agent is registered under that name.
    #[error("agent '{0}' not found")]
    AgentNotFound(String),

    /// Name collision while creating an agent.
    #[error("agent '{0}' already exists")]
    AgentExists(String),

    /// Name violates the naming rules.
    #[error("invalid agent name '{0}': use 1-32 characters of a-z, A-Z, 0-9, '-' or '_'")]
    InvalidName(String),

    /// The requested working directory is missing or not a directory.
    #[error("working directory '{0}' does not exist or is not a directory")]
    InvalidCwd(String),

    /// The agent process has already terminated.
    #[error("agent '{0}' has already exited")]
    AgentExited(String),

    /// The message exceeds the configured size limit.
    #[error("message is {bytes} bytes, limit is {limit} bytes (raise {env})")]
    MessageTooLarge {
        /// Payload size including the trailing carriage return.
        bytes: usize,
        /// Active limit.
        limit: usize,
        /// Environment variable that controls the limit.
        env: &'static str,
    },

    /// No message is registered under that id.
    #[error("message '{0}' not found (ids are per daemon; a restart clears history)")]
    MessageNotFound(u64),

    /// A message was accepted but the daemon could not write it.
    #[error("message {id} failed: {detail}")]
    DeliveryFailed {
        /// Message identifier.
        id: u64,
        /// Cause reported by the write path.
        detail: String,
    },

    /// The request is valid but the object is in a state that forbids it.
    #[error("{0}")]
    Conflict(String),

    /// A `--wait-idle` deadline expired while the target was still busy.
    #[error("agent '{target}' stayed busy for {millis} ms")]
    WaitIdleTimeout {
        /// Target agent name.
        target: String,
        /// Deadline that expired.
        millis: u64,
    },

    /// A read cursor is ahead of the agent's output stream.
    #[error(
        "read offset {since} is ahead of the {total} bytes produced by agent '{target}' (offsets reset on restart)"
    )]
    CursorAhead {
        /// Target agent name.
        target: String,
        /// Offset the caller asked for.
        since: u64,
        /// Bytes produced so far by that agent.
        total: u64,
    },

    /// The daemon's authorization policy denies the request.
    #[error("forbidden by the daemon's authorization policy")]
    Forbidden,

    /// The policy file could not be loaded or failed validation.
    #[error("policy error: {0}")]
    Policy(String),

    /// Generic daemon-side failure.
    #[error("{0}")]
    Daemon(String),
}

impl BridgeError {
    /// Stable machine-readable code carried on the wire.
    #[must_use]
    pub fn code(&self) -> ErrorCode {
        match self {
            Self::AgentNotFound(_) | Self::MessageNotFound(_) => ErrorCode::NotFound,
            Self::AgentExists(_) | Self::AgentExited(_) | Self::DeliveryFailed { .. } => {
                ErrorCode::Conflict
            }
            Self::Conflict(_) => ErrorCode::Conflict,
            Self::InvalidName(_)
            | Self::InvalidCwd(_)
            | Self::Protocol(_)
            | Self::Usage(_)
            | Self::CursorAhead { .. } => ErrorCode::BadRequest,
            Self::MessageTooLarge { .. } => ErrorCode::TooLarge,
            Self::WaitIdleTimeout { .. } => ErrorCode::Timeout,
            Self::Forbidden => ErrorCode::Forbidden,
            Self::DaemonNotRunning(_) | Self::Daemon(_) => ErrorCode::NotRunning,
            // A policy failure is a daemon-side configuration fault; it never
            // travels as a reply, so it must not masquerade as "not running".
            Self::Policy(_) | Self::Io(_) => ErrorCode::Internal,
        }
    }
}

impl From<serde_json::Error> for BridgeError {
    fn from(err: serde_json::Error) -> Self {
        Self::Protocol(err.to_string())
    }
}

impl From<anyhow::Error> for BridgeError {
    fn from(err: anyhow::Error) -> Self {
        Self::Daemon(err.to_string())
    }
}
