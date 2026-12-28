use crate::run::{AgentResult, AgentSpec, RouterError};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncRead, AsyncWriteExt, BufReader};
use tokio::sync::Mutex;

/// Maximum bytes buffered for a single streamed line before splitting into chunks.
pub const MAX_LOG_LINE_BYTES: usize = 64 * 1024;

/// Maximum bytes retained per stream in `AgentResult.output` to prevent unbounded memory growth.
pub const MAX_CAPTURED_OUTPUT_BYTES: usize = 256 * 1024;

/// Callback invoked live for each log line emitted by an agent: `(agent_id, stream, line)`.
pub type LogLineCallback = Arc<dyn Fn(&str, &str, &str) + Send + Sync>;

/// A single structured log record persisted to an agent's JSONL log file.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AgentLogRecord {
    pub timestamp: String,
    pub run_id: String,
    pub agent_id: String,
    pub stream: String,
    pub line: String,
}

/// Configuration for streaming agent logs to JSONL files, a live callback, and WebSocket clients.
#[derive(Clone)]
pub struct LogSinkConfig {
    /// Directory where per-run JSONL log files are written (`<log_dir>/<run_id>/<agent_id>.jsonl`).
    pub log_dir: PathBuf,
    /// Optional live line callback invoked as each line arrives from stdout/stderr.
    pub on_line: Option<LogLineCallback>,
    /// Optional WebSocket server to broadcast redacted `WsEvent::AgentLog` events.
    pub ws_server: Option<gestalt_ws::WsServer>,
    /// Optional run identifier used to group log files for the same run.
    pub run_id: Option<String>,
}

impl std::fmt::Debug for LogSinkConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LogSinkConfig")
            .field("log_dir", &self.log_dir)
            .field("has_on_line", &self.on_line.is_some())
            .field("has_ws_server", &self.ws_server.is_some())
            .field("run_id", &self.run_id)
            .finish()
    }
}

impl Default for LogSinkConfig {
    fn default() -> Self {
        Self::new(Self::default_log_dir())
    }
}

impl LogSinkConfig {
    /// Default base directory for persistent agent JSONL logs (`~/.gestalt/logs`).
    pub fn default_log_dir() -> PathBuf {
        dirs::home_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join(".gestalt")
            .join("logs")
    }

    /// Create a new log sink configuration writing JSONL files under `log_dir`.
    pub fn new(log_dir: PathBuf) -> Self {
        Self {
            log_dir,
            on_line: None,
            ws_server: None,
            run_id: None,
        }
    }

    /// Attach a callback invoked live for each line emitted by the agent.
    pub fn with_on_line(mut self, on_line: LogLineCallback) -> Self {
        self.on_line = Some(on_line);
        self
    }

    /// Attach a WebSocket server for broadcasting live `WsEvent::AgentLog` events.
    pub fn with_ws_server(mut self, ws_server: gestalt_ws::WsServer) -> Self {
        self.ws_server = Some(ws_server);
        self
    }

    /// Set a shared run identifier for grouping log files under `<log_dir>/<run_id>/`.
    pub fn with_run_id(mut self, run_id: impl Into<String>) -> Self {
        self.run_id = Some(run_id.into());
        self
    }
}

fn sanitize_log_filename(id: &str) -> String {
    id.chars()
        .map(|c| match c {
            '/' | '\\' | '\0' => '_',
            other => other,
        })
        .collect()
}

/// Read a single line from `reader` with lossy UTF-8 conversion and a strict byte cap.
///
/// Returns `Ok(None)` on EOF. Lines longer than `max_line_bytes` without a newline are
/// emitted in bounded chunks so long un-delimited output cannot exhaust memory.
pub async fn read_line_lossy_bounded<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    max_line_bytes: usize,
) -> std::io::Result<Option<String>> {
    let cap = max_line_bytes.max(1);
    let mut acc = Vec::new();

    loop {
        let buf = reader.fill_buf().await?;
        if buf.is_empty() {
            if acc.is_empty() {
                return Ok(None);
            }
            if acc.last() == Some(&b'\r') {
                acc.pop();
            }
            return Ok(Some(String::from_utf8_lossy(&acc).into_owned()));
        }

        let remaining = cap.saturating_sub(acc.len());
        if let Some(newline_pos) = buf.iter().position(|&b| b == b'\n') {
            if newline_pos <= remaining {
                acc.extend_from_slice(&buf[..newline_pos]);
                reader.consume(newline_pos + 1);
                if acc.last() == Some(&b'\r') {
                    acc.pop();
                }
                return Ok(Some(String::from_utf8_lossy(&acc).into_owned()));
            } else {
                acc.extend_from_slice(&buf[..remaining]);
                reader.consume(remaining);
                return Ok(Some(String::from_utf8_lossy(&acc).into_owned()));
            }
        }

        if buf.len() >= remaining {
            acc.extend_from_slice(&buf[..remaining]);
            reader.consume(remaining);
            return Ok(Some(String::from_utf8_lossy(&acc).into_owned()));
        }

        let len = buf.len();
        acc.extend_from_slice(buf);
        reader.consume(len);
    }
}

fn append_bounded_line(captured: &mut String, line: &str, max_bytes: usize) {
    if captured.len() >= max_bytes {
        return;
    }
    if !captured.is_empty() {
        if captured.len() + 1 > max_bytes {
            return;
        }
        captured.push('\n');
    }
    let remaining = max_bytes.saturating_sub(captured.len());
    if line.len() <= remaining {
        captured.push_str(line);
    } else if remaining > 0 {
        let mut end = remaining;
        while end > 0 && !line.is_char_boundary(end) {
            end -= 1;
        }
        captured.push_str(&line[..end]);
    }
}

/// Stream lines from an async pipe reader, persisting JSONL records, invoking the live
/// callback, broadcasting redacted `WsEvent::AgentLog` events, and returning bounded output.
#[allow(clippy::too_many_arguments)]
pub async fn stream_pipe_lines<R: AsyncRead + Unpin>(
    reader: R,
    run_id: String,
    agent_id: String,
    stream_name: &'static str,
    log_file: Option<Arc<Mutex<tokio::fs::File>>>,
    on_line: Option<LogLineCallback>,
    ws_server: Option<gestalt_ws::WsServer>,
    max_line_bytes: usize,
    max_output_bytes: usize,
) -> std::io::Result<String> {
    let mut buf_reader = BufReader::new(reader);
    let mut captured = String::new();

    while let Some(line) = read_line_lossy_bounded(&mut buf_reader, max_line_bytes).await? {
        append_bounded_line(&mut captured, &line, max_output_bytes);
        let timestamp = chrono::Utc::now().to_rfc3339();

        if let Some(ref file_mutex) = log_file {
            let record = AgentLogRecord {
                timestamp: timestamp.clone(),
                run_id: run_id.clone(),
                agent_id: agent_id.clone(),
                stream: stream_name.to_string(),
                line: line.clone(),
            };
            if let Ok(mut serialized) = serde_json::to_string(&record) {
                serialized.push('\n');
                let mut file = file_mutex.lock().await;
                if let Err(e) = file.write_all(serialized.as_bytes()).await {
                    tracing::warn!(
                        agent_id = %agent_id,
                        stream = %stream_name,
                        "Failed to write JSONL agent log record: {}",
                        e
                    );
                } else if let Err(e) = file.flush().await {
                    tracing::warn!(
                        agent_id = %agent_id,
                        stream = %stream_name,
                        "Failed to flush JSONL agent log file: {}",
                        e
                    );
                }
            }
        }

        if let Some(ref cb) = on_line {
            cb(&agent_id, stream_name, &line);
        }

        if let Some(ref ws) = ws_server {
            let event = gestalt_ws::WsEvent::AgentLog {
                run_id: run_id.clone(),
                agent_id: agent_id.clone(),
                stream: stream_name.to_string(),
                line,
                timestamp,
            };
            let redacted = crate::xavier_sink::redact_ws_event(event);
            ws.broadcast(&redacted).await;
        }
    }

    Ok(captured)
}

const UNIX_ENV_ALLOWLIST: &[&str] = &["PATH", "HOME", "USER", "TERM", "LANG", "LC_ALL"];
const UNIX_FALLBACK_PATH: &str = "/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin";
const WINDOWS_ENV_ALLOWLIST: &str = "PATH PATHEXT SystemRoot WINDIR COMSPEC USERPROFILE APPDATA LOCALAPPDATA TEMP TMP SystemDrive HOMEDRIVE HOMEPATH";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TargetPlatform {
    Unix,
    Windows,
}

/// Build a sanitized child-process environment for the target platform.
pub fn build_sanitized_env(
    host_env: &HashMap<String, String>,
    spec_env: Option<&HashMap<String, String>>,
    task: &str,
    platform: TargetPlatform,
) -> HashMap<String, String> {
    let mut env = HashMap::new();
    match platform {
        TargetPlatform::Unix => {
            for &var in UNIX_ENV_ALLOWLIST {
                if let Some(val) = host_env.get(var) {
                    env.insert(var.to_string(), val.clone());
                }
            }
            env.entry("PATH".into())
                .or_insert_with(|| UNIX_FALLBACK_PATH.into());
        },
        TargetPlatform::Windows => {
            for (k, v) in host_env {
                if WINDOWS_ENV_ALLOWLIST
                    .split_ascii_whitespace()
                    .any(|a| a.eq_ignore_ascii_case(k))
                {
                    env.insert(k.clone(), v.clone());
                }
            }
        },
    }
    if let Some(extra) = spec_env {
        for (k, v) in extra {
            if platform == TargetPlatform::Windows {
                env.retain(|ek, _| !ek.eq_ignore_ascii_case(k));
            }
            env.insert(k.clone(), v.clone());
        }
    }
    env.insert("GESTALT_TASK".into(), task.into());
    env
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentOutcome {
    pub state: crate::run_state::AgentState,
    pub error: Option<String>,
    pub exit_code: Option<i32>,
    pub stdout_path: PathBuf,
    pub stderr_path: PathBuf,
    pub duration: Duration,
    pub files_changed: Vec<PathBuf>,
}

#[async_trait]
pub trait AgentRunner: Send + Sync {
    async fn run(
        &self,
        spec: &AgentSpec,
        worktree: &Path,
        task: &str,
        timeout: Duration,
    ) -> Result<AgentResult, RouterError>;
}

pub struct SubprocessRunner {
    pub timeout: Duration,
    pub log_sink: Option<LogSinkConfig>,
}

impl SubprocessRunner {
    pub fn new(timeout: Duration) -> Self {
        Self {
            timeout,
            log_sink: None,
        }
    }

    /// Attach a log sink configuration for live streaming and JSONL persistence.
    pub fn with_log_sink(mut self, log_sink: LogSinkConfig) -> Self {
        self.log_sink = Some(log_sink);
        self
    }
}

#[cfg(any(windows, test))]
fn parse_tasklist_pid_alive(output: &str, pid: u32) -> bool {
    let target = pid.to_string();
    output.lines().any(|l| {
        let t = l.trim();
        t.starts_with('"')
            && t.split("\",\"")
                .nth(1)
                .is_some_and(|c| c.trim_matches('"') == target)
    })
}

/// Helper function to check if a process with a given PID is alive.
/// Under Unix, `kill(pid, 0)` is used to query the process's existence.
///
/// # Safety
/// // SAFETY: This helper function encapsulates the unsafe `libc::kill` call. It ensures the PID is validated
/// // before executing.
pub fn is_process_alive(pid: u32) -> bool {
    #[cfg(unix)]
    {
        if pid <= 1 {
            return false;
        }
        // SAFETY: We validate that `pid > 1` (since system processes/groups are not targeted),
        // and calling `kill` with signal 0 is standard, safe, and does not alter process state.
        unsafe { libc::kill(pid as libc::pid_t, 0) == 0 }
    }
    #[cfg(windows)]
    {
        if pid == 0 {
            return false;
        }
        match std::process::Command::new("tasklist")
            .args(["/FI", &format!("PID eq {pid}"), "/FO", "CSV", "/NH"])
            .output()
        {
            Ok(out) if out.status.success() => {
                parse_tasklist_pid_alive(&String::from_utf8_lossy(&out.stdout), pid)
            },
            _ => true,
        }
    }
    #[cfg(not(any(unix, windows)))]
    {
        false
    }
}

// Helpers for process tree and cgroup tracking
fn collect_descendants_from_pairs(parent: u32, pairs: &[(u32, u32)]) -> Vec<u32> {
    let mut children_map: HashMap<u32, Vec<u32>> = HashMap::new();
    for &(pid, ppid) in pairs {
        children_map.entry(ppid).or_default().push(pid);
    }
    let mut descendants = Vec::new();
    let mut visited = HashSet::from([parent]);
    let mut queue = vec![parent];
    while let Some(cur) = queue.pop() {
        if let Some(children) = children_map.get(&cur) {
            for &child in children {
                if visited.insert(child) {
                    descendants.push(child);
                    queue.push(child);
                }
            }
        }
    }
    descendants
}

fn read_proc_pid_ppid_pairs(proc_root: &Path) -> Result<Vec<(u32, u32)>, String> {
    let entries = std::fs::read_dir(proc_root).map_err(|e| {
        format!(
            "Process tree inspection via {} failed: {e}",
            proc_root.display()
        )
    })?;
    let mut pairs = Vec::new();
    for entry in entries.flatten() {
        let Some(pid) = entry
            .file_type()
            .ok()
            .filter(|ft| ft.is_dir())
            .and_then(|_| entry.file_name().to_str()?.parse::<u32>().ok())
        else {
            continue;
        };
        if let Some(ppid) = std::fs::read_to_string(entry.path().join("stat"))
            .ok()
            .and_then(|c| {
                c[c.rfind(')')? + 1..]
                    .split_whitespace()
                    .nth(1)?
                    .parse()
                    .ok()
            })
        {
            pairs.push((pid, ppid));
        }
    }
    Ok(pairs)
}

fn parse_ps_pid_ppid_output(output: &str) -> Result<Vec<(u32, u32)>, String> {
    let pairs: Vec<(u32, u32)> = output
        .lines()
        .filter_map(|l| {
            let mut it = l.split_whitespace();
            Some((it.next()?.parse().ok()?, it.next()?.parse().ok()?))
        })
        .collect();
    if pairs.is_empty() {
        return Err("Process tree inspection via `ps -axo pid=,ppid=` produced no entries".into());
    }
    Ok(pairs)
}

#[cfg(unix)]
fn get_descendants(parent: u32) -> Result<Vec<u32>, String> {
    let pairs = if Path::new("/proc").is_dir() {
        read_proc_pid_ppid_pairs(Path::new("/proc"))
    } else {
        Err("`/proc` unavailable".into())
    }
    .or_else(|_| {
        let out = std::process::Command::new("ps")
            .args(["-axo", "pid=,ppid="])
            .output()
            .map_err(|e| format!("Process tree inspection via `ps` unavailable: {e}"))?;
        if !out.status.success() {
            return Err(format!(
                "`ps -axo pid=,ppid=` failed ({:?})",
                out.status.code()
            ));
        }
        parse_ps_pid_ppid_output(&String::from_utf8_lossy(&out.stdout))
    })?;
    Ok(collect_descendants_from_pairs(parent, &pairs))
}

#[cfg(windows)]
fn run_taskkill(pid: u32, force: bool) {
    if pid > 0 {
        let p = pid.to_string();
        let args: &[&str] = if force {
            &["/PID", &p, "/T", "/F"]
        } else {
            &["/PID", &p, "/T"]
        };
        if let Err(e) = std::process::Command::new("taskkill").args(args).output() {
            tracing::warn!(pid, force, error = %e, "taskkill failed");
        }
    }
}

#[cfg(unix)]
fn find_writable_cgroup_base() -> Result<PathBuf, String> {
    // SAFETY: libc::getuid() is a standard system call that does not dereference raw pointers or modify any process/system state.
    let uid = unsafe { libc::getuid() };
    let mut candidates = vec![
        PathBuf::from(format!(
            "/sys/fs/cgroup/user.slice/user-{}.slice/user@{}.service/app.slice",
            uid, uid,
        )),
        PathBuf::from(format!(
            "/sys/fs/cgroup/user.slice/user-{}.slice/user@{}.service",
            uid, uid,
        )),
    ];

    // Parse from self cgroup
    if let Ok(content) = std::fs::read_to_string("/proc/self/cgroup") {
        for line in content.lines() {
            let parts: Vec<&str> = line.split(':').collect();
            if parts.len() >= 3 {
                let path = parts[2].trim_start_matches('/');
                if !path.is_empty() {
                    candidates.push(PathBuf::from("/sys/fs/cgroup").join(path));
                }
            }
        }
    }

    candidates.push(PathBuf::from("/sys/fs/cgroup"));

    for path in candidates {
        if path.exists() {
            let temp_dir = path.join(format!("gestalt-probe-{}", uuid::Uuid::new_v4()));
            if std::fs::create_dir(&temp_dir).is_ok() {
                let _ = std::fs::remove_dir(&temp_dir);
                return Ok(path);
            }
        }
    }
    Err("cgroup v2 isolation unavailable: no writable hierarchy under /sys/fs/cgroup".to_string())
}

#[derive(Debug)]
pub struct ProcessReaper {
    pub pid: Option<u32>,
    pub cgroup_path: Option<PathBuf>,
}

impl ProcessReaper {
    pub fn new(pid: Option<u32>, cgroup_path: Option<PathBuf>) -> Self {
        Self { pid, cgroup_path }
    }

    pub fn kill_gracefully(&self) {
        #[cfg(unix)]
        {
            let mut descendants = Vec::new();
            if let Some(p) = self.pid {
                descendants = get_descendants(p).unwrap_or_else(|e| {
                    tracing::warn!(pid = p, error = %e, "Descendant lookup unavailable during graceful kill");
                    Vec::new()
                });
                descendants.push(p);
            }

            // Kill process group
            if let Some(p) = self.pid {
                if p > 1 {
                    // SAFETY: We validate that `p > 1` so that we do not kill system processes (PID <= 1) or target unexpected process groups.
                    unsafe {
                        libc::kill(-(p as libc::pid_t), libc::SIGTERM);
                    }
                }
            }

            // Kill descendants individually
            for &pid in &descendants {
                if pid > 1 {
                    // SAFETY: We validate that `pid > 1` so that we do not kill system processes (PID <= 1).
                    unsafe {
                        libc::kill(pid as libc::pid_t, libc::SIGTERM);
                    }
                }
            }
        }
        #[cfg(windows)]
        if let Some(p) = self.pid {
            run_taskkill(p, false);
        }
        #[cfg(not(any(unix, windows)))]
        tracing::warn!(pid = ?self.pid, "Graceful process-tree termination unavailable on this OS");
    }

    pub fn kill_forcefully(&self) {
        #[cfg(unix)]
        {
            let _ = self.kill_cgroup();

            let mut descendants = Vec::new();
            if let Some(p) = self.pid {
                descendants = get_descendants(p).unwrap_or_else(|e| {
                    tracing::warn!(pid = p, error = %e, "Descendant lookup unavailable during forceful kill");
                    Vec::new()
                });
                descendants.push(p);
            }

            // Kill process group
            if let Some(p) = self.pid {
                if p > 1 {
                    // SAFETY: We validate that `p > 1` so that we do not kill system processes (PID <= 1) or target unexpected process groups.
                    unsafe {
                        libc::kill(-(p as libc::pid_t), libc::SIGKILL);
                    }
                }
            }

            // Kill descendants individually
            for &pid in &descendants {
                if pid > 1 {
                    // SAFETY: We validate that `pid > 1` so that we do not kill system processes (PID <= 1).
                    unsafe {
                        libc::kill(pid as libc::pid_t, libc::SIGKILL);
                    }
                }
            }
        }
        #[cfg(windows)]
        if let Some(p) = self.pid {
            run_taskkill(p, true);
        }
        #[cfg(not(any(unix, windows)))]
        tracing::warn!(pid = ?self.pid, "Forceful process-tree termination unavailable on this OS");
    }

    fn kill_cgroup(&self) -> bool {
        #[cfg(unix)]
        {
            if let Some(ref cg) = self.cgroup_path {
                // Try cgroup.kill
                let kill_file = cg.join("cgroup.kill");
                if std::fs::write(&kill_file, "1").is_ok() {
                    return true;
                }
                // Fallback: read cgroup.procs and kill each process
                let procs_file = cg.join("cgroup.procs");
                if let Ok(content) = std::fs::read_to_string(&procs_file) {
                    for line in content.lines() {
                        if let Ok(pid) = line.trim().parse::<i32>() {
                            if pid > 1 {
                                // SAFETY: We validate that `pid > 1` to ensure we do not target system processes.
                                unsafe {
                                    libc::kill(pid, libc::SIGKILL);
                                }
                            }
                        }
                    }
                    return true;
                }
            }
        }
        false
    }

    pub fn cleanup(&self) {
        self.kill_forcefully();

        if let Some(ref cg) = self.cgroup_path {
            let cg = cg.clone();
            tokio::spawn(async move {
                for _ in 0..10 {
                    if std::fs::remove_dir(&cg).is_ok() {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            });
        }
    }
}

impl Drop for ProcessReaper {
    fn drop(&mut self) {
        self.cleanup();
    }
}

#[async_trait]
impl AgentRunner for SubprocessRunner {
    async fn run(
        &self,
        spec: &AgentSpec,
        worktree: &Path,
        task: &str,
        timeout: Duration,
    ) -> Result<AgentResult, RouterError> {
        let start_time = Instant::now();

        // 1. Prepare optional persistent JSONL log file (best-effort; never fails the run)
        let generated_run_id = uuid::Uuid::new_v4();
        let effective_run_id = self
            .log_sink
            .as_ref()
            .and_then(|cfg| cfg.run_id.clone())
            .unwrap_or_else(|| generated_run_id.to_string());

        let (log_file, log_path) = if let Some(ref cfg) = self.log_sink {
            let run_log_dir = cfg.log_dir.join(&effective_run_id);
            let file_path = run_log_dir.join(format!("{}.jsonl", sanitize_log_filename(&spec.id)));
            match tokio::fs::create_dir_all(&run_log_dir).await {
                Ok(()) => {
                    match tokio::fs::OpenOptions::new()
                        .create(true)
                        .append(true)
                        .open(&file_path)
                        .await
                    {
                        Ok(file) => (
                            Some(Arc::new(Mutex::new(file))),
                            Some(file_path.to_string_lossy().to_string()),
                        ),
                        Err(e) => {
                            tracing::warn!(
                                "Failed to open JSONL log file {}: {} (continuing without file log)",
                                file_path.display(),
                                e
                            );
                            (None, None)
                        },
                    }
                },
                Err(e) => {
                    tracing::warn!(
                        "Failed to create log directory {}: {} (continuing without file log)",
                        run_log_dir.display(),
                        e
                    );
                    (None, None)
                },
            }
        } else {
            (None, None)
        };

        let on_line = self.log_sink.as_ref().and_then(|cfg| cfg.on_line.clone());
        let ws_server = self.log_sink.as_ref().and_then(|cfg| cfg.ws_server.clone());

        // 2. Build the Command
        let mut cmd = tokio::process::Command::new(&spec.command);
        cmd.kill_on_drop(true);
        cmd.args(&spec.args);
        cmd.current_dir(worktree);

        // Sanitize environment variables: clear everything, then add safe essential variables plus user-specified ones.
        cmd.env_clear();
        let host_env: HashMap<String, String> = std::env::vars().collect();
        let platform = if cfg!(windows) {
            TargetPlatform::Windows
        } else {
            TargetPlatform::Unix
        };
        for (k, v) in build_sanitized_env(&host_env, spec.env.as_ref(), task, platform) {
            cmd.env(k, v);
        }

        // Configure process group on Unix (safe, no unsafe)
        #[cfg(unix)]
        {
            cmd.process_group(0);
        }

        // Attempt to find a writable cgroup base and create a sub-cgroup
        let mut cgroup_path = None;
        #[cfg(unix)]
        {
            match find_writable_cgroup_base() {
                Ok(base) => {
                    let cg_dir = base.join(format!("gestalt-agent-{}", uuid::Uuid::new_v4()));
                    if std::fs::create_dir(&cg_dir).is_ok() {
                        cgroup_path = Some(cg_dir);
                    }
                },
                Err(reason) => tracing::debug!(reason = %reason, "cgroup isolation unavailable"),
            }
        }

        cmd.stdout(std::process::Stdio::piped());
        cmd.stderr(std::process::Stdio::piped());

        // 3. Spawn the child process
        let mut child = cmd.spawn().map_err(|e| {
            RouterError::AgentError(format!("Failed to spawn agent process: {}", e))
        })?;

        // Extract pid immediately to avoid borrow issues later
        let pid = child.id();

        // Write PID to cgroup.procs from parent safely (no pre_exec race condition or cgroup write issues)
        #[cfg(unix)]
        if let (Some(p), Some(ref cg)) = (pid, &cgroup_path) {
            let _ = std::fs::write(cg.join("cgroup.procs"), p.to_string());
        }

        let reaper = ProcessReaper::new(pid, cgroup_path);

        // Extract stdout/stderr pipes
        let child_stdout = child
            .stdout
            .take()
            .ok_or_else(|| RouterError::AgentError("Failed to open stdout pipe".to_string()))?;
        let child_stderr = child
            .stderr
            .take()
            .ok_or_else(|| RouterError::AgentError("Failed to open stderr pipe".to_string()))?;

        // Stream stdout/stderr line-by-line concurrently
        let mut stdout_handle = tokio::spawn(stream_pipe_lines(
            child_stdout,
            effective_run_id.clone(),
            spec.id.clone(),
            "stdout",
            log_file.clone(),
            on_line.clone(),
            ws_server.clone(),
            MAX_LOG_LINE_BYTES,
            MAX_CAPTURED_OUTPUT_BYTES,
        ));
        let mut stderr_handle = tokio::spawn(stream_pipe_lines(
            child_stderr,
            effective_run_id,
            spec.id.clone(),
            "stderr",
            log_file.clone(),
            on_line,
            ws_server,
            MAX_LOG_LINE_BYTES,
            MAX_CAPTURED_OUTPUT_BYTES,
        ));

        // 4. Wait with timeout and graceful termination/SIGKILL pattern
        #[allow(unused_assignments)]
        let mut exit_code = None;
        let mut is_timeout = false;

        match tokio::time::timeout(timeout, child.wait()).await {
            Ok(Ok(status)) => {
                exit_code = status.code();
            },
            Ok(Err(e)) => {
                return Err(RouterError::AgentError(format!(
                    "Process wait error: {}",
                    e
                )));
            },
            Err(_) => {
                // Timeout occurred!
                is_timeout = true;

                // Send SIGTERM to the process group and all descendants gracefully
                reaper.kill_gracefully();

                // Wait up to 5 seconds for the process to exit gracefully
                let grace_duration = Duration::from_secs(5);
                match tokio::time::timeout(grace_duration, child.wait()).await {
                    Ok(Ok(status)) => {
                        exit_code = status.code();
                    },
                    Ok(Err(e)) => {
                        return Err(RouterError::AgentError(format!(
                            "Process wait error after SIGTERM: {}",
                            e
                        )));
                    },
                    Err(_) => {
                        // Grace period expired! Send SIGKILL to the process group and descendants forcefully
                        reaper.kill_forcefully();
                        let _ = child.start_kill();

                        // Final wait to reap the process
                        match child.wait().await {
                            Ok(status) => {
                                exit_code = status.code();
                            },
                            Err(e) => {
                                return Err(RouterError::AgentError(format!(
                                    "Process reap error after SIGKILL: {}",
                                    e
                                )));
                            },
                        }
                    },
                }
            },
        }

        // Terminate any lingering background child processes before awaiting copy tasks
        // so children inheriting stdout/stderr do not hold pipes open and block execution.
        reaper.kill_forcefully();

        // Drain stdout and stderr streaming tasks with a bounded timeout so lingering
        // file descriptors can never hang completion.
        let drain_timeout = Duration::from_secs(2);
        let stdout_content = match tokio::time::timeout(drain_timeout, &mut stdout_handle).await {
            Ok(Ok(Ok(content))) => content,
            Ok(Ok(Err(e))) => {
                tracing::warn!("Error reading agent stdout pipe: {}", e);
                String::new()
            },
            Ok(Err(e)) => {
                tracing::warn!("Stdout reader task join error: {}", e);
                String::new()
            },
            Err(_) => {
                stdout_handle.abort();
                tracing::warn!("Timed out draining agent stdout pipe");
                String::new()
            },
        };
        let stderr_content = match tokio::time::timeout(drain_timeout, &mut stderr_handle).await {
            Ok(Ok(Ok(content))) => content,
            Ok(Ok(Err(e))) => {
                tracing::warn!("Error reading agent stderr pipe: {}", e);
                String::new()
            },
            Ok(Err(e)) => {
                tracing::warn!("Stderr reader task join error: {}", e);
                String::new()
            },
            Err(_) => {
                stderr_handle.abort();
                tracing::warn!("Timed out draining agent stderr pipe");
                String::new()
            },
        };

        if let Some(ref file_mutex) = log_file {
            let mut file = file_mutex.lock().await;
            let _ = file.flush().await;
        }

        let duration = start_time.elapsed();

        if is_timeout {
            exit_code = Some(-1);
        }

        let mut full_output = String::new();
        if !stdout_content.is_empty() {
            full_output.push_str(&stdout_content);
        }
        if !stderr_content.is_empty() {
            if !full_output.is_empty() {
                full_output.push('\n');
            }
            full_output.push_str(&stderr_content);
        }

        let output_opt = if full_output.is_empty() {
            None
        } else {
            Some(full_output)
        };

        // 5. Gather files changed via git status --porcelain
        let mut files_changed = Vec::new();
        let mut git_cmd = tokio::process::Command::new("git");
        git_cmd.kill_on_drop(true);
        git_cmd
            .arg("status")
            .arg("--porcelain")
            .current_dir(worktree);
        if let Ok(output) = git_cmd.output().await {
            if output.status.success() {
                let stdout = String::from_utf8_lossy(&output.stdout);
                for line in stdout.lines() {
                    if line.len() > 3 {
                        let file_path = line[3..].trim_matches('"');
                        files_changed.push(worktree.join(file_path));
                    }
                }
            }
        }

        let state = if is_timeout {
            crate::run_state::AgentState::Timeout
        } else if exit_code.is_some_and(|c| c != 0) {
            crate::run_state::AgentState::Crashed
        } else {
            crate::run_state::AgentState::Success
        };

        let error = if is_timeout {
            Some("Agent process timed out".to_string())
        } else if exit_code.is_some_and(|c| c != 0) {
            Some(format!(
                "Process exited with non-zero code: {:?}",
                exit_code
            ))
        } else {
            None
        };

        Ok(crate::run::AgentResult {
            agent_id: spec.id.clone(),
            state,
            output: output_opt,
            error,
            branch: None,
            changed_files: files_changed
                .iter()
                .map(|p| p.to_string_lossy().to_string())
                .collect(),
            duration_ms: duration.as_millis() as u64,
            run_id: None,
            worktree_path: Some(worktree.to_string_lossy().to_string()),
            log_path,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::run_state::AgentState;

    struct TestTempDir {
        path: PathBuf,
    }

    impl TestTempDir {
        fn new() -> Self {
            let path =
                std::env::temp_dir().join(format!("gestalt_reaper_test_{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&path).unwrap();
            Self { path }
        }
        fn path(&self) -> &Path {
            &self.path
        }
    }

    impl Drop for TestTempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }

    #[tokio::test]
    async fn test_process_reaper_timeout_kills_tree() {
        #[cfg(unix)]
        {
            let temp_dir = TestTempDir::new();
            let pid_file = temp_dir.path().join("child.pid");

            let runner = SubprocessRunner::new(Duration::from_millis(500));
            // Spawn a script that starts a background sleep process, writes its pid to pid_file, and waits.
            // If the script is killed, the background process should also be killed by the ProcessReaper.
            let spec = AgentSpec {
                id: "tree-killer-agent".to_string(),
                command: "sh".to_string(),
                args: vec![
                    "-c".to_string(),
                    format!("sleep 100 & echo $! > {}; wait", pid_file.to_string_lossy()),
                ],
                allowed_paths: None,
                env: None,
                capabilities: Vec::new(),
            };

            let result = runner
                .run(
                    &spec,
                    temp_dir.path(),
                    "test cgroup / process tree kill",
                    Duration::from_millis(500),
                )
                .await
                .unwrap();

            assert_eq!(result.state, AgentState::Timeout);

            // Read the pid of the background process
            assert!(
                pid_file.exists(),
                "PID file was not written by background process"
            );
            let pid_str = std::fs::read_to_string(&pid_file).unwrap();
            let bg_pid: i32 = pid_str.trim().parse().unwrap();

            // Poll until the background sleep process is gone.
            // SIGKILL is delivered synchronously by the reaper, but the
            // descendant only disappears from `kill(pid, 0)` once it has
            // been reaped by its (possibly re-)parent — on a loaded CI
            // runner that can lag well past the kill. Poll with a
            // deadline instead of asserting instantaneously.
            // Under Unix, kill(pid, 0) returns -1 with ESRCH if the process does not exist.
            // SAFETY: Checks if process is alive safely.
            let deadline = Instant::now() + Duration::from_secs(5);
            let mut is_alive = is_process_alive(bg_pid as u32);
            while is_alive && Instant::now() < deadline {
                tokio::time::sleep(Duration::from_millis(50)).await;
                is_alive = is_process_alive(bg_pid as u32);
            }

            assert!(
                !is_alive,
                "The background descendant process (PID {}) is still alive!",
                bg_pid
            );
        }
    }

    #[test]
    fn test_build_sanitized_env_windows_and_unix() {
        let win_host = HashMap::from([
            ("SystemRoot".into(), r"C:\Windows".into()),
            ("COMSPEC".into(), r"C:\Windows\System32\cmd.exe".into()),
            ("PATHEXT".into(), ".COM;.EXE;.BAT;.CMD".into()),
            ("USERPROFILE".into(), r"C:\Users\alice".into()),
            ("APPDATA".into(), r"C:\Users\alice\AppData\Roaming".into()),
            ("SECRET_TOKEN".into(), "strip-me".into()),
        ]);
        let win_env = build_sanitized_env(&win_host, None, "win-task", TargetPlatform::Windows);
        for key in ["SystemRoot", "COMSPEC", "PATHEXT", "USERPROFILE", "APPDATA"] {
            assert_eq!(win_env.get(key), win_host.get(key));
        }
        assert_eq!(
            win_env.get("GESTALT_TASK").map(String::as_str),
            Some("win-task")
        );
        assert!(!win_env.contains_key("SECRET_TOKEN") && !win_env.contains_key("PATH"));

        let unix_host = HashMap::from([
            ("HOME".into(), "/home/a".into()),
            ("SECRET".into(), "x".into()),
        ]);
        let unix_env = build_sanitized_env(&unix_host, None, "u", TargetPlatform::Unix);
        assert_eq!(
            unix_env.get("PATH").map(String::as_str),
            Some(UNIX_FALLBACK_PATH)
        );
        assert_eq!(unix_env.get("HOME").map(String::as_str), Some("/home/a"));
        assert!(!unix_env.contains_key("SECRET"));
    }

    #[test]
    fn test_descendant_discovery_and_tasklist_fixtures() {
        let temp_dir = TestTempDir::new();
        for (pid, comm, ppid) in [
            (100, "agent", 1),
            (101, "child (p)", 100),
            (102, "gc", 101),
            (200, "x", 1),
        ] {
            let d = temp_dir.path().join(pid.to_string());
            std::fs::create_dir_all(&d).unwrap();
            std::fs::write(d.join("stat"), format!("{pid} ({comm}) S {ppid} 1 1\n")).unwrap();
        }
        let mut proc_d = collect_descendants_from_pairs(
            100,
            &read_proc_pid_ppid_pairs(temp_dir.path()).unwrap(),
        );
        proc_d.sort_unstable();
        assert_eq!(proc_d, vec![101, 102]);
        assert!(read_proc_pid_ppid_pairs(&temp_dir.path().join("missing")).is_err());

        let ps_pairs =
            parse_ps_pid_ppid_output("  100 1\n  101 100\n  102 101\n  200 1\n").unwrap();
        let mut ps_d = collect_descendants_from_pairs(100, &ps_pairs);
        ps_d.sort_unstable();
        assert_eq!(ps_d, vec![101, 102]);
        assert!(parse_ps_pid_ppid_output(" \n")
            .unwrap_err()
            .contains("ps -axo pid=,ppid="));

        let alive = "\"agent.exe\",\"4242\",\"Console\",\"1\",\"12,340 K\"\r\n";
        assert!(parse_tasklist_pid_alive(alive, 4242) && !parse_tasklist_pid_alive(alive, 9999));
        assert!(!parse_tasklist_pid_alive("INFO: No tasks.\r\n", 4242));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_timeout_force_kills_sigterm_ignoring_child_promptly() {
        let temp_dir = TestTempDir::new();
        let runner = SubprocessRunner::new(Duration::from_millis(200));
        let spec = AgentSpec {
            id: "sigterm-ignoring-agent".into(),
            command: "sh".into(),
            args: vec!["-c".into(), "trap '' TERM; sleep 60".into()],
            allowed_paths: None,
            env: None,
            capabilities: Vec::new(),
        };
        let start = Instant::now();
        let res = runner
            .run(&spec, temp_dir.path(), "force", Duration::from_millis(200))
            .await
            .unwrap();
        assert_eq!(res.state, AgentState::Timeout);
        assert!(start.elapsed() < Duration::from_secs(15));
    }

    #[tokio::test]
    async fn test_live_streaming_before_exit_jsonl_and_ws_redaction() {
        #[cfg(unix)]
        {
            let temp_dir = TestTempDir::new();
            let log_dir = temp_dir.path().join("logs");
            let (ws_server, mut ws_rx) = gestalt_ws::WsServer::new();

            let (live_tx, mut live_rx) =
                tokio::sync::mpsc::unbounded_channel::<(String, String, String)>();
            let log_sink = LogSinkConfig::new(log_dir.clone())
                .with_run_id("run-live-1")
                .with_ws_server(ws_server)
                .with_on_line(Arc::new(move |agent_id, stream, line| {
                    let _ =
                        live_tx.send((agent_id.to_string(), stream.to_string(), line.to_string()));
                }));

            let runner = SubprocessRunner::new(Duration::from_secs(5)).with_log_sink(log_sink);
            let spec = AgentSpec {
                id: "live-agent".to_string(),
                command: "sh".to_string(),
                args: vec![
                    "-c".to_string(),
                    "echo 'first live line api_key=my_secret_value'; echo 'err line' >&2; sleep 0.4; echo 'after sleep'".to_string(),
                ],
                allowed_paths: None,
                env: None,
                capabilities: Vec::new(),
            };

            let worktree = temp_dir.path().to_path_buf();
            let run_handle = tokio::spawn(async move {
                runner
                    .run(&spec, &worktree, "live stream test", Duration::from_secs(5))
                    .await
            });

            // Verify the first line arrives BEFORE the subprocess finishes sleeping (0.4s)
            let first = tokio::time::timeout(Duration::from_millis(300), live_rx.recv())
                .await
                .expect("expected live line before process exit")
                .expect("callback channel closed early");
            assert_eq!(first.0, "live-agent");
            assert!(
                !run_handle.is_finished(),
                "subprocess should still be running when first line arrives"
            );

            // Wait for run completion
            let result = run_handle.await.unwrap().unwrap();
            assert_eq!(result.state, AgentState::Success);

            // Verify JSONL file exists and contains valid AgentLogRecord lines
            let log_path = result.log_path.expect("log_path should be populated");
            let expected_path = log_dir.join("run-live-1").join("live-agent.jsonl");
            assert_eq!(PathBuf::from(&log_path), expected_path);

            let content = std::fs::read_to_string(&expected_path).unwrap();
            let records: Vec<AgentLogRecord> = content
                .lines()
                .map(|l| serde_json::from_str::<AgentLogRecord>(l).unwrap())
                .collect();
            assert!(
                records
                    .iter()
                    .any(|r| r.stream == "stdout" && r.line.contains("first live line")),
                "JSONL should contain first stdout line: {:?}",
                records
            );
            assert!(
                records
                    .iter()
                    .any(|r| r.stream == "stderr" && r.line == "err line"),
                "JSONL should contain stderr line: {:?}",
                records
            );
            assert!(
                records
                    .iter()
                    .any(|r| r.stream == "stdout" && r.line == "after sleep"),
                "JSONL should contain final stdout line: {:?}",
                records
            );

            // Verify WebSocket events were broadcast and secrets redacted
            let mut ws_events = Vec::new();
            while let Ok(raw) = ws_rx.try_recv() {
                let env: gestalt_ws::WsEnvelope = serde_json::from_str(&raw).unwrap();
                ws_events.push(env.event);
            }
            assert!(
                ws_events.iter().any(|ev| matches!(
                    ev,
                    gestalt_ws::WsEvent::AgentLog {
                        run_id,
                        agent_id,
                        stream,
                        line,
                        ..
                    } if run_id == "run-live-1"
                        && agent_id == "live-agent"
                        && stream == "stdout"
                        && line.contains("[REDACTED]")
                        && !line.contains("my_secret_value")
                )),
                "Expected redacted WsEvent::AgentLog, got: {:?}",
                ws_events
            );
        }
    }

    #[tokio::test]
    async fn test_read_line_lossy_bounded_handles_non_utf8_and_long_lines() {
        // Non-UTF-8 bytes + CRLF + long line without newline
        let mut raw = Vec::new();
        raw.extend_from_slice(b"hello \xff\xfe world\r\n");
        raw.extend_from_slice(&[b'a'; 25]);

        let mut reader = BufReader::new(&raw[..]);
        let line1 = read_line_lossy_bounded(&mut reader, 100).await.unwrap();
        assert_eq!(line1.as_deref(), Some("hello \u{FFFD}\u{FFFD} world"));

        // Cap at 10 bytes: 25 'a's should split into 10 + 10 + 5
        let chunk1 = read_line_lossy_bounded(&mut reader, 10).await.unwrap();
        let chunk2 = read_line_lossy_bounded(&mut reader, 10).await.unwrap();
        let chunk3 = read_line_lossy_bounded(&mut reader, 10).await.unwrap();
        let eof = read_line_lossy_bounded(&mut reader, 10).await.unwrap();

        assert_eq!(chunk1.as_deref(), Some("aaaaaaaaaa"));
        assert_eq!(chunk2.as_deref(), Some("aaaaaaaaaa"));
        assert_eq!(chunk3.as_deref(), Some("aaaaa"));
        assert_eq!(eof, None);
    }

    #[tokio::test]
    async fn test_log_file_creation_failure_continues_execution() {
        #[cfg(unix)]
        {
            let temp_dir = TestTempDir::new();
            // Create a regular file where log_dir is expected so create_dir_all fails
            let blocking_file = temp_dir.path().join("not_a_dir");
            std::fs::write(&blocking_file, "blocker").unwrap();

            let log_sink = LogSinkConfig::new(blocking_file).with_run_id("run-fail-log");
            let runner = SubprocessRunner::new(Duration::from_secs(5)).with_log_sink(log_sink);
            let spec = AgentSpec {
                id: "resilient-agent".to_string(),
                command: "echo".to_string(),
                args: vec!["still works".to_string()],
                allowed_paths: None,
                env: None,
                capabilities: Vec::new(),
            };

            let result = runner
                .run(
                    &spec,
                    temp_dir.path(),
                    "fallback test",
                    Duration::from_secs(5),
                )
                .await
                .unwrap();

            assert_eq!(result.state, AgentState::Success);
            assert!(result.log_path.is_none());
            assert!(result.output.unwrap().contains("still works"));
        }
    }

    #[tokio::test]
    async fn test_timeout_and_cancellation_drain_pipes_cleanly() {
        #[cfg(unix)]
        {
            let temp_dir = TestTempDir::new();
            let log_dir = temp_dir.path().join("logs");
            let log_sink = LogSinkConfig::new(log_dir.clone()).with_run_id("run-timeout-drain");
            let runner = SubprocessRunner::new(Duration::from_millis(300)).with_log_sink(log_sink);

            let spec = AgentSpec {
                id: "timeout-drain-agent".to_string(),
                command: "sh".to_string(),
                args: vec![
                    "-c".to_string(),
                    "echo 'before timeout'; sleep 30".to_string(),
                ],
                allowed_paths: None,
                env: None,
                capabilities: Vec::new(),
            };

            let result = runner
                .run(
                    &spec,
                    temp_dir.path(),
                    "timeout drain test",
                    Duration::from_millis(300),
                )
                .await
                .unwrap();

            assert_eq!(result.state, AgentState::Timeout);
            assert!(
                result
                    .output
                    .as_deref()
                    .unwrap_or("")
                    .contains("before timeout"),
                "stdout emitted before timeout should be drained: {:?}",
                result.output
            );

            // Also verify cancellation (dropping the future mid-flight) terminates cleanly
            let (seen_tx, mut seen_rx) = tokio::sync::mpsc::unbounded_channel::<String>();
            let cancel_sink = LogSinkConfig::new(log_dir)
                .with_run_id("run-cancel-drain")
                .with_on_line(Arc::new(move |_agent, _stream, line| {
                    let _ = seen_tx.send(line.to_string());
                }));
            let cancel_runner =
                SubprocessRunner::new(Duration::from_secs(10)).with_log_sink(cancel_sink);
            let cancel_spec = AgentSpec {
                id: "cancel-agent".to_string(),
                command: "sh".to_string(),
                args: vec!["-c".to_string(), "echo 'started'; sleep 30".to_string()],
                allowed_paths: None,
                env: None,
                capabilities: Vec::new(),
            };

            let wt = temp_dir.path().to_path_buf();
            let handle = tokio::spawn(async move {
                cancel_runner
                    .run(&cancel_spec, &wt, "cancel test", Duration::from_secs(10))
                    .await
            });

            let first_line = tokio::time::timeout(Duration::from_secs(2), seen_rx.recv())
                .await
                .expect("should see line before cancel")
                .expect("channel should remain open");
            assert_eq!(first_line, "started");

            handle.abort();
            let join_err = handle.await.unwrap_err();
            assert!(join_err.is_cancelled());
        }
    }

    #[test]
    fn test_agent_result_deserializes_without_log_path() {
        let legacy_json = r#"{
            "agent_id": "legacy",
            "state": "success",
            "output": "ok",
            "error": null,
            "branch": null,
            "changed_files": [],
            "duration_ms": 42,
            "run_id": null,
            "worktree_path": null
        }"#;
        let deser: AgentResult = serde_json::from_str(legacy_json).unwrap();
        assert_eq!(deser.agent_id, "legacy");
        assert!(deser.log_path.is_none());
    }
}
