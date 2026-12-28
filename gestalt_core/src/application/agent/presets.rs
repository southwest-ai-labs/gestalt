//! Built-in coding agent presets and command resolution.
//!
//! Provides out-of-the-box presets for mainstream coding CLIs (`claude`, `codex`,
//! `gemini`, and `opencode`), `agent-registry.toml` overrides, and POSIX
//! shell-quoted command tokenization via `shlex`.

use crate::application::agent::registry::AgentRegistry;
use serde::{Deserialize, Serialize};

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
}

/// Built-in catalog of mainstream coding agent presets.
pub const BUILTIN_PRESETS: &[AgentPreset] = &[
    AgentPreset {
        name: "claude",
        binary: "claude",
        args_template: &["-p", "{task}"],
        capabilities: &["code", "edit", "review", "test", "shell"],
    },
    AgentPreset {
        name: "codex",
        binary: "codex",
        args_template: &["exec", "{task}"],
        capabilities: &["code", "edit", "review", "test", "shell"],
    },
    AgentPreset {
        name: "gemini",
        binary: "gemini",
        args_template: &["-p", "{task}"],
        capabilities: &["code", "edit", "review", "search"],
    },
    AgentPreset {
        name: "opencode",
        binary: "opencode",
        args_template: &["run", "{task}"],
        capabilities: &["code", "edit", "review", "test", "shell"],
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

/// Resolved command, arguments, and capabilities ready for execution.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedAgentCommand {
    pub command: String,
    pub args: Vec<String>,
    pub capabilities: Vec<String>,
    pub source: ResolutionSource,
}

/// Resolves a `--agents` value in precedence order:
/// 1. User overrides in `agent-registry.toml`
/// 2. Built-in presets (`claude`, `codex`, `gemini`, `opencode`)
/// 3. POSIX shell-quoted tokenization (`shlex`) for raw commands
pub fn resolve_agent_command(
    raw_spec: &str,
    task: &str,
    registry: Option<&AgentRegistry>,
) -> Result<ResolvedAgentCommand, String> {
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
                capabilities,
                source: ResolutionSource::RegistryOverride,
            });
        }
    }

    // 2. Built-in preset second
    if let Some(preset) = builtin {
        let args = expand_static_templates(preset.args_template, task);
        let capabilities = preset
            .capabilities
            .iter()
            .map(|s| (*s).to_string())
            .collect();

        return Ok(ResolvedAgentCommand {
            command: preset.binary.to_string(),
            args,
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_all_builtin_presets_with_single_task_argument() {
        let task = "Fix login timeout with spaces and 'quotes'";

        let claude = resolve_agent_command("claude", task, None).unwrap();
        assert_eq!(claude.source, ResolutionSource::BuiltinPreset);
        assert_eq!(claude.command, "claude");
        assert_eq!(claude.args, vec!["-p", task]);
        assert!(!claude.capabilities.is_empty());

        let codex = resolve_agent_command("codex", task, None).unwrap();
        assert_eq!(codex.command, "codex");
        assert_eq!(codex.args, vec!["exec", task]);

        let gemini = resolve_agent_command("gemini", task, None).unwrap();
        assert_eq!(gemini.command, "gemini");
        assert_eq!(gemini.args, vec!["-p", task]);

        let opencode = resolve_agent_command("opencode", task, None).unwrap();
        assert_eq!(opencode.command, "opencode");
        assert_eq!(opencode.args, vec!["run", task]);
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

[providers]
"#;
        let registry = AgentRegistry::from_toml(toml).unwrap();
        let resolved = resolve_agent_command("claude", "refactor auth", Some(&registry)).unwrap();

        assert_eq!(resolved.source, ResolutionSource::RegistryOverride);
        assert_eq!(resolved.command, "/opt/bin/claude-custom");
        assert_eq!(
            resolved.args,
            vec!["--model", "sonnet", "-p", "refactor auth"]
        );
        assert_eq!(resolved.capabilities, vec!["custom-cap"]);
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
        let resolved = resolve_agent_command("codex", "write tests", Some(&registry)).unwrap();

        assert_eq!(resolved.source, ResolutionSource::RegistryOverride);
        assert_eq!(resolved.command, "/usr/local/bin/codex-nightly");
        assert_eq!(resolved.args, vec!["exec", "write tests"]);
        assert!(!resolved.capabilities.is_empty());
    }

    #[test]
    fn raw_command_preserves_quoted_arguments_and_rejects_unmatched_quotes() {
        let resolved = resolve_agent_command(
            r#"my-agent --prompt "fix auth timeout" --tag 'v1 2'"#,
            "ignored task",
            None,
        )
        .unwrap();

        assert_eq!(resolved.source, ResolutionSource::RawCommand);
        assert_eq!(resolved.command, "my-agent");
        assert_eq!(
            resolved.args,
            vec!["--prompt", "fix auth timeout", "--tag", "v1 2"]
        );

        let err = resolve_agent_command(r#"my-agent --prompt "unclosed quote"#, "task", None)
            .unwrap_err();
        assert!(
            err.contains("unclosed quote"),
            "expected clear unmatched-quote error, got: {err}"
        );

        let empty_err = resolve_agent_command("   ", "task", None).unwrap_err();
        assert!(empty_err.contains("empty"));
    }
}
