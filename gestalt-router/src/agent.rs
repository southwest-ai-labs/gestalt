use crate::run::{AgentResult, AgentSpec, RouterError};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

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
}

impl SubprocessRunner {
    pub fn new(timeout: Duration) -> Self {
        Self { timeout }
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

        // 1. Generate unique stdout and stderr file paths
        let run_id = uuid::Uuid::new_v4();
        let stdout_path =
            std::env::temp_dir().join(format!("agent_stdout_{}_{}.log", spec.id, run_id));
        let stderr_path =
            std::env::temp_dir().join(format!("agent_stderr_{}_{}.log", spec.id, run_id));

        // Create the files
        let mut stdout_file = tokio::fs::File::create(&stdout_path)
            .await
            .map_err(|e| RouterError::AgentError(format!("Failed to create stdout file: {}", e)))?;
        let mut stderr_file = tokio::fs::File::create(&stderr_path)
            .await
            .map_err(|e| RouterError::AgentError(format!("Failed to create stderr file: {}", e)))?;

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
        let mut child_stdout = child
            .stdout
            .take()
            .ok_or_else(|| RouterError::AgentError("Failed to open stdout pipe".to_string()))?;
        let mut child_stderr = child
            .stderr
            .take()
            .ok_or_else(|| RouterError::AgentError("Failed to open stderr pipe".to_string()))?;

        // Copy stdout/stderr to files concurrently
        let stdout_handle =
            tokio::spawn(async move { tokio::io::copy(&mut child_stdout, &mut stdout_file).await });
        let stderr_handle =
            tokio::spawn(async move { tokio::io::copy(&mut child_stderr, &mut stderr_file).await });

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

        // Wait for stdout and stderr copying tasks to finish
        let _ = stdout_handle.await;
        let _ = stderr_handle.await;

        let duration = start_time.elapsed();

        if is_timeout {
            exit_code = Some(-1);
        }

        // Read captured output and delete temporary files to avoid disk leaks
        let stdout_content = tokio::fs::read_to_string(&stdout_path)
            .await
            .unwrap_or_default();
        let stderr_content = tokio::fs::read_to_string(&stderr_path)
            .await
            .unwrap_or_default();
        let _ = tokio::fs::remove_file(&stdout_path).await;
        let _ = tokio::fs::remove_file(&stderr_path).await;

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
}
