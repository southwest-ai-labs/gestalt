//! Pure, stdlib-only `PATH` and `PATHEXT` binary resolver.

use std::ffi::OsStr;
use std::fmt;
use std::path::{Path, PathBuf};

/// Default Windows `PATHEXT` extensions used when `PATHEXT` is unset or empty.
pub const DEFAULT_WINDOWS_PATHEXT: &[&str] = &[".COM", ".EXE", ".BAT", ".CMD"];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlatformMode {
    Unix,
    Windows,
}

impl PlatformMode {
    pub const fn current() -> Self {
        if cfg!(windows) {
            Self::Windows
        } else {
            Self::Unix
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BinaryNotFoundError {
    pub binary: String,
    pub searched_dirs: Vec<PathBuf>,
    pub platform: PlatformMode,
}

impl fmt::Display for BinaryNotFoundError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let checked = if self.searched_dirs.is_empty() {
            "no PATH directories configured".to_string()
        } else {
            let shown: Vec<_> = self
                .searched_dirs
                .iter()
                .take(5)
                .map(|d| d.display().to_string())
                .collect();
            let extra = self.searched_dirs.len().saturating_sub(5);
            match extra {
                0 => format!("checked: {}", shown.join(", ")),
                n => format!("checked: {}, ... +{n} more", shown.join(", ")),
            }
        };
        let hint = match self.platform {
            PlatformMode::Windows => {
                "Install it, add its directory to PATH, and ensure its extension is in PATHEXT."
            },
            PlatformMode::Unix => "Install it or add its directory to PATH.",
        };
        write!(
            f,
            "CLI `{}` not found in PATH ({checked}). {hint}",
            self.binary
        )
    }
}

impl std::error::Error for BinaryNotFoundError {}

/// Parses `PATHEXT` into normalized, dot-prefixed extensions in order.
pub fn parse_pathext(pathext: Option<&OsStr>) -> Vec<String> {
    let mut exts: Vec<String> = Vec::new();
    if let Some(raw) = pathext.and_then(OsStr::to_str) {
        for part in raw.split(';').map(str::trim) {
            if part.is_empty() || part == "." {
                continue;
            }
            let ext = if part.starts_with('.') {
                part.to_string()
            } else {
                format!(".{part}")
            };
            if !exts.iter().any(|e| e.eq_ignore_ascii_case(&ext)) {
                exts.push(ext);
            }
        }
    }
    if exts.is_empty() {
        DEFAULT_WINDOWS_PATHEXT
            .iter()
            .map(|s| (*s).into())
            .collect()
    } else {
        exts
    }
}

pub fn resolve_binary_in_dirs(
    binary: &str,
    dirs: &[PathBuf],
    pathext: Option<&OsStr>,
    platform: PlatformMode,
    require_executable: bool,
) -> Result<PathBuf, BinaryNotFoundError> {
    if !binary.is_empty() {
        let candidates = match platform {
            PlatformMode::Windows if Path::new(binary).extension().is_none() => {
                parse_pathext(pathext)
                    .into_iter()
                    .map(|e| format!("{binary}{e}"))
                    .collect()
            },
            _ => vec![binary.to_string()],
        };
        let ci = platform == PlatformMode::Windows;
        let check_exec = platform == PlatformMode::Unix && require_executable;
        for dir in dirs {
            for name in &candidates {
                if let Some(p) = find_file_in_dir(dir, name, ci) {
                    if !check_exec || is_executable(&p) {
                        return Ok(p);
                    }
                }
            }
        }
    }
    Err(BinaryNotFoundError {
        binary: binary.into(),
        searched_dirs: dirs.to_vec(),
        platform,
    })
}

pub fn resolve_binary_env(
    binary: &str,
    require_executable: bool,
) -> Result<PathBuf, BinaryNotFoundError> {
    let dirs: Vec<PathBuf> = std::env::var_os("PATH")
        .map(|r| std::env::split_paths(&r).collect())
        .unwrap_or_default();
    let pathext = std::env::var_os("PATHEXT");
    resolve_binary_in_dirs(
        binary,
        &dirs,
        pathext.as_deref(),
        PlatformMode::current(),
        require_executable,
    )
}

fn find_file_in_dir(dir: &Path, filename: &str, ci: bool) -> Option<PathBuf> {
    let exact = dir.join(filename);
    if exact.is_file() {
        return Some(exact);
    }
    if !ci {
        return None;
    }
    std::fs::read_dir(dir).ok()?.flatten().find_map(|e| {
        let hit = e
            .file_name()
            .to_str()
            .is_some_and(|s| s.eq_ignore_ascii_case(filename));
        let p = e.path();
        (hit && p.is_file()).then_some(p)
    })
}

#[cfg(unix)]
fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path).is_ok_and(|m| m.permissions().mode() & 0o111 != 0)
}

#[cfg(not(unix))]
fn is_executable(_path: &Path) -> bool {
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn resolves_windows_pathext_and_unix_binaries() {
        let dir = tempfile::tempdir().unwrap();
        let bat = dir.path().join("claude.bat");
        let cmd = dir.path().join("opencode.cmd");
        let exe = dir.path().join("opencode.exe");
        let upper = dir.path().join("Agy.CMD");
        let unix_bin = dir.path().join("hermes");
        for p in [&bat, &cmd, &exe, &upper, &unix_bin] {
            fs::write(p, b"").unwrap();
        }
        let d = vec![dir.path().to_path_buf()];
        let (w, u) = (PlatformMode::Windows, PlatformMode::Unix);
        let pe = Some(OsStr::new("CMD;.EXE;;"));

        assert_eq!(
            resolve_binary_in_dirs("claude", &d, None, w, false),
            Ok(bat)
        );
        assert_eq!(
            resolve_binary_in_dirs("opencode", &d, None, w, false),
            Ok(exe)
        );
        assert_eq!(
            resolve_binary_in_dirs("opencode", &d, pe, w, false),
            Ok(cmd)
        );
        assert_eq!(
            resolve_binary_in_dirs("agy.cmd", &d, None, w, false),
            Ok(upper)
        );
        assert!(resolve_binary_in_dirs("agy.exe", &d, None, w, false).is_err());
        assert_eq!(
            resolve_binary_in_dirs("hermes", &d, None, u, false),
            Ok(unix_bin.clone())
        );
        assert!(resolve_binary_in_dirs("claude", &d, None, u, false).is_err());

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert!(resolve_binary_in_dirs("hermes", &d, None, u, true).is_err());
            let mut perms = fs::metadata(&unix_bin).unwrap().permissions();
            perms.set_mode(0o755);
            fs::set_permissions(&unix_bin, perms).unwrap();
            assert_eq!(
                resolve_binary_in_dirs("hermes", &d, None, u, true),
                Ok(unix_bin)
            );
        }

        let err = resolve_binary_in_dirs("x", &d, None, w, false)
            .unwrap_err()
            .to_string();
        assert!(err.contains("not found in PATH") && err.contains("PATHEXT"));
        let empty = resolve_binary_in_dirs("x", &[], None, u, false)
            .unwrap_err()
            .to_string();
        assert!(empty.contains("no PATH directories configured"));
    }
}
