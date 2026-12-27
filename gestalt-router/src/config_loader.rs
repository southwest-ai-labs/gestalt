//! Shared crate-private TOML configuration loaders for `.gestalt/<name>.toml`.

use serde::de::DeserializeOwned;
use std::fs;
use std::path::Path;

/// Loads and deserializes `<repo_root>/.gestalt/<file_name>`.
///
/// Returns `Ok(None)` when the file does not exist.
pub(crate) fn load_optional_gestalt_toml<T: DeserializeOwned>(
    repo_root: &Path,
    file_name: &str,
) -> Result<Option<T>, String> {
    let path = repo_root.join(".gestalt").join(file_name);
    if !path.exists() {
        return Ok(None);
    }
    let raw =
        fs::read_to_string(&path).map_err(|e| format!("Failed reading {}: {e}", path.display()))?;
    let parsed =
        toml::from_str(&raw).map_err(|e| format!("Invalid TOML in {}: {e}", path.display()))?;
    Ok(Some(parsed))
}

/// Loads and deserializes `<repo_root>/.gestalt/<file_name>`, returning
/// `T::default()` when the file does not exist.
pub(crate) fn load_gestalt_toml_or_default<T: DeserializeOwned + Default>(
    repo_root: &Path,
    file_name: &str,
) -> Result<T, String> {
    Ok(load_optional_gestalt_toml(repo_root, file_name)?.unwrap_or_default())
}

/// Decodes UTF-8 bytes and deserializes TOML for callers that perform
/// specialized file-reading (such as symlink/containment verification).
pub(crate) fn parse_gestalt_toml_bytes<T: DeserializeOwned>(
    raw_bytes: &[u8],
    display_name: &str,
) -> Result<T, String> {
    let raw = std::str::from_utf8(raw_bytes)
        .map_err(|e| format!("Invalid UTF-8 in {display_name}: {e}"))?;
    toml::from_str(raw).map_err(|e| format!("Invalid TOML in {display_name}: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde::Deserialize;
    use std::path::PathBuf;

    #[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
    struct SampleConfig {
        #[serde(default = "default_name")]
        name: String,
        #[serde(default)]
        enabled: bool,
    }

    fn default_name() -> String {
        "default-name".to_string()
    }

    impl Default for SampleConfig {
        fn default() -> Self {
            Self {
                name: default_name(),
                enabled: false,
            }
        }
    }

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
    fn missing_file_returns_none_and_default() {
        let dir = TestDir::new("gestalt_cfg_missing");
        let opt = load_optional_gestalt_toml::<SampleConfig>(&dir.path, "sample.toml").unwrap();
        assert_eq!(opt, None);

        let cfg = load_gestalt_toml_or_default::<SampleConfig>(&dir.path, "sample.toml").unwrap();
        assert_eq!(cfg, SampleConfig::default());
    }

    #[test]
    fn valid_toml_parses_for_both_helpers() {
        let dir = TestDir::new("gestalt_cfg_valid");
        fs::create_dir_all(dir.path.join(".gestalt")).unwrap();
        fs::write(
            dir.path.join(".gestalt").join("sample.toml"),
            "name = \"custom\"\nenabled = true\n",
        )
        .unwrap();

        let expected = SampleConfig {
            name: "custom".to_string(),
            enabled: true,
        };

        let opt = load_optional_gestalt_toml::<SampleConfig>(&dir.path, "sample.toml").unwrap();
        assert_eq!(opt, Some(expected.clone()));

        let cfg = load_gestalt_toml_or_default::<SampleConfig>(&dir.path, "sample.toml").unwrap();
        assert_eq!(cfg, expected);
    }

    #[test]
    fn unreadable_path_returns_failed_reading_error() {
        let dir = TestDir::new("gestalt_cfg_unreadable");
        let cfg_path = dir.path.join(".gestalt").join("sample.toml");
        // Create a directory at the config file path so fs::read_to_string fails reliably across platforms/users.
        fs::create_dir_all(&cfg_path).unwrap();

        let err = load_optional_gestalt_toml::<SampleConfig>(&dir.path, "sample.toml").unwrap_err();
        let expected_prefix = format!("Failed reading {}:", cfg_path.display());
        assert!(
            err.starts_with(&expected_prefix),
            "expected error starting with '{expected_prefix}', got '{err}'"
        );

        let err_default =
            load_gestalt_toml_or_default::<SampleConfig>(&dir.path, "sample.toml").unwrap_err();
        assert!(
            err_default.starts_with(&expected_prefix),
            "expected error starting with '{expected_prefix}', got '{err_default}'"
        );
    }

    #[test]
    fn invalid_toml_returns_invalid_toml_error() {
        let dir = TestDir::new("gestalt_cfg_invalid");
        fs::create_dir_all(dir.path.join(".gestalt")).unwrap();
        let cfg_path = dir.path.join(".gestalt").join("sample.toml");
        fs::write(&cfg_path, "name = [unterminated\n").unwrap();

        let err = load_optional_gestalt_toml::<SampleConfig>(&dir.path, "sample.toml").unwrap_err();
        let expected_prefix = format!("Invalid TOML in {}:", cfg_path.display());
        assert!(
            err.starts_with(&expected_prefix),
            "expected error starting with '{expected_prefix}', got '{err}'"
        );

        let err_default =
            load_gestalt_toml_or_default::<SampleConfig>(&dir.path, "sample.toml").unwrap_err();
        assert!(
            err_default.starts_with(&expected_prefix),
            "expected error starting with '{expected_prefix}', got '{err_default}'"
        );
    }

    #[test]
    fn parse_bytes_handles_valid_invalid_utf8_and_invalid_toml() {
        let parsed: SampleConfig = parse_gestalt_toml_bytes(
            b"name = \"bytes\"\nenabled = true\n",
            ".gestalt/sample.toml",
        )
        .unwrap();
        assert_eq!(
            parsed,
            SampleConfig {
                name: "bytes".to_string(),
                enabled: true,
            }
        );

        let utf8_err =
            parse_gestalt_toml_bytes::<SampleConfig>(&[0xff, 0xfe], ".gestalt/sample.toml")
                .unwrap_err();
        assert!(
            utf8_err.starts_with("Invalid UTF-8 in .gestalt/sample.toml:"),
            "unexpected utf8 error: {utf8_err}"
        );

        let toml_err = parse_gestalt_toml_bytes::<SampleConfig>(
            b"enabled = \"not-a-bool\"",
            ".gestalt/sample.toml",
        )
        .unwrap_err();
        assert!(
            toml_err.starts_with("Invalid TOML in .gestalt/sample.toml:"),
            "unexpected toml error: {toml_err}"
        );
    }
}
