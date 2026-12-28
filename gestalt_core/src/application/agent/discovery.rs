use std::env;
use std::ffi::OsStr;
use std::path::PathBuf;
use std::process::Command;

use crate::binary::{resolve_binary_in_dirs, PlatformMode};
use crate::domain::capabilities::ProviderCapabilities;

#[derive(Debug, Clone, PartialEq)]
pub struct DiscoveredAgent {
    pub name: String,
    pub version: String,
    pub binary_path: PathBuf,
    pub capabilities: ProviderCapabilities,
}

/// Discovers installed agent CLIs across `PATH` (respecting `PATHEXT` on Windows).
pub fn discover_installed_clis() -> Vec<DiscoveredAgent> {
    let dirs: Vec<PathBuf> = env::var_os("PATH")
        .map(|p| env::split_paths(&p).collect())
        .unwrap_or_default();
    let pathext = env::var_os("PATHEXT");
    discover_installed_clis_with(&dirs, pathext.as_deref(), PlatformMode::current())
}

pub fn discover_installed_clis_with(
    directories: &[PathBuf],
    pathext: Option<&OsStr>,
    platform: PlatformMode,
) -> Vec<DiscoveredAgent> {
    let mut discovered = Vec::new();
    for cli in ["claude", "opencode", "agy", "hermes", "wrangler"] {
        let Ok(exe_path) = resolve_binary_in_dirs(cli, directories, pathext, platform, true) else {
            continue;
        };

        let version = match Command::new(&exe_path).arg("--version").output() {
            Ok(output) if output.status.success() => {
                String::from_utf8_lossy(&output.stdout).trim().to_string()
            },
            _ => "unknown".to_string(),
        };

        let capabilities = match cli {
            "claude" => ProviderCapabilities::claude(),
            "opencode" => ProviderCapabilities::opencode(),
            "agy" => ProviderCapabilities::agy(),
            "wrangler" => ProviderCapabilities::wrangler(),
            _ => ProviderCapabilities::default(),
        };

        discovered.push(DiscoveredAgent {
            name: cli.to_string(),
            version,
            binary_path: exe_path,
            capabilities,
        });
    }

    discovered
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn discovers_windows_pathext_clis_and_deduplicates() {
        let (first, second) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let claude = first.path().join("claude.cmd");
        let opencode = second.path().join("opencode.exe");
        std::fs::write(&claude, b"").unwrap();
        std::fs::write(&opencode, b"").unwrap();
        std::fs::write(second.path().join("claude.exe"), b"").unwrap();
        let dirs = vec![first.path().to_path_buf(), second.path().to_path_buf()];
        let found = discover_installed_clis_with(&dirs, None, PlatformMode::Windows);
        assert_eq!(found.len(), 2);
        assert_eq!(
            found
                .iter()
                .find(|a| a.name == "claude")
                .unwrap()
                .binary_path,
            claude
        );
        assert_eq!(
            found
                .iter()
                .find(|a| a.name == "opencode")
                .unwrap()
                .binary_path,
            opencode
        );
    }
}
