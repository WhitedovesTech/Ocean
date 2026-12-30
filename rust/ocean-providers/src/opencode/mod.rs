//! OpenCode 2 provider: HTTP/SSE transport, managed server process, model catalog,
//! tool projection, error classification, event translator, and live session.

pub mod attachments;
pub mod catalog;
pub mod errors;
pub mod extras;
pub mod http;
pub mod live;
pub mod mcp;
pub mod server;
pub mod sessions;
pub mod subagents;
pub mod tool_items;
pub mod translator;

pub use attachments::{
    AttachmentDescriptor, OPENCODE_NATIVE_FILE_PART_MAX_BYTES, append_attachment_paths,
    is_native_file_part, is_native_image_mime, path_to_file_url, sniff_image_mime,
    to_opencode_file_parts,
};
pub use extras::{NativeGoal, decode_native_goal, extract_code_mode_calls};
pub use mcp::{
    PermissionRule, mcp_rules, ocean_mcp_server_name, record_session_grants, session_rules,
    user_mcp_server_name, user_mcp_server_prefix,
};
pub use subagents::{BackgroundTracker, ShellJobState, SubagentCallState};

pub use catalog::{
    OpenCode2Model, OpenCodePrice, OpenCodeVariant, load_catalog, parse_catalog, parse_model_ref,
};
pub use errors::{is_usage_limit_error, make_execution_failure, readable_provider_error_message};
pub use live::{OpenCodeInstance, OpenCodeSession};
pub use server::{OpenCodeServer, OpenCodeServerConfig, generate_password, server_environment};
pub use tool_items::{
    build_tool_turn_item, extract_file_changes, open_code_command_failed,
    open_code_permission_request_kind, open_code_tool_projection_kind, search_preview,
};
pub use translator::{
    ActiveTurnState, PendingNativeRequest, PendingRequestKind, form_answer, form_questions,
    settle_turn, step_token_usage, translate_stream_event, turn_token_usage,
};
