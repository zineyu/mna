use std::collections::{BTreeMap, VecDeque};
use std::path::Path;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use thiserror::Error;
use tokio::io::AsyncReadExt;
use tokio::process::Command;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutputStream {
    Stdout,
    Stderr,
}

pub type OutputChunkCallback = Arc<dyn Fn(OutputStream, &str) + Send + Sync>;

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ExecOutput {
    pub stdout: String,
    pub stderr: String,
    pub hook_output: String,
    pub env_warning: Option<String>,
    pub returncode: i32,
    pub truncated_stdout_bytes: usize,
    pub truncated_stderr_bytes: usize,
}

impl ExecOutput {
    pub fn from_combined(output: impl Into<String>, returncode: i32) -> Self {
        Self {
            stdout: output.into(),
            returncode,
            ..Default::default()
        }
    }

    pub fn combined_output(&self) -> String {
        combine_output(&self.stdout, &self.stderr)
    }
}

#[derive(Debug, Error)]
pub enum ExecError {
    #[error("command timed out after {timeout_secs} seconds")]
    Timeout {
        command: String,
        timeout_secs: u64,
        partial_output: String,
    },
    #[error("nix environment evaluation failed: {error}")]
    EnvBuildFailed { error: String, lkg_available: bool },
    #[error("failed to execute command: {0}")]
    Spawn(#[from] std::io::Error),
}

#[derive(Debug, Clone)]
pub struct BoundedByteBuffer {
    max_bytes: usize,
    head_cap: usize,
    tail_cap: usize,
    head: Vec<u8>,
    tail: VecDeque<u8>,
    omitted: usize,
}

impl BoundedByteBuffer {
    pub fn new(max_bytes: usize) -> Self {
        let head_cap = max_bytes / 2;
        let tail_cap = max_bytes - head_cap;
        Self {
            max_bytes,
            head_cap,
            tail_cap,
            head: Vec::new(),
            tail: VecDeque::new(),
            omitted: 0,
        }
    }

    pub fn push(&mut self, chunk: &[u8]) {
        if self.max_bytes == 0 {
            self.head.extend_from_slice(chunk);
            return;
        }
        let mut idx = 0;
        if self.head.len() < self.head_cap {
            let need = self.head_cap - self.head.len();
            let take = need.min(chunk.len());
            self.head.extend_from_slice(&chunk[..take]);
            idx = take;
        }
        let rest = &chunk[idx..];
        if rest.is_empty() {
            return;
        }
        if self.tail_cap == 0 {
            self.omitted = self.omitted.saturating_add(rest.len());
            return;
        }
        if rest.len() >= self.tail_cap {
            self.omitted = self
                .omitted
                .saturating_add(self.tail.len())
                .saturating_add(rest.len() - self.tail_cap);
            self.tail.clear();
            self.tail.extend(&rest[rest.len() - self.tail_cap..]);
        } else {
            let overflow = (self.tail.len() + rest.len()).saturating_sub(self.tail_cap);
            for _ in 0..overflow {
                self.tail.pop_front();
            }
            self.omitted = self.omitted.saturating_add(overflow);
            self.tail.extend(rest);
        }
    }

    pub fn finish(self) -> (String, usize) {
        if self.omitted == 0 {
            let mut combined = Vec::with_capacity(self.head.len() + self.tail.len());
            combined.extend_from_slice(&self.head);
            combined.extend(self.tail);
            (String::from_utf8_lossy(&combined).into_owned(), 0)
        } else {
            let head_str = String::from_utf8_lossy(&self.head);
            let tail_bytes: Vec<u8> = self.tail.into_iter().collect();
            let tail_str = String::from_utf8_lossy(&tail_bytes);
            (
                format!(
                    "{head_str}\n... [truncated {} bytes] ...\n{tail_str}",
                    self.omitted
                ),
                self.omitted,
            )
        }
    }
}

pub fn combine_output(stdout: &str, stderr: &str) -> String {
    if stderr.is_empty() {
        stdout.to_string()
    } else if stdout.is_empty() {
        stderr.to_string()
    } else if stdout.ends_with('\n') {
        format!("{stdout}{stderr}")
    } else {
        format!("{stdout}\n{stderr}")
    }
}

fn spawn_async_reader<R>(
    mut reader: R,
    stream: OutputStream,
    max_bytes: usize,
    on_chunk: Option<OutputChunkCallback>,
) -> tokio::task::JoinHandle<(String, usize)>
where
    R: tokio::io::AsyncRead + Unpin + Send + 'static,
{
    tokio::spawn(async move {
        let mut buf = BoundedByteBuffer::new(max_bytes);
        let mut chunk = [0u8; 8192];
        while let Ok(n) = reader.read(&mut chunk).await {
            if n == 0 {
                break;
            }
            let slice = &chunk[..n];
            buf.push(slice);
            if let Some(cb) = &on_chunk {
                let text = String::from_utf8_lossy(slice);
                cb(stream, &text);
            }
        }
        buf.finish()
    })
}

async fn finish_reader(
    handle: Option<tokio::task::JoinHandle<(String, usize)>>,
    drain_timeout: Option<Duration>,
) -> (String, usize) {
    let Some(mut handle) = handle else {
        return (String::new(), 0);
    };
    match drain_timeout {
        Some(limit) => match tokio::time::timeout(limit, &mut handle).await {
            Ok(Ok(res)) => res,
            Ok(Err(_)) => (String::new(), 0),
            Err(_) => {
                handle.abort();
                (String::new(), 0)
            }
        },
        None => handle.await.unwrap_or_default(),
    }
}

pub async fn run_process_group(
    argv: &[String],
    command_label: &str,
    cwd: &Path,
    env: &BTreeMap<String, String>,
    timeout_secs: u64,
    max_output_bytes: usize,
    on_chunk: Option<OutputChunkCallback>,
) -> Result<ExecOutput, ExecError> {
    let (program, args) = argv.split_first().ok_or_else(|| {
        ExecError::Spawn(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "empty command argv",
        ))
    })?;

    let mut cmd = Command::new(program);
    cmd.args(args)
        .current_dir(cwd)
        .env_clear()
        .envs(env)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    // Place the child into its own session/process group so timeouts kill descendants too.
    unsafe {
        cmd.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }

    let mut child = cmd.spawn()?;
    let child_pid = child.id().unwrap_or(0) as libc::pid_t;
    let stdout_handle = child
        .stdout
        .take()
        .map(|r| spawn_async_reader(r, OutputStream::Stdout, max_output_bytes, on_chunk.clone()));
    let stderr_handle = child
        .stderr
        .take()
        .map(|r| spawn_async_reader(r, OutputStream::Stderr, max_output_bytes, on_chunk));

    let timeout_duration = Duration::from_secs(timeout_secs.max(1));
    match tokio::time::timeout(timeout_duration, child.wait()).await {
        Ok(wait_res) => {
            let status = wait_res?;
            let (stdout, truncated_stdout_bytes) = finish_reader(stdout_handle, None).await;
            let (stderr, truncated_stderr_bytes) = finish_reader(stderr_handle, None).await;
            Ok(ExecOutput {
                stdout,
                stderr,
                hook_output: String::new(),
                env_warning: None,
                returncode: status.code().unwrap_or(-1),
                truncated_stdout_bytes,
                truncated_stderr_bytes,
            })
        }
        Err(_) => {
            if child_pid > 0 {
                unsafe {
                    libc::killpg(child_pid, libc::SIGTERM);
                }
            }
            if tokio::time::timeout(Duration::from_millis(200), child.wait())
                .await
                .is_err()
            {
                if child_pid > 0 {
                    unsafe {
                        libc::killpg(child_pid, libc::SIGKILL);
                    }
                }
                let _ = child.wait().await;
            }
            let drain = Some(Duration::from_millis(200));
            let (stdout, _) = finish_reader(stdout_handle, drain).await;
            let (stderr, _) = finish_reader(stderr_handle, drain).await;
            Err(ExecError::Timeout {
                command: command_label.to_string(),
                timeout_secs,
                partial_output: combine_output(&stdout, &stderr),
            })
        }
    }
}
