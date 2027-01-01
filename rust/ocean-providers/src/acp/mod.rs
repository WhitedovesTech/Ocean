//! Reusable Agent Client Protocol (ACP) client layer.
//!
//! Strictly spec-compliant by default (`GenericAcpFlavor`). First-party drivers
//! such as Antigravity (and future Qwen Code, Cursor, Devin flavors) plug in
//! through `AcpFlavor` without adding vendor branches here.

pub mod elicitation;
pub mod flavor;
pub mod fs;
pub mod instructions;
pub mod jsonrpc;
pub mod mcp;
pub mod permission;
pub mod policy;
pub mod runtime;
pub mod session_config;
pub mod steer;
pub mod subagents;

pub use elicitation::{ElicitationForm, parse_elicitation_form};
pub use flavor::{
    AcpFlavor, CancelBehavior, ClientInfo, FlavorUserInputRequest, GenericAcpFlavor, ResumeMethod,
};
pub use fs::{MAX_CLIENT_READ_BYTES, ReadFileError, handle_read_text_file, resolve_contained_file};
pub use instructions::{
    AcpInstructionState, build_runtime_instructions, wrap_prompt_with_instructions,
};
pub use jsonrpc::{IncomingRequest, JsonRpcConnection, JsonRpcInbound};
pub use mcp::{AcpMcpHandler, DisabledAcpMcpHandler};
pub use policy::{
    AcpChangedPaths, AcpPermissionDisposition, AcpRuntimePolicy, acp_changed_paths_of_tool_call,
    acp_permission_disposition, merge_acp_changed_paths,
};
pub use runtime::{AcpInstance, AcpSession};
pub use session_config::{
    ACP_EMPTY_OPTION_VALUE, ACP_SESSION_MODE_OPTION_ID, AcpModelOption, AcpSessionMode,
    AcpSessionModeState, acp_choice_id, acp_provider_option_descriptors, decode_acp_choice_id,
    extract_model_config_id, extract_models, find_model_config_option, flatten_select_choices,
    is_acp_thought_level_option, parse_session_mode_state,
};
