use std::collections::HashMap;
use std::process::Command;
use std::sync::Arc;
use tokio::task::JoinSet;
use uuid::Uuid;

use gestalt_core::application::agent::xavier::XavierClient;
use gestalt_core::ports::outbound::search::LocalSearchEngine;
use gestalt_state::memstate::MemState;
use gestalt_state::statedb::StateDb;
use gestalt_state::AgentState;
use gestalt_ws::WsEvent;
use gestalt_ws::WsServer;

use crate::agent::AgentRunner;
use crate::event_bus::BusEvent;
use crate::health::{HealthCache, HealthCheck, HealthReport};
use crate::overlap::{LiveConflictDetector, OverlapDetector};
use crate::run::{
    AgentResult, AgentSpec, ConflictInfo, ConflictKind, RouterError, RouterErrorKind, RunReport,
    RunSpec,
};
use crate::timeline::{Event, EventLog};
use crate::worktree::WorktreeManager;
use gestalt_core::ports::outbound::vfs::VirtualFS;
use gestalt_merge::{
    mark_worktree_preserved, save_session, MergeConflictEntry, MergeSession, MergeSessionStatus,
    QueuedBranch,
};

pub struct Router {
    pub vfs: Option<Arc<dyn VirtualFS>>,
    pub runner: Arc<dyn AgentRunner>,
    pub state_db: Arc<StateDb>,
    pub mem_state: MemState,
    pub log: Option<Arc<dyn EventLog>>,
    pub xavier: std::sync::Mutex<Option<XavierClient>>,
    /// Local BM25 search engine for offline context retrieval.
    pub search_engine: Option<Arc<dyn LocalSearchEngine>>,
    /// Optional WebSocket server for broadcasting timeline events.
    pub ws_server: Option<WsServer>,
    /// Internal WorktreeManager for git worktree operations (legacy).
    worktrees: Arc<WorktreeManager>,
    /// Enable dry run mode (simulate merges without writing).
    pub dry_run: bool,
    /// Default timeout for agents in seconds (default 300).
    pub timeout_secs: u64,
    /// Maximum number of retry attempts for transient failures (default 3).
    pub max_retries: u32,
    /// TTL-cached provider health checks (CLI presence, response, API reach).
    pub health_cache: Arc<HealthCache>,
    /// Run ID currently being executed (if any), for cancellation finalization.
    pub current_run_id: std::sync::Mutex<Option<String>>,
    /// Worktree paths created for the current run, for cancellation cleanup.
    pub current_worktrees: std::sync::Mutex<Vec<std::path::PathBuf>>,
    /// Active agent task handles for in-flight run cancellation and draining.
    pub active_agent_handles: std::sync::Mutex<Vec<tokio::task::AbortHandle>>,
    /// Counter of active in-flight agent tasks being executed.
    pub active_agents_count: Arc<std::sync::atomic::AtomicUsize>,
    /// Atomic flag indicating that the current run was cancelled.
    pub is_run_cancelled: Arc<std::sync::atomic::AtomicBool>,
    /// Agents that were actively running/pending when cancellation was triggered.
    pub cancelled_agent_ids: std::sync::Mutex<Vec<String>>,
}

impl Router {
    /// Create a new Router with StateDb and MemState instead of EventLog.
    ///
    /// The EventLog is now optional — timeline events can be logged
    /// via the existing StateDbEventLog for backward compatibility, but
    /// all persistent state lives in StateDb.
    ///
    /// `ws_server` can be provided to broadcast timeline events to
    /// WebSocket clients in real time.
    pub fn new(
        vfs: Option<Arc<dyn VirtualFS>>,
        runner: Arc<dyn AgentRunner>,
        state_db: Arc<StateDb>,
        mem_state: MemState,
        log: Option<Arc<dyn EventLog>>,
        ws_server: Option<WsServer>,
    ) -> Self {
        let router = Self {
            vfs,
            runner,
            state_db,
            mem_state,
            log,
            xavier: std::sync::Mutex::new(None),
            search_engine: None,
            ws_server,
            worktrees: Arc::new(WorktreeManager::new(std::path::PathBuf::from(
                "/tmp/gestalt",
            ))),
            dry_run: false,
            timeout_secs: 300,
            max_retries: 3,
            health_cache: Arc::new(HealthCache::new()),
            current_run_id: std::sync::Mutex::new(None),
            current_worktrees: std::sync::Mutex::new(Vec::new()),
            active_agent_handles: std::sync::Mutex::new(Vec::new()),
            active_agents_count: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            is_run_cancelled: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            cancelled_agent_ids: std::sync::Mutex::new(Vec::new()),
        };

        // Spawn LiveConflictDetector if a WebSocket server is configured
        if router.ws_server.is_some() {
            let detector =
                LiveConflictDetector::new(router.mem_state.clone(), router.ws_server.clone());
            tokio::spawn(detector.run());
        }

        router
    }

    /// Attach an optional Xavier client for memory/context integration.
    pub fn with_xavier(self, xavier: XavierClient) -> Self {
        *self.xavier.lock().unwrap() = Some(xavier);
        self
    }

    /// Mutably set the Xavier client on an existing router instance.
    pub fn set_xavier(&self, xavier: XavierClient) {
        *self.xavier.lock().unwrap() = Some(xavier);
    }

    /// Attach a local BM25 search engine for offline context retrieval.
    pub fn with_search_engine(mut self, engine: Arc<dyn LocalSearchEngine>) -> Self {
        self.search_engine = Some(engine);
        self
    }

    /// Attach a WebSocket server for timeline event broadcasting.
    pub fn with_ws_server(mut self, ws_server: WsServer) -> Self {
        self.ws_server = Some(ws_server);
        self
    }

    /// Enable dry run mode (simulate merges without writing).
    pub fn with_dry_run(mut self, dry_run: bool) -> Self {
        self.dry_run = dry_run;
        self
    }

    /// Synchronous cancellation marking and immediate terminal state persistence.
    ///
    /// Aborts in-flight agent tasks immediately and persists `crashed` / `cancelled`
    /// status to StateDb and MemState without awaiting task termination or doing worktree I/O.
    /// Safe to call on zero or exhausted timeout budgets to guarantee persistence.
    pub fn cancel_current_run_sync(&self) {
        self.is_run_cancelled
            .store(true, std::sync::atomic::Ordering::SeqCst);

        // Abort agent tasks immediately
        {
            let handles = self.active_agent_handles.lock().unwrap().clone();
            for handle in handles {
                handle.abort();
            }
        }

        let run_id = self.current_run_id.lock().unwrap().clone();
        if let Some(ref rid) = run_id {
            if let Ok(Some(run_rec)) = self.state_db.get_run(rid) {
                if let Ok(spec) = serde_json::from_str::<RunSpec>(&run_rec.spec_json) {
                    for agent in spec.agents {
                        let current_state = self.mem_state.get_agent_state(rid, &agent.id);
                        let is_active = matches!(
                            current_state.as_deref(),
                            Some("running") | Some("pending") | None
                        );
                        if is_active {
                            self.cancelled_agent_ids
                                .lock()
                                .unwrap()
                                .push(agent.id.clone());
                            self.mem_state.set_agent_state(rid, &agent.id, "crashed");
                            let _ = self.state_db.upsert_agent(
                                rid,
                                &agent.id,
                                "crashed",
                                None,
                                Some("Run cancelled during execution"),
                                0,
                                "[]",
                            );
                        }
                    }
                }
            }
            let _ = self.state_db.complete_run(rid, "cancelled");
        }
    }

    /// Best-effort cancellation finalization for a run interrupted mid-flight.
    ///
    /// Removes any worktrees created for the current run and persists a
    /// terminal `cancelled` status for the run record. Failures are logged
    /// but never propagated, so shutdown cannot hang on this path.
    pub async fn cancel_current_run(&self) {
        // Mark run as cancelled immediately so any in-flight agent task aborts further work/state writes
        self.is_run_cancelled
            .store(true, std::sync::atomic::Ordering::SeqCst);

        // 1. Abort all in-flight agent tasks immediately so their subprocesses/threads terminate
        {
            let handles = self.active_agent_handles.lock().unwrap().clone();
            for handle in handles {
                handle.abort();
            }
        }

        let run_id = self.current_run_id.lock().unwrap().clone();
        let worktrees: Vec<std::path::PathBuf> = self.current_worktrees.lock().unwrap().clone();

        // Track agents that were active (pending/running) at cancellation time
        let mut active_agent_ids = Vec::new();

        // 2. Persist terminal cancelled status in StateDb and MemState IMMEDIATELY
        // to guarantee records are terminal even before waiting on tasks or worktree cleanup.
        if let Some(ref rid) = run_id {
            if let Ok(Some(run_rec)) = self.state_db.get_run(rid) {
                if let Ok(spec) = serde_json::from_str::<RunSpec>(&run_rec.spec_json) {
                    for agent in spec.agents {
                        let current_state = self.mem_state.get_agent_state(rid, &agent.id);
                        // Transition active/non-terminal agents (Pending / Running) to Crashed
                        let is_active = matches!(
                            current_state.as_deref(),
                            Some("running") | Some("pending") | None
                        );
                        if is_active {
                            active_agent_ids.push(agent.id.clone());
                            self.cancelled_agent_ids
                                .lock()
                                .unwrap()
                                .push(agent.id.clone());
                            self.mem_state.set_agent_state(rid, &agent.id, "crashed");
                            let _ = self.state_db.upsert_agent(
                                rid,
                                &agent.id,
                                "crashed",
                                None,
                                Some("Run cancelled during execution"),
                                0,
                                "[]",
                            );
                        }
                    }
                }
            }

            if let Err(e) = self.state_db.complete_run(rid, "cancelled") {
                tracing::warn!(
                    "cancel_current_run: failed to persist cancelled status: {}",
                    e
                );
            }
        }

        // 3. Wait up to 1.5 seconds for active agent tasks to completely stop executing and drop
        let wait_start = std::time::Instant::now();
        while self
            .active_agents_count
            .load(std::sync::atomic::Ordering::SeqCst)
            > 0
            && wait_start.elapsed() < std::time::Duration::from_millis(1500)
        {
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }

        // 3b. Final reconciliation: ALWAYS persist crashed state for agents that were active during cancellation
        // (combining active_agent_ids and any recorded in cancelled_agent_ids from sync phase)
        // directly into StateDb (and MemState) to guarantee the persistent SQLite record is never overwritten by a late racing write.
        if let Some(ref rid) = run_id {
            let mut ids_to_reconcile = active_agent_ids;
            for id in self.cancelled_agent_ids.lock().unwrap().iter() {
                if !ids_to_reconcile.contains(id) {
                    ids_to_reconcile.push(id.clone());
                }
            }
            for agent_id in &ids_to_reconcile {
                self.mem_state.set_agent_state(rid, agent_id, "crashed");
                let _ = self.state_db.upsert_agent(
                    rid,
                    agent_id,
                    "crashed",
                    None,
                    Some("Run cancelled during execution"),
                    0,
                    "[]",
                );
            }
            let _ = self.state_db.complete_run(rid, "cancelled");
        }

        // 4. Bound cleanup to 4 seconds so a hanging git command cannot block shutdown forever
        let cleanup_timeout = std::time::Duration::from_secs(4);
        let cleanup_fut = async {
            for wt in &worktrees {
                if let Err(e) = self.worktrees.cleanup_worktree(wt).await {
                    tracing::warn!("cancel_current_run: cleanup failed for {:?}: {}", wt, e);
                }
            }
        };

        if tokio::time::timeout(cleanup_timeout, cleanup_fut)
            .await
            .is_err()
        {
            tracing::warn!(
                "cancel_current_run: worktree cleanup timed out after {:?}",
                cleanup_timeout
            );
        }

        *self.current_run_id.lock().unwrap() = None;
        self.current_worktrees.lock().unwrap().clear();
        self.active_agent_handles.lock().unwrap().clear();
    }

    /// Configure the maximum number of retry attempts for transient failures.
    ///
    /// A value of `0` disables retries (only the initial attempt runs).
    pub fn with_max_retries(mut self, max_retries: u32) -> Self {
        self.max_retries = max_retries;
        self
    }

    /// Health of every agent provider CLI (claude, opencode, agy, codex,
    /// wrangler): binary presence, version response and API reachability.
    ///
    /// The sweep is cached for [`crate::health::DEFAULT_TTL`] seconds; pass
    /// `force = true` to bypass the cache. Probes are concurrent and bounded,
    /// so a slow CLI degrades only its own provider.
    pub async fn health_report(&self, force: bool) -> HealthReport {
        self.health_cache.report(force).await
    }

    /// Health of a single provider by name (`None` for unknown providers).
    pub async fn provider_health(&self, provider: &str, force: bool) -> Option<HealthCheck> {
        self.health_cache.provider(provider, force).await
    }

    /// Attach a custom health cache (useful for tests or a different TTL).
    pub fn with_health_cache(mut self, cache: Arc<HealthCache>) -> Self {
        self.health_cache = cache;
        self
    }

    /// Resolves the base_ref to a git commit SHA.
    pub fn resolve_base_sha(&self, base_ref: &str) -> Result<String, RouterError> {
        let output = Command::new("git")
            .args(["rev-parse", "--verify", &format!("{}^{{commit}}", base_ref)])
            .output()
            .map_err(|e| RouterError::GitError(format!("Failed to spawn git rev-parse: {}", e)))?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(RouterError::InvalidSpec(format!(
                "Failed to resolve base_ref '{}' to commit SHA: {}",
                base_ref,
                stderr.trim()
            )));
        }

        let sha = String::from_utf8_lossy(&output.stdout).trim().to_string();
        if sha.is_empty() {
            return Err(RouterError::InvalidSpec(format!(
                "Empty SHA resolved for base_ref '{}'",
                base_ref
            )));
        }

        Ok(sha)
    }

    /// Fetch context for a task using local BM25 or Xavier remote.
    ///
    /// Priority:
    /// 1. Local BM25 search engine (fast, offline)
    /// 2. Xavier remote (if XavierClient is configured)
    ///
    /// Returns `None` if both are unavailable or return no results.
    async fn fetch_context(&self, task: &str, limit: usize) -> Option<Vec<String>> {
        // Try local BM25 first (offline-capable)
        if let Some(ref engine) = self.search_engine {
            match engine.search(task, limit).await {
                Ok(results) if !results.is_empty() => {
                    let ctx: Vec<String> = results
                        .into_iter()
                        .map(|r| {
                            if r.snippet.is_empty() {
                                r.content
                            } else {
                                r.snippet
                            }
                        })
                        .collect();
                    tracing::info!("Local BM25 context fetched for task: {} results", ctx.len());
                    return Some(ctx);
                },
                Ok(_) => {
                    tracing::info!("Local BM25 returned no results for task");
                },
                Err(e) => {
                    tracing::warn!("Local BM25 search failed (non-fatal): {}", e);
                },
            }
        }

        // Fall back to Xavier remote
        let xavier_opt = self.xavier.lock().unwrap().clone();
        if let Some(ref xavier) = xavier_opt {
            let ctx = xavier.search_context(task, limit).await;
            if !ctx.is_empty() {
                tracing::info!("Xavier context fetched for task: {} results", ctx.len());
                return Some(ctx);
            }
            tracing::info!("No Xavier context found for task");
        }

        None
    }

    /// Log a timeline event if an EventLog is attached.
    fn log_event(&self, event: Event) {
        if let Some(ref log) = self.log {
            let _ = log.log(event);
        }
    }

    /// Broadcast a WsEvent through the optional WebSocket server.
    fn broadcast_ws_event(&self, event: WsEvent) {
        if let Some(ref ws) = self.ws_server {
            let ws = ws.clone();
            let redacted_event = crate::xavier_sink::redact_ws_event(event);
            tokio::spawn(async move {
                ws.broadcast(&redacted_event).await;
            });
        }
    }

    /// Emit a BusEvent to the universal event bus: persisted durably in the
    /// shared StateDb timeline (same store the `bus serve` HTTP endpoint
    /// serves) and streamed to Xavier as `kind=execution` when available.
    ///
    /// This is the missing link of the xavier-thinking-bus design: every
    /// orchestrated run now registers on the bus in real time, giving full
    /// traceability (agent, state, llm/provider via metadata, requested_by).
    fn emit_bus_event(&self, ev: BusEvent) {
        // Persist to the shared timeline (dedup + sink happen here).
        let db = self.state_db.clone();
        let xavier = self.xavier.lock().unwrap().clone();
        tokio::spawn(async move {
            let sink = xavier.map(crate::xavier_sink::XavierEventSink::new);
            let _ = crate::event_bus::handle_event(&db, &ev, sink.as_ref()).await;
        });
    }

    /// Main Router pipeline execution using StateDb + MemState.
    pub async fn execute(&self, mut spec: RunSpec) -> Result<RunReport, RouterError> {
        // 1. Validate spec
        if spec.agents.is_empty() {
            return Err(RouterError::InvalidSpec(
                "No agents specified in RunSpec".to_string(),
            ));
        }

        let base_sha = self.resolve_base_sha(&spec.base_ref)?;

        // Generate Run ID
        let run_id = Uuid::new_v4();
        let run_id_str = run_id.to_string();
        let _timer_start = std::time::Instant::now();

        // 2. Initialize StateDb with the run
        let spec_json = serde_json::to_string(&spec)
            .map_err(|e| RouterError::InvalidSpec(format!("Failed to serialize spec: {}", e)))?;
        self.state_db
            .create_run(&run_id_str, &spec_json)
            .map_err(|e| {
                RouterError::InvalidSpec(format!("Failed to create run in StateDb: {}", e))
            })?;

        // Track the active run so a cancellation can finalize it.
        self.is_run_cancelled
            .store(false, std::sync::atomic::Ordering::SeqCst);
        self.cancelled_agent_ids.lock().unwrap().clear();
        *self.current_run_id.lock().unwrap() = Some(run_id_str.clone());
        *self.current_worktrees.lock().unwrap() = Vec::new();
        self.active_agent_handles.lock().unwrap().clear();

        // 3. PRE: Fetch relevant context from local BM25 (offline) or Xavier (remote)
        let search_context = self.fetch_context(&spec.task, 5).await;

        // Inject SEARCH_CONTEXT into each agent's environment
        if let Some(ref ctx) = search_context {
            let ctx_json = serde_json::to_string(ctx).unwrap_or_default();
            for agent in &mut spec.agents {
                let env = agent.env.get_or_insert_with(HashMap::new);
                env.insert("SEARCH_CONTEXT".into(), ctx_json.clone());
                // Backward compatibility: also inject XAVIER_CONTEXT
                env.insert("XAVIER_CONTEXT".into(), ctx_json.clone());
            }
        }

        // 3b. FEAT-GT-024: `xavier recall` (CLI, 5s, fail-open) overrides the
        // legacy XAVIER_CONTEXT with a bounded, embedding-free summary.
        let repo_root = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
        let cognitive = crate::xavier_cognitive::CognitiveConfig::load_from_repo(&repo_root)
            .unwrap_or_else(|e| {
                tracing::warn!("cognitive.toml ignored (fail-open): {e}");
                crate::xavier_cognitive::CognitiveConfig::default()
            });
        if cognitive.auto_inject_context {
            let (cfg, goal) = (cognitive.clone(), spec.task.clone());
            let recalled = tokio::task::spawn_blocking(move || {
                crate::xavier_cognitive::recall_context_via_cli(
                    &cfg,
                    &goal,
                    std::time::Duration::from_secs(5),
                )
            })
            .await
            .ok()
            .flatten();
            if let Some(ctx) = recalled {
                for agent in &mut spec.agents {
                    let env = agent.env.get_or_insert_with(HashMap::new);
                    env.insert("XAVIER_CONTEXT".into(), ctx.clone());
                }
            }
        }

        // 3c. Quota-aware routing (advisory): the agent command fixes the CLI, so a
        // reroute is surfaced via env + bus event rather than swapping binaries.
        let quota_cfg = crate::quota_tracker::QuotaConfig::load_from_repo(&repo_root)
            .unwrap_or_else(|e| {
                tracing::warn!("quota.toml ignored (fail-open): {e}");
                crate::quota_tracker::QuotaConfig::default()
            });
        let quota_path = repo_root.join(".gestalt").join("quota-state.json");
        let quota_window = chrono::Utc::now().format("%Y-%m-%d").to_string();
        let mut quota_state =
            crate::quota_tracker::QuotaState::load_or_new(&quota_path, &quota_window)
                .unwrap_or_else(|e| {
                    tracing::warn!("quota state reset (fail-open): {e}");
                    crate::quota_tracker::QuotaState {
                        window_date: quota_window.clone(),
                        usage: HashMap::new(),
                    }
                });
        for agent in &mut spec.agents {
            let provider = crate::xavier_cognitive::provider_for_command(&agent.command);
            let decision = quota_state.select_provider(
                &provider,
                crate::quota_tracker::TaskComplexity::Medium,
                &quota_cfg,
            );
            let env = agent.env.get_or_insert_with(HashMap::new);
            env.insert(
                "GESTALT_QUOTA_PROVIDER".into(),
                decision.selected_provider.clone(),
            );
            if decision.rerouted {
                let mut ev = BusEvent::new(
                    "gestalt",
                    "quota_reroute_advised",
                    format!(
                        "{}: {} -> {} ({})",
                        agent.id,
                        decision.requested_provider,
                        decision.selected_provider,
                        decision.reason
                    ),
                );
                ev.metadata = serde_json::to_value(&decision).unwrap_or_default();
                self.emit_bus_event(ev);
            }
        }

        // 4. Fire RunStarted event
        let agent_ids: Vec<String> = spec.agents.iter().map(|a| a.id.clone()).collect();
        self.log_event(Event::RunStarted {
            run_id,
            sha_base: base_sha.clone(),
            agents: agent_ids.clone(),
            task: spec.task.clone(),
        });

        // 4b. Emit RunStarted on the universal event bus (traceability).
        self.emit_bus_event(
            BusEvent::new("gestalt", "run_started", format!("{} agents: {}", agent_ids.len(), spec.task))
                .with_run_id(run_id.to_string())
                .with_project(crate::project_scope::current_project_label())
                .with_state("Running")
                .with_metadata(serde_json::json!({
                    "agents": agent_ids,
                    "base_sha": base_sha,
                    "requested_by": std::env::var("GESTALT_REQUESTED_BY").unwrap_or_else(|_| "cli".into()),
                })),
        );
        self.broadcast_ws_event(WsEvent::RunStarted {
            run_id: run_id.to_string(),
            task: spec.task.clone(),
            agents: agent_ids,
        });

        // 5. Create Worktrees (serial)
        let mut created_wts = Vec::new();
        let mut wt_paths = HashMap::new();

        for agent in &spec.agents {
            let planned_wt = self
                .worktrees
                .base_dir
                .join(format!("{}-{}", run_id, agent.id));
            self.current_worktrees.lock().unwrap().push(planned_wt);

            match self
                .worktrees
                .create_worktree(run_id, &agent.id, &base_sha)
                .await
            {
                Ok(path) => {
                    created_wts.push(path.clone());
                    wt_paths.insert(agent.id.clone(), path);
                },
                Err(e) => {
                    // Cleanup already created worktrees
                    for wt in &created_wts {
                        let _ = self.worktrees.cleanup_worktree(wt).await;
                    }
                    return Err(RouterError::GitError(format!(
                        "Failed to create worktree for agent {}: {}",
                        agent.id, e
                    )));
                },
            }
        }

        // 6. Spawn agents in parallel using JoinSet
        //    No Semaphore — file-level concurrency uses MemState::try_lock
        let mut join_set: JoinSet<Result<AgentResult, RouterError>> = JoinSet::new();

        let router_timeout_secs = self.timeout_secs;
        let max_retries = self.max_retries;
        // Author label per agent (its CLI command) for the cross-model review gate.
        let author_labels: HashMap<String, String> = spec
            .agents
            .iter()
            .map(|a| (a.id.clone(), a.command.clone()))
            .collect();
        for agent in spec.agents {
            let agent_id = agent.id.clone();
            let agent_spec = agent.clone();
            let task_desc = spec.task.clone();
            let run_id_clone = run_id;
            let run_id_str_clone = run_id_str.clone();
            let wt_path = wt_paths.get(&agent_id).cloned().unwrap();
            let effective_timeout_secs = if spec.timeout > 0 {
                spec.timeout
            } else {
                router_timeout_secs
            };
            let timeout = std::time::Duration::from_secs(effective_timeout_secs);

            let runner_clone = self.runner.clone();
            let state_db = self.state_db.clone();
            let mem_state = self.mem_state.clone();
            let log_opt = self.log.clone();
            let ws_server = self.ws_server.clone();
            let count_tracker = self.active_agents_count.clone();
            let is_cancelled = self.is_run_cancelled.clone();

            count_tracker.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            struct TaskGuard(Arc<std::sync::atomic::AtomicUsize>);
            impl Drop for TaskGuard {
                fn drop(&mut self) {
                    self.0.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
                }
            }
            let task_guard = TaskGuard(count_tracker);

            let handle = join_set.spawn(async move {
                let _guard = task_guard;
                if is_cancelled.load(std::sync::atomic::Ordering::SeqCst) {
                    return Ok(AgentResult {
                        agent_id,
                        state: AgentState::Crashed,
                        output: None,
                        error: Some("Run cancelled before agent dispatch".to_string()),
                        branch: None,
                        duration_ms: 0,
                        changed_files: Vec::new(),
                        run_id: Some(run_id_clone),
                        worktree_path: Some(wt_path.to_string_lossy().to_string()),
                    });
                }
                // Set agent state to Running in MemState
                mem_state.set_agent_state(
                    &run_id_str_clone,
                    &agent_id,
                    &AgentState::Running.to_string(),
                );

                // Log state change
                if let Some(ref log) = log_opt {
                    let _ = log.log(Event::AgentStateChanged {
                        run_id: run_id_clone,
                        agent_id: agent_id.clone(),
                        from: AgentState::Pending,
                        to: AgentState::Running,
                    });
                }

                // Broadcast state change via WebSocket
                if let Some(ref ws) = ws_server {
                    ws.broadcast(&WsEvent::StateChanged {
                        run_id: run_id_str_clone.clone(),
                        agent_id: agent_id.clone(),
                        state: "running".to_string(),
                    })
                    .await;
                }

                // Check for lock conflicts before running the agent
                let conflicts = OverlapDetector::check_all_locks_for_agent(&mem_state, &agent_id);
                for (path, holder_id) in &conflicts {
                    let conflict_payload = serde_json::json!({
                        "path": path,
                        "agent_a": holder_id,
                        "agent_b": agent_id,
                        "message": format!(
                            "Agent {agent_id} may conflict with agent {holder_id} on {path}"
                        ),
                    })
                    .to_string();
                    mem_state.push_event(
                        &run_id_str_clone,
                        Some(&agent_id),
                        "conflict_detected",
                        &conflict_payload,
                    );
                    // Broadcast via WebSocket if available
                    if let Some(ref ws) = ws_server {
                        ws.broadcast(&WsEvent::ConflictDetected {
                            run_id: run_id_str_clone.clone(),
                            agent_a: holder_id.clone(),
                            agent_b: agent_id.clone(),
                            path: path.clone(),
                            message: format!(
                                "Agent {agent_id} may conflict with agent {holder_id} on {path}"
                            ),
                        })
                        .await;
                    }
                }

                // Run Agent with exponential-backoff retry on transient failures.
                // The runner is shared, so wrap the dispatch with retry semantics
                // that only retry transient errors (timeout, rate limit, connection
                // refused) and never permanent ones (auth, invalid input, not found).
                let mut run_result = run_agent_with_retry(
                    runner_clone.as_ref(),
                    &agent_spec,
                    std::path::Path::new(&wt_path),
                    &task_desc,
                    timeout,
                    max_retries,
                    &agent_id,
                )
                .await?;

                // Guard: If run was cancelled while agent executed, do not run checkpoint
                // on potentially deleted/locked worktrees, and do not overwrite terminal state.
                if is_cancelled.load(std::sync::atomic::Ordering::SeqCst) {
                    return Ok(AgentResult {
                        agent_id,
                        state: AgentState::Crashed,
                        output: run_result.output,
                        error: Some("Run cancelled during execution".to_string()),
                        branch: run_result.branch,
                        duration_ms: run_result.duration_ms,
                        changed_files: Vec::new(),
                        run_id: run_result.run_id,
                        worktree_path: run_result.worktree_path,
                    });
                }

                // Run Checkpoint
                let checkpoint_res = crate::checkpoint::run_checkpoint(&wt_path, &agent_id);

                let final_state = match run_result.state {
                    AgentState::Success => match checkpoint_res {
                        Ok(true) => AgentState::Success,
                        Ok(false) => AgentState::NoChanges,
                        Err(e) => {
                            run_result.error = Some(format!("Checkpoint failed: {}", e));
                            AgentState::Crashed
                        },
                    },
                    AgentState::Crashed => {
                        let _ = checkpoint_res;
                        AgentState::Crashed
                    },
                    AgentState::Timeout => {
                        let _ = checkpoint_res;
                        AgentState::Timeout
                    },
                    other => other,
                };

                run_result.state = final_state.clone();

                // Guard again before mutating MemState and StateDb
                if is_cancelled.load(std::sync::atomic::Ordering::SeqCst) {
                    return Ok(run_result);
                }

                // Update final state in MemState
                mem_state.set_agent_state(&run_id_str_clone, &agent_id, &final_state.to_string());

                // Persist agent result to StateDb using its upsert API
                let changed_files_json = serde_json::to_string(&run_result.changed_files)
                    .unwrap_or_else(|_| "[]".to_string());
                let _ = state_db.upsert_agent(
                    &run_id_str_clone,
                    &agent_id,
                    &final_state.to_string(),
                    run_result.output.as_deref(),
                    run_result.error.as_deref(),
                    run_result.duration_ms as i64,
                    &changed_files_json,
                );

                // Log final state change
                if let Some(ref log) = log_opt {
                    let _ = log.log(Event::AgentStateChanged {
                        run_id: run_id_clone,
                        agent_id: agent_id.clone(),
                        from: AgentState::Running,
                        to: final_state.clone(),
                    });
                }

                // Broadcast final state change via WebSocket
                if let Some(ref ws) = ws_server {
                    ws.broadcast(&WsEvent::StateChanged {
                        run_id: run_id_str_clone.clone(),
                        agent_id: agent_id.clone(),
                        state: format!("{:?}", final_state).to_lowercase(),
                    })
                    .await;
                }

                Ok::<AgentResult, RouterError>(run_result)
            });
            self.active_agent_handles.lock().unwrap().push(handle);
        }

        // Wait for all agents to finish
        let mut agent_results = Vec::new();
        while let Some(res) = join_set.join_next().await {
            match res {
                Ok(Ok(agent_result)) => {
                    agent_results.push(agent_result);
                },
                Ok(Err(e)) => {
                    // Cleanup worktrees
                    for wt in &created_wts {
                        let _ = self.worktrees.cleanup_worktree(wt).await;
                    }
                    return Err(e);
                },
                Err(e) => {
                    // Cleanup worktrees
                    for wt in &created_wts {
                        let _ = self.worktrees.cleanup_worktree(wt).await;
                    }
                    return Err(RouterError::AgentError(format!(
                        "Agent task panicked or cancelled: {}",
                        e
                    )));
                },
            }
        }

        // 6b. Record estimated token usage per provider (fail-open).
        for r in &agent_results {
            let cmd = author_labels.get(&r.agent_id).cloned().unwrap_or_default();
            let tokens =
                crate::xavier_cognitive::estimate_tokens(r.output.as_deref().unwrap_or(""));
            quota_state.record_usage(&crate::xavier_cognitive::provider_for_command(&cmd), tokens);
        }
        if let Err(e) = quota_state.save(&quota_path) {
            tracing::warn!("quota state not saved (non-fatal): {e}");
        }

        // 7. Overlap detection
        let active_branches: Vec<(String, String)> = agent_results
            .iter()
            .filter(|r| r.state == AgentState::Success || r.state == AgentState::Crashed)
            .map(|r| {
                (
                    r.agent_id.clone(),
                    format!("gestalt/{}/{}", run_id, r.agent_id),
                )
            })
            .collect();

        let overlaps =
            crate::overlap::find_overlaps(std::path::Path::new("."), &base_sha, &active_branches)?;
        for overlap in &overlaps {
            self.log_event(Event::OverlapDetected {
                run_id,
                agent_a: overlap.agent_a.clone(),
                agent_b: overlap.agent_b.clone(),
                files: overlap
                    .files
                    .iter()
                    .map(|p| p.to_string_lossy().to_string())
                    .collect(),
            });
        }

        // 8. Sequential branch integration via SerialMergeQueue
        let mut merged_branches = Vec::new();
        let mut review_blocked_branches: Vec<String> = Vec::new();
        let mut conflicts = Vec::new();
        let mut has_merge_conflict = false;
        let mut preserved_worktree_path: Option<String> = None;
        let target_branch = spec
            .integration_branch
            .clone()
            .unwrap_or_else(|| "main".to_string());

        let branches_to_merge: Vec<(String, String)> = agent_results
            .iter()
            .filter(|r| r.state == AgentState::Success)
            .map(|r| {
                (
                    r.agent_id.clone(),
                    format!("gestalt/{}/{}", run_id, r.agent_id),
                )
            })
            .collect();

        if !branches_to_merge.is_empty() {
            let integrate_wt = self
                .worktrees
                .base_dir
                .join(format!("{}-{}", run_id, "_integrate"));
            self.current_worktrees
                .lock()
                .unwrap()
                .push(integrate_wt.clone());

            match self
                .worktrees
                .create_worktree(run_id, "_integrate", &base_sha)
                .await
            {
                Ok(integrate_wt_path) => {
                    let mut queue = SerialMergeQueue::new(
                        integrate_wt_path.clone(),
                        base_sha.clone(),
                        self.dry_run,
                    )
                    .with_target_branch(target_branch.clone());

                    // Optional pre-merge cross-model review (`.gestalt/review.toml`).
                    let review_gate = match std::env::current_dir()
                        .map_err(|e| e.to_string())
                        .and_then(|d| {
                            crate::cross_model_review::CrossModelReviewConfig::load_active_gate(&d)
                        }) {
                        Ok(gate) => gate,
                        Err(e) => {
                            let _ = self.worktrees.cleanup_worktree(&integrate_wt_path).await;
                            for wt in &created_wts {
                                let _ = self.worktrees.cleanup_worktree(wt).await;
                            }
                            return Err(RouterError::InvalidSpec(format!(
                                "invalid cross-model review config: {e}"
                            )));
                        },
                    };

                    for (idx, (agent_id, branch)) in branches_to_merge.iter().enumerate() {
                        if let Some(gate) = &review_gate {
                            let gate = gate.clone();
                            let repo = integrate_wt_path.clone();
                            let author = author_labels.get(agent_id).cloned().unwrap_or_default();
                            let (base, br) = (base_sha.clone(), branch.clone());
                            let decision = tokio::task::spawn_blocking(move || {
                                gate.review_branch(&repo, &author, &base, &br)
                            })
                            .await
                            .map_err(|e| RouterError::AgentError(format!("review task: {e}")))?;

                            let mut ev = BusEvent::new(
                                "gestalt",
                                if decision.allows_merge() {
                                    "review_approved"
                                } else {
                                    "review_blocked"
                                },
                                format!("{agent_id}: {}", decision.summary),
                            );
                            ev.run_id = Some(run_id.to_string());
                            ev.metadata = serde_json::to_value(&decision).unwrap_or_default();
                            self.emit_bus_event(ev);

                            if !decision.allows_merge() {
                                tracing::warn!(
                                    agent = %agent_id,
                                    verdict = ?decision.verdict,
                                    "cross-model review blocked merge of {branch}"
                                );
                                review_blocked_branches.push(branch.clone());
                                continue;
                            }
                        }
                        if let Err(e) = queue.enqueue_and_merge(agent_id, branch) {
                            let _ = self.worktrees.cleanup_worktree(&integrate_wt_path).await;
                            // Cleanup other worktrees
                            for wt in &created_wts {
                                let _ = self.worktrees.cleanup_worktree(wt).await;
                            }
                            return Err(e);
                        }

                        if !queue.conflicts.is_empty() {
                            has_merge_conflict = true;
                            if !self.dry_run {
                                // Materialize the conflicted state in the preserved integration worktree
                                // so the user can edit conflict markers, stage, and run `gestalt merge continue`.
                                let _ = run_git_command(
                                    &integrate_wt_path,
                                    &["reset", "--hard", &queue.current_commit_or_tree],
                                );
                                let _ = run_git_command(
                                    &integrate_wt_path,
                                    &[
                                        "-c",
                                        "core.hooksPath=/dev/null",
                                        "merge",
                                        "--no-commit",
                                        "--no-ff",
                                        branch,
                                    ],
                                );

                                // Protect preserved worktrees from automatic garbage collection.
                                mark_worktree_preserved(&integrate_wt_path, &run_id_str);
                                for wt in &created_wts {
                                    mark_worktree_preserved(wt, &run_id_str);
                                }

                                let remaining_branches: Vec<QueuedBranch> = branches_to_merge
                                    [idx + 1..]
                                    .iter()
                                    .map(|(aid, br)| QueuedBranch {
                                        agent_id: aid.clone(),
                                        branch: br.clone(),
                                    })
                                    .collect();

                                let conflicted_files: Vec<MergeConflictEntry> = queue
                                    .conflicts
                                    .iter()
                                    .map(|c| MergeConflictEntry {
                                        agent_id: c.agent_id.clone(),
                                        path: c.path.clone(),
                                        kind: match c.kind {
                                            Some(ConflictKind::BinaryConflict) => {
                                                "binary_conflict".to_string()
                                            },
                                            Some(ConflictKind::Overlap) => "overlap".to_string(),
                                            _ => "merge_conflict".to_string(),
                                        },
                                    })
                                    .collect();

                                let repo_dir = std::env::current_dir()
                                    .and_then(std::fs::canonicalize)
                                    .unwrap_or_else(|_| std::path::PathBuf::from("."));
                                let now = chrono::Utc::now();
                                let session = MergeSession {
                                    run_id: run_id_str.clone(),
                                    repo_dir,
                                    base_sha: base_sha.clone(),
                                    current_commit: queue.current_commit_or_tree.clone(),
                                    target_branch: target_branch.clone(),
                                    integration_worktree: integrate_wt_path.clone(),
                                    agent_worktrees: created_wts.clone(),
                                    merged_branches: queue.merged_branches.clone(),
                                    conflicting_branch: QueuedBranch {
                                        agent_id: agent_id.clone(),
                                        branch: branch.clone(),
                                    },
                                    remaining_branches,
                                    conflicted_files,
                                    status: MergeSessionStatus::Conflicted,
                                    created_at: now,
                                    updated_at: now,
                                };

                                if let Err(e) = save_session(&self.state_db, &session) {
                                    tracing::error!(
                                        "Failed to persist merge conflict session for run {}: {}",
                                        run_id,
                                        e
                                    );
                                }
                                preserved_worktree_path =
                                    Some(integrate_wt_path.to_string_lossy().to_string());
                            }
                            break;
                        }
                    }

                    merged_branches = queue.merged_branches.clone();
                    conflicts = queue.conflicts.clone();

                    if !has_merge_conflict {
                        if let Err(e) = queue.finish(spec.integration_branch.as_deref()) {
                            let _ = self.worktrees.cleanup_worktree(&integrate_wt_path).await;
                            // Cleanup other worktrees
                            for wt in &created_wts {
                                let _ = self.worktrees.cleanup_worktree(wt).await;
                            }
                            return Err(e);
                        }

                        let _ = self.worktrees.cleanup_worktree(&integrate_wt_path).await;
                    }
                },
                Err(e) => {
                    // Cleanup other worktrees
                    for wt in &created_wts {
                        let _ = self.worktrees.cleanup_worktree(wt).await;
                    }
                    return Err(e);
                },
            }
        }

        // Log Merge Conflicts
        for conflict in &conflicts {
            self.log_event(Event::MergeConflict {
                run_id,
                agent: conflict.agent_id.clone(),
                path: conflict.path.clone(),
            });
        }

        // 9. Cleanup agent worktrees ONLY when there are no unresolved merge conflicts.
        if !has_merge_conflict {
            for wt in &created_wts {
                let _ = self.worktrees.cleanup_worktree(wt).await;
            }
        }

        let run_success = conflicts.is_empty();

        // 10. Fire RunFinished Event and record final StateDb run status
        let summary = if has_merge_conflict {
            format!(
                "Run paused with {} merge conflict(s) across {} agents. Merged: {}. Preserved worktree: {}",
                conflicts.len(),
                agent_results.len(),
                merged_branches.len(),
                preserved_worktree_path.as_deref().unwrap_or("none")
            )
        } else {
            format!(
                "Completed run with {} agents. Merged: {}. Conflicts: {}.",
                agent_results.len(),
                merged_branches.len(),
                conflicts.len()
            )
        };
        self.log_event(Event::RunFinished {
            run_id,
            summary: summary.clone(),
        });

        // 10b. Emit RunFinished on the universal event bus (traceability).
        let run_id_str_for_bus = run_id.to_string();
        let bus_state = if has_merge_conflict {
            "Conflict"
        } else {
            "Success"
        };
        self.emit_bus_event(
            BusEvent::new("gestalt", "run_finished", summary.clone())
                .with_run_id(run_id_str_for_bus.clone())
                .with_project(crate::project_scope::current_project_label())
                .with_state(bus_state)
                .with_metadata(serde_json::json!({
                    "agents": agent_results.len(),
                    "merged_branches": merged_branches.len(),
                    "conflicts": conflicts.len(),
                    "success": run_success,
                    "preserved_worktree_path": preserved_worktree_path,
                    "requested_by": std::env::var("GESTALT_REQUESTED_BY").unwrap_or_else(|_| "cli".into()),
                })),
        );
        self.broadcast_ws_event(WsEvent::RunFinished {
            run_id: run_id.to_string(),
            summary: summary.clone(),
        });

        // Mark run status in StateDb ("conflicted" when paused on conflict, "completed" otherwise).
        let db_status = if has_merge_conflict {
            "conflicted"
        } else {
            "completed"
        };
        self.state_db
            .complete_run(&run_id_str, db_status)
            .map_err(|e| {
                RouterError::InvalidSpec(format!("Failed to complete run in StateDb: {}", e))
            })?;

        // Clear cancellation tracking on run exit.
        *self.current_run_id.lock().unwrap() = None;
        self.current_worktrees.lock().unwrap().clear();
        self.active_agent_handles.lock().unwrap().clear();

        // 11. POST: Archive run results as memory in Xavier
        let events_path = self
            .worktrees
            .base_dir
            .join(run_id.to_string())
            .join("events.jsonl")
            .to_string_lossy()
            .to_string();
        let duration_ms = _timer_start.elapsed().as_millis() as u64;

        // 11. POST: Archive run results — local BM25 (always) + Xavier (if available)
        let report = RunReport {
            run_id,
            task: spec.task.clone(),
            agents: agent_results.clone(),
            duration_ms,
            merged_branches: merged_branches.clone(),
            conflicts: conflicts.clone(),
            events_path: events_path.clone(),
            success: run_success,
            review_blocked_branches: review_blocked_branches.clone(),
            preserved_worktree_path: preserved_worktree_path.clone(),
        };
        let content =
            serde_json::to_string_pretty(&report.to_json()).unwrap_or_else(|_| "{}".to_string());

        // 11a. Archive locally in BM25 (always, for offline search)
        if let Some(ref engine) = self.search_engine {
            let run_path = format!("gestalt/run/{}", run_id);
            if let Err(e) = engine
                .index_document(&run_id_str, &run_path, &content, "run_result")
                .await
            {
                tracing::warn!("Local BM25 archival failed (non-fatal): {}", e);
            } else {
                tracing::info!("Run {} archived in local BM25 index", run_id);
            }
        }

        // 11b. Archive in Xavier (if available)
        let xavier_opt = self.xavier.lock().unwrap().clone();
        if let Some(ref xavier) = xavier_opt {
            let metadata = serde_json::json!({
                "run_id": run_id.to_string(),
                "task": spec.task,
                "agents": agent_results.len(),
                "duration_ms": duration_ms,
                "success": run_success,
            });

            match xavier.archive_run(&content, &run_id_str, metadata).await {
                Ok(memory_id) => {
                    tracing::info!(
                        "Xavier memory stored for run {} (memory_id={})",
                        run_id,
                        memory_id
                    );
                },
                Err(e) => {
                    tracing::warn!("Xavier archive_run failed (non-fatal): {}", e);
                },
            }
        }

        Ok(RunReport {
            run_id,
            task: spec.task,
            agents: agent_results,
            duration_ms,
            merged_branches,
            conflicts,
            events_path,
            success: run_success,
            review_blocked_branches,
            preserved_worktree_path,
        })
    }
}

// --- Retry with exponential backoff ---------------------------------------

/// Base delay before the first retry attempt.
const RETRY_BASE_DELAY_MS: u64 = 100;
/// Upper bound on any individual backoff delay.
const RETRY_MAX_DELAY_MS: u64 = 5_000;
/// Backoff multiplier applied between consecutive retry attempts.
const RETRY_MULTIPLIER: u32 = 2;

/// Compute the exponential-backoff delay for a retry index (0-based).
///
/// `delay = base * multiplier^attempt`, capped at [`RETRY_MAX_DELAY_MS`].
fn backoff_delay(attempt: u32) -> std::time::Duration {
    let mut delay = RETRY_BASE_DELAY_MS;
    for _ in 0..attempt {
        delay = delay.saturating_mul(u64::from(RETRY_MULTIPLIER));
    }
    if delay > RETRY_MAX_DELAY_MS {
        delay = RETRY_MAX_DELAY_MS;
    }
    std::time::Duration::from_millis(delay)
}

/// Returns true when `msg` describes a transient (retryable) failure.
///
/// Permanent causes (auth failure, invalid input, not found) take precedence
/// over transient ones so that, e.g., an "authentication timeout" is not retried.
fn is_transient_message(msg: &str) -> bool {
    let lower = msg.to_lowercase();

    const PERMANENT: &[&str] = &[
        "auth",
        "unauthorized",
        "forbidden",
        "permission denied",
        "401",
        "403",
        "not found",
        "no such file",
        "404",
        "invalid",
        "bad request",
        "400",
        "422",
    ];
    if PERMANENT.iter().any(|p| lower.contains(p)) {
        return false;
    }

    const TRANSIENT: &[&str] = &[
        "timeout",
        "timed out",
        "rate limit",
        "rate-limited",
        "too many requests",
        "429",
        "connection refused",
        "connection reset",
        "connection closed",
        "temporarily unavailable",
        "temporary",
        "transient",
        "service unavailable",
        "503",
        "network",
    ];
    TRANSIENT.iter().any(|t| lower.contains(t))
}

/// Returns true when a [`RouterError`] is transient and should be retried.
fn is_transient_error(err: &RouterError) -> bool {
    match err.kind {
        RouterErrorKind::Timeout => true,
        RouterErrorKind::AgentError => is_transient_message(&err.message),
        // GitError, InvalidSpec, and TimelineError are permanent by construction.
        _ => false,
    }
}

/// Returns true when an [`AgentResult`] represents a transient failure that
/// should be retried (a timeout, or a crash caused by a transient error).
fn is_transient_agent_result(state: &AgentState, error: Option<&str>) -> bool {
    match state {
        AgentState::Timeout => true,
        AgentState::Crashed => error.is_some_and(is_transient_message),
        _ => false,
    }
}

/// Annotate an optional agent error message with the number of retries used.
fn annotate_retry_count(error: Option<String>, max_retries: u32) -> String {
    match error {
        Some(e) => format!("{e} (retried {max_retries} time(s))"),
        None => format!("transient failure after {max_retries} retry attempt(s)"),
    }
}

/// Annotate a [`RouterError`] message with the number of retries used.
fn annotate_retry_error(mut err: RouterError, max_retries: u32) -> RouterError {
    err.message = format!("{} (retried {} time(s))", err.message, max_retries);
    err
}

/// Runs an agent, retrying transient failures with exponential backoff.
///
/// The initial attempt is followed by up to `max_retries` retries. Only
/// transient failures (timeouts, rate limits, connection refusals) are
/// retried; permanent errors are returned immediately. Cancellation is honored
/// implicitly: if this future is dropped during a backoff sleep (e.g. the
/// parent run is aborted), no further retry is scheduled.
async fn run_agent_with_retry(
    runner: &dyn AgentRunner,
    spec: &AgentSpec,
    worktree: &std::path::Path,
    task: &str,
    timeout: std::time::Duration,
    max_retries: u32,
    agent_id: &str,
) -> Result<AgentResult, RouterError> {
    let mut attempt: u32 = 0;

    loop {
        match runner.run(spec, worktree, task, timeout).await {
            Ok(result) => {
                if !is_transient_agent_result(&result.state, result.error.as_deref()) {
                    return Ok(result);
                }

                if attempt >= max_retries {
                    let mut result = result;
                    result.error = Some(annotate_retry_count(result.error, max_retries));
                    return Ok(result);
                }

                let delay = backoff_delay(attempt);
                tracing::warn!(
                    agent_id = %agent_id,
                    attempt = attempt + 1,
                    retry_in_ms = delay.as_millis() as u64,
                    state = %result.state,
                    "transient agent failure; retrying with exponential backoff"
                );
                tokio::time::sleep(delay).await;
                attempt += 1;
            },
            Err(e) => {
                if !is_transient_error(&e) {
                    return Err(e);
                }

                if attempt >= max_retries {
                    return Err(annotate_retry_error(e, max_retries));
                }

                let delay = backoff_delay(attempt);
                tracing::warn!(
                    agent_id = %agent_id,
                    attempt = attempt + 1,
                    retry_in_ms = delay.as_millis() as u64,
                    error = %e.message,
                    "transient agent error; retrying with exponential backoff"
                );
                tokio::time::sleep(delay).await;
                attempt += 1;
            },
        }
    }
}

pub struct GitOutput {
    pub success: bool,
    pub stdout: String,
    pub stderr: String,
}

fn run_git_command(repo_dir: &std::path::Path, args: &[&str]) -> Result<GitOutput, String> {
    let output = std::process::Command::new("git")
        .args(args)
        .current_dir(repo_dir)
        .output()
        .map_err(|e| e.to_string())?;

    Ok(GitOutput {
        success: output.status.success(),
        stdout: String::from_utf8_lossy(&output.stdout).trim().to_string(),
        stderr: String::from_utf8_lossy(&output.stderr).trim().to_string(),
    })
}

pub struct SerialMergeQueue {
    pub dry_run: bool,
    pub base_sha: String,
    pub current_commit_or_tree: String,
    pub merged_branches: Vec<String>,
    pub conflicts: Vec<ConflictInfo>,
    pub repo_dir: std::path::PathBuf,
    pub binary_mods: HashMap<String, String>, // file_path -> agent_id
    pub target_branch: Option<String>,
}

impl SerialMergeQueue {
    pub fn new(repo_dir: std::path::PathBuf, base_sha: String, dry_run: bool) -> Self {
        Self {
            dry_run,
            base_sha: base_sha.clone(),
            current_commit_or_tree: base_sha,
            merged_branches: Vec::new(),
            conflicts: Vec::new(),
            repo_dir,
            binary_mods: HashMap::new(),
            target_branch: None,
        }
    }

    pub fn with_target_branch(mut self, target_branch: String) -> Self {
        self.target_branch = Some(target_branch);
        self
    }

    fn conflict_worktree_path(&self) -> Option<String> {
        if self.dry_run {
            None
        } else {
            Some(self.repo_dir.to_string_lossy().to_string())
        }
    }

    /// Enqueues and attempts to merge a branch into the current integrated commit/tree.
    /// If successful, updates the current_commit_or_tree and adds to merged_branches.
    /// If it fails due to conflict, rolls back (does not update current_commit_or_tree) and records conflict.
    pub fn enqueue_and_merge(&mut self, agent_id: &str, branch: &str) -> Result<(), RouterError> {
        // 1. Detect binary files modified by this branch
        let args = ["diff", "--numstat", &self.base_sha, branch];
        let git_out = match run_git_command(&self.repo_dir, &args) {
            Ok(out) => out,
            Err(e) => {
                return Err(RouterError::GitError(format!(
                    "Failed to run git diff --numstat for {}: {}",
                    agent_id, e
                )));
            },
        };
        if !git_out.success {
            return Err(RouterError::GitError(format!(
                "Failed to run git diff --numstat for {}: {}",
                agent_id, git_out.stderr
            )));
        }

        let mut branch_binary_mods = Vec::new();
        for line in git_out.stdout.lines() {
            let parts: Vec<&str> = line.split('\t').collect();
            if parts.len() >= 3 && parts[0] == "-" && parts[1] == "-" {
                branch_binary_mods.push(parts[2].to_string());
            }
        }

        // Check for binary conflicts
        let mut has_conflict = false;
        let wt_path = self.conflict_worktree_path();
        for path in &branch_binary_mods {
            if let Some(_existing_agent) = self.binary_mods.get(path) {
                // Conflict detected!
                self.conflicts.push(ConflictInfo {
                    agent_id: agent_id.to_string(),
                    path: path.clone(),
                    kind: Some(ConflictKind::BinaryConflict),
                    target_branch: self.target_branch.clone(),
                    worktree_path: wt_path.clone(),
                });
                has_conflict = true;
            }
        }

        if has_conflict {
            // Auto-rollback/discard this merge: do not update current_commit_or_tree
            return Ok(());
        }

        // 2. Perform merge using git merge-tree
        let merge_args = [
            "merge-tree",
            "--write-tree",
            "--merge-base",
            &self.base_sha,
            &self.current_commit_or_tree,
            branch,
        ];
        let merge_out = match run_git_command(&self.repo_dir, &merge_args) {
            Ok(out) => out,
            Err(e) => {
                return Err(RouterError::GitError(format!(
                    "Failed to execute git merge-tree: {}",
                    e
                )));
            },
        };

        if merge_out.success {
            let merged_tree = merge_out.stdout.trim().to_string();
            if self.dry_run {
                // In dry_run mode, simulate merge without writing any commit object.
                // We just update current_commit_or_tree to the merged tree SHA.
                self.current_commit_or_tree = merged_tree;
                self.merged_branches.push(branch.to_string());
                for path in branch_binary_mods {
                    self.binary_mods.insert(path, agent_id.to_string());
                }
            } else {
                // Create intermediate commit so we have parent references and tree structure
                let commit_args = [
                    "-c",
                    "core.hooksPath=/dev/null",
                    "commit-tree",
                    &merged_tree,
                    "-p",
                    &self.current_commit_or_tree,
                    "-p",
                    branch,
                    "-m",
                    &format!("gestalt: intermediate merge of {}", agent_id),
                ];
                let commit_out = match run_git_command(&self.repo_dir, &commit_args) {
                    Ok(out) => out,
                    Err(e) => {
                        return Err(RouterError::GitError(format!(
                            "Failed to execute git commit-tree: {}",
                            e
                        )));
                    },
                };
                if commit_out.success {
                    self.current_commit_or_tree = commit_out.stdout.trim().to_string();
                    self.merged_branches.push(branch.to_string());
                    for path in branch_binary_mods {
                        self.binary_mods.insert(path, agent_id.to_string());
                    }
                } else {
                    // rollback!
                    self.conflicts.push(ConflictInfo {
                        agent_id: agent_id.to_string(),
                        path: format!("commit-tree-failed: {}", commit_out.stderr),
                        kind: Some(ConflictKind::MergeConflict),
                        target_branch: self.target_branch.clone(),
                        worktree_path: wt_path.clone(),
                    });
                }
            }
        } else {
            // rollback! Parse conflicts from BOTH stdout and stderr
            let err_msg = format!("{}\n{}", merge_out.stdout, merge_out.stderr);
            let mut files = Vec::new();
            for line in err_msg.lines() {
                if line.starts_with("Conflict") || line.contains("conflict") {
                    if let Some(idx) = line.find("in ") {
                        let p = &line[idx + 3..];
                        files.push(p.trim().to_string());
                    } else {
                        let words: Vec<&str> = line.split_whitespace().collect();
                        if !words.is_empty() {
                            files.push(words[words.len() - 1].trim().to_string());
                        }
                    }
                }
            }
            if files.is_empty() {
                files.push(format!("conflict-in-branch-{}", branch));
            }
            files.sort();
            files.dedup();
            for f in files {
                self.conflicts.push(ConflictInfo {
                    agent_id: agent_id.to_string(),
                    path: f,
                    kind: Some(ConflictKind::MergeConflict),
                    target_branch: self.target_branch.clone(),
                    worktree_path: wt_path.clone(),
                });
            }
        }

        Ok(())
    }

    /// Complete integration and return the final merge commit SHA (if not dry-run).
    ///
    /// Never updates `refs/heads/<integration_branch>` while unresolved conflicts remain.
    pub fn finish(self, integration_branch: Option<&str>) -> Result<String, RouterError> {
        if self.dry_run || !self.conflicts.is_empty() {
            // In dry-run mode or when conflicts exist, do not update the target ref.
            Ok(String::new())
        } else {
            let final_sha = self.current_commit_or_tree.clone();

            // Update the local target integration branch to point to final_sha
            let integration_branch_name = integration_branch.unwrap_or("main");
            let ref_args = [
                "update-ref",
                &format!("refs/heads/{}", integration_branch_name),
                &final_sha,
            ];
            let _ = run_git_command(&self.repo_dir, &ref_args);

            Ok(final_sha)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn setup_test_git_repo(dir: &std::path::Path) -> String {
        let _ = run_git_command(dir, &["init", "-b", "main"]).unwrap();
        let _ = run_git_command(dir, &["config", "user.name", "Test"]).unwrap();
        let _ = run_git_command(dir, &["config", "user.email", "test@example.com"]).unwrap();

        fs::write(dir.join("file1.txt"), "Initial file 1\n").unwrap();
        fs::write(dir.join("file2.txt"), "Initial file 2\n").unwrap();
        let _ = run_git_command(dir, &["add", "."]).unwrap();
        let _ = run_git_command(dir, &["commit", "-m", "initial commit"]).unwrap();

        run_git_command(dir, &["rev-parse", "HEAD"]).unwrap().stdout
    }

    #[test]
    fn test_serial_merge_queue_success() {
        let temp =
            std::env::temp_dir().join(format!("gestalt_test_success_{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&temp).unwrap();

        let base_sha = setup_test_git_repo(&temp);

        // create branch 1
        run_git_command(&temp, &["checkout", "-b", "agent-1-branch"]).unwrap();
        fs::write(temp.join("file1.txt"), "Agent 1 content\n").unwrap();
        run_git_command(&temp, &["commit", "-am", "agent 1 change"]).unwrap();

        // create branch 2
        run_git_command(&temp, &["checkout", "main"]).unwrap();
        run_git_command(&temp, &["checkout", "-b", "agent-2-branch"]).unwrap();
        fs::write(temp.join("file2.txt"), "Agent 2 content\n").unwrap();
        run_git_command(&temp, &["commit", "-am", "agent 2 change"]).unwrap();

        let mut queue = SerialMergeQueue::new(temp.clone(), base_sha, false);
        queue
            .enqueue_and_merge("agent-1", "agent-1-branch")
            .unwrap();
        queue
            .enqueue_and_merge("agent-2", "agent-2-branch")
            .unwrap();

        assert_eq!(queue.merged_branches.len(), 2);
        assert!(queue.conflicts.is_empty());

        let final_sha = queue.finish(None).unwrap();
        assert!(!final_sha.is_empty());

        let _ = fs::remove_dir_all(&temp);
    }

    #[test]
    fn test_serial_merge_queue_rollback_on_conflict() {
        let temp =
            std::env::temp_dir().join(format!("gestalt_test_rollback_{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&temp).unwrap();

        let base_sha = setup_test_git_repo(&temp);

        // create branch 1
        run_git_command(&temp, &["checkout", "-b", "agent-1-branch"]).unwrap();
        fs::write(temp.join("file1.txt"), "Agent 1 conflicting change\n").unwrap();
        run_git_command(&temp, &["commit", "-am", "agent 1 change"]).unwrap();

        // create branch 2
        run_git_command(&temp, &["checkout", "main"]).unwrap();
        run_git_command(&temp, &["checkout", "-b", "agent-2-branch"]).unwrap();
        fs::write(temp.join("file1.txt"), "Agent 2 conflicting change\n").unwrap();
        run_git_command(&temp, &["commit", "-am", "agent 2 change"]).unwrap();

        let mut queue = SerialMergeQueue::new(temp.clone(), base_sha, false);
        queue
            .enqueue_and_merge("agent-1", "agent-1-branch")
            .unwrap();

        let commit_after_agent_1 = queue.current_commit_or_tree.clone();

        queue
            .enqueue_and_merge("agent-2", "agent-2-branch")
            .unwrap();

        assert_eq!(queue.merged_branches.len(), 1);
        assert_eq!(queue.merged_branches[0], "agent-1-branch");
        assert!(!queue.conflicts.is_empty());
        assert_eq!(queue.conflicts[0].agent_id, "agent-2");

        assert_eq!(queue.current_commit_or_tree, commit_after_agent_1);

        let _ = fs::remove_dir_all(&temp);
    }

    #[test]
    fn test_serial_merge_queue_dry_run() {
        let temp =
            std::env::temp_dir().join(format!("gestalt_test_dry_run_{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&temp).unwrap();

        let base_sha = setup_test_git_repo(&temp);

        // create branch 1
        run_git_command(&temp, &["checkout", "-b", "agent-1-branch"]).unwrap();
        fs::write(temp.join("file1.txt"), "Agent 1 content\n").unwrap();
        run_git_command(&temp, &["commit", "-am", "agent 1 change"]).unwrap();

        // create branch 2
        run_git_command(&temp, &["checkout", "main"]).unwrap();
        run_git_command(&temp, &["checkout", "-b", "agent-2-branch"]).unwrap();
        fs::write(temp.join("file2.txt"), "Agent 2 content\n").unwrap();
        run_git_command(&temp, &["commit", "-am", "agent 2 change"]).unwrap();

        let mut queue = SerialMergeQueue::new(temp.clone(), base_sha, true);
        queue
            .enqueue_and_merge("agent-1", "agent-1-branch")
            .unwrap();
        queue
            .enqueue_and_merge("agent-2", "agent-2-branch")
            .unwrap();

        assert_eq!(queue.merged_branches.len(), 2);
        assert!(queue.conflicts.is_empty());

        let final_sha = queue.finish(None).unwrap();
        assert!(final_sha.is_empty());

        let _ = fs::remove_dir_all(&temp);
    }

    #[test]
    fn test_serial_merge_queue_finish_does_not_update_target_ref_on_conflict() {
        let temp = std::env::temp_dir().join(format!(
            "gestalt_test_no_ref_update_{}",
            uuid::Uuid::new_v4()
        ));
        fs::create_dir_all(&temp).unwrap();

        let base_sha = setup_test_git_repo(&temp);

        // create branch 1
        run_git_command(&temp, &["checkout", "-b", "agent-1-branch"]).unwrap();
        fs::write(temp.join("file1.txt"), "Agent 1 conflict\n").unwrap();
        run_git_command(&temp, &["commit", "-am", "agent 1 change"]).unwrap();

        // create branch 2 conflicting on file1.txt
        run_git_command(&temp, &["checkout", "main"]).unwrap();
        run_git_command(&temp, &["checkout", "-b", "agent-2-branch"]).unwrap();
        fs::write(temp.join("file1.txt"), "Agent 2 conflict\n").unwrap();
        run_git_command(&temp, &["commit", "-am", "agent 2 change"]).unwrap();

        run_git_command(&temp, &["checkout", "main"]).unwrap();

        let mut queue = SerialMergeQueue::new(temp.clone(), base_sha.clone(), false)
            .with_target_branch("main".to_string());
        queue
            .enqueue_and_merge("agent-1", "agent-1-branch")
            .unwrap();
        queue
            .enqueue_and_merge("agent-2", "agent-2-branch")
            .unwrap();

        assert_eq!(queue.conflicts.len(), 1);
        assert_eq!(queue.conflicts[0].agent_id, "agent-2");
        assert_eq!(queue.conflicts[0].path, "file1.txt");
        assert_eq!(queue.conflicts[0].kind, Some(ConflictKind::MergeConflict));
        assert_eq!(queue.conflicts[0].target_branch.as_deref(), Some("main"));
        assert!(queue.conflicts[0].worktree_path.is_some());

        // Calling finish on a conflicted queue MUST NOT update refs/heads/main
        let final_sha = queue.finish(Some("main")).unwrap();
        assert!(final_sha.is_empty());
        let main_sha = run_git_command(&temp, &["rev-parse", "refs/heads/main"])
            .unwrap()
            .stdout;
        assert_eq!(main_sha, base_sha);

        let _ = fs::remove_dir_all(&temp);
    }
}

#[cfg(test)]
mod retry_tests {
    use super::*;
    use std::collections::VecDeque;
    use std::path::Path;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Mutex;

    enum MockOutcome {
        TransientResult,
        PermanentResult,
        SuccessResult,
        TransientError,
        PermanentError,
    }

    struct MockRunner {
        queue: Mutex<VecDeque<MockOutcome>>,
        calls: AtomicUsize,
    }

    impl MockRunner {
        fn with_outcomes(outcomes: Vec<MockOutcome>) -> Self {
            Self {
                queue: Mutex::new(outcomes.into()),
                calls: AtomicUsize::new(0),
            }
        }
    }

    fn agent_result(state: AgentState, error: Option<&str>) -> AgentResult {
        AgentResult {
            agent_id: "mock".to_string(),
            state,
            output: None,
            error: error.map(str::to_string),
            branch: None,
            changed_files: Vec::new(),
            duration_ms: 0,
            run_id: None,
            worktree_path: None,
        }
    }

    #[async_trait::async_trait]
    impl AgentRunner for MockRunner {
        async fn run(
            &self,
            _spec: &AgentSpec,
            _worktree: &Path,
            _task: &str,
            _timeout: std::time::Duration,
        ) -> Result<AgentResult, RouterError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            let outcome = self.queue.lock().unwrap().pop_front().unwrap();
            match outcome {
                MockOutcome::TransientResult => Ok(agent_result(
                    AgentState::Timeout,
                    Some("Agent process timed out"),
                )),
                MockOutcome::PermanentResult => Ok(agent_result(
                    AgentState::Crashed,
                    Some("authentication failed"),
                )),
                MockOutcome::SuccessResult => Ok(agent_result(AgentState::Success, None)),
                MockOutcome::TransientError => Err(RouterError::agent_error("connection refused")),
                MockOutcome::PermanentError => Err(RouterError::invalid_spec("not found")),
            }
        }
    }

    #[test]
    fn backoff_delay_grows_exponentially_and_caps() {
        assert_eq!(backoff_delay(0), std::time::Duration::from_millis(100));
        assert_eq!(backoff_delay(1), std::time::Duration::from_millis(200));
        assert_eq!(backoff_delay(2), std::time::Duration::from_millis(400));
        assert_eq!(backoff_delay(3), std::time::Duration::from_millis(800));
        assert_eq!(backoff_delay(4), std::time::Duration::from_millis(1600));
        assert_eq!(backoff_delay(5), std::time::Duration::from_millis(3200));
        assert_eq!(backoff_delay(6), std::time::Duration::from_millis(5000));
        assert_eq!(backoff_delay(10), std::time::Duration::from_millis(5000));
        assert_eq!(backoff_delay(100), std::time::Duration::from_millis(5000));
    }

    #[test]
    fn transient_message_classification() {
        for m in [
            "request timed out",
            "rate limit exceeded",
            "HTTP 429 too many requests",
            "connection refused",
            "temporarily unavailable",
            "service unavailable (503)",
        ] {
            assert!(is_transient_message(m), "expected transient: {m}");
        }

        for m in [
            "authentication failed",
            "401 unauthorized",
            "403 forbidden",
            "not found",
            "no such file or directory",
            "invalid input",
            "bad request (400)",
        ] {
            assert!(!is_transient_message(m), "expected permanent: {m}");
        }

        // Permanent causes take precedence over transient ones.
        assert!(!is_transient_message("authentication timeout"));
    }

    #[test]
    fn transient_error_kind_classification() {
        assert!(is_transient_error(&RouterError::timeout("timed out")));
        assert!(is_transient_error(&RouterError::agent_error(
            "connection refused"
        )));
        assert!(!is_transient_error(&RouterError::agent_error(
            "authentication failed"
        )));
        assert!(!is_transient_error(&RouterError::invalid_spec("bad spec")));
        assert!(!is_transient_error(&RouterError::git_error("git failure")));
        assert!(!is_transient_error(&RouterError::timeline_error(
            "timeline error"
        )));
    }

    #[test]
    fn transient_agent_result_classification() {
        assert!(is_transient_agent_result(&AgentState::Timeout, None));
        assert!(is_transient_agent_result(
            &AgentState::Crashed,
            Some("rate limit exceeded")
        ));
        assert!(!is_transient_agent_result(
            &AgentState::Crashed,
            Some("authentication failed")
        ));
        assert!(!is_transient_agent_result(&AgentState::Success, None));
        assert!(!is_transient_agent_result(&AgentState::NoChanges, None));
        assert!(!is_transient_agent_result(&AgentState::Quarantined, None));
    }

    fn mock_spec() -> AgentSpec {
        AgentSpec {
            id: "mock".to_string(),
            command: "true".to_string(),
            args: Vec::new(),
            allowed_paths: None,
            env: None,
            capabilities: Vec::new(),
        }
    }

    #[tokio::test]
    async fn retries_transient_then_succeeds() {
        let runner = MockRunner::with_outcomes(vec![
            MockOutcome::TransientError,
            MockOutcome::TransientResult,
            MockOutcome::SuccessResult,
        ]);

        let result = run_agent_with_retry(
            &runner,
            &mock_spec(),
            Path::new("/tmp"),
            "task",
            std::time::Duration::from_secs(1),
            3,
            "mock",
        )
        .await
        .unwrap();

        assert_eq!(result.state, AgentState::Success);
        assert_eq!(runner.calls.load(Ordering::SeqCst), 3);
    }

    #[tokio::test]
    async fn exhausts_retries_and_annotates_error() {
        let runner = MockRunner::with_outcomes(vec![
            MockOutcome::TransientError,
            MockOutcome::TransientError,
        ]);

        let err = run_agent_with_retry(
            &runner,
            &mock_spec(),
            Path::new("/tmp"),
            "task",
            std::time::Duration::from_secs(1),
            1,
            "mock",
        )
        .await
        .unwrap_err();

        assert!(err.message.contains("retried 1 time(s)"), "{}", err.message);
        assert_eq!(runner.calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn does_not_retry_permanent_error() {
        let runner = MockRunner::with_outcomes(vec![MockOutcome::PermanentError]);

        let err = run_agent_with_retry(
            &runner,
            &mock_spec(),
            Path::new("/tmp"),
            "task",
            std::time::Duration::from_secs(1),
            3,
            "mock",
        )
        .await
        .unwrap_err();

        assert_eq!(err.kind, RouterErrorKind::InvalidSpec);
        assert_eq!(runner.calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn does_not_retry_permanent_result() {
        let runner = MockRunner::with_outcomes(vec![MockOutcome::PermanentResult]);

        let result = run_agent_with_retry(
            &runner,
            &mock_spec(),
            Path::new("/tmp"),
            "task",
            std::time::Duration::from_secs(1),
            3,
            "mock",
        )
        .await
        .unwrap();

        assert_eq!(result.state, AgentState::Crashed);
        assert_eq!(runner.calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn annotate_retry_count_formats() {
        assert_eq!(
            annotate_retry_count(Some("timed out".to_string()), 3),
            "timed out (retried 3 time(s))"
        );
        assert_eq!(
            annotate_retry_count(None, 2),
            "transient failure after 2 retry attempt(s)"
        );
    }
}
