//! Gestalt Merge — conflict session persistence and merge recovery engine.
//!
//! Manages preserved worktrees when parallel agent runs encounter merge
//! conflicts and implements `status`, `continue`, and `abort` recovery
//! operations backed by [`gestalt_state::StateDb`].

#![deny(clippy::all)]

use chrono::{DateTime, Utc};
use gestalt_state::StateDb;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::process::Command;
use thiserror::Error;

/// Suffix used for sibling marker files that protect preserved worktrees from
/// automatic garbage collection without polluting the Git working tree.
pub const PRESERVE_MARKER_SUFFIX: &str = ".gestalt-preserve";

/// Errors returned by merge session storage and recovery operations.
#[derive(Debug, Error)]
pub enum MergeError {
    #[error("merge session not found for run '{0}'")]
    SessionNotFound(String),

    #[error("no active conflicted merge session found")]
    NoActiveSession,

    #[error("merge session for run '{run_id}' is not conflicted (status: {status})")]
    SessionNotConflicted {
        run_id: String,
        status: MergeSessionStatus,
    },

    #[error("invalid Git state: {0}")]
    InvalidGitState(String),

    #[error("unresolved merge conflicts remain in: {}", files.join(", "))]
    UnresolvedConflicts { files: Vec<String> },

    #[error("conflicted files have unstaged changes (stage with `git add`): {}", files.join(", "))]
    UnstagedChanges { files: Vec<String> },

    #[error("conflict markers remain in: {}", files.join(", "))]
    ConflictMarkersRemaining { files: Vec<String> },

    #[error("git command failed: {0}")]
    GitCommandFailed(String),

    #[error("state database error: {0}")]
    StateDbError(String),

    #[error("serialization error: {0}")]
    SerializationError(String),
}

/// Lifecycle status of a merge conflict recovery session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MergeSessionStatus {
    Conflicted,
    Completed,
    Aborted,
}

impl MergeSessionStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Conflicted => "conflicted",
            Self::Completed => "completed",
            Self::Aborted => "aborted",
        }
    }
}

impl std::fmt::Display for MergeSessionStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// An agent branch queued for serial integration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueuedBranch {
    pub agent_id: String,
    pub branch: String,
}

/// A single conflicted file entry associated with an agent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MergeConflictEntry {
    pub agent_id: String,
    pub path: String,
    pub kind: String,
}

/// Persistent state for a paused, conflicted integration session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MergeSession {
    pub run_id: String,
    pub repo_dir: PathBuf,
    pub base_sha: String,
    pub current_commit: String,
    pub target_branch: String,
    pub integration_worktree: PathBuf,
    pub agent_worktrees: Vec<PathBuf>,
    pub merged_branches: Vec<String>,
    pub conflicting_branch: QueuedBranch,
    pub remaining_branches: Vec<QueuedBranch>,
    pub conflicted_files: Vec<MergeConflictEntry>,
    pub status: MergeSessionStatus,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// Live status report returned by [`merge_status`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MergeStatusReport {
    pub session: MergeSession,
    pub worktree_exists: bool,
    pub unmerged_files: Vec<String>,
    pub files_with_conflict_markers: Vec<String>,
}

/// Outcome of [`continue_merge`].
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum ContinueOutcome {
    Completed {
        run_id: String,
        target_branch: String,
        merge_sha: String,
        merged_branches: Vec<String>,
        removed_worktrees: Vec<PathBuf>,
    },
    Conflict(Box<MergeSession>),
}

/// Outcome of [`abort_merge`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AbortOutcome {
    pub run_id: String,
    pub target_branch: String,
    pub removed_worktrees: Vec<PathBuf>,
}

// ── Worktree preservation markers ─────────────────────────────────────────

/// Compute the sibling marker path for a preserved worktree directory.
///
/// The marker is stored next to the worktree directory (never inside it) so
/// `git add -A` inside the worktree can never stage or commit it.
pub fn preserve_marker_path(worktree_path: &Path) -> Option<PathBuf> {
    let name = worktree_path.file_name()?.to_str()?;
    let parent = worktree_path.parent()?;
    Some(parent.join(format!(".{name}{PRESERVE_MARKER_SUFFIX}")))
}

/// Write a sibling preserve marker for a worktree belonging to a conflicted run.
pub fn mark_worktree_preserved(worktree_path: &Path, run_id: &str) {
    if let Some(marker) = preserve_marker_path(worktree_path) {
        let _ = std::fs::write(marker, run_id);
    }
}

/// Remove the sibling preserve marker for a worktree after recovery completes.
pub fn unmark_worktree_preserved(worktree_path: &Path) {
    if let Some(marker) = preserve_marker_path(worktree_path) {
        let _ = std::fs::remove_file(marker);
    }
}

/// Returns `true` if `worktree_path` has a sibling preserve marker on disk.
pub fn is_worktree_marked_preserved(worktree_path: &Path) -> bool {
    preserve_marker_path(worktree_path)
        .map(|p| p.exists())
        .unwrap_or(false)
}

// ── StateDb persistence ───────────────────────────────────────────────────

/// Persist a [`MergeSession`] into [`StateDb`].
pub fn save_session(db: &StateDb, session: &MergeSession) -> Result<(), MergeError> {
    let json = serde_json::to_string(session)
        .map_err(|e| MergeError::SerializationError(e.to_string()))?;
    db.upsert_merge_session(&session.run_id, session.status.as_str(), &json)
        .map_err(|e| MergeError::StateDbError(e.to_string()))
}

/// Load a [`MergeSession`] by explicit `run_id`, or default to the latest
/// conflicted session when `run_id` is `None`.
pub fn load_session(db: &StateDb, run_id: Option<&str>) -> Result<MergeSession, MergeError> {
    let row = match run_id {
        Some(id) => db
            .get_merge_session(id)
            .map_err(|e| MergeError::StateDbError(e.to_string()))?
            .ok_or_else(|| MergeError::SessionNotFound(id.to_string()))?,
        None => db
            .get_latest_conflicted_merge_session()
            .map_err(|e| MergeError::StateDbError(e.to_string()))?
            .ok_or(MergeError::NoActiveSession)?,
    };

    serde_json::from_str(&row.session_json)
        .map_err(|e| MergeError::SerializationError(e.to_string()))
}

/// Collect all worktree paths that belong to active (`conflicted`) merge
/// sessions so automatic garbage collection skips them.
pub fn protected_worktree_paths(db: &StateDb) -> Result<HashSet<PathBuf>, MergeError> {
    let rows = db
        .list_active_merge_sessions()
        .map_err(|e| MergeError::StateDbError(e.to_string()))?;

    let mut protected = HashSet::new();
    for row in rows {
        if let Ok(session) = serde_json::from_str::<MergeSession>(&row.session_json) {
            protected.insert(session.integration_worktree.clone());
            if let Ok(canon) = std::fs::canonicalize(&session.integration_worktree) {
                protected.insert(canon);
            }
            for wt in &session.agent_worktrees {
                protected.insert(wt.clone());
                if let Ok(canon) = std::fs::canonicalize(wt) {
                    protected.insert(canon);
                }
            }
        }
    }
    Ok(protected)
}

// ── Git helpers ───────────────────────────────────────────────────────────

struct CmdOutput {
    success: bool,
    stdout: String,
    stderr: String,
}

fn run_git(dir: &Path, args: &[&str]) -> Result<CmdOutput, MergeError> {
    let out = Command::new("git")
        .args(args)
        .current_dir(dir)
        .output()
        .map_err(|e| MergeError::GitCommandFailed(format!("failed to spawn git {args:?}: {e}")))?;

    Ok(CmdOutput {
        success: out.status.success(),
        stdout: String::from_utf8_lossy(&out.stdout).trim().to_string(),
        stderr: String::from_utf8_lossy(&out.stderr).trim().to_string(),
    })
}

fn verify_ref_exists(repo_dir: &Path, rev: &str) -> Result<(), MergeError> {
    let out = run_git(repo_dir, &["rev-parse", "--verify", "--quiet", rev])?;
    if !out.success {
        return Err(MergeError::InvalidGitState(format!(
            "required Git ref or commit '{rev}' no longer exists in '{}'",
            repo_dir.display()
        )));
    }
    Ok(())
}

fn unmerged_files_in_worktree(worktree: &Path) -> Result<Vec<String>, MergeError> {
    let out = run_git(worktree, &["diff", "--name-only", "--diff-filter=U"])?;
    if !out.success {
        return Err(MergeError::GitCommandFailed(format!(
            "git diff --name-only --diff-filter=U failed: {}",
            out.stderr
        )));
    }
    let mut files: Vec<String> = out
        .stdout
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(str::to_string)
        .collect();
    files.sort();
    files.dedup();
    Ok(files)
}

fn unstaged_modified_files(worktree: &Path) -> Result<Vec<String>, MergeError> {
    let out = run_git(worktree, &["diff", "--name-only"])?;
    if !out.success {
        return Err(MergeError::GitCommandFailed(format!(
            "git diff --name-only failed: {}",
            out.stderr
        )));
    }
    let mut files: Vec<String> = out
        .stdout
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(str::to_string)
        .collect();
    files.sort();
    files.dedup();
    Ok(files)
}

fn staged_files(worktree: &Path) -> Result<Vec<String>, MergeError> {
    let out = run_git(worktree, &["diff", "--cached", "--name-only"])?;
    if !out.success {
        return Err(MergeError::GitCommandFailed(format!(
            "git diff --cached --name-only failed: {}",
            out.stderr
        )));
    }
    let mut files: Vec<String> = out
        .stdout
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(str::to_string)
        .collect();
    files.sort();
    files.dedup();
    Ok(files)
}

/// Returns `true` if `path` is a text file that contains unresolved Git merge
/// conflict markers (`<<<<<<<`, `=======`, or `>>>>>>>`). Binary files (those
/// containing a NUL byte in the first 8 KiB) are skipped.
pub fn file_has_conflict_markers(path: &Path) -> bool {
    let Ok(bytes) = std::fs::read(path) else {
        return false;
    };
    let probe_len = bytes.len().min(8192);
    if bytes[..probe_len].contains(&0) {
        return false;
    }
    let text = String::from_utf8_lossy(&bytes);
    text.lines().any(|line| {
        line.starts_with("<<<<<<<") || line.starts_with("=======") || line.starts_with(">>>>>>>")
    })
}

fn scan_conflict_markers(worktree: &Path, candidate_paths: &[String]) -> Vec<String> {
    let mut marked = Vec::new();
    for rel in candidate_paths {
        let full = worktree.join(rel);
        if file_has_conflict_markers(&full) {
            marked.push(rel.clone());
        }
    }
    marked.sort();
    marked.dedup();
    marked
}

fn parse_conflict_files(worktree: &Path, stdout: &str, stderr: &str, branch: &str) -> Vec<String> {
    if let Ok(unmerged) = unmerged_files_in_worktree(worktree) {
        if !unmerged.is_empty() {
            return unmerged;
        }
    }
    let combined = format!("{stdout}\n{stderr}");
    let mut files = Vec::new();
    for line in combined.lines() {
        if line.starts_with("CONFLICT")
            || line.starts_with("Conflict")
            || line.to_lowercase().contains("conflict")
        {
            if let Some(idx) = line.find("in ") {
                let p = line[idx + 3..].trim();
                if !p.is_empty() {
                    files.push(p.to_string());
                }
            }
        }
    }
    if files.is_empty() {
        files.push(format!("conflict-in-branch-{branch}"));
    }
    files.sort();
    files.dedup();
    files
}

fn is_binary_conflict_output(stdout: &str, stderr: &str) -> bool {
    let combined = format!("{stdout}\n{stderr}").to_lowercase();
    combined.contains("cannot merge binary files") || combined.contains("binary")
}

fn cleanup_preserved_worktrees(session: &MergeSession) -> Vec<PathBuf> {
    let mut removed = Vec::new();
    let mut all_paths = Vec::with_capacity(1 + session.agent_worktrees.len());
    all_paths.push(session.integration_worktree.clone());
    all_paths.extend(session.agent_worktrees.iter().cloned());

    for wt in all_paths {
        unmark_worktree_preserved(&wt);
        if let Some(wt_str) = wt.to_str() {
            let _ = run_git(
                &session.repo_dir,
                &["worktree", "remove", "--force", wt_str],
            );
        }
        if wt.exists() {
            let _ = std::fs::remove_dir_all(&wt);
        }
        removed.push(wt);
    }
    let _ = run_git(&session.repo_dir, &["worktree", "prune"]);
    removed
}

fn validate_session_git_state(
    session: &MergeSession,
    check_remaining_refs: bool,
) -> Result<(), MergeError> {
    if !session.repo_dir.exists() || !session.repo_dir.is_dir() {
        return Err(MergeError::InvalidGitState(format!(
            "repository directory '{}' no longer exists",
            session.repo_dir.display()
        )));
    }
    let repo_check = run_git(&session.repo_dir, &["rev-parse", "--git-dir"])?;
    if !repo_check.success {
        return Err(MergeError::InvalidGitState(format!(
            "'{}' is not a valid Git repository",
            session.repo_dir.display()
        )));
    }

    if !session.integration_worktree.exists() || !session.integration_worktree.is_dir() {
        return Err(MergeError::InvalidGitState(format!(
            "preserved integration worktree '{}' no longer exists",
            session.integration_worktree.display()
        )));
    }
    let wt_check = run_git(
        &session.integration_worktree,
        &["rev-parse", "--is-inside-work-tree"],
    )?;
    if !wt_check.success || wt_check.stdout != "true" {
        return Err(MergeError::InvalidGitState(format!(
            "preserved integration worktree '{}' is no longer a valid Git worktree",
            session.integration_worktree.display()
        )));
    }

    verify_ref_exists(&session.repo_dir, &session.base_sha)?;
    verify_ref_exists(&session.repo_dir, &session.conflicting_branch.branch)?;

    if check_remaining_refs {
        for queued in &session.remaining_branches {
            verify_ref_exists(&session.repo_dir, &queued.branch)?;
        }
    }

    Ok(())
}

// ── Public recovery operations ────────────────────────────────────────────

/// Inspect the status of a conflicted merge session.
pub fn merge_status(db: &StateDb, run_id: Option<&str>) -> Result<MergeStatusReport, MergeError> {
    let session = load_session(db, run_id)?;
    let worktree_exists =
        session.integration_worktree.exists() && session.integration_worktree.is_dir();

    let (unmerged_files, files_with_conflict_markers) = if worktree_exists {
        let unmerged =
            unmerged_files_in_worktree(&session.integration_worktree).unwrap_or_default();
        let mut candidates: Vec<String> = session
            .conflicted_files
            .iter()
            .map(|c| c.path.clone())
            .collect();
        candidates.extend(unmerged.iter().cloned());
        candidates.sort();
        candidates.dedup();
        let markers = scan_conflict_markers(&session.integration_worktree, &candidates);
        (unmerged, markers)
    } else {
        (Vec::new(), Vec::new())
    };

    Ok(MergeStatusReport {
        session,
        worktree_exists,
        unmerged_files,
        files_with_conflict_markers,
    })
}

/// Validate conflict resolution in the preserved integration worktree, commit
/// the resolution, merge remaining queued branches, update the target branch
/// ref, and clean up all preserved worktrees.
pub fn continue_merge(db: &StateDb, run_id: Option<&str>) -> Result<ContinueOutcome, MergeError> {
    let mut session = load_session(db, run_id)?;
    if session.status != MergeSessionStatus::Conflicted {
        return Err(MergeError::SessionNotConflicted {
            run_id: session.run_id,
            status: session.status,
        });
    }

    // 1. Validate preserved worktrees and refs still exist before mutating.
    validate_session_git_state(&session, true)?;

    // 2. Validate that all conflicts are resolved and staged.
    let unmerged = unmerged_files_in_worktree(&session.integration_worktree)?;
    if !unmerged.is_empty() {
        return Err(MergeError::UnresolvedConflicts { files: unmerged });
    }

    let conflicted_paths: HashSet<&str> = session
        .conflicted_files
        .iter()
        .map(|c| c.path.as_str())
        .collect();
    let unstaged: Vec<String> = unstaged_modified_files(&session.integration_worktree)?
        .into_iter()
        .filter(|p| conflicted_paths.contains(p.as_str()))
        .collect();
    if !unstaged.is_empty() {
        return Err(MergeError::UnstagedChanges { files: unstaged });
    }

    let mut marker_candidates: Vec<String> = session
        .conflicted_files
        .iter()
        .map(|c| c.path.clone())
        .collect();
    marker_candidates.extend(staged_files(&session.integration_worktree)?);
    marker_candidates.sort();
    marker_candidates.dedup();

    let markers = scan_conflict_markers(&session.integration_worktree, &marker_candidates);
    if !markers.is_empty() {
        return Err(MergeError::ConflictMarkersRemaining { files: markers });
    }

    // 3. Commit the resolved merge in the preserved integration worktree.
    let has_merge_head = run_git(
        &session.integration_worktree,
        &["rev-parse", "--verify", "--quiet", "MERGE_HEAD"],
    )?
    .success;

    let head_before = run_git(&session.integration_worktree, &["rev-parse", "HEAD"])?;
    if !head_before.success {
        return Err(MergeError::InvalidGitState(format!(
            "failed to read HEAD in integration worktree: {}",
            head_before.stderr
        )));
    }

    if has_merge_head {
        let msg = format!(
            "gestalt: resolve merge conflict for {}",
            session.conflicting_branch.agent_id
        );
        let commit_out = run_git(
            &session.integration_worktree,
            &["-c", "core.hooksPath=/dev/null", "commit", "-m", &msg],
        )?;
        if !commit_out.success {
            return Err(MergeError::GitCommandFailed(format!(
                "failed to commit conflict resolution: {} {}",
                commit_out.stdout, commit_out.stderr
            )));
        }
    } else if head_before.stdout == session.current_commit {
        let staged = staged_files(&session.integration_worktree)?;
        if staged.is_empty() {
            return Err(MergeError::InvalidGitState(
                "no merge in progress (MERGE_HEAD missing) and no staged resolution or new commit found in integration worktree"
                    .to_string(),
            ));
        }
        let msg = format!(
            "gestalt: resolve merge conflict for {}",
            session.conflicting_branch.agent_id
        );
        let commit_out = run_git(
            &session.integration_worktree,
            &["-c", "core.hooksPath=/dev/null", "commit", "-m", &msg],
        )?;
        if !commit_out.success {
            return Err(MergeError::GitCommandFailed(format!(
                "failed to commit staged conflict resolution: {} {}",
                commit_out.stdout, commit_out.stderr
            )));
        }
    }

    let resolved_head = run_git(&session.integration_worktree, &["rev-parse", "HEAD"])?;
    if !resolved_head.success {
        return Err(MergeError::GitCommandFailed(format!(
            "failed to resolve HEAD after commit: {}",
            resolved_head.stderr
        )));
    }
    session.current_commit = resolved_head.stdout;
    if !session
        .merged_branches
        .contains(&session.conflicting_branch.branch)
    {
        session
            .merged_branches
            .push(session.conflicting_branch.branch.clone());
    }

    // 4. Merge any remaining queued branches sequentially.
    let remaining = std::mem::take(&mut session.remaining_branches);
    for (idx, queued) in remaining.iter().enumerate() {
        let msg = format!("gestalt: merge {}", queued.agent_id);
        let merge_out = run_git(
            &session.integration_worktree,
            &[
                "-c",
                "core.hooksPath=/dev/null",
                "merge",
                "--no-ff",
                "-m",
                &msg,
                &queued.branch,
            ],
        )?;

        if merge_out.success {
            let new_head = run_git(&session.integration_worktree, &["rev-parse", "HEAD"])?;
            if !new_head.success {
                return Err(MergeError::GitCommandFailed(format!(
                    "failed to read HEAD after merging '{}': {}",
                    queued.branch, new_head.stderr
                )));
            }
            session.current_commit = new_head.stdout;
            session.merged_branches.push(queued.branch.clone());
        } else {
            // Another conflict occurred while merging remaining branches: pause
            // again, keep worktrees preserved, and update the session in StateDb.
            let files = parse_conflict_files(
                &session.integration_worktree,
                &merge_out.stdout,
                &merge_out.stderr,
                &queued.branch,
            );
            let kind = if is_binary_conflict_output(&merge_out.stdout, &merge_out.stderr) {
                "binary_conflict"
            } else {
                "merge_conflict"
            };
            session.conflicting_branch = queued.clone();
            session.remaining_branches = remaining[idx + 1..].to_vec();
            session.conflicted_files = files
                .into_iter()
                .map(|path| MergeConflictEntry {
                    agent_id: queued.agent_id.clone(),
                    path,
                    kind: kind.to_string(),
                })
                .collect();
            session.status = MergeSessionStatus::Conflicted;
            session.updated_at = Utc::now();
            save_session(db, &session)?;
            return Ok(ContinueOutcome::Conflict(Box::new(session)));
        }
    }

    // 5. All branches merged cleanly — update the target integration branch ref.
    let final_sha = session.current_commit.clone();
    let target_ref = format!("refs/heads/{}", session.target_branch);
    let update_out = run_git(&session.repo_dir, &["update-ref", &target_ref, &final_sha])?;
    if !update_out.success {
        return Err(MergeError::GitCommandFailed(format!(
            "failed to update target branch ref '{target_ref}' to '{final_sha}': {}",
            update_out.stderr
        )));
    }

    // 6. Clean up all preserved worktrees and finalize session + StateDb run.
    let removed_worktrees = cleanup_preserved_worktrees(&session);
    session.conflicted_files.clear();
    session.remaining_branches.clear();
    session.status = MergeSessionStatus::Completed;
    session.updated_at = Utc::now();
    save_session(db, &session)?;

    // Mark the parent run completed if it exists in StateDb.
    if db
        .get_run(&session.run_id)
        .map_err(|e| MergeError::StateDbError(e.to_string()))?
        .is_some()
    {
        db.complete_run(&session.run_id, "completed")
            .map_err(|e| MergeError::StateDbError(e.to_string()))?;
    }

    Ok(ContinueOutcome::Completed {
        run_id: session.run_id,
        target_branch: session.target_branch,
        merge_sha: final_sha,
        merged_branches: session.merged_branches,
        removed_worktrees,
    })
}

/// Abort a conflicted merge session, leaving the target branch untouched,
/// removing all preserved worktrees, and marking the run aborted in [`StateDb`].
pub fn abort_merge(db: &StateDb, run_id: Option<&str>) -> Result<AbortOutcome, MergeError> {
    let mut session = load_session(db, run_id)?;
    if session.status != MergeSessionStatus::Conflicted {
        return Err(MergeError::SessionNotConflicted {
            run_id: session.run_id,
            status: session.status,
        });
    }

    // Validate repo and preserved integration worktree exist before mutating.
    validate_session_git_state(&session, false)?;

    // Abort any in-progress merge inside the integration worktree.
    let has_merge_head = run_git(
        &session.integration_worktree,
        &["rev-parse", "--verify", "--quiet", "MERGE_HEAD"],
    )?
    .success;
    if has_merge_head {
        let _ = run_git(&session.integration_worktree, &["merge", "--abort"]);
    }

    // Remove all preserved worktrees (never touching refs/heads/<target_branch>).
    let removed_worktrees = cleanup_preserved_worktrees(&session);

    session.status = MergeSessionStatus::Aborted;
    session.updated_at = Utc::now();
    save_session(db, &session)?;

    if db
        .get_run(&session.run_id)
        .map_err(|e| MergeError::StateDbError(e.to_string()))?
        .is_some()
    {
        db.complete_run(&session.run_id, "aborted")
            .map_err(|e| MergeError::StateDbError(e.to_string()))?;
    }

    Ok(AbortOutcome {
        run_id: session.run_id,
        target_branch: session.target_branch,
        removed_worktrees,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn git(dir: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .args(args)
            .current_dir(dir)
            .output()
            .expect("git spawn");
        assert!(
            out.status.success(),
            "git {args:?} failed: stdout={} stderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    fn init_repo(dir: &Path) -> String {
        git(dir, &["init", "-b", "main"]);
        git(dir, &["config", "user.name", "Gestalt Test"]);
        git(dir, &["config", "user.email", "test@gestalt.local"]);
        std::fs::write(dir.join("shared.txt"), "base line\n").unwrap();
        std::fs::write(dir.join("other.txt"), "other base\n").unwrap();
        git(dir, &["add", "."]);
        git(dir, &["commit", "-m", "initial"]);
        git(dir, &["rev-parse", "HEAD"])
    }

    struct ConflictedFixture {
        _tmp: TempDir,
        repo_dir: PathBuf,
        wt_base: PathBuf,
        db: StateDb,
        base_sha: String,
        session: MergeSession,
    }

    fn setup_conflicted_session(with_third_branch: bool) -> ConflictedFixture {
        let tmp = TempDir::new().unwrap();
        let repo_dir = tmp.path().join("repo");
        let wt_base = tmp.path().join("worktrees");
        std::fs::create_dir_all(&repo_dir).unwrap();
        std::fs::create_dir_all(&wt_base).unwrap();

        let base_sha = init_repo(&repo_dir);
        let run_id = uuid::Uuid::new_v4().to_string();

        // Agent 1 branch modifies shared.txt
        let wt1 = wt_base.join(format!("{run_id}-agent-1"));
        let b1 = format!("gestalt/{run_id}/agent-1");
        git(
            &repo_dir,
            &[
                "worktree",
                "add",
                "-b",
                &b1,
                wt1.to_str().unwrap(),
                &base_sha,
            ],
        );
        std::fs::write(wt1.join("shared.txt"), "agent 1 change\n").unwrap();
        git(&wt1, &["commit", "-am", "agent 1"]);

        // Agent 2 branch conflicts on shared.txt
        let wt2 = wt_base.join(format!("{run_id}-agent-2"));
        let b2 = format!("gestalt/{run_id}/agent-2");
        git(
            &repo_dir,
            &[
                "worktree",
                "add",
                "-b",
                &b2,
                wt2.to_str().unwrap(),
                &base_sha,
            ],
        );
        std::fs::write(wt2.join("shared.txt"), "agent 2 change\n").unwrap();
        git(&wt2, &["commit", "-am", "agent 2"]);

        let mut agent_worktrees = vec![wt1.clone(), wt2.clone()];
        let mut remaining_branches = Vec::new();

        if with_third_branch {
            let wt3 = wt_base.join(format!("{run_id}-agent-3"));
            let b3 = format!("gestalt/{run_id}/agent-3");
            git(
                &repo_dir,
                &[
                    "worktree",
                    "add",
                    "-b",
                    &b3,
                    wt3.to_str().unwrap(),
                    &base_sha,
                ],
            );
            std::fs::write(wt3.join("other.txt"), "agent 3 non-conflicting change\n").unwrap();
            git(&wt3, &["commit", "-am", "agent 3"]);
            agent_worktrees.push(wt3);
            remaining_branches.push(QueuedBranch {
                agent_id: "agent-3".to_string(),
                branch: b3,
            });
        }

        // Integration worktree: merge b1 cleanly, then hit conflict on b2
        let int_wt = wt_base.join(format!("{run_id}-_integrate"));
        let int_branch = format!("gestalt/{run_id}/_integrate");
        git(
            &repo_dir,
            &[
                "worktree",
                "add",
                "-b",
                &int_branch,
                int_wt.to_str().unwrap(),
                &base_sha,
            ],
        );
        git(&int_wt, &["merge", "--no-ff", "-m", "merge agent-1", &b1]);
        let current_commit = git(&int_wt, &["rev-parse", "HEAD"]);

        let conflict_out = Command::new("git")
            .args(["merge", "--no-commit", "--no-ff", &b2])
            .current_dir(&int_wt)
            .output()
            .unwrap();
        assert!(!conflict_out.status.success(), "expected merge conflict");

        let db = StateDb::open(tmp.path().join("state.db")).unwrap();
        db.create_run(&run_id, "{}").unwrap();
        db.complete_run(&run_id, "conflicted").unwrap();

        let now = Utc::now();
        let session = MergeSession {
            run_id: run_id.clone(),
            repo_dir: repo_dir.clone(),
            base_sha: base_sha.clone(),
            current_commit,
            target_branch: "main".to_string(),
            integration_worktree: int_wt.clone(),
            agent_worktrees: agent_worktrees.clone(),
            merged_branches: vec![b1],
            conflicting_branch: QueuedBranch {
                agent_id: "agent-2".to_string(),
                branch: b2,
            },
            remaining_branches,
            conflicted_files: vec![MergeConflictEntry {
                agent_id: "agent-2".to_string(),
                path: "shared.txt".to_string(),
                kind: "merge_conflict".to_string(),
            }],
            status: MergeSessionStatus::Conflicted,
            created_at: now,
            updated_at: now,
        };
        save_session(&db, &session).unwrap();
        mark_worktree_preserved(&int_wt, &run_id);
        for wt in &agent_worktrees {
            mark_worktree_preserved(wt, &run_id);
        }

        ConflictedFixture {
            _tmp: tmp,
            repo_dir,
            wt_base,
            db,
            base_sha,
            session,
        }
    }

    #[test]
    fn test_merge_status_and_continue_with_remaining_branch() {
        let fx = setup_conflicted_session(true);

        // Status defaults to latest conflicted run
        let status = merge_status(&fx.db, None).unwrap();
        assert_eq!(status.session.run_id, fx.session.run_id);
        assert!(status.worktree_exists);
        assert_eq!(status.unmerged_files, vec!["shared.txt"]);
        assert_eq!(status.files_with_conflict_markers, vec!["shared.txt"]);

        // Continue fails while conflict is still unmerged
        let err = continue_merge(&fx.db, None).unwrap_err();
        assert!(matches!(err, MergeError::UnresolvedConflicts { .. }));

        // Stage file with markers still present -> must be rejected
        git(&fx.session.integration_worktree, &["add", "shared.txt"]);
        let err = continue_merge(&fx.db, None).unwrap_err();
        assert!(matches!(err, MergeError::ConflictMarkersRemaining { .. }));

        // Resolve conflict cleanly but forget to stage -> must be rejected
        std::fs::write(
            fx.session.integration_worktree.join("shared.txt"),
            "resolved both\n",
        )
        .unwrap();
        let err = continue_merge(&fx.db, None).unwrap_err();
        assert!(matches!(err, MergeError::UnstagedChanges { .. }));

        // Stage resolution and run continue_merge
        git(&fx.session.integration_worktree, &["add", "shared.txt"]);
        let outcome = continue_merge(&fx.db, None).unwrap();
        match outcome {
            ContinueOutcome::Completed {
                run_id,
                target_branch,
                merge_sha,
                merged_branches,
                ..
            } => {
                assert_eq!(run_id, fx.session.run_id);
                assert_eq!(target_branch, "main");
                assert!(!merge_sha.is_empty());
                assert_eq!(merged_branches.len(), 3);
                // main ref updated to merge_sha
                assert_eq!(
                    git(&fx.repo_dir, &["rev-parse", "refs/heads/main"]),
                    merge_sha
                );
                // resolved content + agent-3 content both present on main
                assert_eq!(
                    git(&fx.repo_dir, &["show", "refs/heads/main:shared.txt"]),
                    "resolved both"
                );
                assert_eq!(
                    git(&fx.repo_dir, &["show", "refs/heads/main:other.txt"]),
                    "agent 3 non-conflicting change"
                );
            },
            ContinueOutcome::Conflict(_) => panic!("expected completed merge"),
        }

        // All preserved worktrees cleaned up
        assert!(!fx.session.integration_worktree.exists());
        for wt in &fx.session.agent_worktrees {
            assert!(!wt.exists());
        }

        // Run marked completed in StateDb
        let run = fx.db.get_run(&fx.session.run_id).unwrap().unwrap();
        assert_eq!(run.status, "completed");

        // No more active protected paths
        assert!(protected_worktree_paths(&fx.db).unwrap().is_empty());
    }

    #[test]
    fn test_merge_abort_leaves_target_unchanged_and_cleans_worktrees() {
        let fx = setup_conflicted_session(false);
        let main_before = git(&fx.repo_dir, &["rev-parse", "refs/heads/main"]);
        assert_eq!(main_before, fx.base_sha);

        let outcome = abort_merge(&fx.db, None).unwrap();
        assert_eq!(outcome.run_id, fx.session.run_id);
        assert_eq!(outcome.target_branch, "main");

        // Target branch untouched
        let main_after = git(&fx.repo_dir, &["rev-parse", "refs/heads/main"]);
        assert_eq!(main_after, fx.base_sha);

        // Preserved worktrees removed
        assert!(!fx.session.integration_worktree.exists());
        for wt in &fx.session.agent_worktrees {
            assert!(!wt.exists());
        }

        // Run marked aborted in StateDb
        let run = fx.db.get_run(&fx.session.run_id).unwrap().unwrap();
        assert_eq!(run.status, "aborted");
        assert!(protected_worktree_paths(&fx.db).unwrap().is_empty());
    }

    #[test]
    fn test_continue_detects_missing_worktree_or_branch() {
        let fx = setup_conflicted_session(false);
        // Simulate user manually removing the integration worktree
        git(
            &fx.repo_dir,
            &[
                "worktree",
                "remove",
                "--force",
                fx.session.integration_worktree.to_str().unwrap(),
            ],
        );

        let err = continue_merge(&fx.db, Some(&fx.session.run_id)).unwrap_err();
        assert!(matches!(err, MergeError::InvalidGitState(_)));
        // Ensure agent worktrees were not destroyed on validation error
        assert!(fx.wt_base.exists());
    }
}
