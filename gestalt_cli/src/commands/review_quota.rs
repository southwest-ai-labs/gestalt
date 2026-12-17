//! F03 CLI surfaces: `gestalt quota status` and `gestalt review`.

use gestalt_router::cross_model_review::{
    git_diff_for_review, CrossModelReviewConfig, ModelFamily,
};
use gestalt_router::quota_tracker::{QuotaConfig, QuotaState};
use std::path::Path;

/// Today's UTC window key used by `QuotaState`.
fn window_date() -> String {
    chrono::Utc::now().format("%Y-%m-%d").to_string()
}

pub fn quota_status(repo_root: &Path, json: bool) -> anyhow::Result<()> {
    let cfg = QuotaConfig::load_from_repo(repo_root).map_err(anyhow::Error::msg)?;
    let state_path = repo_root.join(".gestalt").join("quota-state.json");
    let state = QuotaState::load_or_new(&state_path, &window_date()).map_err(anyhow::Error::msg)?;

    let mut providers: Vec<&String> = cfg.budgets.keys().collect();
    providers.sort();
    let rows: Vec<serde_json::Value> = providers
        .iter()
        .map(|p| {
            let budget = &cfg.budgets[*p];
            let usage = state.usage.get(*p).cloned().unwrap_or_default();
            serde_json::json!({
                "provider": p,
                "tokens_used": usage.tokens_used,
                "requests": usage.requests,
                "daily_token_limit": budget.daily_token_limit,
                "usage_pct": (state.usage_pct(p, &cfg) * 10.0).round() / 10.0,
                "warn_pct": budget.warn_threshold_pct,
                "fallback_pct": budget.fallback_threshold_pct,
            })
        })
        .collect();

    if json {
        let out = serde_json::json!({
            "window_date": state.window_date,
            "fallback_provider": cfg.fallback_provider,
            "providers": rows,
        });
        println!("{}", serde_json::to_string_pretty(&out)?);
    } else {
        println!(
            "quota {} (fallback → {})",
            state.window_date, cfg.fallback_provider
        );
        for r in &rows {
            println!(
                "  {:<10} {:>6.1}%  {}/{} tok  {} req",
                r["provider"].as_str().unwrap_or("?"),
                r["usage_pct"].as_f64().unwrap_or(0.0),
                r["tokens_used"],
                r["daily_token_limit"],
                r["requests"],
            );
        }
    }
    Ok(())
}

/// Reviews HEAD against `base`. Returns whether the change may be merged.
pub fn review(repo_root: &Path, author: &str, base: &str, dry_run: bool) -> anyhow::Result<bool> {
    let cfg = CrossModelReviewConfig::load_from_repo(repo_root).map_err(anyhow::Error::msg)?;
    let author_family = ModelFamily::from_label(author);
    let reviewer = cfg.select_reviewer(author_family).ok_or_else(|| {
        anyhow::anyhow!("no enabled reviewer from a model family different to {author_family:?}")
    })?;

    if dry_run {
        let (stat, body) =
            git_diff_for_review(repo_root, base, "HEAD").map_err(anyhow::Error::msg)?;
        let prompt = cfg.build_compact_prompt(&stat, &body);
        let out = serde_json::json!({
            "author_family": author_family,
            "reviewer": reviewer,
            "prompt_chars": prompt.chars().count(),
            "diff_stat": gestalt_router::perf_tuning::compact_cli_output(stat.trim_end(), 4_000),
        });
        println!("{}", serde_json::to_string_pretty(&out)?);
        return Ok(true);
    }

    let decision = cfg.review_branch(repo_root, author, base, "HEAD");
    println!("{}", serde_json::to_string_pretty(&decision)?);
    Ok(decision.allows_merge())
}
