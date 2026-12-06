//! Model distribution for trusted AI runners. The server is the only source;
//! files are streamed under the runner token and verified against the manifest
//! checksums before the provider is reloaded.

use std::path::{Path, PathBuf};

use serde_json::Value;
use sha2::{Digest, Sha256};

fn encode(value: &str) -> String {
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

async fn sha256(path: &Path) -> Result<String, String> {
    use tokio::io::AsyncReadExt;
    let mut file = tokio::fs::File::open(path)
        .await
        .map_err(|error| format!("read model file: {error}"))?;
    let mut hasher = Sha256::new();
    let mut buffer = vec![0u8; 64 * 1024];
    loop {
        let read = file
            .read(&mut buffer)
            .await
            .map_err(|error| format!("read model file: {error}"))?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect())
}

fn model_files(manifest: &Value) -> Result<Vec<(String, Option<String>)>, String> {
    let mut files = Vec::new();
    let path = |value: Option<&Value>| -> Result<Option<String>, String> {
        let Some(value) = value.and_then(Value::as_str) else {
            return Ok(None);
        };
        if value.is_empty()
            || value.contains('/')
            || value.contains('\\')
            || value.contains("..")
            || value == "manifest.json"
        {
            return Err(format!("invalid model file name: {value}"));
        }
        Ok(Some(value.to_string()))
    };
    for part in ["image_text", "face_detector", "face_embedder"] {
        if let Some(name) = path(manifest.get(part).and_then(|part| part.get("file")))? {
            let sha = manifest
                .get(part)
                .and_then(|part| part.get("sha256"))
                .and_then(Value::as_str)
                .map(str::to_string);
            files.push((name, sha));
        }
    }
    if let Some(name) = path(manifest.get("tokenizer").and_then(|part| part.get("file")))? {
        let sha = manifest
            .get("tokenizer")
            .and_then(|part| part.get("sha256"))
            .and_then(Value::as_str)
            .map(str::to_string);
        files.push((name, sha));
    }
    if let Some(name) = path(
        manifest
            .get("image_text")
            .and_then(|part| part.get("extras"))
            .and_then(|extras| extras.get("text_file")),
    )? {
        let sha = manifest
            .get("image_text")
            .and_then(|part| part.get("extras"))
            .and_then(|extras| extras.get("text_sha256"))
            .and_then(Value::as_str)
            .map(str::to_string);
        files.push((name, sha));
    }
    Ok(files)
}

async fn download(
    http: &reqwest::Client,
    url: &str,
    token: &str,
    path: &Path,
) -> Result<PathBuf, String> {
    let mut response = http
        .get(url)
        .bearer_auth(token)
        .send()
        .await
        .map_err(|error| format!("download model: {error}"))?;
    if !response.status().is_success() {
        return Err(format!("download model: HTTP {}", response.status()));
    }
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| "invalid model path".to_string())?;
    let part = path.with_file_name(format!("{file_name}.part"));
    let mut file = tokio::fs::File::create(&part)
        .await
        .map_err(|error| format!("create model file: {error}"))?;
    use tokio::io::AsyncWriteExt;
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|error| format!("read model file: {error}"))?
    {
        file.write_all(&chunk)
            .await
            .map_err(|error| format!("write model file: {error}"))?;
    }
    file.flush()
        .await
        .map_err(|error| format!("flush model file: {error}"))?;
    Ok(part)
}

/// Ensure the runner's model directory matches the server manifest. Returns
/// true when at least one file was downloaded.
pub async fn sync_models(
    http: &reqwest::Client,
    server: &str,
    fingerprint: &str,
    token: &str,
    root: &Path,
) -> Result<bool, String> {
    let manifest_url = format!(
        "{server}/api/executors/models/manifest?fingerprint={}",
        encode(fingerprint)
    );
    let response = http
        .get(&manifest_url)
        .bearer_auth(token)
        .send()
        .await
        .map_err(|error| format!("fetch model manifest: {error}"))?;
    if !response.status().is_success() {
        return Err(format!("fetch model manifest: HTTP {}", response.status()));
    }
    let manifest: Value = response
        .json()
        .await
        .map_err(|error| format!("parse model manifest: {error}"))?;
    let files = model_files(&manifest)?;
    tokio::fs::create_dir_all(root)
        .await
        .map_err(|error| format!("create model directory: {error}"))?;
    let mut changed = false;
    for (name, expected) in files {
        let path = root.join(&name);
        let current = if path.is_file() {
            sha256(&path).await.ok()
        } else {
            None
        };
        if expected.is_some() && current.as_deref() == expected.as_deref() {
            continue;
        }
        let url = format!(
            "{server}/api/executors/models/{}?fingerprint={}",
            encode(&name),
            encode(fingerprint)
        );
        tracing_log(&format!("downloading model {name}"));
        let part = download(http, &url, token, &path).await?;
        if let Some(expected) = expected {
            let actual = sha256(&part).await?;
            if actual != expected {
                let _ = tokio::fs::remove_file(&part).await;
                return Err(format!("model checksum mismatch: {name}"));
            }
        }
        tokio::fs::rename(&part, &path)
            .await
            .map_err(|error| format!("install model file: {error}"))?;
        changed = true;
    }
    let manifest_path = root.join("manifest.json");
    let raw = serde_json::to_vec_pretty(&manifest)
        .map_err(|error| format!("serialize model manifest: {error}"))?;
    let previous = tokio::fs::read(&manifest_path).await.ok();
    if previous.as_deref() != Some(raw.as_slice()) {
        tokio::fs::write(&manifest_path, raw)
            .await
            .map_err(|error| format!("write model manifest: {error}"))?;
        changed = true;
    }
    if !changed {
        tracing_log("models are up to date");
    }
    Ok(changed)
}

fn tracing_log(message: &str) {
    eprintln!("[{}] {message}", chrono::Local::now().format("%H:%M:%S"));
}
