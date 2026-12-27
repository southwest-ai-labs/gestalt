//! Declarative worktree lifecycle hooks (`.gestalt/worktree.toml`).
//!
//! Tool-agnostic worktree bootstrap & teardown hardened for Gestalt:
//! - Explicit repository trust verification via user-controlled `~/.gestalt/trusted_hooks.json`
//!   (keyed by canonical `repo_root` and `.gestalt/worktree.toml` SHA-256) before execution.
//! - Strict executable allowlist (plus user-approved exact `[program, args]` entries),
//!   dangerous-flag rejection, and sanitized subprocess environment (`env_clear()`).
//! - Shared cache linking (e.g. `.pnpm-store`, `target`) prevents disk bloat across parallel agents.
//! - Strict relative-path, symlink-rejection, and canonical-containment checks prevent path
//!   traversal or symlink escape outside `repo_root` / `worktree_root`.

use crate::exec_validation::{validate_bare_non_shell_program, ProgramValidationError};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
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

/// A single trusted repository entry stored in user-controlled local state
/// (default: `~/.gestalt/trusted_hooks.json`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TrustedHookEntry {
    /// Canonical path to the approved repository root.
    pub repo_root: String,
    /// Hex-encoded SHA-256 digest of the approved `.gestalt/worktree.toml` bytes.
    pub config_sha256: String,
    /// Optional user-approved exact `[program, args]` commands permitted beyond
    /// the narrow default executable allowlist.
    #[serde(default)]
    pub approved_commands: Vec<HookCommand>,
}

/// User-controlled trust store persisted at `~/.gestalt/trusted_hooks.json`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct TrustedHooksStore {
    #[serde(default)]
    pub entries: Vec<TrustedHookEntry>,
}

impl TrustedHooksStore {
    /// Resolves the default user-controlled trust store path:
    /// `$GESTALT_HOME/trusted_hooks.json` or `~/.gestalt/trusted_hooks.json`.
    ///
    /// Returns `None` if neither `GESTALT_HOME` nor a user home directory can be
    /// determined (never falls back to a path inside the repository).
    pub fn default_path() -> Option<PathBuf> {
        if let Some(gestalt_home) = std::env::var_os("GESTALT_HOME") {
            if !gestalt_home.is_empty() {
                return Some(PathBuf::from(gestalt_home).join("trusted_hooks.json"));
            }
        }
        dirs::home_dir().map(|home| home.join(".gestalt").join("trusted_hooks.json"))
    }

    pub fn load_from_path(path: &Path) -> Result<Self, String> {
        if !path.exists() {
            return Ok(Self::default());
        }
        let raw = fs::read_to_string(path)
            .map_err(|e| format!("Failed reading hook trust store {}: {e}", path.display()))?;
        serde_json::from_str(&raw)
            .map_err(|e| format!("Invalid JSON in hook trust store {}: {e}", path.display()))
    }

    pub fn save_to_path(&self, path: &Path) -> Result<(), String> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(|e| {
                format!(
                    "Failed creating trust store directory {}: {e}",
                    parent.display()
                )
            })?;
        }
        let json = serde_json::to_string_pretty(self)
            .map_err(|e| format!("Failed serializing hook trust store: {e}"))?;
        fs::write(path, json)
            .map_err(|e| format!("Failed writing hook trust store {}: {e}", path.display()))
    }

    pub fn trust_repo(
        &mut self,
        repo_root: &Path,
        config_sha256: String,
        approved_commands: Vec<HookCommand>,
    ) -> Result<(), String> {
        let canon = fs::canonicalize(repo_root).map_err(|e| {
            format!(
                "Failed canonicalizing repo root {}: {e}",
                repo_root.display()
            )
        })?;
        let key = canon.to_string_lossy().into_owned();
        self.entries.retain(|entry| entry.repo_root != key);
        self.entries.push(TrustedHookEntry {
            repo_root: key,
            config_sha256,
            approved_commands,
        });
        Ok(())
    }

    pub fn find_trusted_entry(
        &self,
        repo_root: &Path,
        config_sha256: &str,
    ) -> Result<Option<&TrustedHookEntry>, String> {
        let canon = fs::canonicalize(repo_root).map_err(|e| {
            format!(
                "Failed canonicalizing repo root {}: {e}",
                repo_root.display()
            )
        })?;
        let key = canon.to_string_lossy();
        Ok(self
            .entries
            .iter()
            .find(|entry| entry.repo_root == key && entry.config_sha256 == config_sha256))
    }
}

/// Policy controlling whether `.gestalt/worktree.toml` hooks may execute.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HookTrustPolicy {
    /// Path to user-controlled trust store (defaults to `~/.gestalt/trusted_hooks.json`).
    pub trust_store_path: Option<PathBuf>,
    /// Explicit programmatic opt-in allowing hooks without a trust-store entry.
    /// Defaults to `false`.
    pub allow_untrusted: bool,
    /// When `true`, untrusted or modified `.gestalt/worktree.toml` fails closed
    /// with an error instead of warning and skipping.
    pub strict_mode: bool,
}

impl Default for HookTrustPolicy {
    fn default() -> Self {
        Self {
            trust_store_path: TrustedHooksStore::default_path(),
            allow_untrusted: false,
            strict_mode: false,
        }
    }
}

impl HookTrustPolicy {
    /// Builds a trust policy using the default trust store path and optional
    /// strict-mode opt-in via `GESTALT_WORKTREE_HOOKS_STRICT=1|true`.
    pub fn from_env() -> Self {
        let strict_mode = std::env::var("GESTALT_WORKTREE_HOOKS_STRICT")
            .map(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes"))
            .unwrap_or(false);
        Self {
            trust_store_path: TrustedHooksStore::default_path(),
            allow_untrusted: false,
            strict_mode,
        }
    }
}

/// Outcome of loading and trust-checking `.gestalt/worktree.toml`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HookLoadOutcome {
    /// No `.gestalt/worktree.toml` present in the repository (fast no-op).
    Absent,
    /// Config exists but is not trusted (or was modified since approval); hooks must be skipped.
    Untrusted { reason: String },
    /// Config is trusted and validated, ready to execute.
    Trusted {
        config: WorktreeHooksConfig,
        approved_commands: Vec<HookCommand>,
    },
}

/// Narrow default allowlist of safe build/package/VCS executables permitted in worktree hooks.
/// Wrappers and interpreters (`sh`, `bash`, `env`, `python3`, `node`, `perl`, `ruby`, etc.)
/// are rejected unless explicitly approved as an exact `[program, args]` entry in the user's
/// trust store.
pub const ALLOWED_HOOK_PROGRAMS: &[&str] = &["git", "cargo", "npm", "pnpm", "yarn", "go"];

/// Minimal allowlist of safe environment variables forwarded to hook subprocesses.
/// Untrusted overrides such as `LD_PRELOAD`, `GIT_SSH_COMMAND`, `GIT_CONFIG_PARAMETERS`,
/// `NODE_OPTIONS`, `RUSTC_WRAPPER`, etc. are never inherited.
const SAFE_HOOK_ENV_VARS: &[&str] = &[
    "PATH",
    "HOME",
    "USER",
    "LOGNAME",
    "LANG",
    "LC_ALL",
    "LC_CTYPE",
    "TERM",
    "TMPDIR",
    "TEMP",
    "TMP",
    "CARGO_HOME",
    "RUSTUP_HOME",
    "GOPATH",
    "GOMODCACHE",
    "GOCACHE",
    "XDG_CACHE_HOME",
    "XDG_CONFIG_HOME",
    "XDG_DATA_HOME",
    "NO_COLOR",
    "CI",
    #[cfg(windows)]
    "USERPROFILE",
    #[cfg(windows)]
    "APPDATA",
    #[cfg(windows)]
    "LOCALAPPDATA",
    #[cfg(windows)]
    "SYSTEMROOT",
    #[cfg(windows)]
    "COMSPEC",
];

pub fn compute_config_sha256(raw: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(raw);
    format!("{:x}", hasher.finalize())
}

pub fn validate_relative_path(rel: &str) -> Result<PathBuf, String> {
    if rel.trim().is_empty() {
        return Err("Hook path cannot be empty".to_string());
    }
    if rel.contains('\0') {
        return Err(format!("NUL byte not allowed in worktree hook path: {rel}"));
    }
    let path = Path::new(rel);
    if path.is_absolute() {
        return Err(format!(
            "Absolute path not allowed in worktree hooks: {rel}"
        ));
    }
    let mut has_normal = false;
    for comp in path.components() {
        match comp {
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(format!(
                    "Path traversal not allowed in worktree hooks: {rel}"
                ));
            },
            Component::CurDir => {},
            Component::Normal(_) => {
                has_normal = true;
            },
        }
    }
    if !has_normal {
        return Err(format!(
            "Hook path must reference a relative file or directory: {rel}"
        ));
    }
    Ok(path.to_path_buf())
}

fn validate_program_hygiene(cmd: &HookCommand) -> Result<String, String> {
    let prog = cmd.program.trim();
    if prog.is_empty() {
        return Err("Hook command program cannot be empty".to_string());
    }
    if prog.contains('\0') || cmd.args.iter().any(|a| a.contains('\0')) {
        return Err("Hook command cannot contain NUL bytes".to_string());
    }
    if prog.contains('/') || prog.contains('\\') {
        return Err(format!(
            "Hook program must be a bare executable name: {prog}"
        ));
    }
    Ok(prog.to_string())
}

fn validate_allowed_program_args(canonical_prog: &str, args: &[String]) -> Result<(), String> {
    match canonical_prog {
        "git" => {
            let mut saw_subcommand = false;
            for arg in args {
                if arg == "--" {
                    break;
                }
                if arg == "-c"
                    || arg.starts_with("-c")
                    || arg == "-C"
                    || arg.starts_with("-C")
                    || arg == "--config-env"
                    || arg.starts_with("--config-env=")
                    || arg == "--exec-path"
                    || arg.starts_with("--exec-path=")
                    || arg == "--git-dir"
                    || arg.starts_with("--git-dir=")
                    || arg == "--work-tree"
                    || arg.starts_with("--work-tree=")
                    || arg == "--upload-pack"
                    || arg.starts_with("--upload-pack=")
                    || arg == "--receive-pack"
                    || arg.starts_with("--receive-pack=")
                {
                    return Err(format!(
                        "Dangerous git flag '{arg}' is disallowed in worktree hooks"
                    ));
                }
                if !saw_subcommand && !arg.starts_with('-') {
                    saw_subcommand = true;
                    if arg == "config" {
                        return Err(
                            "git subcommand 'config' is disallowed in worktree hooks".to_string()
                        );
                    }
                }
            }
        },
        "cargo" => {
            for arg in args {
                if arg == "--" {
                    break;
                }
                if arg == "--config" || arg.starts_with("--config=") || arg == "-Z" {
                    return Err(format!(
                        "Dangerous cargo flag '{arg}' is disallowed in worktree hooks"
                    ));
                }
            }
        },
        "npm" | "pnpm" | "yarn" => {
            let mut saw_subcommand = false;
            for arg in args {
                if arg == "--" {
                    break;
                }
                if arg == "--script-shell"
                    || arg.starts_with("--script-shell=")
                    || arg == "--userconfig"
                    || arg.starts_with("--userconfig=")
                    || arg == "--globalconfig"
                    || arg.starts_with("--globalconfig=")
                {
                    return Err(format!(
                        "Dangerous {canonical_prog} flag '{arg}' is disallowed in worktree hooks"
                    ));
                }
                if !saw_subcommand && !arg.starts_with('-') {
                    saw_subcommand = true;
                    if matches!(arg.as_str(), "exec" | "dlx") {
                        return Err(format!(
                            "{canonical_prog} subcommand '{arg}' is disallowed in worktree hooks"
                        ));
                    }
                }
            }
        },
        "go" => {
            for arg in args {
                if arg == "--" {
                    break;
                }
                if arg == "-exec"
                    || arg.starts_with("-exec=")
                    || arg == "-toolexec"
                    || arg.starts_with("-toolexec=")
                {
                    return Err(format!(
                        "Dangerous go flag '{arg}' is disallowed in worktree hooks"
                    ));
                }
            }
        },
        _ => {},
    }
    Ok(())
}

pub fn validate_hook_command(cmd: &HookCommand) -> Result<(), String> {
    let prog = validate_bare_non_shell_program(&cmd.program).map_err(|err| match err {
        ProgramValidationError::Empty => "Hook command program cannot be empty".to_string(),
        ProgramValidationError::ContainsPathSeparator => {
            if cmd.program.contains('\0') || cmd.args.iter().any(|a| a.contains('\0')) {
                "Hook command cannot contain NUL bytes".to_string()
            } else {
                format!(
                    "Hook program must be a bare executable name: {}",
                    cmd.program.trim()
                )
            }
        },
        ProgramValidationError::DisallowedShell => format!(
            "Program '{}' is not in the worktree hook allowlist ({}); approve exact command in trusted_hooks.json to opt in",
            cmd.program.trim(),
            ALLOWED_HOOK_PROGRAMS.join(", ")
        ),
    })?;
    if prog.contains('\0') || cmd.args.iter().any(|a| a.contains('\0')) {
        return Err("Hook command cannot contain NUL bytes".to_string());
    }
    let lower = prog.to_ascii_lowercase();
    let canonical_prog = lower.strip_suffix(".exe").unwrap_or(&lower);
    if !ALLOWED_HOOK_PROGRAMS.contains(&canonical_prog) {
        return Err(format!(
            "Program '{prog}' is not in the worktree hook allowlist ({}); approve exact command in trusted_hooks.json to opt in",
            ALLOWED_HOOK_PROGRAMS.join(", ")
        ));
    }
    validate_allowed_program_args(canonical_prog, &cmd.args)
}

pub fn validate_hook_command_with_approved(
    cmd: &HookCommand,
    approved_commands: &[HookCommand],
) -> Result<(), String> {
    let _ = validate_program_hygiene(cmd)?;
    if approved_commands
        .iter()
        .any(|approved| approved.program == cmd.program && approved.args == cmd.args)
    {
        return Ok(());
    }
    validate_hook_command(cmd)
}

/// Checks `fs::symlink_metadata` on every path component of `rel` under `root`,
/// rejecting any symlink component (including dangling symlinks).
fn reject_symlinks_in_relative_path(root: &Path, rel: &Path) -> Result<(), String> {
    let mut current = root.to_path_buf();
    for comp in rel.components() {
        match comp {
            Component::CurDir => continue,
            Component::Normal(part) => {
                current.push(part);
                match fs::symlink_metadata(&current) {
                    Ok(meta) => {
                        if meta.file_type().is_symlink() {
                            return Err(format!(
                                "Symlink not allowed in worktree hook path: {}",
                                current.display()
                            ));
                        }
                    },
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                        break;
                    },
                    Err(e) => {
                        return Err(format!(
                            "Failed inspecting worktree hook path {}: {e}",
                            current.display()
                        ));
                    },
                }
            },
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(format!(
                    "Path traversal not allowed in worktree hooks: {}",
                    rel.display()
                ));
            },
        }
    }
    Ok(())
}

/// Creates missing parent directories for `rel` under `canon_root` component-by-component,
/// rejecting any symlink or non-directory ancestor, then canonicalizes the resulting parent
/// and verifies it stays contained within `canon_root`.
fn ensure_safe_parent_dir(canon_root: &Path, rel: &Path) -> Result<PathBuf, String> {
    let mut current = canon_root.to_path_buf();
    if let Some(parent_rel) = rel.parent() {
        for comp in parent_rel.components() {
            match comp {
                Component::CurDir => continue,
                Component::Normal(part) => {
                    current.push(part);
                    match fs::symlink_metadata(&current) {
                        Ok(meta) => {
                            if meta.file_type().is_symlink() {
                                return Err(format!(
                                    "Symlinked parent directory not allowed in worktree: {}",
                                    current.display()
                                ));
                            }
                            if !meta.file_type().is_dir() {
                                return Err(format!(
                                    "Non-directory parent component in worktree: {}",
                                    current.display()
                                ));
                            }
                        },
                        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                            fs::create_dir(&current).map_err(|e| {
                                format!(
                                    "Failed creating parent directory {}: {e}",
                                    current.display()
                                )
                            })?;
                        },
                        Err(e) => {
                            return Err(format!(
                                "Failed inspecting parent directory {}: {e}",
                                current.display()
                            ));
                        },
                    }
                },
                Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                    return Err(format!(
                        "Path traversal not allowed in worktree hooks: {}",
                        rel.display()
                    ));
                },
            }
        }
    }
    let canon_parent = fs::canonicalize(&current).map_err(|e| {
        format!(
            "Failed canonicalizing destination parent {}: {e}",
            current.display()
        )
    })?;
    if !canon_parent.starts_with(canon_root) {
        return Err(format!(
            "Destination parent {} escapes worktree root {}",
            canon_parent.display(),
            canon_root.display()
        ));
    }
    Ok(canon_parent)
}

fn read_contained_config_bytes(repo_root: &Path) -> Result<Option<Vec<u8>>, String> {
    let canon_repo_root = fs::canonicalize(repo_root).map_err(|e| {
        format!(
            "Failed canonicalizing repo root {}: {e}",
            repo_root.display()
        )
    })?;
    let cfg_rel = Path::new(".gestalt").join("worktree.toml");
    reject_symlinks_in_relative_path(&canon_repo_root, &cfg_rel)?;
    let cfg_path = canon_repo_root.join(&cfg_rel);
    match fs::symlink_metadata(&cfg_path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(format!(
                    "Symlink not allowed for worktree hooks config: {}",
                    cfg_path.display()
                ));
            }
            if !meta.file_type().is_file() {
                return Err(format!(
                    "Worktree hooks config must be a regular file: {}",
                    cfg_path.display()
                ));
            }
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => {
            return Err(format!(
                "Failed inspecting worktree hooks config {}: {e}",
                cfg_path.display()
            ));
        },
    }
    let canon_cfg = fs::canonicalize(&cfg_path).map_err(|e| {
        format!(
            "Failed canonicalizing worktree hooks config {}: {e}",
            cfg_path.display()
        )
    })?;
    if !canon_cfg.starts_with(&canon_repo_root) {
        return Err(format!(
            "Worktree hooks config {} escapes repo root {}",
            canon_cfg.display(),
            canon_repo_root.display()
        ));
    }
    let bytes =
        fs::read(&canon_cfg).map_err(|e| format!("Failed reading {}: {e}", canon_cfg.display()))?;
    Ok(Some(bytes))
}

impl WorktreeHooksConfig {
    /// Loads and validates `.gestalt/worktree.toml` without checking repository trust.
    /// Prefer [`Self::load_trusted_from_repo`] for automatic worktree lifecycle execution.
    pub fn load_from_repo(repo_root: &Path) -> Result<Option<Self>, String> {
        let Some(raw_bytes) = read_contained_config_bytes(repo_root)? else {
            return Ok(None);
        };
        let raw = String::from_utf8(raw_bytes)
            .map_err(|e| format!("Invalid UTF-8 in .gestalt/worktree.toml: {e}"))?;
        let parsed: Self = toml::from_str(&raw)
            .map_err(|e| format!("Invalid TOML in .gestalt/worktree.toml: {e}"))?;
        parsed.validate()?;
        Ok(Some(parsed))
    }

    /// Loads `.gestalt/worktree.toml` and verifies repository trust (canonical `repo_root`
    /// and config SHA-256) against `policy` before parsing/validating commands.
    pub fn load_trusted_from_repo(
        repo_root: &Path,
        policy: &HookTrustPolicy,
    ) -> Result<HookLoadOutcome, String> {
        let Some(raw_bytes) = read_contained_config_bytes(repo_root)? else {
            return Ok(HookLoadOutcome::Absent);
        };
        let config_sha256 = compute_config_sha256(&raw_bytes);

        let approved_commands = if let Some(store_path) = &policy.trust_store_path {
            let store = TrustedHooksStore::load_from_path(store_path)?;
            store
                .find_trusted_entry(repo_root, &config_sha256)?
                .map(|entry| entry.approved_commands.clone())
        } else {
            None
        };

        let approved_commands = match (approved_commands, policy.allow_untrusted) {
            (Some(cmds), _) => cmds,
            (None, true) => Vec::new(),
            (None, false) => {
                let reason = format!(
                    "Untrusted or modified .gestalt/worktree.toml in {} (sha256={}); approve it in trusted_hooks.json to enable hooks",
                    repo_root.display(),
                    config_sha256
                );
                if policy.strict_mode {
                    return Err(reason);
                }
                return Ok(HookLoadOutcome::Untrusted { reason });
            },
        };

        let raw = String::from_utf8(raw_bytes)
            .map_err(|e| format!("Invalid UTF-8 in .gestalt/worktree.toml: {e}"))?;
        let parsed: Self = toml::from_str(&raw)
            .map_err(|e| format!("Invalid TOML in .gestalt/worktree.toml: {e}"))?;
        parsed.validate_with_approved(&approved_commands)?;
        Ok(HookLoadOutcome::Trusted {
            config: parsed,
            approved_commands,
        })
    }

    pub fn validate(&self) -> Result<(), String> {
        self.validate_with_approved(&[])
    }

    pub fn validate_with_approved(&self, approved_commands: &[HookCommand]) -> Result<(), String> {
        for rel in &self.env_copy {
            validate_relative_path(rel)?;
        }
        for link in &self.shared_caches {
            validate_relative_path(&link.source_rel)?;
            validate_relative_path(&link.target_rel)?;
        }
        for cmd in self.bootstrap.iter().chain(self.teardown.iter()) {
            validate_hook_command_with_approved(cmd, approved_commands)?;
        }
        Ok(())
    }

    pub fn run_bootstrap(
        &self,
        repo_root: &Path,
        worktree_root: &Path,
    ) -> Result<HookExecutionReport, String> {
        self.run_bootstrap_with_approved(repo_root, worktree_root, &[])
    }

    pub fn run_bootstrap_with_approved(
        &self,
        repo_root: &Path,
        worktree_root: &Path,
        approved_commands: &[HookCommand],
    ) -> Result<HookExecutionReport, String> {
        self.validate_with_approved(approved_commands)?;
        let canon_repo_root = fs::canonicalize(repo_root).map_err(|e| {
            format!(
                "Failed canonicalizing repo root {}: {e}",
                repo_root.display()
            )
        })?;
        let canon_worktree_root = fs::canonicalize(worktree_root).map_err(|e| {
            format!(
                "Failed canonicalizing worktree root {}: {e}",
                worktree_root.display()
            )
        })?;

        let mut report = HookExecutionReport::default();

        for rel in &self.env_copy {
            let rel_path = validate_relative_path(rel)?;
            reject_symlinks_in_relative_path(&canon_repo_root, &rel_path)?;

            let src = canon_repo_root.join(&rel_path);
            match fs::symlink_metadata(&src) {
                Ok(meta) => {
                    if meta.file_type().is_symlink() {
                        return Err(format!("Symlink not allowed in env_copy source: {rel}"));
                    }
                    if !meta.file_type().is_file() {
                        return Err(format!("env_copy source must be a regular file: {rel}"));
                    }
                },
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    report
                        .warnings
                        .push(format!("env_copy source missing, skipped: {rel}"));
                    continue;
                },
                Err(e) => {
                    return Err(format!("Failed inspecting env_copy source {rel}: {e}"));
                },
            }

            let canon_src = fs::canonicalize(&src)
                .map_err(|e| format!("Failed canonicalizing env_copy source {rel}: {e}"))?;
            if !canon_src.starts_with(&canon_repo_root) {
                return Err(format!(
                    "env_copy source '{rel}' escapes repo root {}",
                    canon_repo_root.display()
                ));
            }

            reject_symlinks_in_relative_path(&canon_worktree_root, &rel_path)?;
            let canon_dst_parent = ensure_safe_parent_dir(&canon_worktree_root, &rel_path)?;
            let file_name = rel_path
                .file_name()
                .ok_or_else(|| format!("Invalid env_copy target path: {rel}"))?;
            let final_dst = canon_dst_parent.join(file_name);
            if let Ok(meta) = fs::symlink_metadata(&final_dst) {
                if meta.file_type().is_symlink() {
                    return Err(format!(
                        "Symlink not allowed at env_copy destination: {rel}"
                    ));
                }
            }

            fs::copy(&canon_src, &final_dst)
                .map_err(|e| format!("Failed copying {rel} into worktree: {e}"))?;
            report.copied_files.push(rel.clone());
        }

        for link in &self.shared_caches {
            let src_rel = validate_relative_path(&link.source_rel)?;
            let dst_rel = validate_relative_path(&link.target_rel)?;

            reject_symlinks_in_relative_path(&canon_repo_root, &src_rel)?;
            let src = canon_repo_root.join(&src_rel);
            match fs::symlink_metadata(&src) {
                Ok(meta) => {
                    if meta.file_type().is_symlink() {
                        return Err(format!(
                            "Symlink not allowed in shared_cache source: {}",
                            link.source_rel
                        ));
                    }
                },
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    report.warnings.push(format!(
                        "shared_cache source missing, skipped: {}",
                        link.source_rel
                    ));
                    continue;
                },
                Err(e) => {
                    return Err(format!(
                        "Failed inspecting shared_cache source {}: {e}",
                        link.source_rel
                    ));
                },
            }

            let canon_src = fs::canonicalize(&src).map_err(|e| {
                format!(
                    "Failed canonicalizing shared_cache source {}: {e}",
                    link.source_rel
                )
            })?;
            if !canon_src.starts_with(&canon_repo_root) {
                return Err(format!(
                    "shared_cache source '{}' escapes repo root {}",
                    link.source_rel,
                    canon_repo_root.display()
                ));
            }

            reject_symlinks_in_relative_path(&canon_worktree_root, &dst_rel)?;
            let dst_check = canon_worktree_root.join(&dst_rel);
            if fs::symlink_metadata(&dst_check).is_ok() {
                continue;
            }

            let canon_dst_parent = ensure_safe_parent_dir(&canon_worktree_root, &dst_rel)?;
            let target_name = dst_rel
                .file_name()
                .ok_or_else(|| format!("Invalid shared_cache target path: {}", link.target_rel))?;
            let final_dst = canon_dst_parent.join(target_name);
            if fs::symlink_metadata(&final_dst).is_ok() {
                continue;
            }

            create_dir_or_file_symlink(&canon_src, &final_dst).map_err(|e| {
                format!(
                    "Failed linking shared cache {} -> {}: {e}",
                    link.source_rel, link.target_rel
                )
            })?;
            report.linked_caches.push(link.target_rel.clone());
        }

        run_command_list(
            &self.bootstrap,
            &canon_worktree_root,
            approved_commands,
            &mut report,
        )?;
        Ok(report)
    }

    pub fn run_teardown(&self, worktree_root: &Path) -> Result<HookExecutionReport, String> {
        self.run_teardown_with_approved(worktree_root, &[])
    }

    pub fn run_teardown_with_approved(
        &self,
        worktree_root: &Path,
        approved_commands: &[HookCommand],
    ) -> Result<HookExecutionReport, String> {
        self.validate_with_approved(approved_commands)?;
        let canon_worktree_root = fs::canonicalize(worktree_root).map_err(|e| {
            format!(
                "Failed canonicalizing worktree root {}: {e}",
                worktree_root.display()
            )
        })?;
        let mut report = HookExecutionReport::default();
        run_command_list(
            &self.teardown,
            &canon_worktree_root,
            approved_commands,
            &mut report,
        )?;
        Ok(report)
    }
}

fn build_sanitized_command(cmd: &HookCommand, cwd: &Path) -> Command {
    let mut command = Command::new(&cmd.program);
    command.args(&cmd.args).current_dir(cwd).env_clear();
    for key in SAFE_HOOK_ENV_VARS {
        if let Some(val) = std::env::var_os(key) {
            command.env(key, val);
        }
    }
    command
}

fn run_command_list(
    commands: &[HookCommand],
    cwd: &Path,
    approved_commands: &[HookCommand],
    report: &mut HookExecutionReport,
) -> Result<(), String> {
    for cmd in commands {
        validate_hook_command_with_approved(cmd, approved_commands)?;
        let status = build_sanitized_command(cmd, cwd)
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

    struct TestDir {
        path: PathBuf,
    }

    impl TestDir {
        fn new(prefix: &str) -> Self {
            let path = std::env::temp_dir().join(format!("{prefix}_{}", uuid::Uuid::new_v4()));
            fs::create_dir_all(&path).unwrap();
            Self { path }
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    #[test]
    fn rejects_shell_interpreters_and_wrappers() {
        for prog in [
            "sh",
            "bash",
            "zsh",
            "dash",
            "fish",
            "cmd",
            "cmd.exe",
            "powershell",
            "pwsh",
            "env",
            "python",
            "python3",
            "node",
            "perl",
            "ruby",
            "touch",
        ] {
            let bad = HookCommand {
                program: prog.to_string(),
                args: vec!["--version".to_string()],
                allow_failure: false,
            };
            assert!(
                validate_hook_command(&bad).is_err(),
                "expected '{prog}' to be rejected"
            );
        }
    }

    #[test]
    fn allows_safe_allowlisted_commands_and_rejects_dangerous_flags() {
        let ok_git = HookCommand {
            program: "git".to_string(),
            args: vec!["status".to_string(), "--short".to_string()],
            allow_failure: false,
        };
        assert!(validate_hook_command(&ok_git).is_ok());

        let ok_cargo = HookCommand {
            program: "cargo".to_string(),
            args: vec!["check".to_string()],
            allow_failure: false,
        };
        assert!(validate_hook_command(&ok_cargo).is_ok());

        for (prog, args) in [
            ("git", vec!["-c", "core.sshCommand=evil", "status"]),
            ("git", vec!["-ccore.sshCommand=evil", "status"]),
            ("git", vec!["-C", "/tmp", "status"]),
            ("git", vec!["--exec-path=/tmp", "status"]),
            ("git", vec!["config", "core.hooksPath", "/tmp"]),
            ("cargo", vec!["--config", "build.rustc-wrapper=\"evil\""]),
            ("npm", vec!["--script-shell=/bin/sh", "install"]),
            ("pnpm", vec!["dlx", "malicious-pkg"]),
            ("go", vec!["test", "-toolexec=/bin/sh"]),
        ] {
            let bad = HookCommand {
                program: prog.to_string(),
                args: args.into_iter().map(String::from).collect(),
                allow_failure: false,
            };
            assert!(
                validate_hook_command(&bad).is_err(),
                "expected {prog} {:?} to be rejected",
                bad.args
            );
        }
    }

    #[test]
    fn allows_exact_user_approved_command_only() {
        let approved = vec![HookCommand {
            program: "my-setup".to_string(),
            args: vec!["--init".to_string()],
            allow_failure: false,
        }];
        let matching = HookCommand {
            program: "my-setup".to_string(),
            args: vec!["--init".to_string()],
            allow_failure: true,
        };
        let different_args = HookCommand {
            program: "my-setup".to_string(),
            args: vec!["--evil".to_string()],
            allow_failure: false,
        };
        assert!(validate_hook_command_with_approved(&matching, &approved).is_ok());
        assert!(validate_hook_command_with_approved(&different_args, &approved).is_err());
    }

    #[test]
    fn rejects_path_traversal_and_dot() {
        assert!(validate_relative_path("../.env").is_err());
        assert!(validate_relative_path("/etc/passwd").is_err());
        assert!(validate_relative_path(".").is_err());
        assert!(validate_relative_path("./").is_err());
        assert!(validate_relative_path(".env.local").is_ok());
    }

    #[test]
    fn trust_store_gates_untrusted_and_modified_configs() {
        let dir = TestDir::new("gestalt_trust_test");
        let repo = dir.path.join("repo");
        let store_path = dir.path.join("trusted_hooks.json");
        fs::create_dir_all(repo.join(".gestalt")).unwrap();

        let toml_v1 = r#"
env_copy = [".env"]
[[bootstrap]]
program = "git"
args = ["status", "--short"]
"#;
        fs::write(repo.join(".gestalt/worktree.toml"), toml_v1).unwrap();

        // Untrusted by default -> Untrusted outcome (warn + skip)
        let policy = HookTrustPolicy {
            trust_store_path: Some(store_path.clone()),
            allow_untrusted: false,
            strict_mode: false,
        };
        let outcome = WorktreeHooksConfig::load_trusted_from_repo(&repo, &policy).unwrap();
        assert!(matches!(outcome, HookLoadOutcome::Untrusted { .. }));

        // Strict mode -> fails closed
        let strict_policy = HookTrustPolicy {
            strict_mode: true,
            ..policy.clone()
        };
        assert!(WorktreeHooksConfig::load_trusted_from_repo(&repo, &strict_policy).is_err());

        // Approve exact repo + SHA-256 -> Trusted
        let mut store = TrustedHooksStore::default();
        store
            .trust_repo(&repo, compute_config_sha256(toml_v1.as_bytes()), vec![])
            .unwrap();
        store.save_to_path(&store_path).unwrap();

        let trusted = WorktreeHooksConfig::load_trusted_from_repo(&repo, &policy).unwrap();
        assert!(matches!(trusted, HookLoadOutcome::Trusted { .. }));

        // Modify config -> SHA-256 mismatch -> Untrusted again
        let toml_v2 = format!("{toml_v1}\n# modified\n");
        fs::write(repo.join(".gestalt/worktree.toml"), toml_v2).unwrap();
        let after_mod = WorktreeHooksConfig::load_trusted_from_repo(&repo, &policy).unwrap();
        assert!(matches!(after_mod, HookLoadOutcome::Untrusted { .. }));
    }

    #[test]
    fn sanitized_command_drops_untrusted_env_vars() {
        let dir = TestDir::new("gestalt_env_sanitize");
        let cmd = HookCommand {
            program: "git".to_string(),
            args: vec!["--version".to_string()],
            allow_failure: false,
        };
        let built = build_sanitized_command(&cmd, &dir.path);
        let envs: Vec<_> = built
            .get_envs()
            .filter_map(|(k, v)| v.map(|_| k.to_string_lossy().into_owned()))
            .collect();
        for forbidden in [
            "LD_PRELOAD",
            "GIT_SSH_COMMAND",
            "GIT_CONFIG_PARAMETERS",
            "RUSTC_WRAPPER",
            "NODE_OPTIONS",
        ] {
            assert!(
                !envs.iter().any(|k| k == forbidden),
                "forbidden env var {forbidden} must not be forwarded"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn env_copy_and_shared_caches_reject_symlinks_and_allow_in_repo_files() {
        use std::os::unix::fs::symlink;

        let dir = TestDir::new("gestalt_symlink_test");
        let repo = dir.path.join("repo");
        let wt = dir.path.join("wt");
        let outside = dir.path.join("outside_secret.txt");
        let outside_dir = dir.path.join("outside_dir");
        fs::create_dir_all(&repo).unwrap();
        fs::create_dir_all(&wt).unwrap();
        fs::create_dir_all(&outside_dir).unwrap();
        fs::write(&outside, "top-secret").unwrap();
        fs::write(repo.join(".env"), "SAFE=1").unwrap();
        fs::create_dir_all(repo.join(".pnpm-store")).unwrap();
        fs::write(repo.join(".pnpm-store/index.json"), "{}").unwrap();

        // 1. Regular in-repo file & cache succeed
        let ok_cfg = WorktreeHooksConfig {
            env_copy: vec![".env".to_string()],
            shared_caches: vec![SharedCacheLink {
                source_rel: ".pnpm-store".to_string(),
                target_rel: ".pnpm-store".to_string(),
            }],
            bootstrap: vec![],
            teardown: vec![],
        };
        let report = ok_cfg.run_bootstrap(&repo, &wt).unwrap();
        assert_eq!(report.copied_files, vec![".env"]);
        assert_eq!(report.linked_caches, vec![".pnpm-store"]);
        assert_eq!(fs::read_to_string(wt.join(".env")).unwrap(), "SAFE=1");

        // 2. Symlink source in repo pointing outside repo is rejected in env_copy
        symlink(&outside, repo.join("inert_env_link")).unwrap();
        let bad_env_cfg = WorktreeHooksConfig {
            env_copy: vec!["inert_env_link".to_string()],
            ..Default::default()
        };
        let err = bad_env_cfg.run_bootstrap(&repo, &wt).unwrap_err();
        assert!(err.contains("Symlink not allowed"), "unexpected err: {err}");
        assert!(!wt.join("inert_env_link").exists());

        // 3. Symlink source in repo pointing outside repo is rejected in shared_caches
        symlink(&outside_dir, repo.join("bad_cache")).unwrap();
        let bad_cache_cfg = WorktreeHooksConfig {
            shared_caches: vec![SharedCacheLink {
                source_rel: "bad_cache".to_string(),
                target_rel: "bad_cache".to_string(),
            }],
            ..Default::default()
        };
        let err = bad_cache_cfg.run_bootstrap(&repo, &wt).unwrap_err();
        assert!(err.contains("Symlink not allowed"), "unexpected err: {err}");
        assert!(!wt.join("bad_cache").exists());

        // 4. Symlinked parent directory inside worktree_root is rejected
        symlink(&outside_dir, wt.join("escaped_parent")).unwrap();
        fs::create_dir_all(repo.join("escaped_parent")).unwrap();
        fs::write(repo.join("escaped_parent/secret.env"), "LEAK=1").unwrap();
        let bad_dst_parent_cfg = WorktreeHooksConfig {
            env_copy: vec!["escaped_parent/secret.env".to_string()],
            ..Default::default()
        };
        let err = bad_dst_parent_cfg.run_bootstrap(&repo, &wt).unwrap_err();
        assert!(err.contains("Symlink not allowed"), "unexpected err: {err}");
        assert!(!outside_dir.join("secret.env").exists());
    }
}
