//! A tool's outcome as a `tools/call` result, shaped as Node shapes it.

use serde_json::Value;

use super::{catalog::Tool, ordered::write_as};

/// A declared failure: the model reads why and can act on it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Failure {
    /// The failure's schema tag.
    pub(super) tag: &'static str,
    pub(super) message: String,
    /// The whole failure, which tools that return their failures answer with.
    pub(super) json: String,
}

impl Failure {
    /// Node's `OrchestratorMcpFailure`.
    pub(super) fn orchestrator(code: &str, message: impl AsRef<str>) -> Self {
        Self {
            tag: "OrchestratorMcpFailure",
            message: message.as_ref().to_string(),
            json: format!(
                r#"{{"_tag":"OrchestratorMcpFailure","code":{},"message":{}}}"#,
                Value::from(code),
                Value::from(message.as_ref())
            ),
        }
    }

    pub(super) fn invalid(message: impl AsRef<str>) -> Self {
        Self::orchestrator("invalid_request", message)
    }

    pub(super) fn failed(message: impl AsRef<str>) -> Self {
        Self::orchestrator("orchestration_error", message)
    }
}

pub(super) type Outcome = Result<Value, Failure>;

/// A successful result whose JSON text is already written.
pub(super) fn written(structured: &str) -> String {
    format!(
        r#""content":[{{"type":"text","text":{}}}],"structuredContent":{structured},"isError":false"#,
        Value::from(structured)
    )
}

/// The fields of the result object.
pub(super) fn fields(tool: &Tool, outcome: Outcome) -> String {
    match outcome {
        Ok(value) => {
            let mut structured = String::new();
            write_as(&value, tool.output.as_ref(), &mut structured);
            written(&structured)
        }
        Err(failure) => format!(
            r#""_meta":{{"website.effect/toolError":{{"kind":"failure","tag":{}}}}},"content":[{{"type":"text","text":{}}}],"isError":true"#,
            Value::from(failure.tag),
            Value::from(if tool.returns_failures {
                failure.json
            } else {
                failure.message
            })
        ),
    }
}
