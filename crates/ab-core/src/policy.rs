//! Authorization policy: loading, validation and per-request decisions.
//!
//! The endpoint already restricts *other* OS users. A policy adds cooperative
//! least privilege inside that boundary: bearer tokens map to rules, and a rule
//! grants a set of verbs for a set of agent-name patterns. The design, its
//! limits and the threat reasoning live in `docs/policy.md`.
//!
//! The file is fail-closed. A configured but missing file, a malformed file, an
//! unknown field, a duplicate token or name, or (on Unix) a file that another
//! user could rewrite all refuse to start the daemon. The only case that keeps
//! the historical allow-all behaviour is the default `<state>/policy.json`
//! being absent.

use std::collections::HashSet;
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};

use serde::Deserialize;

use crate::paths;
use crate::{BridgeError, Result};

/// Environment variable that overrides the policy path (must be absolute).
pub const POLICY_ENV: &str = "AGENT_BRIDGE_POLICY";

/// Environment variable a client uses to present its bearer token.
pub const TOKEN_ENV: &str = "AGENT_BRIDGE_TOKEN";

/// Default file name inside the daemon's state directory.
pub const POLICY_FILE: &str = "policy.json";

/// Hard cap on the policy file, in bytes.
pub const MAX_POLICY_BYTES: usize = 256 * 1024;

/// Largest raw byte span one cursor read may return.
pub const MAX_READ_BYTES: usize = 64 * 1024;

/// Prefix that makes a token recognisable in logs and secret scanners.
pub const TOKEN_PREFIX: &str = "abt_";

/// Number of hex characters after [`TOKEN_PREFIX`].
pub const TOKEN_HEX_LEN: usize = 64;

/// Longest rule name accepted by the schema.
const MAX_RULE_NAME: usize = 64;

/// Operations a rule can grant.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Verb {
    /// `List`.
    List,
    /// `Read` (line and cursor views).
    Read,
    /// `Attach` streams, including the keystrokes they carry.
    Attach,
    /// `Send`, `Ack`, and standalone `Input`/`Resize`.
    Write,
    /// `New`.
    Create,
    /// `Kill`.
    Terminate,
    /// `Log`, `MessageStatus`, `Pending`.
    Log,
    /// `Shutdown`.
    Shutdown,
}

impl Verb {
    /// Stable label used in logs and error context.
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::List => "list",
            Self::Read => "read",
            Self::Attach => "attach",
            Self::Write => "write",
            Self::Create => "create",
            Self::Terminate => "terminate",
            Self::Log => "log",
            Self::Shutdown => "shutdown",
        }
    }
}

/// Per-rule limits a grant may carry.
///
/// `None` means "use the daemon-wide default". Callers clamp to their own hard
/// caps; the policy cannot raise a limit above what the daemon allows.
#[derive(Debug, Clone, Copy, Default)]
pub struct Grant {
    /// Cursor-read byte cap for this caller.
    pub read_bytes: Option<usize>,
    /// Per-message cap for this caller.
    pub max_message_bytes: Option<usize>,
}

/// Why a request was denied: the matched rule, if the token named one.
#[derive(Debug, Clone, Copy)]
pub struct Denial<'a> {
    /// Rule that denied the request, or `None` for the default verdict.
    pub rule: Option<&'a str>,
}

/// Default verdict for unauthenticated callers and unmatched requests.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Decision {
    Allow,
    Deny,
}

/// An agent-name pattern: exact, or a prefix when it ends with `*`.
#[derive(Debug, Clone)]
struct Pattern {
    body: String,
    prefix: bool,
}

impl Pattern {
    fn parse(value: &str) -> std::result::Result<Self, String> {
        if value.is_empty() {
            return Err("agent pattern must not be empty".to_string());
        }
        let Some(body) = value.strip_suffix('*') else {
            if value.contains('*') {
                return Err(format!(
                    "agent pattern '{value}' may only use '*' as the last character"
                ));
            }
            return Self::exact(value.to_string());
        };
        if body.contains('*') {
            return Err(format!(
                "agent pattern '{value}' may only use '*' as the last character"
            ));
        }
        if body.is_empty() {
            return Ok(Self {
                body: String::new(),
                prefix: true,
            });
        }
        let pattern = Self::exact(body.to_string())?;
        Ok(Self {
            body: pattern.body,
            prefix: true,
        })
    }

    fn exact(body: String) -> std::result::Result<Self, String> {
        if !body
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.')
        {
            return Err(format!(
                "agent pattern '{body}' may only contain letters, digits, '-', '_' and '.'"
            ));
        }
        Ok(Self {
            body,
            prefix: false,
        })
    }

    fn matches(&self, agent: &str) -> bool {
        if self.prefix {
            agent.starts_with(&self.body)
        } else {
            agent == self.body
        }
    }
}

/// One validated rule.
#[derive(Debug)]
struct Rule {
    name: String,
    token: String,
    allow: Vec<Verb>,
    agents: Vec<Pattern>,
    read_bytes: Option<usize>,
    max_message_bytes: Option<usize>,
}

impl Rule {
    fn grant(&self) -> Grant {
        Grant {
            read_bytes: self.read_bytes,
            max_message_bytes: self.max_message_bytes,
        }
    }
}

/// A validated policy file.
#[derive(Debug)]
pub struct Policy {
    default: Decision,
    rules: Vec<Rule>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawPolicy {
    version: u32,
    default: Decision,
    rules: Vec<RawRule>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawRule {
    name: String,
    token: String,
    #[serde(default)]
    allow: Vec<Verb>,
    #[serde(default)]
    agents: Vec<String>,
    #[serde(default)]
    read_bytes: Option<usize>,
    #[serde(default)]
    max_message_bytes: Option<usize>,
}

impl Policy {
    /// Load the policy, if one is configured.
    ///
    /// Returns `Ok(None)` only when the default `<state>/policy.json` does not
    /// exist. Every other failure is an error the caller must treat as fatal.
    ///
    /// # Errors
    ///
    /// Returns [`BridgeError::Policy`] for a missing configured file, an
    /// unreadable or oversized file, invalid JSON, a schema violation, or
    /// permissions the daemon cannot vouch for.
    pub fn load() -> Result<Option<Self>> {
        let default_path = paths::base_dir().join(POLICY_FILE);
        let path = if let Some(value) = std::env::var_os(POLICY_ENV) {
            let path = PathBuf::from(value);
            if !path.is_absolute() {
                return Err(BridgeError::Policy(format!(
                    "{POLICY_ENV} must be an absolute path, got '{}'",
                    path.display()
                )));
            }
            if !exists(&path)? {
                return Err(BridgeError::Policy(format!(
                    "{POLICY_ENV} points at '{}', which does not exist",
                    path.display()
                )));
            }
            path
        } else {
            if !exists(&default_path)? {
                tracing::info!(
                    path = %default_path.display(),
                    "no policy file; allowing every same-user client"
                );
                return Ok(None);
            }
            default_path
        };
        check_location(&path)?;
        let policy = Self::load_file(&path)?;
        if policy.default == Decision::Allow {
            tracing::warn!(
                path = %path.display(),
                "policy default is 'allow'; every same-user client may use every verb"
            );
        }
        tracing::info!(
            path = %path.display(),
            rules = policy.rule_count(),
            default = ?policy.default,
            "policy loaded"
        );
        Ok(Some(policy))
    }

    fn load_file(path: &Path) -> Result<Self> {
        let mut file = File::open(path).map_err(|err| {
            BridgeError::Policy(format!("cannot open '{}': {err}", path.display()))
        })?;
        let mut buffer = Vec::new();
        file.by_ref()
            .take(MAX_POLICY_BYTES as u64 + 1)
            .read_to_end(&mut buffer)
            .map_err(|err| {
                BridgeError::Policy(format!("cannot read '{}': {err}", path.display()))
            })?;
        if buffer.len() > MAX_POLICY_BYTES {
            return Err(BridgeError::Policy(format!(
                "'{}' is larger than {MAX_POLICY_BYTES} bytes",
                path.display()
            )));
        }
        let text = String::from_utf8(buffer)
            .map_err(|_| BridgeError::Policy(format!("'{}' is not valid UTF-8", path.display())))?;
        Self::parse(&text).map_err(|err| {
            BridgeError::Policy(format!("invalid policy '{}': {err}", path.display()))
        })
    }

    fn parse(text: &str) -> std::result::Result<Self, String> {
        let raw: RawPolicy = serde_json::from_str(text).map_err(|err| err.to_string())?;
        Self::validate(raw)
    }

    fn validate(raw: RawPolicy) -> std::result::Result<Self, String> {
        if raw.version != 1 {
            return Err(format!(
                "unsupported policy version {} (expected 1)",
                raw.version
            ));
        }
        let mut names = HashSet::new();
        let mut tokens = HashSet::new();
        let mut rules = Vec::with_capacity(raw.rules.len());
        for raw_rule in raw.rules {
            if !valid_rule_name(&raw_rule.name) {
                return Err(format!(
                    "invalid rule name '{}': use 1-{MAX_RULE_NAME} characters of a-z, 0-9, '-' or '_'",
                    raw_rule.name
                ));
            }
            if !names.insert(raw_rule.name.clone()) {
                return Err(format!("duplicate rule name '{}'", raw_rule.name));
            }
            if !valid_token(&raw_rule.token) {
                return Err(format!(
                    "rule '{}': token must be '{TOKEN_PREFIX}' followed by {TOKEN_HEX_LEN} lowercase hex characters",
                    raw_rule.name
                ));
            }
            if !tokens.insert(raw_rule.token.clone()) {
                return Err(format!("duplicate token in rule '{}'", raw_rule.name));
            }
            let mut agents = Vec::with_capacity(raw_rule.agents.len());
            for agent in &raw_rule.agents {
                agents.push(
                    Pattern::parse(agent)
                        .map_err(|err| format!("rule '{}': {err}", raw_rule.name))?,
                );
            }
            if raw_rule.read_bytes == Some(0) {
                return Err(format!(
                    "rule '{}': read_bytes must be at least 1",
                    raw_rule.name
                ));
            }
            if raw_rule.max_message_bytes == Some(0) {
                return Err(format!(
                    "rule '{}': max_message_bytes must be at least 1",
                    raw_rule.name
                ));
            }
            rules.push(Rule {
                name: raw_rule.name,
                token: raw_rule.token,
                allow: raw_rule.allow,
                agents,
                read_bytes: raw_rule.read_bytes,
                max_message_bytes: raw_rule.max_message_bytes,
            });
        }
        Ok(Self {
            default: raw.default,
            rules,
        })
    }

    /// Decide one request.
    ///
    /// A token that matches a rule is never merged with another rule: the
    /// matching rule alone decides, and an unmatched (or absent) token falls
    /// back to `default`. The error names the matched rule (for the denial log)
    /// or `None` when the default verdict applied; it never echoes the token.
    ///
    /// # Errors
    ///
    /// Returns [`Denial`] when the request is not granted.
    pub fn authorize(
        &self,
        token: Option<&str>,
        verb: Verb,
        agent: Option<&str>,
    ) -> std::result::Result<Grant, Denial<'_>> {
        match self.find(token) {
            Some(rule) => {
                if !rule.allow.contains(&verb) {
                    return Err(Denial {
                        rule: Some(rule.name.as_str()),
                    });
                }
                if let Some(agent) = agent {
                    if !rule.agents.iter().any(|pattern| pattern.matches(agent)) {
                        return Err(Denial {
                            rule: Some(rule.name.as_str()),
                        });
                    }
                }
                Ok(rule.grant())
            }
            None => match self.default {
                Decision::Allow => Ok(Grant::default()),
                Decision::Deny => Err(Denial { rule: None }),
            },
        }
    }

    /// Compare every rule in constant time so a local client cannot learn a
    /// token prefix from timing.
    fn find(&self, token: Option<&str>) -> Option<&Rule> {
        let presented = token?;
        let mut found = None;
        for rule in &self.rules {
            if constant_time_eq(rule.token.as_bytes(), presented.as_bytes()) {
                found = Some(rule);
            }
        }
        found
    }

    /// Number of rules, for startup logging and tests.
    #[must_use]
    pub fn rule_count(&self) -> usize {
        self.rules.len()
    }
}

/// Map a request to the verb and agent a policy checks.
///
/// `Ping` and `Version` return `None`: they are answered before matching so a
/// client can discover a protocol mismatch (and read the daemon version) before
/// it has a token.
#[must_use]
pub fn subject(request: &crate::protocol::Request) -> Option<(Verb, Option<&str>)> {
    use crate::protocol::Request;
    match request {
        Request::Ping | Request::Version => None,
        Request::List => Some((Verb::List, None)),
        Request::New { name, .. } => Some((Verb::Create, Some(name))),
        Request::Send { target, .. }
        | Request::Ack { target, .. }
        | Request::Input { target, .. }
        | Request::Resize { target, .. } => Some((Verb::Write, Some(target))),
        Request::Read { target, .. } => Some((Verb::Read, Some(target))),
        Request::Kill { name, .. } => Some((Verb::Terminate, Some(name))),
        Request::Attach { target, .. } => Some((Verb::Attach, Some(target))),
        Request::Log { .. } | Request::MessageStatus { .. } => Some((Verb::Log, None)),
        Request::Pending { target, .. } => Some((Verb::Log, Some(target))),
        Request::Shutdown => Some((Verb::Shutdown, None)),
    }
}

fn exists(path: &Path) -> Result<bool> {
    match std::fs::metadata(path) {
        Ok(_) => Ok(true),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(BridgeError::Policy(format!(
            "cannot stat '{}': {err}",
            path.display()
        ))),
    }
}

/// Refuse a file whose access controls the daemon cannot vouch for.
#[cfg(unix)]
fn check_location(path: &Path) -> Result<()> {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    let metadata = std::fs::metadata(path)
        .map_err(|err| BridgeError::Policy(format!("cannot stat '{}': {err}", path.display())))?;
    let mode = metadata.permissions().mode() & 0o777;
    if mode & 0o077 != 0 {
        return Err(BridgeError::Policy(format!(
            "'{}' must not be readable or writable by group/other (found {mode:03o}, need 0600 or stricter)",
            path.display()
        )));
    }
    let uid = rustix::process::geteuid().as_raw();
    if metadata.uid() != uid {
        return Err(BridgeError::Policy(format!(
            "'{}' is owned by uid {}, not the daemon's uid {uid}",
            path.display(),
            metadata.uid()
        )));
    }
    Ok(())
}

/// On Windows the policy must live inside the state directory: v1 has no way to
/// query an arbitrary file's DACL (`unsafe_code = "forbid"`, and `interprocess`
/// only handles descriptors for endpoints), so the pipe DACL stays the real
/// boundary and this check is a speed bump.
#[cfg(windows)]
fn check_location(path: &Path) -> Result<()> {
    let dir = std::fs::canonicalize(paths::base_dir()).map_err(|err| {
        BridgeError::Policy(format!(
            "cannot resolve the state directory '{}': {err}",
            paths::base_dir().display()
        ))
    })?;
    let file = std::fs::canonicalize(path).map_err(|err| {
        BridgeError::Policy(format!("cannot resolve '{}': {err}", path.display()))
    })?;
    if !file.starts_with(&dir) {
        return Err(BridgeError::Policy(format!(
            "'{}' must live inside the state directory '{}' on Windows",
            file.display(),
            dir.display()
        )));
    }
    Ok(())
}

fn valid_rule_name(name: &str) -> bool {
    if name.is_empty() || name.len() > MAX_RULE_NAME {
        return false;
    }
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !first.is_ascii_lowercase() && !first.is_ascii_digit() {
        return false;
    }
    name.chars()
        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_')
}

fn valid_token(token: &str) -> bool {
    let Some(hex) = token.strip_prefix(TOKEN_PREFIX) else {
        return false;
    };
    hex.len() == TOKEN_HEX_LEN
        && hex
            .chars()
            .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
}

/// Compare two byte strings without an early exit on the first difference.
///
/// Token lengths are fixed by the schema, so the length check leaks nothing
/// beyond "this is not a token".
fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    let mut difference = 0u8;
    for (a, b) in left.iter().zip(right) {
        difference |= a ^ b;
    }
    difference == 0
}

#[cfg(test)]
mod tests {
    use super::{subject, Policy, Verb};
    use crate::protocol::Request;

    fn policy(json: &str) -> Policy {
        Policy::parse(json).expect("policy should parse")
    }

    fn token(seed: char) -> String {
        format!("abt_{}", seed.to_string().repeat(64))
    }

    #[test]
    fn tokens_are_formatted_and_unique() {
        let good = token('a');
        let file = format!(
            r#"{{"version":1,"default":"deny","rules":[
                {{"name":"a","token":"{good}","allow":["read"],"agents":["builder"]}}
            ]}}"#
        );
        assert_eq!(policy(&file).rule_count(), 1);

        for bad in [
            "abt_",
            "ABT_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "abt_AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA",
            "abt_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        ] {
            let json = format!(
                r#"{{"version":1,"default":"deny","rules":[{{"name":"a","token":"{bad}"}}]}}"#
            );
            assert!(Policy::parse(&json).is_err(), "{bad} should be rejected");
        }

        let duplicate = format!(
            r#"{{"version":1,"default":"deny","rules":[
                {{"name":"a","token":"{good}"}},
                {{"name":"b","token":"{good}"}}
            ]}}"#
        );
        assert!(Policy::parse(&duplicate).is_err());
    }

    #[test]
    fn schema_errors_fail_closed() {
        let good = token('b');
        for bad in [
            r#"{"version":2,"default":"deny","rules":[]}"#,
            r#"{"version":1,"rules":[]}"#,
            r#"{"version":1,"default":"maybe","rules":[]}"#,
            r#"{"version":1,"default":"deny","rules":[],"extra":1}"#,
            r#"{"version":1,"default":"deny","rules":[{"name":"a","token":"abt_b","alow":["read"]}]}"#,
            r#"{"version":1,"default":"deny","rules":[{"name":"a","token":"abt_b","deny":["read"]}]}"#,
            r#"{"version":1,"default":"deny","rules":[{"name":"a","token":"abt_b","allow":["fly"]}]}"#,
            r#"{"version":1,"default":"deny","rules":[{"name":"a","token":"abt_b","agents":["a b"]}]}"#,
            r#"{"version":1,"default":"deny","rules":[{"name":"a","token":"abt_b","agents":["a*b"]}]}"#,
            r#"{"version":1,"default":"deny","rules":[{"name":"a","token":"abt_b","read_bytes":0}]}"#,
        ] {
            assert!(Policy::parse(bad).is_err(), "should be rejected: {bad}");
        }
        assert!(Policy::parse(&format!(
            r#"{{"version":1,"default":"deny","rules":[{{"name":"a","token":"{good}"}},{{"name":"a","token":"abt_c"}}]}}"#
        ))
        .is_err());
    }

    #[test]
    fn agent_patterns_match_exactly_or_by_prefix() {
        let reader = token('c');
        let policy = policy(&format!(
            r#"{{"version":1,"default":"deny","rules":[
                {{"name":"reader","token":"{reader}","allow":["read"],"agents":["builder","ci-*","*"]}}
            ]}}"#
        ));
        // "*" in the list matches every name.
        assert!(policy
            .authorize(Some(&reader), Verb::Read, Some("anything"))
            .is_ok());
        assert!(policy
            .authorize(Some(&reader), Verb::Write, Some("anything"))
            .is_err());
    }

    #[test]
    fn prefix_patterns_and_default_agents() {
        let ci = token('d');
        let policy = policy(&format!(
            r#"{{"version":1,"default":"deny","rules":[
                {{"name":"ci","token":"{ci}","allow":["read","list"],"agents":["ci-*"]}},
                {{"name":"globals","token":"{}","allow":["list"]}}
            ]}}"#,
            token('e')
        ));
        assert!(policy
            .authorize(Some(&ci), Verb::Read, Some("ci-1"))
            .is_ok());
        assert!(policy
            .authorize(Some(&ci), Verb::Read, Some("builder"))
            .is_err());
        // An agent-scoped verb does not match an empty `agents` list.
        let globals = token('e');
        assert!(policy
            .authorize(Some(&globals), Verb::Read, Some("ci-1"))
            .is_err());
        // ...but a global verb ignores it.
        assert!(policy.authorize(Some(&globals), Verb::List, None).is_ok());
    }

    #[test]
    fn unknown_or_absent_tokens_fall_back_to_default() {
        let known = token('f');
        let deny = policy(&format!(
            r#"{{"version":1,"default":"deny","rules":[{{"name":"a","token":"{known}","allow":["list"]}}]}}"#
        ));
        assert!(deny.authorize(None, Verb::List, None).is_err());
        assert!(deny.authorize(Some(&token('0')), Verb::List, None).is_err());
        assert!(deny.authorize(Some(&known), Verb::List, None).is_ok());

        let allow = policy(r#"{"version":1,"default":"allow","rules":[]}"#);
        assert!(allow.authorize(None, Verb::Terminate, Some("x")).is_ok());
    }

    #[test]
    fn requests_map_to_one_verb_each() {
        let cases = [
            (Request::Ping, None),
            (Request::Version, None),
            (Request::List, Some((Verb::List, None))),
            (Request::Shutdown, Some((Verb::Shutdown, None))),
            (Request::Log { limit: None }, Some((Verb::Log, None))),
            (Request::MessageStatus { id: 1 }, Some((Verb::Log, None))),
            (
                Request::Pending {
                    target: "a".to_string(),
                    limit: None,
                },
                Some((Verb::Log, Some("a"))),
            ),
            (
                Request::Read {
                    target: "a".to_string(),
                    lines: None,
                    since: None,
                    wait_ms: None,
                },
                Some((Verb::Read, Some("a"))),
            ),
            (
                Request::Kill {
                    name: "a".to_string(),
                    force: Some(false),
                },
                Some((Verb::Terminate, Some("a"))),
            ),
            (
                Request::Attach {
                    target: "a".to_string(),
                    from_seq: None,
                },
                Some((Verb::Attach, Some("a"))),
            ),
            (
                Request::Send {
                    target: "a".to_string(),
                    message: "hi".to_string(),
                    from: None,
                    enter: None,
                    wait: None,
                    queue_timeout_ms: None,
                    write_timeout_ms: None,
                    paste: None,
                    require_ack: None,
                    wait_idle: None,
                    wait_reply: None,
                    timeout_ms: None,
                },
                Some((Verb::Write, Some("a"))),
            ),
        ];
        for (request, expected) in cases {
            assert_eq!(subject(&request), expected, "{request:?}");
        }
    }
}
