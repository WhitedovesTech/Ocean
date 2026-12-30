//! Reusable MCP-over-ACP bridge trait matching `packages/provider-acp/src/server/mcpOverAcpBridge.ts`.

use serde_json::{Value, json};

use crate::live::LiveFuture;

/// Host-supplied handler for ACP `_mcp/*` requests (connect, message, disconnect, notification).
pub trait AcpMcpHandler: Send + Sync {
    fn connect<'a>(&'a self, params: &'a Value) -> LiveFuture<'a, Value>;
    fn message<'a>(&'a self, params: &'a Value) -> LiveFuture<'a, Value>;
    fn disconnect<'a>(&'a self, params: &'a Value) -> LiveFuture<'a, Value>;
    fn notification<'a>(&'a self, _params: &'a Value) -> LiveFuture<'a, ()> {
        Box::pin(async { Ok(()) })
    }
}

/// Default no-op bridge returning method-not-supported when the host has no MCP servers attached.
#[derive(Debug, Default)]
pub struct DisabledAcpMcpHandler;

impl AcpMcpHandler for DisabledAcpMcpHandler {
    fn connect<'a>(&'a self, _params: &'a Value) -> LiveFuture<'a, Value> {
        Box::pin(async { Ok(json!({ "ok": false, "error": "MCP bridge disabled" })) })
    }

    fn message<'a>(&'a self, _params: &'a Value) -> LiveFuture<'a, Value> {
        Box::pin(async { Ok(json!({ "ok": false, "error": "MCP bridge disabled" })) })
    }

    fn disconnect<'a>(&'a self, _params: &'a Value) -> LiveFuture<'a, Value> {
        Box::pin(async { Ok(json!({})) })
    }
}
