//! Antigravity provider built on the reusable `crate::acp` client layer.

pub mod auth;
pub mod child_work;
pub mod config;
pub mod errors;
pub mod install;
pub mod plans;
pub mod profile;
pub mod profile_mcp;
pub mod prompt;
pub mod protocol;
mod read_repair;
pub mod session_files;
pub mod session_log;
pub mod steer;
pub mod text;

use std::sync::Arc;

pub use auth::extract_authorization_url;
pub use child_work::{
    antigravity_child_tool_session_id, antigravity_edit_patch,
    antigravity_swarm_add_child_session_id, antigravity_swarm_add_model,
};
pub use session_log::{conversation_db_path, inspect_session_log_outcome, read_last_step_index};

pub use config::{
    EAGER_MCP_SERVERS_RELEASE, OPEN_MODEL_ACCESS_RELEASE, PROMPT_STEERING_RELEASE,
    SKILLS_CONFIG_HOME_RELEASE, antigravity_appends_system_prompt, antigravity_auth_method_id,
    antigravity_expands_skills_config_home, antigravity_model_options, antigravity_serves_ocean,
    antigravity_session_meta, antigravity_session_mode, antigravity_steers_with_prompt,
    antigravity_thinking_config, compare_antigravity_versions, legacy_antigravity_family,
    parse_antigravity_version,
};
pub use errors::{AntigravityTurnFailure, classify_turn_failure, is_storage_full_log};
pub use plans::antigravity_update_steps;
pub use protocol::{
    AntigravityFlavor, antigravity_approval_options, antigravity_command_outlives_prompt,
    antigravity_tool_outlives_prompt, extract_antigravity_user_input_question,
    is_antigravity_user_input_request, make_antigravity_user_input_response,
    normalize_antigravity_session_update,
};

use crate::{
    acp::AcpInstance,
    live::{Hooks, ProviderConfig},
};

/// Creates an `AcpInstance` configured with `AntigravityFlavor`.
pub fn antigravity_instance(
    config: ProviderConfig,
    hooks: Hooks,
    flavor: AntigravityFlavor,
) -> AcpInstance {
    AcpInstance::new(config, hooks, Arc::new(flavor))
}
