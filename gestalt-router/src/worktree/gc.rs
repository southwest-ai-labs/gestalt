use std::collections::HashSet;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, SystemTime};

pub struct WorktreeGc {
    pub base_dir: PathBuf,
    pub max_age: Duration,
}

fn is_protected_path(path: &Path, protected_paths: &HashSet<PathBuf>) -> bool {
    if gestalt_merge::is_worktree_marked_preserved(path) {
        return true;
    }
    if protected_paths.contains(path) {
        return true;
    }
    if let Ok(canon) = std::fs::canonicalize(path) {
        if protected_paths.contains(&canon) {
            return true;
        }
    }
    false
}

impl WorktreeGc {
    pub async fn clean_stale(&self) -> Result<usize, io::Error> {
        self.clean_stale_with_protected(&HashSet::new()).await
    }

    /// Clean stale worktrees while skipping any path belonging to an active
    /// conflicted merge session recorded in `state_db`.
    pub async fn clean_stale_with_state_db(
        &self,
        state_db: &gestalt_state::StateDb,
    ) -> Result<usize, io::Error> {
        let protected = gestalt_merge::protected_worktree_paths(state_db)
            .map_err(|e| io::Error::other(e.to_string()))?;
        self.clean_stale_with_protected(&protected).await
    }

    /// Clean stale worktrees while skipping any path in `protected_paths` or
    /// marked with a conflict-preservation marker.
    pub async fn clean_stale_with_protected(
        &self,
        protected_paths: &HashSet<PathBuf>,
    ) -> Result<usize, io::Error> {
        if !self.base_dir.exists() || !self.base_dir.is_dir() {
            return Ok(0);
        }

        let mut count = 0;
        let mut entries = tokio::fs::read_dir(&self.base_dir).await?;
        let now = SystemTime::now();

        while let Some(entry) = entries.next_entry().await? {
            let metadata = entry.metadata().await?;
            if metadata.is_dir() {
                let path = entry.path();
                if is_protected_path(&path, protected_paths) {
                    continue;
                }

                if let Ok(modified) = metadata.modified() {
                    if let Ok(age) = now.duration_since(modified) {
                        if age > self.max_age {
                            tokio::task::spawn_blocking(move || {
                                // Try git worktree remove
                                let _ = Command::new("git")
                                    .args(["worktree", "remove", "--force"])
                                    .arg(&path)
                                    .output();

                                // Ensure cleanup if git command failed or wasn't a worktree
                                if path.exists() {
                                    let _ = std::fs::remove_dir_all(&path);
                                }
                            })
                            .await
                            .map_err(io::Error::other)?;

                            count += 1;
                        }
                    }
                }
            }
        }

        Ok(count)
    }
}
