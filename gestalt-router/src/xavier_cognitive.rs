//! Xavier Cognitive Loop for Gestalt (`FEAT-GT-024`, `FEAT-GT-026`, `FEAT-GT-027`, `FEAT-GT-028`).
//!
//! Zero-MCP, CLI-first cognitive integration:
//! - `FEAT-GT-024`: Compact `XAVIER_CONTEXT` builder with strict character/token budget (fail-open).
//! - `FEAT-GT-026`: Structured `kind=decision` memory records.
//! - `FEAT-GT-027`: Execution-gated `ThinkingLoop` trigger policy (avoids empty cron noise).
//! - `FEAT-GT-028`: Local `InsightApprovalQueue` (`.gestalt/pending-insights.json`) for human/CLI review.

use crate::exec_validation::{validate_bare_non_shell_program, ProgramValidationError};
use crate::shadow_collector::stable_dedup_key;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::fs;
use std::path::Path;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CognitiveConfig {
    #[serde(default = "default_true")]
    pub auto_inject_context: bool,
    /// Hard ceiling for injected `XAVIER_CONTEXT` to protect agent token budgets
    #[serde(default = "default_max_context_chars")]
    pub max_context_chars: usize,
    #[serde(default = "default_recall_limit")]
    pub recall_limit: usize,
    /// Minimum new executions before `ThinkingLoop` cron triggers (`FEAT-GT-027`)
    #[serde(default = "default_min_executions")]
    pub min_executions_for_thinking: u64,
    /// Minimum seconds between automated thinking runs
    #[serde(default = "default_min_interval_secs")]
    pub min_thinking_interval_secs: u64,
    /// Bare executable name for Xavier CLI (never a shell)
    #[serde(default = "default_xavier_cli")]
    pub xavier_cli: String,
}

fn default_true() -> bool {
    true
}
fn default_max_context_chars() -> usize {
    3_200
}
fn default_recall_limit() -> usize {
    6
}
fn default_min_executions() -> u64 {
    5
}
fn default_min_interval_secs() -> u64 {
    3_600
}
fn default_xavier_cli() -> String {
    "xavier".to_string()
}

impl Default for CognitiveConfig {
    fn default() -> Self {
        Self {
            auto_inject_context: true,
            max_context_chars: default_max_context_chars(),
            recall_limit: default_recall_limit(),
            min_executions_for_thinking: default_min_executions(),
            min_thinking_interval_secs: default_min_interval_secs(),
            xavier_cli: default_xavier_cli(),
        }
    }
}

impl CognitiveConfig {
    pub fn load_from_repo(repo_root: &Path) -> Result<Self, String> {
        let path = repo_root.join(".gestalt").join("cognitive.toml");
        if !path.exists() {
            return Ok(Self::default());
        }
        let raw = fs::read_to_string(&path)
            .map_err(|e| format!("Failed reading {}: {e}", path.display()))?;
        let parsed: Self =
            toml::from_str(&raw).map_err(|e| format!("Invalid TOML in {}: {e}", path.display()))?;
        parsed.validate()?;
        Ok(parsed)
    }

    pub fn validate(&self) -> Result<(), String> {
        let cli = self.xavier_cli.trim();
        validate_bare_non_shell_program(cli).map_err(|err| match err {
            ProgramValidationError::Empty | ProgramValidationError::ContainsPathSeparator => {
                format!("xavier_cli must be a bare executable name: '{cli}'")
            },
            ProgramValidationError::DisallowedShell => {
                format!("Shell interpreter '{cli}' is disallowed as xavier_cli")
            },
        })?;
        Ok(())
    }
}

/// Compact recalled memory entry (stripped of embeddings and raw blobs).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CompactRecallItem {
    pub id: String,
    pub kind: String,
    pub summary: String,
}

/// Parses Xavier CLI `--json` recall output into compact items, stripping heavy fields.
pub fn parse_xavier_recall_json(raw_json: &str, max_items: usize) -> Vec<CompactRecallItem> {
    let Ok(val) = serde_json::from_str::<Value>(raw_json) else {
        return Vec::new();
    };
    let arr = match val {
        Value::Array(items) => items,
        Value::Object(mut map) => map
            .remove("results")
            .or_else(|| map.remove("items"))
            .and_then(|v| v.as_array().cloned())
            .unwrap_or_default(),
        _ => Vec::new(),
    };

    arr.into_iter()
        .take(max_items)
        .filter_map(|item| {
            let id = item
                .get("id")
                .and_then(|v| v.as_str())
                .unwrap_or("mem")
                .to_string();
            let kind = item
                .get("kind")
                .and_then(|v| v.as_str())
                .unwrap_or("memory")
                .to_string();
            let text = item
                .get("summary")
                .or_else(|| item.get("content"))
                .or_else(|| item.get("text"))
                .and_then(|v| v.as_str())?
                .trim();
            if text.is_empty() {
                return None;
            }
            let compact: String = text.chars().take(280).collect();
            Some(CompactRecallItem {
                id,
                kind,
                summary: compact,
            })
        })
        .collect()
}

/// Formats recalled items into a bounded `XAVIER_CONTEXT` string (`FEAT-GT-024`).
pub fn format_xavier_context(items: &[CompactRecallItem], max_chars: usize) -> Option<String> {
    if items.is_empty() || max_chars == 0 {
        return None;
    }
    let mut out = String::from("# XAVIER_CONTEXT (compact)\n");
    for item in items {
        let line = format!("- [{}|{}] {}\n", item.kind, item.id, item.summary);
        if out.chars().count() + line.chars().count() > max_chars {
            break;
        }
        out.push_str(&line);
    }
    if out.lines().count() <= 1 {
        return None;
    }
    Some(out)
}

/// Structured `kind=decision` memory payload (`FEAT-GT-026`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DecisionMemory {
    pub kind: String,
    pub project_id: String,
    pub title: String,
    pub decision: String,
    pub rationale: String,
    pub source_run_id: Option<String>,
    pub dedup_key: String,
}

impl DecisionMemory {
    pub fn new(
        project_id: &str,
        title: &str,
        decision: &str,
        rationale: &str,
        source_run_id: Option<String>,
    ) -> Self {
        let dedup_key = stable_dedup_key("decision", &[project_id, title, decision]);
        Self {
            kind: "decision".to_string(),
            project_id: project_id.to_string(),
            title: title.trim().to_string(),
            decision: decision.trim().to_string(),
            rationale: rationale.trim().to_string(),
            source_run_id,
            dedup_key,
        }
    }
}

/// Execution-gated `ThinkingLoop` trigger check (`FEAT-GT-027`).
pub fn should_trigger_thinking(
    new_executions: u64,
    elapsed_secs_since_last: u64,
    cfg: &CognitiveConfig,
    force: bool,
) -> bool {
    if force {
        return true;
    }
    new_executions >= cfg.min_executions_for_thinking
        && elapsed_secs_since_last >= cfg.min_thinking_interval_secs
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum InsightStatus {
    Pending,
    Approved,
    Rejected,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PendingInsight {
    pub id: String,
    pub project_id: String,
    pub category: String,
    pub content: String,
    pub status: InsightStatus,
    pub reviewer_note: Option<String>,
}

/// File-backed approval queue for synthesized insights (`FEAT-GT-028`).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct InsightApprovalQueue {
    #[serde(default)]
    pub insights: Vec<PendingInsight>,
}

impl InsightApprovalQueue {
    pub fn load_or_default(path: &Path) -> Result<Self, String> {
        if !path.exists() {
            return Ok(Self::default());
        }
        let raw = fs::read_to_string(path)
            .map_err(|e| format!("Failed reading {}: {e}", path.display()))?;
        serde_json::from_str(&raw).map_err(|e| format!("Invalid JSON in {}: {e}", path.display()))
    }

    pub fn save(&self, path: &Path) -> Result<(), String> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)
                .map_err(|e| format!("Failed creating dir {}: {e}", parent.display()))?;
        }
        let raw = serde_json::to_string_pretty(self)
            .map_err(|e| format!("Failed serializing insight queue: {e}"))?;
        fs::write(path, raw).map_err(|e| format!("Failed writing {}: {e}", path.display()))
    }

    /// Enqueues a synthesized insight idempotently (deduplicated by deterministic id).
    pub fn enqueue(&mut self, project_id: &str, category: &str, content: &str) -> String {
        let id = stable_dedup_key("ins", &[project_id, category, content]);
        if !self.insights.iter().any(|i| i.id == id) {
            self.insights.push(PendingInsight {
                id: id.clone(),
                project_id: project_id.to_string(),
                category: category.to_string(),
                content: content.trim().to_string(),
                status: InsightStatus::Pending,
                reviewer_note: None,
            });
        }
        id
    }

    pub fn set_status(
        &mut self,
        id: &str,
        status: InsightStatus,
        note: Option<String>,
    ) -> Result<&PendingInsight, String> {
        let item = self
            .insights
            .iter_mut()
            .find(|i| i.id == id)
            .ok_or_else(|| format!("Insight not found: {id}"))?;
        item.status = status;
        item.reviewer_note = note;
        Ok(item)
    }

    pub fn pending(&self) -> Vec<&PendingInsight> {
        self.insights
            .iter()
            .filter(|i| i.status == InsightStatus::Pending)
            .collect()
    }
}

/// Normalizes provider aliases across review & quota modules (e.g. `open_ai` -> `openai`).
pub fn canonical_provider_key(raw: &str) -> String {
    match raw.trim().to_ascii_lowercase().as_str() {
        "open_ai" | "openai" | "codex" | "gpt" => "openai".to_string(),
        "anthropic" | "claude" | "claude_code" => "anthropic".to_string(),
        "google" | "gemini" | "gemini_cli" | "antigravity" => "google".to_string(),
        "local" | "ollama" => "local".to_string(),
        other => other.to_string(),
    }
}

/// Fast character-based token estimate (~4 chars/token) for CLI harnesses without native usage stats.
pub fn estimate_tokens(text: &str) -> u64 {
    let chars = text.chars().count() as u64;
    chars.div_ceil(4)
}

/// Runs `cmd` (explicit argv, never a shell) and waits at most `timeout`.
/// stdout/stderr are drained on helper threads so a chatty child cannot
/// deadlock on a full pipe. On timeout the child is killed and an error returned.
pub fn output_with_timeout(
    mut cmd: std::process::Command,
    timeout: std::time::Duration,
) -> Result<std::process::Output, String> {
    use std::io::Read;
    use std::process::Stdio;

    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("spawn failed: {e}"))?;
    let mut so = child.stdout.take();
    let mut se = child.stderr.take();
    let t_out = std::thread::spawn(move || {
        let mut b = Vec::new();
        if let Some(s) = so.as_mut() {
            let _ = s.read_to_end(&mut b);
        }
        b
    });
    let t_err = std::thread::spawn(move || {
        let mut b = Vec::new();
        if let Some(s) = se.as_mut() {
            let _ = s.read_to_end(&mut b);
        }
        b
    });
    let start = std::time::Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break st,
            Ok(None) if start.elapsed() >= timeout => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("timed out after {}s", timeout.as_secs()));
            },
            Ok(None) => std::thread::sleep(std::time::Duration::from_millis(50)),
            Err(e) => return Err(format!("wait failed: {e}")),
        }
    };
    Ok(std::process::Output {
        status,
        stdout: t_out.join().unwrap_or_default(),
        stderr: t_err.join().unwrap_or_default(),
    })
}

/// `FEAT-GT-024`: `xavier recall <goal> --limit N --json` → bounded `XAVIER_CONTEXT`.
/// Fail-open: a missing CLI, timeout, non-zero exit or empty result yields `None`.
pub fn recall_context_via_cli(
    cfg: &CognitiveConfig,
    goal: &str,
    timeout: std::time::Duration,
) -> Option<String> {
    if !cfg.auto_inject_context || cfg.validate().is_err() {
        return None;
    }
    let mut cmd = std::process::Command::new(cfg.xavier_cli.trim());
    cmd.arg("recall")
        .arg(goal)
        .arg("--limit")
        .arg(cfg.recall_limit.to_string())
        .arg("--json");
    let out = output_with_timeout(cmd, timeout).ok()?;
    if !out.status.success() {
        return None;
    }
    let items = parse_xavier_recall_json(&String::from_utf8_lossy(&out.stdout), cfg.recall_limit);
    format_xavier_context(&items, cfg.max_context_chars)
}

/// Canonical quota provider for an agent command (`/usr/bin/codex` → `openai`).
/// Unknown commands map to their lower-cased file stem.
pub fn provider_for_command(command: &str) -> String {
    // Split on both separators so Windows paths parse on Unix and vice versa.
    let file = command.trim().rsplit(['/', '\\']).next().unwrap_or("");
    let stem = file
        .strip_suffix(".exe")
        .or_else(|| file.strip_suffix(".EXE"))
        .unwrap_or(file);
    canonical_provider_key(stem)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn provider_for_command_strips_path_and_canonicalizes() {
        assert_eq!(provider_for_command("/usr/local/bin/codex"), "openai");
        assert_eq!(provider_for_command("claude"), "anthropic");
        assert_eq!(provider_for_command("C:\\tools\\gemini.exe"), "google");
        assert_eq!(provider_for_command("mytool"), "mytool");
    }

    #[cfg(unix)]
    #[test]
    fn output_with_timeout_kills_slow_child() {
        let mut cmd = std::process::Command::new("sleep");
        cmd.arg("10");
        let start = std::time::Instant::now();
        let res = output_with_timeout(cmd, std::time::Duration::from_secs(1));
        assert!(res.unwrap_err().contains("timed out"));
        assert!(start.elapsed() < std::time::Duration::from_secs(5));
    }

    #[test]
    fn recall_is_fail_open_when_cli_missing_or_disabled() {
        let cfg = CognitiveConfig {
            xavier_cli: "definitely-not-a-real-xavier-binary".to_string(),
            ..CognitiveConfig::default()
        };
        let t = std::time::Duration::from_secs(2);
        assert_eq!(recall_context_via_cli(&cfg, "goal", t), None);
        let off = CognitiveConfig {
            auto_inject_context: false,
            ..CognitiveConfig::default()
        };
        assert_eq!(recall_context_via_cli(&off, "goal", t), None);
    }

    #[test]
    fn builds_bounded_xavier_context_without_embeddings() {
        let raw = r#"{"results":[{"id":"m1","kind":"decision","summary":"Use CLI over MCP","embedding":[0.1,0.2]},{"id":"m2","kind":"insight","content":"Run router tests single-threaded"}]}"#;
        let items = parse_xavier_recall_json(raw, 5);
        assert_eq!(items.len(), 2);
        let ctx = format_xavier_context(&items, 500).unwrap();
        assert!(ctx.contains("Use CLI over MCP"));
        assert!(!ctx.contains("embedding"));
    }

    #[test]
    fn enforces_execution_gated_thinking_policy() {
        let cfg = CognitiveConfig::default();
        assert!(!should_trigger_thinking(4, 7200, &cfg, false));
        assert!(!should_trigger_thinking(6, 100, &cfg, false));
        assert!(should_trigger_thinking(5, 3600, &cfg, false));
        assert!(should_trigger_thinking(0, 0, &cfg, true));
    }

    #[test]
    fn manages_insight_approval_queue_idempotently() {
        let mut q = InsightApprovalQueue::default();
        let id1 = q.enqueue("gestalt", "pattern", "Always pass --test-threads=1");
        let id2 = q.enqueue("gestalt", "pattern", "Always pass --test-threads=1");
        assert_eq!(id1, id2);
        assert_eq!(q.pending().len(), 1);

        q.set_status(&id1, InsightStatus::Approved, Some("verified".to_string()))
            .unwrap();
        assert!(q.pending().is_empty());
    }

    #[test]
    fn canonicalizes_provider_keys() {
        assert_eq!(canonical_provider_key("open_ai"), "openai");
        assert_eq!(canonical_provider_key("Claude_Code"), "anthropic");
        assert_eq!(canonical_provider_key("antigravity"), "google");
    }

    #[test]
    fn parses_xavier_recall_cli_json_contract() {
        let raw = r#"{"query":"event bus","count":2,"offline":false,"results":[{"id":"mem-1","kind":"decision","content":"Use xavier add --kind decision","score":0.94,"path":"gestalt/decision/1","metadata":{"kind":"decision"}},{"id":"mem-2","kind":"insight","content":"Verify XAVIER_TOKEN in doctor","score":0.81}]}"#;
        let items = parse_xavier_recall_json(raw, 6);
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].id, "mem-1");
        assert_eq!(items[0].kind, "decision");
        assert_eq!(items[0].summary, "Use xavier add --kind decision");
        assert_eq!(items[1].id, "mem-2");
        assert_eq!(items[1].kind, "insight");
        let ctx = format_xavier_context(&items, 400).unwrap();
        assert!(ctx.contains("[decision|mem-1] Use xavier add --kind decision"));
        assert!(ctx.contains("[insight|mem-2] Verify XAVIER_TOKEN in doctor"));
    }

    #[test]
    fn cognitive_config_validate_rejects_disallowed_shells() {
        for shell in [
            "sh",
            "bash",
            "zsh",
            "dash",
            "fish",
            "cmd",
            "cmd.exe",
            "powershell",
            "powershell.exe",
            "pwsh",
            "PowerShell.EXE",
            "FISH",
        ] {
            let cfg = CognitiveConfig {
                xavier_cli: shell.to_string(),
                ..CognitiveConfig::default()
            };
            assert_eq!(
                cfg.validate(),
                Err(format!(
                    "Shell interpreter '{shell}' is disallowed as xavier_cli"
                ))
            );
        }
    }

    #[test]
    fn cognitive_config_validate_rejects_empty_and_path_separators() {
        for invalid in ["", "   ", "/usr/bin/xavier", "./xavier", "C:\\bin\\xavier"] {
            let cfg = CognitiveConfig {
                xavier_cli: invalid.to_string(),
                ..CognitiveConfig::default()
            };
            assert_eq!(
                cfg.validate(),
                Err(format!(
                    "xavier_cli must be a bare executable name: '{}'",
                    invalid.trim()
                ))
            );
        }
    }

    #[test]
    fn cognitive_config_validate_accepts_bare_executable_names() {
        for valid in ["xavier", "  xavier-cli  ", "custom_cli"] {
            let cfg = CognitiveConfig {
                xavier_cli: valid.to_string(),
                ..CognitiveConfig::default()
            };
            assert_eq!(cfg.validate(), Ok(()));
        }
    }
}
