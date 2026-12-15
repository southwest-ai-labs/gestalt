//! Declarative worktree lifecycle hooks (`.gestalt/worktree.toml`).
//!
//! Tool-agnostic worktree bootstrap & teardown hardened for Gestalt:
//! - No `sh -c` or `powershell -Command`: every hook runs as explicit `[program, args...]`.
//! - Shared cache linking (e.g. `.pnpm-store`, `target`) prevents disk bloat across parallel agents.
//! - Strict relative-path containment prevents path traversal outside repo/worktree roots.

use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::process::Command;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct HookCommand {
    pub program: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub allow_failure: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SharedCacheLink {
    pub source_rel: String,
    pub target_rel: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq)]
pub struct WorktreeHooksConfig {
    #[serde(default)]
    pub env_copy: Vec<String>,
    #[serde(default)]
    pub shared_caches: Vec<SharedCacheLink>,
    #[serde(default)]
    pub bootstrap: Vec<HookCommand>,
    #[serde(default)]
    pub teardown: Vec<HookCommand>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HookExecutionReport {
    pub copied_files: Vec<String>,
    pub linked_caches: Vec<String>,
    pub commands_run: Vec<String>,
    pub warnings: Vec<String>,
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

pub fn validate_relative_path(rel: &str) -> Result<PathBuf, String> {
    if rel.trim().is_empty() {
        return Err("Hook path cannot be empty".to_string());
    }
    let path = Path::new(rel);
    if path.is_absolute() {
        return Err(format!(
            "Absolute path not allowed in worktree hooks: {rel}"
        ));
    }
    for comp in path.components() {
        match comp {
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(format!(
                    "Path traversal not allowed in worktree hooks: {rel}"
                ));
            },
            Component::CurDir | Component::Normal(_) => {},
        }
    }
    Ok(path.to_path_buf())
}

pub fn validate_hook_command(cmd: &HookCommand) -> Result<(), String> {
    let prog = cmd.program.trim();
    if prog.is_empty() {
        return Err("Hook command program cannot be empty".to_string());
    }
    if prog.contains('/') || prog.contains('\\') {
        return Err(format!(
            "Hook program must be a bare executable name: {prog}"
        ));
    }
    let lower = prog.to_ascii_lowercase();
    if DISALLOWED_SHELLS.contains(&lower.as_str()) {
        return Err(format!(
            "Shell interpreter '{prog}' is disallowed in worktree hooks; use explicit argv"
        ));
    }
    Ok(())
}

impl WorktreeHooksConfig {
    pub fn load_from_repo(repo_root: &Path) -> Result<Option<Self>, String> {
        let cfg_path = repo_root.join(".gestalt").join("worktree.toml");
        if !cfg_path.exists() {
            return Ok(None);
        }
        let raw = fs::read_to_string(&cfg_path)
            .map_err(|e| format!("Failed reading {}: {e}", cfg_path.display()))?;
        let parsed: Self = toml::from_str(&raw)
            .map_err(|e| format!("Invalid TOML in {}: {e}", cfg_path.display()))?;
        parsed.validate()?;
        Ok(Some(parsed))
    }

    pub fn validate(&self) -> Result<(), String> {
        for rel in &self.env_copy {
            validate_relative_path(rel)?;
        }
        for link in &self.shared_caches {
            validate_relative_path(&link.source_rel)?;
            validate_relative_path(&link.target_rel)?;
        }
        for cmd in self.bootstrap.iter().chain(self.teardown.iter()) {
            validate_hook_command(cmd)?;
        }
        Ok(())
    }

    pub fn run_bootstrap(
        &self,
        repo_root: &Path,
        worktree_root: &Path,
    ) -> Result<HookExecutionReport, String> {
        self.validate()?;
        let mut report = HookExecutionReport::default();

        for rel in &self.env_copy {
            let rel_path = validate_relative_path(rel)?;
            let src = repo_root.join(&rel_path);
            let dst = worktree_root.join(&rel_path);
            if !src.exists() {
                report
                    .warnings
                    .push(format!("env_copy source missing, skipped: {rel}"));
                continue;
            }
            if let Some(parent) = dst.parent() {
                fs::create_dir_all(parent)
                    .map_err(|e| format!("Failed creating parent for {rel}: {e}"))?;
            }
            fs::copy(&src, &dst).map_err(|e| format!("Failed copying {rel} into worktree: {e}"))?;
            report.copied_files.push(rel.clone());
        }

        for link in &self.shared_caches {
            let src_rel = validate_relative_path(&link.source_rel)?;
            let dst_rel = validate_relative_path(&link.target_rel)?;
            let src = repo_root.join(&src_rel);
            let dst = worktree_root.join(&dst_rel);
            if !src.exists() {
                report.warnings.push(format!(
                    "shared_cache source missing, skipped: {}",
                    link.source_rel
                ));
                continue;
            }
            if dst.exists() {
                continue;
            }
            if let Some(parent) = dst.parent() {
                fs::create_dir_all(parent).map_err(|e| {
                    format!("Failed creating cache parent {}: {e}", link.target_rel)
                })?;
            }
            create_dir_or_file_symlink(&src, &dst).map_err(|e| {
                format!(
                    "Failed linking shared cache {} -> {}: {e}",
                    link.source_rel, link.target_rel
                )
            })?;
            report.linked_caches.push(link.target_rel.clone());
        }

        run_command_list(&self.bootstrap, worktree_root, &mut report)?;
        Ok(report)
    }

    pub fn run_teardown(&self, worktree_root: &Path) -> Result<HookExecutionReport, String> {
        self.validate()?;
        let mut report = HookExecutionReport::default();
        run_command_list(&self.teardown, worktree_root, &mut report)?;
        Ok(report)
    }
}

fn run_command_list(
    commands: &[HookCommand],
    cwd: &Path,
    report: &mut HookExecutionReport,
) -> Result<(), String> {
    for cmd in commands {
        validate_hook_command(cmd)?;
        let status = Command::new(&cmd.program)
            .args(&cmd.args)
            .current_dir(cwd)
            .status()
            .map_err(|e| format!("Failed spawning hook '{}': {e}", cmd.program))?;
        let label = format!("{} {}", cmd.program, cmd.args.join(" "))
            .trim()
            .to_string();
        if status.success() {
            report.commands_run.push(label);
        } else if cmd.allow_failure {
            report.warnings.push(format!(
                "Hook '{label}' exited with {} (allow_failure=true)",
                status
            ));
        } else {
            return Err(format!("Hook '{label}' failed with status {status}"));
        }
    }
    Ok(())
}

#[cfg(unix)]
fn create_dir_or_file_symlink(src: &Path, dst: &Path) -> std::io::Result<()> {
    std::os::unix::fs::symlink(src, dst)
}

#[cfg(windows)]
fn create_dir_or_file_symlink(src: &Path, dst: &Path) -> std::io::Result<()> {
    if src.is_dir() {
        std::os::windows::fs::symlink_dir(src, dst)
    } else {
        std::os::windows::fs::symlink_file(src, dst)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_shell_interpreters() {
        let bad = HookCommand {
            program: "bash".to_string(),
            args: vec!["-c".to_string(), "echo hi".to_string()],
            allow_failure: false,
        };
        assert!(validate_hook_command(&bad).is_err());
    }

    #[test]
    fn rejects_path_traversal() {
        assert!(validate_relative_path("../.env").is_err());
        assert!(validate_relative_path("/etc/passwd").is_err());
        assert!(validate_relative_path(".env.local").is_ok());
    }
}
