//! Shadow Bus CLI surfaces (F02-R1):
//! - `gestalt observe collect`: tails native CLI-agent session logs (read-only)
//!   and forwards normalized events to the Event Bus (`POST {bus_url}/api/event`).
//! - `gestalt acp-tap --agent <name> -- <cmd> [args...]`: transparent stdio proxy
//!   for ACP agents that copies each JSON-RPC frame to the bus without altering it.
//!
//! Both are fail-open: an unreachable bus never blocks or breaks the agent.

use gestalt_router::acp_tap::inspect_acp_frame;
use gestalt_router::shadow_collector::{
    collect_once, NormalizedShadowEvent, OffsetBookmarks, ShadowCollectorConfig,
};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::mpsc;

const BUS_POST_TIMEOUT: Duration = Duration::from_secs(2);

fn bus_client() -> reqwest::Client {
    reqwest::Client::builder()
        .timeout(BUS_POST_TIMEOUT)
        .build()
        .unwrap_or_else(|_| reqwest::Client::new())
}

/// `redact_shadow_snippets` from `.gestalt/bus-security.toml` (cwd, cached; default on).
fn redact_enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        gestalt_router::bus_security::BusSecurityConfig::load_from_repo(&cwd)
            .map(|c| c.redact_shadow_snippets)
            .unwrap_or(true)
    })
}

/// Posts one event to the bus; returns whether the bus accepted it.
async fn post_event(client: &reqwest::Client, bus_url: &str, ev: &NormalizedShadowEvent) -> bool {
    let url = format!("{}/api/event", bus_url.trim_end_matches('/'));
    let mut bus_ev = ev.to_bus_event();
    if redact_enabled() {
        // F05: strip keys/tokens from transcript excerpts before bus/Xavier.
        bus_ev.summary = gestalt_router::bus_security::redact_sensitive_snippet(&bus_ev.summary);
    }
    match client.post(url).json(&bus_ev).send().await {
        Ok(resp) => resp.status().is_success(),
        Err(_) => false,
    }
}

pub fn bookmarks_path(repo_root: &Path) -> PathBuf {
    repo_root.join(".gestalt").join("bookmarks.json")
}

/// `gestalt observe collect`: one pass with `once`, otherwise polls until cancelled.
pub async fn run_collect(
    repo_root: PathBuf,
    once: bool,
    bus_url: Option<String>,
    shutdown: impl std::future::Future<Output = ()>,
) -> anyhow::Result<()> {
    tokio::pin!(shutdown);
    let mut config =
        ShadowCollectorConfig::load_or_default(&repo_root).map_err(anyhow::Error::msg)?;
    if let Some(url) = bus_url {
        config.bus_url = url;
    }
    let bm_path = bookmarks_path(&repo_root);
    let mut bookmarks = OffsetBookmarks::load(&bm_path);
    let client = bus_client();
    let interval = Duration::from_millis(config.poll_interval_ms.max(250));

    loop {
        let cfg = config.clone();
        let (events, warnings, bm) = tokio::task::spawn_blocking(move || {
            let mut bm = bookmarks;
            let (events, warnings) = collect_once(&cfg, &mut bm);
            (events, warnings, bm)
        })
        .await?;
        bookmarks = bm;

        for w in &warnings {
            tracing::warn!("shadow collector: {w}");
        }
        let mut delivered = 0usize;
        for ev in &events {
            if post_event(&client, &config.bus_url, ev).await {
                delivered += 1;
            }
        }
        // Bookmarks advance even if the bus is down (fail-open, no unbounded replay).
        if let Err(e) = bookmarks.save(&bm_path) {
            tracing::warn!("failed saving shadow bookmarks: {e}");
        }
        if once || !events.is_empty() {
            println!(
                "[shadow] collected={} delivered={} warnings={} bus={}",
                events.len(),
                delivered,
                warnings.len(),
                config.bus_url
            );
        }
        if once {
            return Ok(());
        }
        tokio::select! {
            _ = &mut shutdown => return Ok(()),
            _ = tokio::time::sleep(interval) => {},
        }
    }
}

/// `gestalt observe --status`: prints configured sources and bookmark coverage.
pub fn print_status(repo_root: &Path) -> anyhow::Result<()> {
    let config = ShadowCollectorConfig::load_or_default(repo_root).map_err(anyhow::Error::msg)?;
    let bookmarks = OffsetBookmarks::load(&bookmarks_path(repo_root));
    let sources: Vec<_> = config
        .sources
        .iter()
        .map(|s| {
            let root = gestalt_router::shadow_collector::expand_tilde(&s.root_dir);
            serde_json::json!({
                "name": s.name,
                "root_dir": root.display().to_string(),
                "enabled": s.enabled,
                "present": root.is_dir(),
            })
        })
        .collect();
    let status = serde_json::json!({
        "bus_url": config.bus_url,
        "project_id": config.project_id,
        "tracked_files": bookmarks.offsets.len(),
        "sources": sources,
    });
    println!("{}", serde_json::to_string_pretty(&status)?);
    Ok(())
}

/// Copies `reader` to `writer` byte-for-byte, line by line, handing a copy of
/// each line to `tap` (non-blocking). Flushes after every line so the JSON-RPC
/// stream is never delayed.
async fn pump<R, W, F>(reader: R, mut writer: W, mut tap: F) -> std::io::Result<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
    F: FnMut(&[u8]),
{
    let mut reader = BufReader::new(reader);
    let mut buf = Vec::with_capacity(8 * 1024);
    loop {
        buf.clear();
        let n = reader.read_until(b'\n', &mut buf).await?;
        if n == 0 {
            break;
        }
        writer.write_all(&buf).await?;
        writer.flush().await?;
        tap(&buf);
    }
    writer.shutdown().await.ok();
    Ok(())
}

/// `gestalt acp-tap`: runs the agent as a child process, proxies stdio verbatim,
/// and returns the child's exit code.
pub async fn run_acp_tap(
    agent: String,
    project: String,
    bus_url: String,
    command: Vec<String>,
) -> anyhow::Result<i32> {
    let (program, args) = command
        .split_first()
        .ok_or_else(|| anyhow::anyhow!("acp-tap requires a command after `--`"))?;

    let mut child = tokio::process::Command::new(program)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| anyhow::anyhow!("failed to spawn ACP agent '{program}': {e}"))?;

    let child_in = child.stdin.take().expect("piped stdin");
    let child_out = child.stdout.take().expect("piped stdout");

    // Unbounded channel: tapping never applies backpressure to the protocol stream.
    let (tx, mut rx) = mpsc::unbounded_channel::<NormalizedShadowEvent>();
    let poster = tokio::spawn(async move {
        let client = bus_client();
        while let Some(ev) = rx.recv().await {
            let _ = post_event(&client, &bus_url, &ev).await;
        }
    });

    let make_tap = |tx: mpsc::UnboundedSender<NormalizedShadowEvent>| {
        let agent = agent.clone();
        let project = project.clone();
        move |line: &[u8]| {
            if let Ok(text) = std::str::from_utf8(line) {
                if let Some(ev) = inspect_acp_frame(&agent, &project, text) {
                    let _ = tx.send(ev);
                }
            }
        }
    };

    let up = tokio::spawn(pump(tokio::io::stdin(), child_in, make_tap(tx.clone())));
    let down = tokio::spawn(pump(child_out, tokio::io::stdout(), make_tap(tx)));

    let status = child.wait().await?;
    let _ = down.await;
    up.abort();
    // Give queued events a short, bounded window to reach the bus.
    let _ = tokio::time::timeout(BUS_POST_TIMEOUT, poster).await;
    Ok(status.code().unwrap_or(1))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn pump_forwards_bytes_verbatim_and_taps_each_line() {
        let input: &[u8] =
            b"{\"jsonrpc\":\"2.0\",\"method\":\"session/new\",\"params\":{}}\r\nraw tail";
        let mut out = Vec::new();
        let mut seen = Vec::new();
        pump(input, &mut out, |l| seen.push(l.to_vec()))
            .await
            .unwrap();
        assert_eq!(out, input, "proxy must not alter a single byte");
        assert_eq!(seen.len(), 2);
    }
}
