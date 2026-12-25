//! Types that cross the network. docs/protocol.md is the contract; this file implements it.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

pub type Inputs = Map<String, Value>;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum State {
    Accepted,
    Running,
    Settling,
    Succeeded,
    Failed,
    TimedOut,
    Cancelled,
    Unknown,
}

impl State {
    pub fn as_str(self) -> &'static str {
        match self {
            State::Accepted => "accepted",
            State::Running => "running",
            State::Settling => "settling",
            State::Succeeded => "succeeded",
            State::Failed => "failed",
            State::TimedOut => "timed_out",
            State::Cancelled => "cancelled",
            State::Unknown => "unknown",
        }
    }

    pub fn parse(text: &str) -> Option<State> {
        serde_json::from_value(Value::String(text.to_string())).ok()
    }

    pub fn is_final(self) -> bool {
        !matches!(self, State::Accepted | State::Running | State::Settling)
    }
}

/// What a caller may do after an error.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Retry {
    /// Send the same request again.
    Same,
    /// The request has to change first.
    Change,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WireError {
    pub kind: String,
    pub message: String,
    pub retry: Retry,
}

impl WireError {
    pub fn new(kind: &str, message: impl Into<String>) -> Self {
        let retry = match kind {
            "busy" | "internal" => Retry::Same,
            _ => Retry::Change,
        };
        WireError { kind: kind.into(), message: message.into(), retry }
    }

    pub fn status(&self) -> u16 {
        match self.kind.as_str() {
            "unauthenticated" | "clock_skew" => 401,
            "forbidden" => 403,
            "not_found" => 404,
            "key_conflict" => 409,
            "busy" => 429,
            "internal" => 500,
            _ => 400,
        }
    }
}

impl std::fmt::Display for WireError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.kind, self.message)
    }
}

impl std::error::Error for WireError {}

pub type Reply<T> = Result<T, WireError>;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Job {
    pub id: String,
    pub key: String,
    pub action: String,
    pub inputs: Inputs,
    pub state: State,
    /// Rises by one on every change; pass it to `watch` as `since`.
    pub rev: i64,
    pub attempt: i64,
    pub caller: String,
    pub task: Option<String>,
    pub created: i64,
    pub started: Option<i64>,
    pub finished: Option<i64>,
    pub exit: Option<i32>,
    pub output: Option<Value>,
    pub stderr: Option<String>,
    pub detail: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DiscoverReq {
    #[serde(default)]
    pub query: String,
    #[serde(default)]
    pub grants: Vec<Value>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DescribeReq {
    pub action: String,
    #[serde(default)]
    pub grants: Vec<Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CallReq {
    pub action: String,
    /// Chosen by the caller. The same key never starts a second job.
    pub key: String,
    #[serde(default)]
    pub inputs: Inputs,
    #[serde(default)]
    pub task: Option<String>,
    #[serde(default)]
    pub grants: Vec<Value>,
}

/// Names a job by its id, or by the key its caller chose (for a caller that never saw the reply).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JobReq {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub since: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wait_seconds: Option<u64>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct ActionSummary {
    pub name: String,
    pub description: String,
    pub retry_safe: bool,
}

pub fn key_conflict(key: &str, id: &str) -> WireError {
    WireError::new("key_conflict", format!("key `{key}` already belongs to job {id} with another action or inputs"))
}
