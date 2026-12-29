//! Exact ACP prompt instruction wrappers matching
//! `packages/provider-core/src/server/orchestrationInstructions.ts` and
//! `packages/provider-core/src/server/runtimeInstructions.ts`.

use crate::live::instructions::{
    BROWSER_TOOL_INSTRUCTIONS, DEVICE_TOOL_INSTRUCTIONS, FEEDBACK_AUTO, FEEDBACK_ON_REQUEST,
    ORCHESTRATION_SECTIONS, PULL_REQUEST_LINKING,
};

const ACP_DEFAULT_MODE_INSTRUCTIONS: &str = "## Ocean interaction mode: Default\n\n\
Prefer making reasonable assumptions and carrying out the user's request. Ask a concise question only when a missing user decision would materially change the result. Treat this mode as active until Ocean supplies a different interaction-mode instruction.";

const ACP_PLAN_MODE_INSTRUCTIONS: &str = "## Ocean interaction mode: Plan\n\n\
Investigate with read-only actions and do not edit files or otherwise execute the implementation. Resolve discoverable facts before asking questions. When the requirements are decision complete, return a concrete implementation plan and do not start implementing it. Treat this mode as active until Ocean supplies a different interaction-mode instruction.";

const ACP_DEFERRED_PROXY_INSTRUCTIONS: &str = "Deferred Ocean tools: only core orchestration tools, `tool_search`, and `tool_call` are declared directly. For any Ocean tool not declared directly (including `delegate_task` if omitted, or optional tools like `preview_*`, `device_*`, `html_preview`, `html_render`, `ocean_thread_*`, `ocean_project_*`, `ocean_worktree_*`, pull requests, `schedule_task`, `request_secret`, etc.), call `tool_search` to get its schema and `tool_call({ name, arguments })` to run it.";

const ACP_MCP_FALLBACK_INSTRUCTIONS: &str = "ACP fallback: if the Ocean tools are absent and `OCEAN_ACP_MCP_NODE` is present, call them through the terminal: `ELECTRON_RUN_AS_NODE=1 \"$OCEAN_ACP_MCP_NODE\" ${OCEAN_ACP_MCP_ENTRYPOINT:+\"$OCEAN_ACP_MCP_ENTRYPOINT\"} acp-mcp-call orchestrator_capabilities '{}'` (`OCEAN_ACP_MCP_ENTRYPOINT` is unset for a standalone executable). Delegate with `acp-mcp-call delegate_task '{\"task\":\"...\",\"target\":{\"providerInstanceId\":\"...\",\"model\":\"...\"},\"mode\":\"async\",\"clientRequestId\":\"...\"}'`. On Windows, run `OCEAN_ACP_MCP_CALL` instead and pipe the JSON to stdin, as in PowerShell `'{}' | & $env:OCEAN_ACP_MCP_CALL orchestrator_capabilities -`, writing non-ASCII characters as `\\uXXXX` escapes.";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AcpInstructionState {
    pub interaction_mode: String,
    pub has_ocean_mcp: bool,
    pub has_device_tools: bool,
    pub has_browser_tools: bool,
    pub tool_exposure: Option<String>,
}

/// Wraps a prompt with `<ocean_instructions>`/`<user_request>` on the first prompt
/// or whenever mode/tool exposure changes, matching `oceanAcpPromptWithInstructions`.
pub fn wrap_prompt_with_instructions(
    prompt: &str,
    state: &AcpInstructionState,
    previous: Option<&AcpInstructionState>,
) -> String {
    if previous == Some(state) {
        return prompt.to_string();
    }
    let mut sections = vec![if state.interaction_mode == "plan" {
        ACP_PLAN_MODE_INSTRUCTIONS.to_string()
    } else {
        ACP_DEFAULT_MODE_INSTRUCTIONS.to_string()
    }];
    if state.has_ocean_mcp {
        if state.has_browser_tools {
            sections.push(BROWSER_TOOL_INSTRUCTIONS.trim().to_string());
        }
        if state.has_device_tools {
            sections.push(DEVICE_TOOL_INSTRUCTIONS.to_string());
        }
        sections.push(ORCHESTRATION_SECTIONS.join("\n\n"));
        if state.tool_exposure.as_deref() == Some("deferred-proxy") {
            sections.push(ACP_DEFERRED_PROXY_INSTRUCTIONS.to_string());
        }
        sections.push(ACP_MCP_FALLBACK_INSTRUCTIONS.to_string());
    }
    format!(
        "<ocean_instructions>\n{}\n</ocean_instructions>\n\n<user_request>\n{prompt}\n</user_request>",
        sections.join("\n\n")
    )
}

fn to_single_line(value: &str) -> String {
    value.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn is_unnamed_setting(value: &str) -> bool {
    value.eq_ignore_ascii_case("auto") || value.eq_ignore_ascii_case("default")
}

/// Matches `buildRuntimeInstructions` from `packages/provider-core/src/server/runtimeInstructions.ts`.
pub fn build_runtime_instructions(
    harness: &str,
    model: Option<&str>,
    reasoning_effort: Option<&str>,
    agent_feedback: &str,
    pull_request_linking: bool,
) -> String {
    let harness_clean = to_single_line(harness);
    let model_clean = to_single_line(model.unwrap_or(""));
    let effort_clean = to_single_line(reasoning_effort.unwrap_or(""));
    let model_info = if !model_clean.is_empty() && !is_unnamed_setting(&model_clean) {
        format!(", as {model_clean}")
    } else {
        String::new()
    };
    let effort_info = if !effort_clean.is_empty() && !is_unnamed_setting(&effort_clean) {
        format!(" with {effort_clean} reasoning effort")
    } else {
        String::new()
    };
    let runtime_info = format!(
        "<runtime_info>In case you're asked: you are running in Ocean through the {harness_clean} harness{model_info}{effort_info}. No need to mention this otherwise. You can embed images, video, and audio using Markdown image syntax with absolute file paths. Link every other file you cite or produce by its absolute path, as in [http.ts:42](/abs/path/http.ts:42), so the user can open it in Ocean's files viewer.</runtime_info>"
    );
    let feedback_line = match agent_feedback {
        "on-request" => FEEDBACK_ON_REQUEST,
        "auto" => FEEDBACK_AUTO,
        _ => "",
    };
    let feedback = if feedback_line.is_empty() {
        String::new()
    } else {
        format!("\n{feedback_line}")
    };
    let linked = if pull_request_linking {
        format!("{runtime_info}\n\n{PULL_REQUEST_LINKING}")
    } else {
        runtime_info
    };
    format!("{linked}{feedback}")
}
