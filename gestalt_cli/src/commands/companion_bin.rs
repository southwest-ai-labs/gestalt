use std::ffi::OsStr;
use std::path::{Path, PathBuf};

pub struct CompanionBinarySpec<'a> {
    pub base_name: &'a str,
    pub env_var: &'a str,
}
pub const GESTALT_MCP_SPEC: CompanionBinarySpec<'static> = CompanionBinarySpec {
    base_name: "gestalt_mcp",
    env_var: "GESTALT_MCP_BIN",
};
pub const GESTALT_ACP_SPEC: CompanionBinarySpec<'static> = CompanionBinarySpec {
    base_name: "gestalt_acp",
    env_var: "GESTALT_ACP_BIN",
};
#[derive(Default)]
pub struct LookupEnv<'a> {
    pub current_exe: Option<&'a Path>,
    pub env_bin: Option<&'a Path>,
    pub path_var: Option<&'a OsStr>,
    pub pathext_var: Option<&'a OsStr>,
    pub is_windows: bool,
}

/// Resolve a companion binary via env override, sibling of `current_exe`, or `PATH`/`PATHEXT`.
pub fn resolve_companion_binary(spec: &CompanionBinarySpec<'_>) -> anyhow::Result<PathBuf> {
    let exe = std::env::current_exe().ok();
    let env_bin = std::env::var_os(spec.env_var)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from);
    let (path_var, pathext_var) = (std::env::var_os("PATH"), std::env::var_os("PATHEXT"));
    resolve_companion_binary_with_env(
        spec,
        &LookupEnv {
            current_exe: exe.as_deref(),
            env_bin: env_bin.as_deref(),
            path_var: path_var.as_deref(),
            pathext_var: pathext_var.as_deref(),
            is_windows: cfg!(windows),
        },
    )
}

pub fn resolve_companion_binary_with_env(
    spec: &CompanionBinarySpec<'_>,
    env: &LookupEnv<'_>,
) -> anyhow::Result<PathBuf> {
    if let Some(p) = env.env_bin {
        let (ev, d) = (spec.env_var, p.display());
        anyhow::ensure!(p.is_absolute(), "{ev} must be an absolute path, got: {d}");
        anyhow::ensure!(p.is_file(), "{ev} points to non-existent file: {d}");
        return Ok(p.to_path_buf());
    }

    let primary = if env.is_windows && !spec.base_name.to_ascii_lowercase().ends_with(".exe") {
        format!("{}.exe", spec.base_name)
    } else {
        spec.base_name.to_string()
    };

    if let Some(cand) = env
        .current_exe
        .and_then(Path::parent)
        .map(|d| d.join(&primary))
    {
        if cand.is_file() {
            return Ok(cand);
        }
    }

    if let Some(path_var) = env.path_var {
        let cands = path_candidates(spec.base_name, env.pathext_var, env.is_windows);
        for dir in std::env::split_paths(path_var).filter(|d| !d.as_os_str().is_empty()) {
            if let Some(found) = cands.iter().map(|n| dir.join(n)).find(|p| p.is_file()) {
                return Ok(found);
            }
        }
    }

    let sibling = env
        .current_exe
        .and_then(|p| p.parent().map(|d| d.join(&primary)))
        .map(|p| p.display().to_string())
        .unwrap_or_else(|| primary.clone());
    anyhow::bail!(
        "Failed to resolve {primary} binary: sibling '{sibling}' does not exist, \
         '{primary}' was not found on PATH, and {ev} is unset. Re-run scripts/deploy-local.sh \
         (Unix/WSL) or scripts/deploy-local.ps1 (Windows) to install companion binaries, or set {ev} to an absolute path.",
        ev = spec.env_var,
    )
}

fn path_candidates(base: &str, pathext: Option<&OsStr>, is_windows: bool) -> Vec<String> {
    let lower = base.to_ascii_lowercase();
    if !is_windows
        || [".exe", ".cmd", ".bat", ".com"]
            .iter()
            .any(|e| lower.ends_with(e))
    {
        return vec![base.to_string()];
    }
    let raw = pathext
        .and_then(OsStr::to_str)
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(".COM;.EXE;.BAT;.CMD");
    let mut names = Vec::new();
    for ext in raw.split(';').map(str::trim).filter(|s| !s.is_empty()) {
        let dot = format!(".{}", ext.trim_start_matches('.'));
        for c in [
            format!("{base}{dot}"),
            format!("{base}{}", dot.to_ascii_lowercase()),
        ] {
            if !names.contains(&c) {
                names.push(c);
            }
        }
    }
    let exe = format!("{base}.exe");
    if !names.contains(&exe) {
        names.push(exe);
    }
    names
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsString;
    use std::fs::File;
    use tempfile::tempdir;

    fn run(
        current_exe: Option<&Path>,
        env_bin: Option<&Path>,
        path_var: Option<&OsStr>,
        pathext_var: Option<&OsStr>,
        is_windows: bool,
    ) -> anyhow::Result<PathBuf> {
        let env = LookupEnv {
            current_exe,
            env_bin,
            path_var,
            pathext_var,
            is_windows,
        };
        resolve_companion_binary_with_env(&GESTALT_MCP_SPEC, &env)
    }

    #[test]
    fn test_resolve_mcp_sibling_env_path_and_errors() {
        let dir = tempdir().unwrap();
        let (exe, mcp) = (dir.path().join("gestalt"), dir.path().join("gestalt_mcp"));
        let (wexe, wmcp) = (
            dir.path().join("gestalt.exe"),
            dir.path().join("gestalt_mcp.exe"),
        );
        let custom = dir.path().join("custom_mcp");
        for f in [&exe, &mcp, &wexe, &wmcp, &custom] {
            File::create(f).unwrap();
        }
        assert_eq!(run(Some(&exe), None, None, None, false).unwrap(), mcp);
        assert_eq!(run(Some(&wexe), None, None, None, true).unwrap(), wmcp);
        assert_eq!(
            run(Some(&exe), Some(&custom), None, None, false).unwrap(),
            custom
        );
        let rel = run(None, Some(Path::new("rel/gestalt_mcp")), None, None, false).unwrap_err();
        assert!(rel.to_string().contains("GESTALT_MCP_BIN"));
        assert!(rel.to_string().contains("must be an absolute path"));

        let empty = tempdir().unwrap();
        let (no_exe, no_wexe) = (
            empty.path().join("gestalt"),
            empty.path().join("gestalt.exe"),
        );
        let pdir = tempdir().unwrap();
        let (ub, wb) = (
            pdir.path().join("gestalt_mcp"),
            pdir.path().join("gestalt_mcp.cmd"),
        );
        File::create(&ub).unwrap();
        File::create(&wb).unwrap();
        let joined = std::env::join_paths([pdir.path()]).unwrap();
        let pe = OsString::from(".EXE;.CMD");
        assert_eq!(
            run(Some(&no_exe), None, Some(&joined), None, false).unwrap(),
            ub
        );
        assert_eq!(
            run(Some(&no_wexe), None, Some(&joined), Some(&pe), true).unwrap(),
            wb
        );

        let ep = tempdir().unwrap();
        let ej = std::env::join_paths([ep.path()]).unwrap();
        let miss = run(Some(&no_exe), None, Some(&ej), None, false)
            .unwrap_err()
            .to_string();
        assert!(miss.contains("Failed to resolve gestalt_mcp") && miss.contains("GESTALT_MCP_BIN"));
        assert!(miss.contains(&empty.path().join("gestalt_mcp").display().to_string()));
        assert!(miss.contains("deploy-local"));
    }
}
