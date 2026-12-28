//! Git diff inspection and branch/ref safety helpers for Gestalt runs.

use crate::run::{ConflictInfo, RunReport, RunSpec};
use gestalt_state::RunRecord;
use std::path::{Path, PathBuf};
use std::process::Command;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum ReviewError {
    #[error("Run not found: {0}")]
    NotFound(String),
    #[error("Run has {count} unresolved merge conflict(s)", count = .conflicts.len())]
    MergeConflicts {
        conflicts: Vec<ConflictInfo>,
        preserved_branches: Vec<String>,
    },
    #[error("{0}")]
    ProtectedBranch(String),
    #[error("Invalid git ref: {0}")]
    InvalidRef(String),
    #[error("Git command failed: {0}")]
    GitError(String),
}

fn non_empty(s: Option<&str>) -> Option<String> {
    s.map(str::trim)
        .filter(|v| !v.is_empty())
        .map(str::to_string)
}

fn run_git(dir: &Path, args: &[&str]) -> Result<String, ReviewError> {
    let out = Command::new("git")
        .args(args)
        .current_dir(dir)
        .output()
        .map_err(|e| ReviewError::GitError(e.to_string()))?;
    if !out.status.success() {
        return Err(ReviewError::GitError(
            String::from_utf8_lossy(&out.stderr).trim().into(),
        ));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

pub fn parse_run_report(run: &RunRecord) -> Option<RunReport> {
    run.report_json
        .as_deref()
        .and_then(|s| serde_json::from_str(s).ok())
}

pub fn parse_run_spec(run: &RunRecord) -> Option<RunSpec> {
    serde_json::from_str(&run.spec_json).ok()
}

pub fn effective_repo_dir(run: &RunRecord, fallback: &Path) -> PathBuf {
    run.repo_path
        .as_deref()
        .map(PathBuf::from)
        .filter(|d| d.is_dir())
        .unwrap_or_else(|| fallback.into())
}

pub fn effective_base_ref(run: &RunRecord) -> String {
    non_empty(run.base_ref.as_deref())
        .or_else(|| parse_run_spec(run).and_then(|s| non_empty(Some(&s.base_ref))))
        .unwrap_or_else(|| "main".into())
}

pub fn effective_integration_branch(run: &RunRecord) -> Option<String> {
    non_empty(run.integration_branch.as_deref())
        .or_else(|| parse_run_spec(run).and_then(|s| non_empty(s.integration_branch.as_deref())))
}

pub fn preserved_agent_branches(run: &RunRecord, report: Option<&RunReport>) -> Vec<String> {
    let mut out = Vec::new();
    let Some(rep) = report else { return out };
    for a in &rep.agents {
        let br = non_empty(a.branch.as_deref())
            .unwrap_or_else(|| format!("gestalt/{}/{}", run.run_id, a.agent_id));
        if !out.contains(&br) {
            out.push(br);
        }
    }
    for br in &rep.review_blocked_branches {
        if !br.trim().is_empty() && !out.contains(br) {
            out.push(br.clone());
        }
    }
    out
}

pub fn is_protected_branch(branch: &str) -> bool {
    let t = branch.trim();
    let n = t.strip_prefix("refs/heads/").unwrap_or(t);
    n.eq_ignore_ascii_case("main") || n.eq_ignore_ascii_case("master")
}

pub fn validate_git_ref(r: &str) -> Result<(), ReviewError> {
    let t = r.trim();
    let bad = t.is_empty()
        || t.starts_with(['-', '/'])
        || t.ends_with(['/', '.'])
        || t.contains("..")
        || t.contains("@{")
        || t.contains('\\')
        || t.chars()
            .any(|c| c.is_whitespace() || c.is_control() || "~^:?*[".contains(c));
    if bad {
        Err(ReviewError::InvalidRef(t.into()))
    } else {
        Ok(())
    }
}

fn ref_exists(dir: &Path, r: &str) -> bool {
    run_git(dir, &["rev-parse", "--verify", "--quiet", r]).is_ok()
}

fn resolve_target(run: &RunRecord, dir: &Path) -> Result<String, ReviewError> {
    for c in [
        effective_integration_branch(run),
        non_empty(run.merged_commit_sha.as_deref()),
        Some(effective_base_ref(run)),
    ]
    .into_iter()
    .flatten()
    {
        validate_git_ref(&c)?;
        if ref_exists(dir, &c) {
            return Ok(c);
        }
    }
    Err(ReviewError::GitError(format!(
        "Cannot resolve git refs for {}",
        run.run_id
    )))
}

pub fn resolve_run_diff_refs(
    run: &RunRecord,
    agent: Option<&str>,
    dir: &Path,
) -> Result<(String, String, Vec<String>), ReviewError> {
    let base = effective_base_ref(run);
    validate_git_ref(&base)?;
    let Some(aid) = agent.map(str::trim) else {
        return Ok((base, resolve_target(run, dir)?, vec![]));
    };
    if aid.is_empty() {
        return Err(ReviewError::InvalidRef("empty agent ID".into()));
    }
    let rep = parse_run_report(run);
    let rec = rep
        .as_ref()
        .and_then(|r| r.agents.iter().find(|a| a.agent_id == aid));
    for c in [
        rec.and_then(|a| a.branch.clone()),
        Some(format!("gestalt/{}/{aid}", run.run_id)),
    ]
    .into_iter()
    .flatten()
    {
        if validate_git_ref(&c).is_ok() && ref_exists(dir, &c) {
            return Ok((base, c, vec![]));
        }
    }
    let files = rec.map(|a| a.changed_files.clone()).unwrap_or_default();
    if !files.is_empty() {
        return Ok((base, resolve_target(run, dir)?, files));
    }
    Err(ReviewError::NotFound(format!("No diff for agent '{aid}'")))
}

pub fn run_git_diff_raw(
    dir: &Path,
    base: &str,
    target: &str,
    stat: bool,
    paths: &[String],
) -> Result<String, ReviewError> {
    validate_git_ref(base)?;
    validate_git_ref(target)?;
    let range = format!("{base}..{target}");
    let mut args = vec![
        "diff",
        "--no-color",
        if stat { "--stat" } else { "--unified=3" },
        &range,
    ];
    if !paths.is_empty() {
        args.push("--");
        args.extend(paths.iter().map(String::as_str));
    }
    run_git(dir, &args)
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;

    #[test]
    fn protected_branch_and_ref_validation() {
        assert!(is_protected_branch("main"));
        assert!(is_protected_branch("MASTER"));
        assert!(is_protected_branch("refs/heads/main"));
        assert!(!is_protected_branch("feat/auth"));
        assert!(validate_git_ref("feat/auth-refactor").is_ok());
        assert!(validate_git_ref("--output=/tmp/pwn").is_err());
        assert!(validate_git_ref("main..HEAD").is_err());
        assert!(validate_git_ref("bad branch").is_err());
    }

    #[test]
    fn resolve_and_diff_temp_git_repo() {
        let dir = std::env::temp_dir().join(format!("gestalt-review-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let d = dir.as_path();
        run_git(d, &["init", "-b", "main"]).unwrap();
        run_git(d, &["config", "user.email", "t@example.com"]).unwrap();
        run_git(d, &["config", "user.name", "Test"]).unwrap();
        std::fs::write(d.join("a.txt"), "hello\n").unwrap();
        run_git(d, &["add", "."]).unwrap();
        run_git(d, &["commit", "-m", "init"]).unwrap();
        run_git(d, &["checkout", "-b", "feat/demo"]).unwrap();
        std::fs::write(d.join("a.txt"), "hello\nworld\n").unwrap();
        run_git(d, &["commit", "-am", "update"]).unwrap();

        let run = RunRecord {
            run_id: "run-1".into(),
            spec_json: "{}".into(),
            status: "completed".into(),
            created_at: Utc::now(),
            completed_at: None,
            base_ref: Some("main".into()),
            integration_branch: Some("feat/demo".into()),
            merged_commit_sha: None,
            pr_url: None,
            report_json: None,
            repo_path: Some(d.to_string_lossy().into()),
        };
        let (base, target, paths) = resolve_run_diff_refs(&run, None, d).unwrap();
        assert_eq!((base.as_str(), target.as_str()), ("main", "feat/demo"));
        let diff = run_git_diff_raw(d, &base, &target, false, &paths).unwrap();
        assert!(diff.contains("+world"));
        let stat = run_git_diff_raw(d, &base, &target, true, &paths).unwrap();
        assert!(stat.contains("a.txt"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
