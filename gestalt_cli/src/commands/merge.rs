//! `gestalt merge status|continue|abort` conflict recovery command handlers.

use gestalt_merge::{abort_merge, continue_merge, merge_status, ContinueOutcome};
use gestalt_state::StateDb;
use std::path::PathBuf;

pub fn resolve_state_db_path(explicit: Option<&str>) -> PathBuf {
    if let Some(p) = explicit {
        return PathBuf::from(p);
    }
    if let Ok(env_path) = std::env::var("GESTALT_STATE_DB") {
        if !env_path.trim().is_empty() {
            return PathBuf::from(env_path);
        }
    }
    home::home_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".gestalt")
        .join("state.db")
}

pub fn run_merge_status(
    run_id: Option<&str>,
    db_path: Option<&str>,
    json: bool,
) -> Result<(), String> {
    let path = resolve_state_db_path(db_path);
    let db = StateDb::open(&path).map_err(|e| format!("Failed to open StateDb: {e}"))?;
    let report = merge_status(&db, run_id).map_err(|e| e.to_string())?;

    if json {
        let out = serde_json::to_string_pretty(&report)
            .map_err(|e| format!("Failed to serialize status: {e}"))?;
        println!("{out}");
        return Ok(());
    }

    let s = &report.session;
    println!("🔀 Merge Conflict Session:");
    println!("   Run ID:         {}", s.run_id);
    println!("   Status:         {}", s.status);
    println!("   Target branch:  {}", s.target_branch);
    println!("   Base SHA:       {}", s.base_sha);
    println!(
        "   Worktree path:  {} ({})",
        s.integration_worktree.display(),
        if report.worktree_exists {
            "preserved"
        } else {
            "MISSING"
        }
    );
    println!(
        "   Conflicting:    {} ({})",
        s.conflicting_branch.agent_id, s.conflicting_branch.branch
    );

    if !s.conflicted_files.is_empty() {
        println!();
        println!("   ⚠️  Conflicted files:");
        for entry in &s.conflicted_files {
            println!(
                "      - {} [{}] ({})",
                entry.path, entry.agent_id, entry.kind
            );
        }
    }

    if !report.unmerged_files.is_empty() {
        println!();
        println!(
            "   Unmerged index entries: {}",
            report.unmerged_files.join(", ")
        );
    }
    if !report.files_with_conflict_markers.is_empty() {
        println!(
            "   Files with conflict markers: {}",
            report.files_with_conflict_markers.join(", ")
        );
    }

    if !s.merged_branches.is_empty() {
        println!();
        println!("   Merged branches ({}):", s.merged_branches.len());
        for br in &s.merged_branches {
            println!("      - {br}");
        }
    }

    println!();
    println!(
        "   Remaining queued branches ({}):",
        s.remaining_branches.len()
    );
    if s.remaining_branches.is_empty() {
        println!("      (none)");
    } else {
        for q in &s.remaining_branches {
            println!("      - {} ({})", q.branch, q.agent_id);
        }
    }

    if !s.agent_worktrees.is_empty() {
        println!();
        println!(
            "   Preserved agent worktrees ({}):",
            s.agent_worktrees.len()
        );
        for wt in &s.agent_worktrees {
            println!("      - {}", wt.display());
        }
    }

    Ok(())
}

pub fn run_merge_continue(
    run_id: Option<&str>,
    db_path: Option<&str>,
    json: bool,
) -> Result<bool, String> {
    let path = resolve_state_db_path(db_path);
    let db = StateDb::open(&path).map_err(|e| format!("Failed to open StateDb: {e}"))?;
    let outcome = continue_merge(&db, run_id).map_err(|e| e.to_string())?;

    if json {
        let out = serde_json::to_string_pretty(&outcome)
            .map_err(|e| format!("Failed to serialize outcome: {e}"))?;
        println!("{out}");
    } else {
        match &outcome {
            ContinueOutcome::Completed {
                run_id,
                target_branch,
                merge_sha,
                merged_branches,
                removed_worktrees,
            } => {
                println!("✅ Merge recovery completed:");
                println!("   Run ID:          {run_id}");
                println!("   Target branch:   {target_branch}");
                println!("   Merge SHA:       {merge_sha}");
                println!("   Merged branches: {}", merged_branches.len());
                println!("   Cleaned worktrees: {}", removed_worktrees.len());
            },
            ContinueOutcome::Conflict(session) => {
                println!(
                    "⚠️  Merge paused on another conflict while integrating remaining branches:"
                );
                println!("   Run ID:        {}", session.run_id);
                println!(
                    "   Worktree path: {}",
                    session.integration_worktree.display()
                );
                println!(
                    "   Conflicting:   {} ({})",
                    session.conflicting_branch.agent_id, session.conflicting_branch.branch
                );
                for entry in &session.conflicted_files {
                    println!(
                        "      - {} [{}] ({})",
                        entry.path, entry.agent_id, entry.kind
                    );
                }
                println!(
                    "   Remaining queued branches: {}",
                    session.remaining_branches.len()
                );
            },
        }
    }

    Ok(matches!(outcome, ContinueOutcome::Completed { .. }))
}

pub fn run_merge_abort(
    run_id: Option<&str>,
    db_path: Option<&str>,
    json: bool,
) -> Result<(), String> {
    let path = resolve_state_db_path(db_path);
    let db = StateDb::open(&path).map_err(|e| format!("Failed to open StateDb: {e}"))?;
    let outcome = abort_merge(&db, run_id).map_err(|e| e.to_string())?;

    if json {
        let out = serde_json::to_string_pretty(&outcome)
            .map_err(|e| format!("Failed to serialize outcome: {e}"))?;
        println!("{out}");
    } else {
        println!("🛑 Merge session aborted:");
        println!("   Run ID:            {}", outcome.run_id);
        println!(
            "   Target branch:     {} (unchanged)",
            outcome.target_branch
        );
        println!("   Removed worktrees: {}", outcome.removed_worktrees.len());
    }

    Ok(())
}
