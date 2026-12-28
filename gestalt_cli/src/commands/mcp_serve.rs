use tracing::info;

use crate::commands::acp_serve::evaluate_exit_status;
use crate::commands::companion_bin::{resolve_companion_binary, GESTALT_MCP_SPEC};

pub async fn serve(
    host: &str,
    port: u16,
    transport: &str,
    shutdown: &crate::shutdown::ShutdownCoordinator,
) -> anyhow::Result<()> {
    let mcp_bin = resolve_companion_binary(&GESTALT_MCP_SPEC)?;
    let bind_addr = format!("{host}:{port}");
    info!(
        "Starting MCP Server on {bind_addr} ({transport}) via {}",
        mcp_bin.display()
    );
    if transport != "stdio" {
        println!("🚀 Starting Standalone MCP Server on {bind_addr} ({transport})");
    }

    let mut cmd = tokio::process::Command::new(mcp_bin);
    cmd.kill_on_drop(true)
        .arg("--transport")
        .arg(transport)
        .arg("--bind")
        .arg(&bind_addr);

    let mut child = cmd.spawn()?;
    let wait =
        crate::wait_for_child_or_shutdown(&mut child, shutdown, "standalone MCP server").await?;
    evaluate_exit_status(wait, shutdown)
}
