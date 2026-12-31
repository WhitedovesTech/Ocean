//! The terminal methods: payload limits, errors and the calls into
//! `ocean-terminal`, matching `packages/contracts/src/terminal.ts`.

use std::{
    collections::BTreeMap,
    path::PathBuf,
    sync::{Arc, OnceLock},
};

use ocean_terminal::{
    AttachInput, Config, LaunchInput, ObserveInput, TerminalError, TerminalManager, WriteInput,
    WritePhase,
};
use serde_json::{Map, Value, json};

const MAX_ID_LENGTH: usize = 128;
const MAX_ENV_ENTRIES: usize = 128;
const MAX_ENV_VALUE_LENGTH: usize = 8_192;
const MAX_WRITE_LENGTH: usize = 65_536;

/// The server's terminals, created when first used.
#[derive(Default)]
pub struct Terminals {
    manager: OnceLock<Arc<TerminalManager>>,
}

impl Terminals {
    pub fn get(&self, state_dir: Option<PathBuf>) -> Arc<TerminalManager> {
        self.manager
            .get_or_init(|| {
                TerminalManager::new(Config {
                    history_dir: state_dir.map(|dir| dir.join("logs").join("terminals")),
                    ..Config::default()
                })
            })
            .clone()
    }

    /// The terminals, if any was ever used.
    pub fn existing(&self) -> Option<&Arc<TerminalManager>> {
        self.manager.get()
    }

    /// Kills every shell and writes history out.
    pub fn shutdown(&self) {
        if let Some(manager) = self.manager.get() {
            manager.shutdown();
        }
    }
}

pub fn is_terminal_method(tag: &str) -> bool {
    matches!(
        tag,
        "terminal.open"
            | "terminal.attach"
            | "terminal.observe"
            | "terminal.write"
            | "terminal.resize"
            | "terminal.clear"
            | "terminal.close"
            | "subscribeTerminalMetadata"
    )
}

/// A terminal request whose payload passed the contract's limits.
pub enum Request {
    Open(LaunchInput),
    Attach(AttachInput),
    Observe(ObserveInput),
    Write(WriteInput),
    Resize {
        thread_id: String,
        terminal_id: String,
        cols: u16,
        rows: u16,
    },
    Clear {
        thread_id: String,
        terminal_id: String,
    },
    Close {
        thread_id: String,
        terminal_id: Option<String>,
        delete_history: bool,
    },
    Metadata,
}

struct Fields<'a>(&'a Map<String, Value>);

type Invalid = String;

fn invalid(name: &str) -> Invalid {
    format!("Invalid terminal request: {name}")
}

impl Fields<'_> {
    fn value(&self, name: &str) -> Option<&Value> {
        self.0.get(name)
    }

    fn string(&self, name: &str) -> Result<Option<String>, Invalid> {
        match self.value(name) {
            None => Ok(None),
            Some(Value::String(value)) => Ok(Some(value.clone())),
            Some(_) => Err(invalid(name)),
        }
    }

    /// A required identifier, trimmed and at most `MAX_ID_LENGTH` long.
    fn id(&self, name: &str) -> Result<String, Invalid> {
        self.optional_id(name)?.ok_or_else(|| invalid(name))
    }

    fn optional_id(&self, name: &str) -> Result<Option<String>, Invalid> {
        let Some(value) = self.string(name)? else {
            return Ok(None);
        };
        let value = value.trim();
        if value.is_empty() || (name != "threadId" && length(value) > MAX_ID_LENGTH) {
            return Err(invalid(name));
        }
        Ok(Some(value.to_string()))
    }

    fn boolean(&self, name: &str) -> Result<Option<bool>, Invalid> {
        match self.value(name) {
            None => Ok(None),
            Some(Value::Bool(value)) => Ok(Some(*value)),
            Some(_) => Err(invalid(name)),
        }
    }

    fn integer(&self, name: &str, min: u64, max: u64) -> Result<Option<u64>, Invalid> {
        match self.value(name) {
            None => Ok(None),
            Some(value) => value
                .as_u64()
                .filter(|value| (min..=max).contains(value))
                .map(Some)
                .ok_or_else(|| invalid(name)),
        }
    }

    fn cols(&self) -> Result<Option<u16>, Invalid> {
        Ok(self.integer("cols", 1, 1000)?.map(|value| value as u16))
    }

    fn rows(&self) -> Result<Option<u16>, Invalid> {
        Ok(self.integer("rows", 1, 500)?.map(|value| value as u16))
    }

    fn non_blank(&self, name: &str) -> Result<Option<String>, Invalid> {
        match self.string(name)? {
            Some(value) if value.trim().is_empty() => Err(invalid(name)),
            value => Ok(value),
        }
    }

    /// `None` when absent, `Some(None)` when null.
    fn worktree_path(&self) -> Result<Option<Option<String>>, Invalid> {
        match self.value("worktreePath") {
            None => Ok(None),
            Some(Value::Null) => Ok(Some(None)),
            Some(_) => Ok(Some(self.non_blank("worktreePath")?)),
        }
    }

    fn env(&self) -> Result<BTreeMap<String, String>, Invalid> {
        let Some(value) = self.value("env") else {
            return Ok(BTreeMap::new());
        };
        let entries = value
            .as_object()
            .filter(|entries| entries.len() <= MAX_ENV_ENTRIES)
            .ok_or_else(|| invalid("env"))?;
        entries
            .iter()
            // As the server's schema does, a name outside the pattern is dropped.
            .filter(|(name, _)| is_env_name(name))
            .map(|(name, value)| match value.as_str() {
                Some(value) if length(value) <= MAX_ENV_VALUE_LENGTH => {
                    Ok((name.clone(), value.to_string()))
                }
                _ => Err(invalid("env")),
            })
            .collect()
    }

    fn observe(&self) -> Result<ObserveInput, Invalid> {
        Ok(ObserveInput {
            thread_id: self.id("threadId")?,
            terminal_id: self.id("terminalId")?,
            supports_sequence_state: self
                .boolean("supportsSnapshotSequenceState")?
                .unwrap_or(false),
            max_history_bytes: self
                .integer("maxHistoryBytes", 0, u64::MAX)?
                .map(|value| value as usize),
            after_sequence: self.integer("afterSequence", 0, u64::MAX)?,
            session_generation: self.optional_id("sessionGeneration")?,
        })
    }

    fn write(&self) -> Result<WriteInput, Invalid> {
        let data = self.string("data")?.ok_or_else(|| invalid("data"))?;
        if length(&data) > MAX_WRITE_LENGTH {
            return Err(invalid("data"));
        }
        let phase = |name: &str| -> Result<Option<WritePhase>, Invalid> {
            Ok(match self.string(name)?.as_deref() {
                None => None,
                Some("start") => Some(WritePhase::Start),
                Some("continue") => Some(WritePhase::Continue),
                Some("end") => Some(WritePhase::End),
                Some("abort") => Some(WritePhase::Abort),
                Some(_) => return Err(invalid(name)),
            })
        };
        let bracketed = phase("bracketedPaste")?;
        let plain = phase("plainWrite")?;
        if (plain == Some(WritePhase::Abort)) != data.is_empty() {
            return Err(invalid("data"));
        }
        Ok(WriteInput {
            thread_id: self.id("threadId")?,
            terminal_id: self.id("terminalId")?,
            data,
            phase: bracketed
                .map(|phase| (phase, true))
                .or(plain.map(|phase| (phase, false))),
            binary: self.boolean("binary")?.unwrap_or(false),
            reply: self.boolean("reply")?.unwrap_or(false),
            expected_pid: self
                .integer("expectedPid", 1, u64::from(u32::MAX))?
                .map(|value| value as u32),
        })
    }
}

fn is_env_name(name: &str) -> bool {
    let mut letters = name.chars();
    name.len() <= MAX_ID_LENGTH
        && letters
            .next()
            .is_some_and(|c| c == '_' || c.is_ascii_alphabetic())
        && letters.all(|c| c == '_' || c.is_ascii_alphanumeric())
}

/// The length JavaScript would report.
fn length(value: &str) -> usize {
    value.encode_utf16().count()
}

/// Why a request cannot be served: a payload outside the contract, or a form
/// this server does not support yet.
pub enum Refusal {
    Invalid(String),
    Unsupported(Value),
}

pub fn parse(tag: &str, payload: &Value) -> Result<Request, Refusal> {
    let empty = Map::new();
    let fields = Fields(payload.as_object().unwrap_or(&empty));
    // A provider's environment cannot be prepared here yet.
    if matches!(tag, "terminal.open" | "terminal.attach")
        && let Some(instance) = fields.value("providerInstanceId")
        && !instance.is_null()
    {
        return Err(Refusal::Unsupported(json!({
            "_tag": "TerminalProviderInstanceNotFoundError",
            "providerInstanceId": instance
        })));
    }
    parse_request(tag, &fields).map_err(Refusal::Invalid)
}

fn parse_request(tag: &str, fields: &Fields<'_>) -> Result<Request, Invalid> {
    Ok(match tag {
        "terminal.open" => Request::Open(LaunchInput {
            thread_id: fields.id("threadId")?,
            terminal_id: fields.id("terminalId")?,
            cwd: fields.non_blank("cwd")?.ok_or_else(|| invalid("cwd"))?,
            worktree_path: fields.worktree_path()?,
            cols: fields.cols()?,
            rows: fields.rows()?,
            env: fields.env()?,
        }),
        "terminal.attach" => Request::Attach(AttachInput {
            observe: fields.observe()?,
            cwd: fields.non_blank("cwd")?,
            worktree_path: fields.worktree_path()?,
            cols: fields.cols()?,
            rows: fields.rows()?,
            env: fields.env()?,
            restart_if_not_running: fields.boolean("restartIfNotRunning")?.unwrap_or(false),
            resume: fields.boolean("resume")?.unwrap_or(false),
        }),
        "terminal.observe" => Request::Observe(fields.observe()?),
        "terminal.write" => Request::Write(fields.write()?),
        "terminal.resize" => Request::Resize {
            thread_id: fields.id("threadId")?,
            terminal_id: fields.id("terminalId")?,
            cols: fields.cols()?.ok_or_else(|| invalid("cols"))?,
            rows: fields.rows()?.ok_or_else(|| invalid("rows"))?,
        },
        "terminal.clear" => Request::Clear {
            thread_id: fields.id("threadId")?,
            terminal_id: fields.id("terminalId")?,
        },
        "terminal.close" => Request::Close {
            thread_id: fields.id("threadId")?,
            terminal_id: fields.optional_id("terminalId")?,
            delete_history: fields.boolean("deleteHistory")?.unwrap_or(false),
        },
        _ => Request::Metadata,
    })
}

/// Runs a request that answers once. Blocking.
pub fn answer(
    manager: &Arc<TerminalManager>,
    request: &Request,
    viewer: &str,
    still_wanted: &dyn Fn() -> bool,
) -> Result<Value, Value> {
    let done = |result: Result<(), TerminalError>| {
        result
            .map(|()| Value::Null)
            .map_err(|error| error_value(&error))
    };
    match request {
        Request::Open(input) => {
            crate::worktree_restore::recovering(&input.thread_id, Some(&input.cwd), || {
                manager.open(input.clone())
            })
        }
        .map(|snapshot| serde_json::to_value(snapshot).unwrap_or(Value::Null))
        .map_err(|error| error_value(&error)),
        Request::Write(input) => done(manager.write(input, Some(viewer), still_wanted)),
        Request::Resize {
            thread_id,
            terminal_id,
            cols,
            rows,
        } => done(manager.resize(thread_id, terminal_id, *cols, *rows, Some(viewer))),
        Request::Clear {
            thread_id,
            terminal_id,
        } => done(manager.clear(thread_id, terminal_id)),
        Request::Close {
            thread_id,
            terminal_id,
            delete_history,
        } => {
            manager.close(thread_id, terminal_id.as_deref(), *delete_history);
            Ok(Value::Null)
        }
        // Streams are started by the socket.
        Request::Attach(_) | Request::Observe(_) | Request::Metadata => Err(json!({
            "_tag": "EnvironmentInternalError",
            "message": "A terminal stream cannot answer once."
        })),
    }
}

/// The error as the server's schema encodes it.
pub fn error_value(error: &TerminalError) -> Value {
    let session = |tag: &str, thread_id: &str, terminal_id: &str| json!({"_tag": tag, "threadId": thread_id, "terminalId": terminal_id});
    match error {
        TerminalError::CwdNotFound { cwd } => {
            json!({"_tag": "TerminalCwdNotFoundError", "cwd": cwd})
        }
        TerminalError::CwdNotDirectory { cwd } => {
            json!({"_tag": "TerminalCwdNotDirectoryError", "cwd": cwd})
        }
        TerminalError::History {
            thread_id,
            terminal_id,
        } => json!({
            "_tag": "TerminalHistoryError", "operation": "read",
            "threadId": thread_id, "terminalId": terminal_id
        }),
        TerminalError::SessionLookup {
            thread_id,
            terminal_id,
        } => session("TerminalSessionLookupError", thread_id, terminal_id),
        TerminalError::NotRunning {
            thread_id,
            terminal_id,
        } => session("TerminalNotRunningError", thread_id, terminal_id),
        TerminalError::Write {
            thread_id,
            terminal_id,
            pid,
            cause,
        } => json!({
            "_tag": "TerminalWriteError", "threadId": thread_id, "terminalId": terminal_id,
            "terminalPid": pid, "cause": cause
        }),
        TerminalError::Resize {
            thread_id,
            terminal_id,
            pid,
            cols,
            rows,
            cause,
        } => json!({
            "_tag": "TerminalResizeError", "threadId": thread_id, "terminalId": terminal_id,
            "terminalPid": pid, "cols": cols, "rows": rows, "cause": cause
        }),
        TerminalError::ProcessChanged => json!({"_tag": "TerminalProcessChangedError"}),
        TerminalError::Unavailable => {
            json!({"_tag": "EnvironmentInternalError", "message": error.to_string()})
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn payloads_outside_the_contract_are_refused() {
        let base = json!({"threadId": "t", "terminalId": "term-1", "cwd": "."});
        let with = |name: &str, value: Value| {
            let mut payload = base.clone();
            payload[name] = value;
            matches!(parse("terminal.open", &payload), Err(Refusal::Invalid(_)))
        };
        assert!(matches!(
            parse("terminal.open", &base),
            Ok(Request::Open(_))
        ));
        assert!(with("cols", json!(0)));
        assert!(with("cols", json!(1001)));
        assert!(with("rows", json!(501)));
        assert!(with("terminalId", json!("x".repeat(129))));
        assert!(with("threadId", json!("  ")));
        assert!(with("cwd", json!(" ")));
        assert!(!with("env", json!({"1BAD": "x"})));
        assert!(with("env", json!({"GOOD": "x".repeat(8_193)})));
        let write = |data: &str| {
            let payload = json!({"threadId": "t", "terminalId": "term-1", "data": data});
            parse("terminal.write", &payload).is_ok()
        };
        assert!(write("a"));
        assert!(!write(""));
        assert!(!write(&"x".repeat(MAX_WRITE_LENGTH + 1)));
    }
}
