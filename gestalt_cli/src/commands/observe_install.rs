use std::path::Path;

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct InstallHooksResult {
    pub installed: Vec<String>,
    pub skipped: Vec<String>,
    pub dry_run: bool,
}

fn hook_command_for(agent: &str) -> String {
    format!("gestalt bus post --agent {agent} --type telemetry")
}

pub fn install_hooks(dry_run: bool) -> Result<InstallHooksResult, Box<dyn std::error::Error>> {
    let home = home::home_dir().ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::NotFound,
            "Could not determine user home directory",
        )
    })?;
    install_hooks_in(&home, dry_run)
}

pub fn install_hooks_in(
    home: &Path,
    dry_run: bool,
) -> Result<InstallHooksResult, Box<dyn std::error::Error>> {
    let mut installed = Vec::new();
    let mut skipped = Vec::new();

    // 1. Claude
    let claude_dir = home.join(".claude");
    if claude_dir.exists() {
        if !dry_run {
            let hook_cmd = hook_command_for("claude");
            match crate::observe::injectors::claude_hook::inject_claude_hook(&claude_dir, &hook_cmd)
            {
                Ok(_) => installed.push("claude".to_string()),
                Err(e) => skipped.push(format!("claude: {}", e)),
            }
        } else {
            installed.push("claude (dry-run)".to_string());
        }
    } else {
        skipped.push("claude: directory not found".to_string());
    }

    // 2. OpenCode
    let opencode_dir = home.join(".config").join("opencode");
    if opencode_dir.exists() {
        if !dry_run {
            let hook_cmd = hook_command_for("opencode");
            match crate::observe::injectors::opencode_hook::inject_opencode_hook(
                &opencode_dir,
                &hook_cmd,
            ) {
                Ok(_) => installed.push("opencode".to_string()),
                Err(e) => skipped.push(format!("opencode: {}", e)),
            }
        } else {
            installed.push("opencode (dry-run)".to_string());
        }
    } else {
        skipped.push("opencode: directory not found".to_string());
    }

    // 3. Hermes
    let hermes_dir = home.join(".hermes");
    if hermes_dir.exists() {
        if !dry_run {
            let hook_cmd = hook_command_for("hermes");
            match crate::observe::injectors::hermes_agy::hermes_hook::inject_hermes_hooks(
                &hermes_dir,
                &hook_cmd,
            ) {
                Ok(_) => installed.push("hermes".to_string()),
                Err(e) => skipped.push(format!("hermes: {}", e)),
            }
        } else {
            installed.push("hermes (dry-run)".to_string());
        }
    } else {
        skipped.push("hermes: directory not found".to_string());
    }

    // 4. AgY
    let agy_dir = home.join(".gemini").join("antigravity");
    if agy_dir.exists() {
        if !dry_run {
            let hook_cmd = hook_command_for("agy");
            match crate::observe::injectors::hermes_agy::agy_hook::inject_agy_hooks(
                &agy_dir, &hook_cmd,
            ) {
                Ok(_) => installed.push("agy".to_string()),
                Err(e) => skipped.push(format!("agy: {}", e)),
            }
        } else {
            installed.push("agy (dry-run)".to_string());
        }
    } else {
        skipped.push("agy: directory not found".to_string());
    }

    Ok(InstallHooksResult {
        installed,
        skipped,
        dry_run,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Value};
    use std::fs;
    use tempfile::tempdir;

    fn create_all_agent_dirs(home: &Path) {
        fs::create_dir_all(home.join(".claude")).unwrap();
        fs::create_dir_all(home.join(".config").join("opencode")).unwrap();
        fs::create_dir_all(home.join(".hermes")).unwrap();
        fs::create_dir_all(home.join(".gemini").join("antigravity")).unwrap();
    }

    #[test]
    fn test_install_hooks_dry_run() {
        let res = install_hooks(true).expect("dry run should always succeed");
        assert!(res.dry_run);
    }

    #[test]
    fn test_install_hooks_in_empty_home() {
        let home = tempdir().unwrap();
        let res = install_hooks_in(home.path(), false).unwrap();

        assert!(!res.dry_run);
        assert!(res.installed.is_empty());
        assert_eq!(
            res.skipped,
            vec![
                "claude: directory not found",
                "opencode: directory not found",
                "hermes: directory not found",
                "agy: directory not found",
            ]
        );
    }

    #[test]
    fn test_install_hooks_in_dry_run_populated() {
        let home = tempdir().unwrap();
        create_all_agent_dirs(home.path());

        let res = install_hooks_in(home.path(), true).unwrap();

        assert!(res.dry_run);
        assert_eq!(
            res.installed,
            vec![
                "claude (dry-run)",
                "opencode (dry-run)",
                "hermes (dry-run)",
                "agy (dry-run)",
            ]
        );
        assert!(res.skipped.is_empty());
        assert!(!home.path().join(".claude").join("settings.json").exists());
        assert!(!home
            .path()
            .join(".config")
            .join("opencode")
            .join("hooks.json")
            .exists());
        assert!(!home.path().join(".hermes").join("hooks.json").exists());
        assert!(!home
            .path()
            .join(".gemini")
            .join("antigravity")
            .join("config.json")
            .exists());
    }

    #[test]
    fn test_install_hooks_in_writes_literal_agent_hooks() {
        let home = tempdir().unwrap();
        create_all_agent_dirs(home.path());

        let res = install_hooks_in(home.path(), false).unwrap();

        assert!(!res.dry_run);
        assert_eq!(res.installed, vec!["claude", "opencode", "hermes", "agy"]);
        assert!(res.skipped.is_empty());

        let expected_files = [
            (
                home.path().join(".claude").join("settings.json"),
                "gestalt bus post --agent claude --type telemetry",
            ),
            (
                home.path()
                    .join(".config")
                    .join("opencode")
                    .join("hooks.json"),
                "gestalt bus post --agent opencode --type telemetry",
            ),
            (
                home.path().join(".hermes").join("hooks.json"),
                "gestalt bus post --agent hermes --type telemetry",
            ),
            (
                home.path()
                    .join(".gemini")
                    .join("antigravity")
                    .join("config.json"),
                "gestalt bus post --agent agy --type telemetry",
            ),
        ];

        for (path, expected_cmd) in expected_files {
            let content = fs::read_to_string(&path).unwrap();
            assert!(
                content.contains(expected_cmd),
                "{} missing expected literal command {}",
                path.display(),
                expected_cmd
            );
            assert!(
                !content.contains("$AGENT"),
                "{} should not contain $AGENT",
                path.display()
            );
        }
    }

    #[test]
    fn test_install_hooks_in_idempotent() {
        let home = tempdir().unwrap();
        create_all_agent_dirs(home.path());

        let first = install_hooks_in(home.path(), false).unwrap();
        let second = install_hooks_in(home.path(), false).unwrap();

        assert_eq!(first.installed, vec!["claude", "opencode", "hermes", "agy"]);
        assert_eq!(
            second.installed,
            vec!["claude", "opencode", "hermes", "agy"]
        );

        let claude: Value = serde_json::from_str(
            &fs::read_to_string(home.path().join(".claude").join("settings.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(
            claude["hooks"]["post_run"].as_array().unwrap(),
            &vec![json!("gestalt bus post --agent claude --type telemetry")]
        );

        let opencode: Value = serde_json::from_str(
            &fs::read_to_string(
                home.path()
                    .join(".config")
                    .join("opencode")
                    .join("hooks.json"),
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(
            opencode["hooks"].as_array().unwrap(),
            &vec![json!("gestalt bus post --agent opencode --type telemetry")]
        );

        let hermes: Value = serde_json::from_str(
            &fs::read_to_string(home.path().join(".hermes").join("hooks.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(
            hermes["hooks"]["session_start"].as_array().unwrap(),
            &vec![json!("gestalt bus post --agent hermes --type telemetry")]
        );
        assert_eq!(
            hermes["hooks"]["session_stop"].as_array().unwrap(),
            &vec![json!("gestalt bus post --agent hermes --type telemetry")]
        );

        let agy: Value = serde_json::from_str(
            &fs::read_to_string(
                home.path()
                    .join(".gemini")
                    .join("antigravity")
                    .join("config.json"),
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(
            agy["lifecycle_hooks"]["on_start"].as_array().unwrap(),
            &vec![json!("gestalt bus post --agent agy --type telemetry")]
        );
        assert_eq!(
            agy["lifecycle_hooks"]["on_stop"].as_array().unwrap(),
            &vec![json!("gestalt bus post --agent agy --type telemetry")]
        );
    }

    #[test]
    fn test_install_hooks_in_merges_with_legacy_dollar_agent_configs() {
        let home = tempdir().unwrap();
        create_all_agent_dirs(home.path());

        let legacy_cmd = "gestalt bus post --agent $AGENT --type telemetry";

        fs::write(
            home.path().join(".claude").join("settings.json"),
            json!({ "hooks": { "post_run": [legacy_cmd] } }).to_string(),
        )
        .unwrap();
        fs::write(
            home.path()
                .join(".config")
                .join("opencode")
                .join("hooks.json"),
            json!({ "hooks": [legacy_cmd] }).to_string(),
        )
        .unwrap();
        fs::write(
            home.path().join(".hermes").join("hooks.json"),
            json!({ "hooks": { "session_start": [legacy_cmd], "session_stop": [legacy_cmd] } })
                .to_string(),
        )
        .unwrap();
        fs::write(
            home.path()
                .join(".gemini")
                .join("antigravity")
                .join("config.json"),
            json!({ "lifecycle_hooks": { "on_start": [legacy_cmd], "on_stop": [legacy_cmd] } })
                .to_string(),
        )
        .unwrap();

        let res = install_hooks_in(home.path(), false).unwrap();
        assert_eq!(res.installed, vec!["claude", "opencode", "hermes", "agy"]);
        assert!(res.skipped.is_empty());

        let claude: Value = serde_json::from_str(
            &fs::read_to_string(home.path().join(".claude").join("settings.json")).unwrap(),
        )
        .unwrap();
        assert!(claude["hooks"]["post_run"]
            .as_array()
            .unwrap()
            .contains(&json!("gestalt bus post --agent claude --type telemetry")));

        let opencode: Value = serde_json::from_str(
            &fs::read_to_string(
                home.path()
                    .join(".config")
                    .join("opencode")
                    .join("hooks.json"),
            )
            .unwrap(),
        )
        .unwrap();
        assert!(opencode["hooks"]
            .as_array()
            .unwrap()
            .contains(&json!("gestalt bus post --agent opencode --type telemetry")));

        let hermes: Value = serde_json::from_str(
            &fs::read_to_string(home.path().join(".hermes").join("hooks.json")).unwrap(),
        )
        .unwrap();
        assert!(hermes["hooks"]["session_start"]
            .as_array()
            .unwrap()
            .contains(&json!("gestalt bus post --agent hermes --type telemetry")));
        assert!(hermes["hooks"]["session_stop"]
            .as_array()
            .unwrap()
            .contains(&json!("gestalt bus post --agent hermes --type telemetry")));

        let agy: Value = serde_json::from_str(
            &fs::read_to_string(
                home.path()
                    .join(".gemini")
                    .join("antigravity")
                    .join("config.json"),
            )
            .unwrap(),
        )
        .unwrap();
        assert!(agy["lifecycle_hooks"]["on_start"]
            .as_array()
            .unwrap()
            .contains(&json!("gestalt bus post --agent agy --type telemetry")));
        assert!(agy["lifecycle_hooks"]["on_stop"]
            .as_array()
            .unwrap()
            .contains(&json!("gestalt bus post --agent agy --type telemetry")));
    }
}
