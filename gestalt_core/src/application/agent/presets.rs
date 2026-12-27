//! Built-in coding agent presets, command resolution, and availability probes.
//!
//! Provides out-of-the-box presets for mainstream coding CLIs (`claude`, `codex`,
//! `gemini`, and `opencode`), scoped environment variable allowlists, POSIX
//! shell-quoted command tokenization via `shlex`, and host readiness checks.

use crate::application::agent::registry::AgentRegistry;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::env;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};

/// Definition of a built-in coding agent preset.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentPreset {
    /// Short preset identifier used in `--agents <name>` and `agent-registry.toml` overrides.
    pub name: &'static str,
    /// Default executable name searched on `PATH`.
    pub binary: &'static str,
    /// Non-interactive argument template. `{task}` is substituted with the task string.
    pub args_template: &'static [&'static str],
    /// Default capability tags for routing and reporting.
    pub capabilities: &'static [&'static str],
    /// Allowlist of host environment variables forwarded to the child process when set.
    pub env_allowlist: &'static [&'static str],
    /// Environment variable names checked for API key readiness (any one being non-empty suffices).
    pub credential_env_vars: &'static [&'static str],
}

/// Built-in catalog of mainstream coding agent presets.
pub const BUILTIN_PRESETS: &[AgentPreset] = &[
    AgentPreset {
        name: "claude",
        binary: "claude",
        args_template: &["-p", "{task}"],
        capabilities: &["code", "edit", "review", "test", "shell"],
        env_allowlist: &[
            "ANTHROPIC_API_KEY",
            "ANTHROPIC_BASE_URL",
            "CLAUDE_CODE_USE_BEDROCK",
            "CLAUDE_CODE_USE_VERTEX",
            "GH_TOKEN",
        ],
        credential_env_vars: &["ANTHROPIC_API_KEY"],
    },
    AgentPreset {
        name: "codex",
        binary: "codex",
        args_template: &["exec", "{task}"],
        capabilities: &["code", "edit", "review", "test", "shell"],
        env_allowlist: &["OPENAI_API_KEY", "OPENAI_BASE_URL", "GH_TOKEN"],
        credential_env_vars: &["OPENAI_API_KEY"],
    },
    AgentPreset {
        name: "gemini",
        binary: "gemini",
        args_template: &["-p", "{task}"],
        capabilities: &["code", "edit", "review", "search"],
        env_allowlist: &["GEMINI_API_KEY", "GOOGLE_API_KEY", "GH_TOKEN"],
        credential_env_vars: &["GEMINI_API_KEY", "GOOGLE_API_KEY"],
    },
    AgentPreset {
        name: "opencode",
        binary: "opencode",
        args_template: &["run", "{task}"],
        capabilities: &["code", "edit", "review", "test", "shell"],
        env_allowlist: &[
            "ANTHROPIC_API_KEY",
            "OPENAI_API_KEY",
            "GEMINI_API_KEY",
            "GOOGLE_API_KEY",
            "OPENROUTER_API_KEY",
            "GH_TOKEN",
        ],
        credential_env_vars: &[
            "ANTHROPIC_API_KEY",
            "OPENAI_API_KEY",
            "GEMINI_API_KEY",
            "GOOGLE_API_KEY",
            "OPENROUTER_API_KEY",
        ],
    },
];

/// Returns all built-in coding agent presets.
pub fn builtin_presets() -> &'static [AgentPreset] {
    BUILTIN_PRESETS
}

/// Looks up a built-in coding agent preset by exact name.
pub fn find_builtin_preset(name: &str) -> Option<&'static AgentPreset> {
    BUILTIN_PRESETS.iter().find(|p| p.name == name)
}

/// Indicates how a `--agents` specification was resolved.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ResolutionSource {
    /// Matched a user-defined or overriding entry in `agent-registry.toml`.
    RegistryOverride,
    /// Matched a built-in coding agent preset.
    BuiltinPreset,
    /// Parsed as a raw POSIX shell-quoted command via `shlex`.
    RawCommand,
}

/// Resolved command, arguments, allowlisted environment, and capabilities ready for execution.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedAgentCommand {
    pub command: String,
    pub args: Vec<String>,
    pub env: Option<HashMap<String, String>>,
    pub capabilities: Vec<String>,
    pub source: ResolutionSource,
}

/// Availability and credential readiness report for a built-in coding agent preset.
///
/// Never stores or serializes API key values — only variable names and boolean readiness.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PresetAvailability {
    pub name: String,
    pub binary: String,
    pub binary_found: bool,
    pub binary_path: Option<PathBuf>,
    pub credential_vars: Vec<String>,
    pub credential_present: bool,
    pub present_credential_var: Option<String>,
    pub overridden_by_registry: bool,
    pub capabilities: Vec<String>,
}

impl PresetAvailability {
    /// Returns `true` when both the preset binary and at least one required API key are available.
    pub fn is_ready(&self) -> bool {
        self.binary_found && self.credential_present
    }
}

/// Resolves a `--agents` value using the host environment:
/// 1. User overrides in `agent-registry.toml`
/// 2. Built-in presets (`claude`, `codex`, `gemini`, `opencode`)
/// 3. POSIX shell-quoted tokenization (`shlex`) for raw commands
pub fn resolve_agent_command(
    raw_spec: &str,
    task: &str,
    registry: Option<&AgentRegistry>,
) -> Result<ResolvedAgentCommand, String> {
    resolve_agent_command_with_env(raw_spec, task, registry, |key| env::var(key).ok())
}

/// Deterministic variant of [`resolve_agent_command`] accepting a custom environment lookup.
pub fn resolve_agent_command_with_env<F>(
    raw_spec: &str,
    task: &str,
    registry: Option<&AgentRegistry>,
    get_env: F,
) -> Result<ResolvedAgentCommand, String>
where
    F: Fn(&str) -> Option<String>,
{
    let trimmed = raw_spec.trim();
    if trimmed.is_empty() {
        return Err("Agent specification cannot be empty".to_string());
    }

    let builtin = find_builtin_preset(trimmed);

    // 1. User override in agent-registry.toml first
    if let Some(entry) = registry.and_then(|reg| reg.find_by_name(trimmed)) {
        let explicit_command = entry
            .command
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());

        if explicit_command.is_some() || builtin.is_some() {
            let command = explicit_command
                .map(str::to_string)
                .or_else(|| builtin.map(|p| p.binary.to_string()))
                .ok_or_else(|| {
                    format!(
                        "Registry agent '{}' does not specify a runnable command",
                        entry.name
                    )
                })?;

            let args = if !entry.args.is_empty() {
                expand_arg_templates(&entry.args, task)
            } else if let Some(preset) = builtin {
                expand_static_templates(preset.args_template, task)
            } else {
                Vec::new()
            };

            let env = if !entry.env_pass.is_empty() {
                collect_allowlisted_env(entry.env_pass.iter().map(String::as_str), &get_env)
            } else if let Some(preset) = builtin {
                collect_allowlisted_env(preset.env_allowlist.iter().copied(), &get_env)
            } else {
                None
            };

            let capabilities = if !entry.capabilities.is_empty() {
                entry.capabilities.clone()
            } else if let Some(preset) = builtin {
                preset
                    .capabilities
                    .iter()
                    .map(|s| (*s).to_string())
                    .collect()
            } else {
                Vec::new()
            };

            return Ok(ResolvedAgentCommand {
                command,
                args,
                env,
                capabilities,
                source: ResolutionSource::RegistryOverride,
            });
        }
    }

    // 2. Built-in preset second
    if let Some(preset) = builtin {
        let args = expand_static_templates(preset.args_template, task);
        let env = collect_allowlisted_env(preset.env_allowlist.iter().copied(), &get_env);
        let capabilities = preset
            .capabilities
            .iter()
            .map(|s| (*s).to_string())
            .collect();

        return Ok(ResolvedAgentCommand {
            command: preset.binary.to_string(),
            args,
            env,
            capabilities,
            source: ResolutionSource::BuiltinPreset,
        });
    }

    // 3. Fall back to POSIX shell-quoted tokenization (no host shell invocation)
    let tokens = shlex::split(trimmed).ok_or_else(|| {
        format!(
            "Failed to parse agent command '{}': unclosed quote or invalid shell escaping",
            raw_spec
        )
    })?;

    let (command, args) = tokens
        .split_first()
        .ok_or_else(|| "Agent specification cannot be empty".to_string())?;

    Ok(ResolvedAgentCommand {
        command: command.clone(),
        args: args.to_vec(),
        env: None,
        capabilities: Vec::new(),
        source: ResolutionSource::RawCommand,
    })
}

fn expand_static_templates(templates: &[&str], task: &str) -> Vec<String> {
    templates
        .iter()
        .map(|arg| expand_placeholders(arg, task))
        .collect()
}

fn expand_arg_templates(templates: &[String], task: &str) -> Vec<String> {
    templates
        .iter()
        .map(|arg| expand_placeholders(arg, task))
        .collect()
}

fn expand_placeholders(arg: &str, task: &str) -> String {
    arg.replace("{task}", task)
        .replace("{prompt}", task)
        .replace("{query}", task)
}

fn collect_allowlisted_env<'a, I, F>(allowlist: I, get_env: &F) -> Option<HashMap<String, String>>
where
    I: IntoIterator<Item = &'a str>,
    F: Fn(&str) -> Option<String>,
{
    let mut forwarded = HashMap::new();
    for var in allowlist {
        if let Some(val) = get_env(var) {
            if !val.is_empty() {
                forwarded.insert(var.to_string(), val);
            }
        }
    }
    if forwarded.is_empty() {
        None
    } else {
        Some(forwarded)
    }
}

/// Probes `PATH` and the host environment for all built-in coding agent presets.
pub fn probe_presets(registry: Option<&AgentRegistry>) -> Vec<PresetAvailability> {
    let path_var = env::var_os("PATH");
    probe_presets_with(
        registry,
        |binary| find_binary_in_path(binary, path_var.as_deref()),
        |var| env::var(var).map(|v| !v.is_empty()).unwrap_or(false),
    )
}

/// Deterministic variant of [`probe_presets`] for testing without mutating process env.
pub fn probe_presets_with<F, G>(
    registry: Option<&AgentRegistry>,
    find_binary: F,
    has_env: G,
) -> Vec<PresetAvailability>
where
    F: Fn(&str) -> Option<PathBuf>,
    G: Fn(&str) -> bool,
{
    BUILTIN_PRESETS
        .iter()
        .map(|preset| {
            let override_entry = registry.and_then(|reg| reg.find_by_name(preset.name));

            let binary = override_entry
                .and_then(|e| e.command.as_deref())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(preset.binary)
                .to_string();

            let binary_path = find_binary(&binary);
            let binary_found = binary_path.is_some();

            let credential_vars: Vec<String> = override_entry
                .filter(|e| !e.env_pass.is_empty())
                .map(|e| e.env_pass.clone())
                .unwrap_or_else(|| {
                    preset
                        .credential_env_vars
                        .iter()
                        .map(|s| (*s).to_string())
                        .collect()
                });

            let present_credential_var = credential_vars.iter().find(|var| has_env(var)).cloned();
            let credential_present = present_credential_var.is_some();

            let capabilities = override_entry
                .filter(|e| !e.capabilities.is_empty())
                .map(|e| e.capabilities.clone())
                .unwrap_or_else(|| {
                    preset
                        .capabilities
                        .iter()
                        .map(|s| (*s).to_string())
                        .collect()
                });

            PresetAvailability {
                name: preset.name.to_string(),
                binary,
                binary_found,
                binary_path,
                credential_vars,
                credential_present,
                present_credential_var,
                overridden_by_registry: override_entry.is_some(),
                capabilities,
            }
        })
        .collect()
}

/// Searches `PATH` (or checks a direct path) for an executable binary.
pub fn find_binary_in_path(binary: &str, path_var: Option<&OsStr>) -> Option<PathBuf> {
    let candidate = Path::new(binary);
    if candidate.components().count() > 1 {
        if candidate.is_file() && is_executable(candidate) {
            return Some(candidate.to_path_buf());
        }
        return None;
    }

    let paths = path_var?;
    for dir in env::split_paths(paths) {
        let exe_path = dir.join(binary);
        if exe_path.is_file() && is_executable(&exe_path) {
            return Some(exe_path);
        }
    }
    None
}

/// Formats preset availability into human-readable lines without exposing secret values.
pub fn format_preset_availability(statuses: &[PresetAvailability]) -> String {
    let mut lines = Vec::with_capacity(statuses.len() + 2);
    lines.push("Built-in coding agent presets:".to_string());
    for status in statuses {
        let icon = if status.is_ready() { "✅" } else { "⚠️" };
        let binary_str = match &status.binary_path {
            Some(path) => format!("binary: found ({})", path.display()),
            None => format!("binary: missing (`{}` not on PATH)", status.binary),
        };
        let cred_str = match &status.present_credential_var {
            Some(var) => format!("api key: set ({})", var),
            None => format!(
                "api key: unset (set {})",
                status.credential_vars.join(" or ")
            ),
        };
        let override_tag = if status.overridden_by_registry {
            " [registry override]"
        } else {
            ""
        };
        lines.push(format!(
            "  {} {:<10} {} | {}{}",
            icon, status.name, binary_str, cred_str, override_tag
        ));
    }
    lines.join("\n")
}

#[cfg(unix)]
fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path)
        .map(|m| m.permissions().mode() & 0o111 != 0)
        .unwrap_or(false)
}

#[cfg(not(unix))]
fn is_executable(_path: &Path) -> bool {
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mock_env<'a>(pairs: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<String> + 'a {
        move |key| {
            pairs
                .iter()
                .find(|(k, _)| *k == key)
                .map(|(_, v)| (*v).to_string())
        }
    }

    #[test]
    fn resolves_all_builtin_presets_with_single_task_argument() {
        let task = "Fix login timeout with spaces and 'quotes'";

        let claude = resolve_agent_command_with_env(
            "claude",
            task,
            None,
            mock_env(&[
                ("ANTHROPIC_API_KEY", "sk-ant-test"),
                ("UNRELATED_SECRET", "do-not-leak"),
            ]),
        )
        .unwrap();
        assert_eq!(claude.source, ResolutionSource::BuiltinPreset);
        assert_eq!(claude.command, "claude");
        assert_eq!(claude.args, vec!["-p", task]);
        let env = claude.env.as_ref().unwrap();
        assert_eq!(
            env.get("ANTHROPIC_API_KEY").map(String::as_str),
            Some("sk-ant-test")
        );
        assert!(!env.contains_key("UNRELATED_SECRET"));
        assert!(!claude.capabilities.is_empty());

        let codex = resolve_agent_command_with_env(
            "codex",
            task,
            None,
            mock_env(&[
                ("OPENAI_API_KEY", "sk-openai-test"),
                ("GH_TOKEN", "ghp_test"),
            ]),
        )
        .unwrap();
        assert_eq!(codex.command, "codex");
        assert_eq!(codex.args, vec!["exec", task]);
        let codex_env = codex.env.as_ref().unwrap();
        assert_eq!(
            codex_env.get("OPENAI_API_KEY").map(String::as_str),
            Some("sk-openai-test")
        );
        assert_eq!(
            codex_env.get("GH_TOKEN").map(String::as_str),
            Some("ghp_test")
        );

        let gemini = resolve_agent_command_with_env(
            "gemini",
            task,
            None,
            mock_env(&[("GEMINI_API_KEY", "gem-test")]),
        )
        .unwrap();
        assert_eq!(gemini.command, "gemini");
        assert_eq!(gemini.args, vec!["-p", task]);
        assert_eq!(
            gemini
                .env
                .as_ref()
                .unwrap()
                .get("GEMINI_API_KEY")
                .map(String::as_str),
            Some("gem-test")
        );

        let opencode = resolve_agent_command_with_env(
            "opencode",
            task,
            None,
            mock_env(&[("OPENROUTER_API_KEY", "or-test")]),
        )
        .unwrap();
        assert_eq!(opencode.command, "opencode");
        assert_eq!(opencode.args, vec!["run", task]);
        assert_eq!(
            opencode
                .env
                .as_ref()
                .unwrap()
                .get("OPENROUTER_API_KEY")
                .map(String::as_str),
            Some("or-test")
        );
    }

    #[test]
    fn ignores_empty_and_missing_allowlisted_env_vars() {
        let resolved = resolve_agent_command_with_env(
            "claude",
            "audit",
            None,
            mock_env(&[("ANTHROPIC_API_KEY", ""), ("SECRET_TOKEN", "xyz")]),
        )
        .unwrap();
        assert_eq!(resolved.env, None);
    }

    #[test]
    fn registry_override_takes_precedence_over_builtin_preset() {
        let toml = r#"
[[agents]]
name = "claude"
provider = "anthropic"
type = "Cli"
capabilities = ["custom-cap"]
command = "/opt/bin/claude-custom"
args = ["--model", "sonnet", "-p", "{task}"]
env_pass = ["CUSTOM_CLAUDE_KEY"]

[providers]
"#;
        let registry = AgentRegistry::from_toml(toml).unwrap();
        let resolved = resolve_agent_command_with_env(
            "claude",
            "refactor auth",
            Some(&registry),
            mock_env(&[
                ("CUSTOM_CLAUDE_KEY", "custom-val"),
                ("ANTHROPIC_API_KEY", "should-not-pass"),
            ]),
        )
        .unwrap();

        assert_eq!(resolved.source, ResolutionSource::RegistryOverride);
        assert_eq!(resolved.command, "/opt/bin/claude-custom");
        assert_eq!(
            resolved.args,
            vec!["--model", "sonnet", "-p", "refactor auth"]
        );
        assert_eq!(resolved.capabilities, vec!["custom-cap"]);
        let env = resolved.env.as_ref().unwrap();
        assert_eq!(
            env.get("CUSTOM_CLAUDE_KEY").map(String::as_str),
            Some("custom-val")
        );
        assert!(!env.contains_key("ANTHROPIC_API_KEY"));
    }

    #[test]
    fn partial_registry_override_inherits_builtin_defaults() {
        let toml = r#"
[[agents]]
name = "codex"
type = "Cli"
command = "/usr/local/bin/codex-nightly"

[providers]
"#;
        let registry = AgentRegistry::from_toml(toml).unwrap();
        let resolved = resolve_agent_command_with_env(
            "codex",
            "write tests",
            Some(&registry),
            mock_env(&[("OPENAI_API_KEY", "sk-test")]),
        )
        .unwrap();

        assert_eq!(resolved.source, ResolutionSource::RegistryOverride);
        assert_eq!(resolved.command, "/usr/local/bin/codex-nightly");
        assert_eq!(resolved.args, vec!["exec", "write tests"]);
        assert_eq!(
            resolved
                .env
                .as_ref()
                .unwrap()
                .get("OPENAI_API_KEY")
                .map(String::as_str),
            Some("sk-test")
        );
    }

    #[test]
    fn raw_command_preserves_quoted_arguments_and_rejects_unmatched_quotes() {
        let resolved = resolve_agent_command_with_env(
            r#"my-agent --prompt "fix auth timeout" --tag 'v1 2'"#,
            "ignored task",
            None,
            mock_env(&[("ANTHROPIC_API_KEY", "sk-secret")]),
        )
        .unwrap();

        assert_eq!(resolved.source, ResolutionSource::RawCommand);
        assert_eq!(resolved.command, "my-agent");
        assert_eq!(
            resolved.args,
            vec!["--prompt", "fix auth timeout", "--tag", "v1 2"]
        );
        assert_eq!(resolved.env, None);

        let err = resolve_agent_command_with_env(
            r#"my-agent --prompt "unclosed quote"#,
            "task",
            None,
            mock_env(&[]),
        )
        .unwrap_err();
        assert!(
            err.contains("unclosed quote"),
            "expected clear unmatched-quote error, got: {err}"
        );
    }

    #[test]
    fn probe_and_format_report_readiness_without_leaking_secrets() {
        let secret = "sk-ant-super-secret-value-99999";
        let statuses = probe_presets_with(
            None,
            |bin| {
                if bin == "claude" {
                    Some(PathBuf::from("/usr/local/bin/claude"))
                } else {
                    None
                }
            },
            |var| var == "ANTHROPIC_API_KEY" || var == "GOOGLE_API_KEY",
        );

        assert_eq!(statuses.len(), 4);

        let claude = statuses.iter().find(|s| s.name == "claude").unwrap();
        assert!(claude.binary_found);
        assert!(claude.credential_present);
        assert!(claude.is_ready());
        assert_eq!(
            claude.present_credential_var.as_deref(),
            Some("ANTHROPIC_API_KEY")
        );

        let codex = statuses.iter().find(|s| s.name == "codex").unwrap();
        assert!(!codex.binary_found);
        assert!(!codex.credential_present);
        assert!(!codex.is_ready());

        let gemini = statuses.iter().find(|s| s.name == "gemini").unwrap();
        assert!(!gemini.binary_found);
        assert!(gemini.credential_present);
        assert_eq!(
            gemini.present_credential_var.as_deref(),
            Some("GOOGLE_API_KEY")
        );

        let rendered = format_preset_availability(&statuses);
        assert!(rendered.contains("claude"));
        assert!(rendered.contains("codex"));
        assert!(rendered.contains("gemini"));
        assert!(rendered.contains("opencode"));
        assert!(rendered.contains("ANTHROPIC_API_KEY"));
        assert!(rendered.contains("binary: found (/usr/local/bin/claude)"));
        assert!(rendered.contains("binary: missing (`codex` not on PATH)"));
        assert!(!rendered.contains(secret));
    }
}
