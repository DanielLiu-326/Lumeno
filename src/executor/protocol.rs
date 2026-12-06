use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const PROTOCOL_VERSION: u32 = 1;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RunnerKind {
    Grade,
    Ai,
}

impl RunnerKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Grade => "grade",
            Self::Ai => "ai",
        }
    }

    pub fn from_str(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "grade" => Some(Self::Grade),
            "ai" => Some(Self::Ai),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PairRequest {
    pub protocol: u32,
    pub fingerprint: String,
    pub code: String,
    pub name: String,
    pub kind: RunnerKind,
    #[serde(default)]
    pub capabilities: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_revision: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PairStatus {
    pub status: String,
    pub fingerprint: String,
    pub code: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PollRequest {
    pub fingerprint: String,
    pub kind: RunnerKind,
    #[serde(default)]
    pub capabilities: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_revision: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TaskAssignment {
    pub id: String,
    pub task_type: String,
    pub payload: Value,
    pub input_path: String,
    pub input_name: String,
    pub input_size: u64,
    pub result_path: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ProgressRequest {
    pub fingerprint: String,
    pub message: String,
    #[serde(default)]
    pub processed: u64,
    #[serde(default)]
    pub total: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ExecutorView {
    pub fingerprint: String,
    pub name: String,
    pub kind: RunnerKind,
    pub capabilities: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_revision: Option<String>,
    pub priority: i32,
    pub trusted: bool,
    pub online: bool,
    pub code: String,
    pub last_seen: u64,
    #[serde(default)]
    pub created_at: u64,
    #[serde(default)]
    pub ip: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PriorityUpdate {
    pub runners: Vec<PriorityEntry>,
    pub local_grade: i32,
    pub local_ai: i32,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PriorityEntry {
    pub fingerprint: String,
    #[serde(default)]
    pub kind: Option<RunnerKind>,
    pub priority: i32,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TrustRequest {
    pub fingerprint: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RemoveRequest {
    pub fingerprint: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RenameRequest {
    pub fingerprint: String,
    pub name: String,
}
