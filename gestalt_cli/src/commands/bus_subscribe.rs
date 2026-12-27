use colored::*;
use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use tokio::signal;
use tokio_tungstenite::{
    connect_async,
    tungstenite::{
        client::IntoClientRequest,
        http::{header::AUTHORIZATION, HeaderValue, Request},
        protocol::Message,
    },
};

#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct BusEvent {
    pub agent: String,
    pub event_type: String,
    pub summary: String,
    #[serde(default)]
    pub project: Option<String>,
    #[serde(default)]
    pub run_id: Option<String>,
    #[serde(default)]
    pub ts: Option<String>,
}

/// Reads the bus bearer token from `GESTALT_BUS_TOKEN`, falling back to `GESTALT_API_TOKEN`.
pub fn bus_auth_token() -> Option<String> {
    ["GESTALT_BUS_TOKEN", "GESTALT_API_TOKEN"]
        .iter()
        .filter_map(|k| std::env::var(k).ok())
        .map(|t| t.trim().to_string())
        .find(|t| !t.is_empty())
}

/// Builds a WebSocket handshake request, attaching `Authorization: Bearer <token>` when set.
pub fn build_ws_request(ws_url: &str, token: Option<&str>) -> anyhow::Result<Request<()>> {
    let mut request = ws_url.into_client_request()?;
    if let Some(tok) = token.map(str::trim).filter(|t| !t.is_empty()) {
        let header_value = HeaderValue::from_str(&format!("Bearer {tok}"))
            .map_err(|_| anyhow::anyhow!("Invalid characters in bus auth token header"))?;
        request.headers_mut().insert(AUTHORIZATION, header_value);
    }
    Ok(request)
}

pub fn matches_filter(
    event: &BusEvent,
    filter_agent: Option<&str>,
    filter_type: Option<&str>,
) -> bool {
    if let Some(agent) = filter_agent {
        if event.agent != agent {
            return false;
        }
    }
    if let Some(ev_type) = filter_type {
        if event.event_type != ev_type {
            return false;
        }
    }
    true
}

pub fn format_event(event: &BusEvent) -> String {
    let time = event.ts.as_deref().unwrap_or("now");
    let agent_str = format!("[{}]", event.agent).blue();
    let type_str = format!("[{}]", event.event_type).green();
    let time_str = format!("[{}]", time).truecolor(100, 100, 100);
    format!("{} {} {} {}", time_str, agent_str, type_str, event.summary)
}

pub fn format_event_json(event: &BusEvent) -> anyhow::Result<String> {
    Ok(serde_json::to_string(event)?)
}

#[allow(dead_code)]
pub async fn run_subscribe(
    ws_url: &str,
    filter_agent: Option<String>,
    filter_type: Option<String>,
    json: bool,
) -> anyhow::Result<()> {
    if !json {
        println!("🔌 Connecting to WebSocket at {}", ws_url);
    }

    let request = build_ws_request(ws_url, bus_auth_token().as_deref())?;
    let (ws_stream, _) = connect_async(request).await?;
    if !json {
        println!("✅ Connected! Waiting for events...");
    }

    let (_, mut read) = ws_stream.split();

    let filter_agent_ref = filter_agent.as_deref();
    let filter_type_ref = filter_type.as_deref();

    loop {
        tokio::select! {
            msg = read.next() => {
                match msg {
                    Some(Ok(Message::Text(text))) => {
                        if let Ok(event) = serde_json::from_str::<BusEvent>(&text) {
                            if matches_filter(&event, filter_agent_ref, filter_type_ref) {
                                if json {
                                    println!("{}", format_event_json(&event)?);
                                } else {
                                    println!("{}", format_event(&event));
                                }
                            }
                        }
                    }
                    Some(Ok(Message::Close(_))) | None => {
                        if !json {
                            println!("🔌 Connection closed by server.");
                        }
                        break;
                    }
                    Some(Err(e)) => {
                        eprintln!("❌ WebSocket error: {}", e);
                        break;
                    }
                    _ => {} // Ignore other message types
                }
            }
            _ = signal::ctrl_c() => {
                if !json {
                    println!("\n👋 Exiting...");
                }
                break;
            }
        }
    }

    Ok(())
}
