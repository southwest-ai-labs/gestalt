use crate::transport::rpc::dispatch_rpc;
pub use crate::transport::rpc::{AcpState, JsonRpcRequest, JsonRpcResponse};
use axum::{
    extract::{Json, State},
    response::sse::{Event, Sse},
    routing::{get, post},
    Router,
};
use futures::stream::Stream;
use std::convert::Infallible;
use std::sync::Arc;
use tokio_stream::wrappers::BroadcastStream;
use tokio_stream::StreamExt;

pub struct AcpHttpTransport {
    session_manager: Arc<crate::session::manager::AcpSessionManager>,
}

impl AcpHttpTransport {
    pub fn new(session_manager: Arc<crate::session::manager::AcpSessionManager>) -> Self {
        Self { session_manager }
    }

    pub fn into_router(self) -> Router {
        let state = Arc::new(AcpState::new(Some(self.session_manager)));

        Router::new()
            .route("/acp/rpc", post(handle_rpc))
            .route("/acp/events", get(handle_sse))
            .with_state(state)
            .layer(tower_http::cors::CorsLayer::permissive())
    }
}

pub fn acp_router<S>() -> Router<S>
where
    S: Clone + Send + Sync + 'static,
{
    let state = Arc::new(AcpState::new(None));

    Router::new()
        .route("/acp/rpc", post(handle_rpc))
        .route("/acp/events", get(handle_sse))
        .with_state(state)
        .layer(tower_http::cors::CorsLayer::permissive())
}

async fn handle_rpc(
    State(state): State<Arc<AcpState>>,
    Json(payload): Json<JsonRpcRequest>,
) -> Json<JsonRpcResponse> {
    Json(dispatch_rpc(&state, payload))
}

async fn handle_sse(
    State(state): State<Arc<AcpState>>,
) -> Sse<impl Stream<Item = Result<Event, Infallible>>> {
    let rx = state.tx.subscribe();
    let stream = BroadcastStream::new(rx).map(|msg| match msg {
        Ok(msg) => Ok(Event::default().data(msg)),
        Err(_) => Ok(Event::default().data("")),
    });

    Sse::new(stream).keep_alive(axum::response::sse::KeepAlive::new())
}
