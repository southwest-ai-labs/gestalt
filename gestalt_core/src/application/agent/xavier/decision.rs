use crate::application::agent::xavier::XavierClient;
use crate::CoreError;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub enum DecisionStatus {
    Proposed,
    Accepted,
    Superseded,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DecisionRecord {
    pub title: String,
    pub rationale: String,
    pub status: DecisionStatus,
    pub author: String,
    pub insight_id: String,
    pub timestamp: String,
}

pub struct DecisionPromoter {
    // Intentionally empty struct as per common patterns for promoters,
    // though the methods will take a XavierClient.
}

impl DecisionPromoter {
    pub async fn promote_insight_to_decision(
        client: &XavierClient,
        insight_id: &str,
        title: &str,
        rationale: &str,
    ) -> Result<String, CoreError> {
        let timestamp = chrono::Utc::now().to_rfc3339();

        let record = DecisionRecord {
            title: title.to_string(),
            rationale: rationale.to_string(),
            status: DecisionStatus::Proposed,
            author: "System".to_string(), // Or take as param if required
            insight_id: insight_id.to_string(),
            timestamp,
        };

        let metadata = serde_json::to_value(&record).map_err(|e| {
            CoreError::Internal(format!("Failed to serialize decision metadata: {}", e))
        })?;

        let decision_text = format!(
            "# Decision: {}\n\n## Rationale\n{}\n\n**Status**: {:?}\n**Insight ID**: {}",
            record.title, record.rationale, record.status, record.insight_id
        );

        let id = client
            .archive_decision(&decision_text, metadata)
            .await
            .map_err(|e| CoreError::Agent(format!("Failed to archive decision: {}", e)))?;

        Ok(id)
    }

    pub async fn list_active_decisions_by_topic(
        client: &XavierClient,
        topic: &str,
    ) -> Result<Vec<DecisionRecord>, CoreError> {
        let query = format!("decision topic: {}", topic);
        // Request `full` mode explicitly: decision filtering requires `path`
        // (aliased from Xavier's `user_id`) and `metadata` (`DecisionRecord`),
        // which `snippet` mode omits, and does not use `score`.
        let resp = client
            .search(&query, 50, "full")
            .await
            .map_err(|e| CoreError::Agent(format!("Failed to search decisions by topic: {}", e)))?;

        let mut results = Vec::new();
        for r in resp.results {
            if r.path.starts_with("gestalt/decision/") {
                if let Ok(record) = serde_json::from_value::<DecisionRecord>(r.metadata) {
                    if record.status != DecisionStatus::Superseded {
                        results.push(record);
                    }
                }
            }
        }

        Ok(results)
    }

    pub async fn list_active_decisions_by_tag(
        client: &XavierClient,
        tag: &str,
    ) -> Result<Vec<DecisionRecord>, CoreError> {
        let query = format!("decision tag: {}", tag);
        // Request `full` mode explicitly: decision filtering requires `path`
        // (aliased from Xavier's `user_id`) and `metadata` (`DecisionRecord`),
        // which `snippet` mode omits, and does not use `score`.
        let resp = client
            .search(&query, 50, "full")
            .await
            .map_err(|e| CoreError::Agent(format!("Failed to search decisions by tag: {}", e)))?;

        let mut results = Vec::new();
        for r in resp.results {
            if r.path.starts_with("gestalt/decision/") {
                if let Ok(record) = serde_json::from_value::<DecisionRecord>(r.metadata) {
                    if record.status != DecisionStatus::Superseded {
                        results.push(record);
                    }
                }
            }
        }

        Ok(results)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn spawn_mock_xavier_search(
        response_body: String,
    ) -> (
        String,
        tokio::sync::oneshot::Receiver<String>,
        tokio::task::JoinHandle<()>,
    ) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (tx, rx) = tokio::sync::oneshot::channel();
        let handle = tokio::spawn(async move {
            if let Ok((mut socket, _)) = listener.accept().await {
                let mut req_buf = Vec::new();
                let mut tmp = [0u8; 1024];
                let mut expected_total: Option<usize> = None;
                loop {
                    match socket.read(&mut tmp).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            req_buf.extend_from_slice(&tmp[..n]);
                            if expected_total.is_none() {
                                if let Some(pos) = req_buf.windows(4).position(|w| w == b"\r\n\r\n")
                                {
                                    let headers = String::from_utf8_lossy(&req_buf[..pos]);
                                    let content_len = headers
                                        .lines()
                                        .find_map(|line| {
                                            let (k, v) = line.split_once(':')?;
                                            if k.eq_ignore_ascii_case("content-length") {
                                                v.trim().parse::<usize>().ok()
                                            } else {
                                                None
                                            }
                                        })
                                        .unwrap_or(0);
                                    expected_total = Some(pos + 4 + content_len);
                                }
                            }
                            if let Some(total) = expected_total {
                                if req_buf.len() >= total {
                                    break;
                                }
                            }
                        },
                    }
                }
                let _ = tx.send(String::from_utf8_lossy(&req_buf).into_owned());
                let wire = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    response_body.len(),
                    response_body
                );
                let _ = socket.write_all(wire.as_bytes()).await;
                let _ = socket.flush().await;
            }
        });
        (format!("http://{}", addr), rx, handle)
    }

    fn xavier_full_mode_decisions_fixture() -> String {
        // Matches Xavier V1MemorySearchResponse: omits `count` and `score`,
        // places document path in `user_id`, and includes `memory` + `metadata`.
        r##"{
            "status": "ok",
            "results": [
                {
                    "id": "dec-accepted",
                    "memory": "# Decision: Use Tantivy",
                    "user_id": "gestalt/decision/dec-1",
                    "metadata": {
                        "title": "Use Tantivy",
                        "rationale": "Fast offline BM25 search",
                        "status": "Accepted",
                        "author": "System",
                        "insight_id": "ins-1",
                        "timestamp": "2026-12-27T00:00:00Z"
                    },
                    "embedding_status": "indexed"
                },
                {
                    "id": "dec-proposed",
                    "memory": "# Decision: Add snippet mode",
                    "user_id": "gestalt/decision/dec-2",
                    "metadata": {
                        "title": "Add snippet mode",
                        "rationale": "Preserve remote scores in hybrid ranking",
                        "status": "Proposed",
                        "author": "System",
                        "insight_id": "ins-2",
                        "timestamp": "2026-12-27T01:00:00Z"
                    },
                    "embedding_status": "indexed"
                },
                {
                    "id": "dec-superseded",
                    "memory": "# Decision: Old approach",
                    "user_id": "gestalt/decision/dec-3",
                    "metadata": {
                        "title": "Old approach",
                        "rationale": "Replaced by newer ADR",
                        "status": "Superseded",
                        "author": "System",
                        "insight_id": "ins-3",
                        "timestamp": "2026-12-26T00:00:00Z"
                    },
                    "embedding_status": "indexed"
                },
                {
                    "id": "run-not-a-decision",
                    "memory": "Run output",
                    "user_id": "gestalt/run/run-99",
                    "metadata": {
                        "title": "Should be ignored by path prefix",
                        "rationale": "Not under gestalt/decision/",
                        "status": "Accepted",
                        "author": "System",
                        "insight_id": "ins-4",
                        "timestamp": "2026-12-27T02:00:00Z"
                    },
                    "embedding_status": "indexed"
                },
                {
                    "id": "dec-invalid-metadata",
                    "memory": "Malformed decision metadata",
                    "user_id": "gestalt/decision/dec-4",
                    "metadata": { "unrelated": true },
                    "embedding_status": "pending"
                }
            ],
            "degraded": false
        }"##
        .to_string()
    }

    #[tokio::test]
    async fn test_list_active_decisions_by_topic_uses_full_mode_and_filters_results() {
        let (url, rx, handle) =
            spawn_mock_xavier_search(xavier_full_mode_decisions_fixture()).await;
        let client = XavierClient::new(url, "test-token".into()).unwrap();

        let decisions = DecisionPromoter::list_active_decisions_by_topic(&client, "search")
            .await
            .unwrap();

        assert_eq!(decisions.len(), 2);
        assert_eq!(decisions[0].title, "Use Tantivy");
        assert_eq!(decisions[0].status, DecisionStatus::Accepted);
        assert_eq!(decisions[1].title, "Add snippet mode");
        assert_eq!(decisions[1].status, DecisionStatus::Proposed);

        let raw_req = rx.await.unwrap();
        assert!(
            raw_req.contains(r#""mode":"full""#),
            "DecisionPromoter must request mode=full, got: {raw_req}"
        );
        handle.abort();
    }

    #[tokio::test]
    async fn test_list_active_decisions_by_tag_uses_full_mode_and_filters_results() {
        let (url, rx, handle) =
            spawn_mock_xavier_search(xavier_full_mode_decisions_fixture()).await;
        let client = XavierClient::new(url, "test-token".into()).unwrap();

        let decisions = DecisionPromoter::list_active_decisions_by_tag(&client, "architecture")
            .await
            .unwrap();

        assert_eq!(decisions.len(), 2);
        assert_eq!(decisions[0].insight_id, "ins-1");
        assert_eq!(decisions[1].insight_id, "ins-2");

        let raw_req = rx.await.unwrap();
        assert!(
            raw_req.contains(r#""mode":"full""#),
            "DecisionPromoter must request mode=full, got: {raw_req}"
        );
        handle.abort();
    }
}
