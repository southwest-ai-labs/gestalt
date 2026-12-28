// async_trait expands async fns to #[must_use] Future-returning fns, which the
// new clippy::double_must_use lint (stable 1.99) flags as redundant. The
// expansion is outside our control, so allow it crate-wide.
#![allow(clippy::double_must_use)]
#![allow(unsafe_code)]

pub mod acp_tap;
pub mod agent;
pub mod bus_security;
pub mod checkpoint;
mod config_loader;
pub mod consensus;
pub mod cross_model_review;
pub mod dashboard_api;
pub mod doctor;
pub mod event_bus;
mod exec_validation;
pub mod git_review;
pub mod health;
pub mod integrate;
pub mod lease;
pub mod lock_reaper;
pub mod observe;
pub mod otel;
pub mod overlap;
pub mod perf_tuning;
pub mod project_scope;
pub mod quota_tracker;
pub mod retry;
pub mod router;
pub mod run;
pub mod run_state;
pub mod shadow;
pub mod shadow_collector;
pub mod telemetry_contract;
pub mod thinking;
pub mod thinking_daemon;
pub mod timeline;
pub mod worktree;
pub mod worktree_hooks;
pub mod ws;
pub mod xavier_cognitive;
pub mod xavier_delivery;
pub mod xavier_sink;
