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
    use crate::application::agent::xavier::client::tests::spawn_capturing_json;

    fn xavier_full_mode_decisions_fixture() -> String {
        // Xavier V1MemorySearchResponse: omits `count`/`score`, path in `user_id`.
        r##"{"status":"ok","degraded":false,"results":[
            {"id":"d1","memory":"Use Tantivy","user_id":"gestalt/decision/dec-1","metadata":{"title":"Use Tantivy","rationale":"Offline BM25","status":"Accepted","author":"System","insight_id":"ins-1","timestamp":"2026-12-27T00:00:00Z"}},
            {"id":"d2","memory":"Add snippet","user_id":"gestalt/decision/dec-2","metadata":{"title":"Add snippet mode","rationale":"Remote scores","status":"Proposed","author":"System","insight_id":"ins-2","timestamp":"2026-12-27T01:00:00Z"}},
            {"id":"d3","memory":"Old","user_id":"gestalt/decision/dec-3","metadata":{"title":"Old","rationale":"Replaced","status":"Superseded","author":"System","insight_id":"ins-3","timestamp":"2026-12-26T00:00:00Z"}},
            {"id":"r1","memory":"Run","user_id":"gestalt/run/run-99","metadata":{"title":"Ignore","rationale":"Wrong prefix","status":"Accepted","author":"System","insight_id":"ins-4","timestamp":"2026-12-27T02:00:00Z"}},
            {"id":"d4","memory":"Bad","user_id":"gestalt/decision/dec-4","metadata":{"unrelated":true}}
        ]}"##
        .to_string()
    }

    #[tokio::test]
    async fn test_list_active_decisions_by_topic_and_tag_use_full_mode_and_filter() {
        let (url, rx, handle) =
            spawn_capturing_json(200, xavier_full_mode_decisions_fixture()).await;
        let client = XavierClient::new(url, "test-token".into()).unwrap();
        let by_topic = DecisionPromoter::list_active_decisions_by_topic(&client, "search")
            .await
            .unwrap();
        assert_eq!(by_topic.len(), 2);
        assert_eq!(
            (by_topic[0].title.as_str(), &by_topic[0].status),
            ("Use Tantivy", &DecisionStatus::Accepted)
        );
        assert_eq!(
            (by_topic[1].title.as_str(), &by_topic[1].status),
            ("Add snippet mode", &DecisionStatus::Proposed)
        );
        assert_eq!(rx.await.unwrap()["mode"], "full");
        handle.abort();

        let (url, rx, handle) =
            spawn_capturing_json(200, xavier_full_mode_decisions_fixture()).await;
        let client = XavierClient::new(url, "test-token".into()).unwrap();
        let by_tag = DecisionPromoter::list_active_decisions_by_tag(&client, "architecture")
            .await
            .unwrap();
        assert_eq!(by_tag.len(), 2);
        assert_eq!(
            (by_tag[0].insight_id.as_str(), by_tag[1].insight_id.as_str()),
            ("ins-1", "ins-2")
        );
        assert_eq!(rx.await.unwrap()["mode"], "full");
        handle.abort();
    }
}
