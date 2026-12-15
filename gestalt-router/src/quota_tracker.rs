//! QuotaTracker & Quota-Aware Provider Router (Zero-MCP / CLI-native).
//!
//! Tracks local token & request consumption per provider in `.gestalt/quota-state.json`
//! and routes low-complexity or over-threshold tasks to a local/cheaper CLI model
//! automatically when configured thresholds are crossed.

use crate::xavier_cognitive::canonical_provider_key;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::path::Path;

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TaskComplexity {
    Low,
    Medium,
    High,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ProviderBudget {
    pub daily_token_limit: u64,
    #[serde(default = "default_warn_pct")]
    pub warn_threshold_pct: f64,
    #[serde(default = "default_fallback_pct")]
    pub fallback_threshold_pct: f64,
}

fn default_warn_pct() -> f64 {
    75.0
}

fn default_fallback_pct() -> f64 {
    90.0
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct QuotaConfig {
    #[serde(default = "default_fallback_provider")]
    pub fallback_provider: String,
    #[serde(default = "default_true")]
    pub route_low_complexity_to_fallback_on_warn: bool,
    #[serde(default)]
    pub budgets: HashMap<String, ProviderBudget>,
}

fn default_fallback_provider() -> String {
    "local".to_string()
}

fn default_true() -> bool {
    true
}

impl Default for QuotaConfig {
    fn default() -> Self {
        let mut budgets = HashMap::new();
        budgets.insert(
            "anthropic".to_string(),
            ProviderBudget {
                daily_token_limit: 2_000_000,
                warn_threshold_pct: 75.0,
                fallback_threshold_pct: 90.0,
            },
        );
        budgets.insert(
            "openai".to_string(),
            ProviderBudget {
                daily_token_limit: 2_000_000,
                warn_threshold_pct: 75.0,
                fallback_threshold_pct: 90.0,
            },
        );
        budgets.insert(
            "google".to_string(),
            ProviderBudget {
                daily_token_limit: 3_000_000,
                warn_threshold_pct: 75.0,
                fallback_threshold_pct: 90.0,
            },
        );
        Self {
            fallback_provider: default_fallback_provider(),
            route_low_complexity_to_fallback_on_warn: true,
            budgets,
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct ProviderUsage {
    pub tokens_used: u64,
    pub requests: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct QuotaState {
    pub window_date: String,
    #[serde(default)]
    pub usage: HashMap<String, ProviderUsage>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct RoutingDecision {
    pub requested_provider: String,
    pub selected_provider: String,
    pub usage_pct: f64,
    pub rerouted: bool,
    pub reason: String,
}

impl QuotaConfig {
    pub fn load_from_repo(repo_root: &Path) -> Result<Self, String> {
        let cfg_path = repo_root.join(".gestalt").join("quota.toml");
        if !cfg_path.exists() {
            return Ok(Self::default());
        }
        let raw = fs::read_to_string(&cfg_path)
            .map_err(|e| format!("Failed reading {}: {e}", cfg_path.display()))?;
        toml::from_str(&raw).map_err(|e| format!("Invalid TOML in {}: {e}", cfg_path.display()))
    }
}

impl QuotaState {
    pub fn load_or_new(state_path: &Path, window_date: &str) -> Result<Self, String> {
        if !state_path.exists() {
            return Ok(Self {
                window_date: window_date.to_string(),
                usage: HashMap::new(),
            });
        }
        let raw = fs::read_to_string(state_path)
            .map_err(|e| format!("Failed reading {}: {e}", state_path.display()))?;
        let parsed: Self = serde_json::from_str(&raw)
            .map_err(|e| format!("Invalid JSON in {}: {e}", state_path.display()))?;
        if parsed.window_date != window_date {
            return Ok(Self {
                window_date: window_date.to_string(),
                usage: HashMap::new(),
            });
        }
        Ok(parsed)
    }

    pub fn save(&self, state_path: &Path) -> Result<(), String> {
        if let Some(parent) = state_path.parent() {
            fs::create_dir_all(parent)
                .map_err(|e| format!("Failed creating dir {}: {e}", parent.display()))?;
        }
        let raw = serde_json::to_string_pretty(self)
            .map_err(|e| format!("Failed serializing quota state: {e}"))?;
        fs::write(state_path, raw)
            .map_err(|e| format!("Failed writing {}: {e}", state_path.display()))
    }

    pub fn record_usage(&mut self, provider: &str, tokens: u64) {
        let entry = self
            .usage
            .entry(canonical_provider_key(provider))
            .or_default();
        entry.tokens_used = entry.tokens_used.saturating_add(tokens);
        entry.requests = entry.requests.saturating_add(1);
    }

    pub fn usage_pct(&self, provider: &str, cfg: &QuotaConfig) -> f64 {
        let key = canonical_provider_key(provider);
        let Some(budget) = cfg.budgets.get(&key) else {
            return 0.0;
        };
        if budget.daily_token_limit == 0 {
            return 100.0;
        }
        let used = self.usage.get(&key).map(|u| u.tokens_used).unwrap_or(0);
        (used as f64 / budget.daily_token_limit as f64) * 100.0
    }

    pub fn select_provider(
        &self,
        requested_provider: &str,
        complexity: TaskComplexity,
        cfg: &QuotaConfig,
    ) -> RoutingDecision {
        let key = canonical_provider_key(requested_provider);
        let pct = self.usage_pct(&key, cfg);
        let Some(budget) = cfg.budgets.get(&key) else {
            return RoutingDecision {
                requested_provider: key.clone(),
                selected_provider: key,
                usage_pct: 0.0,
                rerouted: false,
                reason: "no_budget_configured".to_string(),
            };
        };

        if pct >= budget.fallback_threshold_pct {
            return RoutingDecision {
                requested_provider: key,
                selected_provider: cfg.fallback_provider.clone(),
                usage_pct: pct,
                rerouted: true,
                reason: format!("exceeded_fallback_threshold ({pct:.1}%)"),
            };
        }

        if cfg.route_low_complexity_to_fallback_on_warn
            && complexity == TaskComplexity::Low
            && pct >= budget.warn_threshold_pct
        {
            return RoutingDecision {
                requested_provider: key,
                selected_provider: cfg.fallback_provider.clone(),
                usage_pct: pct,
                rerouted: true,
                reason: format!("low_complexity_rerouted_at_warn ({pct:.1}%)"),
            };
        }

        RoutingDecision {
            requested_provider: key.clone(),
            selected_provider: key,
            usage_pct: pct,
            rerouted: false,
            reason: format!("within_budget ({pct:.1}%)"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reroutes_low_complexity_at_warn_and_all_at_fallback() {
        let cfg = QuotaConfig::default();
        let mut state = QuotaState {
            window_date: "2026-12-15".to_string(),
            usage: HashMap::new(),
        };
        // 80% of 2,000,000 = 1,600,000
        state.record_usage("openai", 1_600_000);

        let low = state.select_provider("openai", TaskComplexity::Low, &cfg);
        assert!(low.rerouted);
        assert_eq!(low.selected_provider, "local");

        let high = state.select_provider("openai", TaskComplexity::High, &cfg);
        assert!(!high.rerouted);
        assert_eq!(high.selected_provider, "openai");

        // Push past 90%
        state.record_usage("openai", 300_000);
        let high2 = state.select_provider("openai", TaskComplexity::High, &cfg);
        assert!(high2.rerouted);
        assert_eq!(high2.selected_provider, "local");
    }

    #[test]
    fn provider_aliases_share_one_usage_bucket() {
        let cfg = QuotaConfig::default();
        let mut state = QuotaState {
            window_date: "2026-12-15".to_string(),
            usage: HashMap::new(),
        };
        state.record_usage("open_ai", 1_000);
        state.record_usage("codex", 1_000);
        assert_eq!(state.usage.len(), 1);
        assert_eq!(state.usage["openai"].tokens_used, 2_000);
        assert!(state.usage_pct("OpenAI", &cfg) > 0.0);
    }
}
