use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use base64::Engine;
use rand::Rng;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use tokio::sync::{Mutex, Notify, oneshot};
use uuid::Uuid;

use super::protocol::{
    ExecutorView, PairRequest, PairStatus, PollRequest, PriorityUpdate, RunnerKind, TaskAssignment,
};

const CONFIG_FILE: &str = "executors.json";
const ONLINE_WINDOW: Duration = Duration::from_secs(35);
const TASK_LEASE: Duration = Duration::from_secs(120);
const TASK_WAIT: Duration = Duration::from_secs(600);

#[derive(Clone, Serialize, Deserialize)]
struct ExecutorRecord {
    fingerprint: String,
    name: String,
    kind: RunnerKind,
    capabilities: Vec<String>,
    model_revision: Option<String>,
    priority: i32,
    trusted: bool,
    code: String,
    #[serde(default)]
    created_at: u64,
    token_hash: Option<String>,
    /// Returned once to the runner after an admin trusts it. Cleared after the
    /// runner fetches it or on restart.
    pending_token: Option<String>,
    last_seen: u64,
    #[serde(default)]
    ip: String,
}

#[derive(Clone, Serialize, Deserialize)]
struct Persisted {
    executors: HashMap<String, ExecutorRecord>,
    local_grade_priority: i32,
    local_ai_priority: i32,
}

impl Default for Persisted {
    fn default() -> Self {
        Self {
            executors: HashMap::new(),
            local_grade_priority: 100,
            local_ai_priority: 100,
        }
    }
}

#[derive(Clone)]
pub struct TaskResources {
    pub root: PathBuf,
    pub luts: HashSet<String>,
}

struct TaskRecord {
    id: Uuid,
    task_type: String,
    runner_kind: RunnerKind,
    payload: Value,
    input_path: Option<PathBuf>,
    input_name: String,
    input_size: u64,
    resources: Option<TaskResources>,
    assigned: Option<String>,
    lease_until: Option<Instant>,
    cancelled: bool,
    result: Option<oneshot::Sender<Result<Vec<u8>, String>>>,
}

pub struct PendingTask {
    pub id: Uuid,
    receiver: oneshot::Receiver<Result<Vec<u8>, String>>,
}

impl PendingTask {
    pub async fn wait(self) -> Result<Vec<u8>, String> {
        match tokio::time::timeout(TASK_WAIT, self.receiver).await {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => Err("runner result channel closed".to_string()),
            Err(_) => Err("runner task timed out".to_string()),
        }
    }
}

struct State {
    persisted: Persisted,
    tasks: HashMap<Uuid, TaskRecord>,
}

/// Central registry and in-process task broker. Persistent state is small:
/// executor identity, priority, trust, and hashed bearer tokens.
pub struct ExecutorHub {
    data_path: PathBuf,
    state: Mutex<State>,
    notify: Notify,
}

impl ExecutorHub {
    pub fn new(data_path: impl Into<PathBuf>) -> Arc<Self> {
        let data_path = data_path.into();
        let mut persisted = std::fs::read_to_string(data_path.join(CONFIG_FILE))
            .ok()
            .and_then(|raw| serde_json::from_str::<Persisted>(&raw).ok())
            .unwrap_or_default();
        // Records used to be keyed by fingerprint alone. Key them by
        // fingerprint + capability so one instance can register grade and AI
        // under the same fingerprint.
        let migrated: HashMap<String, ExecutorRecord> = persisted
            .executors
            .drain()
            .map(|(key, record)| (Self::exec_key(&record.fingerprint, record.kind), record))
            .collect();
        persisted.executors = migrated;
        Arc::new(Self {
            data_path,
            state: Mutex::new(State {
                persisted,
                tasks: HashMap::new(),
            }),
            notify: Notify::new(),
        })
    }

    fn path(&self) -> PathBuf {
        self.data_path.join(CONFIG_FILE)
    }

    fn save(&self, state: &State) {
        let Ok(bytes) = serde_json::to_vec_pretty(&state.persisted) else {
            return;
        };
        let _ = crate::backend::common::write_file_atomic(&self.path(), &bytes);
    }

    fn exec_key(fingerprint: &str, kind: RunnerKind) -> String {
        format!("{fingerprint}:{}", kind.as_str())
    }

    fn now_unix() -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_secs())
            .unwrap_or(0)
    }

    fn online(record: &ExecutorRecord) -> bool {
        record.trusted
            && Self::now_unix().saturating_sub(record.last_seen) <= ONLINE_WINDOW.as_secs()
    }

    fn token_hash(token: &str) -> String {
        let digest = Sha256::digest(token.as_bytes());
        base64::engine::general_purpose::STANDARD_NO_PAD.encode(digest)
    }

    fn valid_fingerprint(value: &str) -> bool {
        (32..=128).contains(&value.len())
            && value
                .chars()
                .all(|ch| ch.is_ascii_alphanumeric() || ch == '-' || ch == '_')
    }

    fn new_token() -> String {
        let mut bytes = [0u8; 32];
        rand::rng().fill(&mut bytes);
        base64::engine::general_purpose::STANDARD_NO_PAD.encode(bytes)
    }

    fn new_code() -> String {
        format!("{:04}", rand::rng().random_range(0..10_000))
    }

    pub async fn pair(&self, request: PairRequest, ip: &str) -> Result<PairStatus, String> {
        if request.protocol != super::protocol::PROTOCOL_VERSION {
            return Err("unsupported executor protocol".to_string());
        }
        if !Self::valid_fingerprint(&request.fingerprint) {
            return Err("invalid runner fingerprint".to_string());
        }
        if request.name.trim().is_empty() || request.name.len() > 80 {
            return Err("invalid runner name".to_string());
        }
        if request.code.len() != 4 || !request.code.chars().all(|ch| ch.is_ascii_digit()) {
            return Err("invalid pairing code".to_string());
        }
        let mut state = self.state.lock().await;
        // Unclaimed pairing requests expire so a public pairing endpoint
        // cannot permanently fill the small pending table.
        let now = Self::now_unix();
        state
            .persisted
            .executors
            .retain(|_, runner| runner.trusted || now.saturating_sub(runner.created_at) < 3600);
        let key = Self::exec_key(&request.fingerprint, request.kind);
        if !state.persisted.executors.contains_key(&key)
            && state
                .persisted
                .executors
                .values()
                .filter(|runner| !runner.trusted)
                .count()
                >= 64
        {
            return Err("too many pending executor requests".to_string());
        }
        let record = state
            .persisted
            .executors
            .entry(key)
            .or_insert_with(|| ExecutorRecord {
                fingerprint: request.fingerprint.clone(),
                name: request.name.clone(),
                kind: request.kind,
                capabilities: Vec::new(),
                model_revision: None,
                priority: 0,
                trusted: false,
                code: request.code.clone(),
                created_at: Self::now_unix(),
                token_hash: None,
                pending_token: None,
                last_seen: 0,
                ip: String::new(),
            });
        if !ip.is_empty() {
            record.ip = ip.to_string();
        }
        if !record.trusted {
            record.name = request.name;
            record.kind = request.kind;
            record.capabilities = request.capabilities;
            record.model_revision = request.model_revision;
            record.code = request.code;
        }
        let status = PairStatus {
            status: if record.trusted { "trusted" } else { "pending" }.to_string(),
            fingerprint: record.fingerprint.clone(),
            code: record.code.clone(),
            token: None,
        };
        self.save(&state);
        self.notify.notify_waiters();
        Ok(status)
    }

    pub async fn pair_status(
        &self,
        fingerprint: &str,
        kind: RunnerKind,
        code: &str,
    ) -> Result<PairStatus, String> {
        let mut state = self.state.lock().await;
        let key = Self::exec_key(fingerprint, kind);
        let Some(record) = state.persisted.executors.get_mut(&key) else {
            return Err("runner not found".to_string());
        };
        if record.code != code {
            return Err("invalid pairing code".to_string());
        }
        let mut status = PairStatus {
            status: if record.trusted { "trusted" } else { "pending" }.to_string(),
            fingerprint: record.fingerprint.clone(),
            code: record.code.clone(),
            token: None,
        };
        if record.trusted {
            status.token = record.pending_token.take();
            if status.token.is_some() {
                record.code.clear();
            }
        }
        self.save(&state);
        Ok(status)
    }

    fn authorized_key(state: &Persisted, fingerprint: &str, token: &str) -> Result<String, String> {
        let hash = Self::token_hash(token);
        let record = state
            .executors
            .iter()
            .find(|(_, runner)| {
                runner.fingerprint == fingerprint
                    && runner.trusted
                    && runner.token_hash.as_deref() == Some(hash.as_str())
            })
            .map(|(key, _)| key.clone());
        record.ok_or_else(|| "runner token rejected".to_string())
    }

    async fn authenticate(&self, fingerprint: &str, token: &str) -> Result<RunnerKind, String> {
        let state = self.state.lock().await;
        let key = Self::authorized_key(&state.persisted, fingerprint, token)?;
        let record = state
            .persisted
            .executors
            .get(&key)
            .ok_or_else(|| "runner not found".to_string())?;
        Ok(record.kind)
    }

    pub async fn authorize(&self, fingerprint: &str, token: &str) -> Result<RunnerKind, String> {
        Ok(self.authorize_key(fingerprint, token).await?.1)
    }

    async fn authorize_key(
        &self,
        fingerprint: &str,
        token: &str,
    ) -> Result<(String, RunnerKind), String> {
        let mut state = self.state.lock().await;
        let key = Self::authorized_key(&state.persisted, fingerprint, token)?;
        let record = state
            .persisted
            .executors
            .get_mut(&key)
            .ok_or_else(|| "runner not found".to_string())?;
        record.last_seen = Self::now_unix();
        let kind = record.kind;
        self.save(&state);
        Ok((key, kind))
    }

    pub async fn poll(
        &self,
        fingerprint: &str,
        token: &str,
        request: &PollRequest,
        timeout: Duration,
    ) -> Result<Option<TaskAssignment>, String> {
        self.authorize(fingerprint, token).await?;
        let key = Self::exec_key(fingerprint, request.kind);
        let deadline = Instant::now() + timeout;
        loop {
            {
                let mut state = self.state.lock().await;
                let (kind, priority) = {
                    let Some(record) = state.persisted.executors.get_mut(&key) else {
                        return Err("runner not found".to_string());
                    };
                    if !record.trusted {
                        return Err("runner is not trusted".to_string());
                    }
                    if record.kind != request.kind {
                        return Err("runner kind does not match its registration".to_string());
                    }
                    record.last_seen = Self::now_unix();
                    record.capabilities = request.capabilities.clone();
                    record.model_revision = request.model_revision.clone();
                    (request.kind, record.priority)
                };

                // Expire leases from runners that stopped heartbeating. A
                // runner that disappeared before its lease ends should not hold
                // work while a lower-priority runner is available.
                let now = Instant::now();
                let online: HashSet<String> = state
                    .persisted
                    .executors
                    .iter()
                    .filter(|(_, runner)| Self::online(runner))
                    .map(|(key, _)| key.clone())
                    .collect();
                for task in state.tasks.values_mut() {
                    let assigned_offline = task
                        .assigned
                        .as_deref()
                        .is_some_and(|key| !online.contains(key));
                    if assigned_offline || task.lease_until.is_some_and(|lease| lease <= now) {
                        task.assigned = None;
                        task.lease_until = None;
                    }
                }

                // Only the highest-priority online runner of this kind may take
                // work; lower runners are selected when higher ones go offline.
                let best_priority = state
                    .persisted
                    .executors
                    .values()
                    .filter(|runner| runner.kind == kind && Self::online(runner))
                    .map(|runner| runner.priority)
                    .max()
                    .unwrap_or(i32::MIN);
                if priority >= best_priority {
                    if let Some(task) = state.tasks.values_mut().find(|task| {
                        task.runner_kind == kind && task.assigned.is_none() && !task.cancelled
                    }) {
                        task.assigned = Some(key.clone());
                        task.lease_until = Some(now + TASK_LEASE);
                        let assignment = TaskAssignment {
                            id: task.id.to_string(),
                            task_type: task.task_type.clone(),
                            payload: task.payload.clone(),
                            input_path: if task.input_size > 0 {
                                format!("/api/executors/tasks/{}/input", task.id)
                            } else {
                                String::new()
                            },
                            input_name: task.input_name.clone(),
                            input_size: task.input_size,
                            result_path: format!("/api/executors/tasks/{}/result", task.id),
                        };
                        self.save(&state);
                        return Ok(Some(assignment));
                    }
                }
                self.save(&state);
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Ok(None);
            }
            let _ = tokio::time::timeout(remaining, self.notify.notified()).await;
        }
    }

    pub async fn task_input(
        &self,
        fingerprint: &str,
        token: &str,
        id: Uuid,
    ) -> Result<PathBuf, String> {
        let (key, _) = self.authorize_key(fingerprint, token).await?;
        let state = self.state.lock().await;
        let Some(task) = state.tasks.get(&id) else {
            return Err("task not found".to_string());
        };
        if task.assigned.as_deref() != Some(key.as_str()) {
            return Err("task is not assigned to this runner".to_string());
        }
        task.input_path
            .clone()
            .ok_or_else(|| "task has no input".to_string())
    }

    pub async fn heartbeat(&self, fingerprint: &str, token: &str, id: Uuid) -> Result<(), String> {
        let (key, _) = self.authorize_key(fingerprint, token).await?;
        let mut state = self.state.lock().await;
        let Some(task) = state.tasks.get_mut(&id) else {
            return Err("task not found".to_string());
        };
        if task.assigned.as_deref() != Some(key.as_str()) {
            return Err("task is not assigned to this runner".to_string());
        }
        task.lease_until = Some(Instant::now() + TASK_LEASE);
        Ok(())
    }

    pub async fn complete(
        &self,
        fingerprint: &str,
        token: &str,
        id: Uuid,
        result: Vec<u8>,
    ) -> Result<(), String> {
        let (key, _) = self.authorize_key(fingerprint, token).await?;
        let mut state = self.state.lock().await;
        let Some(mut task) = state.tasks.remove(&id) else {
            return Err("task not found".to_string());
        };
        if task.assigned.as_deref() != Some(key.as_str()) {
            state.tasks.insert(id, task);
            return Err("task is not assigned to this runner".to_string());
        }
        if let Some(sender) = task.result.take() {
            let _ = sender.send(Ok(result));
        }
        self.save(&state);
        self.notify.notify_waiters();
        Ok(())
    }

    pub async fn fail(
        &self,
        fingerprint: &str,
        token: &str,
        id: Uuid,
        message: String,
    ) -> Result<(), String> {
        let (key, _) = self.authorize_key(fingerprint, token).await?;
        let mut state = self.state.lock().await;
        let Some(mut task) = state.tasks.remove(&id) else {
            return Err("task not found".to_string());
        };
        if task.assigned.as_deref() != Some(key.as_str()) {
            state.tasks.insert(id, task);
            return Err("task is not assigned to this runner".to_string());
        }
        if let Some(sender) = task.result.take() {
            let _ = sender.send(Err(message));
        }
        self.notify.notify_waiters();
        Ok(())
    }

    /// Public internal entry point used by grade/AI code. `input` must already
    /// be a confined file; runners fetch it through an authenticated stream.
    pub async fn submit(
        &self,
        runner_kind: RunnerKind,
        task_type: String,
        payload: Value,
        input_path: PathBuf,
    ) -> Result<Vec<u8>, String> {
        self.submit_with_input(runner_kind, task_type, payload, Some(input_path))
            .await
    }

    /// `None` is for follow-up tasks whose source a runner already cached
    /// during an earlier task in the same manual grade session.
    pub async fn submit_with_input(
        &self,
        runner_kind: RunnerKind,
        task_type: String,
        payload: Value,
        input_path: Option<PathBuf>,
    ) -> Result<Vec<u8>, String> {
        self.start_task(runner_kind, task_type, payload, input_path)
            .await?
            .wait()
            .await
    }

    /// Start a cancellable task. The caller keeps `id` so a newer manual grade
    /// edit can stop the runner render that is no longer visible.
    pub async fn start_task(
        &self,
        runner_kind: RunnerKind,
        task_type: String,
        payload: Value,
        input_path: Option<PathBuf>,
    ) -> Result<PendingTask, String> {
        self.start_task_with_resources(runner_kind, task_type, payload, input_path, None)
            .await
    }

    pub async fn start_task_with_resources(
        &self,
        runner_kind: RunnerKind,
        task_type: String,
        payload: Value,
        input_path: Option<PathBuf>,
        resources: Option<TaskResources>,
    ) -> Result<PendingTask, String> {
        let (input_size, input_name) = match &input_path {
            Some(path) => (
                tokio::fs::metadata(path)
                    .await
                    .map_err(|error| format!("stat executor input: {error}"))?
                    .len(),
                path.file_name()
                    .and_then(|name| name.to_str())
                    .unwrap_or("input")
                    .to_string(),
            ),
            None => (0, String::new()),
        };
        let id = Uuid::new_v4();
        let (sender, receiver) = oneshot::channel();
        {
            let mut state = self.state.lock().await;
            state.tasks.insert(
                id,
                TaskRecord {
                    id,
                    task_type,
                    runner_kind,
                    payload,
                    input_path,
                    input_name,
                    input_size,
                    resources,
                    assigned: None,
                    lease_until: None,
                    cancelled: false,
                    result: Some(sender),
                },
            );
            self.notify.notify_waiters();
        }
        Ok(PendingTask { id, receiver })
    }

    pub async fn cancel(&self, id: Uuid) {
        let mut state = self.state.lock().await;
        let remove = if let Some(task) = state.tasks.get_mut(&id) {
            task.cancelled = true;
            if let Some(sender) = task.result.take() {
                let _ = sender.send(Err("task cancelled".to_string()));
            }
            task.assigned.is_none()
        } else {
            false
        };
        if remove {
            state.tasks.remove(&id);
        }
        self.notify.notify_waiters();
    }

    pub async fn is_cancelled(
        &self,
        fingerprint: &str,
        token: &str,
        id: Uuid,
    ) -> Result<bool, String> {
        let or_key = Self::exec_key(fingerprint, self.authenticate(fingerprint, token).await?);
        let state = self.state.lock().await;
        let Some(task) = state.tasks.get(&id) else {
            return Ok(true);
        };
        if task.assigned.as_deref() != Some(or_key.as_str()) {
            return Ok(true);
        }
        Ok(task.cancelled)
    }

    pub async fn submit_with_resources(
        &self,
        runner_kind: RunnerKind,
        task_type: String,
        payload: Value,
        input_path: Option<PathBuf>,
        resources: Option<TaskResources>,
    ) -> Result<Vec<u8>, String> {
        self.start_task_with_resources(runner_kind, task_type, payload, input_path, resources)
            .await?
            .wait()
            .await
    }

    pub async fn task_lut(
        &self,
        fingerprint: &str,
        token: &str,
        id: Uuid,
        lut: &str,
    ) -> Result<PathBuf, String> {
        let or_key = Self::exec_key(fingerprint, self.authenticate(fingerprint, token).await?);
        let state = self.state.lock().await;
        let Some(task) = state.tasks.get(&id) else {
            return Err("task not found".to_string());
        };
        if task.assigned.as_deref() != Some(or_key.as_str()) {
            return Err("task is not assigned to this runner".to_string());
        }
        let Some(resources) = task.resources.as_ref() else {
            return Err("task has no resources".to_string());
        };
        if !resources.luts.contains(lut) {
            return Err("LUT is not part of this task".to_string());
        }
        Ok(resources.root.clone())
    }

    pub async fn has_online(&self, kind: RunnerKind) -> bool {
        let state = self.state.lock().await;
        state
            .persisted
            .executors
            .values()
            .any(|runner| runner.kind == kind && Self::online(runner))
    }

    pub async fn local_priority(&self, kind: RunnerKind) -> i32 {
        let state = self.state.lock().await;
        match kind {
            RunnerKind::Grade => state.persisted.local_grade_priority,
            RunnerKind::Ai => state.persisted.local_ai_priority,
        }
    }

    pub async fn best_remote_priority(&self, kind: RunnerKind) -> Option<i32> {
        let state = self.state.lock().await;
        state
            .persisted
            .executors
            .values()
            .filter(|runner| runner.kind == kind && Self::online(runner))
            .map(|runner| runner.priority)
            .max()
    }

    pub async fn best_model_revision(&self, kind: RunnerKind) -> Option<String> {
        let state = self.state.lock().await;
        state
            .persisted
            .executors
            .values()
            .filter(|runner| runner.kind == kind && runner.trusted && Self::online(runner))
            .max_by_key(|runner| runner.priority)
            .and_then(|runner| runner.model_revision.clone())
    }

    pub async fn should_offload(&self, kind: RunnerKind) -> bool {
        let local = self.local_priority(kind).await;
        self.best_remote_priority(kind)
            .await
            .is_some_and(|remote| remote > local)
    }

    pub async fn list(&self) -> Vec<ExecutorView> {
        let state = self.state.lock().await;
        let mut rows: Vec<_> = state
            .persisted
            .executors
            .values()
            .map(|runner| ExecutorView {
                fingerprint: runner.fingerprint.clone(),
                name: runner.name.clone(),
                kind: runner.kind,
                capabilities: runner.capabilities.clone(),
                model_revision: runner.model_revision.clone(),
                priority: runner.priority,
                trusted: runner.trusted,
                online: Self::online(runner),
                code: runner.code.clone(),
                last_seen: runner.last_seen,
                created_at: runner.created_at,
                ip: runner.ip.clone(),
            })
            .collect();
        rows.sort_by(|left, right| {
            right
                .priority
                .cmp(&left.priority)
                .then_with(|| left.name.cmp(&right.name))
        });
        rows
    }

    /// Trust every capability registered under one instance fingerprint.
    pub async fn trust(&self, fingerprint: &str) -> Result<(), String> {
        let mut state = self.state.lock().await;
        let mut found = false;
        for record in state
            .persisted
            .executors
            .values_mut()
            .filter(|record| record.fingerprint == fingerprint)
        {
            found = true;
            if !record.trusted {
                let token = Self::new_token();
                record.trusted = true;
                record.token_hash = Some(Self::token_hash(&token));
                record.pending_token = Some(token);
            }
        }
        if !found {
            return Err("runner not found".to_string());
        }
        self.save(&state);
        self.notify.notify_waiters();
        Ok(())
    }

    pub async fn rename(&self, fingerprint: &str, name: &str) -> Result<(), String> {
        let name = name.trim();
        if name.is_empty() || name.len() > 80 {
            return Err("invalid runner name".to_string());
        }
        let mut state = self.state.lock().await;
        let mut found = false;
        for record in state
            .persisted
            .executors
            .values_mut()
            .filter(|record| record.fingerprint == fingerprint)
        {
            found = true;
            record.name = name.to_string();
        }
        if !found {
            return Err("runner not found".to_string());
        }
        self.save(&state);
        Ok(())
    }

    pub async fn remove(&self, fingerprint: &str) -> Result<(), String> {
        let mut state = self.state.lock().await;
        let keys: Vec<String> = state
            .persisted
            .executors
            .iter()
            .filter(|(_, record)| record.fingerprint == fingerprint)
            .map(|(key, _)| key.clone())
            .collect();
        for key in &keys {
            state.persisted.executors.remove(key);
        }
        for task in state.tasks.values_mut() {
            if task
                .assigned
                .as_deref()
                .is_some_and(|assigned| keys.iter().any(|key| key == assigned))
            {
                task.assigned = None;
                task.lease_until = None;
            }
        }
        self.save(&state);
        self.notify.notify_waiters();
        Ok(())
    }

    pub async fn update_priorities(&self, update: PriorityUpdate) -> Result<(), String> {
        let mut state = self.state.lock().await;
        state.persisted.local_grade_priority = update.local_grade.clamp(-1000, 1000);
        state.persisted.local_ai_priority = update.local_ai.clamp(-1000, 1000);
        for entry in update.runners {
            let keys: Vec<String> = match entry.kind {
                Some(kind) => vec![Self::exec_key(&entry.fingerprint, kind)],
                None => state
                    .persisted
                    .executors
                    .iter()
                    .filter(|(_, record)| record.fingerprint == entry.fingerprint)
                    .map(|(key, _)| key.clone())
                    .collect(),
            };
            for key in keys {
                if let Some(record) = state.persisted.executors.get_mut(&key) {
                    record.priority = entry.priority.clamp(-1000, 1000);
                }
            }
        }
        self.save(&state);
        self.notify.notify_waiters();
        Ok(())
    }
}

impl ExecutorHub {
    /// Directory for temporary inputs/results created by the host before a
    /// runner fetches them. Kept under the private data root.
    pub fn scratch_dir(&self) -> PathBuf {
        self.data_path.join("cache").join("executor")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::executor::protocol::{PairRequest, PriorityEntry, PriorityUpdate};

    fn temp_dir() -> PathBuf {
        std::env::temp_dir().join(format!("lumeno-executor-{}", Uuid::new_v4()))
    }

    #[tokio::test]
    async fn pairing_trust_and_priority_round_trip() {
        let dir = temp_dir();
        std::fs::create_dir_all(&dir).unwrap();
        let hub = ExecutorHub::new(&dir);
        let fingerprint = "a".repeat(64);
        let pair = PairRequest {
            protocol: super::super::protocol::PROTOCOL_VERSION,
            fingerprint: fingerprint.clone(),
            code: "1234".to_string(),
            name: "grade-box".to_string(),
            kind: RunnerKind::Grade,
            capabilities: vec!["grade.render".to_string()],
            model_revision: None,
        };
        let pending = hub.pair(pair, "").await.unwrap();
        assert_eq!(pending.status, "pending");
        assert!(hub.authorize(&fingerprint, "bad").await.is_err());
        hub.trust(&fingerprint).await.unwrap();
        let trusted = hub
            .pair_status(&fingerprint, RunnerKind::Grade, "1234")
            .await
            .unwrap();
        let token = trusted.token.expect("trusted runner receives one token");
        assert_eq!(
            hub.authorize(&fingerprint, &token).await.unwrap(),
            RunnerKind::Grade
        );
        hub.update_priorities(PriorityUpdate {
            runners: vec![PriorityEntry {
                fingerprint: fingerprint.clone(),
                kind: None,
                priority: 200,
            }],
            local_grade: 100,
            local_ai: 50,
        })
        .await
        .unwrap();
        assert_eq!(hub.local_priority(RunnerKind::Grade).await, 100);
        assert_eq!(hub.local_priority(RunnerKind::Ai).await, 50);
        assert!(hub.should_offload(RunnerKind::Grade).await);
        assert!(!hub.should_offload(RunnerKind::Ai).await);
        let _ = std::fs::remove_dir_all(&dir);
    }
    #[tokio::test]
    async fn one_instance_pairs_both_capabilities_under_one_fingerprint() {
        let dir = temp_dir();
        std::fs::create_dir_all(&dir).unwrap();
        let hub = ExecutorHub::new(&dir);
        let fingerprint = "d".repeat(64);
        for (kind, code) in [(RunnerKind::Grade, "1111"), (RunnerKind::Ai, "2222")] {
            hub.pair(
                PairRequest {
                    protocol: super::super::protocol::PROTOCOL_VERSION,
                    fingerprint: fingerprint.clone(),
                    code: code.to_string(),
                    name: "shared".to_string(),
                    kind,
                    capabilities: vec![format!("{}.task", kind.as_str())],
                    model_revision: None,
                },
                "203.0.113.9",
            )
            .await
            .unwrap();
        }
        hub.trust(&fingerprint).await.unwrap();
        let grade_token = hub
            .pair_status(&fingerprint, RunnerKind::Grade, "1111")
            .await
            .unwrap()
            .token
            .expect("grade token");
        let ai_token = hub
            .pair_status(&fingerprint, RunnerKind::Ai, "2222")
            .await
            .unwrap()
            .token
            .expect("ai token");
        assert_ne!(grade_token, ai_token);
        assert_eq!(
            hub.authorize(&fingerprint, &grade_token).await.unwrap(),
            RunnerKind::Grade
        );
        assert_eq!(
            hub.authorize(&fingerprint, &ai_token).await.unwrap(),
            RunnerKind::Ai
        );
        let rows = hub.list().await;
        assert_eq!(rows.len(), 2);
        assert!(rows.iter().all(|row| row.fingerprint == fingerprint));
        assert!(rows.iter().all(|row| row.name == "shared"));
        assert!(rows.iter().all(|row| row.ip == "203.0.113.9"));
        assert!(rows.iter().all(|row| row.created_at > 0));
        hub.rename(&fingerprint, "renamed").await.unwrap();
        assert!(hub.list().await.iter().all(|row| row.name == "renamed"));
        hub.remove(&fingerprint).await.unwrap();
        assert!(hub.list().await.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn submit_poll_and_complete_round_trip() {
        let dir = temp_dir();
        std::fs::create_dir_all(&dir).unwrap();
        let hub = ExecutorHub::new(&dir);
        let fingerprint = "b".repeat(64);
        hub.pair(
            PairRequest {
                protocol: super::super::protocol::PROTOCOL_VERSION,
                fingerprint: fingerprint.clone(),
                code: "4321".to_string(),
                name: "ai-box".to_string(),
                kind: RunnerKind::Ai,
                capabilities: vec!["ai.embed_texts".to_string()],
                model_revision: None,
            },
            "",
        )
        .await
        .unwrap();
        hub.trust(&fingerprint).await.unwrap();
        let token = hub
            .pair_status(&fingerprint, RunnerKind::Ai, "4321")
            .await
            .unwrap()
            .token
            .unwrap();
        let input = dir.join("input.txt");
        std::fs::write(&input, b"input").unwrap();
        let submit = {
            let hub = Arc::clone(&hub);
            tokio::spawn(async move {
                hub.submit(
                    RunnerKind::Ai,
                    "ai.embed_texts".to_string(),
                    serde_json::json!({ "texts": ["hello"] }),
                    input,
                )
                .await
            })
        };
        let assignment = loop {
            if let Some(assignment) = hub
                .poll(
                    &fingerprint,
                    &token,
                    &PollRequest {
                        fingerprint: fingerprint.clone(),
                        kind: RunnerKind::Ai,
                        capabilities: vec!["ai.embed_texts".to_string()],
                        model_revision: None,
                    },
                    Duration::from_secs(1),
                )
                .await
                .unwrap()
            {
                break assignment;
            }
        };
        assert_eq!(assignment.task_type, "ai.embed_texts");
        hub.complete(
            &fingerprint,
            &token,
            Uuid::parse_str(&assignment.id).unwrap(),
            b"result".to_vec(),
        )
        .await
        .unwrap();
        assert_eq!(submit.await.unwrap().unwrap(), b"result");
        let _ = std::fs::remove_dir_all(&dir);
    }
    #[tokio::test]
    async fn cancel_stops_waiting_and_reports_to_runner() {
        let dir = temp_dir();
        std::fs::create_dir_all(&dir).unwrap();
        let hub = ExecutorHub::new(&dir);
        let fingerprint = "c".repeat(64);
        hub.pair(
            PairRequest {
                protocol: super::super::protocol::PROTOCOL_VERSION,
                fingerprint: fingerprint.clone(),
                code: "5678".to_string(),
                name: "cancel-box".to_string(),
                kind: RunnerKind::Grade,
                capabilities: vec!["grade.preview".to_string()],
                model_revision: None,
            },
            "",
        )
        .await
        .unwrap();
        hub.trust(&fingerprint).await.unwrap();
        let token = hub
            .pair_status(&fingerprint, RunnerKind::Grade, "5678")
            .await
            .unwrap()
            .token
            .unwrap();
        let pending = hub
            .start_task(
                RunnerKind::Grade,
                "grade.preview".to_string(),
                serde_json::json!({ "session": "s" }),
                None,
            )
            .await
            .unwrap();
        let assignment = hub
            .poll(
                &fingerprint,
                &token,
                &PollRequest {
                    fingerprint: fingerprint.clone(),
                    kind: RunnerKind::Grade,
                    capabilities: vec!["grade.preview".to_string()],
                    model_revision: None,
                },
                Duration::from_secs(1),
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(assignment.task_type, "grade.preview");
        hub.cancel(pending.id).await;
        assert!(
            hub.is_cancelled(&fingerprint, &token, pending.id)
                .await
                .unwrap()
        );
        assert_eq!(pending.wait().await.unwrap_err(), "task cancelled");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
