//! Gestalt Zero-MCP CLI
//!
//! CLI-first multi-agent orchestration, universal event bus, and Xavier cognitive loop.

// async_trait expands async fns to #[must_use] Future-returning fns, which the
// new clippy::double_must_use lint (stable 1.99) flags as redundant. The
// expansion is outside our control, so allow it crate-wide.
#![allow(clippy::double_must_use)]
pub mod api_routes;

pub mod admin_telemetry;
mod agent_wrapper;
mod bus;
mod bus_auth;
mod chain;
pub mod commands;
mod config;
mod observe;
mod repl;
mod shutdown;
pub mod task_api;
pub mod xavier_plugin;

use crate::config::CliConfig;
use crate::repl::{EchoHandler, InteractiveRepl};
use clap::{Parser, Subcommand};
use serde_json::json;
use std::collections::HashMap;
use std::fs;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use tracing::{error, info};
use tracing_subscriber::{fmt, prelude::*, EnvFilter};

// gestalt-router types
use gestalt_core::application::agent::xavier::XavierClient;
use gestalt_router::agent::SubprocessRunner;
use gestalt_router::router::Router;
use gestalt_router::run::{AgentSpec, RunSpec};
use gestalt_router::run_state::{AgentState, MemState, StateDb};

/// Simple task storage
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct Task {
    pub id: String,
    pub name: String,
    pub status: String,
    pub created_at: String,
    pub result: Option<String>,
}

/// Output captured from execution of a CLI adapter
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct AdapterOutput {
    pub stdout: String,
    pub stderr: String,
    pub exit_code: Option<i32>,
}

/// A standard interface to invoke external CLIs (such as agy, codex, claude, jules).
#[async_trait::async_trait]
pub trait CliAdapter: Send + Sync {
    /// Unique identifier for this adapter
    fn id(&self) -> &str;
    /// CLI command or path to executable
    fn command(&self) -> &str;
    /// CLI arguments
    fn args(&self) -> &[String];
    /// Environment variables for execution
    fn env(&self) -> &HashMap<String, String>;
    /// Paths allowed for read/write access
    fn allowed_paths(&self) -> &[PathBuf];
    /// Execution timeout
    fn timeout(&self) -> Duration;
    /// Asynchronously execute the external CLI and capture stdout/stderr and exit code
    async fn execute(&self) -> Result<AdapterOutput, String>;
}

/// Concrete implementation of the CliAdapter trait for external tools.
pub struct ExternalCliAdapter {
    pub id: String,
    pub command: String,
    pub args: Vec<String>,
    pub env: HashMap<String, String>,
    pub allowed_paths: Vec<PathBuf>,
    pub timeout: Duration,
}

impl ExternalCliAdapter {
    pub fn new(
        id: String,
        command: String,
        args: Vec<String>,
        env: HashMap<String, String>,
        allowed_paths: Vec<PathBuf>,
        timeout: Duration,
    ) -> Self {
        Self {
            id,
            command,
            args,
            env,
            allowed_paths,
            timeout,
        }
    }
}

#[async_trait::async_trait]
impl CliAdapter for ExternalCliAdapter {
    fn id(&self) -> &str {
        &self.id
    }

    fn command(&self) -> &str {
        &self.command
    }

    fn args(&self) -> &[String] {
        &self.args
    }

    fn env(&self) -> &HashMap<String, String> {
        &self.env
    }

    fn allowed_paths(&self) -> &[PathBuf] {
        &self.allowed_paths
    }

    fn timeout(&self) -> Duration {
        self.timeout
    }

    async fn execute(&self) -> Result<AdapterOutput, String> {
        let mut cmd = tokio::process::Command::new(&self.command);
        cmd.args(&self.args);
        cmd.envs(&self.env);

        cmd.stdout(std::process::Stdio::piped());
        cmd.stderr(std::process::Stdio::piped());

        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(e) => return Err(format!("Failed to spawn {}: {}", self.command, e)),
        };

        let mut stdout = child.stdout.take().unwrap();
        let mut stderr = child.stderr.take().unwrap();

        let mut stdout_bytes = Vec::new();
        let mut stderr_bytes = Vec::new();

        let read_stdout = tokio::io::AsyncReadExt::read_to_end(&mut stdout, &mut stdout_bytes);
        let read_stderr = tokio::io::AsyncReadExt::read_to_end(&mut stderr, &mut stderr_bytes);
        let wait_child = child.wait();

        let timeout_fut = tokio::time::sleep(self.timeout);

        tokio::select! {
            res = async {
                tokio::try_join!(read_stdout, read_stderr, wait_child)
            } => {
                match res {
                    Ok((_, _, exit_status)) => {
                        let stdout_str = String::from_utf8_lossy(&stdout_bytes).into_owned();
                        let stderr_str = String::from_utf8_lossy(&stderr_bytes).into_owned();
                        Ok(AdapterOutput {
                            stdout: stdout_str,
                            stderr: stderr_str,
                            exit_code: exit_status.code(),
                        })
                    }
                    Err(e) => Err(format!("Error reading process streams: {}", e)),
                }
            }
            _ = timeout_fut => {
                let _ = child.kill().await;
                Err("Timeout reached during execution".to_string())
            }
        }
    }
}

/// Registry to register and unregister external CLI tools (thread-safe).
pub struct AdapterRegistry {
    adapters: std::sync::Mutex<HashMap<String, Arc<dyn CliAdapter>>>,
}

impl AdapterRegistry {
    pub fn new() -> Self {
        Self {
            adapters: std::sync::Mutex::new(HashMap::new()),
        }
    }

    pub fn register(&self, adapter: Arc<dyn CliAdapter>) {
        let mut lock = self.adapters.lock().unwrap();
        lock.insert(adapter.id().to_string(), adapter);
    }

    pub fn unregister(&self, id: &str) -> Option<Arc<dyn CliAdapter>> {
        let mut lock = self.adapters.lock().unwrap();
        lock.remove(id)
    }

    pub fn get(&self, id: &str) -> Option<Arc<dyn CliAdapter>> {
        let lock = self.adapters.lock().unwrap();
        lock.get(id).cloned()
    }

    pub fn list(&self) -> Vec<Arc<dyn CliAdapter>> {
        let lock = self.adapters.lock().unwrap();
        lock.values().cloned().collect()
    }
}

impl Default for AdapterRegistry {
    fn default() -> Self {
        Self::new()
    }
}

/// CLI arguments
#[derive(Parser, Debug)]
#[command(name = "gestalt")]
#[command(version)]
#[command(
    about = "Gestalt Zero-MCP CLI — multi-agent orchestration, universal event bus, and Xavier cognitive loop",
    long_about = None
)]
struct Args {
    #[command(subcommand)]
    command: Commands,

    /// MCP server URL (overrides config)
    #[arg(long, global = true)]
    url: Option<String>,

    /// Verbose output
    #[arg(short, long, global = true)]
    verbose: bool,
}

#[derive(Subcommand, Debug, Clone)]
enum McpAction {
    /// Start the standalone MCP server
    Serve {
        /// Host to bind to
        #[arg(long, default_value = "127.0.0.1")]
        host: String,

        /// Port to bind to
        #[arg(long, default_value_t = 3000)]
        port: u16,

        /// Transport mode: "http" or "stdio"
        #[arg(long, default_value = "http")]
        transport: String,
    },
}

#[derive(Subcommand, Debug, Clone)]
pub enum AcpAction {
    /// Start the ACP server
    Serve {
        /// Run in stdio mode (standard input/output JSON-RPC)
        #[arg(long)]
        stdio: bool,

        /// Optional HTTP port (defaults to 8082) for HTTP/SSE transport
        #[arg(long)]
        port: Option<u16>,
    },
}

#[derive(Subcommand, Debug)]
enum Commands {
    /// Agent Context Protocol (ACP) commands
    Acp {
        #[command(subcommand)]
        action: AcpAction,
    },

    /// Model Context Protocol (MCP) commands
    Mcp {
        #[command(subcommand)]
        action: McpAction,
    },

    /// Start the MCP server (legacy alias; use `gestalt mcp serve`)
    #[command(hide = true)]
    Serve {
        /// Host to bind to
        #[arg(long, default_value = "127.0.0.1")]
        host: String,

        /// Port to bind to
        #[arg(long, default_value_t = 3000)]
        port: u16,
    },

    /// Check server status
    Status {
        /// Output in JSON format
        #[arg(long)]
        json: bool,
    },

    /// Check environment sanity (doctor check)
    Doctor,

    /// List available MCP tools (legacy)
    #[command(hide = true)]
    Tools,

    /// Execute an MCP tool (legacy)
    #[command(hide = true)]
    Exec {
        /// Tool name
        #[arg()]
        tool: String,

        /// Arguments as JSON
        #[arg(short, long, default_value = "{}")]
        args: String,
    },

    /// Create a task (legacy)
    #[command(hide = true)]
    TaskCreate {
        /// Task ID
        #[arg(short, long)]
        id: String,

        /// Task name
        #[arg(short, long)]
        name: String,

        /// Task description
        #[arg(short, long)]
        description: Option<String>,

        /// Database file path
        #[arg(long)]
        db: Option<String>,
    },

    /// List tasks (legacy)
    #[command(hide = true)]
    TaskList {
        /// Filter by status
        #[arg(short, long)]
        status: Option<String>,

        /// Database file path
        #[arg(long)]
        db: Option<String>,
    },

    /// Get task status (legacy)
    #[command(hide = true)]
    TaskStatus {
        /// Task ID
        #[arg()]
        id: String,

        /// Database file path
        #[arg(long)]
        db: Option<String>,
    },

    /// Analyze a project via MCP (legacy)
    #[command(hide = true)]
    Analyze {
        /// Project path
        #[arg(default_value = ".")]
        path: String,
    },

    /// Search code via MCP (legacy)
    #[command(hide = true)]
    Search {
        /// Search pattern
        #[arg()]
        pattern: String,

        /// Search path
        #[arg(default_value = ".")]
        path: String,

        /// File extensions
        #[arg(long, default_value = ".rs,.ts,.js,.py")]
        ext: String,
    },

    /// Git operations via MCP (legacy)
    #[command(hide = true)]
    Git {
        /// Git command (status, log, branch)
        #[arg(default_value = "status")]
        subcommand: String,

        /// Repository path
        #[arg(default_value = ".")]
        path: String,
    },

    /// Read a file via MCP (legacy)
    #[command(hide = true)]
    Read {
        /// File path
        #[arg()]
        path: String,

        /// Max lines
        #[arg(short, long, default_value_t = 100)]
        lines: usize,
    },

    /// Get file tree via MCP (legacy)
    #[command(hide = true)]
    Tree {
        /// Directory path
        #[arg(default_value = ".")]
        path: String,

        /// Max depth
        #[arg(short, long, default_value_t = 3)]
        depth: usize,
    },

    /// System info via MCP (legacy)
    #[command(hide = true)]
    SysInfo,

    /// Start interactive REPL (legacy)
    #[command(hide = true)]
    Repl,

    /// Deprecated legacy stub (does not execute agents; use `gestalt run` or scripts/swarm_bridge.py)
    #[command(hide = true)]
    Swarm {
        /// Task description (can be specified multiple times)
        #[arg(long, value_name = "DESCRIPTION")]
        task: Vec<String>,

        /// Workspace directory for swarm operations
        #[arg(long, default_value = ".swarm")]
        workspace: String,
    },

    /// Run multi-agent orchestration via Gestalt Router
    Run {
        /// Task description for the orchestrated run
        #[arg(long)]
        task: String,

        /// Agent commands (can be specified multiple times, e.g. --agents "python agent.py")
        #[arg(long, value_name = "COMMAND")]
        agents: Vec<String>,

        /// Base git ref (branch or commit SHA)
        #[arg(long, default_value = "main")]
        base_ref: String,

        /// Local integration branch to update with merged agent changes
        #[arg(long, value_name = "BRANCH")]
        integration_branch: Option<String>,

        /// Push the integration branch to origin after a conflict-free run
        #[arg(long)]
        push: bool,

        /// Push the integration branch and create a GitHub pull request via `gh`
        #[arg(long)]
        pr: bool,

        /// Create the GitHub pull request as a draft (implies --pr)
        #[arg(long)]
        pr_draft: bool,

        /// Maximum number of agents to run in parallel
        #[arg(long, default_value_t = 4)]
        max_parallel: usize,

        /// Timeout in seconds for each agent
        #[arg(long, default_value_t = 300)]
        timeout: u64,

        /// Emit the full run report as pretty-printed JSON to stdout
        #[arg(long)]
        json: bool,

        /// Emit an ATLAS ADR-003 TelemetryRunRecord (compact JSON) when the run ends
        #[arg(long)]
        telemetry_json: bool,

        /// Write the telemetry record to this file instead of stdout
        #[arg(long, value_name = "PATH")]
        telemetry_out: Option<PathBuf>,
    },

    /// Print the unified git diff for a completed Gestalt run
    Diff {
        /// Run ID (full UUID or unique prefix)
        run_id: String,

        /// Print a diffstat summary instead of the full patch
        #[arg(long)]
        stat: bool,

        /// Filter the diff to a specific agent ID
        #[arg(long, value_name = "ID")]
        agent: Option<String>,
    },

    /// Manage GitHub pull requests for Gestalt runs
    Pr {
        #[command(subcommand)]
        action: PrAction,
    },

    /// Gestalt ↔ Xavier Cycle: memory search, index, and git-aware context
    Xavier {
        #[command(subcommand)]
        action: XavierAction,
    },

    /// Universal event bus: ingest + serve bus events (traceability layer)
    Bus {
        #[command(subcommand)]
        action: BusAction,
    },

    /// Xavier Thinking Loop: synthesize and promote insights from recent executions (stored in Xavier memory)
    Thinking {
        #[command(subcommand)]
        action: Option<ThinkingAction>,

        /// Force a run even if today's insight already exists
        #[arg(long)]
        force: bool,

        /// Look-back window in minutes
        #[arg(long, default_value_t = 30)]
        window: u64,

        /// Gated run: only run when ≥ MIN_EXECUTIONS new signal since last insight — never empty ticks
        #[arg(long)]
        gated: bool,
    },

    /// Observe active daemon for discovering agents, injecting hooks, and tracking artifacts
    Observe {
        #[command(subcommand)]
        action: Option<ObserveAction>,

        /// Run discovery once and exit
        #[arg(long)]
        once: bool,

        /// Print shadow collector sources and bookmark coverage as JSON
        #[arg(long)]
        status: bool,
    },

    /// Record a structured kind=decision memory (bus + optional `xavier remember`)
    Decide {
        #[arg(long)]
        title: String,
        #[arg(long)]
        decision: String,
        #[arg(long, default_value = "")]
        rationale: String,
        /// Source run id for traceability
        #[arg(long)]
        run_id: Option<String>,
        #[arg(long, default_value = "http://127.0.0.1:8081")]
        bus_url: String,
        /// Also store via `xavier remember --kind decision` (fail-open)
        #[arg(long)]
        remember: bool,
    },

    /// Local insight approval queue: list, approve, or reject pending insights in .gestalt/pending-insights.json
    Insights {
        #[command(subcommand)]
        action: InsightsAction,
    },

    /// Provider quota tracking (.gestalt/quota.toml + .gestalt/quota-state.json)
    Quota {
        #[command(subcommand)]
        action: QuotaAction,
    },

    /// Cross-model review of HEAD vs a base ref by a reviewer from a different model family
    Review {
        /// Provider/model family that authored the change (e.g. claude, codex, gemini)
        #[arg(long)]
        author: String,

        /// Base ref to diff against
        #[arg(long, default_value = "main")]
        base: String,

        /// Print the selected reviewer and compact prompt without invoking it
        #[arg(long)]
        dry_run: bool,
    },

    /// Transparent ACP stdio proxy: runs an agent and copies JSON-RPC frames to the Event Bus
    AcpTap {
        /// Logical agent name recorded on bus events (e.g. claude_code, opencode)
        #[arg(long)]
        agent: String,

        /// Project id recorded on bus events
        #[arg(long, default_value = "default")]
        project: String,

        /// Event Bus base URL
        #[arg(long, default_value = "http://127.0.0.1:8081")]
        bus_url: String,

        /// Agent command and arguments (after `--`)
        #[arg(last = true, required = true)]
        command: Vec<String>,
    },

    /// Run a chain of agents sequentially in dependency order
    Chain {
        #[command(subcommand)]
        action: ChainAction,
    },

    /// Agent commands: real launcher (PRE Xavier context -> run -> bus events -> POST archive)
    Agent {
        #[command(subcommand)]
        action: AgentAction,
    },
}

// Commands::AgentExec or AgentAction represents the CLI structure for thin agent orchestration.
#[derive(Subcommand, Debug, Clone)]
pub enum AgentAction {
    /// Execute an external agent with context search and bus event trace
    Exec {
        /// Command to execute
        #[arg(long)]
        agent: String,

        /// Task description
        #[arg(long)]
        task: String,

        /// Project name
        #[arg(long)]
        project: Option<String>,

        /// Execution timeout in seconds
        #[arg(long)]
        timeout: Option<u64>,
    },
}

#[derive(Subcommand, Debug)]
enum PrAction {
    /// Push a run's integration branch and open a GitHub pull request via `gh`
    Create {
        /// Run ID (full UUID or unique prefix)
        run_id: String,

        /// Pull request title (defaults to the run task)
        #[arg(long)]
        title: Option<String>,

        /// Target base branch for the pull request (defaults to the run's base_ref)
        #[arg(long)]
        base: Option<String>,

        /// Create the pull request as a draft
        #[arg(long)]
        draft: bool,
    },
}

#[derive(Subcommand, Debug)]
enum ChainAction {
    /// Run a chain specification
    Run {
        /// Path to the TOML specification file
        #[arg(long)]
        spec: String,

        /// Optional project name
        #[arg(long)]
        project: Option<String>,

        /// Continue executing subsequent steps even if a step fails
        #[arg(long)]
        continue_on_error: bool,
    },
}

#[derive(Subcommand, Debug)]
enum BusAction {
    /// Serve the event bus HTTP server (POST /api/event, GET /api/events)
    Serve {
        /// Host to bind to
        #[arg(long, default_value = "127.0.0.1")]
        host: String,

        /// Port to bind to
        #[arg(long, default_value_t = 8081)]
        port: u16,

        /// StateDb path (default ~/.gestalt/state.db)
        #[arg(long)]
        db: Option<String>,
    },

    /// Push a single event to the bus (agent CLI integration)
    Push {
        /// Originating agent (hermes, jules, agent-cli, gestalt, ...)
        #[arg(long)]
        agent: String,

        /// Event type (run_started, run_finished, agent_state, decision, ...)
        #[arg(long)]
        event_type: String,

        /// One-line summary
        summary: String,

        /// Run id (optional)
        #[arg(long)]
        run_id: Option<String>,

        /// Project name (optional)
        #[arg(long)]
        project: Option<String>,

        /// Agent state (Pending|Running|Success|Timeout|Crashed)
        #[arg(long)]
        state: Option<String>,

        /// Extra traceability metadata as JSON ({"llm": "...", "provider": "...", "requested_by": "..."})
        #[arg(long)]
        metadata: Option<String>,
    },

    /// List recent bus events from StateDb, scoped by project (app/<id>/instance/<inst>)
    Events {
        /// App id filter (matches `app/<id>/...` labels and legacy project names)
        #[arg(long)]
        project: Option<String>,
        /// Instance id filter (namespaced labels only)
        #[arg(long)]
        instance: Option<String>,
        #[arg(long)]
        agent: Option<String>,
        #[arg(long)]
        event_type: Option<String>,
        #[arg(long, default_value_t = 50)]
        limit: usize,
        #[arg(long)]
        json: bool,
        /// StateDb path (default ~/.gestalt/state.db)
        #[arg(long)]
        db: Option<String>,
    },

    /// Subscribe to live bus events via WebSocket
    Subscribe {
        /// WebSocket URL to connect to
        #[arg(long, default_value = "ws://127.0.0.1:8081/ws")]
        url: String,

        /// Filter by agent name
        #[arg(long)]
        agent: Option<String>,

        /// Filter by event type
        #[arg(long)]
        event_type: Option<String>,

        /// Output raw JSON instead of colored pretty output
        #[arg(long)]
        json: bool,
    },

    /// Replay unsynced bus events to Xavier (cursor sweep after outage)
    Replay {
        /// Filter events by project name (e.g. gara-g, hosteler-ia, xavier, OrionHealth)
        #[arg(long)]
        project: Option<String>,

        /// Filter events created within the last duration (e.g. 30s, 10m, 1h, 2d)
        #[arg(long)]
        since: Option<String>,

        /// Only replay events newer than this sequence number
        #[arg(long)]
        after_seq: Option<i64>,

        /// Output matched events in JSON format
        #[arg(long)]
        json: bool,

        /// Dry run: report what would be re-sunk without writing
        #[arg(long)]
        dry_run: bool,
    },

    /// Prune/retention of old event bus events (90 days window + archive Xavier)
    Prune {
        /// Cutoff in days (default 90)
        #[arg(long, default_value_t = 90)]
        days: u64,

        /// Archive pruned events to Xavier before deletion
        #[arg(long)]
        archive: bool,

        /// Dry run simulation (report count + oldest/newest affected, delete nothing)
        #[arg(long)]
        dry_run: bool,

        /// StateDb path (default ~/.gestalt/state.db)
        #[arg(long)]
        db: Option<String>,
    },
}

#[derive(Subcommand, Debug, Clone)]
pub enum ObserveAction {
    /// Install telemetry observation hooks for all discovered agents
    InstallHooks {
        /// Dry run without writing config files
        #[arg(long)]
        dry_run: bool,
    },
    /// Tail native CLI-agent session logs (read-only) and forward events to the Event Bus
    Collect {
        /// Run a single collection pass and exit
        #[arg(long)]
        once: bool,

        /// Override bus_url from .gestalt/collectors.toml
        #[arg(long)]
        bus_url: Option<String>,

        /// Collector profile: "legacy" (log tail) or "windows-sqlite" (SQLite + outbox)
        #[arg(long, default_value = "legacy")]
        profile: String,

        /// Override local ShadowStore state DB path (windows-sqlite profile)
        #[arg(long)]
        state_db: Option<PathBuf>,
    },
}

#[derive(Subcommand, Debug, Clone)]
pub enum InsightsAction {
    /// List pending insights (or all with --all)
    List {
        #[arg(long)]
        json: bool,
        #[arg(long)]
        all: bool,
    },
    /// Approve an insight and promote it to the Event Bus
    Approve {
        id: String,
        #[arg(long)]
        note: Option<String>,
        #[arg(long, default_value = "http://127.0.0.1:8081")]
        bus_url: String,
    },
    /// Reject an insight
    Reject {
        id: String,
        #[arg(long)]
        note: Option<String>,
    },
}

#[derive(Subcommand, Debug, Clone)]
pub enum QuotaAction {
    /// Show today's token consumption per provider against configured budgets
    Status {
        /// Emit JSON instead of a compact table
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand, Debug, Clone)]
pub enum ThinkingAction {
    /// List recent insights from Xavier
    List {
        /// Only list recent insights
        #[arg(long)]
        recent: bool,

        /// Max number of insights to retrieve
        #[arg(long, default_value_t = 5)]
        limit: usize,
    },
    /// Approve an insight and promote it to a decision
    Approve {
        /// The ID of the insight to approve
        #[arg(long)]
        id: String,

        /// Custom decision path under gestalt/decisions/<slug>
        #[arg(long)]
        path: Option<String>,

        /// Dry run: show what would be done without writing
        #[arg(long)]
        dry_run: bool,
    },
}

#[derive(Subcommand, Debug)]
enum XavierAction {
    /// Search Xavier for context (PRE phase)
    Search {
        query: String,
        #[arg(short, long, default_value_t = 5)]
        limit: usize,
    },
    /// Index content in Xavier (POST phase)
    Add {
        content: String,
        #[arg(short, long)]
        path: String,
        #[arg(short, long, default_value = "execution")]
        kind: String,
    },
    /// Full PRE → EXEC → POST cycle with VFS isolation
    Cycle {
        task: String,
        #[arg(short, long)]
        agent: Option<String>,
        /// Base directory for VFS overlay (real files)
        #[arg(long)]
        vfs_dir: Option<String>,
        /// Overlay directory for isolated changes
        #[arg(long)]
        overlay_dir: Option<String>,
    },
    /// Show Xavier stats / health
    Stats,
}

fn current_time() -> String {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    format!("{}", now)
}

fn load_tasks(db_path: &str) -> HashMap<String, Task> {
    let path = PathBuf::from(db_path);
    if path.exists() {
        if let Ok(content) = fs::read_to_string(&path) {
            if let Ok(tasks) = serde_json::from_str(&content) {
                return tasks;
            }
        }
    }
    HashMap::new()
}

fn save_tasks(db_path: &str, tasks: &HashMap<String, Task>) -> Result<(), String> {
    let content = serde_json::to_string_pretty(tasks).map_err(|e| e.to_string())?;
    fs::write(db_path, content).map_err(|e| e.to_string())
}

fn build_http_client() -> Result<reqwest::blocking::Client, String> {
    // Created inside spawn_blocking to avoid nesting tokio runtimes
    reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(20))
        .build()
        .map_err(|e| e.to_string())
}

fn call_mcp(
    client: &reqwest::blocking::Client,
    url: &str,
    tool: &str,
    args: serde_json::Value,
) -> Result<serde_json::Value, String> {
    let payload = json!({
        "jsonrpc": "2.0",
        "method": "tools/call",
        "params": {
            "name": tool,
            "arguments": args
        },
        "id": 1
    });

    let response = client
        .post(format!("{}/mcp", url))
        .json(&payload)
        .send()
        .map_err(|e| e.to_string())?;

    response.json().map_err(|e| e.to_string())
}

/// Legacy `gestalt swarm` is a deprecated stub that never executed real
/// agents. It must fail loudly instead of printing a fake `Status: SUCCESS`.
const SWARM_DEPRECATED_MESSAGE: &str =
    "gestalt swarm está deprecado y no ejecuta agentes reales; usa 'gestalt run' o 'scripts/swarm_bridge.py'.";

fn legacy_swarm_result() -> anyhow::Result<()> {
    anyhow::bail!(SWARM_DEPRECATED_MESSAGE)
}

fn warn_deprecated_legacy_command(command: &str, guidance: &str) {
    eprintln!(
        "⚠️  Deprecated: 'gestalt {command}' is a legacy command hidden from top-level help. {guidance}"
    );
}

/// Wait for a spawned child process, or stop it when a shutdown is requested.
///
/// Returns `Some(status)` when the child exited on its own, and `None` when we
/// killed it because the CLI is shutting down (keeps the child from outliving
/// its parent and squatting on a port).
async fn wait_for_child_or_shutdown(
    child: &mut tokio::process::Child,
    shutdown: &shutdown::ShutdownCoordinator,
    label: &str,
) -> std::io::Result<Option<std::process::ExitStatus>> {
    tokio::select! {
        biased;
        _ = shutdown.wait_for_shutdown() => {
            eprintln!("⚠️  Shutdown requested — stopping {label}");
            let _ = child.start_kill();
            let _ = child.wait().await;
            Ok(None)
        },
        status = child.wait() => status.map(Some),
    }
}

#[cfg(test)]
#[allow(clippy::items_after_test_module)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_adapter_registry_and_execution() {
        let registry = AdapterRegistry::new();

        let adapter = Arc::new(ExternalCliAdapter::new(
            "echo-adapter".to_string(),
            "echo".to_string(),
            vec!["hello world".to_string()],
            HashMap::new(),
            vec![],
            Duration::from_secs(5),
        ));

        registry.register(adapter.clone());

        let retrieved = registry.get("echo-adapter").unwrap();
        assert_eq!(retrieved.id(), "echo-adapter");
        assert_eq!(retrieved.command(), "echo");
        assert_eq!(retrieved.args(), &["hello world".to_string()]);

        let output = retrieved.execute().await.unwrap();
        assert!(output.stdout.contains("hello world"));
        assert_eq!(output.exit_code, Some(0));

        let unregistered = registry.unregister("echo-adapter").unwrap();
        assert_eq!(unregistered.id(), "echo-adapter");
        assert!(registry.get("echo-adapter").is_none());
    }

    #[tokio::test]
    async fn test_adapter_timeout() {
        // Sleep command will run for 10 seconds, but timeout is 1 second
        let adapter = ExternalCliAdapter::new(
            "sleep-adapter".to_string(),
            "sleep".to_string(),
            vec!["10".to_string()],
            HashMap::new(),
            vec![],
            Duration::from_millis(500),
        );

        let result = adapter.execute().await;
        assert!(result.is_err());
        assert_eq!(result.unwrap_err(), "Timeout reached during execution");
    }

    #[test]
    fn legacy_swarm_returns_explicit_deprecation_error() {
        let err = legacy_swarm_result().expect_err("gestalt swarm must not return Ok");
        let message = err.to_string();
        assert!(message.contains("deprecado"));
        assert!(message.contains("no ejecuta agentes reales"));
        assert!(message.contains("gestalt run"));
        assert!(message.contains("scripts/swarm_bridge.py"));
        assert!(!message.contains("Status: SUCCESS"));
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    // Graceful shutdown: SIGINT/SIGTERM flip the shared coordinator, long-running
    // commands observe it, and `finalize_shutdown` drains + reports before exit.
    let shutdown = shutdown::global();
    shutdown::spawn_signal_listener(shutdown);

    let config = CliConfig::load().unwrap_or_default();
    let args = Args::parse();

    // Initialize logging
    let level = if args.verbose {
        "debug"
    } else {
        &config.logging.level
    };
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new(level));

    if config.logging.format == "json" {
        tracing_subscriber::registry()
            .with(fmt::layer().json().with_writer(std::io::stderr))
            .with(filter)
            .init();
    } else {
        tracing_subscriber::registry()
            .with(fmt::layer().with_writer(std::io::stderr))
            .with(filter)
            .init();
    }

    let has_explicit_url = args.url.is_some();
    let url = args.url.unwrap_or_else(|| config.mcp.server_url.clone());
    let default_db = "tasks.json";

    let xavier_url = std::env::var("XAVIER_URL").unwrap_or_else(|_| "http://127.0.0.1:8006".into());

    info!("Gestalt CLI starting with URL: {}", url);

    // Create blocking HTTP client inside spawn_blocking to avoid nested tokio runtime
    let http_client = tokio::task::spawn_blocking(build_http_client)
        .await
        .map_err(std::io::Error::other)??;

    match args.command {
        Commands::Acp { action } => match action {
            AcpAction::Serve { stdio, port } => {
                crate::commands::acp_serve::serve(stdio, port, shutdown).await?;
            },
        },

        Commands::Mcp { action } => match action {
            McpAction::Serve {
                host,
                port,
                transport,
            } => {
                crate::bus::validate_bind_host_and_token(&host)?;
                info!("Starting standalone MCP Server on {}:{}", host, port);
                println!(
                    "🚀 Starting Standalone MCP Server on {}:{} ({})",
                    host, port, transport
                );

                info!("Building gestalt_mcp...");
                println!("🔨 Building gestalt_mcp...");

                let build_status = tokio::process::Command::new("cargo")
                    .args(["build", "-p", "gestalt_mcp"])
                    .status()
                    .await?;

                if !build_status.success() {
                    error!("Failed to build gestalt_mcp");
                    std::process::exit(1);
                }

                info!("Starting MCP Server...");

                let mut child = tokio::process::Command::new("./target/debug/gestalt_mcp")
                    .arg("--transport")
                    .arg(transport)
                    .arg("--bind")
                    .arg(format!("{}:{}", host, port))
                    .spawn()?;

                match wait_for_child_or_shutdown(&mut child, shutdown, "standalone MCP server")
                    .await?
                {
                    Some(status) => std::process::exit(status.code().unwrap_or(0)),
                    None => {
                        shutdown.record_cancelled(1);
                    },
                }
            },
        },

        Commands::Serve { host, port } => {
            warn_deprecated_legacy_command("serve", "Use 'gestalt mcp serve' instead.");
            crate::bus::validate_bind_host_and_token(&host)?;
            info!("Starting MCP Server on {}:{}", host, port);
            println!("🚀 Starting Gestalt MCP Server on {}:{}", host, port);
            println!("📍 URL: http://{}:{}", host, port);
            println!();

            // Build gestalt_mcp first, then run the binary directly (avoids blocking runtime panic)
            info!("Building gestalt_mcp...");
            println!("🔨 Building gestalt_mcp...");

            let build_status = tokio::process::Command::new("cargo")
                .args(["build", "-p", "gestalt_mcp"])
                .status()
                .await?;

            if !build_status.success() {
                error!("Failed to build gestalt_mcp");
                std::process::exit(1);
            }

            info!("Starting MCP Server...");

            let mut child = tokio::process::Command::new("./target/debug/gestalt_mcp")
                .args(["--transport", "http"])
                .spawn()?;

            match wait_for_child_or_shutdown(&mut child, shutdown, "MCP server").await? {
                Some(status) => std::process::exit(status.code().unwrap_or(0)),
                None => {
                    shutdown.record_cancelled(1);
                },
            }
        },

        Commands::Status { json } => {
            if has_explicit_url {
                let test_url = format!("{}/tools", url.trim_end_matches('/'));
                let client = http_client.clone();
                let resp = tokio::task::spawn_blocking(move || client.get(&test_url).send()).await;
                match resp {
                    Ok(Ok(r)) if r.status().is_success() => {},
                    _ => {
                        eprintln!("❌ Target server is offline at {}", url);
                        std::process::exit(1);
                    },
                }
            }
            crate::commands::status_tui::run_status(json).await?;
        },

        Commands::Doctor => {
            crate::commands::doctor::run_doctor().await;
        },

        Commands::Tools => {
            warn_deprecated_legacy_command(
                "tools",
                "Use Zero-MCP CLI subcommands (run `gestalt --help`).",
            );
            let tools_url = format!("{}/tools", url);
            let client = http_client.clone();
            let response =
                tokio::task::spawn_blocking(move || client.get(&tools_url).send()).await??;

            let tools: Vec<serde_json::Value> = response.json().map_err(|e| e.to_string())?;

            println!("📋 Available Tools ({}):", tools.len());
            for tool in tools {
                let name = tool.get("name").and_then(|v| v.as_str()).unwrap_or("?");
                let desc = tool
                    .get("description")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                println!("  • {}: {}", name, desc);
            }
        },

        Commands::Exec { tool, args } => {
            warn_deprecated_legacy_command(
                "exec",
                "Use Zero-MCP CLI subcommands or `gestalt agent exec` instead.",
            );
            info!("Executing tool: {}", tool);
            let args_json: serde_json::Value = serde_json::from_str(&args).unwrap_or(json!({}));

            let url_clone = url.clone();
            let tool_clone = tool.clone();
            let client = http_client.clone();
            let result = tokio::task::spawn_blocking(move || {
                call_mcp(&client, &url_clone, &tool_clone, args_json)
            })
            .await?;

            match result {
                Ok(result) => {
                    info!("Tool {} executed successfully", tool);
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&result).expect("Failed to serialize result")
                    );
                },
                Err(e) => {
                    error!("Failed to execute tool {}: {}", tool, e);
                    return Err(e.into());
                },
            }
        },

        Commands::TaskCreate {
            id,
            name,
            description,
            db,
        } => {
            warn_deprecated_legacy_command(
                "task-create",
                "Legacy local task store; prefer `gestalt run` or `gestalt bus push`.",
            );
            let db_path = db.unwrap_or_else(|| default_db.to_string());
            info!("Creating task {} in database {}", id, db_path);
            let mut tasks = load_tasks(&db_path);

            let task = Task {
                id: id.clone(),
                name: name.clone(),
                status: "pending".to_string(),
                created_at: current_time(),
                result: description,
            };

            tasks.insert(id.clone(), task);
            save_tasks(&db_path, &tasks)?;

            info!("Task {} created successfully", id);
            println!("✅ Task created: {} ({})", name, id);
        },

        Commands::TaskList { status, db } => {
            warn_deprecated_legacy_command(
                "task-list",
                "Legacy local task store; prefer `gestalt bus events`.",
            );
            let db_path = db.unwrap_or_else(|| default_db.to_string());
            let tasks = load_tasks(&db_path);

            let mut task_list: Vec<&Task> = tasks.values().collect();
            task_list.sort_by(|a, b| b.created_at.cmp(&a.created_at));

            if let Some(ref s) = status {
                task_list.retain(|t| t.status == *s);
            }

            println!("📋 Tasks ({}):", task_list.len());
            for task in task_list {
                let status_icon = match task.status.as_str() {
                    "completed" => "✅",
                    "running" => "🔄",
                    "failed" => "❌",
                    _ => "⏳",
                };
                println!(
                    "  {} [{}] {} - {}",
                    status_icon, task.status, task.id, task.name
                );
            }
        },

        Commands::TaskStatus { id, db } => {
            warn_deprecated_legacy_command(
                "task-status",
                "Legacy local task store; prefer `gestalt status` or `gestalt bus events`.",
            );
            let db_path = db.unwrap_or_else(|| default_db.to_string());
            let tasks = load_tasks(&db_path);

            match tasks.get(&id) {
                Some(task) => {
                    println!("📝 Task: {} ({})", task.name, task.id);
                    println!("   Status: {}", task.status);
                    println!("   Created: {}", task.created_at);
                    if let Some(ref result) = task.result {
                        println!("   Result: {}", result);
                    }
                },
                None => {
                    println!("❌ Task not found: {}", id);
                    std::process::exit(1);
                },
            }
        },

        Commands::Analyze { path } => {
            warn_deprecated_legacy_command(
                "analyze",
                "Legacy MCP file utility; use local CLI tools directly.",
            );
            let args = json!({ "path": path });
            let url_clone = url.clone();
            let client = http_client.clone();
            let result = tokio::task::spawn_blocking(move || {
                call_mcp(&client, &url_clone, "analyze_project", args)
            })
            .await??;

            if let Some(content) = result
                .get("result")
                .and_then(|r| r.get("content"))
                .and_then(|c| c.as_array())
                .and_then(|arr| arr.first())
                .and_then(|c| c.get("text"))
            {
                let text = content.as_str().unwrap_or("");
                if let Ok(analysis) = serde_json::from_str::<serde_json::Value>(text) {
                    if let Some(total) = analysis.get("total_files").and_then(|v| v.as_u64()) {
                        println!("📊 Project: {} files", total);
                    }
                    if let Some(files) = analysis.get("main_files").and_then(|v| v.as_array()) {
                        println!("   Main files: {}", files.len());
                    }
                }
            }
        },

        Commands::Search { pattern, path, ext } => {
            warn_deprecated_legacy_command(
                "search",
                "Legacy MCP file utility; use `rg` or `gestalt xavier search` instead.",
            );
            let args = json!({
                "pattern": pattern,
                "path": path,
                "extensions": ext
            });
            let url_clone = url.clone();
            let client = http_client.clone();
            let result = tokio::task::spawn_blocking(move || {
                call_mcp(&client, &url_clone, "search_code", args)
            })
            .await??;

            if let Some(content) = result
                .get("result")
                .and_then(|r| r.get("content"))
                .and_then(|c| c.as_array())
                .and_then(|arr| arr.first())
                .and_then(|c| c.get("text"))
            {
                let text = content.as_str().unwrap_or("[]");
                if let Ok(results) = serde_json::from_str::<Vec<serde_json::Value>>(text) {
                    println!("🔍 Found {} results:", results.len());
                    for r in results.iter().take(10) {
                        let file = r.get("file").and_then(|v| v.as_str()).unwrap_or("");
                        let line = r.get("line").and_then(|v| v.as_u64()).unwrap_or(0);
                        let content = r.get("content").and_then(|v| v.as_str()).unwrap_or("");
                        println!(
                            "  {}:{} - {}",
                            file,
                            line,
                            &content[..content.len().min(60)]
                        );
                    }
                }
            }
        },

        Commands::Git { subcommand, path } => {
            warn_deprecated_legacy_command("git", "Legacy MCP git wrapper; use `git` directly.");
            let tool = match subcommand.as_str() {
                "status" => "git_status",
                "log" => "git_log",
                "branch" => "git_status",
                _ => "git_status",
            };

            let args = json!({ "path": path });
            let url_clone = url.clone();
            let client = http_client.clone();
            let result =
                tokio::task::spawn_blocking(move || call_mcp(&client, &url_clone, tool, args))
                    .await??;

            if let Some(content) = result
                .get("result")
                .and_then(|r| r.get("content"))
                .and_then(|c| c.as_array())
                .and_then(|arr| arr.first())
                .and_then(|c| c.get("text"))
            {
                println!("{}", content.as_str().unwrap_or(""));
            }
        },

        Commands::Read { path, lines } => {
            warn_deprecated_legacy_command(
                "read",
                "Legacy MCP file utility; use standard shell tools directly.",
            );
            let args = json!({ "path": path, "lines": lines });
            let url_clone = url.clone();
            let client = http_client.clone();
            let result = tokio::task::spawn_blocking(move || {
                call_mcp(&client, &url_clone, "read_file", args)
            })
            .await??;

            if let Some(content) = result
                .get("result")
                .and_then(|r| r.get("content"))
                .and_then(|c| c.as_array())
                .and_then(|arr| arr.first())
                .and_then(|c| c.get("text"))
            {
                println!("{}", content.as_str().unwrap_or(""));
            }
        },

        Commands::Tree { path, depth } => {
            warn_deprecated_legacy_command(
                "tree",
                "Legacy MCP file utility; use standard shell tools directly.",
            );
            let args = json!({ "path": path, "depth": depth });
            let url_clone = url.clone();
            let client = http_client.clone();
            let result = tokio::task::spawn_blocking(move || {
                call_mcp(&client, &url_clone, "file_tree", args)
            })
            .await??;

            if let Some(content) = result
                .get("result")
                .and_then(|r| r.get("content"))
                .and_then(|c| c.as_array())
                .and_then(|arr| arr.first())
                .and_then(|c| c.get("text"))
            {
                let text = content.as_str().unwrap_or("[]");
                if let Ok(tree) = serde_json::from_str::<Vec<serde_json::Value>>(text) {
                    for t in tree.iter().take(30) {
                        let depth = t.get("depth").and_then(|v| v.as_u64()).unwrap_or(0);
                        let name = t.get("name").and_then(|v| v.as_str()).unwrap_or("");
                        println!("{}{}", "  ".repeat(depth as usize), name);
                    }
                }
            }
        },

        Commands::SysInfo => {
            warn_deprecated_legacy_command(
                "sys-info",
                "Legacy MCP utility; use `gestalt doctor` or `gestalt status` instead.",
            );
            let args = json!({});
            let url_clone = url.clone();
            let client = http_client.clone();
            let result = tokio::task::spawn_blocking(move || {
                call_mcp(&client, &url_clone, "system_info", args)
            })
            .await??;

            if let Some(content) = result
                .get("result")
                .and_then(|r| r.get("content"))
                .and_then(|c| c.as_array())
                .and_then(|arr| arr.first())
                .and_then(|c| c.get("text"))
            {
                let text = content.as_str().unwrap_or("{}");
                if let Ok(info) = serde_json::from_str::<serde_json::Value>(text) {
                    println!("💻 System Info:");
                    if let Some(os) = info.get("os").and_then(|v| v.as_str()) {
                        println!("   OS: {}", os);
                    }
                    if let Some(arch) = info.get("arch").and_then(|v| v.as_str()) {
                        println!("   Arch: {}", arch);
                    }
                    if let Some(cwd) = info.get("cwd").and_then(|v| v.as_str()) {
                        println!("   CWD: {}", cwd);
                    }
                }
            }
        },

        Commands::Repl => {
            warn_deprecated_legacy_command(
                "repl",
                "Legacy interactive REPL; invoke `gestalt` subcommands directly.",
            );
            info!("Starting interactive REPL");
            let mut repl = InteractiveRepl::with_handler(EchoHandler)?;
            repl.run().await?;
        },

        Commands::Swarm { .. } => {
            if let Err(err) = legacy_swarm_result() {
                eprintln!("❌ {err}");
                std::process::exit(1);
            }
        },

        Commands::Run {
            task,
            agents,
            base_ref,
            integration_branch,
            push,
            pr,
            pr_draft,
            max_parallel,
            timeout,
            json,
            telemetry_json,
            telemetry_out,
        } => {
            let wants_pr = pr || pr_draft;
            let wants_push = push || wants_pr;
            info!(
                "Starting Gestalt Router run: task='{}', agents={}, max_parallel={}, timeout={}s",
                task,
                agents.len(),
                max_parallel,
                timeout
            );

            println!("🚀 Gestalt Router Run");
            println!("   Task: {}", task);
            println!("   Agents: {}", agents.len());
            println!("   Base ref: {}", base_ref);
            if let Some(ref br) = integration_branch {
                println!("   Integration branch: {}", br);
            }
            println!("   Max parallel: {}", max_parallel);
            println!("   Timeout: {}s", timeout);
            println!();

            // 1. Create SubprocessRunner with the configured timeout
            let timeout_dur = std::time::Duration::from_secs(timeout);
            let runner = SubprocessRunner::new(timeout_dur);

            // 4. Build AgentSpecs from the CLI agent commands
            let agent_specs: Vec<AgentSpec> = agents
                .iter()
                .enumerate()
                .map(|(idx, cmd)| {
                    let parts: Vec<&str> = cmd.split_whitespace().collect();
                    let command = parts
                        .first()
                        .map(|s| s.to_string())
                        .unwrap_or_else(|| cmd.clone());
                    let args: Vec<String> = parts[1..].iter().map(|s| s.to_string()).collect();
                    AgentSpec {
                        id: format!("agent-{}", idx),
                        command,
                        args,
                        allowed_paths: None,
                        env: None,
                        capabilities: Vec::new(),
                    }
                })
                .collect();

            // Save agent count before moving into RunSpec
            let agent_count = agent_specs.len();

            // 5. Build the RunSpec from CLI arguments
            let spec = RunSpec {
                base_ref: base_ref.clone(),
                task: task.clone(),
                agents: agent_specs.clone(),
                max_parallel,
                timeout,
                push: wants_push,
                integration_branch: integration_branch.clone(),
            };

            // 6. Create Router with StateDb, MemState, XavierClient and execute
            let xavier_client = XavierClient::from_env();

            // Initialize local BM25 search engine for offline context retrieval
            let search_index_path = home::home_dir()
                .unwrap_or_else(|| PathBuf::from("."))
                .join(".gestalt")
                .join("search_index");
            let search_engine =
                match gestalt_search::TantivySearchEngine::new(&search_index_path, 1) {
                    Ok(engine) => {
                        tracing::info!(
                            "Local BM25 search engine ready at {}",
                            search_index_path.display()
                        );
                        Some(Arc::new(engine)
                            as Arc<
                                dyn gestalt_core::ports::outbound::search::LocalSearchEngine,
                            >)
                    },
                    Err(e) => {
                        tracing::warn!("Failed to initialize local BM25 search: {}", e);
                        None
                    },
                };

            // Initialize state backends
            let state_db_path = std::env::var("GESTALT_STATE_DB")
                .ok()
                .filter(|v| !v.trim().is_empty())
                .map(PathBuf::from)
                .unwrap_or_else(|| {
                    home::home_dir()
                        .unwrap_or_else(|| PathBuf::from("."))
                        .join(".gestalt")
                        .join("state.db")
                });
            let state_db =
                Arc::new(StateDb::open(&state_db_path).expect("Failed to open state database"));
            let mem_state = MemState::new();

            let mut router = Router::new(
                None, // VFS mode — Router creates WorktreeManager internally
                std::sync::Arc::new(runner),
                Arc::clone(&state_db),
                mem_state,
                None, // EventLog is now integrated via StateDbEventLog
                None, // WebSocket port — set Some(3001) to enable live events
            )
            .with_xavier(xavier_client);
            if let Some(engine) = search_engine {
                router = router.with_search_engine(engine);
            }
            println!("⚙️  Executing run...");

            // The router future owns the agent subprocesses and the worktrees;
            // dropping it on shutdown aborts the in-flight agents.
            let telemetry_started = chrono::Utc::now();
            let run_guard = shutdown.register_task("router-run");
            let run_outcome = tokio::select! {
                biased;
                _ = shutdown.wait_for_shutdown() => None,
                result = router.execute(spec) => Some(result),
            };

            match run_outcome {
                // Shutdown wins: the future was dropped, so every in-flight
                // agent is cancelled instead of being left half-run.
                None => {
                    shutdown.record_cancelled(agent_count);
                    eprintln!(
                        "⚠️  Shutdown requested — cancelled {} in-flight agent run(s)",
                        agent_count
                    );
                    // Best-effort finalization: persist a terminal outcome and
                    // remove worktrees so no `Running` record or worktree is
                    // left behind. Failures must not panic or hang shutdown.
                    let _ = router.cancel_current_run().await;
                    drop(run_guard);
                },
                Some(Ok(report)) => {
                    if telemetry_json || telemetry_out.is_some() {
                        let rec =
                            commands::telemetry::record_from_report(&report, telemetry_started);
                        commands::telemetry::emit(&rec, telemetry_out.as_deref())?;
                    }
                    println!();
                    println!("📊 Run Report:");
                    println!("   Run ID: {}", report.run_id);
                    println!("   Success: {}", report.success);
                    println!("   Agents: {}", report.agents.len());
                    println!("   Merged branches: {}", report.merged_branches.len());
                    println!("   Conflicts: {}", report.conflicts.len());
                    println!("   Events log: {}", report.events_path);
                    println!();

                    // Print individual agent results
                    for agent in &report.agents {
                        let icon = match agent.state {
                            AgentState::Success => "✅",
                            AgentState::NoChanges => "⏭️",
                            AgentState::Timeout => "⏰",
                            AgentState::Crashed => "💥",
                            AgentState::Quarantined => "⚠️",
                            AgentState::Pending => "⏳",
                            AgentState::Running => "🔄",
                        };
                        println!("   {} [{}] {:?}", icon, agent.agent_id, agent.state);
                        if let Some(ref err) = agent.error {
                            println!("      Error: {}", err);
                        }
                        if let Some(ref out) = agent.output {
                            if !out.is_empty() {
                                println!("      Output: {}...", &out[..out.len().min(200)]);
                            }
                        }
                        if !agent.changed_files.is_empty() {
                            println!("      Changed files: {}", agent.changed_files.len());
                        }
                        println!("      Duration: {}ms", agent.duration_ms);
                    }

                    // Print conflicts if any
                    if !report.conflicts.is_empty() {
                        println!();
                        println!("   ⚠️  Conflicts:");
                        for conflict in &report.conflicts {
                            println!("      - {}: {}", conflict.agent_id, conflict.path);
                        }
                    }

                    if json {
                        println!();
                        println!("{}", serde_json::to_string_pretty(&report)?);
                    }

                    if wants_push || wants_pr {
                        let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
                        if !report.conflicts.is_empty() {
                            eprintln!(
                                "❌ Refusing to push or open a pull request: {} unresolved merge conflict(s).",
                                report.conflicts.len()
                            );
                            for c in &report.conflicts {
                                eprintln!("   - [{}] {}", c.agent_id, c.path);
                            }
                            let preserved: Vec<String> = report
                                .agents
                                .iter()
                                .map(|a| {
                                    a.branch.clone().unwrap_or_else(|| {
                                        format!("gestalt/{}/{}", report.run_id, a.agent_id)
                                    })
                                })
                                .collect();
                            if !preserved.is_empty() {
                                eprintln!("   Preserved agent branches:");
                                for br in preserved {
                                    eprintln!("   - {br}");
                                }
                            }
                            run_guard.finish();
                            std::process::exit(1);
                        }

                        if wants_pr {
                            match state_db.get_run(&report.run_id.to_string()) {
                                Ok(Some(run_rec)) => {
                                    let repo_dir = gestalt_router::git_review::effective_repo_dir(
                                        &run_rec, &cwd,
                                    );
                                    match gestalt_router::git_review::push_and_create_pr(
                                        &state_db,
                                        &run_rec,
                                        &repo_dir,
                                        None,
                                        Some(&base_ref),
                                        pr_draft,
                                    ) {
                                        Ok(res) => {
                                            println!();
                                            println!("🔗 Pull Request: {}", res.pr_url);
                                        },
                                        Err(e) => {
                                            eprintln!("❌ Failed to create pull request: {e}");
                                            run_guard.finish();
                                            std::process::exit(1);
                                        },
                                    }
                                },
                                Ok(None) => {
                                    eprintln!(
                                        "❌ Run {} was not found in StateDb after completion",
                                        report.run_id
                                    );
                                    run_guard.finish();
                                    std::process::exit(1);
                                },
                                Err(e) => {
                                    eprintln!("❌ Failed to load run from StateDb: {e}");
                                    run_guard.finish();
                                    std::process::exit(1);
                                },
                            }
                        } else if wants_push {
                            match integration_branch.as_deref() {
                                Some(branch) => {
                                    if let Err(e) =
                                        gestalt_router::git_review::push_integration_branch(
                                            &cwd, branch,
                                        )
                                    {
                                        eprintln!("❌ Failed to push integration branch: {e}");
                                        run_guard.finish();
                                        std::process::exit(1);
                                    }
                                    println!();
                                    println!("🚀 Pushed integration branch: {branch}");
                                },
                                None => {
                                    eprintln!(
                                        "❌ Refusing to push without --integration-branch (will not push directly to default branch)."
                                    );
                                    run_guard.finish();
                                    std::process::exit(1);
                                },
                            }
                        }
                    }

                    run_guard.finish();
                },
                Some(Err(e)) => {
                    error!("Router execution failed: {}", e);
                    eprintln!("❌ Router execution failed: {}", e);
                    std::process::exit(1);
                },
            }
        },

        Commands::Diff {
            run_id,
            stat,
            agent,
        } => {
            let state_db_path = std::env::var("GESTALT_STATE_DB")
                .ok()
                .filter(|v| !v.trim().is_empty())
                .map(PathBuf::from)
                .unwrap_or_else(|| {
                    home::home_dir()
                        .unwrap_or_else(|| PathBuf::from("."))
                        .join(".gestalt")
                        .join("state.db")
                });
            let state_db = StateDb::open(&state_db_path)?;
            let run = match state_db.resolve_run(&run_id)? {
                Some(r) => r,
                None => {
                    eprintln!("❌ Run '{run_id}' not found in {}", state_db_path.display());
                    std::process::exit(1);
                },
            };
            let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
            let repo_dir = gestalt_router::git_review::effective_repo_dir(&run, &cwd);
            let (base, target, filters) = match gestalt_router::git_review::resolve_run_diff_refs(
                &run,
                agent.as_deref(),
                &repo_dir,
            ) {
                Ok(resolved) => resolved,
                Err(e) => {
                    eprintln!("❌ {e}");
                    std::process::exit(1);
                },
            };
            match gestalt_router::git_review::run_git_diff_raw(
                &repo_dir, &base, &target, stat, &filters,
            ) {
                Ok(diff_text) => {
                    print!("{diff_text}");
                },
                Err(e) => {
                    eprintln!("❌ {e}");
                    std::process::exit(1);
                },
            }
        },

        Commands::Pr { action } => match action {
            PrAction::Create {
                run_id,
                title,
                base,
                draft,
            } => {
                let state_db_path = std::env::var("GESTALT_STATE_DB")
                    .ok()
                    .filter(|v| !v.trim().is_empty())
                    .map(PathBuf::from)
                    .unwrap_or_else(|| {
                        home::home_dir()
                            .unwrap_or_else(|| PathBuf::from("."))
                            .join(".gestalt")
                            .join("state.db")
                    });
                let state_db = StateDb::open(&state_db_path)?;
                let run = match state_db.resolve_run(&run_id)? {
                    Some(r) => r,
                    None => {
                        eprintln!("❌ Run '{run_id}' not found in {}", state_db_path.display());
                        std::process::exit(1);
                    },
                };
                let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
                let repo_dir = gestalt_router::git_review::effective_repo_dir(&run, &cwd);
                match gestalt_router::git_review::push_and_create_pr(
                    &state_db,
                    &run,
                    &repo_dir,
                    title.as_deref(),
                    base.as_deref(),
                    draft,
                ) {
                    Ok(res) => {
                        println!("{}", res.pr_url);
                    },
                    Err(gestalt_router::git_review::ReviewError::MergeConflicts {
                        conflicts,
                        preserved_branches,
                    }) => {
                        eprintln!(
                            "❌ Refusing to push or open a pull request: {} unresolved merge conflict(s).",
                            conflicts.len()
                        );
                        for c in conflicts {
                            eprintln!("   - [{}] {}", c.agent_id, c.path);
                        }
                        if !preserved_branches.is_empty() {
                            eprintln!("   Preserved agent branches:");
                            for br in preserved_branches {
                                eprintln!("   - {br}");
                            }
                        }
                        std::process::exit(1);
                    },
                    Err(e) => {
                        eprintln!("❌ {e}");
                        std::process::exit(1);
                    },
                }
            },
        },

        Commands::Xavier { action } => {
            match action {
                XavierAction::Search { query, limit } => {
                    let client = reqwest::Client::new();
                    let resp = client
                        .post(format!("{}/v1/memories/search", xavier_url))
                        .json(&serde_json::json!({"query": query, "limit": limit}))
                        .send()
                        .await?;
                    let body: serde_json::Value = resp.json().await?;
                    let empty_results = vec![];
                    let results = body["results"].as_array().unwrap_or(&empty_results);
                    println!("Xavier Search ({} results):", results.len());
                    for (i, r) in results.iter().enumerate() {
                        let mem = r["memory"].as_str().unwrap_or("");
                        let kind = r["metadata"]["kind"].as_str().unwrap_or("?");
                        let first_line = mem.lines().next().unwrap_or("");
                        let preview = first_line.get(0..80.min(first_line.len())).unwrap_or("");
                        println!(" {}. [{}] {}", i + 1, kind, preview);
                    }
                },
                XavierAction::Add {
                    content,
                    path,
                    kind,
                } => {
                    let client = reqwest::Client::new();
                    let resp = client
                        .post(format!("{}/v1/memories", xavier_url))
                        .json(&serde_json::json!({"content": content, "path": path, "kind": kind}))
                        .send()
                        .await?;
                    let body: serde_json::Value = resp.json().await?;
                    println!("Archived: {}", body["id"].as_str().unwrap_or("ok"));
                },
                XavierAction::Stats => {
                    let client = reqwest::Client::new();
                    let resp = client
                        .post(format!("{}/v1/memories/search", xavier_url))
                        .json(&serde_json::json!({"query": "", "limit": 0}))
                        .send()
                        .await?;
                    let body: serde_json::Value = resp.json().await?;
                    let count = body["results"].as_array().map(|a| a.len()).unwrap_or(0);
                    println!("Xavier: {} memories found", count);
                },
                XavierAction::Cycle {
                    task,
                    agent,
                    vfs_dir,
                    overlay_dir,
                } => {
                    // ── VFS Isolation ──
                    let use_vfs_overlay = vfs_dir.is_some() && overlay_dir.is_some();
                    let _vfs = std::sync::Arc::new(agent_wrapper::InMemoryVfs::new());
                    info!("VFS isolation created for Cycle task: {}", task);

                    // ── VFS Overlay Preparation ──
                    if use_vfs_overlay {
                        let src = vfs_dir.as_ref().unwrap();
                        let dst = overlay_dir.as_ref().unwrap();
                        let src_path = Path::new(src);
                        let dst_path = Path::new(dst);

                        if !src_path.exists() {
                            eprintln!("❌ VFS directory does not exist: {}", src);
                            std::process::exit(1);
                        }

                        if dst_path.exists() {
                            std::fs::remove_dir_all(dst_path)
                                .map_err(|e| format!("Failed to remove existing overlay: {}", e))?;
                        }

                        info!("Copying VFS base '{}' to overlay '{}'", src, dst);
                        println!("📁 Copying '{}' → '{}'", src, dst);
                        let cp_status = std::process::Command::new("cp")
                            .args(["-a", src, dst])
                            .status()
                            .map_err(|e| format!("Failed to copy: {}", e))?;

                        if !cp_status.success() {
                            eprintln!("❌ Failed to copy VFS directory to overlay");
                            std::process::exit(1);
                        }
                        println!("✅ VFS overlay ready: {} → {}", src, dst);
                    }

                    // ── State: Pending ──
                    let mut state = AgentState::Pending;
                    println!("Cycle state: {:?}", state);

                    // ── PRE: Search Xavier ──
                    state = AgentState::Running;
                    println!("Cycle state: {:?} — PRE phase", state);

                    let client = reqwest::Client::new();
                    let resp = client
                        .post(format!("{}/v1/memories/search", xavier_url))
                        .json(&serde_json::json!({"query": &task, "limit": 3}))
                        .send()
                        .await?;
                    let search_body: serde_json::Value = resp.json().await?;
                    let empty_vec = vec![];
                    let search_results = search_body["results"].as_array().unwrap_or(&empty_vec);
                    let result_count = search_results.len();

                    // Build readable search context for archive
                    let mut search_context = String::new();
                    for (i, r) in search_results.iter().enumerate() {
                        let mem = r["memory"].as_str().unwrap_or("");
                        let kind = r["metadata"]["kind"].as_str().unwrap_or("?");
                        let preview = mem.lines().next().unwrap_or("");
                        search_context.push_str(&format!("  {}. [{}] {}\n", i + 1, kind, preview));
                    }
                    println!("PRE: {} results from Xavier", result_count);
                    if !search_context.is_empty() {
                        print!("Context:\n{}", search_context);
                    }

                    // ── GIT: Get context ──
                    let branch_output = std::process::Command::new("git")
                        .args(["rev-parse", "--abbrev-ref", "HEAD"])
                        .output();
                    let log_output = std::process::Command::new("git")
                        .args(["log", "--oneline", "-5"])
                        .output();

                    let mut git_context = String::new();
                    if let Ok(out) = &branch_output {
                        let branch = String::from_utf8_lossy(&out.stdout).trim().to_string();
                        println!("Branch: {}", branch);
                        git_context.push_str(&format!("Branch: {}\n", branch));
                    }
                    if let Ok(out) = &log_output {
                        let log = String::from_utf8_lossy(&out.stdout);
                        println!("Recent commits:\n{}", log);
                        git_context.push_str(&format!("Recent commits:\n{}", log));
                    }

                    // ── EXEC: Run agent with VFS + timeout ──
                    let mut agent_stdout = String::new();
                    let mut agent_stderr = String::new();
                    let mut agent_exit_status = String::new();
                    let mut agent_state = AgentState::Success;

                    if let Some(agent_cmd) = agent {
                        println!("Cycle state: {:?} — EXEC phase", state);

                        // Parse command into program + args (no sh -c)
                        let parts: Vec<&str> = agent_cmd.split_whitespace().collect();
                        let (program, args) = if parts.is_empty() {
                            (String::new(), vec![])
                        } else {
                            (
                                parts[0].to_string(),
                                parts[1..].iter().map(|s| s.to_string()).collect::<Vec<_>>(),
                            )
                        };

                        // Run with 300s timeout. `kill_on_drop` makes the
                        // sub-agent killable if a shutdown is requested.
                        let timeout_dur = Duration::from_secs(300);
                        let agent_overlay = overlay_dir.clone();
                        let agent_future = async move {
                            let mut cmd = tokio::process::Command::new(&program);
                            cmd.args(&args);
                            cmd.kill_on_drop(true);
                            if let Some(ref od) = agent_overlay {
                                cmd.current_dir(od);
                            }
                            cmd.output().await
                        };

                        let agent_outcome = tokio::select! {
                            biased;
                            _ = shutdown.wait_for_shutdown() => None,
                            result = tokio::time::timeout(timeout_dur, agent_future) => Some(result),
                        };

                        match agent_outcome {
                            None => {
                                shutdown.record_cancelled(1);
                                agent_state = AgentState::Crashed;
                                agent_stderr = "Agent cancelled by shutdown signal".to_string();
                                agent_exit_status = "cancelled".to_string();
                                eprintln!("⚠️  Agent subprocess cancelled by shutdown signal");
                            },
                            Some(Ok(Ok(output))) => {
                                let out_stdout = String::from_utf8_lossy(&output.stdout);
                                let out_stderr = String::from_utf8_lossy(&output.stderr);

                                agent_stdout = out_stdout.to_string();
                                agent_stderr = out_stderr.to_string();
                                agent_exit_status = format!("{}", output.status);

                                println!("Agent exit: {}", output.status);
                                if output.status.success() {
                                    agent_state = AgentState::Success;
                                } else {
                                    agent_state = AgentState::Crashed;
                                }

                                if !out_stdout.is_empty() {
                                    println!("stdout: {}", out_stdout);
                                }
                                if !out_stderr.is_empty() {
                                    println!("stderr: {}", out_stderr);
                                }
                            },
                            Some(Ok(Err(e))) => {
                                agent_state = AgentState::Crashed;
                                agent_stderr = format!("Agent subprocess error: {}", e);
                                agent_exit_status = "error".to_string();
                                eprintln!("Agent failed: {}", e);
                            },
                            Some(Err(_elapsed)) => {
                                agent_state = AgentState::Timeout;
                                agent_stderr = "Agent timed out after 300s".to_string();
                                agent_exit_status = "timeout".to_string();
                                eprintln!("Agent timed out after 300s");
                            },
                        }
                    }

                    // ── VFS Diff: Compare overlay vs base ──
                    let mut vfs_diff = String::new();
                    if use_vfs_overlay {
                        let src = vfs_dir.as_ref().unwrap();
                        let dst = overlay_dir.as_ref().unwrap();

                        match std::process::Command::new("diff")
                            .args(["-ruN", src, dst])
                            .output()
                        {
                            Ok(output) => {
                                if output.status.success() {
                                    vfs_diff = "No changes detected between VFS base and overlay"
                                        .to_string();
                                } else {
                                    let diff_text =
                                        String::from_utf8_lossy(&output.stdout).to_string();
                                    let truncated = if diff_text.len() > 10000 {
                                        format!(
                                            "{}...\n[diff truncated at 10000 chars]",
                                            &diff_text[..10000]
                                        )
                                    } else {
                                        diff_text
                                    };
                                    vfs_diff = truncated;
                                    println!(
                                        "📊 VFS Diff:\n{}",
                                        &vfs_diff[..vfs_diff.len().min(2000)]
                                    );
                                }
                            },
                            Err(e) => {
                                vfs_diff = format!("(diff command unavailable: {})", e);
                                eprintln!("⚠️ Could not compute VFS diff: {}", e);
                            },
                        }
                    }

                    state = agent_state;

                    // ── POST: Archive full content ──
                    println!("Cycle state: {:?} — POST phase", state);

                    let timestamp = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .unwrap()
                        .as_secs();

                    let archive_content = format!(
                        "Cycle: {}\n\n\
                         === PRE: Xavier Search ===\n\
                         Results found: {}\n\
                         {}\n\
                         === GIT Context ===\n\
                         {}\n\
                         === EXEC: Agent Output ===\n\
                         Exit: {}\n\
                         stdout:\n{}\n\
                         stderr:\n{}\n\
                         === VFS Diff ===\n\
                         {}\n\
                         === State ===\n\
                         {:?}\n",
                        task,
                        result_count,
                        search_context,
                        git_context,
                        agent_exit_status,
                        agent_stdout,
                        agent_stderr,
                        vfs_diff,
                        state,
                    );

                    let archive_body = serde_json::json!({
                        "content": archive_content,
                        "path": format!("gestalt/cycle/{}", timestamp),
                        "kind": "execution"
                    });

                    let archive_result = client
                        .post(format!("{}/v1/memories", xavier_url))
                        .json(&archive_body)
                        .send()
                        .await;

                    match archive_result {
                        Ok(resp) => {
                            let body: serde_json::Value = resp.json().await.unwrap_or_default();
                            println!(
                                "POST: archived (id={})",
                                body["id"].as_str().unwrap_or("ok")
                            );
                        },
                        Err(e) => {
                            eprintln!("POST archive failed: {}", e);
                        },
                    }

                    println!("Cycle complete — final state: {:?}", state);
                },
            }
        },

        Commands::Bus { action } => match action {
            BusAction::Serve { host, port, db } => {
                crate::bus::validate_bind_host_and_token(&host)?;
                // Drain HTTP connections on shutdown instead of dropping them.
                let serve_guard = shutdown.register_task("bus-serve");
                let bus_shutdown = shutdown.clone();
                let wait_for_stop = Box::pin(async move { bus_shutdown.wait_for_shutdown().await });
                task_api::serve_with_shutdown(&host, port, db.as_deref(), Some(wait_for_stop))
                    .await?;
                serve_guard.finish();
            },
            BusAction::Push {
                agent,
                event_type,
                summary,
                run_id,
                project,
                state,
                metadata,
            } => {
                let mut ev = gestalt_router::event_bus::BusEvent::new(agent, event_type, summary);
                if let Some(run_id) = run_id {
                    ev = ev.with_run_id(run_id);
                }
                if let Some(project) = project {
                    ev = ev.with_project(project);
                }
                if let Some(state) = state {
                    ev = ev.with_state(state);
                }
                if let Some(metadata) = metadata {
                    let parsed: serde_json::Value = serde_json::from_str(&metadata)
                        .map_err(|e| format!("Invalid --metadata JSON: {}", e))?;
                    ev = ev.with_metadata(parsed);
                }

                let db_path = home::home_dir()
                    .unwrap_or_else(|| PathBuf::from("."))
                    .join(".gestalt")
                    .join("state.db");
                let db = Arc::new(
                    StateDb::open(&db_path)
                        .map_err(|e| format!("Failed to open StateDb: {}", e))?,
                );
                let sink = std::env::var("XAVIER_TOKEN")
                    .ok()
                    .filter(|t| !t.is_empty())
                    .map(|_| gestalt_router::xavier_sink::XavierEventSink::from_env());

                let seq = gestalt_router::event_bus::handle_event(&db, &ev, sink.as_ref())
                    .await
                    .map_err(|e| format!("Failed to push event: {}", e))?;
                match seq {
                    Some(seq) => println!(
                        "✅ Event pushed (seq={}) agent={} type={}",
                        seq, ev.agent, ev.event_type
                    ),
                    None => println!(
                        "⏭️  Event deduplicated (identical event within window) agent={} type={}",
                        ev.agent, ev.event_type
                    ),
                }
            },

            BusAction::Events {
                project,
                instance,
                agent,
                event_type,
                limit,
                json,
                db,
            } => {
                commands::telemetry::bus_events(
                    db.as_deref(),
                    project.as_deref(),
                    instance.as_deref(),
                    agent.as_deref(),
                    event_type.as_deref(),
                    limit,
                    json,
                )?;
            },

            BusAction::Subscribe {
                url,
                agent,
                event_type,
                json,
            } => {
                crate::commands::bus_subscribe::run_subscribe(&url, agent, event_type, json)
                    .await?;
            },

            BusAction::Replay {
                project,
                since,
                after_seq,
                json,
                dry_run,
            } => {
                use gestalt_core::bus::replay::{parse_since_duration, ReplayFilter};
                use gestalt_router::event_bus::BusEvent;

                let mut filter = ReplayFilter::new();
                if let Some(proj) = project {
                    filter = filter.with_project(proj);
                }
                if let Some(after) = after_seq {
                    filter = filter.with_after_seq(after);
                }
                if let Some(ref s) = since {
                    let dur = parse_since_duration(s)
                        .map_err(|e| format!("Invalid --since argument: {}", e))?;
                    filter = filter.with_since(dur);
                }

                let db_path = home::home_dir()
                    .unwrap_or_else(|| PathBuf::from("."))
                    .join(".gestalt")
                    .join("state.db");
                let db = Arc::new(
                    StateDb::open(&db_path)
                        .map_err(|e| format!("Failed to open StateDb: {}", e))?,
                );

                let sink = std::env::var("XAVIER_TOKEN")
                    .ok()
                    .filter(|t| !t.is_empty())
                    .map(|_| gestalt_router::xavier_sink::XavierEventSink::from_env());

                let events = db
                    .recent_timeline(1000)
                    .map_err(|e| format!("Failed to read timeline: {}", e))?;

                let now = chrono::Utc::now();
                let mut replayed = 0usize;
                let mut skipped = 0usize;

                for ev in events.iter().rev() {
                    let parsed: BusEvent = match serde_json::from_str(&ev.payload) {
                        Ok(b) => b,
                        Err(_) => {
                            skipped += 1;
                            continue;
                        },
                    };

                    if !filter.matches(ev.seq, parsed.project.as_deref(), Some(&parsed.ts), now) {
                        skipped += 1;
                        continue;
                    }

                    if json {
                        let json_val = serde_json::json!({
                            "seq": ev.seq,
                            "agent": parsed.agent,
                            "event_type": parsed.event_type,
                            "run_id": parsed.run_id,
                            "project": parsed.project,
                            "state": parsed.state,
                            "summary": parsed.summary,
                            "metadata": parsed.metadata,
                            "ts": parsed.ts,
                        });
                        println!("{}", serde_json::to_string(&json_val).unwrap_or_default());
                        replayed += 1;
                        continue;
                    }

                    if dry_run {
                        println!(
                            "  [dry-run] seq={} [{}] {} {}",
                            ev.seq.unwrap_or(0),
                            parsed.project.as_deref().unwrap_or("none"),
                            parsed.agent,
                            parsed.event_type
                        );
                        replayed += 1;
                        continue;
                    }

                    if let Some(ref sink) = sink {
                        match sink.sink(&parsed).await {
                            Ok(()) => {
                                println!(
                                    "  ✅ seq={} [{}] {} {} → Xavier",
                                    ev.seq.unwrap_or(0),
                                    parsed.project.as_deref().unwrap_or("none"),
                                    parsed.agent,
                                    parsed.event_type
                                );
                                replayed += 1;
                            },
                            Err(e) => {
                                eprintln!("  ❌ seq={} failed: {}", ev.seq.unwrap_or(0), e);
                            },
                        }
                    } else {
                        println!(
                            "  ℹ️  seq={} [{}] {} {} ({})",
                            ev.seq.unwrap_or(0),
                            parsed.project.as_deref().unwrap_or("none"),
                            parsed.agent,
                            parsed.event_type,
                            parsed.summary
                        );
                        replayed += 1;
                    }
                }

                if !json {
                    println!(
                        "Replay done: {} re-sunk/matched, {} skipped (of {} total)",
                        replayed,
                        skipped,
                        events.len()
                    );
                }
            },

            BusAction::Prune {
                days,
                archive,
                dry_run,
                db,
            } => {
                let db_path = db.map(PathBuf::from).unwrap_or_else(|| {
                    home::home_dir()
                        .unwrap_or_else(|| PathBuf::from("."))
                        .join(".gestalt")
                        .join("state.db")
                });

                let db = StateDb::open(&db_path)
                    .map_err(|e| format!("Failed to open StateDb: {}", e))?;

                let cutoff_ts = chrono::Utc::now() - chrono::Duration::days(days as i64);

                println!(
                    "Pruning events older than {} days (cutoff: {})...",
                    days, cutoff_ts
                );

                let count =
                    gestalt_router::event_bus::prune_events(&db, cutoff_ts, archive, dry_run)
                        .await
                        .map_err(|e| format!("Pruning failed: {}", e))?;

                if dry_run {
                    println!(
                        "[dry-run] Matched {} event(s). Delete/archive skipped.",
                        count
                    );
                } else {
                    println!("✅ Successfully pruned {} event(s).", count);
                }
            },
        },

        Commands::Thinking {
            action,
            force,
            window,
            gated,
        } => {
            use gestalt_router::thinking::ThinkingLoop;

            let xavier = Arc::new(XavierClient::from_env());

            if let Some(act) = action {
                match act {
                    ThinkingAction::List { recent: _, limit } => {
                        if !xavier.is_available().await {
                            eprintln!(
                                "❌ Xavier not reachable at :8006 — list subcommand needs Xavier"
                            );
                            std::process::exit(1);
                        }
                        println!("🔍 Listing recent insights from Xavier...");
                        let search_limit = (limit * 3).max(50);
                        match xavier
                            .search("gestalt/thinking/", search_limit, "hybrid")
                            .await
                        {
                            Ok(resp) => {
                                let mut filtered = Vec::new();
                                for r in resp.results {
                                    if r.path.starts_with("gestalt/thinking/") {
                                        filtered.push(r);
                                    }
                                }
                                filtered.truncate(limit);

                                println!("Found {} recent insights:", filtered.len());
                                for r in filtered {
                                    let date =
                                        r.path.strip_prefix("gestalt/thinking/").unwrap_or(&r.path);
                                    println!("ID: {}", r.id);
                                    println!("Date: {}", date);
                                    println!("Snippet: {}", r.text().trim());
                                    println!("----------------------------------------");
                                }
                            },
                            Err(e) => {
                                eprintln!("❌ Failed to search Xavier: {}", e);
                                std::process::exit(1);
                            },
                        }
                    },
                    ThinkingAction::Approve { id, path, dry_run } => {
                        if !xavier.is_available().await {
                            eprintln!("❌ Xavier not reachable at :8006 — approve subcommand needs Xavier");
                            std::process::exit(1);
                        }
                        println!("🔍 Searching for insight ID: {}...", id);
                        let mut found_memory = None;

                        if let Ok(resp) = xavier.search(&id, 10, "hybrid").await {
                            for r in resp.results {
                                if r.id == id {
                                    found_memory = Some(r);
                                    break;
                                }
                            }
                        }

                        if found_memory.is_none() {
                            if let Ok(resp) =
                                xavier.search("gestalt/thinking/", 100, "hybrid").await
                            {
                                for r in resp.results {
                                    if r.id == id {
                                        found_memory = Some(r);
                                        break;
                                    }
                                }
                            }
                        }

                        let r = match found_memory {
                            Some(m) => m,
                            None => {
                                eprintln!("❌ Insight memory with ID {} not found in Xavier.", id);
                                std::process::exit(1);
                            },
                        };

                        let content = r.text();
                        let slug = if let Some(ref p) = path {
                            if p.starts_with("gestalt/decisions/") {
                                p.clone()
                            } else {
                                format!("gestalt/decisions/{}", p)
                            }
                        } else {
                            let date_part =
                                r.path.strip_prefix("gestalt/thinking/").unwrap_or(&r.id);
                            let sanitized: String = date_part
                                .chars()
                                .map(|c| {
                                    if c.is_ascii_alphanumeric() {
                                        c.to_ascii_lowercase()
                                    } else {
                                        '-'
                                    }
                                })
                                .collect();
                            format!("gestalt/decisions/{}", sanitized)
                        };

                        let metadata = serde_json::json!({
                            "approved_by": "human",
                            "source_insight": id,
                        });

                        if dry_run {
                            println!("[dry-run] Would promote insight {} to decision at path {} with kind=decision", id, slug);
                            println!("[dry-run] Content: {}", content);
                            println!(
                                "[dry-run] Metadata: {}",
                                serde_json::to_string_pretty(&metadata).unwrap()
                            );
                        } else {
                            println!("🚀 Promoting insight to kind=decision at path {}...", slug);
                            match xavier.add(&content, &slug, "decision", metadata).await {
                                Ok(resp) => {
                                    println!("✅ Decision promoted successfully!");
                                    println!("   Memory ID: {}", resp.id);
                                    println!("   Status: {}", resp.status);
                                    println!("   Path: {}", slug);
                                },
                                Err(e) => {
                                    eprintln!("❌ Failed to promote decision in Xavier: {}", e);
                                    std::process::exit(1);
                                },
                            }
                        }
                    },
                }
            } else {
                if !xavier.is_available().await {
                    eprintln!("❌ Xavier not reachable at :8006 — thinking loop needs Xavier");
                    std::process::exit(1);
                }

                let synthesizer: Arc<dyn gestalt_router::thinking::InsightSynthesizer> =
                    Arc::new(bus::StructuralSynthesizer);
                let loop_ = ThinkingLoop::new(xavier, synthesizer).with_window(window);

                // Open the local StateDb — authoritative source of bus events.
                let db_path = home::home_dir()
                    .unwrap_or_else(|| PathBuf::from("."))
                    .join(".gestalt")
                    .join("state.db");
                let db = StateDb::open(&db_path)
                    .map_err(|e| format!("Failed to open StateDb: {}", e))?;

                println!("🧠 Gestalt Thinking Loop (window={}m)", window);

                if gated && !force {
                    // FEAT-GT-027: execution- AND interval-gated (.gestalt/cognitive.toml).
                    let cog = gestalt_router::xavier_cognitive::CognitiveConfig::load_from_repo(
                        &std::env::current_dir()?,
                    )
                    .unwrap_or_default();
                    let pending = loop_.pending_executions_since_last_insight(&db).await as u64;
                    let elapsed = loop_
                        .last_insight_time()
                        .await
                        .map(|t| (chrono::Utc::now() - t).num_seconds().max(0) as u64)
                        .unwrap_or(u64::MAX);
                    if !gestalt_router::xavier_cognitive::should_trigger_thinking(
                        pending, elapsed, &cog, force,
                    ) {
                        println!(
                            "   ℹ️  Gated run skipped: {} new executions (need ≥{}), {}s since last insight (need ≥{}).",
                            pending, cog.min_executions_for_thinking, elapsed, cog.min_thinking_interval_secs
                        );
                        std::process::exit(0);
                    }
                }

                println!("   Pulling recent bus events from StateDb timeline...");

                let executions = loop_.recent_executions_from_db(&db, 100);
                println!("   {} recent bus executions found", executions.len());

                if executions.len() < gestalt_router::thinking::MIN_EXECUTIONS {
                    println!(
                        "   ℹ️  Only {} executions (need ≥{}) — not enough signal to think yet. Push more events with `gestalt bus push`.",
                        executions.len(),
                        gestalt_router::thinking::MIN_EXECUTIONS
                    );
                    std::process::exit(0);
                }

                if !force && loop_.has_today_insight().await? {
                    println!("   ℹ️  Today's insight already exists (use --force to re-run)");
                    std::process::exit(0);
                }

                println!("   Synthesizing deterministic insight (no LLM dependency)...");
                match loop_.run(&db, force).await? {
                    Some(insight) => {
                        println!("\n━━━ INSIGHT ━━━\n{}\n━━━━━━━━━━━━━", insight);
                        println!("✅ Insight indexed in Xavier as kind=insight");
                        // FEAT-GT-028: queue for human approval.
                        let qpath = commands::cognitive::insights_path(&std::env::current_dir()?);
                        let mut q = gestalt_router::xavier_cognitive::InsightApprovalQueue::load_or_default(&qpath)
                            .unwrap_or_default();
                        let id = q.enqueue(
                            &gestalt_router::project_scope::current_project_label(),
                            "thinking",
                            &insight,
                        );
                        match q.save(&qpath) {
                            Ok(()) => {
                                println!("📝 Queued for approval: gestalt insights approve {id}")
                            },
                            Err(e) => eprintln!("⚠️  Could not queue insight: {e}"),
                        }
                    },
                    None => println!("   No insight produced this cycle"),
                }
            }
        },

        Commands::Decide {
            title,
            decision,
            rationale,
            run_id,
            bus_url,
            remember,
        } => {
            commands::cognitive::decide(
                &std::env::current_dir()?,
                &title,
                &decision,
                &rationale,
                run_id,
                &bus_url,
                remember,
            )
            .await?;
        },

        Commands::Insights { action } => {
            let repo = std::env::current_dir()?;
            match action {
                InsightsAction::List { json, all } => {
                    commands::cognitive::insights_list(&repo, json, all)?
                },
                InsightsAction::Approve { id, note, bus_url } => {
                    commands::cognitive::insights_set(&repo, &id, true, note, &bus_url).await?
                },
                InsightsAction::Reject { id, note } => {
                    commands::cognitive::insights_set(&repo, &id, false, note, "").await?
                },
            }
        },

        Commands::Quota {
            action: QuotaAction::Status { json },
        } => {
            commands::review_quota::quota_status(&std::env::current_dir()?, json)?;
        },

        Commands::Review {
            author,
            base,
            dry_run,
        } => {
            let repo = std::env::current_dir()?;
            let allowed = tokio::task::spawn_blocking(move || {
                commands::review_quota::review(&repo, &author, &base, dry_run)
            })
            .await??;
            if !allowed {
                std::process::exit(2);
            }
        },

        Commands::AcpTap {
            agent,
            project,
            bus_url,
            command,
        } => {
            let code = commands::shadow::run_acp_tap(agent, project, bus_url, command).await?;
            if code != 0 {
                std::process::exit(code);
            }
        },

        Commands::Observe {
            action,
            once,
            status,
        } => {
            match action {
                Some(ObserveAction::InstallHooks { dry_run }) => {
                    let res = commands::observe_install::install_hooks(dry_run)?;
                    println!("{}", serde_json::to_string_pretty(&res)?);
                    return Ok(());
                },
                Some(ObserveAction::Collect {
                    once: collect_once,
                    bus_url,
                    profile,
                    state_db,
                }) => {
                    let repo_root = std::env::current_dir()?;
                    let guard = shutdown.register_task("shadow-collector");
                    match profile.as_str() {
                        "legacy" => {
                            commands::shadow::run_collect(
                                repo_root,
                                collect_once,
                                bus_url,
                                shutdown.wait_for_shutdown(),
                            )
                            .await?;
                        },
                        commands::shadow_sqlite::PROFILE_WINDOWS_SQLITE => {
                            commands::shadow_sqlite::run_sqlite_collect(
                                repo_root,
                                collect_once,
                                bus_url,
                                state_db,
                                shutdown.wait_for_shutdown(),
                            )
                            .await?;
                        },
                        other => {
                            return Err(format!(
                                "unsupported --profile '{other}' (supported: legacy, windows-sqlite)"
                            )
                            .into());
                        },
                    }
                    guard.finish();
                    return Ok(());
                },
                None => {},
            }
            if status {
                commands::shadow::print_status(&std::env::current_dir()?)?;
                return Ok(());
            }
            if once {
                let results = observe::discover_agents()?;
                println!("[Discovery] Starting agent discovery pass...");
                println!(
                    "[Discovery] Detected {} agents in PATH:",
                    results.path_agents.len()
                );
                for agent in &results.path_agents {
                    println!("  - {}", agent.display());
                }
                println!(
                    "[Discovery] Detected {} config directories:",
                    results.config_dirs.len()
                );
                for dir in &results.config_dirs {
                    println!("  - {}", dir.display());
                }
                println!(
                    "[Discovery] Detected {} agents in Orca hooks:",
                    results.orca_hooks.len()
                );
                for hook in &results.orca_hooks {
                    println!("  - {}", hook.display());
                }
            } else {
                let observe_guard = shutdown.register_task("observe-daemon");
                observe::run_daemon_loop_until(Some(shutdown)).await?;
                observe_guard.finish();
            }
        },

        Commands::Chain { action } => match action {
            ChainAction::Run {
                spec,
                project,
                continue_on_error,
            } => {
                info!("Starting chain run for spec: {}", spec);
                println!("⛓️  Running agent pipeline chain...");
                let chain_guard = shutdown.register_task("chain-run");
                let chain_result = tokio::select! {
                    biased;
                    _ = shutdown.wait_for_shutdown() => {
                        shutdown.record_cancelled(1);
                        eprintln!("⚠️  Chain run cancelled by shutdown signal");
                        chain_guard.finish();
                        return finalize_shutdown(shutdown).await;
                    },
                    result = chain::run_chain(&spec, project, continue_on_error) => result,
                };
                if let Err(e) = chain_result {
                    error!("Chain run failed: {}", e);
                    eprintln!("❌ Chain run failed: {}", e);
                    std::process::exit(1);
                }
                chain_guard.finish();
                println!("✅ Chain run completed successfully.");
            },
        },

        Commands::Agent { action } => match action {
            AgentAction::Exec {
                agent,
                task,
                project,
                timeout,
            } => {
                // Determine a safe agent id by taking the first word of the command
                let agent_id = agent
                    .split_whitespace()
                    .next()
                    .unwrap_or("agent-exec")
                    .to_string();
                let run_id = ulid::Ulid::generate().to_string();
                let vfs = std::sync::Arc::new(agent_wrapper::InMemoryVfs::new());

                let wrapper =
                    agent_wrapper::AgentWrapper::new(vfs, agent_id, run_id, agent.clone());

                println!("🚀 Launching thin agent launcher...");
                println!("   Command: {}", agent);
                println!("   Task:    {}", task);
                if let Some(ref proj) = project {
                    println!("   Project: {}", proj);
                }

                let exec_guard = shutdown.register_task("agent-exec");
                let exec_outcome = tokio::select! {
                    biased;
                    _ = shutdown.wait_for_shutdown() => None,
                    result = wrapper.execute_with_trace(&task, project.as_deref(), timeout) => {
                        Some(result)
                    },
                };

                match exec_outcome {
                    None => {
                        shutdown.record_cancelled(1);
                        eprintln!("⚠️  Agent launcher cancelled by shutdown signal");
                        exec_guard.finish();
                        return finalize_shutdown(shutdown).await;
                    },
                    Some(Ok((edits, status, stdout, stderr))) => {
                        println!();
                        println!("━━━ Run Summary ━━━");
                        println!("Status:      {}", status);
                        println!("VFS Edits:   {}", edits.len());
                        println!("Stdout len:  {}", stdout.len());
                        println!("Stderr len:  {}", stderr.len());
                        println!("━━━━━━━━━━━━━━━━━━━");
                        exec_guard.finish();
                        if !status.success() {
                            std::process::exit(status.code().unwrap_or(1));
                        }
                    },
                    Some(Err(e)) => {
                        eprintln!("❌ Launcher execution failed: {}", e);
                        std::process::exit(1);
                    },
                }
            },
        },
    }

    finalize_shutdown(shutdown).await
}

/// Drain in-flight work, print the shutdown summary and exit when a signal
/// arrived while the command was running.
///
/// Commands that complete on their own return normally (`Ok(())`); only a
/// triggered shutdown takes over the exit code (`130` for `Ctrl+C`, `0` for
/// `SIGTERM`). We `std::process::exit` instead of returning because lingering
/// child processes and blocking threads would otherwise keep the runtime alive
/// past the drain deadline.
async fn finalize_shutdown(
    shutdown: &shutdown::ShutdownCoordinator,
) -> Result<(), Box<dyn std::error::Error>> {
    if !shutdown.is_shutting_down() {
        return Ok(());
    }

    let report = shutdown.drain(shutdown::drain_timeout_from_env()).await;
    eprintln!(
        "🛑 Graceful shutdown: {} task(s) drained, {} cancelled",
        report.drained, report.cancelled
    );
    shutdown::print_report(&report);
    std::process::exit(report.exit_code());
}
