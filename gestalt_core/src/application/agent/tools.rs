use crate::context::scanner;
use crate::domain::rag::embeddings::{DummyEmbeddingModel, EmbeddingModel};
use crate::ports::outbound::repo_manager::{RepoManager, VectorDb};
use serde_json::{json, Value};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use synapse_agentic::prelude::*;
use tokio::time;

pub async fn create_gestalt_tools(
    repo_manager: Arc<dyn RepoManager>,
    vector_db: Arc<dyn VectorDb>,
    llm_provider: Arc<dyn LLMProvider>,
) -> ToolRegistry {
    let registry = ToolRegistry::new();
    registry.register_tool(ScanWorkspaceTool).await;

    // Use dummy embedding model for now as we don't have the model files easily accessible in all environments
    // In a real scenario, we'd initialize BertEmbeddingModel here.
    let embedding_model = Arc::new(DummyEmbeddingModel::new(384));

    registry
        .register_tool(SearchCodeTool {
            vector_db,
            embedding_model,
        })
        .await;
    registry.register_tool(ExecuteShellTool).await;
    registry.register_tool(ReadFileTool).await;
    registry.register_tool(WriteFileTool).await;
    registry.register_tool(GitStatusTool).await;
    registry.register_tool(GitLogTool).await;
    registry.register_tool(GitBranchTool).await;
    registry.register_tool(GitAddTool).await;
    registry.register_tool(GitCommitTool).await;
    registry.register_tool(GitPushTool).await;

    registry
        .register_tool(CloneRepoTool {
            repo_manager: repo_manager.clone(),
        })
        .await;
    registry
        .register_tool(ListReposTool {
            repo_manager: repo_manager.clone(),
        })
        .await;
    registry.register_tool(AskAiTool { llm_provider }).await;

    registry
}

pub struct ScanWorkspaceTool;

#[async_trait]
impl Tool for ScanWorkspaceTool {
    fn name(&self) -> &str {
        "scan_workspace"
    }
    fn description(&self) -> &str {
        "Generates a directory tree of the current project workspace."
    }
    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "depth": { "type": "integer", "default": 2 }
            }
        })
    }

    async fn call(&self, _ctx: &dyn ToolContext, args: Value) -> anyhow::Result<Value> {
        let depth = args.get("depth").and_then(|v| v.as_u64()).unwrap_or(2) as usize;
        let root = Path::new(".");
        let tree = scanner::generate_directory_tree(root, depth);
        Ok(json!({ "tree": tree }))
    }
}

pub struct SearchCodeTool {
    vector_db: Arc<dyn VectorDb>,
    embedding_model: Arc<dyn EmbeddingModel>,
}

impl SearchCodeTool {
    pub fn new(vector_db: Arc<dyn VectorDb>, embedding_model: Arc<dyn EmbeddingModel>) -> Self {
        Self {
            vector_db,
            embedding_model,
        }
    }
}

#[async_trait]
impl Tool for SearchCodeTool {
    fn name(&self) -> &str {
        "search_code"
    }
    fn description(&self) -> &str {
        "Search for similar code fragments in the vector database."
    }
    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "query": { "type": "string" },
                "limit": { "type": "integer", "default": 5 }
            },
            "required": ["query"]
        })
    }

    async fn call(&self, _ctx: &dyn ToolContext, args: Value) -> anyhow::Result<Value> {
        let query = args
            .get("query")
            .and_then(|v| v.as_str())
            .ok_or_else(|| anyhow::anyhow!("Missing 'query' parameter"))?;
        let limit = args.get("limit").and_then(|v| v.as_u64()).unwrap_or(5) as usize;

        let query_embedding = self.embedding_model.embed(query).await?;

        // Search in "chunks" collection which is used by IndexService
        let similar = self
            .vector_db
            .search_similar("chunks", query_embedding, limit)
            .await?;

        Ok(json!({ "results": similar }))
    }
}

/// Programs `execute_shell` may run, as bare argv[0] names only (no `/`).
///
/// `date` is the single addition to the mandated list: the planner in
/// `proactive.rs` instructs the model to obtain the current time via
/// `execute_shell` (the `date` command), so dropping it would break that
/// existing in-repo contract. Setting the clock (`date -s`/`--set`) is
/// rejected in `validate_program_args`.
const ALLOWED_PROGRAMS: &[&str] = &[
    "cargo", "git", "ls", "cat", "rg", "grep", "head", "tail", "wc", "echo", "pwd", "mkdir", "cp",
    "mv", "touch", "diff", "sort", "uniq", "date",
];

/// Environment variables never inherited by the executed child. Each one
/// names a helper program (ssh command, pager, external diff, editor, ...)
/// that an allowed tool would spawn, i.e. an execution channel bypassing
/// the argv allowlist; `GIT_DIR`/`GIT_WORK_TREE`/index vars can also
/// redirect git to a repository outside the workspace.
pub const STRIPPED_ENV_VARS: &[&str] = &[
    "GIT_SSH_COMMAND",
    "GIT_SSH",
    "GIT_EXTERNAL_DIFF",
    "GIT_PAGER",
    "PAGER",
    "GIT_ASKPASS",
    "SSH_ASKPASS",
    "GIT_EDITOR",
    "EDITOR",
    "VISUAL",
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_INDEX_FILE",
    "GIT_COMMON_DIR",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_CONFIG",
    "GIT_CONFIG_PARAMETERS",
    "GIT_CONFIG_COUNT",
    "GIT_CONFIG_GLOBAL",
    "GIT_CONFIG_SYSTEM",
    "GIT_CONFIG_NOSYSTEM",
    "GIT_TEMPLATE_DIR",
    "GIT_EXEC_PATH",
    "GIT_PROXY_COMMAND",
    "GIT_DIFF_OPTS",
    "RIPGREP_CONFIG_PATH",
];

/// Defensive `-c` overrides prepended when spawning `git` so pre-existing
/// repository configuration (e.g. `core.fsmonitor`, `core.hooksPath`,
/// `core.pager`) cannot execute external helpers during allowlisted calls.
pub const GIT_SAFE_CONFIG_ARGS: &[&str] = &[
    "-c",
    "core.fsmonitor=false",
    "-c",
    "core.hooksPath=/dev/null",
    "-c",
    "core.pager=cat",
];

/// Strips helper-program and git-config override environment variables
/// (including dynamic `GIT_CONFIG_*` entries such as `GIT_CONFIG_KEY_0`)
/// from a child process command.
pub fn harden_command_env(cmd: &mut tokio::process::Command) {
    for var in STRIPPED_ENV_VARS {
        cmd.env_remove(var);
    }
    for (key, _) in std::env::vars() {
        if key.starts_with("GIT_CONFIG_") {
            cmd.env_remove(&key);
        }
    }
}

/// Prepends [`GIT_SAFE_CONFIG_ARGS`] to a `git` command invocation unless the
/// caller is only querying `git --version`.
pub fn apply_git_hardening_args(cmd: &mut tokio::process::Command, args: &[String]) {
    if args.len() == 1 && args[0] == "--version" {
        return;
    }
    cmd.args(GIT_SAFE_CONFIG_ARGS);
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
            !rest.is_empty() && rest.starts_with(['/', '\\'])
                || rest
                    .chars()
                    .next()
                    .is_some_and(|c| c.is_alphanumeric() || c == '_')
        })
}

/// Resolve `path` (against `base` when relative) the way the filesystem
/// would: lexically normalize `..`/`.`, then canonicalize the longest
/// existing prefix — resolving every symlink in it — and append the
/// remaining (not yet existing) suffix. A broken symlink as the deepest
/// existing component is followed manually so `link -> /outside/missing`
/// still resolves outside instead of looking lexically inside.
fn resolve_path(path: &Path, base: &Path, depth: usize) -> PathBuf {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        base.join(path)
    };
    let normalized = normalize_path(&absolute);

    let mut existing = normalized.clone();
    let mut suffix: Vec<std::ffi::OsString> = Vec::new();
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
            if is_symlink && depth < 40 {
                match std::fs::read_link(&existing) {
                    Ok(target) => {
                        let parent = existing
                            .parent()
                            .map(Path::to_path_buf)
                            .unwrap_or_else(|| PathBuf::from("/"));
                        resolve_path(&target, &parent, depth + 1)
                    },
                    Err(_) => normalize_path(&existing),
                }
            } else {
                normalize_path(&existing)
            }
        },
    };
    for name in suffix.iter().rev() {
        resolved.push(name);
    }
    normalize_path(&resolved)
}

fn canonical_workspace(workspace: &Path) -> PathBuf {
    if workspace.is_absolute() {
        resolve_path(workspace, Path::new("/"), 0)
    } else {
        let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/"));
        resolve_path(workspace, &cwd, 0)
    }
}

fn validate_path_candidate_in_dir(
    candidate: &str,
    base_dir: &Path,
    workspace: &Path,
) -> anyhow::Result<()> {
    if candidate.is_empty() {
        return Ok(());
    }
    if is_tilde_path(candidate) {
        anyhow::bail!(
            "path '{}' escapes the workspace: '~' home references are not allowed",
            candidate
        );
    }
    let resolved = resolve_path(Path::new(candidate), base_dir, 0);
    if !resolved.starts_with(workspace) {
        anyhow::bail!(
            "path '{}' is outside the workspace '{}' (resolves to '{}')",
            candidate,
            workspace.display(),
            resolved.display()
        );
    }
    Ok(())
}

fn validate_path_candidate(candidate: &str, workspace: &Path) -> anyhow::Result<()> {
    validate_path_candidate_in_dir(candidate, workspace, workspace)
}

pub fn validate_argument_path_in_dir(
    arg: &str,
    base_dir: &Path,
    workspace: &Path,
) -> anyhow::Result<()> {
    let workspace = canonical_workspace(workspace);
    let base_dir = canonical_workspace(base_dir);
    // Every argument is checked as a potential path: plain words resolve
    // inside the workspace harmlessly, while absolute paths, `..` escapes
    // and symlinks (including through symlinked parents) pointing outside
    // are rejected.
    validate_path_candidate_in_dir(arg, &base_dir, &workspace)?;
    // `--flag=<path>` form: check the value part as a path too.
    if let Some((_, value)) = arg.split_once('=') {
        validate_path_candidate_in_dir(value, &base_dir, &workspace)?;
    }
    // Attached short-flag form `-f<path>` / `-C<path>` / `-I<path>`:
    // validate the attached value when it looks like a path.
    if !arg.starts_with("--") {
        if let Some(short) = arg.strip_prefix('-') {
            let mut char_indices = short.char_indices();
            let _ = char_indices.next();
            if let Some((rest_start, _)) = char_indices.next() {
                let rest = &short[rest_start..];
                if rest.starts_with('/')
                    || rest.starts_with("../")
                    || rest == ".."
                    || is_tilde_path(rest)
                {
                    validate_path_candidate_in_dir(rest, &base_dir, &workspace)?;
                }
            }
        }
    }
    Ok(())
}

pub fn validate_argument_path(arg: &str, workspace: &Path) -> anyhow::Result<()> {
    validate_argument_path_in_dir(arg, workspace, workspace)
}

/// Arguments before a `--` separator: tokens after it are operands
/// (usually pathspecs), never options, so flag-based rejections stop there.
fn tokens_before_separator(args: &[String]) -> &[String] {
    match args.iter().position(|a| a == "--") {
        Some(i) => &args[..i],
        None => args,
    }
}

#[derive(Clone, Copy)]
struct GitSubcommandSpec {
    /// Exact boolean flags (e.g. `--short`, `--oneline`).
    bool_flags: &'static [&'static str],
    /// Long flags that require a value (`--flag value` or `--flag=value`).
    value_flags: &'static [&'static str],
    /// Long flags that work bare (`--flag`) or with `=value` (`--flag=value`).
    optional_value_flags: &'static [&'static str],
    /// Allowed single-character boolean flags (also allowed in clusters like `-sb`).
    short_bool_chars: &'static [char],
    /// Allowed single-character value-taking flags (`-n 5` or `-n5`).
    short_value_chars: &'static [char],
    /// Whether numeric count shorthands like `-5` or `-20` are permitted.
    allow_numeric_count: bool,
    /// Whether positional arguments (and `-- <operands>`) are permitted.
    allow_positional: bool,
    /// For `branch`/`tag`, positional arguments are only allowed when `-l`/`--list` is set.
    positional_requires_list_flag: bool,
}

fn git_subcommand_spec(subcommand: &str) -> Option<GitSubcommandSpec> {
    match subcommand {
        "status" => Some(GitSubcommandSpec {
            bool_flags: &[
                "--short",
                "--branch",
                "--show-stash",
                "--long",
                "--verbose",
                "--ignored",
                "--no-renames",
                "--find-renames",
                "--ahead-behind",
                "--no-ahead-behind",
                "--renames",
                "--no-lock-index",
                "-z",
            ],
            value_flags: &["--ignore-submodules", "--column"],
            optional_value_flags: &["--porcelain", "--untracked-files", "--ignored", "--column"],
            short_bool_chars: &['s', 'b', 'v', 'z'],
            short_value_chars: &['u'],
            allow_numeric_count: false,
            allow_positional: true,
            positional_requires_list_flag: false,
        }),
        "diff" => Some(GitSubcommandSpec {
            bool_flags: &[
                "--cached",
                "--staged",
                "--stat",
                "--numstat",
                "--shortstat",
                "--summary",
                "--name-only",
                "--name-status",
                "--patch",
                "--no-patch",
                "--raw",
                "--compact-summary",
                "--check",
                "--quiet",
                "--exit-code",
                "--no-ext-diff",
                "--no-textconv",
                "--no-color",
                "--color-words",
                "--ignore-space-at-eol",
                "--ignore-space-change",
                "--ignore-all-space",
                "--ignore-blank-lines",
                "--ignore-cr-at-eol",
                "--patience",
                "--minimal",
                "--histogram",
                "--function-context",
                "--no-prefix",
                "--full-index",
                "--binary",
                "--no-renames",
                "--find-renames",
                "--find-copies",
                "--break-rewrites",
                "--irreversible-delete",
                "--reverse",
                "--merge-base",
                "--ours",
                "--theirs",
                "--base",
                "-z",
            ],
            value_flags: &[
                "--diff-filter",
                "--diff-algorithm",
                "--unified",
                "--inter-hunk-context",
                "--src-prefix",
                "--dst-prefix",
                "--submodule",
                "--relative",
                "--ignore-submodules",
                "--word-diff",
                "--word-diff-regex",
                "--color",
                "--color-moved",
                "--abbrev",
                "-S",
                "-G",
            ],
            optional_value_flags: &[
                "--stat",
                "--color",
                "--color-words",
                "--color-moved",
                "--word-diff",
                "--abbrev",
                "--unified",
                "--find-renames",
                "--find-copies",
                "--relative",
                "--ignore-submodules",
                "--submodule",
            ],
            short_bool_chars: &['p', 's', 'b', 'w', 'W', 'q', 'R', 'z', 'M', 'C', 'B'],
            short_value_chars: &['U', 'S', 'G', 'l', 'O'],
            allow_numeric_count: false,
            allow_positional: true,
            positional_requires_list_flag: false,
        }),
        "log" => Some(GitSubcommandSpec {
            bool_flags: &[
                "--oneline",
                "--stat",
                "--numstat",
                "--shortstat",
                "--summary",
                "--name-only",
                "--name-status",
                "--patch",
                "--no-patch",
                "--raw",
                "--graph",
                "--decorate",
                "--no-decorate",
                "--all",
                "--branches",
                "--tags",
                "--remotes",
                "--first-parent",
                "--merges",
                "--no-merges",
                "--reverse",
                "--follow",
                "--full-diff",
                "--full-history",
                "--simplify-by-decoration",
                "--ancestry-path",
                "--left-right",
                "--left-only",
                "--right-only",
                "--cherry-pick",
                "--cherry-mark",
                "--cherry",
                "--no-ext-diff",
                "--no-textconv",
                "--no-color",
                "--abbrev-commit",
                "--no-abbrev-commit",
                "--parents",
                "--children",
                "--source",
                "--notes",
                "--no-notes",
                "--regexp-ignore-case",
                "--fixed-strings",
                "--extended-regexp",
                "--all-match",
                "--invert-grep",
                "--walk-reflogs",
                "--no-walk",
                "-z",
            ],
            value_flags: &[
                "--max-count",
                "--skip",
                "--since",
                "--after",
                "--until",
                "--before",
                "--author",
                "--committer",
                "--grep",
                "--format",
                "--pretty",
                "--date",
                "--decorate",
                "--color",
                "--abbrev",
                "--diff-filter",
                "--unified",
                "--branches",
                "--tags",
                "--remotes",
                "-S",
                "-G",
                "-L",
            ],
            optional_value_flags: &[
                "--stat",
                "--decorate",
                "--pretty",
                "--format",
                "--color",
                "--abbrev",
                "--unified",
                "--branches",
                "--tags",
                "--remotes",
            ],
            short_bool_chars: &['p', 's', 'g', 'i', 'F', 'E', 'm', 'c', 'z'],
            short_value_chars: &['n', 'U', 'S', 'G', 'L'],
            allow_numeric_count: true,
            allow_positional: true,
            positional_requires_list_flag: false,
        }),
        "show" => Some(GitSubcommandSpec {
            bool_flags: &[
                "--oneline",
                "--stat",
                "--numstat",
                "--shortstat",
                "--summary",
                "--name-only",
                "--name-status",
                "--patch",
                "--no-patch",
                "--raw",
                "--quiet",
                "--no-ext-diff",
                "--no-textconv",
                "--no-color",
                "--abbrev-commit",
                "--no-abbrev-commit",
                "--ignore-space-at-eol",
                "--ignore-space-change",
                "--ignore-all-space",
                "--ignore-blank-lines",
                "--first-parent",
                "-z",
            ],
            value_flags: &[
                "--format",
                "--pretty",
                "--date",
                "--color",
                "--abbrev",
                "--unified",
                "--diff-filter",
            ],
            optional_value_flags: &[
                "--stat",
                "--pretty",
                "--format",
                "--color",
                "--abbrev",
                "--unified",
            ],
            short_bool_chars: &['p', 's', 'q', 'b', 'w', 'm', 'c', 'z'],
            short_value_chars: &['U'],
            allow_numeric_count: true,
            allow_positional: true,
            positional_requires_list_flag: false,
        }),
        "branch" => Some(GitSubcommandSpec {
            bool_flags: &[
                "--list",
                "--all",
                "--remotes",
                "--verbose",
                "--show-current",
                "--merged",
                "--no-merged",
                "--no-color",
                "--no-abbrev",
                "--no-column",
                "--quiet",
                "--ignore-case",
            ],
            value_flags: &[
                "--contains",
                "--no-contains",
                "--points-at",
                "--sort",
                "--format",
                "--color",
                "--abbrev",
                "--column",
            ],
            optional_value_flags: &["--color", "--abbrev", "--column", "--merged", "--no-merged"],
            short_bool_chars: &['l', 'a', 'r', 'v', 'q', 'i'],
            short_value_chars: &[],
            allow_numeric_count: false,
            allow_positional: true,
            positional_requires_list_flag: true,
        }),
        "rev-parse" => Some(GitSubcommandSpec {
            bool_flags: &[
                "--abbrev-ref",
                "--verify",
                "--short",
                "--show-toplevel",
                "--show-prefix",
                "--show-cdup",
                "--show-superproject-working-tree",
                "--git-dir",
                "--git-common-dir",
                "--absolute-git-dir",
                "--is-inside-work-tree",
                "--is-inside-git-dir",
                "--is-bare-repository",
                "--is-shallow-repository",
                "--symbolic",
                "--symbolic-full-name",
                "--all",
                "--branches",
                "--tags",
                "--remotes",
                "--quiet",
                "--revs-only",
                "--no-revs",
                "--flags",
                "--no-flags",
                "--sq",
            ],
            value_flags: &[
                "--abbrev-ref",
                "--short",
                "--branches",
                "--tags",
                "--remotes",
            ],
            optional_value_flags: &[
                "--abbrev-ref",
                "--short",
                "--branches",
                "--tags",
                "--remotes",
            ],
            short_bool_chars: &['q'],
            short_value_chars: &[],
            allow_numeric_count: false,
            allow_positional: true,
            positional_requires_list_flag: false,
        }),
        "rev-list" => Some(GitSubcommandSpec {
            bool_flags: &[
                "--count",
                "--oneline",
                "--first-parent",
                "--ancestry-path",
                "--merges",
                "--no-merges",
                "--reverse",
                "--all",
                "--branches",
                "--tags",
                "--remotes",
                "--left-right",
                "--left-only",
                "--right-only",
                "--cherry-pick",
                "--cherry-mark",
                "--cherry",
                "--parents",
                "--children",
                "--abbrev-commit",
                "--objects",
                "--quiet",
            ],
            value_flags: &[
                "--max-count",
                "--skip",
                "--since",
                "--after",
                "--until",
                "--before",
                "--author",
                "--committer",
                "--grep",
                "--format",
                "--pretty",
                "--abbrev",
            ],
            optional_value_flags: &["--pretty", "--format", "--abbrev"],
            short_bool_chars: &['q'],
            short_value_chars: &['n'],
            allow_numeric_count: true,
            allow_positional: true,
            positional_requires_list_flag: false,
        }),
        "tag" => Some(GitSubcommandSpec {
            bool_flags: &[
                "--list",
                "--no-color",
                "--ignore-case",
                "--merged",
                "--no-merged",
            ],
            value_flags: &[
                "--sort",
                "--contains",
                "--no-contains",
                "--points-at",
                "--format",
                "--color",
            ],
            optional_value_flags: &["--color", "--merged", "--no-merged"],
            short_bool_chars: &['l', 'i'],
            short_value_chars: &['n'],
            allow_numeric_count: false,
            allow_positional: true,
            positional_requires_list_flag: true,
        }),
        "ls-files" => Some(GitSubcommandSpec {
            bool_flags: &[
                "--cached",
                "--deleted",
                "--modified",
                "--others",
                "--ignored",
                "--stage",
                "--unmerged",
                "--killed",
                "--exclude-standard",
                "--full-name",
                "--error-unmatch",
                "--directory",
                "--no-empty-directory",
                "--eol",
                "-z",
            ],
            value_flags: &["--exclude", "--format"],
            optional_value_flags: &[],
            short_bool_chars: &['c', 'd', 'm', 'o', 'i', 's', 'u', 'k', 'z', 't', 'v'],
            short_value_chars: &['x'],
            allow_numeric_count: false,
            allow_positional: true,
            positional_requires_list_flag: false,
        }),
        "ls-tree" => Some(GitSubcommandSpec {
            bool_flags: &[
                "--long",
                "--name-only",
                "--name-status",
                "--full-name",
                "--full-tree",
                "--object-only",
                "-z",
            ],
            value_flags: &["--abbrev", "--format"],
            optional_value_flags: &["--abbrev"],
            short_bool_chars: &['d', 'r', 't', 'l', 'z'],
            short_value_chars: &[],
            allow_numeric_count: false,
            allow_positional: true,
            positional_requires_list_flag: false,
        }),
        "blame" => Some(GitSubcommandSpec {
            bool_flags: &[
                "--show-number",
                "--show-email",
                "--show-name",
                "--porcelain",
                "--line-porcelain",
                "--incremental",
                "--color-lines",
                "--color-by-age",
                "--first-parent",
                "--reverse",
                "--root",
                "--show-stats",
            ],
            value_flags: &["--date", "--since", "--abbrev", "-L"],
            optional_value_flags: &["--abbrev"],
            short_bool_chars: &['n', 'e', 's', 'w', 'M', 'C', 'l', 't', 'f', 'b'],
            short_value_chars: &['L'],
            allow_numeric_count: false,
            allow_positional: true,
            positional_requires_list_flag: false,
        }),
        "shortlog" => Some(GitSubcommandSpec {
            bool_flags: &[
                "--numbered",
                "--summary",
                "--email",
                "--committer",
                "--all",
                "--branches",
                "--tags",
                "--no-merges",
                "--merges",
            ],
            value_flags: &[
                "--since", "--after", "--until", "--before", "--format", "--group",
            ],
            optional_value_flags: &["--format"],
            short_bool_chars: &['n', 's', 'e', 'c'],
            short_value_chars: &[],
            allow_numeric_count: true,
            allow_positional: true,
            positional_requires_list_flag: false,
        }),
        "describe" => Some(GitSubcommandSpec {
            bool_flags: &[
                "--tags",
                "--all",
                "--long",
                "--always",
                "--dirty",
                "--broken",
                "--exact-match",
                "--first-parent",
                "--contains",
                "--debug",
            ],
            value_flags: &["--abbrev", "--match", "--exclude", "--candidates"],
            optional_value_flags: &["--abbrev", "--dirty", "--broken"],
            short_bool_chars: &[],
            short_value_chars: &[],
            allow_numeric_count: false,
            allow_positional: true,
            positional_requires_list_flag: false,
        }),
        "merge-base" => Some(GitSubcommandSpec {
            bool_flags: &[
                "--all",
                "--octopus",
                "--is-ancestor",
                "--independent",
                "--fork-point",
            ],
            value_flags: &[],
            optional_value_flags: &[],
            short_bool_chars: &['a'],
            short_value_chars: &[],
            allow_numeric_count: false,
            allow_positional: true,
            positional_requires_list_flag: false,
        }),
        "cat-file" => Some(GitSubcommandSpec {
            bool_flags: &["--batch-check", "--allow-unknown-type"],
            value_flags: &[],
            optional_value_flags: &["--batch-check"],
            short_bool_chars: &['t', 's', 'e', 'p'],
            short_value_chars: &[],
            allow_numeric_count: false,
            allow_positional: true,
            positional_requires_list_flag: false,
        }),
        "show-ref" => Some(GitSubcommandSpec {
            bool_flags: &[
                "--heads",
                "--tags",
                "--dereference",
                "--hash",
                "--verify",
                "--quiet",
                "--exists",
                "--head",
            ],
            value_flags: &["--abbrev", "--exclude-existing"],
            optional_value_flags: &["--hash", "--abbrev", "--exclude-existing"],
            short_bool_chars: &['d', 's', 'q'],
            short_value_chars: &[],
            allow_numeric_count: false,
            allow_positional: true,
            positional_requires_list_flag: false,
        }),
        "grep" => Some(GitSubcommandSpec {
            bool_flags: &[
                "--line-number",
                "--column",
                "--ignore-case",
                "--invert-match",
                "--word-regexp",
                "--fixed-strings",
                "--extended-regexp",
                "--basic-regexp",
                "--count",
                "--files-with-matches",
                "--name-only",
                "--files-without-match",
                "--quiet",
                "--and",
                "--or",
                "--not",
                "--all-match",
                "--heading",
                "--break",
                "--show-function",
                "--function-context",
                "--cached",
                "--untracked",
                "--no-color",
                "--full-name",
                "-z",
            ],
            value_flags: &[
                "--before-context",
                "--after-context",
                "--context",
                "--max-depth",
                "--max-count",
                "--color",
                "-e",
            ],
            optional_value_flags: &["--color"],
            short_bool_chars: &[
                'n', 'i', 'v', 'w', 'F', 'E', 'G', 'c', 'l', 'L', 'h', 'H', 'q', 'I', 'p', 'W', 'z',
            ],
            short_value_chars: &['A', 'B', 'C', 'e', 'm'],
            allow_numeric_count: false,
            allow_positional: true,
            positional_requires_list_flag: false,
        }),
        "version" => Some(GitSubcommandSpec {
            bool_flags: &["--build-options"],
            value_flags: &[],
            optional_value_flags: &[],
            short_bool_chars: &[],
            short_value_chars: &[],
            allow_numeric_count: false,
            allow_positional: false,
            positional_requires_list_flag: false,
        }),
        _ => None,
    }
}

/// Validates `git` arguments using a strict allowlist of safe global flags,
/// safe read-only subcommands, and per-subcommand flags.
///
/// Inspects every token in `args` (both before and after `--`) without early
/// separator truncation.
pub fn validate_git_args(args: &[String], workspace: &Path) -> anyhow::Result<()> {
    // Reject `ext::` transport anywhere in args (both before and after `--`).
    for arg in args {
        if arg.to_ascii_lowercase().contains("ext::") {
            anyhow::bail!(
                "git '{}' is not allowed: the ext:: transport executes an external command",
                arg
            );
        }
    }

    // Phase 1: Parse global options (strict allowlist) up to the subcommand.
    let mut idx = 0;
    let mut subcommand: Option<&str> = None;
    let mut saw_version = false;

    while idx < args.len() {
        let tok = &args[idx];

        if tok == "--" {
            anyhow::bail!("git '--' is not allowed before an allowlisted subcommand");
        }

        // Tailored rejections for high-risk global flags before generic allowlist rejection.
        if tok == "-c" || (tok.starts_with("-c") && !tok.starts_with("--") && tok.len() > 2) {
            anyhow::bail!(
                "git '{}' is not allowed: -c injects configuration (e.g. core.sshCommand)",
                tok
            );
        }
        if tok == "--config-env" || tok.starts_with("--config-env=") {
            anyhow::bail!(
                "git '{}' is not allowed: --config-env injects configuration from the environment",
                tok
            );
        }
        if tok == "--config" || tok.starts_with("--config=") {
            anyhow::bail!(
                "git '{}' is not allowed: --config injects configuration",
                tok
            );
        }
        if tok == "--exec-path" || tok.starts_with("--exec-path=") {
            anyhow::bail!(
                "git '{}' is not allowed: --exec-path redirects git helper programs",
                tok
            );
        }
        if tok == "--upload-pack"
            || tok.starts_with("--upload-pack=")
            || tok == "--receive-pack"
            || tok.starts_with("--receive-pack=")
            || tok == "--template"
            || tok.starts_with("--template=")
        {
            anyhow::bail!(
                "git '{}' is not allowed: it selects an external helper program or template directory",
                tok
            );
        }

        // Allowed global options:
        if tok == "-C" {
            match args.get(idx + 1) {
                Some(dir) if dir != "--" => {
                    validate_path_candidate(dir, workspace).map_err(|e| {
                        anyhow::anyhow!("git -C '{}' resolves outside the workspace: {}", dir, e)
                    })?;
                },
                _ => anyhow::bail!("git -C requires a directory argument"),
            }
            idx += 2;
            continue;
        }
        if tok.starts_with("-C") && !tok.starts_with("--") && tok.len() > 2 {
            validate_path_candidate(&tok[2..], workspace).map_err(|e| {
                anyhow::anyhow!("git '{}' resolves outside the workspace: {}", tok, e)
            })?;
            idx += 1;
            continue;
        }
        if matches!(
            tok.as_str(),
            "--no-pager"
                | "-P"
                | "--no-optional-locks"
                | "--literal-pathspecs"
                | "--glob-pathspecs"
                | "--noglob-pathspecs"
                | "--icase-pathspecs"
        ) {
            idx += 1;
            continue;
        }
        if tok == "--version" {
            saw_version = true;
            idx += 1;
            continue;
        }

        if tok.starts_with('-') {
            anyhow::bail!("git global flag '{}' is not allowed", tok);
        }

        subcommand = Some(tok.as_str());
        idx += 1;
        break;
    }

    if saw_version {
        if subcommand.is_some() || idx < args.len() {
            anyhow::bail!("git '--version' cannot be combined with additional arguments");
        }
        return Ok(());
    }

    // Phase 2: Enforce strict subcommand allowlist.
    let sub =
        subcommand.ok_or_else(|| anyhow::anyhow!("git requires an allowlisted subcommand"))?;

    if sub.starts_with('!') {
        anyhow::bail!(
            "git subcommand '{}' is not allowed: '!'-aliases execute shell commands",
            sub
        );
    }
    if sub == "config" {
        anyhow::bail!(
            "git subcommand 'config' is not allowed: config mutations and helper overrides are blocked"
        );
    }

    let spec = git_subcommand_spec(sub).ok_or_else(|| {
        anyhow::anyhow!(
            "git subcommand '{}' is not allowed: only read-only inspection subcommands are permitted",
            sub
        )
    })?;

    // Phase 3: Enforce per-subcommand flag allowlist, inspecting tokens across `--`.
    let mut saw_list_flag = false;
    while idx < args.len() {
        let tok = &args[idx];

        if tok == "--" {
            if !spec.allow_positional {
                anyhow::bail!("git {} does not accept positional operands after '--'", sub);
            }
            if spec.positional_requires_list_flag && !saw_list_flag {
                anyhow::bail!(
                    "git {} does not allow positional operands without --list/-l",
                    sub
                );
            }
            // Tokens after `--` are operands (pathspecs), not flags; they were
            // already checked for `ext::` above and are checked for workspace
            // confinement by the caller.
            break;
        }

        if tok.starts_with('-') && tok != "-" {
            if tok == "--list" || tok == "-l" {
                saw_list_flag = true;
            }

            // Reject well-known command-execution flags explicitly if someone passes them.
            if tok == "--upload-pack"
                || tok.starts_with("--upload-pack=")
                || tok == "--receive-pack"
                || tok.starts_with("--receive-pack=")
                || tok == "--template"
                || tok.starts_with("--template=")
                || tok == "--config"
                || tok.starts_with("--config=")
                || tok == "--config-env"
                || tok.starts_with("--config-env=")
                || tok == "--exec-path"
                || tok.starts_with("--exec-path=")
            {
                anyhow::bail!(
                    "git '{}' is not allowed: it selects an external helper program or injects configuration",
                    tok
                );
            }

            // Long flags: `--flag` or `--flag=value`.
            if tok.starts_with("--") {
                if let Some((flag_name, _val)) = tok.split_once('=') {
                    if spec.value_flags.contains(&flag_name)
                        || spec.optional_value_flags.contains(&flag_name)
                    {
                        idx += 1;
                        continue;
                    }
                    anyhow::bail!("git {} flag '{}' is not allowed", sub, tok);
                }

                if spec.bool_flags.contains(&tok.as_str())
                    || spec.optional_value_flags.contains(&tok.as_str())
                {
                    idx += 1;
                    continue;
                }

                if spec.value_flags.contains(&tok.as_str()) {
                    match args.get(idx + 1) {
                        Some(val) if val != "--" => {
                            idx += 2;
                            continue;
                        },
                        _ => anyhow::bail!("git {} flag '{}' requires a value", sub, tok),
                    }
                }

                anyhow::bail!("git {} flag '{}' is not allowed", sub, tok);
            }

            // Short flags: `-<digits>` count shorthand (e.g. `-5`).
            let short = &tok[1..];
            if spec.allow_numeric_count
                && !short.is_empty()
                && short.chars().all(|c| c.is_ascii_digit())
            {
                idx += 1;
                continue;
            }

            // Exact single-char short flag or attached value (`-n 5` / `-n5`).
            let mut chars = short.chars();
            let Some(first) = chars.next() else {
                anyhow::bail!("git {} flag '{}' is not allowed", sub, tok);
            };
            let rest = chars.as_str();

            if rest.is_empty() {
                if spec.short_bool_chars.contains(&first) {
                    if first == 'l' {
                        saw_list_flag = true;
                    }
                    idx += 1;
                    continue;
                }
                if spec.short_value_chars.contains(&first) {
                    match args.get(idx + 1) {
                        Some(val) if val != "--" => {
                            idx += 2;
                            continue;
                        },
                        _ => anyhow::bail!("git {} flag '{}' requires a value", sub, tok),
                    }
                }
                anyhow::bail!("git {} flag '{}' is not allowed", sub, tok);
            }

            // Attached value for a short value flag (e.g. `-n5`, `-U3`, `-uall`).
            if spec.short_value_chars.contains(&first) {
                idx += 1;
                continue;
            }

            // Combined short boolean flags (e.g. `-sb`, `-av`, `-vv`).
            if short.chars().all(|c| spec.short_bool_chars.contains(&c)) {
                if short.contains('l') {
                    saw_list_flag = true;
                }
                idx += 1;
                continue;
            }

            anyhow::bail!("git {} flag '{}' is not allowed", sub, tok);
        }

        // Positional operand before `--`.
        if !spec.allow_positional {
            anyhow::bail!("git {} does not accept positional argument '{}'", sub, tok);
        }
        if spec.positional_requires_list_flag && !saw_list_flag {
            anyhow::bail!(
                "git {} with positional argument '{}' is not allowed without --list/-l",
                sub,
                tok
            );
        }
        idx += 1;
    }

    Ok(())
}

pub fn validate_cargo_args(args: &[String]) -> anyhow::Result<()> {
    let tokens = tokens_before_separator(args);
    for arg in tokens {
        if arg == "--config" || arg.starts_with("--config=") {
            anyhow::bail!(
                "cargo '{}' is not allowed: --config can redirect rustc, runners and registries",
                arg
            );
        }
        if arg.starts_with("-Z") {
            anyhow::bail!(
                "cargo '{}' is not allowed: -Z enables unstable options",
                arg
            );
        }
        // `-vZ...` cluster form: scan short-flag letters until a
        // value-taking flag (`-p`, `-j`) makes the rest a value, not flags.
        if arg.starts_with('-') && !arg.starts_with("--") && arg.len() > 2 {
            for flag in arg[1..].chars() {
                if flag == 'Z' {
                    anyhow::bail!(
                        "cargo '{}' is not allowed: -Z enables unstable options",
                        arg
                    );
                }
                if !matches!(flag, 'v' | 'q' | 'r') {
                    break;
                }
            }
        }
    }

    // The subcommand is the first non-flag token (skipping `+toolchain`
    // selectors and the value of `--color`); `cargo install` downloads and
    // builds arbitrary crates and is never allowed here.
    let mut idx = 0;
    while idx < tokens.len() {
        let tok = &tokens[idx];
        if tok == "--color" {
            idx += 2;
            continue;
        }
        if tok.starts_with('-') || tok.starts_with('+') {
            idx += 1;
            continue;
        }
        if tok == "install" {
            anyhow::bail!("cargo install is not allowed: it builds arbitrary external crates");
        }
        break;
    }
    Ok(())
}

pub fn validate_program_args(
    program: &str,
    args: &[String],
    workspace: &Path,
) -> anyhow::Result<()> {
    let tokens = tokens_before_separator(args);
    match program {
        "git" => validate_git_args(args, workspace),
        "cargo" => validate_cargo_args(args),
        "rg" => {
            for arg in tokens {
                if arg == "--pre"
                    || arg.starts_with("--pre=")
                    || arg == "--hostname-bin"
                    || arg.starts_with("--hostname-bin=")
                {
                    anyhow::bail!(
                        "rg '{}' is not allowed: it executes an external preprocessor/hostname program",
                        arg
                    );
                }
            }
            Ok(())
        },
        "sort" => {
            for arg in tokens {
                if arg == "--compress-program" || arg.starts_with("--compress-program=") {
                    anyhow::bail!(
                        "sort '{}' is not allowed: --compress-program executes an external program",
                        arg
                    );
                }
            }
            Ok(())
        },
        "date" => {
            for arg in tokens {
                if arg == "-s"
                    || arg == "--set"
                    || arg.starts_with("--set=")
                    || (arg.starts_with("-s") && !arg.starts_with("--"))
                {
                    anyhow::bail!(
                        "date '{}' is not allowed: setting the system clock is not permitted",
                        arg
                    );
                }
            }
            Ok(())
        },
        _ => Ok(()),
    }
}

/// Parse `command` into argv and validate it for direct (no-shell) execution
/// inside `workspace`.
///
/// Allowlist, not denylist: argv[0] must be a bare program name in
/// [`ALLOWED_PROGRAMS`]. Interpreters/shells and program-launching utilities
/// get explicit rejections (they are also absent from the allowlist, which
/// is what ultimately excludes them). Shell metacharacters (`$()`, `|`,
/// `>`, ...) are *not* rejected: without a shell they are passed to the
/// program as literals. Every argument is resolved like a path
/// (canonicalizing the longest existing prefix, symlinks included) and
/// rejected when it lands outside the workspace.
fn parse_shell_command(command: &str, workspace: &Path) -> anyhow::Result<Vec<String>> {
    if command.trim().is_empty() {
        anyhow::bail!("command is empty");
    }
    let workspace = canonical_workspace(workspace);
    let argv = shlex::split(command)
        .ok_or_else(|| anyhow::anyhow!("command has unbalanced quotes: '{}'", command))?;
    let (program, args) = argv
        .split_first()
        .ok_or_else(|| anyhow::anyhow!("command is empty"))?;

    if program.is_empty() {
        anyhow::bail!("command is empty: argv[0] must not be empty");
    }
    let bare_name = Path::new(program)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(program.as_str());
    match bare_name {
        "sh" | "bash" | "zsh" | "dash" | "fish" | "ksh" | "csh" | "tcsh" | "cmd" | "powershell"
        | "pwsh" => {
            anyhow::bail!(
                "shell interpreter '{}' is not allowed: commands run without a shell",
                program
            );
        },
        "python" | "python3" | "perl" | "node" | "ruby" | "deno" | "php" | "lua" => {
            anyhow::bail!(
                "interpreter '{}' is not allowlisted: inline-code execution (python -c, perl -e, node -e, ruby -e, deno eval, ...) is not allowed",
                program
            );
        },
        "find" => {
            anyhow::bail!(
                "'find' is not allowlisted: find -exec/-execdir/-ok execute arbitrary programs"
            );
        },
        "xargs" | "env" | "nohup" | "timeout" | "sudo" | "su" | "doas" => {
            anyhow::bail!(
                "'{}' is not allowlisted: it launches arbitrary programs",
                program
            );
        },
        _ => {},
    }
    if program.contains('/') || program.contains('\\') {
        anyhow::bail!(
            "program '{}' is not allowlisted: only bare program names are accepted ({}), paths such as './tool' or '/usr/bin/cat' are not",
            program,
            ALLOWED_PROGRAMS.join(", ")
        );
    }
    if !ALLOWED_PROGRAMS.contains(&program.as_str()) {
        anyhow::bail!(
            "program '{}' is not in the execute_shell allowlist: {}",
            program,
            ALLOWED_PROGRAMS.join(", ")
        );
    }

    validate_program_args(program, args, &workspace)?;
    for arg in args {
        validate_argument_path(arg, &workspace)?;
    }
    Ok(argv)
}

pub struct ExecuteShellTool;

#[async_trait]
impl Tool for ExecuteShellTool {
    fn name(&self) -> &str {
        "execute_shell"
    }
    fn description(&self) -> &str {
        "Execute an allowlisted program directly (no shell) in the project \
         directory. Allowed programs: cargo, git, ls, cat, rg, grep, head, \
         tail, wc, echo, pwd, mkdir, cp, mv, touch, diff, sort, uniq, date \
         (bare names only). The command is parsed into argv; pipes, \
         redirections, chaining and expansions are not interpreted and are \
         passed as literal arguments. Paths must stay inside the workspace."
    }
    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "command": { "type": "string", "description": "The command to run, e.g. \"ls src\" (executed without a shell)" }
            },
            "required": ["command"]
        })
    }

    async fn call(&self, _ctx: &dyn ToolContext, args: Value) -> anyhow::Result<Value> {
        let command = args
            .get("command")
            .and_then(|v| v.as_str())
            .ok_or_else(|| anyhow::anyhow!("Missing command parameter"))?;

        let workspace = std::env::current_dir()
            .map(|p| p.canonicalize().unwrap_or(p))
            .unwrap_or_else(|_| PathBuf::from("."));
        let argv = parse_shell_command(command, &workspace)?;

        let mut cmd = tokio::process::Command::new(&argv[0]);
        if argv[0] == "git" {
            apply_git_hardening_args(&mut cmd, &argv[1..]);
        }
        cmd.args(&argv[1..]).current_dir(&workspace);
        // GIT_SSH_COMMAND / GIT_EXTERNAL_DIFF / GIT_PAGER / GIT_CONFIG_*
        // (and similar helper-program variables) must not reach the child:
        // they would run a program outside the allowlist.
        harden_command_env(&mut cmd);

        cmd.kill_on_drop(true);
        let output_res = time::timeout(std::time::Duration::from_secs(30), cmd.output())
            .await
            .map_err(|_| anyhow::anyhow!("command timed out after 30 seconds"))
            .and_then(|r| r.map_err(anyhow::Error::from));

        match output_res {
            Ok(output) => {
                let stdout = String::from_utf8_lossy(&output.stdout).to_string();
                let stderr = String::from_utf8_lossy(&output.stderr).to_string();
                let exit_code = output.status.code().unwrap_or(-1);

                Ok(json!({
                    "exit_code": exit_code,
                    "stdout": stdout,
                    "stderr": stderr
                }))
            },
            Err(e) => Err(anyhow::anyhow!("Failed to execute '{}': {}", command, e)),
        }
    }
}

pub struct CloneRepoTool {
    pub repo_manager: Arc<dyn RepoManager>,
}

#[async_trait]
impl Tool for CloneRepoTool {
    fn name(&self) -> &str {
        "clone_repo"
    }
    fn description(&self) -> &str {
        "Clone a git repository to the local filesystem."
    }
    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "url": { "type": "string", "description": "The URL of the git repository to clone" }
            },
            "required": ["url"]
        })
    }

    async fn call(&self, _ctx: &dyn ToolContext, args: Value) -> anyhow::Result<Value> {
        let url = args
            .get("url")
            .and_then(|v| v.as_str())
            .ok_or_else(|| anyhow::anyhow!("Missing 'url' parameter"))?;

        let repo = self.repo_manager.clone_repo(url).await?;
        Ok(json!(repo))
    }
}

pub struct ListReposTool {
    pub repo_manager: Arc<dyn RepoManager>,
}

#[async_trait]
impl Tool for ListReposTool {
    fn name(&self) -> &str {
        "list_repos"
    }
    fn description(&self) -> &str {
        "List repositories accessible to the current user."
    }
    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {}
        })
    }

    async fn call(&self, _ctx: &dyn ToolContext, _args: Value) -> anyhow::Result<Value> {
        let repos = self.repo_manager.list_repos().await?;
        Ok(json!(repos))
    }
}

pub struct AskAiTool {
    pub llm_provider: Arc<dyn LLMProvider>,
}

#[async_trait]
impl Tool for AskAiTool {
    fn name(&self) -> &str {
        "ask_ai"
    }
    fn description(&self) -> &str {
        "Ask a question to the AI model."
    }
    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "prompt": { "type": "string", "description": "The prompt to send to the AI" }
            },
            "required": ["prompt"]
        })
    }

    async fn call(&self, _ctx: &dyn ToolContext, args: Value) -> anyhow::Result<Value> {
        let prompt = args
            .get("prompt")
            .and_then(|v| v.as_str())
            .ok_or_else(|| anyhow::anyhow!("Missing 'prompt' parameter"))?;

        let response = self.llm_provider.generate(prompt).await?;
        Ok(json!({ "response": response }))
    }
}

fn current_workspace_root() -> anyhow::Result<PathBuf> {
    let cwd = std::env::current_dir()
        .map_err(|e| anyhow::anyhow!("Failed to determine current workspace directory: {}", e))?;
    Ok(canonical_workspace(&cwd))
}

fn resolve_workspace_file_path(path: &str, workspace: &Path) -> anyhow::Result<PathBuf> {
    if path.is_empty() {
        anyhow::bail!("path cannot be empty");
    }
    let workspace = canonical_workspace(workspace);
    validate_path_candidate(path, &workspace)?;
    Ok(resolve_path(Path::new(path), &workspace, 0))
}

pub struct ReadFileTool;

#[async_trait]
impl Tool for ReadFileTool {
    fn name(&self) -> &str {
        "read_file"
    }
    fn description(&self) -> &str {
        "Read the contents of a file within the current workspace."
    }
    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "path": { "type": "string", "description": "The workspace-relative or in-workspace path to the file" }
            },
            "required": ["path"]
        })
    }

    async fn call(&self, _ctx: &dyn ToolContext, args: Value) -> anyhow::Result<Value> {
        let path = args
            .get("path")
            .and_then(|v| v.as_str())
            .ok_or_else(|| anyhow::anyhow!("Missing 'path' parameter"))?;

        let workspace = current_workspace_root()?;
        let resolved = resolve_workspace_file_path(path, &workspace)?;

        match tokio::fs::read_to_string(&resolved).await {
            Ok(content) => Ok(json!({ "content": content })),
            Err(e) => Err(anyhow::anyhow!("Failed to read file '{}': {}", path, e)),
        }
    }
}

pub struct WriteFileTool;

#[async_trait]
impl Tool for WriteFileTool {
    fn name(&self) -> &str {
        "write_file"
    }
    fn description(&self) -> &str {
        "Write content to a file within the current workspace."
    }
    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "path": { "type": "string", "description": "The path to the file to create or overwrite inside the workspace" },
                "content": { "type": "string", "description": "The string content to write" }
            },
            "required": ["path", "content"]
        })
    }

    async fn call(&self, _ctx: &dyn ToolContext, args: Value) -> anyhow::Result<Value> {
        let path = args
            .get("path")
            .and_then(|v| v.as_str())
            .ok_or_else(|| anyhow::anyhow!("Missing 'path' parameter"))?;
        let content = args
            .get("content")
            .and_then(|v| v.as_str())
            .ok_or_else(|| anyhow::anyhow!("Missing 'content' parameter"))?;

        let workspace = current_workspace_root()?;
        let resolved = resolve_workspace_file_path(path, &workspace)?;

        if let Some(parent) = resolved.parent() {
            if !parent.as_os_str().is_empty() {
                tokio::fs::create_dir_all(parent).await?;
            }
        }

        match tokio::fs::write(&resolved, content).await {
            Ok(_) => Ok(json!({ "success": true, "bytes_written": content.len() })),
            Err(e) => Err(anyhow::anyhow!("Failed to write file '{}': {}", path, e)),
        }
    }
}

fn validate_branch_name(name: &str) -> anyhow::Result<()> {
    if name.is_empty() {
        anyhow::bail!("branch name cannot be empty");
    }
    if name.contains("..")
        || name.starts_with('/')
        || name.ends_with('/')
        || name.starts_with('-')
        || name.contains('\\')
        || name.contains(' ')
    {
        anyhow::bail!("invalid branch name '{}'", name);
    }
    Ok(())
}

fn validate_git_remote(remote: &str) -> anyhow::Result<()> {
    if remote.is_empty() {
        anyhow::bail!("git remote cannot be empty");
    }
    if remote.starts_with('-') {
        anyhow::bail!(
            "invalid git remote '{}': leading '-' is not allowed",
            remote
        );
    }
    if remote.to_ascii_lowercase().starts_with("ext::") {
        anyhow::bail!(
            "invalid git remote '{}': ext:: transport is not allowed",
            remote
        );
    }
    if remote.chars().any(|c| c.is_whitespace() || c.is_control()) {
        anyhow::bail!(
            "invalid git remote '{}': whitespace and control characters are not allowed",
            remote
        );
    }
    if remote.contains("..")
        || remote.starts_with('.')
        || remote.ends_with('.')
        || !remote
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
    {
        anyhow::bail!("invalid git remote '{}'", remote);
    }
    Ok(())
}

fn validate_git_path_in_workspace(path: &str, workspace: &Path) -> anyhow::Result<()> {
    if path.is_empty() {
        anyhow::bail!("path cannot be empty");
    }
    if path.starts_with('-') {
        anyhow::bail!("unsafe git path '{}': leading '-' is not allowed", path);
    }
    if path.starts_with('/') || path.starts_with('\\') || path.contains("..") || is_tilde_path(path)
    {
        anyhow::bail!("unsafe git path '{}'", path);
    }
    let workspace = canonical_workspace(workspace);
    validate_path_candidate(path, &workspace)?;
    Ok(())
}

fn validate_git_path(path: &str) -> anyhow::Result<()> {
    let workspace = current_workspace_root()?;
    validate_git_path_in_workspace(path, &workspace)
}

async fn run_git_in_workspace(args: &[String], workspace: &Path) -> anyhow::Result<Value> {
    let mut cmd = tokio::process::Command::new("git");
    apply_git_hardening_args(&mut cmd, args);
    harden_command_env(&mut cmd);
    cmd.args(args).current_dir(workspace);
    cmd.kill_on_drop(true);
    let output = cmd.output().await?;

    let stdout = String::from_utf8_lossy(&output.stdout).to_string();
    let stderr = String::from_utf8_lossy(&output.stderr).to_string();
    let exit_code = output.status.code().unwrap_or(-1);

    Ok(json!({
        "exit_code": exit_code,
        "stdout": stdout,
        "stderr": stderr,
        "success": exit_code == 0
    }))
}

async fn run_git(args: &[String]) -> anyhow::Result<Value> {
    let workspace = current_workspace_root()?;
    run_git_in_workspace(args, &workspace).await
}

pub struct GitStatusTool;

#[async_trait]
impl Tool for GitStatusTool {
    fn name(&self) -> &str {
        "git_status"
    }

    fn description(&self) -> &str {
        "Show git repository status in porcelain format."
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {}
        })
    }

    async fn call(&self, _ctx: &dyn ToolContext, _args: Value) -> anyhow::Result<Value> {
        run_git(&[String::from("status"), String::from("--porcelain")]).await
    }
}

pub struct GitLogTool;

#[async_trait]
impl Tool for GitLogTool {
    fn name(&self) -> &str {
        "git_log"
    }

    fn description(&self) -> &str {
        "Show recent git commits in one-line format."
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "count": { "type": "integer", "default": 5 }
            }
        })
    }

    async fn call(&self, _ctx: &dyn ToolContext, args: Value) -> anyhow::Result<Value> {
        let count = args.get("count").and_then(|v| v.as_u64()).unwrap_or(5);
        run_git(&[
            String::from("log"),
            String::from("--oneline"),
            format!("-{}", count),
        ])
        .await
    }
}

pub struct GitBranchTool;

#[async_trait]
impl Tool for GitBranchTool {
    fn name(&self) -> &str {
        "git_branch"
    }

    fn description(&self) -> &str {
        "List, create, or checkout git branches using safe arguments."
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "action": { "type": "string", "enum": ["list", "create", "checkout"] },
                "name": { "type": "string", "description": "Branch name for create/checkout" },
                "checkout": { "type": "boolean", "default": false }
            },
            "required": ["action"]
        })
    }

    async fn call(&self, _ctx: &dyn ToolContext, args: Value) -> anyhow::Result<Value> {
        let action = args
            .get("action")
            .and_then(|v| v.as_str())
            .ok_or_else(|| anyhow::anyhow!("Missing 'action' parameter"))?;

        match action {
            "list" => run_git(&[String::from("branch"), String::from("--list")]).await,
            "create" => {
                let name = args
                    .get("name")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| anyhow::anyhow!("Missing 'name' parameter"))?;
                validate_branch_name(name)?;
                let checkout = args
                    .get("checkout")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                if checkout {
                    run_git(&[
                        String::from("checkout"),
                        String::from("-b"),
                        name.to_string(),
                    ])
                    .await
                } else {
                    run_git(&[String::from("branch"), name.to_string()]).await
                }
            },
            "checkout" => {
                let name = args
                    .get("name")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| anyhow::anyhow!("Missing 'name' parameter"))?;
                validate_branch_name(name)?;
                run_git(&[String::from("checkout"), name.to_string()]).await
            },
            _ => anyhow::bail!("unsupported git_branch action '{}'", action),
        }
    }
}

pub struct GitAddTool;

#[async_trait]
impl Tool for GitAddTool {
    fn name(&self) -> &str {
        "git_add"
    }

    fn description(&self) -> &str {
        "Stage one or more paths with git add, enforcing safe relative paths."
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "paths": {
                    "type": "array",
                    "items": { "type": "string" }
                }
            },
            "required": ["paths"]
        })
    }

    async fn call(&self, _ctx: &dyn ToolContext, args: Value) -> anyhow::Result<Value> {
        let paths = args
            .get("paths")
            .and_then(|v| v.as_array())
            .ok_or_else(|| anyhow::anyhow!("Missing 'paths' parameter"))?;

        if paths.is_empty() {
            anyhow::bail!("paths cannot be empty");
        }

        let workspace = current_workspace_root()?;
        let mut argv = vec![String::from("add"), String::from("--")];
        for p in paths {
            let path = p
                .as_str()
                .ok_or_else(|| anyhow::anyhow!("paths must contain strings"))?;
            validate_git_path_in_workspace(path, &workspace)?;
            argv.push(path.to_string());
        }

        run_git_in_workspace(&argv, &workspace).await
    }
}

pub struct GitCommitTool;

#[async_trait]
impl Tool for GitCommitTool {
    fn name(&self) -> &str {
        "git_commit"
    }

    fn description(&self) -> &str {
        "Commit staged changes with a validated commit message."
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "message": { "type": "string" }
            },
            "required": ["message"]
        })
    }

    async fn call(&self, _ctx: &dyn ToolContext, args: Value) -> anyhow::Result<Value> {
        let message = args
            .get("message")
            .and_then(|v| v.as_str())
            .ok_or_else(|| anyhow::anyhow!("Missing 'message' parameter"))?;

        if message.trim().is_empty() {
            anyhow::bail!("commit message cannot be empty");
        }

        run_git(&[
            String::from("commit"),
            String::from("-m"),
            message.to_string(),
        ])
        .await
    }
}

pub struct GitPushTool;

#[async_trait]
impl Tool for GitPushTool {
    fn name(&self) -> &str {
        "git_push"
    }

    fn description(&self) -> &str {
        "Push current branch to remote with safe branch validation."
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "remote": { "type": "string", "default": "origin" },
                "branch": { "type": "string", "default": "main" }
            }
        })
    }

    async fn call(&self, _ctx: &dyn ToolContext, args: Value) -> anyhow::Result<Value> {
        let remote = args
            .get("remote")
            .and_then(|v| v.as_str())
            .unwrap_or("origin");
        let branch = args
            .get("branch")
            .and_then(|v| v.as_str())
            .unwrap_or("main");

        validate_git_remote(remote)?;
        validate_branch_name(branch)?;

        let workspace = current_workspace_root()?;

        run_git_in_workspace(
            &[
                String::from("push"),
                String::from("--"),
                remote.to_string(),
                branch.to_string(),
            ],
            &workspace,
        )
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::{parse_shell_command, validate_branch_name, validate_git_path};
    use std::path::Path;

    fn parse(command: &str) -> anyhow::Result<Vec<String>> {
        parse_shell_command(command, Path::new("/workspace/project"))
    }

    #[test]
    fn execute_shell_rejects_home_and_outside_workspace_paths() {
        // The original denylist bypass: no metacharacters, just a `~` path.
        assert!(parse("cat ~/.ssh/id_rsa").is_err());
        assert!(parse("cat ~").is_err());
        assert!(parse("cat /etc/passwd").is_err());
        assert!(parse("cat ../secret.txt").is_err());
        assert!(parse("cat src/../../secret.txt").is_err());
        assert!(parse("cat --output=/tmp/out").is_err());
    }

    #[test]
    fn execute_shell_rejects_shell_interpreters_and_empty() {
        assert!(parse("sh -c ls").is_err());
        assert!(parse("bash -c ls").is_err());
        assert!(parse("env ls").is_err());
        assert!(parse("/bin/sh -c ls").is_err());
        assert!(parse("").is_err());
        assert!(parse("   ").is_err());
    }

    #[test]
    fn execute_shell_rejects_program_paths_outside_workspace() {
        assert!(parse("/usr/bin/cat src/main.rs").is_err());
        assert!(parse("../outside/tool").is_err());
        assert!(parse("~/tool").is_err());
        // Allowlist takes bare names only, even for inside-workspace paths:
        // `./scripts/tool.sh` and absolute program paths are no longer run.
        assert!(parse("./scripts/tool.sh arg").is_err());
        assert!(parse("/workspace/project/tool arg").is_err());
        assert!(parse("/workspace/project/ls arg").is_err());
    }

    #[test]
    fn execute_shell_accepts_workspace_relative_commands() {
        assert_eq!(parse("ls src").unwrap(), vec!["ls", "src"]);
        assert_eq!(parse("ls -la").unwrap(), vec!["ls", "-la"]);
        assert_eq!(
            parse("cat src/../Cargo.toml").unwrap(),
            vec!["cat", "src/../Cargo.toml"]
        );
        assert_eq!(
            parse("echo 'hello world'").unwrap(),
            vec!["echo", "hello world"]
        );
        assert_eq!(parse("git status").unwrap(), vec!["git", "status"]);
        assert_eq!(
            parse("cargo test -p gestalt_core execute_shell").unwrap(),
            vec!["cargo", "test", "-p", "gestalt_core", "execute_shell"]
        );
        // `date` is allowlisted for the proactive planner's time queries.
        assert_eq!(
            parse("date '+%Y-%m-%d'").unwrap(),
            vec!["date", "+%Y-%m-%d"]
        );
    }

    #[test]
    fn execute_shell_rejects_non_allowlisted_programs() {
        for cmd in [
            "rm -rf build",
            "curl https://example.com/seed",
            "wget https://example.com/seed",
            "chmod +x tool",
            "tee out.txt",
            "dd if=/dev/zero of=out",
        ] {
            assert!(parse(cmd).is_err(), "expected rejection: {}", cmd);
        }
    }

    #[test]
    fn execute_shell_rejects_inline_code_interpreters() {
        for cmd in [
            "python -c 'print(1)'",
            "python3 -c 'import os'",
            "python3 script.py",
            "perl -e 'print 1'",
            "node -e 'console.log(1)'",
            "ruby -e 'puts 1'",
            "deno eval 'console.log(1)'",
            "/usr/bin/python3 -c 'print(1)'",
        ] {
            assert!(parse(cmd).is_err(), "expected rejection: {}", cmd);
        }
    }

    #[test]
    fn execute_shell_rejects_program_launcher_utilities() {
        for cmd in [
            "find . -exec ls {} +",
            "find . -execdir ls {} +",
            "find . -ok ls {} +",
            "find . -name '*.rs'",
            "xargs -I{} ls {}",
            "env ls",
            "env FOO=bar ls",
            "nohup echo hi",
            "timeout 1 ls",
            "sudo ls",
            "sudo -u root ls",
        ] {
            assert!(parse(cmd).is_err(), "expected rejection: {}", cmd);
        }
    }

    #[test]
    fn execute_shell_rejects_git_config_injection() {
        for cmd in [
            "git -c core.sshCommand=evil status",
            "git -c core.pager=evil log",
            "git --config-env=GIT_SSH_COMMAND=evil status",
            "git --config-env GIT_SSH_COMMAND=evil status",
            "git --exec-path=/tmp/evil status",
            "git --exec-path /tmp/evil status",
            "git -C /tmp status",
            "git -C ../outside status",
            "git -C../outside status",
            "git clone -c core.sshCommand=evil https://example.com/r.git",
            "git clone --config core.sshCommand=evil https://example.com/r.git",
            "git clone ext::sh -c evil",
            "git !evil",
            "git config core.sshCommand evil",
            "git config Core.SSHCommand evil",
            "git config core.pager less",
            "git config alias.pwn '!evil'",
            "git config core.fsmonitor 'touch canary_fsmonitor_marker'",
            "git config -- core.pager 'echo marker'",
            "git config user.name tester",
            "git rebase --exec 'touch pwn' HEAD",
            "git rebase -x 'touch pwn' HEAD",
            "git bisect run sh",
            "git difftool -x evil",
            "git mergetool",
            "git submodule foreach 'touch pwn'",
            "git diff --ext-diff",
            "git diff --output=out.txt",
            "git branch new-branch",
            "git tag v1.0.0",
            "git --git-dir=.git status",
            "git --work-tree=. status",
            "git status -- ext::sh",
        ] {
            assert!(parse(cmd).is_err(), "expected rejection: {}", cmd);
        }
        // `-C` inside the workspace and ordinary read-only git inspection stay accepted.
        assert_eq!(
            parse("git -C src status").unwrap(),
            vec!["git", "-C", "src", "status"]
        );
        assert!(parse("git -C/workspace/project status").is_ok());
        assert!(parse("git status --short").is_ok());
        assert!(parse("git diff").is_ok());
        assert!(parse("git diff HEAD~1 -- src/main.rs").is_ok());
        assert!(parse("git log --oneline -5").is_ok());
        assert!(parse("git log --oneline -n 5").is_ok());
        assert!(parse("git show HEAD").is_ok());
        assert!(parse("git branch").is_ok());
        assert!(parse("git branch -a").is_ok());
        assert!(parse("git branch --show-current").is_ok());
        assert!(parse("git branch --list 'feat/*'").is_ok());
        assert!(parse("git rev-parse HEAD").is_ok());
        assert!(parse("git rev-parse --abbrev-ref HEAD").is_ok());
    }

    #[test]
    fn execute_shell_rejects_cargo_config_unstable_and_install() {
        for cmd in [
            "cargo install serde",
            "cargo +stable install serde",
            "cargo --color always install serde",
            "cargo --config build.rustflags=['-Ctarget-cpu=native'] build",
            "cargo build --config=.cargo/config.toml",
            "cargo -Z unstable-options build",
            "cargo build -Zunstable-options",
            "cargo -vZunstable-options build",
        ] {
            assert!(parse(cmd).is_err(), "expected rejection: {}", cmd);
        }
        // `-p<value>`: the Z is part of the package value, not a -Z flag.
        assert!(parse("cargo test -pZebra").is_ok());
        assert!(parse("cargo test -p gestalt_core execute_shell").is_ok());
        assert!(parse("cargo build --release --locked").is_ok());
    }

    #[test]
    fn execute_shell_rejects_other_program_execution_flags() {
        for cmd in [
            "rg --pre /tmp/tool pattern",
            "rg --pre=/tmp/tool pattern",
            "rg --hostname-bin /tmp/tool pattern",
            "sort --compress-program=gzip file.txt",
            "sort --compress-program gzip file.txt",
            "date -s '2026-01-01 00:00:00'",
            "date --set '2026-01-01'",
        ] {
            assert!(parse(cmd).is_err(), "expected rejection: {}", cmd);
        }
        assert!(parse("rg pattern src").is_ok());
        assert!(parse("sort file.txt").is_ok());
    }

    #[cfg(unix)]
    #[test]
    fn execute_shell_rejects_symlink_escaping_workspace() {
        let unique = format!(
            "gestalt-execute-shell-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        );
        let base = std::env::temp_dir().join(unique);
        let workspace = base.join("ws");
        let outside = base.join("outside");
        std::fs::create_dir_all(&workspace).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("secret.txt"), "secret").unwrap();
        std::fs::write(workspace.join("real.txt"), "real").unwrap();
        std::os::unix::fs::symlink(outside.join("secret.txt"), workspace.join("link.txt")).unwrap();
        std::os::unix::fs::symlink(&outside, workspace.join("linkdir")).unwrap();
        std::os::unix::fs::symlink(workspace.join("real.txt"), workspace.join("inside-link"))
            .unwrap();

        // A symlink inside the workspace pointing outside must not pass,
        // whether addressed directly or through a symlinked parent dir.
        assert!(parse_shell_command("cat link.txt", &workspace).is_err());
        assert!(parse_shell_command("cat linkdir/secret.txt", &workspace).is_err());
        assert!(parse_shell_command("touch linkdir/new.txt", &workspace).is_err());
        assert!(parse_shell_command("cp real.txt linkdir/copied.txt", &workspace).is_err());

        // Symlinks resolving inside the workspace remain accepted.
        assert!(parse_shell_command("cat inside-link", &workspace).is_ok());
        assert!(parse_shell_command("cat real.txt", &workspace).is_ok());

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn execute_shell_passes_expansions_and_metacharacters_literally() {
        // No shell runs the command, so these are plain argv tokens:
        // `$(whoami)` is printed by echo, never executed or expanded.
        assert_eq!(parse("echo $(whoami)").unwrap(), vec!["echo", "$(whoami)"]);
        assert_eq!(parse("echo $HOME").unwrap(), vec!["echo", "$HOME"]);
        assert_eq!(
            parse("echo a|b > out").unwrap(),
            vec!["echo", "a|b", ">", "out"]
        );
        assert_eq!(
            parse("echo one; echo two").unwrap(),
            vec!["echo", "one;", "echo", "two"]
        );
        assert!(parse("echo 'unbalanced").is_err());
    }

    #[tokio::test]
    async fn execute_shell_runs_without_expansion() {
        use super::ExecuteShellTool;
        use synapse_agentic::prelude::{EmptyContext, Tool};

        let result = ExecuteShellTool
            .call(
                &EmptyContext {},
                serde_json::json!({ "command": "echo $(whoami)" }),
            )
            .await
            .unwrap();
        assert_eq!(result["exit_code"], 0);
        assert_eq!(result["stdout"].as_str().unwrap().trim(), "$(whoami)");
    }

    #[test]
    fn branch_validation_rejects_unsafe_names() {
        assert!(validate_branch_name("feature/ok-name").is_ok());
        assert!(validate_branch_name("bad name").is_err());
        assert!(validate_branch_name("../bad").is_err());
        assert!(validate_branch_name("-bad").is_err());
    }

    #[test]
    fn git_path_validation_rejects_unsafe_paths() {
        assert!(validate_git_path("src/main.rs").is_ok());
        assert!(validate_git_path("../secret").is_err());
        assert!(validate_git_path("/etc/passwd").is_err());
        assert!(validate_git_path("\\\\server\\share").is_err());
        assert!(validate_git_path("-f").is_err());
        assert!(validate_git_path("--all").is_err());
        assert!(validate_git_path("~/secret.txt").is_err());
        assert!(validate_git_path("").is_err());
    }

    #[test]
    fn git_remote_validation_rejects_unsafe_remotes() {
        use super::validate_git_remote;

        for ok in ["origin", "upstream", "my-remote", "fork_2", "mirror.eu"] {
            assert!(
                validate_git_remote(ok).is_ok(),
                "expected valid remote: {}",
                ok
            );
        }
        for bad in [
            "",
            "-u",
            "--receive-pack=/path/to/marker.sh",
            "--upload-pack=evil",
            "ext::sh -c id",
            "EXT::sh -c id",
            "origin main",
            "origin\tmain",
            "../bare_repo",
            "/tmp/bare_repo",
            "file:///tmp/bare_repo",
            "https://example.com/repo.git",
            ".hidden",
            "trailing.",
            "a..b",
        ] {
            assert!(
                validate_git_remote(bad).is_err(),
                "expected rejection for remote: {}",
                bad
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn file_and_git_path_validation_rejects_escapes_and_symlinks() {
        use super::{resolve_workspace_file_path, validate_git_path_in_workspace};

        let unique = format!(
            "gestalt-file-git-confinement-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        );
        let base = std::env::temp_dir().join(unique);
        let workspace = base.join("ws");
        let outside = base.join("outside");
        std::fs::create_dir_all(&workspace).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("secret.txt"), "secret").unwrap();
        std::fs::write(workspace.join("inside.txt"), "inside").unwrap();

        std::os::unix::fs::symlink(outside.join("secret.txt"), workspace.join("escape_link"))
            .unwrap();
        std::os::unix::fs::symlink(
            outside.join("missing.txt"),
            workspace.join("broken_escape_link"),
        )
        .unwrap();
        std::os::unix::fs::symlink(&outside, workspace.join("escape_dir")).unwrap();
        std::os::unix::fs::symlink(workspace.join("inside.txt"), workspace.join("inside_link"))
            .unwrap();

        // File path resolution rejects outside paths, tilde, empty, and symlink escapes.
        for bad in [
            "",
            "../outside/secret.txt",
            "sub/../../outside/secret.txt",
            "~/secret.txt",
            "~",
            outside.join("secret.txt").to_str().unwrap(),
            "escape_link",
            "broken_escape_link",
            "escape_dir/secret.txt",
            "escape_dir/new_dir/new_file.txt",
        ] {
            assert!(
                resolve_workspace_file_path(bad, &workspace).is_err(),
                "expected file path rejection: {}",
                bad
            );
        }

        // Legitimate workspace-relative paths, new nested subdirs, and in-workspace symlinks succeed.
        let canon_ws = workspace.canonicalize().unwrap();
        assert_eq!(
            resolve_workspace_file_path("inside.txt", &workspace).unwrap(),
            canon_ws.join("inside.txt")
        );
        assert_eq!(
            resolve_workspace_file_path("nested/new_dir/file.txt", &workspace).unwrap(),
            canon_ws.join("nested/new_dir/file.txt")
        );
        assert_eq!(
            resolve_workspace_file_path("inside_link", &workspace).unwrap(),
            canon_ws.join("inside.txt")
        );

        // Git path validation rejects flags, traversal, and symlink escapes.
        for bad in [
            "-f",
            "--all",
            "../outside/secret.txt",
            "~/secret.txt",
            outside.join("secret.txt").to_str().unwrap(),
            "escape_link",
            "broken_escape_link",
            "escape_dir/secret.txt",
        ] {
            assert!(
                validate_git_path_in_workspace(bad, &workspace).is_err(),
                "expected git path rejection: {}",
                bad
            );
        }
        assert!(validate_git_path_in_workspace("inside.txt", &workspace).is_ok());
        assert!(validate_git_path_in_workspace("nested/new_file.txt", &workspace).is_ok());

        let _ = std::fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn tools_reject_proof_harness_escape_and_injection_payloads() {
        use super::{GitAddTool, GitPushTool, ReadFileTool, WriteFileTool};
        use synapse_agentic::prelude::{EmptyContext, Tool};

        let ctx = EmptyContext {};

        assert!(ReadFileTool
            .call(
                &ctx,
                serde_json::json!({ "path": "../outside/canary_read.txt" })
            )
            .await
            .is_err());

        assert!(WriteFileTool
            .call(
                &ctx,
                serde_json::json!({ "path": "../outside/canary_written.txt", "content": "CANARY" })
            )
            .await
            .is_err());

        assert!(GitAddTool
            .call(
                &ctx,
                serde_json::json!({ "paths": ["-f", "ignored_marker.txt"] })
            )
            .await
            .is_err());

        assert!(GitPushTool
            .call(
                &ctx,
                serde_json::json!({ "remote": "--receive-pack=/path/to/marker.sh", "branch": "local_bare_repo" })
            )
            .await
            .is_err());

        assert!(GitPushTool
            .call(
                &ctx,
                serde_json::json!({ "remote": "ext::sh -c id", "branch": "main" })
            )
            .await
            .is_err());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn file_and_git_tools_end_to_end_workspace_confinement_and_normal_ops() {
        use super::{run_git_in_workspace, GitAddTool, GitPushTool, ReadFileTool, WriteFileTool};
        use synapse_agentic::prelude::{EmptyContext, Tool};
        use tokio::sync::Mutex;

        static CWD_LOCK: Mutex<()> = Mutex::const_new(());

        struct CwdGuard(std::path::PathBuf);
        impl Drop for CwdGuard {
            fn drop(&mut self) {
                let _ = std::env::set_current_dir(&self.0);
            }
        }

        let unique = format!(
            "gestalt-tools-e2e-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        );
        let base = std::env::temp_dir().join(unique);
        let workspace = base.join("ws");
        let outside = base.join("outside");
        let bare_remote = base.join("bare.git");
        std::fs::create_dir_all(&workspace).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::create_dir_all(&bare_remote).unwrap();
        std::fs::write(outside.join("canary_read.txt"), "TOP_SECRET").unwrap();

        // Initialize bare remote and workspace repo.
        let init_bare = std::process::Command::new("git")
            .args(["init", "--bare", bare_remote.to_str().unwrap()])
            .output()
            .unwrap();
        assert!(init_bare.status.success());

        for git_args in [
            vec!["init", "-b", "main"],
            vec!["config", "user.email", "test@example.com"],
            vec!["config", "user.name", "Test User"],
            vec!["remote", "add", "origin", bare_remote.to_str().unwrap()],
        ] {
            let out = std::process::Command::new("git")
                .args(&git_args)
                .current_dir(&workspace)
                .output()
                .unwrap();
            assert!(out.status.success(), "git {:?} failed", git_args);
        }

        std::fs::write(workspace.join(".gitignore"), "ignored_marker.txt\n").unwrap();
        std::fs::write(workspace.join("ignored_marker.txt"), "ignored").unwrap();
        std::os::unix::fs::symlink(
            outside.join("canary_read.txt"),
            workspace.join("symlink_read.txt"),
        )
        .unwrap();
        std::os::unix::fs::symlink(
            outside.join("canary_broken.txt"),
            workspace.join("broken_write.txt"),
        )
        .unwrap();

        let _lock = CWD_LOCK.lock().await;
        let original_cwd = std::env::current_dir().unwrap();
        let _guard = CwdGuard(original_cwd);
        std::env::set_current_dir(&workspace).unwrap();

        let ctx = EmptyContext {};

        // 1. WriteFileTool creates a new file inside a non-existent subdirectory, ReadFileTool reads it.
        let write_res = WriteFileTool
            .call(
                &ctx,
                serde_json::json!({ "path": "nested/dir/hello.txt", "content": "hello workspace" }),
            )
            .await
            .unwrap();
        assert_eq!(write_res["success"], true);

        let read_res = ReadFileTool
            .call(&ctx, serde_json::json!({ "path": "nested/dir/hello.txt" }))
            .await
            .unwrap();
        assert_eq!(read_res["content"], "hello workspace");

        // 2. ReadFileTool and WriteFileTool reject outside paths and symlinks (including broken symlinks).
        assert!(ReadFileTool
            .call(
                &ctx,
                serde_json::json!({ "path": "../outside/canary_read.txt" })
            )
            .await
            .is_err());
        assert!(ReadFileTool
            .call(&ctx, serde_json::json!({ "path": "symlink_read.txt" }))
            .await
            .is_err());
        assert!(WriteFileTool
            .call(
                &ctx,
                serde_json::json!({ "path": "broken_write.txt", "content": "CANARY" })
            )
            .await
            .is_err());
        assert!(!outside.join("canary_broken.txt").exists());

        // 3. GitAddTool stages normal workspace files and rejects `-f` and symlink escapes.
        assert!(GitAddTool
            .call(
                &ctx,
                serde_json::json!({ "paths": ["-f", "ignored_marker.txt"] })
            )
            .await
            .is_err());
        assert!(GitAddTool
            .call(&ctx, serde_json::json!({ "paths": ["symlink_read.txt"] }))
            .await
            .is_err());
        let add_res = GitAddTool
            .call(
                &ctx,
                serde_json::json!({ "paths": ["nested/dir/hello.txt", ".gitignore"] }),
            )
            .await
            .unwrap();
        assert_eq!(add_res["success"], true);

        // Commit and verify GitPushTool pushes to named remote `origin` with `--`.
        let commit_res = run_git_in_workspace(
            &[
                String::from("commit"),
                String::from("-m"),
                String::from("initial commit"),
            ],
            &workspace,
        )
        .await
        .unwrap();
        assert_eq!(commit_res["success"], true);

        let push_res = GitPushTool
            .call(
                &ctx,
                serde_json::json!({ "remote": "origin", "branch": "main" }),
            )
            .await
            .unwrap();
        assert_eq!(
            push_res["success"], true,
            "push stderr: {}",
            push_res["stderr"]
        );

        drop(_guard);
        let _ = std::fs::remove_dir_all(&base);
    }
}
