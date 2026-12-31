//! The "always allow" a person gave one of Ocean's tools in a project, kept in
//! `codexMcpToolApprovals` as Node keeps it.

use std::sync::Arc;

use ocean_providers::live::ToolApprovals;
use serde_json::Value;

use super::{Mcp, catalog};
use crate::settings_write;

pub(super) struct Saved(pub(super) Arc<Mcp>);

impl ToolApprovals for Saved {
    fn saved(&self, approval: &Value) -> Option<bool> {
        // Only an approval of a tool this server knows can be kept.
        catalog::find(approval["tool"].as_str()?)?;
        let held = self.0.setting("codexMcpToolApprovals");
        Some(held.as_array().into_iter().flatten().any(|held| {
            ["projectId", "instanceId", "server", "tool"]
                .iter()
                .all(|key| held[key] == approval[key])
        }))
    }

    fn save(&self, approval: &Value) -> bool {
        self.0
            .settings
            .edit_settings(|root| settings_write::remember_tool_approval(root, approval))
            .is_ok()
    }
}
