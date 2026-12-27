//! Git diff inspection and GitHub pull request helpers for Gestalt runs.
//!
//! Shared between the CLI (`gestalt run`, `gestalt diff`, `gestalt pr create`)
//! and the local HTTP Bus dashboard API (`/api/dashboard/runs/*`).

use crate::dashboard_api::{
    CreatePrResponse, DashboardRunDiffResponse, DiffFileEntry, DiffHunk, DiffLine,
};
use crate::run::{ConflictInfo, RunReport, RunSpec};
use gestalt_state::{RunRecord, StateDb};
use std::path::{Path, PathBuf};
use std::process::Command;
use thiserror::Error;

/// Default maximum bytes of diff content kept per file in dashboard responses.
pub const DEFAULT_MAX_FILE_DIFF_BYTES: usize = 64 * 1024;
/// Default maximum diff lines kept per file in dashboard responses.
pub const DEFAULT_MAX_FILE_DIFF_LINES: usize = 800;
/// Default maximum total bytes of diff content across all files in a dashboard response.
pub const DEFAULT_MAX_TOTAL_DIFF_BYTES: usize = 512 * 1024;

#[derive(Debug, Error)]
pub enum ReviewError {
    #[error("Run not found: {0}")]
    NotFound(String),

    #[error("Run has {count} unresolved merge conflict(s); resolve conflicts before pushing or opening a PR", count = .conflicts.len())]
    MergeConflicts {
        conflicts: Vec<ConflictInfo>,
        preserved_branches: Vec<String>,
    },

    #[error("{0}")]
    ProtectedBranch(String),

    #[error("Invalid git ref or branch name: {0}")]
    InvalidRef(String),

    #[error("Git command failed: {0}")]
    GitError(String),

    #[error("{message}")]
    GhError {
        message: String,
        auth_required: bool,
    },

    #[error("StateDb error: {0}")]
    StateError(String),
}

/// Validated plan for pushing an integration branch and creating a pull request.
#[derive(Debug, Clone)]
pub struct PrPlan {
    pub head_branch: String,
    pub base_branch: String,
    pub title: String,
    pub body: String,
    pub draft: bool,
}

/// Parse `RunReport` from `RunRecord::report_json` if available.
pub fn parse_run_report(run: &RunRecord) -> Option<RunReport> {
    run.report_json
        .as_deref()
        .and_then(|raw| serde_json::from_str::<RunReport>(raw).ok())
}

/// Parse `RunSpec` from `RunRecord::spec_json` if available.
pub fn parse_run_spec(run: &RunRecord) -> Option<RunSpec> {
    serde_json::from_str::<RunSpec>(&run.spec_json).ok()
}

/// Effective repository directory for a run, falling back to `fallback_dir`.
pub fn effective_repo_dir(run: &RunRecord, fallback_dir: &Path) -> PathBuf {
    if let Some(ref p) = run.repo_path {
        let candidate = PathBuf::from(p);
        if candidate.is_dir() {
            return candidate;
        }
    }
    fallback_dir.to_path_buf()
}

/// Effective base ref for a run (`run.base_ref` -> `spec.base_ref` -> `"main"`).
pub fn effective_base_ref(run: &RunRecord) -> String {
    if let Some(ref b) = run.base_ref {
        let trimmed = b.trim();
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
    }
    if let Some(spec) = parse_run_spec(run) {
        let trimmed = spec.base_ref.trim();
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
    }
    "main".to_string()
}

/// Effective integration branch name for a run (`run.integration_branch` -> `spec.integration_branch`).
pub fn effective_integration_branch(run: &RunRecord) -> Option<String> {
    if let Some(ref b) = run.integration_branch {
        let trimmed = b.trim();
        if !trimmed.is_empty() {
            return Some(trimmed.to_string());
        }
    }
    parse_run_spec(run).and_then(|spec| {
        spec.integration_branch.and_then(|b| {
            let trimmed = b.trim().to_string();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed)
            }
        })
    })
}

/// Collect preserved agent branch names from a run report.
pub fn preserved_agent_branches(run: &RunRecord, report: Option<&RunReport>) -> Vec<String> {
    let mut branches = Vec::new();
    if let Some(rep) = report {
        for agent in &rep.agents {
            if let Some(ref br) = agent.branch {
                if !br.trim().is_empty() && !branches.contains(br) {
                    branches.push(br.clone());
                }
            } else {
                let candidate = format!("gestalt/{}/{}", run.run_id, agent.agent_id);
                if !branches.contains(&candidate) {
                    branches.push(candidate);
                }
            }
        }
        for br in &rep.review_blocked_branches {
            if !br.trim().is_empty() && !branches.contains(br) {
                branches.push(br.clone());
            }
        }
    }
    branches
}

/// Returns `true` if `branch` targets `main` or `master`.
pub fn is_protected_branch(branch: &str) -> bool {
    let normalized = branch
        .trim()
        .strip_prefix("refs/heads/")
        .unwrap_or(branch.trim());
    normalized.eq_ignore_ascii_case("main") || normalized.eq_ignore_ascii_case("master")
}

/// Validate a git ref or branch name to prevent flag injection and malformed refs.
pub fn validate_git_ref(ref_name: &str) -> Result<(), ReviewError> {
    let trimmed = ref_name.trim();
    if trimmed.is_empty() {
        return Err(ReviewError::InvalidRef("ref cannot be empty".to_string()));
    }
    if trimmed.starts_with('-')
        || trimmed.starts_with('/')
        || trimmed.ends_with('/')
        || trimmed.ends_with('.')
        || trimmed.contains("..")
        || trimmed.contains("@{")
        || trimmed.contains('\\')
        || trimmed.chars().any(|c| {
            c.is_whitespace()
                || c.is_control()
                || matches!(c, '~' | '^' | ':' | '?' | '*' | '[' | '\0')
        })
    {
        return Err(ReviewError::InvalidRef(trimmed.to_string()));
    }
    Ok(())
}

fn git_ref_exists(repo_dir: &Path, git_ref: &str) -> bool {
    Command::new("git")
        .args(["rev-parse", "--verify", "--quiet", git_ref])
        .current_dir(repo_dir)
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

/// Resolve `(base_ref, target_ref, path_filters)` for diffing a run.
pub fn resolve_run_diff_refs(
    run: &RunRecord,
    agent: Option<&str>,
    repo_dir: &Path,
) -> Result<(String, String, Vec<String>), ReviewError> {
    let base_ref = effective_base_ref(run);
    validate_git_ref(&base_ref)?;

    let report = parse_run_report(run);

    if let Some(agent_id) = agent {
        let agent_id = agent_id.trim();
        if agent_id.is_empty() {
            return Err(ReviewError::InvalidRef("agent ID cannot be empty".into()));
        }

        // 1. Check recorded agent branch or canonical `gestalt/<run_id>/<agent_id>` branch.
        let recorded_branch = report.as_ref().and_then(|r| {
            r.agents
                .iter()
                .find(|a| a.agent_id == agent_id)
                .and_then(|a| a.branch.clone())
        });
        let canonical_branch = format!("gestalt/{}/{}", run.run_id, agent_id);
        for candidate in [recorded_branch, Some(canonical_branch)]
            .into_iter()
            .flatten()
        {
            if validate_git_ref(&candidate).is_ok() && git_ref_exists(repo_dir, &candidate) {
                return Ok((base_ref, candidate, Vec::new()));
            }
        }

        // 2. Fallback: filter integration diff by the agent's changed files.
        let changed_files: Vec<String> = report
            .as_ref()
            .and_then(|r| r.agents.iter().find(|a| a.agent_id == agent_id))
            .map(|a| a.changed_files.clone())
            .unwrap_or_default();

        if !changed_files.is_empty() {
            let target = resolve_integration_target(run, repo_dir)?;
            return Ok((base_ref, target, changed_files));
        }

        return Err(ReviewError::NotFound(format!(
            "No branch or changed files found for agent '{agent_id}' in run {}",
            run.run_id
        )));
    }

    let target = resolve_integration_target(run, repo_dir)?;
    Ok((base_ref, target, Vec::new()))
}

fn resolve_integration_target(run: &RunRecord, repo_dir: &Path) -> Result<String, ReviewError> {
    if let Some(branch) = effective_integration_branch(run) {
        validate_git_ref(&branch)?;
        if git_ref_exists(repo_dir, &branch) {
            return Ok(branch);
        }
    }
    if let Some(ref sha) = run.merged_commit_sha {
        let sha = sha.trim();
        if !sha.is_empty() {
            validate_git_ref(sha)?;
            if git_ref_exists(repo_dir, sha) {
                return Ok(sha.to_string());
            }
        }
    }
    // If no integration branch or merged SHA is recorded, fall back to base_ref (empty diff).
    let base = effective_base_ref(run);
    validate_git_ref(&base)?;
    if git_ref_exists(repo_dir, &base) {
        return Ok(base);
    }
    Err(ReviewError::GitError(format!(
        "Could not resolve git refs for run {} in {}",
        run.run_id,
        repo_dir.display()
    )))
}

/// Run `git diff` between `base` and `target` in `repo_dir`.
pub fn run_git_diff_raw(
    repo_dir: &Path,
    base: &str,
    target: &str,
    stat_only: bool,
    path_filters: &[String],
) -> Result<String, ReviewError> {
    validate_git_ref(base)?;
    validate_git_ref(target)?;

    let range = format!("{base}..{target}");
    let mut cmd = Command::new("git");
    cmd.current_dir(repo_dir).arg("diff").arg("--no-color");
    if stat_only {
        cmd.arg("--stat");
    } else {
        cmd.arg("--unified=3");
    }
    cmd.arg(&range);
    if !path_filters.is_empty() {
        cmd.arg("--");
        for path in path_filters {
            cmd.arg(path);
        }
    }

    let output = cmd
        .output()
        .map_err(|e| ReviewError::GitError(format!("Failed to execute git diff: {e}")))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        return Err(ReviewError::GitError(format!(
            "git diff {range} failed: {stderr}"
        )));
    }

    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// Compute the structured dashboard diff response for a run with size caps and truncation.
pub fn compute_dashboard_run_diff(
    run: &RunRecord,
    agent: Option<&str>,
    repo_dir: &Path,
    max_file_bytes: usize,
    max_file_lines: usize,
    max_total_bytes: usize,
) -> Result<DashboardRunDiffResponse, ReviewError> {
    let (base_ref, target_ref, path_filters) = resolve_run_diff_refs(run, agent, repo_dir)?;
    let raw = run_git_diff_raw(repo_dir, &base_ref, &target_ref, false, &path_filters)?;
    let parsed = parse_unified_diff(&raw, max_file_bytes, max_file_lines, max_total_bytes);

    Ok(DashboardRunDiffResponse {
        run_id: run.run_id.clone(),
        base_ref,
        integration_branch: effective_integration_branch(run),
        merged_commit_sha: run.merged_commit_sha.clone(),
        total_files: parsed.files.len(),
        total_additions: parsed.total_additions,
        total_deletions: parsed.total_deletions,
        truncated: parsed.truncated,
        truncation_notice: parsed.truncation_notice,
        files: parsed.files,
    })
}

/// Parsed unified diff output with truncation metadata.
#[derive(Debug, Clone)]
pub struct ParsedDiff {
    pub files: Vec<DiffFileEntry>,
    pub total_additions: usize,
    pub total_deletions: usize,
    pub truncated: bool,
    pub truncation_notice: Option<String>,
}

/// Parse unified git diff output into structured file entries and hunks, capping
/// per-file and total response sizes and handling binary files cleanly.
pub fn parse_unified_diff(
    raw: &str,
    max_file_bytes: usize,
    max_file_lines: usize,
    max_total_bytes: usize,
) -> ParsedDiff {
    let mut files: Vec<DiffFileEntry> = Vec::new();
    let mut total_additions = 0usize;
    let mut total_deletions = 0usize;
    let mut total_bytes_used = 0usize;
    let mut response_truncated = false;
    let mut response_notice: Option<String> = None;

    let mut sections: Vec<Vec<&str>> = Vec::new();
    for line in raw.lines() {
        if line.starts_with("diff --git ") {
            sections.push(vec![line]);
        } else if let Some(current) = sections.last_mut() {
            current.push(line);
        }
    }

    for section in sections {
        let header = section[0];
        let (mut old_path, mut new_path) = parse_diff_git_paths(header);
        let mut status = "modified".to_string();
        let mut is_binary = false;
        let mut file_truncated = false;
        let mut file_notice: Option<String> = None;
        let mut additions = 0usize;
        let mut deletions = 0usize;
        let mut hunks: Vec<DiffHunk> = Vec::new();

        let mut file_bytes_used = 0usize;
        let mut file_lines_used = 0usize;
        let mut current_hunk: Option<DiffHunk> = None;
        let mut old_line_no: u32 = 0;
        let mut new_line_no: u32 = 0;

        for &line in &section[1..] {
            if line.starts_with("new file mode ") {
                status = "added".to_string();
                continue;
            }
            if line.starts_with("deleted file mode ") {
                status = "deleted".to_string();
                continue;
            }
            if let Some(rest) = line.strip_prefix("rename from ") {
                status = "renamed".to_string();
                old_path = Some(rest.trim().to_string());
                continue;
            }
            if let Some(rest) = line.strip_prefix("rename to ") {
                status = "renamed".to_string();
                new_path = rest.trim().to_string();
                continue;
            }
            if line.starts_with("Binary files ") || line == "GIT binary patch" {
                is_binary = true;
                file_truncated = true;
                file_notice = Some("Binary file diff omitted.".to_string());
                break;
            }
            if line.starts_with("@@ ") {
                if let Some(h) = current_hunk.take() {
                    hunks.push(h);
                }
                if response_truncated || file_truncated {
                    continue;
                }
                let (old_start, old_count, new_start, new_count) = parse_hunk_header(line);
                old_line_no = old_start;
                new_line_no = new_start;
                current_hunk = Some(DiffHunk {
                    header: line.to_string(),
                    old_start,
                    old_count,
                    new_start,
                    new_count,
                    lines: Vec::new(),
                });
                continue;
            }

            if current_hunk.is_none() {
                // Skip index / --- / +++ header lines.
                continue;
            }

            let is_add = line.starts_with('+') && !line.starts_with("+++");
            let is_del = line.starts_with('-') && !line.starts_with("---");
            if is_add {
                additions += 1;
            } else if is_del {
                deletions += 1;
            }

            if response_truncated || file_truncated {
                continue;
            }

            let line_len = line.len() + 1;
            if total_bytes_used + line_len > max_total_bytes {
                response_truncated = true;
                response_notice = Some(format!(
                    "Diff response truncated after reaching {} KB total size cap.",
                    max_total_bytes / 1024
                ));
                file_truncated = true;
                file_notice = Some(
                    "Diff truncated due to total response size limit. Use `gestalt diff <run_id>` in the CLI to inspect the full patch."
                        .to_string(),
                );
                continue;
            }
            if file_bytes_used + line_len > max_file_bytes || file_lines_used >= max_file_lines {
                file_truncated = true;
                file_notice = Some(format!(
                    "File diff truncated after {} lines / {} KB limit.",
                    max_file_lines,
                    max_file_bytes / 1024
                ));
                continue;
            }

            file_bytes_used += line_len;
            file_lines_used += 1;
            total_bytes_used += line_len;

            if let Some(ref mut hunk) = current_hunk {
                let diff_line = if is_add {
                    let ln = DiffLine {
                        kind: "add".to_string(),
                        old_line: None,
                        new_line: Some(new_line_no),
                        content: line[1..].to_string(),
                    };
                    new_line_no = new_line_no.saturating_add(1);
                    ln
                } else if is_del {
                    let ln = DiffLine {
                        kind: "del".to_string(),
                        old_line: Some(old_line_no),
                        new_line: None,
                        content: line[1..].to_string(),
                    };
                    old_line_no = old_line_no.saturating_add(1);
                    ln
                } else if let Some(rest) = line.strip_prefix(' ') {
                    let ln = DiffLine {
                        kind: "context".to_string(),
                        old_line: Some(old_line_no),
                        new_line: Some(new_line_no),
                        content: rest.to_string(),
                    };
                    old_line_no = old_line_no.saturating_add(1);
                    new_line_no = new_line_no.saturating_add(1);
                    ln
                } else {
                    DiffLine {
                        kind: "meta".to_string(),
                        old_line: None,
                        new_line: None,
                        content: line.to_string(),
                    }
                };
                hunk.lines.push(diff_line);
            }
        }

        if let Some(h) = current_hunk.take() {
            hunks.push(h);
        }

        total_additions += additions;
        total_deletions += deletions;
        if file_truncated && !response_truncated {
            response_truncated = true;
            if response_notice.is_none() {
                response_notice = Some(
                    "One or more oversized or binary file diffs were truncated for responsiveness."
                        .to_string(),
                );
            }
        }

        let old_path_out = if status == "renamed" { old_path } else { None };
        files.push(DiffFileEntry {
            path: new_path,
            old_path: old_path_out,
            status,
            additions,
            deletions,
            is_binary,
            truncated: file_truncated,
            truncation_notice: file_notice,
            hunks,
        });
    }

    ParsedDiff {
        files,
        total_additions,
        total_deletions,
        truncated: response_truncated,
        truncation_notice: response_notice,
    }
}

fn parse_diff_git_paths(header: &str) -> (Option<String>, String) {
    let rest = header.strip_prefix("diff --git ").unwrap_or(header).trim();
    if let Some((a_part, b_part)) = rest.split_once(" b/") {
        let a_clean = a_part.strip_prefix("a/").unwrap_or(a_part).trim();
        return (Some(a_clean.to_string()), b_part.trim().to_string());
    }
    let parts: Vec<&str> = rest.split_whitespace().collect();
    if parts.len() >= 2 {
        let a_clean = parts[0].trim_matches('"').trim_start_matches("a/");
        let b_clean = parts[1].trim_matches('"').trim_start_matches("b/");
        (Some(a_clean.to_string()), b_clean.to_string())
    } else {
        (None, rest.to_string())
    }
}

fn parse_hunk_header(line: &str) -> (u32, u32, u32, u32) {
    // Example: @@ -112,14 +112,24 @@ pub async fn init()
    let inner = line
        .strip_prefix("@@ ")
        .and_then(|s| s.split(" @@").next())
        .unwrap_or("");
    let mut parts = inner.split_whitespace();
    let old_part = parts.next().unwrap_or("-1,0").trim_start_matches('-');
    let new_part = parts.next().unwrap_or("+1,0").trim_start_matches('+');
    let (old_start, old_count) = parse_range(old_part);
    let (new_start, new_count) = parse_range(new_part);
    (old_start, old_count, new_start, new_count)
}

fn parse_range(spec: &str) -> (u32, u32) {
    if let Some((s, c)) = spec.split_once(',') {
        (s.parse().unwrap_or(1), c.parse().unwrap_or(0))
    } else {
        (spec.parse().unwrap_or(1), 1)
    }
}

/// Validate conflict-free status and non-default branch before pushing or opening a PR.
pub fn validate_pr_preconditions(
    run: &RunRecord,
    title_override: Option<&str>,
    base_override: Option<&str>,
    draft: bool,
) -> Result<PrPlan, ReviewError> {
    let report = parse_run_report(run);
    if let Some(ref rep) = report {
        if !rep.conflicts.is_empty() {
            return Err(ReviewError::MergeConflicts {
                conflicts: rep.conflicts.clone(),
                preserved_branches: preserved_agent_branches(run, Some(rep)),
            });
        }
    }

    let head_branch = effective_integration_branch(run).ok_or_else(|| {
        ReviewError::ProtectedBranch(
            "Run has no integration branch configured. Re-run with `--integration-branch <branch>` before pushing or creating a PR."
                .to_string(),
        )
    })?;
    validate_git_ref(&head_branch)?;

    if is_protected_branch(&head_branch) {
        return Err(ReviewError::ProtectedBranch(format!(
            "Refusing to push or open a pull request from protected default branch '{head_branch}'."
        )));
    }

    let base_branch = base_override
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| effective_base_ref(run));
    validate_git_ref(&base_branch)?;

    if head_branch == base_branch {
        return Err(ReviewError::ProtectedBranch(format!(
            "Integration branch '{head_branch}' matches base branch '{base_branch}'; cannot open a pull request."
        )));
    }

    let default_title = report
        .as_ref()
        .map(|r| r.task.trim().to_string())
        .filter(|t| !t.is_empty())
        .or_else(|| {
            parse_run_spec(run)
                .map(|s| s.task.trim().to_string())
                .filter(|t| !t.is_empty())
        })
        .unwrap_or_else(|| format!("Gestalt run {}", &run.run_id[..run.run_id.len().min(8)]));

    let title = title_override
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or(default_title);

    let body = build_pr_body(run, report.as_ref());

    Ok(PrPlan {
        head_branch,
        base_branch,
        title,
        body,
        draft,
    })
}

/// Build a Markdown pull request description from `RunReport`.
pub fn build_pr_body(run: &RunRecord, report: Option<&RunReport>) -> String {
    let mut out = String::new();
    let short_id = &run.run_id[..run.run_id.len().min(8)];

    out.push_str("## Gestalt Run Summary\n\n");
    if let Some(rep) = report {
        out.push_str(&format!("- **Task**: {}\n", rep.task));
        out.push_str(&format!("- **Run ID**: `{}`\n", rep.run_id));
        out.push_str(&format!(
            "- **Duration**: {:.1}s\n",
            rep.duration_ms as f64 / 1000.0
        ));
        out.push_str(&format!(
            "- **Merged branches**: {}\n",
            rep.merged_branches.len()
        ));
        out.push_str(&format!("- **Conflicts**: {}\n", rep.conflicts.len()));

        if !rep.agents.is_empty() {
            out.push_str("\n### Agents\n\n");
            for agent in &rep.agents {
                out.push_str(&format!(
                    "- `{}`: `{:?}` ({} changed file(s), {}ms)\n",
                    agent.agent_id,
                    agent.state,
                    agent.changed_files.len(),
                    agent.duration_ms
                ));
            }
        }

        let mut all_files: Vec<String> = rep
            .agents
            .iter()
            .flat_map(|a| a.changed_files.iter().cloned())
            .collect();
        all_files.sort();
        all_files.dedup();
        if !all_files.is_empty() {
            out.push_str("\n### Changed Files\n\n");
            for file in all_files.iter().take(50) {
                out.push_str(&format!("- `{file}`\n"));
            }
            if all_files.len() > 50 {
                out.push_str(&format!(
                    "- ... and {} more file(s)\n",
                    all_files.len() - 50
                ));
            }
        }
    } else {
        out.push_str(&format!("- **Run ID**: `{short_id}` (`{}`)\n", run.run_id));
        if let Some(spec) = parse_run_spec(run) {
            out.push_str(&format!("- **Task**: {}\n", spec.task));
        }
    }

    out
}

/// Push a non-protected integration branch to `origin` without force-pushing.
pub fn push_integration_branch(repo_dir: &Path, branch: &str) -> Result<(), ReviewError> {
    validate_git_ref(branch)?;
    if is_protected_branch(branch) {
        return Err(ReviewError::ProtectedBranch(format!(
            "Refusing to push directly to protected default branch '{branch}'."
        )));
    }

    let output = Command::new("git")
        .args(["push", "-u", "origin", branch])
        .current_dir(repo_dir)
        .output()
        .map_err(|e| ReviewError::GitError(format!("Failed to execute git push: {e}")))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        return Err(ReviewError::GitError(format!(
            "git push -u origin {branch} failed: {stderr}"
        )));
    }

    Ok(())
}

/// Create a GitHub pull request using `gh pr create` (or `GESTALT_GH_BIN` in tests).
pub fn create_github_pr(repo_dir: &Path, plan: &PrPlan) -> Result<String, ReviewError> {
    let gh_bin = std::env::var("GESTALT_GH_BIN")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .unwrap_or_else(|| "gh".to_string());

    let mut cmd = Command::new(&gh_bin);
    cmd.current_dir(repo_dir)
        .arg("pr")
        .arg("create")
        .arg("--head")
        .arg(&plan.head_branch)
        .arg("--base")
        .arg(&plan.base_branch)
        .arg("--title")
        .arg(&plan.title)
        .arg("--body")
        .arg(&plan.body);
    if plan.draft {
        cmd.arg("--draft");
    }

    let output = cmd.output().map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            ReviewError::GhError {
                message: "GitHub CLI (`gh`) was not found in PATH. Install `gh` and run `gh auth login` to create pull requests.".to_string(),
                auth_required: true,
            }
        } else {
            ReviewError::GhError {
                message: format!("Failed to invoke `{gh_bin} pr create`: {e}"),
                auth_required: false,
            }
        }
    })?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
        let combined = if stderr.is_empty() {
            stdout
        } else {
            stderr.clone()
        };
        let lower = combined.to_lowercase();
        let auth_required = lower.contains("gh auth login")
            || lower.contains("not logged into any github hosts")
            || lower.contains("authentication")
            || lower.contains("token");
        let message = if auth_required {
            format!(
                "GitHub CLI (`gh`) is not authenticated. Run `gh auth login` and try again. Details: {combined}"
            )
        } else {
            format!("`gh pr create` failed: {combined}")
        };
        return Err(ReviewError::GhError {
            message,
            auth_required,
        });
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    let url = stdout
        .lines()
        .rev()
        .map(str::trim)
        .find(|l| l.starts_with("https://") || l.starts_with("http://"))
        .or_else(|| stdout.lines().rev().map(str::trim).find(|l| !l.is_empty()))
        .ok_or_else(|| ReviewError::GhError {
            message: "`gh pr create` succeeded but returned an empty pull request URL".to_string(),
            auth_required: false,
        })?;

    Ok(url.to_string())
}

/// Validate, push the integration branch, create the GitHub PR, and persist `pr_url` in `StateDb`.
pub fn push_and_create_pr(
    db: &StateDb,
    run: &RunRecord,
    repo_dir: &Path,
    title_override: Option<&str>,
    base_override: Option<&str>,
    draft: bool,
) -> Result<CreatePrResponse, ReviewError> {
    let plan = validate_pr_preconditions(run, title_override, base_override, draft)?;
    push_integration_branch(repo_dir, &plan.head_branch)?;
    let pr_url = create_github_pr(repo_dir, &plan)?;
    db.set_run_pr_url(&run.run_id, &pr_url)
        .map_err(|e| ReviewError::StateError(e.to_string()))?;

    Ok(CreatePrResponse {
        pr_url,
        head_branch: plan.head_branch,
        base_branch: plan.base_branch,
        title: plan.title,
        draft: plan.draft,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::run::{AgentResult, ConflictInfo, RunReport};
    use crate::run_state::AgentState;
    use chrono::Utc;
    use uuid::Uuid;

    fn sample_run_record(branch: Option<&str>, conflicts: Vec<ConflictInfo>) -> RunRecord {
        let run_id = Uuid::new_v4();
        let report = RunReport {
            run_id,
            task: "Refactor auth middleware".to_string(),
            agents: vec![AgentResult {
                agent_id: "agent-0".to_string(),
                state: AgentState::Success,
                output: None,
                error: None,
                branch: Some(format!("gestalt/{run_id}/agent-0")),
                changed_files: vec!["src/main.rs".to_string()],
                duration_ms: 1200,
                run_id: Some(run_id),
                worktree_path: None,
            }],
            duration_ms: 1500,
            merged_branches: vec![format!("gestalt/{run_id}/agent-0")],
            conflicts,
            events_path: String::new(),
            success: true,
            review_blocked_branches: Vec::new(),
        };
        RunRecord {
            run_id: run_id.to_string(),
            spec_json: r#"{"base_ref":"main","task":"Refactor auth middleware","agents":[],"max_parallel":1,"timeout":60,"push":false,"integration_branch":null}"#.to_string(),
            status: "completed".to_string(),
            created_at: Utc::now(),
            completed_at: Some(Utc::now()),
            base_ref: Some("main".to_string()),
            integration_branch: branch.map(str::to_string),
            merged_commit_sha: Some("abcdef123456".to_string()),
            pr_url: None,
            report_json: Some(serde_json::to_string(&report).unwrap()),
            repo_path: None,
        }
    }

    #[test]
    fn protected_branch_detection_works() {
        assert!(is_protected_branch("main"));
        assert!(is_protected_branch("MASTER"));
        assert!(is_protected_branch("refs/heads/main"));
        assert!(!is_protected_branch("feat/auth"));
        assert!(!is_protected_branch("main-refactor"));
    }

    #[test]
    fn validate_git_ref_rejects_option_injection() {
        assert!(validate_git_ref("feat/auth-refactor").is_ok());
        assert!(validate_git_ref("--output=/tmp/pwn").is_err());
        assert!(validate_git_ref("main..HEAD").is_err());
        assert!(validate_git_ref("bad branch").is_err());
    }

    #[test]
    fn validate_pr_blocks_on_conflicts_and_protected_branches() {
        let conflicted = sample_run_record(
            Some("feat/auth"),
            vec![ConflictInfo {
                agent_id: "agent-0".to_string(),
                path: "src/main.rs".to_string(),
            }],
        );
        let err = validate_pr_preconditions(&conflicted, None, None, false).unwrap_err();
        match err {
            ReviewError::MergeConflicts {
                conflicts,
                preserved_branches,
            } => {
                assert_eq!(conflicts.len(), 1);
                assert_eq!(conflicts[0].path, "src/main.rs");
                assert_eq!(preserved_branches.len(), 1);
            },
            other => panic!("expected MergeConflicts, got {other:?}"),
        }

        let on_main = sample_run_record(Some("main"), Vec::new());
        assert!(matches!(
            validate_pr_preconditions(&on_main, None, None, false),
            Err(ReviewError::ProtectedBranch(_))
        ));

        let clean = sample_run_record(Some("feat/auth"), Vec::new());
        let plan = validate_pr_preconditions(&clean, None, None, true).unwrap();
        assert_eq!(plan.head_branch, "feat/auth");
        assert_eq!(plan.base_branch, "main");
        assert_eq!(plan.title, "Refactor auth middleware");
        assert!(plan.draft);
        assert!(plan.body.contains("src/main.rs"));
    }

    #[test]
    fn parse_unified_diff_handles_hunks_binary_and_truncation() {
        let raw = "\
diff --git a/src/main.rs b/src/main.rs
index 1111111..2222222 100644
--- a/src/main.rs
+++ b/src/main.rs
@@ -1,3 +1,4 @@ fn main() {
 let a = 1;
-let b = 2;
+let b = 3;
+let c = 4;
 }
diff --git a/assets/logo.png b/assets/logo.png
Binary files a/assets/logo.png and b/assets/logo.png differ
";
        let parsed = parse_unified_diff(raw, 64 * 1024, 800, 512 * 1024);
        assert_eq!(parsed.files.len(), 2);
        assert_eq!(parsed.files[0].path, "src/main.rs");
        assert_eq!(parsed.files[0].additions, 2);
        assert_eq!(parsed.files[0].deletions, 1);
        assert_eq!(parsed.files[0].hunks.len(), 1);
        assert_eq!(parsed.files[0].hunks[0].lines.len(), 5);
        assert!(parsed.files[1].is_binary);
        assert!(parsed.files[1].truncated);
        assert!(parsed.truncated);

        // Truncate after 2 lines per file.
        let small = parse_unified_diff(raw, 64 * 1024, 2, 512 * 1024);
        assert!(small.files[0].truncated);
        assert_eq!(small.files[0].hunks[0].lines.len(), 2);
        assert!(small.files[0].truncation_notice.is_some());
    }
}
