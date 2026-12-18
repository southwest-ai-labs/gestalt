//! Shadow Collector — Passive, read-only log & session harvester for CLI coding agents.
//!
//! Zero agent perturbation: coding tools (Claude Code, Codex, OpenCode, Gemini CLI,
//! Google Antigravity, etc.) never need to call MCP or save anything manually.
//! Gestalt tails their local session/JSONL files incrementally using byte-offset bookmarks
//! and emits normalized events to the Gestalt Event Bus (`POST /api/event` on `:8081`).

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Seek, SeekFrom};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AgentLogSource {
    /// Logical provider name: "claude_code", "codex", "opencode", "gemini_cli", "antigravity", etc.
    pub name: String,
    /// Root directory containing session/log files (supports `~/` expansion at runtime)
    pub root_dir: String,
    /// File extensions to watch (e.g. ["jsonl", "log", "json"])
    #[serde(default = "default_extensions")]
    pub extensions: Vec<String>,
    #[serde(default = "default_true")]
    pub enabled: bool,
}

fn default_extensions() -> Vec<String> {
    vec!["jsonl".to_string(), "log".to_string()]
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ShadowCollectorConfig {
    pub bus_url: String,
    pub project_id: String,
    pub poll_interval_ms: u64,
    #[serde(default)]
    pub sources: Vec<AgentLogSource>,
    /// Optional `[sqlite]` profile section (F08-07, `windows-sqlite`).
    /// Legacy configs without `[sqlite]` keep loading unchanged.
    #[serde(default)]
    pub sqlite: Option<crate::shadow::SqliteShadowConfig>,
}

impl Default for ShadowCollectorConfig {
    fn default() -> Self {
        Self {
            bus_url: "http://127.0.0.1:8081".to_string(),
            project_id: "default".to_string(),
            poll_interval_ms: 2500,
            sqlite: None,
            sources: vec![
                AgentLogSource {
                    name: "claude_code".to_string(),
                    root_dir: "~/.claude/projects".to_string(),
                    extensions: vec!["jsonl".to_string()],
                    enabled: true,
                },
                AgentLogSource {
                    name: "codex".to_string(),
                    root_dir: "~/.codex/sessions".to_string(),
                    extensions: vec!["jsonl".to_string()],
                    enabled: true,
                },
                AgentLogSource {
                    name: "opencode".to_string(),
                    root_dir: "~/.local/share/opencode".to_string(),
                    extensions: vec!["jsonl".to_string(), "log".to_string()],
                    enabled: true,
                },
                AgentLogSource {
                    name: "gemini_cli".to_string(),
                    root_dir: "~/.gemini/tmp".to_string(),
                    extensions: vec!["jsonl".to_string(), "json".to_string()],
                    enabled: true,
                },
                AgentLogSource {
                    name: "antigravity".to_string(),
                    root_dir: "~/.antigravity/sessions".to_string(),
                    extensions: vec!["jsonl".to_string(), "log".to_string()],
                    enabled: true,
                },
            ],
        }
    }
}

/// Canonical event sent to Gestalt Event Bus (`POST /api/event`) -> `StateDb` + `XavierEventSink`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct NormalizedShadowEvent {
    pub source: String,
    pub transport: String,
    pub kind: String,
    pub project_id: String,
    pub session_id: String,
    pub event_type: String,
    pub model: String,
    pub status: String,
    pub summary: String,
    pub origin_file: Option<String>,
    pub dedup_key: String,
}

/// Tracks read byte offsets and file fingerprints per file so tailing is incremental, idempotent, and read-only.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct OffsetBookmarks {
    pub offsets: HashMap<String, u64>,
    #[serde(default)]
    pub fingerprints: HashMap<String, crate::perf_tuning::FileFingerprint>,
}

/// Deterministic 64-bit FNV-1a hex digest (zero external crypto dependency).
pub fn stable_dedup_key(prefix: &str, parts: &[&str]) -> String {
    let mut hash: u64 = 0xcbf29ce484222325;
    for part in parts {
        for b in part.as_bytes() {
            hash ^= u64::from(*b);
            hash = hash.wrapping_mul(0x100000001b3);
        }
        hash ^= 0x1f;
        hash = hash.wrapping_mul(0x100000001b3);
    }
    format!("{prefix}-{hash:016x}")
}

/// Parses a single JSONL or plain log line emitted by any CLI coding agent.
/// Returns `None` for blank/noise lines.
pub fn parse_agent_log_line(
    source: &str,
    project_id: &str,
    origin_file: &str,
    line: &str,
) -> Option<NormalizedShadowEvent> {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return None;
    }

    if let Ok(val) = serde_json::from_str::<Value>(trimmed) {
        let session_id = extract_str(&val, &["sessionId", "session_id", "conversation_id", "id"])
            .unwrap_or_else(|| file_stem_or_default(origin_file));
        let raw_type = extract_str(&val, &["type", "event", "event_type", "role", "method"])
            .unwrap_or_else(|| "log_entry".to_string());
        let event_type = normalize_event_type(&raw_type);
        let model = extract_str(&val, &["model", "model_name", "provider_model"])
            .unwrap_or_else(|| "unspecified".to_string());
        let status = extract_str(&val, &["status", "level", "outcome"])
            .unwrap_or_else(|| "observed".to_string());
        let summary = extract_summary(&val, trimmed);
        let ts = extract_str(&val, &["timestamp", "ts", "created_at"]).unwrap_or_default();

        let dedup_key = stable_dedup_key(
            "shadow",
            &[source, project_id, &session_id, &event_type, &summary, &ts],
        );

        return Some(NormalizedShadowEvent {
            source: source.to_string(),
            transport: "log_tail".to_string(),
            kind: "execution".to_string(),
            project_id: project_id.to_string(),
            session_id,
            event_type,
            model,
            status,
            summary,
            origin_file: Some(origin_file.to_string()),
            dedup_key,
        });
    }

    // Fallback for plain text log lines (compactly truncated to 240 chars)
    let summary: String = trimmed.chars().take(240).collect();
    let session_id = file_stem_or_default(origin_file);
    let dedup_key = stable_dedup_key("shadow", &[source, project_id, &session_id, &summary]);
    Some(NormalizedShadowEvent {
        source: source.to_string(),
        transport: "log_tail".to_string(),
        kind: "execution".to_string(),
        project_id: project_id.to_string(),
        session_id,
        event_type: "log_line".to_string(),
        model: "unspecified".to_string(),
        status: "observed".to_string(),
        summary,
        origin_file: Some(origin_file.to_string()),
        dedup_key,
    })
}

/// Reads only newly appended lines from `file_path` starting at the saved byte offset.
pub fn tail_file_incremental(
    source: &str,
    project_id: &str,
    file_path: &Path,
    bookmarks: &mut OffsetBookmarks,
) -> Result<Vec<NormalizedShadowEvent>, String> {
    let key = file_path.to_string_lossy().to_string();
    let meta = fs::metadata(file_path)
        .map_err(|e| format!("Failed reading metadata for {}: {e}", file_path.display()))?;
    let file_len = meta.len();
    let modified_secs = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let current_fp = crate::perf_tuning::FileFingerprint {
        len: file_len,
        modified_secs,
    };
    if bookmarks
        .fingerprints
        .get(&key)
        .is_some_and(|fp| fp.is_unchanged(current_fp))
    {
        return Ok(Vec::new());
    }

    let mut offset = *bookmarks.offsets.get(&key).unwrap_or(&0);
    // Handle log rotation / truncation safely
    if file_len < offset {
        offset = 0;
    }
    if file_len == offset {
        bookmarks.fingerprints.insert(key, current_fp);
        return Ok(Vec::new());
    }

    let mut file = File::open(file_path)
        .map_err(|e| format!("Failed opening {}: {e}", file_path.display()))?;
    file.seek(SeekFrom::Start(offset))
        .map_err(|e| format!("Failed seeking {}: {e}", file_path.display()))?;

    let mut reader = BufReader::new(file);
    let mut events = Vec::new();
    let mut line = String::new();
    let mut new_offset = offset;

    loop {
        line.clear();
        let bytes = reader
            .read_line(&mut line)
            .map_err(|e| format!("Failed reading {}: {e}", file_path.display()))?;
        if bytes == 0 {
            break;
        }
        // Only advance past complete newline-terminated lines to avoid partial writes
        if !line.ends_with('\n') {
            break;
        }
        new_offset += bytes as u64;
        if let Some(ev) = parse_agent_log_line(source, project_id, &key, &line) {
            if crate::perf_tuning::SignalFilterConfig::default()
                .should_keep(&ev.event_type, &ev.summary)
            {
                events.push(ev);
            }
        }
    }

    bookmarks.offsets.insert(key.clone(), new_offset);
    bookmarks.fingerprints.insert(key, current_fp);
    Ok(events)
}

/// Expands leading `~/` to the current user's home directory (`HOME` or `USERPROFILE`).
pub fn expand_tilde(path_str: &str) -> PathBuf {
    if let Some(rest) = path_str.strip_prefix("~/") {
        if let Ok(home) = std::env::var("HOME").or_else(|_| std::env::var("USERPROFILE")) {
            return PathBuf::from(home).join(rest);
        }
    }
    PathBuf::from(path_str)
}

impl ShadowCollectorConfig {
    /// Loads `.gestalt/collectors.toml` from `repo_root`, falling back to defaults.
    pub fn load_or_default(repo_root: &Path) -> Result<Self, String> {
        let path = repo_root.join(".gestalt").join("collectors.toml");
        if !path.exists() {
            return Ok(Self::default());
        }
        let raw = fs::read_to_string(&path)
            .map_err(|e| format!("Failed reading {}: {e}", path.display()))?;
        toml::from_str(&raw).map_err(|e| format!("Invalid TOML in {}: {e}", path.display()))
    }
}

impl OffsetBookmarks {
    /// Loads bookmarks from a JSON file; a missing or corrupt file yields empty bookmarks.
    pub fn load(path: &Path) -> Self {
        fs::read_to_string(path)
            .ok()
            .and_then(|raw| serde_json::from_str(&raw).ok())
            .unwrap_or_default()
    }

    /// Persists bookmarks atomically (write to temp file, then rename).
    pub fn save(&self, path: &Path) -> Result<(), String> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        let raw = serde_json::to_string_pretty(self).map_err(|e| e.to_string())?;
        let tmp = path.with_extension("json.tmp");
        fs::write(&tmp, raw).map_err(|e| e.to_string())?;
        fs::rename(&tmp, path).map_err(|e| e.to_string())
    }
}

impl NormalizedShadowEvent {
    /// Maps a shadow event onto the canonical Event Bus payload (`POST /api/event`).
    pub fn to_bus_event(&self) -> gestalt_ws::BusEvent {
        let mut ev = gestalt_ws::BusEvent::new(&self.source, &self.event_type, &self.summary);
        ev.project = Some(self.project_id.clone());
        ev.state = Some(self.status.clone());
        ev.metadata = serde_json::json!({
            "transport": self.transport,
            "kind": self.kind,
            "session_id": self.session_id,
            "model": self.model,
            "origin_file": self.origin_file,
            "dedup_key": self.dedup_key,
        });
        ev
    }
}

/// Maximum directory depth scanned below each source root.
const MAX_SCAN_DEPTH: usize = 6;

/// Lists watched files under `root` (recursive, bounded depth, sorted, symlinks not followed).
pub fn discover_source_files(root: &Path, extensions: &[String]) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![(root.to_path_buf(), 0usize)];
    while let Some((dir, depth)) = stack.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(ft) = entry.file_type() else { continue };
            let path = entry.path();
            if ft.is_dir() && depth < MAX_SCAN_DEPTH {
                stack.push((path, depth + 1));
            } else if ft.is_file() {
                let matches = path
                    .extension()
                    .and_then(|e| e.to_str())
                    .is_some_and(|e| extensions.iter().any(|x| x.eq_ignore_ascii_case(e)));
                if matches {
                    out.push(path);
                }
            }
        }
    }
    out.sort();
    out
}

/// Runs one collection pass over every enabled source. Per-file errors are
/// returned as warnings and never abort the pass (fail-open).
pub fn collect_once(
    config: &ShadowCollectorConfig,
    bookmarks: &mut OffsetBookmarks,
) -> (Vec<NormalizedShadowEvent>, Vec<String>) {
    let mut events = Vec::new();
    let mut warnings = Vec::new();
    for src in config.sources.iter().filter(|s| s.enabled) {
        let root = expand_tilde(&src.root_dir);
        if !root.is_dir() {
            continue;
        }
        for file in discover_source_files(&root, &src.extensions) {
            match tail_file_incremental(&src.name, &config.project_id, &file, bookmarks) {
                Ok(mut batch) => events.append(&mut batch),
                Err(e) => warnings.push(e),
            }
        }
    }
    (events, warnings)
}

fn extract_str(val: &Value, keys: &[&str]) -> Option<String> {
    for k in keys {
        if let Some(s) = val.get(*k).and_then(|v| v.as_str()) {
            let t = s.trim();
            if !t.is_empty() {
                return Some(t.to_string());
            }
        }
    }
    None
}

fn extract_summary(val: &Value, fallback: &str) -> String {
    if let Some(s) = extract_str(val, &["summary", "message", "text", "tool_name", "command"]) {
        return s.chars().take(240).collect();
    }
    if let Some(content) = val.pointer("/message/content").and_then(|v| v.as_str()) {
        return content.trim().chars().take(240).collect();
    }
    fallback.chars().take(240).collect()
}

fn file_stem_or_default(path: &str) -> String {
    Path::new(path)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("unknown-session")
        .to_string()
}

fn normalize_event_type(raw: &str) -> String {
    match raw.trim().to_ascii_lowercase().as_str() {
        "session_start" | "start" | "init" => "run_started".to_string(),
        "session_end" | "stop" | "result" | "done" | "completed" => "run_finished".to_string(),
        "tool_use" | "tool_call" | "post_tool_use" => "tool_executed".to_string(),
        "error" | "failed" => "run_failed".to_string(),
        other => format!("agent_{other}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn parses_claude_and_codex_jsonl_without_perturbation() {
        let line = r#"{"sessionId":"sess-99","type":"tool_use","model":"claude-sonnet","summary":"cargo test -p gestalt-router","timestamp":"2026-12-15T13:20:00Z"}"#;
        let ev = parse_agent_log_line("claude_code", "gestalt", "sess-99.jsonl", line)
            .expect("should parse");
        assert_eq!(ev.source, "claude_code");
        assert_eq!(ev.transport, "log_tail");
        assert_eq!(ev.event_type, "tool_executed");
        assert_eq!(ev.session_id, "sess-99");
        assert!(ev.dedup_key.starts_with("shadow-"));
    }

    #[test]
    fn tails_incrementally_using_byte_offsets() {
        let tmp =
            std::env::temp_dir().join(format!("gestalt_tail_test_{}.jsonl", std::process::id()));
        let _ = fs::remove_file(&tmp);
        fs::write(
            &tmp,
            "{\"session_id\":\"s1\",\"type\":\"session_start\",\"summary\":\"init\"}\n",
        )
        .unwrap();

        let mut bookmarks = OffsetBookmarks::default();
        let batch1 = tail_file_incremental("codex", "gestalt", &tmp, &mut bookmarks).unwrap();
        assert_eq!(batch1.len(), 1);
        assert_eq!(batch1[0].event_type, "run_started");

        // Second call with no new lines returns empty
        let batch2 = tail_file_incremental("codex", "gestalt", &tmp, &mut bookmarks).unwrap();
        assert!(batch2.is_empty());

        // Append second line
        let mut f = fs::OpenOptions::new().append(true).open(&tmp).unwrap();
        writeln!(
            f,
            "{{\"session_id\":\"s1\",\"type\":\"stop\",\"summary\":\"done\"}}"
        )
        .unwrap();

        let batch3 = tail_file_incremental("codex", "gestalt", &tmp, &mut bookmarks).unwrap();
        assert_eq!(batch3.len(), 1);
        assert_eq!(batch3[0].event_type, "run_finished");

        let _ = fs::remove_file(&tmp);
    }

    #[test]
    fn collect_once_scans_sources_and_persists_bookmarks() {
        let root = std::env::temp_dir().join(format!("gestalt_collect_{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("nested")).unwrap();
        fs::write(root.join("nested/a.jsonl"), "{\"type\":\"start\"}\n").unwrap();
        fs::write(root.join("ignored.txt"), "noise\n").unwrap();

        let cfg = ShadowCollectorConfig {
            sources: vec![AgentLogSource {
                name: "codex".to_string(),
                root_dir: root.to_string_lossy().to_string(),
                extensions: vec!["jsonl".to_string()],
                enabled: true,
            }],
            ..ShadowCollectorConfig::default()
        };
        let mut bm = OffsetBookmarks::default();
        let (events, warnings) = collect_once(&cfg, &mut bm);
        assert_eq!(events.len(), 1);
        assert!(warnings.is_empty());
        assert_eq!(events[0].to_bus_event().event_type, "run_started");

        let bm_path = root.join("bookmarks.json");
        bm.save(&bm_path).unwrap();
        let mut reloaded = OffsetBookmarks::load(&bm_path);
        let (again, _) = collect_once(&cfg, &mut reloaded);
        assert!(
            again.is_empty(),
            "bookmarks must make collection idempotent"
        );

        let _ = fs::remove_dir_all(&root);
    }
}
