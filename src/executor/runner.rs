use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use rand::Rng;
use serde::Serialize;
use serde_json::Value;

use super::protocol::{
    PROTOCOL_VERSION, PairRequest, PairStatus, PollRequest, ProgressRequest, RunnerKind,
    TaskAssignment,
};
use crate::cancel::CancelFlag;

const POLL_TIMEOUT: Duration = Duration::from_secs(40);

fn log(message: impl AsRef<str>) {
    eprintln!(
        "[{}] {}",
        chrono::Local::now().format("%Y-%m-%d %H:%M:%S"),
        message.as_ref()
    );
}

pub struct RunnerConfig {
    pub server: String,
    pub state_dir: PathBuf,
    /// Shared by every capability of one instance: the fingerprint lives here so
    /// grade and AI register under the same identity.
    pub identity_dir: PathBuf,
    pub name: String,
    pub kind: RunnerKind,
    pub batch: usize,
    pub models_dir: Option<PathBuf>,
}

#[derive(Clone)]
pub struct RunnerOptions {
    pub server: String,
    pub state_dir: PathBuf,
    pub name: String,
    pub batch: usize,
    pub models_dir: Option<PathBuf>,
    pub features: Vec<RunnerKind>,
}

impl RunnerOptions {
    pub fn config_for(&self, kind: RunnerKind) -> RunnerConfig {
        RunnerConfig {
            server: self.server.clone(),
            state_dir: self.state_dir.join(kind.as_str()),
            identity_dir: self.state_dir.clone(),
            name: self.name.clone(),
            kind,
            batch: self.batch,
            models_dir: self.models_dir.clone(),
        }
    }
}

pub struct TaskContext<'a> {
    pub server: &'a str,
    pub fingerprint: &'a str,
    pub token: &'a str,
}

#[async_trait]
pub trait TaskExecutor: Send + Sync {
    fn capabilities(&self) -> Vec<String>;
    fn models_root(&self) -> Option<&Path>;
    fn model_revision(&self) -> Option<String> {
        None
    }
    async fn execute(
        &self,
        task: &TaskAssignment,
        input: &Path,
        cancel: &CancelFlag,
        context: &TaskContext<'_>,
    ) -> Result<Vec<u8>, String>;

    /// Called once after pairing/trust and after every re-pair. AI runners use
    /// it to fetch their model bundle from the host before advertising
    /// capabilities.
    async fn after_pair(
        &self,
        _http: &reqwest::Client,
        _server: &str,
        _fingerprint: &str,
        _token: &str,
    ) -> Result<(), String> {
        Ok(())
    }
}

struct Pairing {
    fingerprint: String,
    code: String,
    token: Option<String>,
}

fn random_hex(bytes: usize) -> String {
    let mut data = vec![0u8; bytes];
    rand::rng().fill(&mut data[..]);
    data.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn load_or_create(path: &Path, prefix: &str, length: usize) -> std::io::Result<String> {
    if let Ok(value) = std::fs::read_to_string(path) {
        let value = value.trim().to_string();
        if !value.is_empty() {
            return Ok(value);
        }
    }
    let value = random_hex(length);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(path, format!("{value}\n"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    }
    let _ = prefix;
    Ok(value)
}

fn client(state_dir: &Path) -> Result<reqwest::Client, String> {
    std::fs::create_dir_all(state_dir)
        .map_err(|error| format!("create runner state dir: {error}"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(state_dir, std::fs::Permissions::from_mode(0o700));
    }
    reqwest::Client::builder()
        .timeout(Duration::from_secs(900))
        .build()
        .map_err(|error| format!("create runner HTTP client: {error}"))
}

async fn pair(
    http: &reqwest::Client,
    config: &RunnerConfig,
    executor: &dyn TaskExecutor,
    state_dir: &Path,
) -> Result<Pairing, String> {
    let fingerprint = load_or_create(&config.identity_dir.join("fingerprint"), "fingerprint", 32)
        .map_err(|error| format!("read runner fingerprint: {error}"))?;
    let token_path = state_dir.join("token");
    let saved_token = std::fs::read_to_string(&token_path)
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty());
    if let Some(token) = saved_token {
        // Verify once by sending a short poll; an invalid token falls through to
        // the pairing flow instead of silently idling forever.
        let request = PollRequest {
            fingerprint: fingerprint.clone(),
            kind: config.kind,
            capabilities: executor.capabilities(),
            model_revision: executor.model_revision(),
        };
        if let Ok(response) = http
            .post(format!("{}/api/executors/hello", config.server))
            .bearer_auth(&token)
            .json(&request)
            .timeout(Duration::from_secs(5))
            .send()
            .await
            && response.status().is_success()
        {
            log("using saved runner token");
            return Ok(Pairing {
                fingerprint,
                code: String::new(),
                token: Some(token),
            });
        }
        let _ = std::fs::remove_file(&token_path);
    }

    let code = format!("{:04}", rand::rng().random_range(0..10_000));
    let request = PairRequest {
        protocol: PROTOCOL_VERSION,
        fingerprint: fingerprint.clone(),
        code: code.clone(),
        name: config.name.clone(),
        kind: config.kind,
        capabilities: executor.capabilities(),
        model_revision: executor.model_revision(),
    };
    let response = http
        .post(format!("{}/api/executors/pair", config.server))
        .json(&request)
        .send()
        .await
        .map_err(|error| format!("register runner: {error}"))?;
    if !response.status().is_success() {
        return Err(format!(
            "register runner failed: HTTP {}",
            response.status()
        ));
    }
    let initial: PairStatus = response
        .json()
        .await
        .map_err(|error| format!("register runner response: {error}"))?;
    if initial.status == "trusted" {
        return Err(
            "this runner fingerprint is already trusted but its local token is missing;              remove it in Settings -> Executors and trust it again"
                .to_string(),
        );
    }
    println!("Runner: {}", config.name);
    println!("Kind: {}", config.kind.as_str());
    println!("Fingerprint: {fingerprint}");
    println!("Pairing code: {code}");
    println!("Waiting for an administrator to trust this runner...");
    loop {
        let response = http
            .get(format!(
                "{}/api/executors/pair/{}?code={}&kind={}",
                config.server,
                fingerprint,
                code,
                config.kind.as_str()
            ))
            .send()
            .await
            .map_err(|error| format!("pairing poll failed: {error}"))?;
        if response.status().is_success() {
            let status: PairStatus = response
                .json()
                .await
                .map_err(|error| format!("pairing response: {error}"))?;
            if status.status == "trusted"
                && let Some(token) = status.token
            {
                std::fs::write(&token_path, format!("{token}\n"))
                    .map_err(|error| format!("save runner token: {error}"))?;
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    let _ = std::fs::set_permissions(
                        &token_path,
                        std::fs::Permissions::from_mode(0o600),
                    );
                }
                return Ok(Pairing {
                    fingerprint,
                    code,
                    token: Some(token),
                });
            }
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
}

#[derive(Serialize)]
struct ResultQuery<'a> {
    fingerprint: &'a str,
}

async fn cancel_watch(
    http: reqwest::Client,
    server: String,
    fingerprint: String,
    token: String,
    task_id: String,
    cancel: std::sync::Arc<CancelFlag>,
    interval: Duration,
) {
    let url = format!(
        "{server}/api/executors/tasks/{task_id}/cancel?fingerprint={}",
        urlencoding(&fingerprint)
    );
    loop {
        tokio::time::sleep(interval).await;
        let Ok(response) = http.get(&url).bearer_auth(&token).send().await else {
            continue;
        };
        if !response.status().is_success() {
            continue;
        }
        let Ok(value) = response.json::<Value>().await else {
            continue;
        };
        if value.get("cancel").and_then(Value::as_bool) == Some(true) {
            log(format!("task {task_id} cancelled by host"));
            cancel.cancel();
            return;
        }
    }
}

async fn download_input(
    http: &reqwest::Client,
    server: &str,
    fingerprint: &str,
    token: &str,
    assignment: &TaskAssignment,
    path: &Path,
) -> Result<(), String> {
    let url = format!(
        "{}{}?fingerprint={}",
        server,
        assignment.input_path,
        urlencoding(fingerprint)
    );
    let mut response = http
        .get(url)
        .bearer_auth(token)
        .send()
        .await
        .map_err(|error| format!("download task input: {error}"))?;
    if !response.status().is_success() {
        return Err(format!("download task input: HTTP {}", response.status()));
    }
    let mut file = tokio::fs::File::create(path)
        .await
        .map_err(|error| format!("create task input: {error}"))?;
    use tokio::io::AsyncWriteExt;
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|error| format!("read task input: {error}"))?
    {
        file.write_all(&chunk)
            .await
            .map_err(|error| format!("write task input: {error}"))?;
    }
    file.flush()
        .await
        .map_err(|error| format!("flush task input: {error}"))?;
    Ok(())
}

async fn heartbeat_loop(
    http: reqwest::Client,
    server: String,
    fingerprint: String,
    token: String,
    task_id: String,
    done: Arc<std::sync::atomic::AtomicBool>,
) {
    while !done.load(std::sync::atomic::Ordering::Relaxed) {
        tokio::time::sleep(Duration::from_secs(10)).await;
        if done.load(std::sync::atomic::Ordering::Relaxed) {
            break;
        }
        let body = ProgressRequest {
            fingerprint: fingerprint.clone(),
            message: "running".to_string(),
            processed: 0,
            total: 0,
        };
        let _ = http
            .post(format!("{server}/api/executors/heartbeat/{task_id}"))
            .bearer_auth(&token)
            .json(&body)
            .send()
            .await;
    }
}

async fn prepare_executor(
    http: &reqwest::Client,
    config: &RunnerConfig,
    executor: &dyn TaskExecutor,
    pairing: &Pairing,
) -> Result<(), String> {
    let Some(token) = pairing.token.as_deref() else {
        return Ok(());
    };
    if let Err(error) = executor
        .after_pair(http, &config.server, &pairing.fingerprint, token)
        .await
    {
        log(format!("runner preparation failed: {error}"));
    }
    Ok(())
}

pub async fn run(config: RunnerConfig, executor: Arc<dyn TaskExecutor>) -> Result<(), String> {
    let http = client(&config.state_dir)?;
    let mut pairing = pair(&http, &config, executor.as_ref(), &config.state_dir).await?;
    prepare_executor(&http, &config, executor.as_ref(), &pairing).await?;
    let mut capabilities = executor.capabilities();
    let mut model_revision = executor.model_revision();
    loop {
        let token = pairing
            .token
            .clone()
            .ok_or_else(|| "runner is not paired".to_string())?;
        let request = PollRequest {
            fingerprint: pairing.fingerprint.clone(),
            kind: config.kind,
            capabilities: capabilities.clone(),
            model_revision: model_revision.clone(),
        };
        let response = match http
            .post(format!("{}/api/executors/poll", config.server))
            .bearer_auth(&token)
            .json(&request)
            .timeout(POLL_TIMEOUT)
            .send()
            .await
        {
            Ok(response) => response,
            Err(error) => {
                log(format!("poll failed: {error}"));
                tokio::time::sleep(Duration::from_secs(2)).await;
                continue;
            }
        };
        if response.status() == reqwest::StatusCode::UNAUTHORIZED {
            log("runner token rejected; re-pairing");
            let _ = std::fs::remove_file(config.state_dir.join("token"));
            pairing = pair(&http, &config, executor.as_ref(), &config.state_dir).await?;
            prepare_executor(&http, &config, executor.as_ref(), &pairing).await?;
            capabilities = executor.capabilities();
            model_revision = executor.model_revision();
            continue;
        }
        if response.status() == reqwest::StatusCode::NO_CONTENT {
            continue;
        }
        if !response.status().is_success() {
            log(format!("poll returned HTTP {}", response.status()));
            tokio::time::sleep(Duration::from_secs(2)).await;
            continue;
        }
        let assignment: TaskAssignment = response
            .json()
            .await
            .map_err(|error| format!("read task assignment: {error}"))?;
        log(format!(
            "task {} assigned type={} input={} ({} bytes)",
            assignment.id, assignment.task_type, assignment.input_name, assignment.input_size
        ));
        let safe_name: String = assignment
            .input_name
            .chars()
            .map(|ch| {
                if ch.is_ascii_alphanumeric() || matches!(ch, '.' | '-' | '_') {
                    ch
                } else {
                    '_'
                }
            })
            .collect();
        let input_path = config
            .state_dir
            .join(format!("job-{}-{safe_name}", assignment.id));
        let input_result = if assignment.input_size > 0 {
            download_input(
                &http,
                &config.server,
                &pairing.fingerprint,
                &token,
                &assignment,
                &input_path,
            )
            .await
        } else {
            Ok(())
        };
        if let Err(error) = input_result {
            log(format!("task {} input failed: {error}", assignment.id));
            let _ = http
                .post(format!(
                    "{}{}?fingerprint={}",
                    config.server,
                    assignment.result_path.replace("/result", "/fail"),
                    urlencoding(&pairing.fingerprint)
                ))
                .bearer_auth(&token)
                .json(&ProgressRequest {
                    fingerprint: pairing.fingerprint.clone(),
                    message: error,
                    processed: 0,
                    total: 0,
                })
                .send()
                .await;
            continue;
        }
        let done = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let heartbeat = tokio::spawn(heartbeat_loop(
            http.clone(),
            config.server.clone(),
            pairing.fingerprint.clone(),
            token.clone(),
            assignment.id.clone(),
            done.clone(),
        ));
        let started = std::time::Instant::now();
        log(format!("task {} started", assignment.id));
        let cancel = std::sync::Arc::new(CancelFlag::new());
        let interval = if assignment.task_type.starts_with("grade.") {
            Duration::from_millis(50)
        } else {
            Duration::from_millis(500)
        };
        let cancel_watcher = tokio::spawn(cancel_watch(
            http.clone(),
            config.server.clone(),
            pairing.fingerprint.clone(),
            token.clone(),
            assignment.id.clone(),
            cancel.clone(),
            interval,
        ));
        let context = TaskContext {
            server: &config.server,
            fingerprint: &pairing.fingerprint,
            token: &token,
        };
        let result = executor
            .execute(&assignment, &input_path, &cancel, &context)
            .await;
        cancel_watcher.abort();
        done.store(true, std::sync::atomic::Ordering::Relaxed);
        match &result {
            Ok(bytes) => log(format!(
                "task {} finished in {} ms ({} bytes)",
                assignment.id,
                started.elapsed().as_millis(),
                bytes.len()
            )),
            Err(error) => log(format!(
                "task {} failed in {} ms: {error}",
                assignment.id,
                started.elapsed().as_millis()
            )),
        }
        heartbeat.abort();
        let _ = tokio::fs::remove_file(&input_path).await;
        let endpoint = if result.is_ok() {
            format!(
                "{}{}?fingerprint={}",
                config.server,
                assignment.result_path,
                urlencoding(&pairing.fingerprint)
            )
        } else {
            format!(
                "{}{}?fingerprint={}",
                config.server,
                assignment.result_path.replace("/result", "/fail"),
                urlencoding(&pairing.fingerprint)
            )
        };
        let request = http.post(endpoint).bearer_auth(&token);
        match result {
            Ok(bytes) => match request.body(bytes).send().await {
                Ok(response) if response.status().is_success() => {
                    log(format!("task {} result delivered", assignment.id))
                }
                Ok(response) => log(format!(
                    "task {} result rejected: HTTP {}",
                    assignment.id,
                    response.status()
                )),
                Err(error) => log(format!(
                    "task {} result upload failed: {error}",
                    assignment.id
                )),
            },
            Err(message) => {
                let response = request
                    .json(&ProgressRequest {
                        fingerprint: pairing.fingerprint.clone(),
                        message,
                        processed: 0,
                        total: 0,
                    })
                    .send()
                    .await;
                match response {
                    Ok(response) if response.status().is_success() => {
                        log(format!("task {} failure reported", assignment.id))
                    }
                    Ok(response) => log(format!(
                        "task {} failure report rejected: HTTP {}",
                        assignment.id,
                        response.status()
                    )),
                    Err(error) => log(format!(
                        "task {} failure report failed: {error}",
                        assignment.id
                    )),
                }
            }
        }
    }
}

fn urlencoding(value: &str) -> String {
    value
        .bytes()
        .map(|byte| {
            if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
                (byte as char).to_string()
            } else {
                format!("%{byte:02X}")
            }
        })
        .collect()
}

pub fn json_value<T: serde::Serialize>(value: &T) -> Value {
    serde_json::to_value(value).unwrap_or(Value::Null)
}

/// Shared command-line parser for the merged runner binary.
fn parse_features(value: &str) -> Result<Vec<RunnerKind>, String> {
    let mut features = Vec::new();
    for part in value.split(',') {
        let part = part.trim().to_ascii_lowercase();
        match part.as_str() {
            "" => continue,
            "all" => {
                features = vec![RunnerKind::Grade, RunnerKind::Ai];
            }
            "grade" => {
                if !features.contains(&RunnerKind::Grade) {
                    features.push(RunnerKind::Grade);
                }
            }
            "ai" => {
                if !features.contains(&RunnerKind::Ai) {
                    features.push(RunnerKind::Ai);
                }
            }
            other => return Err(format!("unknown runner feature: {other}")),
        }
    }
    if features.is_empty() {
        return Err("--features requires at least one of: grade, ai, all".to_string());
    }
    Ok(features)
}

pub fn parse_runner_options() -> Result<RunnerOptions, String> {
    let mut args = std::env::args().skip(1);
    let mut server = "http://127.0.0.1:3000".to_string();
    let mut state_dir = std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".lumeno")
        .join("runner");
    let mut name = std::env::var("HOSTNAME")
        .ok()
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| "runner".to_string());
    let mut batch = 16usize;
    let mut models_dir = None;
    let mut features = vec![RunnerKind::Grade, RunnerKind::Ai];
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--server" => server = args.next().ok_or("--server requires a URL")?,
            "--state-dir" => {
                state_dir = PathBuf::from(args.next().ok_or("--state-dir requires a path")?)
            }
            "--name" => name = args.next().ok_or("--name requires a value")?,
            "--batch" => {
                batch = args
                    .next()
                    .ok_or("--batch requires a number")?
                    .parse()
                    .map_err(|_| "--batch must be a number")?
            }
            "--models" => {
                models_dir = Some(PathBuf::from(
                    args.next().ok_or("--models requires a path")?,
                ))
            }
            "--features" => {
                features = parse_features(&args.next().ok_or("--features requires a value")?)?
            }
            value if value.starts_with("--features=") => {
                features = parse_features(&value["--features=".len()..])?
            }
            "--help" | "-h" => {
                println!(
                    "Usage: lumeno-runner [--server URL] [--state-dir PATH] [--name NAME] [--batch N] [--models PATH] [--features grade,ai]"
                );
                println!();
                println!("  --features grade,ai  Enabled runner capabilities (default: grade,ai)");
                println!("                        Use 'grade' or 'ai' to run only one.");
                std::process::exit(0);
            }
            other => return Err(format!("unknown argument: {other}")),
        }
    }
    Ok(RunnerOptions {
        server: server.trim_end_matches('/').to_string(),
        state_dir,
        name,
        batch: batch.clamp(1, 64),
        models_dir,
        features,
    })
}
