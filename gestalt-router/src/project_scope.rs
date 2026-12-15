//! Multi-Project Scoping aligned with Xavier namespaces (`FEAT-GT-019`).
//!
//! Canonical namespace format: `app/{app_id}/instance/{instance_id}`.

use serde::{Deserialize, Serialize};
use std::path::Path;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Hash)]
pub struct ProjectScope {
    pub app_id: String,
    pub instance_id: String,
}

impl ProjectScope {
    pub fn new(app_id: &str, instance_id: &str) -> Result<Self, String> {
        let app = sanitize_slug(app_id)?;
        let inst = sanitize_slug(instance_id)?;
        Ok(Self {
            app_id: app,
            instance_id: inst,
        })
    }

    /// Derives a safe `ProjectScope` from a repository directory path (`instance_id = "local"`).
    pub fn from_repo_path(repo_root: &Path) -> Self {
        let dir_name = repo_root
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("default");
        let app_id = sanitize_slug(dir_name).unwrap_or_else(|_| "default".to_string());
        Self {
            app_id,
            instance_id: "local".to_string(),
        }
    }

    /// Returns the Xavier-compatible namespace `app/{app_id}/instance/{instance_id}`.
    pub fn namespace(&self) -> String {
        format!("app/{}/instance/{}", self.app_id, self.instance_id)
    }

    /// Parses a namespace string `app/<app_id>/instance/<instance_id>`.
    pub fn parse_namespace(ns: &str) -> Result<Self, String> {
        let parts: Vec<&str> = ns.trim().split('/').collect();
        if parts.len() != 4 || parts[0] != "app" || parts[2] != "instance" {
            return Err(format!(
                "Invalid namespace '{ns}': expected 'app/<app_id>/instance/<instance_id>'"
            ));
        }
        Self::new(parts[1], parts[3])
    }

    pub fn matches_filter(&self, app_filter: Option<&str>, instance_filter: Option<&str>) -> bool {
        if let Some(a) = app_filter {
            if !self.app_id.eq_ignore_ascii_case(a.trim()) {
                return false;
            }
        }
        if let Some(i) = instance_filter {
            if !self.instance_id.eq_ignore_ascii_case(i.trim()) {
                return false;
            }
        }
        true
    }
}

pub fn sanitize_slug(raw: &str) -> Result<String, String> {
    let cleaned: String = raw
        .trim()
        .to_ascii_lowercase()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '-'
            }
        })
        .collect();
    let trimmed = cleaned.trim_matches('-').to_string();
    if trimmed.is_empty() {
        return Err(format!("Scope slug cannot be empty: '{raw}'"));
    }
    Ok(trimmed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrips_xavier_namespace() {
        let scope = ProjectScope::new("Gestalt Core", "wsl-main").unwrap();
        assert_eq!(scope.namespace(), "app/gestalt-core/instance/wsl-main");
        let parsed = ProjectScope::parse_namespace(&scope.namespace()).unwrap();
        assert_eq!(parsed, scope);
    }

    #[test]
    fn filters_multi_project_events() {
        let scope = ProjectScope::new("gestalt", "local").unwrap();
        assert!(scope.matches_filter(Some("gestalt"), None));
        assert!(!scope.matches_filter(Some("xavier"), None));
        assert!(scope.matches_filter(Some("gestalt"), Some("local")));
    }
}

/// Project label for bus events: `GESTALT_PROJECT` when set, otherwise the
/// namespace derived from the current directory (`app/<dir>/instance/local`).
pub fn current_project_label() -> String {
    if let Some(p) = std::env::var("GESTALT_PROJECT")
        .ok()
        .map(|p| p.trim().to_string())
        .filter(|p| !p.is_empty())
    {
        return p;
    }
    let cwd = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("default"));
    ProjectScope::from_repo_path(&cwd).namespace()
}

/// Matches a stored event `project` label against app/instance filters.
/// Namespaced labels use [`ProjectScope::matches_filter`]; legacy free-form
/// labels (e.g. `gara-g`) match the app filter case-insensitively and never
/// match an instance filter.
pub fn label_matches(label: Option<&str>, app: Option<&str>, instance: Option<&str>) -> bool {
    if app.is_none() && instance.is_none() {
        return true;
    }
    let Some(label) = label else {
        return false;
    };
    match ProjectScope::parse_namespace(label) {
        Ok(scope) => scope.matches_filter(app, instance),
        Err(_) => {
            instance.is_none() && app.is_some_and(|a| label.trim().eq_ignore_ascii_case(a.trim()))
        },
    }
}

#[cfg(test)]
mod label_tests {
    use super::*;

    #[test]
    fn label_matching_handles_namespaced_and_legacy_labels() {
        let ns = Some("app/gestalt/instance/local");
        assert!(label_matches(ns, Some("gestalt"), None));
        assert!(label_matches(ns, Some("gestalt"), Some("local")));
        assert!(!label_matches(ns, Some("xavier"), None));
        assert!(label_matches(Some("gara-g"), Some("GARA-G"), None));
        assert!(!label_matches(
            Some("gara-g"),
            Some("gara-g"),
            Some("local")
        ));
        assert!(!label_matches(None, Some("gestalt"), None));
        assert!(label_matches(None, None, None));
    }
}
