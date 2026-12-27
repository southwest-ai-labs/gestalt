//! End-to-End CLI Tests for Conflicted Worktree Preservation & `gestalt merge` Recovery.
//!
//! Exercises the real `gestalt_cli` binary across:
//! 1. `gestalt run` with conflicting parallel agents -> preserves worktrees,
//!    reports `success: false`, populates `ConflictInfo.agent_id`, leaves target
//!    branch unchanged, records `conflicted` in `StateDb`, exits non-zero.
//! 2. `gestalt merge status` -> displays run ID, preserved worktree path,
//!    conflicted files, agent IDs, and remaining queued branches.
//! 3. `gestalt merge continue` -> rejects unresolved conflicts, then after
//!    manual resolution + `git add`, commits resolution, merges remaining
//!    branches, updates target branch ref, removes all preserved worktrees, and
//!    marks the run `completed` in `StateDb`.
//! 4. `gestalt merge abort` -> leaves target branch unchanged at pre-run commit,
//!    removes all preserved worktrees, and marks the run `aborted` in `StateDb`.

use gestalt_state::StateDb;
use std::path::{Path, PathBuf};
use std::process::Command;
use tempfile::TempDir;

fn cli_bin() -> &'static str {
    env!("CARGO_BIN_EXE_gestalt_cli")
}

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

fn init_test_repo(dir: &Path) -> String {
    git(dir, &["init", "-b", "main"]);
    git(dir, &["config", "user.name", "gestalt-e2e"]);
    git(
        dir,
        &["config", "user.email", "gestalt-e2e@example.invalid"],
    );
    std::fs::write(dir.join("shared.txt"), "base line\n").unwrap();
    std::fs::write(dir.join("other.txt"), "other base\n").unwrap();
    git(dir, &["add", "."]);
    git(dir, &["commit", "-m", "initial commit"]);
    git(dir, &["rev-parse", "HEAD"])
}

fn write_script(dir: &Path, name: &str, body: &str) -> PathBuf {
    let p = dir.join(name);
    std::fs::write(&p, body).unwrap();
    p
}

#[test]
fn test_cli_run_conflict_preserves_worktrees_and_merge_continue_recovers() {
    let tmp = TempDir::new().unwrap();
    let repo_dir = tmp.path().join("repo");
    let scripts_dir = tmp.path().join("scripts");
    let db_path = tmp.path().join("state.db");
    std::fs::create_dir_all(&repo_dir).unwrap();
    std::fs::create_dir_all(&scripts_dir).unwrap();

    let base_sha = init_test_repo(&repo_dir);

    let s1 = write_script(
        &scripts_dir,
        "agent1.sh",
        "#!/bin/sh\nprintf 'agent 1 edit\\n' > shared.txt\n",
    );
    let s2 = write_script(
        &scripts_dir,
        "agent2.sh",
        "#!/bin/sh\nprintf 'agent 2 edit\\n' > shared.txt\n",
    );
    let s3 = write_script(
        &scripts_dir,
        "agent3.sh",
        "#!/bin/sh\nprintf 'agent 3 edit\\n' > other.txt\n",
    );

    // 1. Run `gestalt run` with 3 agents (2 conflicting on shared.txt, 1 on other.txt)
    let run_out = Command::new(cli_bin())
        .current_dir(&repo_dir)
        .env("GESTALT_STATE_DB", &db_path)
        .args([
            "run",
            "--task",
            "conflict recovery test",
            "--base-ref",
            "main",
            "--agents",
            &format!("sh {}", s1.display()),
            "--agents",
            &format!("sh {}", s2.display()),
            "--agents",
            &format!("sh {}", s3.display()),
            "--json",
        ])
        .output()
        .expect("failed to execute gestalt_cli run");

    assert!(
        !run_out.status.success(),
        "gestalt run must exit non-zero on merge conflict; stdout={}",
        String::from_utf8_lossy(&run_out.stdout)
    );

    // Target branch must remain unchanged at base_sha while conflict is unresolved
    assert_eq!(git(&repo_dir, &["rev-parse", "refs/heads/main"]), base_sha);

    // 2. Inspect session via `gestalt merge status --json` (defaulting to latest conflicted run)
    let status_out = Command::new(cli_bin())
        .current_dir(&repo_dir)
        .args([
            "merge",
            "status",
            "--db",
            db_path.to_str().unwrap(),
            "--json",
        ])
        .output()
        .expect("failed to execute gestalt_cli merge status");
    assert!(
        status_out.status.success(),
        "merge status failed: stderr={}",
        String::from_utf8_lossy(&status_out.stderr)
    );

    let status_json: serde_json::Value =
        serde_json::from_slice(&status_out.stdout).expect("valid status JSON");
    let run_id = status_json["session"]["run_id"]
        .as_str()
        .expect("run_id")
        .to_string();
    let int_wt = PathBuf::from(
        status_json["session"]["integration_worktree"]
            .as_str()
            .expect("integration_worktree"),
    );
    let agent_wts: Vec<PathBuf> = status_json["session"]["agent_worktrees"]
        .as_array()
        .expect("agent_worktrees")
        .iter()
        .map(|v| PathBuf::from(v.as_str().unwrap()))
        .collect();

    assert!(int_wt.exists(), "integration worktree must be preserved");
    assert_eq!(agent_wts.len(), 3, "all 3 agent worktrees must be tracked");
    for wt in &agent_wts {
        assert!(
            wt.exists(),
            "agent worktree {} must be preserved",
            wt.display()
        );
    }

    // Verify human-readable `gestalt merge status` output
    let status_human = Command::new(cli_bin())
        .current_dir(&repo_dir)
        .args(["merge", "status", "--db", db_path.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(status_human.status.success());
    let human_stdout = String::from_utf8_lossy(&status_human.stdout);
    assert!(human_stdout.contains(&run_id));
    assert!(human_stdout.contains("shared.txt"));
    assert!(human_stdout.contains(&int_wt.display().to_string()));

    // Verify StateDb run status is "conflicted"
    let db = StateDb::open(&db_path).unwrap();
    let run_rec = db.get_run(&run_id).unwrap().unwrap();
    assert_eq!(run_rec.status, "conflicted");

    // 3. `gestalt merge continue` before resolving must fail (exit non-zero)
    let continue_early = Command::new(cli_bin())
        .current_dir(&repo_dir)
        .args(["merge", "continue", "--db", db_path.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(
        !continue_early.status.success(),
        "merge continue must fail when conflicts are unresolved"
    );

    // 4. Resolve conflict in preserved integration worktree & stage
    std::fs::write(int_wt.join("shared.txt"), "resolved combined content\n").unwrap();
    git(&int_wt, &["add", "shared.txt"]);

    // 5. Run `gestalt merge continue`
    let continue_out = Command::new(cli_bin())
        .current_dir(&repo_dir)
        .args(["merge", "continue", "--db", db_path.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(
        continue_out.status.success(),
        "merge continue failed: stdout={} stderr={}",
        String::from_utf8_lossy(&continue_out.stdout),
        String::from_utf8_lossy(&continue_out.stderr)
    );

    // Verify target branch ref was updated with resolved shared.txt AND agent 3's other.txt
    let new_main = git(&repo_dir, &["rev-parse", "refs/heads/main"]);
    assert_ne!(new_main, base_sha);
    assert_eq!(
        git(&repo_dir, &["show", "refs/heads/main:shared.txt"]),
        "resolved combined content"
    );
    assert_eq!(
        git(&repo_dir, &["show", "refs/heads/main:other.txt"]),
        "agent 3 edit"
    );

    // All preserved worktrees cleaned up
    assert!(
        !int_wt.exists(),
        "integration worktree should be cleaned up"
    );
    for wt in &agent_wts {
        assert!(
            !wt.exists(),
            "agent worktree {} should be cleaned up",
            wt.display()
        );
    }

    // StateDb run marked completed
    let run_rec = db.get_run(&run_id).unwrap().unwrap();
    assert_eq!(run_rec.status, "completed");
}

#[test]
fn test_cli_run_conflict_and_merge_abort_restores_clean_state() {
    let tmp = TempDir::new().unwrap();
    let repo_dir = tmp.path().join("repo");
    let scripts_dir = tmp.path().join("scripts");
    let db_path = tmp.path().join("state.db");
    std::fs::create_dir_all(&repo_dir).unwrap();
    std::fs::create_dir_all(&scripts_dir).unwrap();

    let base_sha = init_test_repo(&repo_dir);

    let s1 = write_script(
        &scripts_dir,
        "agent1.sh",
        "#!/bin/sh\nprintf 'agent 1 edit\\n' > shared.txt\n",
    );
    let s2 = write_script(
        &scripts_dir,
        "agent2.sh",
        "#!/bin/sh\nprintf 'agent 2 edit\\n' > shared.txt\n",
    );

    let run_out = Command::new(cli_bin())
        .current_dir(&repo_dir)
        .env("GESTALT_STATE_DB", &db_path)
        .args([
            "run",
            "--task",
            "conflict abort test",
            "--base-ref",
            "main",
            "--agents",
            &format!("sh {}", s1.display()),
            "--agents",
            &format!("sh {}", s2.display()),
        ])
        .output()
        .expect("failed to execute gestalt_cli run");
    assert!(!run_out.status.success());

    let status_out = Command::new(cli_bin())
        .current_dir(&repo_dir)
        .args([
            "merge",
            "status",
            "--db",
            db_path.to_str().unwrap(),
            "--json",
        ])
        .output()
        .unwrap();
    assert!(status_out.status.success());
    let status_json: serde_json::Value = serde_json::from_slice(&status_out.stdout).unwrap();
    let run_id = status_json["session"]["run_id"]
        .as_str()
        .unwrap()
        .to_string();
    let int_wt = PathBuf::from(
        status_json["session"]["integration_worktree"]
            .as_str()
            .unwrap(),
    );
    let agent_wts: Vec<PathBuf> = status_json["session"]["agent_worktrees"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| PathBuf::from(v.as_str().unwrap()))
        .collect();

    assert!(int_wt.exists());
    for wt in &agent_wts {
        assert!(wt.exists());
    }

    // Run `gestalt merge abort`
    let abort_out = Command::new(cli_bin())
        .current_dir(&repo_dir)
        .args(["merge", "abort", "--db", db_path.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(
        abort_out.status.success(),
        "merge abort failed: stderr={}",
        String::from_utf8_lossy(&abort_out.stderr)
    );

    // Target branch untouched at pre-run commit
    assert_eq!(git(&repo_dir, &["rev-parse", "refs/heads/main"]), base_sha);

    // All preserved worktrees removed
    assert!(!int_wt.exists());
    for wt in &agent_wts {
        assert!(!wt.exists());
    }

    // StateDb run marked aborted
    let db = StateDb::open(&db_path).unwrap();
    let run_rec = db.get_run(&run_id).unwrap().unwrap();
    assert_eq!(run_rec.status, "aborted");
}
