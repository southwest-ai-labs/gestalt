//! Cross-Model Review Gate (pre-merge quality gate, Zero-MCP / CLI-native).
//!
//! Ensures code written by one model family (e.g. `openai`/`codex`) is reviewed by
//! a different model family (e.g. `anthropic`/`claude` or `google`/`gemini` or `local`)
//! via explicit CLI argv before `SerialMergeQueue` integrates the branch.
//! Never spawns `sh -c` or `powershell -Command`.

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::path::Path;
use std::process::Command;

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum ModelFamily {
    Anthropic,
    #[serde(alias = "openai")]
    OpenAi,
    Google,
    Local,
    Unknown,
}

impl ModelFamily {
    pub fn from_label(label: &str) -> Self {
        let lower = label.trim().to_ascii_lowercase();
        if lower.contains("claude") || lower.contains("anthropic") {
            Self::Anthropic
        } else if lower.contains("openai")
            || lower.contains("codex")
            || lower.contains("gpt")
            || lower.contains("o1")
            || lower.contains("o3")
        {
            Self::OpenAi
        } else if lower.contains("gemini")
            || lower.contains("google")
            || lower.contains("antigravity")
        {
            Self::Google
        } else if lower.contains("local")
            || lower.contains("ollama")
            || lower.contains("llama")
            || lower.contains("qwen")
            || lower.contains("deepseek")
        {
            Self::Local
        } else {
            Self::Unknown
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ReviewerCliSpec {
    pub family: ModelFamily,
    /// Bare executable name (e.g. "claude", "codex", "gemini", "ollama")
    pub program: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default = "default_true")]
    pub enabled: bool,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CrossModelReviewConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// Max diff characters passed to reviewer to keep token usage compact
    #[serde(default = "default_max_diff_chars")]
    pub max_diff_chars: usize,
    /// If true, fail-open when no alternate reviewer CLI is available
    #[serde(default)]
    pub allow_same_family_fallback: bool,
    /// Reviewer CLI wall-clock limit; on expiry the child is killed and the
    /// branch is blocked (fail-closed).
    #[serde(default = "default_review_timeout_secs")]
    pub timeout_secs: u64,
    #[serde(default)]
    pub reviewers: Vec<ReviewerCliSpec>,
}

fn default_max_diff_chars() -> usize {
    12_000
}

fn default_review_timeout_secs() -> u64 {
    120
}

impl Default for CrossModelReviewConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            max_diff_chars: default_max_diff_chars(),
            allow_same_family_fallback: false,
            timeout_secs: default_review_timeout_secs(),
            reviewers: vec![
                ReviewerCliSpec {
                    family: ModelFamily::Anthropic,
                    program: "claude".to_string(),
                    args: vec!["-p".to_string()],
                    enabled: true,
                },
                ReviewerCliSpec {
                    family: ModelFamily::OpenAi,
                    program: "codex".to_string(),
                    args: vec!["exec".to_string()],
                    enabled: true,
                },
                ReviewerCliSpec {
                    family: ModelFamily::Google,
                    program: "gemini".to_string(),
                    args: vec!["-p".to_string()],
                    enabled: true,
                },
            ],
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum ReviewVerdict {
    Approve,
    RequestChanges,
    Block,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ReviewDecision {
    pub author_family: ModelFamily,
    pub reviewer_family: ModelFamily,
    pub verdict: ReviewVerdict,
    pub summary: String,
    #[serde(default)]
    pub blocking_issues: Vec<String>,
}

impl ReviewDecision {
    pub fn allows_merge(&self) -> bool {
        self.verdict == ReviewVerdict::Approve && self.blocking_issues.is_empty()
    }
}

const DISALLOWED_SHELLS: &[&str] = &[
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
];

impl CrossModelReviewConfig {
    pub fn load_from_repo(repo_root: &Path) -> Result<Self, String> {
        let cfg_path = repo_root.join(".gestalt").join("review.toml");
        if !cfg_path.exists() {
            return Ok(Self::default());
        }
        let raw = fs::read_to_string(&cfg_path)
            .map_err(|e| format!("Failed reading {}: {e}", cfg_path.display()))?;
        let parsed: Self = toml::from_str(&raw)
            .map_err(|e| format!("Invalid TOML in {}: {e}", cfg_path.display()))?;
        parsed.validate()?;
        Ok(parsed)
    }

    pub fn validate(&self) -> Result<(), String> {
        for r in &self.reviewers {
            let prog = r.program.trim();
            if prog.is_empty() || prog.contains('/') || prog.contains('\\') {
                return Err(format!("Invalid reviewer program name: '{prog}'"));
            }
            if DISALLOWED_SHELLS.contains(&prog.to_ascii_lowercase().as_str()) {
                return Err(format!(
                    "Shell interpreter '{prog}' is disallowed as reviewer"
                ));
            }
        }
        Ok(())
    }

    /// Selects the first enabled reviewer whose `ModelFamily` differs from `author_family`.
    pub fn select_reviewer(&self, author_family: ModelFamily) -> Option<&ReviewerCliSpec> {
        if let Some(alt) = self
            .reviewers
            .iter()
            .find(|r| r.enabled && r.family != author_family)
        {
            return Some(alt);
        }
        if self.allow_same_family_fallback {
            return self.reviewers.iter().find(|r| r.enabled);
        }
        None
    }

    /// Builds a compact, token-efficient review prompt bounded by `max_diff_chars`.
    pub fn build_compact_prompt(&self, diff_stat: &str, diff_body: &str) -> String {
        let truncated_diff: String = diff_body.chars().take(self.max_diff_chars).collect();
        let was_truncated = diff_body.chars().count() > self.max_diff_chars;
        let trunc_note = if was_truncated {
            "\n[diff truncated to token budget]"
        } else {
            ""
        };
        format!(
            "Review this git diff strictly for bugs, security issues, and regressions. \
Respond ONLY with JSON: {{\"verdict\":\"APPROVE\"|\"REQUEST_CHANGES\"|\"BLOCK\",\"summary\":\"...\",\"blocking_issues\":[...]}}.\n\
DIFF STAT:\n{diff_stat}\nDIFF:\n{truncated_diff}{trunc_note}"
        )
    }
}

impl CrossModelReviewConfig {
    /// Returns the gate only when `.gestalt/review.toml` exists AND `enabled = true`.
    /// Repos without that file keep the pre-F03 merge behaviour.
    pub fn load_active_gate(repo_root: &Path) -> Result<Option<Self>, String> {
        if !repo_root.join(".gestalt").join("review.toml").exists() {
            return Ok(None);
        }
        let cfg = Self::load_from_repo(repo_root)?;
        Ok(cfg.enabled.then_some(cfg))
    }

    /// Invokes the selected reviewer CLI with explicit argv (prompt as last argument).
    pub fn run_cli_review(
        &self,
        author_label: &str,
        diff_stat: &str,
        diff_body: &str,
    ) -> Result<ReviewDecision, String> {
        let author = ModelFamily::from_label(author_label);
        let spec = self.select_reviewer(author).ok_or_else(|| {
            format!("No enabled reviewer from a model family different to {author:?}")
        })?;
        let prompt = self.build_compact_prompt(diff_stat, diff_body);
        let mut cmd = Command::new(&spec.program);
        cmd.args(&spec.args).arg(&prompt);
        let timeout = std::time::Duration::from_secs(self.timeout_secs.max(1));
        let out = crate::xavier_cognitive::output_with_timeout(cmd, timeout)
            .map_err(|e| format!("Reviewer '{}' did not complete: {e}", spec.program))?;
        if !out.status.success() {
            return Err(format!(
                "Reviewer '{}' exited with {}: {}",
                spec.program,
                out.status,
                String::from_utf8_lossy(&out.stderr)
                    .chars()
                    .take(400)
                    .collect::<String>()
            ));
        }
        parse_review_output(author, spec.family, &String::from_utf8_lossy(&out.stdout))
    }

    /// Reviews `branch` against `base` in `repo_dir`. Fail-closed: any error
    /// (git, missing reviewer, unparsable output) becomes a `Block` decision.
    pub fn review_branch(
        &self,
        repo_dir: &Path,
        author_label: &str,
        base: &str,
        branch: &str,
    ) -> ReviewDecision {
        let author = ModelFamily::from_label(author_label);
        let result = git_diff_for_review(repo_dir, base, branch)
            .and_then(|(stat, body)| self.run_cli_review(author_label, &stat, &body));
        result.unwrap_or_else(|e| ReviewDecision {
            author_family: author,
            reviewer_family: ModelFamily::Unknown,
            verdict: ReviewVerdict::Block,
            summary: format!("cross-model review could not complete: {e}"),
            blocking_issues: vec![e],
        })
    }
}

/// Returns (`git diff --stat`, `git diff`) between `base` and `branch`.
pub fn git_diff_for_review(
    repo_dir: &Path,
    base: &str,
    branch: &str,
) -> Result<(String, String), String> {
    let run = |extra: &[&str]| -> Result<String, String> {
        let out = Command::new("git")
            .arg("diff")
            .args(extra)
            .arg(base)
            .arg(branch)
            .arg("--")
            .current_dir(repo_dir)
            .output()
            .map_err(|e| format!("Failed running git diff: {e}"))?;
        if !out.status.success() {
            return Err(format!(
                "git diff failed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            ));
        }
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    };
    Ok((run(&["--stat"])?, run(&[])?))
}

/// Parses a JSON verdict (even if wrapped in Markdown code fences) into `ReviewDecision`.
pub fn parse_review_output(
    author_family: ModelFamily,
    reviewer_family: ModelFamily,
    raw_output: &str,
) -> Result<ReviewDecision, String> {
    let cleaned = extract_json_object(raw_output)
        .ok_or_else(|| "Reviewer output did not contain a valid JSON object".to_string())?;
    let mut map: HashMap<String, serde_json::Value> =
        serde_json::from_str(cleaned).map_err(|e| format!("Failed parsing reviewer JSON: {e}"))?;

    let verdict_str = map
        .remove("verdict")
        .and_then(|v| v.as_str().map(str::to_string))
        .unwrap_or_else(|| "REQUEST_CHANGES".to_string());
    let verdict = match verdict_str.trim().to_ascii_uppercase().as_str() {
        "APPROVE" | "APPROVED" => ReviewVerdict::Approve,
        "BLOCK" | "REJECT" => ReviewVerdict::Block,
        _ => ReviewVerdict::RequestChanges,
    };
    let summary = map
        .remove("summary")
        .and_then(|v| v.as_str().map(str::to_string))
        .unwrap_or_else(|| "No summary provided".to_string());
    let blocking_issues = map
        .remove("blocking_issues")
        .and_then(|v| v.as_array().cloned())
        .unwrap_or_default()
        .into_iter()
        .filter_map(|v| v.as_str().map(str::to_string))
        .collect();

    Ok(ReviewDecision {
        author_family,
        reviewer_family,
        verdict,
        summary,
        blocking_issues,
    })
}

fn extract_json_object(raw: &str) -> Option<&str> {
    let start = raw.find('{')?;
    let end = raw.rfind('}')?;
    if end < start {
        return None;
    }
    Some(&raw[start..=end])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn picks_different_model_family_for_review() {
        let cfg = CrossModelReviewConfig::default();
        let rev_for_claude = cfg.select_reviewer(ModelFamily::Anthropic).unwrap();
        assert_ne!(rev_for_claude.family, ModelFamily::Anthropic);

        let rev_for_codex = cfg.select_reviewer(ModelFamily::OpenAi).unwrap();
        assert_ne!(rev_for_codex.family, ModelFamily::OpenAi);
    }

    #[test]
    fn parses_fenced_json_verdict() {
        let raw = "```json\n{\"verdict\":\"BLOCK\",\"summary\":\"SQL injection\",\"blocking_issues\":[\"Unsanitized input in query\"]}\n```";
        let dec = parse_review_output(ModelFamily::OpenAi, ModelFamily::Anthropic, raw).unwrap();
        assert_eq!(dec.verdict, ReviewVerdict::Block);
        assert!(!dec.allows_merge());
        assert_eq!(dec.blocking_issues.len(), 1);
    }

    #[test]
    fn rejects_shell_reviewer() {
        let cfg = CrossModelReviewConfig {
            reviewers: vec![ReviewerCliSpec {
                family: ModelFamily::Local,
                program: "bash".to_string(),
                args: vec!["-c".to_string()],
                enabled: true,
            }],
            ..Default::default()
        };
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn gate_inactive_without_config_file() {
        let dir = std::env::temp_dir().join(format!("gestalt_review_none_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        assert!(CrossModelReviewConfig::load_active_gate(&dir)
            .unwrap()
            .is_none());

        fs::create_dir_all(dir.join(".gestalt")).unwrap();
        fs::write(dir.join(".gestalt/review.toml"), "enabled = false\n").unwrap();
        assert!(CrossModelReviewConfig::load_active_gate(&dir)
            .unwrap()
            .is_none());

        fs::write(dir.join(".gestalt/review.toml"), "enabled = true\n").unwrap();
        assert!(CrossModelReviewConfig::load_active_gate(&dir)
            .unwrap()
            .is_some());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn review_is_fail_closed_when_no_alternate_reviewer() {
        let cfg = CrossModelReviewConfig {
            reviewers: vec![ReviewerCliSpec {
                family: ModelFamily::Anthropic,
                program: "claude".to_string(),
                args: vec![],
                enabled: true,
            }],
            ..Default::default()
        };
        let dec = cfg.review_branch(
            &std::env::temp_dir(),
            "claude",
            "base-does-not-exist",
            "branch-does-not-exist",
        );
        assert_eq!(dec.verdict, ReviewVerdict::Block);
        assert!(!dec.allows_merge());
    }

    #[test]
    fn accepts_openai_alias_and_defaults_timeout() {
        let cfg: CrossModelReviewConfig =
            toml::from_str("[[reviewers]]\nfamily = \"openai\"\nprogram = \"codex\"\n").unwrap();
        assert_eq!(cfg.reviewers[0].family, ModelFamily::OpenAi);
        assert_eq!(cfg.timeout_secs, 120);
    }
}
