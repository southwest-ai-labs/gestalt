#![allow(dead_code)]

pub mod artifact_ingest;
pub mod inject;
pub mod injectors;
pub mod orca_bridge;
pub mod proc_monitor;

use gestalt_core::binary::{resolve_binary_in_dirs, PlatformMode};
use std::ffi::OsString;
use std::path::PathBuf;

#[derive(Debug, Clone, serde::Serialize)]
pub struct DiscoveryResults {
    pub path_agents: Vec<PathBuf>,
    pub config_dirs: Vec<PathBuf>,
    pub orca_hooks: Vec<PathBuf>,
}

pub fn discover_agents() -> Result<DiscoveryResults, String> {
    discover_agents_with_platform(
        std::env::var_os("PATH"),
        std::env::var_os("PATHEXT"),
        home::home_dir(),
        PlatformMode::current(),
    )
}

/// Testable core of [`discover_agents`]: takes the `PATH` value and home
/// directory as explicit arguments instead of reading process-global state.
///
/// Rationale: unit tests in the same binary run in parallel threads sharing
/// one global environment. The old tests called `std::env::set_var("PATH",…)`
/// here, which raced with `tests::test_adapter_*` in `main.rs` that spawn
/// `echo`/`sleep` via `PATH` lookup → "No such file or directory" flakes.
/// Keeping discovery a pure function of its inputs removes the mutation at
/// the root, so no cross-module lock or test serialization is needed.
pub fn discover_agents_with(
    path_var: Option<OsString>,
    home: Option<PathBuf>,
) -> Result<DiscoveryResults, String> {
    discover_agents_with_platform(
        path_var,
        std::env::var_os("PATHEXT"),
        home,
        PlatformMode::current(),
    )
}

/// Platform-parameterized core of [`discover_agents`] accepting explicit
/// `PATH`, `PATHEXT`, home directory, and [`PlatformMode`].
pub fn discover_agents_with_platform(
    path_var: Option<OsString>,
    pathext_var: Option<OsString>,
    home: Option<PathBuf>,
    platform: PlatformMode,
) -> Result<DiscoveryResults, String> {
    // Walk PATH directories via the shared cross-platform binary resolver
    let target_binaries = [
        "agy", "kimi", "opencode", "hermes", "gestalt", "claude", "codex", "orca", "jules", "agent",
    ];

    let directories: Vec<PathBuf> = path_var
        .as_ref()
        .map(|raw| std::env::split_paths(raw).collect())
        .unwrap_or_default();

    let mut path_agents = Vec::new();
    for binary_name in target_binaries {
        if let Ok(binary_path) = resolve_binary_in_dirs(
            binary_name,
            &directories,
            pathext_var.as_deref(),
            platform,
            false,
        ) {
            if !path_agents.contains(&binary_path) {
                path_agents.push(binary_path);
            }
        }
    }

    // Walk known config dirs
    let known_config_paths = [
        ".config/opencode",
        ".codex",
        ".claude",
        ".kimi",
        ".hermes",
        ".config/orca",
        ".config/agy",
        ".gestalt",
        ".config/gestalt",
    ];

    let mut config_dirs = Vec::new();
    if let Some(home) = &home {
        for rel_path in &known_config_paths {
            let full_path = home.join(rel_path);
            if full_path.is_dir() {
                config_dirs.push(full_path);
            }
        }
    }

    // Walk Orca hooks
    let mut orca_hooks = Vec::new();
    if let Some(home) = &home {
        let hooks_dir = home.join(".orca/agent-hooks");
        if hooks_dir.is_dir() {
            if let Ok(entries) = std::fs::read_dir(hooks_dir) {
                for entry in entries.flatten() {
                    if entry.file_type().map(|t| t.is_file()).unwrap_or(false) {
                        orca_hooks.push(entry.path());
                    }
                }
            }
        }
    }

    Ok(DiscoveryResults {
        path_agents,
        config_dirs,
        orca_hooks,
    })
}

/// Observation daemon loop that stops as soon as `shutdown` is triggered.
///
/// The tick sleep is part of the `select!`, so `Ctrl+C` during a 5s nap
/// returns immediately instead of after the tick.
pub async fn run_daemon_loop_until(
    shutdown: Option<&crate::shutdown::ShutdownCoordinator>,
) -> Result<(), String> {
    let monitor = proc_monitor::ProcMonitor::new(Vec::new());
    run_daemon_loop_with_monitor(monitor, shutdown).await
}

/// Testable core of [`run_daemon_loop_until`] that accepts an explicit
/// [`proc_monitor::ProcMonitor`].
///
/// Fails fast before printing the startup banner or entering the tick loop if
/// procfs is unavailable.
pub async fn run_daemon_loop_with_monitor(
    mut monitor: proc_monitor::ProcMonitor,
    shutdown: Option<&crate::shutdown::ShutdownCoordinator>,
) -> Result<(), String> {
    monitor.check_available()?;
    println!("[Daemon] Starting observation daemon loop (ticking every 5s)...");
    let tick = || tokio::time::sleep(tokio::time::Duration::from_secs(5));

    loop {
        if shutdown.is_some_and(|coord| coord.is_shutting_down()) {
            println!("[Daemon] Shutdown requested — stopping observation loop");
            return Ok(());
        }

        println!("[Daemon] Ticking process monitor...");
        let events = monitor.poll();
        for ev in &events {
            tracing::debug!(
                "[Daemon] Event: {} {} — {}",
                ev.agent,
                ev.event_type,
                ev.summary
            );
        }

        match shutdown {
            Some(coord) => {
                tokio::select! {
                    biased;
                    _ = coord.wait_for_shutdown() => {
                        println!("[Daemon] Shutdown requested — stopping observation loop");
                        return Ok(());
                    },
                    _ = tick() => {},
                }
            },
            None => tick().await,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    // NOTE: these tests deliberately never touch the process-global
    // environment (`std::env::set_var("PATH"/"HOME", …)`). Unit tests share
    // one process, so mutating `PATH` here races with adapter tests in
    // `main.rs` that spawn `echo`/`sleep` via `PATH` lookup. All inputs go
    // through `discover_agents_with` explicitly instead.

    #[test]
    fn test_discover_agents_empty() {
        let temp_dir = tempfile::tempdir().unwrap();
        let home_path = temp_dir.path().to_path_buf();
        let empty_path = home_path.join("nonexistent");

        let results =
            discover_agents_with(Some(empty_path.as_os_str().to_os_string()), Some(home_path))
                .unwrap();

        assert_eq!(results.path_agents.len(), 0);
        assert_eq!(results.config_dirs.len(), 0);
        assert_eq!(results.orca_hooks.len(), 0);
    }

    #[test]
    fn test_discover_agents_populated() {
        let temp_dir = tempfile::tempdir().unwrap();
        let home_path = temp_dir.path().to_path_buf();

        // Create mock config dirs
        let opencode_dir = home_path.join(".config/opencode");
        fs::create_dir_all(&opencode_dir).unwrap();

        let hermes_dir = home_path.join(".hermes");
        fs::create_dir_all(&hermes_dir).unwrap();

        // Create mock PATH binary dir
        let bin_dir = home_path.join("bin");
        fs::create_dir_all(&bin_dir).unwrap();
        let hermes_bin = bin_dir.join("hermes");
        fs::write(&hermes_bin, b"").unwrap();
        let orca_bin = bin_dir.join("orca");
        fs::write(&orca_bin, b"").unwrap();

        // Create mock Orca hook dir
        let hooks_dir = home_path.join(".orca/agent-hooks");
        fs::create_dir_all(&hooks_dir).unwrap();
        let hook1 = hooks_dir.join("hook1");
        fs::write(&hook1, b"").unwrap();

        // Pass the mock bin dir as the explicit search path. The ambient
        // PATH may contain real agent binaries (e.g. on dev machines),
        // which would make the exact-count assertions below
        // environment-dependent.
        let results =
            discover_agents_with(Some(bin_dir.as_os_str().to_os_string()), Some(home_path))
                .unwrap();

        assert_eq!(results.path_agents.len(), 2);
        assert!(results.path_agents.iter().any(|p| p.ends_with("hermes")));
        assert!(results.path_agents.iter().any(|p| p.ends_with("orca")));

        assert_eq!(results.config_dirs.len(), 2);
        assert!(results
            .config_dirs
            .iter()
            .any(|p| p.ends_with(".config/opencode")));
        assert!(results.config_dirs.iter().any(|p| p.ends_with(".hermes")));

        assert_eq!(results.orca_hooks.len(), 1);
        assert!(results.orca_hooks[0].ends_with("hook1"));
    }

    #[test]
    fn test_discover_agents_windows_pathext_and_deduplication() {
        let tmp = tempfile::tempdir().unwrap();
        let (d1, d2) = (tmp.path().join("b1"), tmp.path().join("b2"));
        fs::create_dir_all(&d1).unwrap();
        fs::create_dir_all(&d2).unwrap();
        let (claude, opencode) = (d1.join("claude.cmd"), d2.join("opencode.exe"));
        fs::write(&claude, b"").unwrap();
        fs::write(&opencode, b"").unwrap();
        fs::write(d2.join("claude.exe"), b"").unwrap();
        let path = std::env::join_paths([&d1, &d2]).unwrap();
        let res =
            discover_agents_with_platform(Some(path), None, None, PlatformMode::Windows).unwrap();
        assert_eq!(res.path_agents, vec![opencode, claude]);
    }

    #[tokio::test]
    async fn test_run_daemon_loop_with_monitor_fails_fast_when_proc_missing() {
        let temp_dir = tempfile::tempdir().unwrap();
        let missing_proc = temp_dir.path().join("no-proc");
        let monitor = proc_monitor::ProcMonitor::new(Vec::new()).with_proc_path(missing_proc);

        let err = run_daemon_loop_with_monitor(monitor, None)
            .await
            .unwrap_err();
        assert!(
            err.contains("Linux"),
            "expected Linux guidance in error, got: {err}"
        );
        assert!(
            err.contains("gestalt observe collect"),
            "expected `gestalt observe collect` guidance, got: {err}"
        );
        assert!(
            err.contains("gestalt observe install-hooks"),
            "expected `gestalt observe install-hooks` guidance, got: {err}"
        );
    }

    #[tokio::test]
    async fn test_run_daemon_loop_with_monitor_starts_with_mock_proc_and_exits_on_shutdown() {
        let temp_dir = tempfile::tempdir().unwrap();
        let monitor = proc_monitor::ProcMonitor::new(Vec::new())
            .with_proc_path(temp_dir.path().to_path_buf());
        let shutdown = crate::shutdown::ShutdownCoordinator::new();
        shutdown.trigger(crate::shutdown::ShutdownReason::Programmatic);

        let result = run_daemon_loop_with_monitor(monitor, Some(&shutdown)).await;
        assert!(result.is_ok());
    }
}
