pub mod discovery;
pub mod gestalt_agent;
pub mod presets;
pub mod registry;
pub mod tools;
pub mod xavier;

pub use discovery::{discover_installed_clis, DiscoveredAgent};
pub use gestalt_agent::{GestaltAgent, GestaltInput};
pub use presets::{
    builtin_presets, find_builtin_preset, format_preset_availability, probe_presets,
    resolve_agent_command, AgentPreset, PresetAvailability, ResolutionSource, ResolvedAgentCommand,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum AgentMode {
    Build,
    Research,
    Consensus,
}
