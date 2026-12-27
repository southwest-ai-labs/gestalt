use crate::session::manager::{AcpSessionManager, SessionParams};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::sync::Arc;
use tokio::sync::broadcast;

#[derive(Debug, Serialize, Deserialize)]
pub struct JsonRpcRequest {
    pub jsonrpc: String,
    pub id: Value,
    pub method: String,
    pub params: Option<Value>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct JsonRpcResponse {
    pub jsonrpc: String,
    pub id: Value,
    pub result: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<Value>,
}

pub struct AcpState {
    pub tx: broadcast::Sender<String>,
    pub session_manager: Option<Arc<AcpSessionManager>>,
}

impl AcpState {
    pub(crate) fn new(session_manager: Option<Arc<AcpSessionManager>>) -> Self {
        let (tx, _) = broadcast::channel(100);
        Self {
            tx,
            session_manager,
        }
    }
}

pub(crate) fn dispatch_rpc(state: &AcpState, req: JsonRpcRequest) -> JsonRpcResponse {
    let result = match req.method.as_str() {
        "initialize" => serde_json::json!({
            "capabilities": {
                "tools": true,
                "prompts": true
            }
        }),
        "session/new" => {
            let session_id = if let Some(mgr) = &state.session_manager {
                let params = SessionParams {
                    workspace_root: ".".to_string(),
                };
                mgr.create_session(params)
            } else {
                uuid::Uuid::new_v4().to_string()
            };
            serde_json::json!({
                "sessionId": session_id
            })
        },
        "session/prompt" => serde_json::json!({
            "status": "success"
        }),
        "session/cancel" => {
            if let Some(mgr) = &state.session_manager {
                if let Some(params) = &req.params {
                    if let Some(sid) = params.get("sessionId").and_then(|s| s.as_str()) {
                        let _ = mgr.cancel_session(sid);
                    }
                }
            }
            serde_json::json!({
                "status": "cancelled"
            })
        },
        _ => Value::String("ok".to_string()),
    };

    JsonRpcResponse {
        jsonrpc: "2.0".to_string(),
        id: req.id,
        result: Some(result),
        error: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::manager::SessionState;
    use serde_json::json;

    fn make_req(id: i64, method: &str, params: Option<Value>) -> JsonRpcRequest {
        JsonRpcRequest {
            jsonrpc: "2.0".to_string(),
            id: json!(id),
            method: method.to_string(),
            params,
        }
    }

    #[test]
    fn test_dispatch_rpc_without_session_manager() {
        let state = AcpState::new(None);

        let init = dispatch_rpc(&state, make_req(1, "initialize", None));
        assert_eq!(init.jsonrpc, "2.0");
        assert_eq!(init.id, json!(1));
        assert_eq!(init.error, None);
        assert_eq!(
            init.result,
            Some(json!({"capabilities": {"tools": true, "prompts": true}}))
        );

        let new_sess = dispatch_rpc(&state, make_req(2, "session/new", Some(json!({}))));
        assert_eq!(new_sess.id, json!(2));
        let sid = new_sess.result.unwrap()["sessionId"]
            .as_str()
            .unwrap()
            .to_string();
        assert!(uuid::Uuid::parse_str(&sid).is_ok());

        let prompt = dispatch_rpc(&state, make_req(3, "session/prompt", None));
        assert_eq!(prompt.result, Some(json!({"status": "success"})));

        let cancel = dispatch_rpc(
            &state,
            make_req(4, "session/cancel", Some(json!({"sessionId": sid}))),
        );
        assert_eq!(cancel.result, Some(json!({"status": "cancelled"})));

        let fallback = dispatch_rpc(&state, make_req(5, "custom/unknown", None));
        assert_eq!(fallback.result, Some(json!("ok")));
        assert_eq!(fallback.error, None);
    }

    #[test]
    fn test_dispatch_rpc_with_session_manager() {
        let mgr = Arc::new(AcpSessionManager::new());
        let state = AcpState::new(Some(Arc::clone(&mgr)));

        let init = dispatch_rpc(&state, make_req(1, "initialize", None));
        assert_eq!(
            init.result,
            Some(json!({"capabilities": {"tools": true, "prompts": true}}))
        );

        let new_sess = dispatch_rpc(&state, make_req(2, "session/new", Some(json!({}))));
        let sid = new_sess.result.unwrap()["sessionId"]
            .as_str()
            .unwrap()
            .to_string();
        {
            let sess = mgr.get_session(&sid).expect("session should be registered");
            assert_eq!(sess.workspace_root, ".");
            assert_eq!(sess.state, SessionState::Idle);
        }

        let prompt = dispatch_rpc(
            &state,
            make_req(3, "session/prompt", Some(json!({"sessionId": sid}))),
        );
        assert_eq!(prompt.result, Some(json!({"status": "success"})));

        let cancel = dispatch_rpc(
            &state,
            make_req(4, "session/cancel", Some(json!({"sessionId": sid}))),
        );
        assert_eq!(cancel.result, Some(json!({"status": "cancelled"})));
        {
            let sess = mgr.get_session(&sid).expect("session should still exist");
            assert_eq!(sess.state, SessionState::Cancelled);
            assert!(sess.cancel_token.is_cancelled());
        }

        let fallback = dispatch_rpc(&state, make_req(5, "custom/unknown", None));
        assert_eq!(fallback.result, Some(json!("ok")));
    }
}
