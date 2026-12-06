use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::Value;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::queue::{Cancellation, ExecutionResult};

pub const MAX_JSON_BYTES: usize = 64 * 1024;
pub const MAX_CONTEXT_BYTES: usize = 256 * 1024;

#[derive(Debug, thiserror::Error)]
pub enum ExecutionError {
    #[error("{0}")]
    Validation(String),
    #[error("{0}")]
    Conflict(String),
    #[error("resource not found")]
    NotFound,
    #[error(transparent)]
    Sql(#[from] rusqlite::Error),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
}

pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

pub fn bounded_json(value: &Value, label: &str) -> Result<(), ExecutionError> {
    if crate::types::serialized_json_size(value)? > MAX_JSON_BYTES {
        return Err(ExecutionError::Validation(format!("{label} exceeds {MAX_JSON_BYTES} JSON bytes")));
    }
    Ok(())
}

pub async fn execute_command(
    program: String,
    args: Vec<String>,
    cwd: Option<String>,
    timeout_seconds: u64,
    context: Value,
    mut cancellation: Cancellation,
) -> ExecutionResult {
    if cancellation.is_cancelled() {
        return ExecutionResult::operational_failure("connection command cancelled");
    }
    #[cfg(not(test))]
    let command = crate::process::GuardedChild::spawn(program, args, cwd);
    #[cfg(test)]
    let command = {
        // Unit tests do not own a server executable or a DB flock. The
        // production guard is exercised by the backend process contract test.
        use std::process::Stdio;
        let mut command = tokio::process::Command::new(program);
        command
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if let Some(cwd) = cwd {
            command.current_dir(cwd);
        }
        crate::process::CommandChild::spawn(&mut command)
    };
    let mut child = match command {
        Ok(child) => child,
        Err(error) => {
            return ExecutionResult::operational_failure(format!(
                "could not start connection command: {error}"
            ));
        }
    };
    let mut stdin = child.take_stdin().unwrap();
    let stdout = child.take_stdout().unwrap();
    let stderr = child.take_stderr().unwrap();
    let mut diagnostics = tokio::spawn(async move {
        let mut bytes = Vec::new();
        stderr
            .take(MAX_JSON_BYTES as u64 + 1)
            .read_to_end(&mut bytes)
            .await?;
        Ok::<_, std::io::Error>(bytes)
    });
    let mut writer = tokio::spawn(async move {
        let mut bytes = serde_json::to_vec(&context).expect("JSON context");
        bytes.push(b'\n');
        stdin.write_all(&bytes).await?;
        stdin.shutdown().await
    });
    let mut reader = tokio::spawn(async move {
        let mut bytes = Vec::new();
        stdout
            .take(MAX_JSON_BYTES as u64 + 1)
            .read_to_end(&mut bytes)
            .await?;
        Ok::<_, std::io::Error>(bytes)
    });
    let deadline = tokio::time::Instant::now() + Duration::from_secs(timeout_seconds);
    let mut output = None;
    let mut input_done = false;
    let mut output_done = false;
    let mut diagnostic_output = None;
    let mut diagnostics_done = false;
    let result = loop {
        if cancellation.is_cancelled() {
            break Err(ExecutionResult::operational_failure(
                "connection command cancelled",
            ));
        }
        if tokio::time::Instant::now() >= deadline {
            break Err(ExecutionResult::budget_failure(
                "connection command timeout exhausted",
            ));
        }
        if !input_done && writer.is_finished() {
            input_done = true;
            match (&mut writer).await {
                Ok(Ok(())) => {}
                _ => {
                    break Err(ExecutionResult::operational_failure(
                        "connection command did not accept its JSON context",
                    ));
                }
            }
        }
        if output.is_none() && reader.is_finished() {
            output_done = true;
            match (&mut reader).await {
                Ok(Ok(bytes)) if bytes.len() <= MAX_JSON_BYTES => output = Some(bytes),
                Ok(Ok(_)) => {
                    break Err(ExecutionResult::budget_failure(
                        "connection command output exceeds 65536 bytes",
                    ));
                }
                _ => {
                    break Err(ExecutionResult::operational_failure(
                        "could not read connection command output",
                    ));
                }
            }
        }
        if !diagnostics_done && diagnostics.is_finished() {
            diagnostics_done = true;
            match (&mut diagnostics).await {
                Ok(Ok(bytes)) if bytes.len() <= MAX_JSON_BYTES => diagnostic_output = Some(bytes),
                Ok(Ok(_)) => {
                    break Err(ExecutionResult::budget_failure(
                        "connection command diagnostics exceed 65536 bytes",
                    ));
                }
                _ => {
                    break Err(ExecutionResult::operational_failure(
                        "could not read connection command diagnostics",
                    ));
                }
            }
        }
        match child.exited() {
            Ok(true) => break Ok(()),
            Err(error) => {
                break Err(ExecutionResult::operational_failure(format!(
                    "connection command wait failed: {error}"
                )));
            }
            Ok(false) => {}
        }
        tokio::select! { _ = cancellation.cancelled() => {}, _ = tokio::time::sleep(Duration::from_millis(20)) => {} }
    };
    let cleanup = child.finish().await;
    let mut input_error = false;
    if !input_done {
        if !matches!(
            tokio::time::timeout(Duration::from_secs(1), &mut writer).await,
            Ok(Ok(Ok(())))
        ) {
            writer.abort();
            input_error = true;
        }
    }
    let status = match cleanup {
        Ok(status) => status,
        Err(_) => {
            reader.abort();
            diagnostics.abort();
            return ExecutionResult::cleanup_failure(
                "connection command descendants could not be cleaned up; ownership retained",
            );
        }
    };
    let result = result.and_then(|()| {
        if status.success() {
            Ok(())
        } else {
            Err(ExecutionResult::failure(format!(
                "connection command exited with {status}"
            )))
        }
    });
    if !output_done {
        output = match tokio::time::timeout(Duration::from_secs(1), &mut reader).await {
            Ok(Ok(Ok(bytes))) => Some(bytes),
            _ => {
                reader.abort();
                None
            }
        };
    }
    if !diagnostics_done {
        diagnostic_output =
            match tokio::time::timeout(Duration::from_secs(1), &mut diagnostics).await {
                Ok(Ok(Ok(bytes))) => Some(bytes),
                _ => {
                    diagnostics.abort();
                    None
                }
            };
    }
    let diagnostic_text = diagnostic_output
        .as_ref()
        .map(|bytes| {
            String::from_utf8_lossy(bytes)
                .chars()
                .take(4000)
                .collect::<String>()
        })
        .unwrap_or_default();
    if let Err(mut result) = result {
        if !diagnostic_text.is_empty() {
            result.error = Some(format!(
                "{}\n{diagnostic_text}",
                result.error.as_deref().unwrap_or("Connection command failed")
            ));
        }
        return result;
    }
    if input_error {
        return ExecutionResult::operational_failure(
            "connection command did not accept its JSON context",
        );
    }
    if diagnostic_output
        .as_ref()
        .is_some_and(|bytes| bytes.len() > MAX_JSON_BYTES)
    {
        return ExecutionResult::budget_failure("connection command diagnostics exceed 65536 bytes");
    }
    let Some(output) = output.filter(|bytes| bytes.len() <= MAX_JSON_BYTES) else {
        return ExecutionResult::operational_failure(
            "connection command output missing, oversized, or pipe still owned",
        );
    };
    match serde_json::from_slice::<Value>(&output) {
        Ok(value) => ExecutionResult::success(value.to_string()),
        Err(error) => ExecutionResult::failure(format!(
            "connection command must return exactly one JSON value: {error}"
        )),
    }
}
