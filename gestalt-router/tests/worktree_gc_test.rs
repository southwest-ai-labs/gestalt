use std::fs;
use std::path::PathBuf;
use std::time::{Duration, SystemTime};
use uuid::Uuid;

#[path = "../src/worktree/gc.rs"]
mod gc;
use gc::WorktreeGc;

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(name: &str) -> Self {
        let mut path = std::env::temp_dir();
        let unique_id = Uuid::new_v4().to_string();
        path.push(format!("{}_{}", name, unique_id));
        fs::create_dir_all(&path).unwrap();
        Self { path }
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

#[tokio::test]
async fn test_clean_stale() {
    let temp_dir = TempDir::new("gestalt_gc_test");

    let fresh_dir = temp_dir.path.join("fresh_wt");
    fs::create_dir(&fresh_dir).unwrap();

    let stale_dir = temp_dir.path.join("stale_wt");
    fs::create_dir(&stale_dir).unwrap();

    let stale_time = SystemTime::now() - Duration::from_secs(3 * 3600);

    // Set file time natively using Rust
    let file = fs::File::open(&stale_dir).unwrap();
    file.set_modified(stale_time).unwrap();

    let gc = WorktreeGc {
        base_dir: temp_dir.path.clone(),
        max_age: Duration::from_secs(2 * 3600),
    };

    let cleaned = gc.clean_stale().await.unwrap();
    assert_eq!(cleaned, 1);

    assert!(fresh_dir.exists(), "Fresh worktree should not be pruned");
    assert!(!stale_dir.exists(), "Stale worktree should be pruned");
}

#[tokio::test]
async fn test_clean_stale_skips_preserved_conflict_worktrees() {
    let temp_dir = TempDir::new("gestalt_gc_preserved_test");

    let stale_unprotected = temp_dir.path.join("stale_unprotected");
    fs::create_dir(&stale_unprotected).unwrap();

    let stale_marked = temp_dir.path.join("stale_marked_conflict");
    fs::create_dir(&stale_marked).unwrap();
    gestalt_merge::mark_worktree_preserved(&stale_marked, "run-conflict-1");

    let stale_db_protected = temp_dir.path.join("stale_db_conflict");
    fs::create_dir(&stale_db_protected).unwrap();

    let stale_time = SystemTime::now() - Duration::from_secs(3 * 3600);
    for dir in [&stale_unprotected, &stale_marked, &stale_db_protected] {
        let file = fs::File::open(dir).unwrap();
        file.set_modified(stale_time).unwrap();
    }

    // Record an active conflicted merge session in StateDb pointing to stale_db_protected
    let db = gestalt_state::StateDb::open(temp_dir.path.join("state.db")).unwrap();
    let now = chrono::Utc::now();
    let session = gestalt_merge::MergeSession {
        run_id: "run-conflict-2".to_string(),
        repo_dir: temp_dir.path.clone(),
        base_sha: "abc123".to_string(),
        current_commit: "abc123".to_string(),
        target_branch: "main".to_string(),
        integration_worktree: stale_db_protected.clone(),
        agent_worktrees: vec![],
        merged_branches: vec![],
        conflicting_branch: gestalt_merge::QueuedBranch {
            agent_id: "agent-2".to_string(),
            branch: "gestalt/run-conflict-2/agent-2".to_string(),
        },
        remaining_branches: vec![],
        conflicted_files: vec![],
        status: gestalt_merge::MergeSessionStatus::Conflicted,
        created_at: now,
        updated_at: now,
    };
    gestalt_merge::save_session(&db, &session).unwrap();

    let gc = WorktreeGc {
        base_dir: temp_dir.path.clone(),
        max_age: Duration::from_secs(2 * 3600),
    };

    let cleaned = gc.clean_stale_with_state_db(&db).await.unwrap();
    assert_eq!(
        cleaned, 1,
        "Only the unprotected stale worktree should be cleaned"
    );
    assert!(!stale_unprotected.exists());
    assert!(
        stale_marked.exists(),
        "Worktree with preserve marker must not be garbage collected"
    );
    assert!(
        stale_db_protected.exists(),
        "Worktree belonging to active conflicted merge session in StateDb must not be garbage collected"
    );
}
