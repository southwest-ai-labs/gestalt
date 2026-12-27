//! Tool handler implementations for the Gestalt MCP server.
//!
//! Each handler implements `mcp_protocol_sdk::core::tool::ToolHandler`
//! and wraps a Gestalt capability.

use async_trait::async_trait;
use mcp_protocol_sdk::core::tool::ToolHandler;
use mcp_protocol_sdk::protocol::types::{CallToolResult, ContentBlock};
use mcp_protocol_sdk::server::McpServer;
use mcp_protocol_sdk::McpResult;
use serde_json::Value;
use std::collections::HashMap;
use std::ffi::OsString;
use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

pub mod agent_status;
pub mod run_stream;
use crate::tools::run_stream::GestaltRunStreamHandler;
pub mod bus_query;
pub mod timeline_tools;
pub mod workspace;
use crate::tools::agent_status::GestaltAgentStatusHandler;
use crate::tools::bus_query::BusQueryHandler;
use crate::tools::timeline_tools::{GestaltHealthHandler, GestaltTimelineQueryHandler};

// ---------------------------------------------------------------------------
// Shared task store (simple in-memory)
// ---------------------------------------------------------------------------

static TASK_COUNTER: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct Task {
    id: String,
    name: String,
    status: String,
    description: Option<String>,
    created_at: u64,
    result: Option<String>,
}

lazy_static::lazy_static! {
    static ref TASKS: Mutex<HashMap<String, Task>> = Mutex::new(HashMap::new());
}

fn current_epoch() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

// ---------------------------------------------------------------------------
// Helper to build CallToolResult responses
// ---------------------------------------------------------------------------

fn ok_result(text: String) -> CallToolResult {
    CallToolResult {
        content: vec![ContentBlock::text(text)],
        is_error: Some(false),
        structured_content: None,
        meta: None,
    }
}

fn err_result(text: String) -> CallToolResult {
    CallToolResult {
        content: vec![ContentBlock::text(text)],
        is_error: Some(true),
        structured_content: None,
        meta: None,
    }
}

// ---------------------------------------------------------------------------
// Handler implementations
// ---------------------------------------------------------------------------

/// Echo back the input message
pub struct EchoHandler;

#[async_trait]
impl ToolHandler for EchoHandler {
    async fn call(&self, arguments: HashMap<String, Value>) -> McpResult<CallToolResult> {
        let message = arguments
            .get("message")
            .and_then(|v| v.as_str())
            .unwrap_or("Hello from Gestalt MCP!")
            .to_string();
        Ok(ok_result(message))
    }
}

/// Analyze a project directory
pub struct AnalyzeProjectHandler;

#[async_trait]
impl ToolHandler for AnalyzeProjectHandler {
    async fn call(&self, arguments: HashMap<String, Value>) -> McpResult<CallToolResult> {
        let raw_path = arguments
            .get("path")
            .and_then(|v| v.as_str())
            .unwrap_or(".");

        let resolved_path = match workspace::resolve_workspace_path(raw_path) {
            Ok(p) => p,
            Err(e) => return Ok(err_result(format!("Error: {}", e))),
        };

        match analyze_project(&resolved_path).await {
            Ok(analysis) => Ok(ok_result(
                serde_json::to_string_pretty(&analysis).unwrap_or_default(),
            )),
            Err(e) => Ok(err_result(format!("Error: {}", e))),
        }
    }
}

async fn analyze_project(path: &std::path::Path) -> anyhow::Result<Value> {
    use ignore::WalkBuilder;
    use std::collections::BTreeMap;

    let mut total_files = 0u64;
    let mut total_dirs = 0u64;
    let mut total_size = 0u64;
    let mut languages: BTreeMap<String, u64> = BTreeMap::new();
    let mut main_files: Vec<String> = Vec::new();

    for entry in WalkBuilder::new(path)
        .standard_filters(true)
        .follow_links(false)
        .max_depth(Some(10))
        .build()
    {
        let entry = entry?;
        if entry.path_is_symlink() {
            continue;
        }
        if entry.file_type().map(|t| t.is_dir()).unwrap_or(false) {
            total_dirs += 1;
            continue;
        }
        total_files += 1;

        if let Ok(meta) = entry.metadata() {
            total_size += meta.len();
        }

        // Detect language by extension
        if let Some(ext) = entry.path().extension().and_then(|e| e.to_str()) {
            let lang = match ext {
                "rs" => "Rust",
                "ts" | "tsx" => "TypeScript",
                "js" | "jsx" => "JavaScript",
                "py" => "Python",
                "go" => "Go",
                "java" => "Java",
                "kt" | "kts" => "Kotlin",
                "swift" => "Swift",
                "c" | "h" => "C",
                "cpp" | "hpp" | "cc" | "cxx" => "C++",
                "rb" => "Ruby",
                "php" => "PHP",
                "cs" => "C#",
                "dart" => "Dart",
                "sh" | "bash" | "zsh" => "Shell",
                "toml" | "yaml" | "yml" | "json" | "md" => "Config/Docs",
                _ => "Other",
            }
            .to_string();
            *languages.entry(lang).or_insert(0) += 1;
        }

        // Track main source files
        let fname = entry.file_name().to_string_lossy().to_string();
        if fname.starts_with("main.")
            || fname.starts_with("lib.")
            || fname == "mod.rs"
            || fname == "index.ts"
            || fname == "index.js"
        {
            main_files.push(entry.path().to_string_lossy().to_string());
        }
    }

    Ok(serde_json::json!({
        "total_files": total_files,
        "total_dirs": total_dirs,
        "total_size_bytes": total_size,
        "total_size_kb": total_size / 1024,
        "languages": languages,
        "main_files": main_files,
        "path": path.display().to_string()
    }))
}

/// Search code in a directory
pub struct SearchCodeHandler;

#[async_trait]
impl ToolHandler for SearchCodeHandler {
    async fn call(&self, arguments: HashMap<String, Value>) -> McpResult<CallToolResult> {
        let pattern = arguments
            .get("pattern")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        let path = arguments
            .get("path")
            .and_then(|v| v.as_str())
            .unwrap_or(".");
        let extensions = arguments
            .get("extensions")
            .and_then(|v| v.as_str())
            .unwrap_or("");

        if pattern.is_empty() {
            return Ok(err_result("Error: pattern is required".to_string()));
        }

        match search_code(pattern, path, extensions).await {
            Ok(results) => {
                let output =
                    serde_json::to_string_pretty(&results).unwrap_or_else(|_| "[]".to_string());
                Ok(ok_result(output))
            },
            Err(e) => Ok(err_result(e)),
        }
    }
}

fn build_search_code_command(
    workspace_root: &std::path::Path,
    pattern: &str,
    target_path: impl AsRef<std::ffi::OsStr>,
    validated_extensions: &[String],
) -> std::process::Command {
    let mut cmd = std::process::Command::new("rg");
    cmd.current_dir(workspace_root)
        .env_remove("RIPGREP_CONFIG_PATH")
        .arg("--json")
        .arg("--line-number")
        .arg("--no-heading")
        .arg("-m")
        .arg("20");

    // Type filter via --type-add (must precede `--`)
    for ext in validated_extensions {
        cmd.arg("--type-add")
            .arg(format!("ext:*.{}", ext))
            .arg("--type")
            .arg("ext");
    }

    // Use `-e` before pattern and `--` before path so caller strings are never parsed as flags
    cmd.arg("-e").arg(pattern).arg("--").arg(target_path);
    cmd
}

async fn search_code(pattern: &str, path: &str, extensions: &str) -> Result<Vec<Value>, String> {
    let workspace_root = workspace::resolve_workspace_root()?;
    let target_path = if path.trim().is_empty() { "." } else { path };

    let resolved_path = workspace::resolve_path_in_workspace(target_path, &workspace_root)?;

    let mut validated_extensions = Vec::new();
    if !extensions.is_empty() {
        for ext in extensions.split(',') {
            let ext = ext.trim();
            if !ext.is_empty() {
                if !ext.chars().all(|c| c.is_ascii_alphanumeric()) {
                    return Err(format!(
                        "Invalid extension '{}': extensions must contain only alphanumeric characters",
                        ext
                    ));
                }
                validated_extensions.push(ext.to_string());
            }
        }
    }

    let mut results = Vec::new();

    let mut cmd = tokio::process::Command::from(build_search_code_command(
        &workspace_root,
        pattern,
        &resolved_path,
        &validated_extensions,
    ));

    let output = cmd
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output()
        .await;

    match output {
        Ok(out) => {
            for line in String::from_utf8_lossy(&out.stdout).lines() {
                if let Ok(parsed) = serde_json::from_str::<Value>(line) {
                    if parsed.get("type").and_then(|v| v.as_str()) == Some("match") {
                        if let Some(data) = parsed.get("data") {
                            results.push(serde_json::json!({
                                "file": data.get("path").and_then(|v| v.as_str()),
                                "line_number": data.get("line_number"),
                                "content": data.get("lines")
                                    .and_then(|l| l.get("text"))
                                    .and_then(|t| t.as_str())
                                    .map(|s| s.trim()),
                            }));
                        }
                    }
                }
            }
        },
        Err(_) => {
            results.push(serde_json::json!({
                "error": "ripgrep not found. Install it with: sudo apt install ripgrep"
            }));
        },
    }

    Ok(results)
}

/// Git status
pub struct GitStatusHandler;

#[async_trait]
impl ToolHandler for GitStatusHandler {
    async fn call(&self, arguments: HashMap<String, Value>) -> McpResult<CallToolResult> {
        let raw_path = arguments
            .get("path")
            .and_then(|v| v.as_str())
            .unwrap_or(".");

        let resolved_path = match workspace::resolve_workspace_path(raw_path) {
            Ok(p) => p,
            Err(e) => return Ok(err_result(format!("Error: {}", e))),
        };

        let output = tokio::process::Command::new("git")
            .arg("-C")
            .arg(&resolved_path)
            .args(["status", "--short", "--branch"])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()
            .await;

        match output {
            Ok(out) => {
                let stdout = String::from_utf8_lossy(&out.stdout).to_string();
                let stderr = String::from_utf8_lossy(&out.stderr).to_string();
                let combined = if stderr.is_empty() {
                    stdout
                } else {
                    format!("{}\n--- stderr ---\n{}", stdout, stderr)
                };
                Ok(CallToolResult {
                    content: vec![ContentBlock::text(combined)],
                    is_error: Some(!out.status.success()),
                    structured_content: None,
                    meta: None,
                })
            },
            Err(e) => Ok(err_result(format!("git error: {}", e))),
        }
    }
}

/// Git log
pub struct GitLogHandler;

#[async_trait]
impl ToolHandler for GitLogHandler {
    async fn call(&self, arguments: HashMap<String, Value>) -> McpResult<CallToolResult> {
        let raw_path = arguments
            .get("path")
            .and_then(|v| v.as_str())
            .unwrap_or(".");
        let max_count = arguments
            .get("max_count")
            .and_then(|v| v.as_u64())
            .unwrap_or(20);

        let resolved_path = match workspace::resolve_workspace_path(raw_path) {
            Ok(p) => p,
            Err(e) => return Ok(err_result(format!("Error: {}", e))),
        };

        let output = tokio::process::Command::new("git")
            .arg("-C")
            .arg(&resolved_path)
            .args([
                "log",
                &format!("--max-count={}", max_count),
                "--oneline",
                "--decorate",
            ])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()
            .await;

        match output {
            Ok(out) => {
                let stdout = String::from_utf8_lossy(&out.stdout).to_string();
                let stderr = String::from_utf8_lossy(&out.stderr).to_string();
                let combined = if stderr.is_empty() {
                    stdout
                } else {
                    format!("{}\n--- stderr ---\n{}", stdout, stderr)
                };
                Ok(CallToolResult {
                    content: vec![ContentBlock::text(combined)],
                    is_error: Some(!out.status.success()),
                    structured_content: None,
                    meta: None,
                })
            },
            Err(e) => Ok(err_result(format!("git error: {}", e))),
        }
    }
}

/// Read a file
pub struct FileReadHandler;

#[async_trait]
impl ToolHandler for FileReadHandler {
    async fn call(&self, arguments: HashMap<String, Value>) -> McpResult<CallToolResult> {
        let raw_path = arguments.get("path").and_then(|v| v.as_str()).unwrap_or("");
        let max_lines = arguments
            .get("lines")
            .and_then(|v| v.as_u64())
            .unwrap_or(200);

        if raw_path.is_empty() {
            return Ok(err_result("Error: path is required".to_string()));
        }

        let resolved_path = match workspace::resolve_workspace_path(raw_path) {
            Ok(p) => p,
            Err(e) => return Ok(err_result(format!("Error: {}", e))),
        };

        if !resolved_path.exists() {
            return Ok(err_result(format!("Error: file not found: {}", raw_path)));
        }

        match tokio::fs::read_to_string(&resolved_path).await {
            Ok(content) => {
                let lines: Vec<&str> = content.lines().collect();
                let total = lines.len();
                let truncated = if lines.len() > max_lines as usize {
                    let truncated_msg = format!(
                        "\n... (showing {} of {} lines. Use lines=N to see more)",
                        max_lines, total
                    );
                    let mut out: Vec<String> = lines[..max_lines as usize]
                        .iter()
                        .map(|s| s.to_string())
                        .collect();
                    out.push(truncated_msg);
                    out.join("\n")
                } else {
                    content
                };
                Ok(ok_result(truncated))
            },
            Err(e) => Ok(err_result(format!("Error reading file: {}", e))),
        }
    }
}

/// Directory tree
pub struct FileTreeHandler;

#[async_trait]
impl ToolHandler for FileTreeHandler {
    async fn call(&self, arguments: HashMap<String, Value>) -> McpResult<CallToolResult> {
        let raw_path = arguments
            .get("path")
            .and_then(|v| v.as_str())
            .unwrap_or(".");
        let max_depth = arguments.get("depth").and_then(|v| v.as_u64()).unwrap_or(3) as usize;

        let resolved_path = match workspace::resolve_workspace_path(raw_path) {
            Ok(p) => p,
            Err(e) => return Ok(err_result(format!("Error: {}", e))),
        };

        let mut tree_entries = Vec::new();
        build_tree(&resolved_path, 0, max_depth, &mut tree_entries);

        let output =
            serde_json::to_string_pretty(&tree_entries).unwrap_or_else(|_| "[]".to_string());
        Ok(ok_result(output))
    }
}

fn build_tree(
    dir: &std::path::Path,
    current_depth: usize,
    max_depth: usize,
    entries: &mut Vec<Value>,
) {
    if current_depth > max_depth {
        return;
    }

    if !dir.is_dir() {
        return;
    }

    if let Ok(read_dir) = std::fs::read_dir(dir) {
        for entry in read_dir.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            // Skip hidden files and common noise directories
            if name.starts_with('.') || name == "node_modules" || name == "target" {
                continue;
            }

            // Do not follow symlinks so directory walks cannot escape workspace_root
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            if file_type.is_symlink() {
                continue;
            }

            let ftype = if file_type.is_dir() { "dir" } else { "file" };

            entries.push(serde_json::json!({
                "name": name,
                "path": entry.path().to_string_lossy(),
                "type": ftype,
                "depth": current_depth,
            }));

            if ftype == "dir" {
                build_tree(&entry.path(), current_depth + 1, max_depth, entries);
            }
        }
    }
}

/// System information
pub struct SystemInfoHandler;

#[async_trait]
impl ToolHandler for SystemInfoHandler {
    async fn call(&self, _arguments: HashMap<String, Value>) -> McpResult<CallToolResult> {
        let cwd = std::env::current_dir()
            .map(|p| p.to_string_lossy().to_string())
            .unwrap_or_else(|_| "unknown".to_string());

        let info = serde_json::json!({
            "os": std::env::consts::OS,
            "arch": std::env::consts::ARCH,
            "family": std::env::consts::FAMILY,
            "cwd": cwd,
            "hostname": std::env::var("HOSTNAME").unwrap_or_else(|_| "unknown".to_string()),
            "username": std::env::var("USER").unwrap_or_else(|_| "unknown".to_string()),
            "pid": std::process::id(),
        });

        Ok(ok_result(
            serde_json::to_string_pretty(&info).unwrap_or_default(),
        ))
    }
}

/// Execute an allowlisted command without a shell
pub struct ShellExecuteHandler;

#[async_trait]
impl ToolHandler for ShellExecuteHandler {
    async fn call(&self, arguments: HashMap<String, Value>) -> McpResult<CallToolResult> {
        let command = arguments
            .get("command")
            .and_then(|v| v.as_str())
            .unwrap_or("");

        if command.trim().is_empty() {
            return Ok(err_result("Error: command is required".to_string()));
        }

        let tokens = match run_stream::parse_command_tokens(command) {
            Ok(tokens) => tokens,
            Err(e) => return Ok(err_result(e)),
        };

        let binary = &tokens[0];
        let args = &tokens[1..];
        let cwd_arg = arguments.get("cwd").and_then(|v| v.as_str());
        let timeout_duration = run_stream::get_command_timeout(&arguments);

        Ok(run_stream::execute_allowlisted_command(binary, args, cwd_arg, timeout_duration).await)
    }
}

/// Create a task
pub struct TaskCreateHandler;

#[async_trait]
impl ToolHandler for TaskCreateHandler {
    async fn call(&self, arguments: HashMap<String, Value>) -> McpResult<CallToolResult> {
        let id = arguments.get("id").and_then(|v| v.as_str()).unwrap_or("");
        let name = arguments.get("name").and_then(|v| v.as_str()).unwrap_or("");
        let description = arguments.get("description").and_then(|v| v.as_str());

        if id.is_empty() || name.is_empty() {
            return Ok(err_result("Error: id and name are required".to_string()));
        }

        let task = Task {
            id: id.to_string(),
            name: name.to_string(),
            status: "pending".to_string(),
            description: description.map(|s| s.to_string()),
            created_at: current_epoch(),
            result: None,
        };

        {
            let mut store = TASKS.lock().unwrap();
            store.insert(id.to_string(), task);
        }

        TASK_COUNTER.fetch_add(1, Ordering::SeqCst);

        Ok(ok_result(
            serde_json::to_string_pretty(&serde_json::json!({
                "success": true,
                "id": id,
                "name": name,
                "status": "pending"
            }))
            .unwrap_or_default(),
        ))
    }
}

/// List tasks
pub struct TaskListHandler;

#[async_trait]
impl ToolHandler for TaskListHandler {
    async fn call(&self, arguments: HashMap<String, Value>) -> McpResult<CallToolResult> {
        let status_filter = arguments.get("status").and_then(|v| v.as_str());

        let store = TASKS.lock().unwrap();
        let mut tasks: Vec<&Task> = store.values().collect();
        tasks.sort_by_key(|a| std::cmp::Reverse(a.created_at));

        if let Some(filter) = status_filter {
            tasks.retain(|t| t.status == filter);
        }

        let result: Vec<Value> = tasks
            .iter()
            .map(|t| {
                serde_json::json!({
                    "id": t.id,
                    "name": t.name,
                    "status": t.status,
                    "created_at": t.created_at,
                    "description": t.description,
                    "result": t.result
                })
            })
            .collect();

        Ok(ok_result(
            serde_json::to_string_pretty(&result).unwrap_or_default(),
        ))
    }
}

/// Get task status
pub struct TaskStatusHandler;

#[async_trait]
impl ToolHandler for TaskStatusHandler {
    async fn call(&self, arguments: HashMap<String, Value>) -> McpResult<CallToolResult> {
        let id = arguments.get("id").and_then(|v| v.as_str()).unwrap_or("");

        if id.is_empty() {
            return Ok(err_result("Error: id is required".to_string()));
        }

        let store = TASKS.lock().unwrap();
        match store.get(id) {
            Some(task) => {
                let result = serde_json::json!({
                    "id": task.id,
                    "name": task.name,
                    "status": task.status,
                    "created_at": task.created_at,
                    "description": task.description,
                    "result": task.result
                });
                Ok(ok_result(
                    serde_json::to_string_pretty(&result).unwrap_or_default(),
                ))
            },
            None => Ok(err_result(format!("Task not found: {}", id))),
        }
    }
}

// ---------------------------------------------------------------------------
// Shared Tantivy search engine registry (bounded LRU cache per canonical path)
// ---------------------------------------------------------------------------

/// Default maximum number of cached [`gestalt_search::TantivySearchEngine`] instances.
pub const DEFAULT_MAX_CACHED_SEARCH_ENGINES: usize = 32;

struct CachedSearchEngine {
    engine: Arc<gestalt_search::TantivySearchEngine>,
    last_used: u64,
}

#[derive(Default)]
struct SearchEngineRegistryState {
    entries: HashMap<PathBuf, CachedSearchEngine>,
    access_counter: u64,
    opening: HashMap<PathBuf, Arc<tokio::sync::Mutex<()>>>,
}

/// Bounded per-path registry that caches [`gestalt_search::TantivySearchEngine`]
/// instances by canonical index path and evicts idle LRU entries when full.
///
/// The internal registry map lock is never held while opening an index on disk
/// or while executing search/index operations.
pub struct SearchEngineRegistry {
    max_entries: usize,
    state: Mutex<SearchEngineRegistryState>,
}

impl Default for SearchEngineRegistry {
    fn default() -> Self {
        Self::new(DEFAULT_MAX_CACHED_SEARCH_ENGINES)
    }
}

impl SearchEngineRegistry {
    /// Create a new registry with a bounded capacity (minimum 1).
    pub fn new(max_entries: usize) -> Self {
        Self {
            max_entries: max_entries.max(1),
            state: Mutex::new(SearchEngineRegistryState::default()),
        }
    }

    /// Return the configured maximum number of cached engines.
    pub fn capacity(&self) -> usize {
        self.max_entries
    }

    /// Return the current number of cached engines.
    pub fn len(&self) -> usize {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entries
            .len()
    }

    /// Return `true` if no engines are currently cached.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Return a cached engine for `path` without opening one on disk.
    pub fn get_cached(&self, path: &Path) -> Option<Arc<gestalt_search::TantivySearchEngine>> {
        let key = normalize_index_path(path);
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.entries.get(&key).map(|e| Arc::clone(&e.engine))
    }

    /// Release (evict) the cached engine for `path`, if present.
    pub fn release(&self, path: &Path) -> bool {
        let key = normalize_index_path(path);
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.entries.remove(&key).is_some()
    }

    /// Evict all cached engines from the registry.
    pub fn clear(&self) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.entries.clear();
    }

    /// Return the cached engine for `path`, or open and cache it on demand.
    pub async fn get_or_open(
        &self,
        path: &Path,
    ) -> anyhow::Result<Arc<gestalt_search::TantivySearchEngine>> {
        let key = normalize_index_path(path);

        // Fast path: check cache under brief map lock without doing any I/O.
        let open_lock = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if state.entries.contains_key(&key) {
                state.access_counter += 1;
                let ts = state.access_counter;
                if let Some(entry) = state.entries.get_mut(&key) {
                    entry.last_used = ts;
                    return Ok(Arc::clone(&entry.engine));
                }
            }
            Arc::clone(
                state
                    .opening
                    .entry(key.clone())
                    .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(()))),
            )
        };

        // Serialize cold opens for the same path without holding the global map lock.
        let _open_guard = open_lock.lock().await;

        // Re-check cache in case another task opened this path while we waited.
        {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if state.entries.contains_key(&key) {
                state.access_counter += 1;
                let ts = state.access_counter;
                if let Some(entry) = state.entries.get_mut(&key) {
                    entry.last_used = ts;
                    let engine = Arc::clone(&entry.engine);
                    cleanup_opening_lock(&mut state, &key, &open_lock);
                    return Ok(engine);
                }
            }
        }

        // Open on a blocking thread with no registry lock held.
        let open_path = key.clone();
        let open_result = tokio::task::spawn_blocking(move || {
            gestalt_search::TantivySearchEngine::new(open_path, 1)
        })
        .await
        .map_err(|e| anyhow::anyhow!("Search engine open task failed: {}", e))?;

        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        cleanup_opening_lock(&mut state, &key, &open_lock);

        let engine = Arc::new(open_result?);
        if !state.entries.contains_key(&key) && state.entries.len() >= self.max_entries {
            evict_lru_entry(&mut state);
        }
        state.access_counter += 1;
        let ts = state.access_counter;
        state.entries.insert(
            key,
            CachedSearchEngine {
                engine: Arc::clone(&engine),
                last_used: ts,
            },
        );
        Ok(engine)
    }
}

fn cleanup_opening_lock(
    state: &mut SearchEngineRegistryState,
    key: &Path,
    open_lock: &Arc<tokio::sync::Mutex<()>>,
) {
    let should_remove = state.opening.get(key).is_some_and(|existing| {
        Arc::ptr_eq(existing, open_lock) && Arc::strong_count(existing) <= 2
    });
    if should_remove {
        state.opening.remove(key);
    }
}

fn evict_lru_entry(state: &mut SearchEngineRegistryState) {
    // Prefer evicting the least-recently-used idle entry (strong_count == 1).
    let idle_lru = state
        .entries
        .iter()
        .filter(|(_, entry)| Arc::strong_count(&entry.engine) == 1)
        .min_by_key(|(_, entry)| entry.last_used)
        .map(|(path, _)| path.clone());

    let victim = idle_lru.or_else(|| {
        state
            .entries
            .iter()
            .min_by_key(|(_, entry)| entry.last_used)
            .map(|(path, _)| path.clone())
    });

    if let Some(path) = victim {
        state.entries.remove(&path);
    }
}

fn normalize_index_path(path: &Path) -> PathBuf {
    if let Ok(canonical) = std::fs::canonicalize(path) {
        return canonical;
    }

    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(path))
            .unwrap_or_else(|_| path.to_path_buf())
    };

    let normalized = lexically_normalize_path(&absolute);
    let mut existing = normalized.clone();
    let mut suffix: Vec<OsString> = Vec::new();
    while existing.symlink_metadata().is_err() {
        match existing.file_name() {
            Some(name) => {
                suffix.push(name.to_os_string());
                existing.pop();
            },
            None => break,
        }
    }

    let mut resolved = std::fs::canonicalize(&existing).unwrap_or(existing);
    for name in suffix.iter().rev() {
        resolved.push(name);
    }
    lexically_normalize_path(&resolved)
}

fn lexically_normalize_path(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {},
            Component::ParentDir => {
                if !out.pop() {
                    out.push("..");
                }
            },
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// BM25 Full-Text Search Handler
pub struct Bm25SearchHandler {
    registry: Arc<SearchEngineRegistry>,
}

impl Bm25SearchHandler {
    /// Create a new handler backed by the shared [`SearchEngineRegistry`].
    pub fn new(registry: Arc<SearchEngineRegistry>) -> Self {
        Self { registry }
    }
}

#[async_trait]
impl ToolHandler for Bm25SearchHandler {
    async fn call(&self, arguments: HashMap<String, Value>) -> McpResult<CallToolResult> {
        let index_path = arguments
            .get("index_path")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        let query = arguments
            .get("query")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        let limit = arguments
            .get("limit")
            .and_then(|v| v.as_u64())
            .unwrap_or(10) as usize;

        if index_path.is_empty() {
            return Ok(err_result("Error: index_path is required".to_string()));
        }
        if query.is_empty() {
            return Ok(err_result("Error: query is required".to_string()));
        }

        let resolved_index_path = match workspace::resolve_workspace_path(index_path) {
            Ok(p) => p,
            Err(e) => return Ok(err_result(format!("Error: {}", e))),
        };

        use gestalt_core::ports::outbound::search::LocalSearchEngine;

        match self.registry.get_or_open(&resolved_index_path).await {
            Ok(engine) => match engine.search(query, limit).await {
                Ok(results) => {
                    let serializable: Vec<serde_json::Value> = results
                        .into_iter()
                        .map(|r| {
                            serde_json::json!({
                                "id": r.id,
                                "path": r.path,
                                "content": r.content,
                                "snippet": r.snippet,
                                "score": r.score,
                            })
                        })
                        .collect();
                    let output = serde_json::to_string_pretty(&serializable)
                        .unwrap_or_else(|_| "[]".to_string());
                    Ok(ok_result(output))
                },
                Err(e) => Ok(err_result(format!("Search error: {}", e))),
            },
            Err(e) => Ok(err_result(format!("Failed to open search engine: {}", e))),
        }
    }
}

/// Index a document into Tantivy search engine
pub struct SearchIndexHandler {
    registry: Arc<SearchEngineRegistry>,
}

impl SearchIndexHandler {
    /// Create a new handler backed by the shared [`SearchEngineRegistry`].
    pub fn new(registry: Arc<SearchEngineRegistry>) -> Self {
        Self { registry }
    }
}

#[async_trait]
impl ToolHandler for SearchIndexHandler {
    async fn call(&self, arguments: HashMap<String, Value>) -> McpResult<CallToolResult> {
        let index_path = arguments
            .get("index_path")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        let doc_id = arguments
            .get("doc_id")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        let doc_path = arguments
            .get("doc_path")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        let content = arguments
            .get("content")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        let kind = arguments.get("kind").and_then(|v| v.as_str()).unwrap_or("");

        if index_path.is_empty() {
            return Ok(err_result("Error: index_path is required".to_string()));
        }
        if doc_id.is_empty() {
            return Ok(err_result("Error: doc_id is required".to_string()));
        }
        if doc_path.is_empty() {
            return Ok(err_result("Error: doc_path is required".to_string()));
        }
        if content.is_empty() {
            return Ok(err_result("Error: content is required".to_string()));
        }
        if kind.is_empty() {
            return Ok(err_result("Error: kind is required".to_string()));
        }

        let resolved_index_path = match workspace::resolve_workspace_path(index_path) {
            Ok(p) => p,
            Err(e) => return Ok(err_result(format!("Error: {}", e))),
        };

        use gestalt_core::ports::outbound::search::LocalSearchEngine;

        match self.registry.get_or_open(&resolved_index_path).await {
            Ok(engine) => match engine.index_document(doc_id, doc_path, content, kind).await {
                Ok(_) => Ok(ok_result(format!(
                    "Document '{}' indexed successfully",
                    doc_id
                ))),
                Err(e) => Ok(err_result(format!("Indexing error: {}", e))),
            },
            Err(e) => Ok(err_result(format!("Failed to open search engine: {}", e))),
        }
    }
}

/// Retrieve search index statistics
pub struct SearchStatsHandler {
    registry: Arc<SearchEngineRegistry>,
}

impl SearchStatsHandler {
    /// Create a new handler backed by the shared [`SearchEngineRegistry`].
    pub fn new(registry: Arc<SearchEngineRegistry>) -> Self {
        Self { registry }
    }
}

#[async_trait]
impl ToolHandler for SearchStatsHandler {
    async fn call(&self, arguments: HashMap<String, Value>) -> McpResult<CallToolResult> {
        let index_path = arguments
            .get("index_path")
            .and_then(|v| v.as_str())
            .unwrap_or("");

        if index_path.is_empty() {
            return Ok(err_result("Error: index_path is required".to_string()));
        }

        let resolved_index_path = match workspace::resolve_workspace_path(index_path) {
            Ok(p) => p,
            Err(e) => return Ok(err_result(format!("Error: {}", e))),
        };

        use gestalt_core::ports::outbound::search::LocalSearchEngine;

        match self.registry.get_or_open(&resolved_index_path).await {
            Ok(engine) => match engine.doc_count().await {
                Ok(count) => {
                    let stats = serde_json::json!({
                        "document_count": count,
                        "index_path": resolved_index_path.display().to_string()
                    });
                    Ok(ok_result(
                        serde_json::to_string_pretty(&stats).unwrap_or_default(),
                    ))
                },
                Err(e) => Ok(err_result(format!("Stats error: {}", e))),
            },
            Err(e) => Ok(err_result(format!("Failed to open search engine: {}", e))),
        }
    }
}

/// Register all standard (built-in) tools on an McpServer.
///
/// These are the tools from the original gestalt_mcp skeleton: echo, file
/// operations, git, shell, system info, task management, and code search.
pub async fn register_standard_tools(server: &McpServer) -> anyhow::Result<()> {
    register_standard_tools_with_search_registry(server, Arc::new(SearchEngineRegistry::default()))
        .await
}

/// Register all standard tools using a caller-provided [`SearchEngineRegistry`].
pub async fn register_standard_tools_with_search_registry(
    server: &McpServer,
    search_registry: Arc<SearchEngineRegistry>,
) -> anyhow::Result<()> {
    // echo
    server
        .add_tool(
            "echo".to_string(),
            Some("Echo back input as-is".to_string()),
            serde_json::json!({
                "type": "object",
                "properties": {
                    "message": {
                        "type": "string",
                        "description": "Message to echo back"
                    }
                },
                "required": ["message"]
            }),
            EchoHandler,
        )
        .await?;

    // gestalt_bus_query
    server
        .add_tool(
            "gestalt_bus_query".to_string(),
            Some("Query recent mesh events and agent activities".to_string()),
            serde_json::json!({
                "type": "object",
                "properties": {
                    "limit": {
                        "type": "number",
                        "description": "Number of events to retrieve"
                    },
                    "agent": {
                        "type": "string",
                        "description": "Optional agent name filter"
                    },
                    "event_type": {
                        "type": "string",
                        "description": "Optional event type filter"
                    },
                    "project": {
                        "type": "string",
                        "description": "Optional project filter"
                    }
                }
            }),
            BusQueryHandler,
        )
        .await?;

    // analyze_project
    server
        .add_tool(
            "analyze_project".to_string(),
            Some("Analyze a project directory: file count, languages, structure".to_string()),
            serde_json::json!({
                "type": "object",
                "properties": {
                    "path": {
                        "type": "string",
                        "description": "Path to project directory"
                    }
                },
                "required": ["path"]
            }),
            AnalyzeProjectHandler,
        )
        .await?;

    // search_code
    server
        .add_tool(
            "search_code".to_string(),
            Some("Search code in a project using ripgrep-style patterns".to_string()),
            serde_json::json!({
                "type": "object",
                "properties": {
                    "pattern": { "type": "string", "description": "Search pattern (regex)" },
                    "path": { "type": "string", "description": "Path to search in" },
                    "extensions": { "type": "string", "description": "File extensions filter (comma separated)" }
                },
                "required": ["pattern", "path"]
            }),
            SearchCodeHandler,
        )
        .await?;

    // git_status
    server
        .add_tool(
            "git_status".to_string(),
            Some("Show git status for a repository".to_string()),
            serde_json::json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "Path to git repository" }
                },
                "required": ["path"]
            }),
            GitStatusHandler,
        )
        .await?;

    // git_log
    server
        .add_tool(
            "git_log".to_string(),
            Some("Show git commit log".to_string()),
            serde_json::json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "Path to git repository" },
                    "max_count": { "type": "integer", "description": "Max commits to show" }
                },
                "required": ["path"]
            }),
            GitLogHandler,
        )
        .await?;

    // file_read
    server
        .add_tool(
            "file_read".to_string(),
            Some("Read file contents".to_string()),
            serde_json::json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "Path to file" },
                    "lines": { "type": "integer", "description": "Max lines to read" }
                },
                "required": ["path"]
            }),
            FileReadHandler,
        )
        .await?;

    // file_tree
    server
        .add_tool(
            "file_tree".to_string(),
            Some("Show directory tree structure".to_string()),
            serde_json::json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "Directory path" },
                    "depth": { "type": "integer", "description": "Max depth" }
                },
                "required": ["path"]
            }),
            FileTreeHandler,
        )
        .await?;

    // system_info
    server
        .add_tool(
            "system_info".to_string(),
            Some("Get system information (OS, arch, cwd, etc.)".to_string()),
            serde_json::json!({ "type": "object", "properties": {} }),
            SystemInfoHandler,
        )
        .await?;

    // shell_execute
    server
        .add_tool(
            "shell_execute".to_string(),
            Some("Execute an allowlisted command without a shell and return output".to_string()),
            serde_json::json!({
                "type": "object",
                "properties": {
                    "command": { "type": "string", "description": "Allowlisted command to execute (no shell metacharacters)" },
                    "cwd": { "type": "string", "description": "Optional working directory confined to GESTALT_WORKSPACE_ROOT" },
                    "timeout": { "type": "integer", "description": "Timeout in seconds" }
                },
                "required": ["command"]
            }),
            ShellExecuteHandler,
        )
        .await?;

    // task_create
    server
        .add_tool(
            "task_create".to_string(),
            Some("Create a new task".to_string()),
            serde_json::json!({
                "type": "object",
                "properties": {
                    "id": { "type": "string", "description": "Task ID" },
                    "name": { "type": "string", "description": "Task name" },
                    "description": { "type": "string", "description": "Task description" }
                },
                "required": ["id", "name"]
            }),
            TaskCreateHandler,
        )
        .await?;

    // task_list
    server
        .add_tool(
            "task_list".to_string(),
            Some("List tasks, optionally filtered by status".to_string()),
            serde_json::json!({
                "type": "object",
                "properties": {
                    "status": { "type": "string", "description": "Filter by status (pending, running, completed, failed)" },
                    "db": { "type": "string", "description": "Database file path" }
                }
            }),
            TaskListHandler,
        )
        .await?;

    // task_status
    server
        .add_tool(
            "task_status".to_string(),
            Some("Get task status by ID".to_string()),
            serde_json::json!({
                "type": "object",
                "properties": {
                    "id": { "type": "string", "description": "Task ID" },
                    "db": { "type": "string", "description": "Database file path" }
                },
                "required": ["id"]
            }),
            TaskStatusHandler,
        )
        .await?;

    // bm25_search
    server
        .add_tool(
            "bm25_search".to_string(),
            Some("Search the local Tantivy index using BM25".to_string()),
            serde_json::json!({
                "type": "object",
                "properties": {
                    "index_path": { "type": "string", "description": "Path to the Tantivy index directory" },
                    "query": { "type": "string", "description": "Search query" },
                    "limit": { "type": "integer", "description": "Maximum number of results to return (default 10)" }
                },
                "required": ["index_path", "query"]
            }),
            Bm25SearchHandler::new(Arc::clone(&search_registry)),
        )
        .await?;

    // search_index
    server
        .add_tool(
            "search_index".to_string(),
            Some("Index a document into the local Tantivy search engine".to_string()),
            serde_json::json!({
                "type": "object",
                "properties": {
                    "index_path": { "type": "string", "description": "Path to the Tantivy index directory" },
                    "doc_id": { "type": "string", "description": "Unique identifier for the document" },
                    "doc_path": { "type": "string", "description": "File path or origin of the document" },
                    "content": { "type": "string", "description": "Text content to index" },
                    "kind": { "type": "string", "description": "Category or kind of the document (e.g. code, plan, etc.)" }
                },
                "required": ["index_path", "doc_id", "doc_path", "content", "kind"]
            }),
            SearchIndexHandler::new(Arc::clone(&search_registry)),
        )
        .await?;

    // search_stats
    server
        .add_tool(
            "search_stats".to_string(),
            Some("Get document count and index statistics for a local Tantivy index".to_string()),
            serde_json::json!({
                "type": "object",
                "properties": {
                    "index_path": { "type": "string", "description": "Path to the Tantivy index directory" }
                },
                "required": ["index_path"]
            }),
            SearchStatsHandler::new(search_registry),
        )
        .await?;

    // gestalt_agent_status
    server
        .add_tool(
            "gestalt_agent_status".to_string(),
            Some("Check installed agent CLI versions".to_string()),
            serde_json::json!({
                "type": "object",
                "properties": {
                    "cli_name": { "type": "string", "description": "Agent CLI name (default 'gestalt')" }
                }
            }),
            GestaltAgentStatusHandler,
        )
        .await?;

    // gestalt_run_stream
    server
        .add_tool(
            "gestalt_run_stream".to_string(),
            Some("Stream execution output for an allowlisted command in real-time with workspace confinement".to_string()),
            serde_json::json!({
                "type": "object",
                "properties": {
                    "command": { "type": "string", "description": "Command string to execute (e.g. 'echo Hello World')" },
                    "program": { "type": "string", "description": "Optional program binary to execute directly" },
                    "args": { "type": "array", "items": { "type": "string" }, "description": "Optional arguments for program" },
                    "cwd": { "type": "string", "description": "Optional working directory (confined within workspace root)" },
                    "timeout": { "type": "integer", "description": "Optional timeout in seconds (default 30)" }
                }
            }),
            GestaltRunStreamHandler,
        )
        .await?;

    // gestalt_timeline_query
    server
        .add_tool(
            "gestalt_timeline_query".to_string(),
            Some("Query the local Gestalt event timeline".to_string()),
            serde_json::json!({
                "type": "object",
                "properties": {
                    "limit": { "type": "integer", "description": "Maximum number of events to return" },
                    "agent": { "type": "string", "description": "Filter by agent ID" },
                    "project": { "type": "string", "description": "Filter by project name" },
                    "event_type": { "type": "string", "description": "Filter by event type" },
                    "db_path": { "type": "string", "description": "Path to StateDb (optional)" }
                }
            }),
            GestaltTimelineQueryHandler,
        )
        .await?;

    // gestalt_health
    server
        .add_tool(
            "gestalt_health".to_string(),
            Some("Query provider health metrics and system status".to_string()),
            serde_json::json!({
                "type": "object",
                "properties": {}
            }),
            GestaltHealthHandler,
        )
        .await?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::build_search_code_command;
    use std::ffi::OsStr;
    use std::path::Path;

    #[test]
    fn test_build_search_code_command_uses_option_delimiters_and_strips_config_env() {
        let workspace = Path::new("/tmp/test-workspace");
        let cmd = build_search_code_command(workspace, "-i", "--files", &["rs".to_string()]);

        assert_eq!(cmd.get_program(), OsStr::new("rg"));
        assert_eq!(cmd.get_current_dir(), Some(workspace));

        let args: Vec<&str> = cmd.get_args().map(|a| a.to_str().unwrap()).collect();
        assert_eq!(
            args,
            vec![
                "--json",
                "--line-number",
                "--no-heading",
                "-m",
                "20",
                "--type-add",
                "ext:*.rs",
                "--type",
                "ext",
                "-e",
                "-i",
                "--",
                "--files",
            ]
        );

        let envs: Vec<(&OsStr, Option<&OsStr>)> = cmd.get_envs().collect();
        assert!(
            envs.contains(&(OsStr::new("RIPGREP_CONFIG_PATH"), None)),
            "Expected RIPGREP_CONFIG_PATH to be explicitly removed, got: {:?}",
            envs
        );
    }

    #[tokio::test]
    async fn test_search_engine_registry_normalizes_reuses_and_evicts_idle_lru() {
        use super::SearchEngineRegistry;
        use std::sync::Arc;
        use tempfile::tempdir;

        let dir = tempdir().unwrap();
        let p1 = dir.path().join("idx1");
        let p1_unnormalized = dir.path().join(".").join("idx1");
        let p2 = dir.path().join("idx2");
        let p3 = dir.path().join("idx3");

        let registry = SearchEngineRegistry::new(2);
        assert_eq!(registry.capacity(), 2);
        assert!(registry.is_empty());

        let e1 = registry.get_or_open(&p1).await.unwrap();
        let e1_again = registry.get_or_open(&p1_unnormalized).await.unwrap();
        assert!(
            Arc::ptr_eq(&e1, &e1_again),
            "normalized equivalent paths must reuse the same engine"
        );
        assert_eq!(registry.len(), 1);
        assert!(!e1.has_writer());

        // Keep e1_again alive (in-use) while e2 becomes idle after dropping
        let e2 = registry.get_or_open(&p2).await.unwrap();
        assert_eq!(registry.len(), 2);
        drop(e2);

        // Opening p3 must evict idle p2 rather than in-use p1
        let _e3 = registry.get_or_open(&p3).await.unwrap();
        assert_eq!(registry.len(), 2);
        assert!(
            registry.get_cached(&p1).is_some(),
            "in-use p1 should remain cached"
        );
        assert!(
            registry.get_cached(&p2).is_none(),
            "idle p2 should be evicted when capacity is reached"
        );
        assert!(registry.get_cached(&p3).is_some());

        // Explicit release and clear
        assert!(registry.release(&p1));
        assert!(!registry.release(&p1));
        assert_eq!(registry.len(), 1);

        registry.clear();
        assert!(registry.is_empty());
    }
}
