//! Canonical workspace path resolution and confinement for `gestalt_mcp` tools.
//!
//! All path-accepting MCP handlers must resolve caller-supplied paths through
//! this module and pass the returned canonical `PathBuf` to downstream sinks
//! (filesystem, git, ripgrep, Tantivy, SQLite) rather than the raw input.

use std::ffi::OsString;
use std::path::{Component, Path, PathBuf};

const MAX_SYMLINK_DEPTH: usize = 40;

/// Resolves and canonicalizes the workspace root directory.
///
/// Uses `GESTALT_WORKSPACE_ROOT` when set, otherwise defaults to the canonical
/// current working directory.
pub fn resolve_workspace_root() -> Result<PathBuf, String> {
    if let Ok(root_str) = std::env::var("GESTALT_WORKSPACE_ROOT") {
        let p = PathBuf::from(&root_str);
        if !p.exists() {
            return Err(format!(
                "GESTALT_WORKSPACE_ROOT '{}' does not exist",
                root_str
            ));
        }
        std::fs::canonicalize(&p)
            .map_err(|e| format!("Invalid GESTALT_WORKSPACE_ROOT '{}': {}", root_str, e))
    } else {
        std::env::current_dir()
            .and_then(std::fs::canonicalize)
            .map_err(|e| format!("Failed to resolve current directory: {}", e))
    }
}

/// Resolves `raw_path` against `GESTALT_WORKSPACE_ROOT` (or canonical cwd when
/// unset) and verifies that the resulting canonical path stays inside the
/// workspace root.
pub fn resolve_workspace_path(raw_path: &str) -> Result<PathBuf, String> {
    let workspace_root = resolve_workspace_root()?;
    resolve_path_in_workspace(raw_path, &workspace_root)
}

/// Resolves `raw_path` against an explicit `workspace_root` and verifies that
/// the resulting canonical path stays inside `workspace_root`.
///
/// Handles both existing and non-existing target paths by canonicalizing the
/// deepest existing ancestor (following symlinks, including broken symlinks)
/// and appending normalized remaining components.
pub fn resolve_path_in_workspace(raw_path: &str, workspace_root: &Path) -> Result<PathBuf, String> {
    if raw_path.contains('\0') {
        return Err("Invalid path: contains null byte".to_string());
    }

    let canonical_workspace = canonical_workspace(workspace_root)?;

    let trimmed = raw_path.trim();
    if trimmed.is_empty() {
        return Ok(canonical_workspace);
    }

    if is_tilde_path(trimmed) {
        return Err(format!(
            "Path '{}' is outside the workspace: '~' home references are not allowed",
            raw_path
        ));
    }

    let resolved = resolve_path(Path::new(trimmed), &canonical_workspace, 0)?;
    if !resolved.starts_with(&canonical_workspace) {
        return Err(format!("Path '{}' is outside the workspace", raw_path));
    }

    Ok(resolved)
}

/// Lexically normalize a path: drop `.` components and resolve `..` against
/// preceding components without touching the filesystem.
fn normalize_path(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {},
            Component::ParentDir => {
                if !out.pop() {
                    // Nothing to pop (relative path escaping its root):
                    // keep the `..` so the containment check can reject it.
                    out.push("..");
                }
            },
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn is_tilde_path(candidate: &str) -> bool {
    // `~`, `~/...`, `~\...` and `~user/...` home-directory references.
    candidate == "~"
        || candidate.strip_prefix('~').is_some_and(|rest| {
            rest.starts_with(['/', '\\'])
                || rest
                    .chars()
                    .next()
                    .is_some_and(|c| c.is_alphanumeric() || c == '_')
        })
}

/// Resolve `path` (against `base` when relative) by lexically normalizing
/// `.`/`..`, canonicalizing the deepest existing ancestor (resolving symlinks,
/// including broken symlinks), and appending any remaining non-existent suffix.
fn resolve_path(path: &Path, base: &Path, depth: usize) -> Result<PathBuf, String> {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        base.join(path)
    };
    let normalized = normalize_path(&absolute);

    let mut existing = normalized.clone();
    let mut suffix: Vec<OsString> = Vec::new();
    while existing.symlink_metadata().is_err() {
        match existing.file_name() {
            Some(name) => {
                suffix.push(name.to_os_string());
                existing.pop();
            },
            None => break,
        }
    }

    let mut resolved = match existing.canonicalize() {
        Ok(p) => p,
        Err(_) => {
            let is_symlink = existing
                .symlink_metadata()
                .is_ok_and(|m| m.file_type().is_symlink());
            if is_symlink {
                if depth >= MAX_SYMLINK_DEPTH {
                    return Err("Path resolution exceeded symlink recursion limit".to_string());
                }
                let target = std::fs::read_link(&existing)
                    .map_err(|_| "Failed to resolve symlink target".to_string())?;
                let parent = existing
                    .parent()
                    .map(Path::to_path_buf)
                    .unwrap_or_else(|| PathBuf::from("/"));
                resolve_path(&target, &parent, depth + 1)?
            } else {
                normalize_path(&existing)
            }
        },
    };

    for name in suffix.iter().rev() {
        resolved.push(name);
    }

    Ok(normalize_path(&resolved))
}

fn canonical_workspace(workspace: &Path) -> Result<PathBuf, String> {
    if workspace.is_absolute() {
        resolve_path(workspace, Path::new("/"), 0)
    } else {
        let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/"));
        resolve_path(workspace, &cwd, 0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn resolves_valid_relative_and_absolute_paths_in_workspace() {
        let ws = tempdir().unwrap();
        let ws_canon = std::fs::canonicalize(ws.path()).unwrap();
        let sub = ws_canon.join("src");
        std::fs::create_dir_all(&sub).unwrap();
        let file = sub.join("lib.rs");
        std::fs::write(&file, "fn main() {}").unwrap();

        assert_eq!(resolve_path_in_workspace(".", &ws_canon).unwrap(), ws_canon);
        assert_eq!(
            resolve_path_in_workspace("src/lib.rs", &ws_canon).unwrap(),
            file
        );
        assert_eq!(
            resolve_path_in_workspace(file.to_str().unwrap(), &ws_canon).unwrap(),
            file
        );
        // Non-existent nested path inside workspace is allowed (e.g. new index/db)
        assert_eq!(
            resolve_path_in_workspace("new_dir/sub/index", &ws_canon).unwrap(),
            ws_canon.join("new_dir/sub/index")
        );
    }

    #[test]
    fn rejects_absolute_traversal_tilde_and_sibling_prefix() {
        let parent = tempdir().unwrap();
        let ws = parent.path().join("workspace");
        let sibling = parent.path().join("workspace-evil");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::create_dir_all(&sibling).unwrap();

        let ws_canon = std::fs::canonicalize(&ws).unwrap();
        let sibling_file = sibling.join("secret.txt");
        std::fs::write(&sibling_file, "secret").unwrap();

        // Absolute outside path
        assert!(resolve_path_in_workspace("/etc/passwd", &ws_canon).is_err());
        // Sibling directory with matching string prefix
        assert!(resolve_path_in_workspace(sibling_file.to_str().unwrap(), &ws_canon).is_err());
        // Relative parent traversal
        assert!(resolve_path_in_workspace("../workspace-evil/secret.txt", &ws_canon).is_err());
        assert!(resolve_path_in_workspace("sub/../../outside", &ws_canon).is_err());
        // Tilde home references
        assert!(resolve_path_in_workspace("~", &ws_canon).is_err());
        assert!(resolve_path_in_workspace("~/.ssh/id_rsa", &ws_canon).is_err());
        assert!(resolve_path_in_workspace("~root/.bashrc", &ws_canon).is_err());
        // Null byte
        assert!(resolve_path_in_workspace("file.txt\0.rs", &ws_canon).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn rejects_symlinks_and_broken_symlinks_escaping_workspace() {
        let parent = tempdir().unwrap();
        let ws = parent.path().join("workspace");
        let outside = parent.path().join("outside");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::create_dir_all(&outside).unwrap();

        let ws_canon = std::fs::canonicalize(&ws).unwrap();
        let outside_file = outside.join("canary.txt");
        std::fs::write(&outside_file, "canary").unwrap();

        // Existing symlink pointing outside
        let link_out = ws_canon.join("link_out");
        std::os::unix::fs::symlink(&outside, &link_out).unwrap();
        assert!(resolve_path_in_workspace("link_out", &ws_canon).is_err());
        assert!(resolve_path_in_workspace("link_out/canary.txt", &ws_canon).is_err());
        assert!(resolve_path_in_workspace("link_out/new_dir/meta.json", &ws_canon).is_err());

        // Broken symlink pointing to non-existent file outside workspace
        let broken_out = ws_canon.join("broken_out");
        std::os::unix::fs::symlink(outside.join("does_not_exist"), &broken_out).unwrap();
        assert!(resolve_path_in_workspace("broken_out", &ws_canon).is_err());
        assert!(resolve_path_in_workspace("broken_out/nested", &ws_canon).is_err());

        // Symlink loop
        let loop_a = ws_canon.join("loop_a");
        let loop_b = ws_canon.join("loop_b");
        std::os::unix::fs::symlink(&loop_b, &loop_a).unwrap();
        std::os::unix::fs::symlink(&loop_a, &loop_b).unwrap();
        assert!(resolve_path_in_workspace("loop_a", &ws_canon).is_err());

        // Symlink pointing inside workspace is allowed
        let inner = ws_canon.join("inner.txt");
        std::fs::write(&inner, "ok").unwrap();
        let link_in = ws_canon.join("link_in.txt");
        std::os::unix::fs::symlink(&inner, &link_in).unwrap();
        assert_eq!(
            resolve_path_in_workspace("link_in.txt", &ws_canon).unwrap(),
            inner
        );
    }
}
