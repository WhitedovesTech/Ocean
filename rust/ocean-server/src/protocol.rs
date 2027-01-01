use std::collections::HashMap;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

pub const SOCKET_FRAME_PART_BYTES: usize = 48 * 1024;
const PART_PREFIX: char = '\u{001e}';
pub const MAX_ACK_WINDOW: usize = 4;

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(untagged)]
pub enum RequestId {
    String(String),
    Number(i64),
}

#[derive(Debug, Deserialize)]
#[serde(tag = "_tag")]
pub enum Incoming {
    Request {
        id: RequestId,
        tag: String,
        #[serde(default)]
        payload: Value,
        #[serde(default)]
        headers: Vec<(String, String)>,
        #[serde(default, rename = "isNotification")]
        is_notification: bool,
        #[serde(default)]
        discard: bool,
    },
    Ack {
        #[serde(rename = "requestId")]
        request_id: RequestId,
    },
    Interrupt {
        #[serde(rename = "requestId")]
        request_id: RequestId,
    },
    Ping,
    Eof,
}

#[derive(Debug, Serialize)]
#[serde(tag = "_tag")]
pub enum Outgoing {
    Chunk {
        #[serde(rename = "requestId")]
        request_id: RequestId,
        values: Vec<Value>,
    },
    Exit {
        #[serde(rename = "requestId")]
        request_id: RequestId,
        exit: Exit,
    },
    Pong,
}

#[derive(Debug, Serialize)]
#[serde(tag = "_tag")]
pub enum Exit {
    Success { value: Value },
    Failure { cause: Vec<Cause> },
}

#[derive(Debug, Serialize)]
#[serde(tag = "_tag")]
pub enum Cause {
    Fail {
        error: Value,
    },
    Interrupt {
        #[serde(rename = "fiberId")]
        fiber_id: u64,
    },
    /// A request the server could not read at all.
    Die {
        defect: Value,
    },
}

impl Outgoing {
    pub fn chunk(request_id: RequestId, values: Vec<Value>) -> Self {
        Self::Chunk { request_id, values }
    }

    pub fn success(request_id: RequestId, value: Value) -> Self {
        Self::Exit {
            request_id,
            exit: Exit::Success { value },
        }
    }

    pub fn failure(request_id: RequestId, error: Value) -> Self {
        Self::Exit {
            request_id,
            exit: Exit::Failure {
                cause: vec![Cause::Fail { error }],
            },
        }
    }

    pub fn defect(request_id: RequestId, defect: Value) -> Self {
        Self::Exit {
            request_id,
            exit: Exit::Failure {
                cause: vec![Cause::Die { defect }],
            },
        }
    }

    pub fn interrupted(request_id: RequestId, fiber_id: u64) -> Self {
        Self::Exit {
            request_id,
            exit: Exit::Failure {
                cause: vec![Cause::Interrupt { fiber_id }],
            },
        }
    }
}

pub fn parse_ack_window(raw: Option<&str>) -> usize {
    let Some(text) = raw else {
        return 1;
    };
    if text.is_empty() || !text.bytes().all(|b| b.is_ascii_digit()) {
        return 1;
    }
    text.parse::<usize>()
        .map_or(1, |value| value.clamp(1, MAX_ACK_WINDOW))
}

/// Splits outbound JSON frames on UTF-8 boundaries using the record-separator prefix
/// expected by clients that advertise `frameParts=1`.
pub fn split_socket_frame(frame: &str, part_bytes: usize) -> Vec<String> {
    let payload_cap = part_bytes.saturating_sub(PART_PREFIX.len_utf8());
    if frame.len() <= part_bytes || payload_cap == 0 {
        return vec![frame.to_string()];
    }

    let mut parts = Vec::new();
    let mut start = 0;
    while frame.len() - start > part_bytes {
        let mut end = start + payload_cap;
        while end > start && !frame.is_char_boundary(end) {
            end -= 1;
        }
        if end == start {
            break;
        }
        let mut part = String::with_capacity(PART_PREFIX.len_utf8() + (end - start));
        part.push(PART_PREFIX);
        part.push_str(&frame[start..end]);
        parts.push(part);
        start = end;
    }
    parts.push(frame[start..].to_string());
    parts
}

/// Interns `id`, `*Id`, and `*Ids` fields across records of a container object into an
/// `ids` table, matching the client's opt-in `withRecordIdTable` decoder.
pub fn intern_record_ids(container: &mut Map<String, Value>) -> Vec<Value> {
    let mut ids: Vec<Value> = Vec::new();
    let mut index: HashMap<String, usize> = HashMap::new();

    for value in container.values_mut() {
        match value {
            Value::Array(items) => {
                for item in items {
                    if let Some(record) = item.as_object_mut() {
                        intern_single_record(record, &mut ids, &mut index);
                    }
                }
            }
            Value::Object(record) => {
                intern_single_record(record, &mut ids, &mut index);
            }
            _ => {}
        }
    }

    ids
}

fn intern_single_record(
    record: &mut Map<String, Value>,
    ids: &mut Vec<Value>,
    index: &mut HashMap<String, usize>,
) {
    let keys: Vec<String> = record.keys().cloned().collect();
    for key in keys {
        if key == "id" || key.ends_with("Id") {
            if let Some(value) = record.get_mut(&key) {
                intern_scalar(value, ids, index);
            }
        } else if key.ends_with("Ids") {
            if let Some(Value::Array(entries)) = record.get_mut(&key) {
                for entry in entries {
                    intern_scalar(entry, ids, index);
                }
            }
        } else if key == "item"
            && let Some(Value::Object(nested)) = record.get_mut(&key)
        {
            intern_single_record(nested, ids, index);
        }
    }
}

fn intern_scalar(value: &mut Value, ids: &mut Vec<Value>, index: &mut HashMap<String, usize>) {
    let lookup_key = match value {
        Value::String(s) => format!("s:{s}"),
        Value::Number(n) => format!("n:{n}"),
        _ => return,
    };
    let pos = if let Some(&existing) = index.get(&lookup_key) {
        existing
    } else {
        let next = ids.len();
        ids.push(value.clone());
        index.insert(lookup_key, next);
        next
    };
    *value = Value::from(pos as u64);
}

#[cfg(test)]
mod tests {
    use super::{
        Cause, Exit, Incoming, Outgoing, RequestId, intern_record_ids, parse_ack_window,
        split_socket_frame,
    };
    use serde_json::{Value, json};

    #[test]
    fn request_and_stream_control_messages_decode() -> Result<(), serde_json::Error> {
        let request: Incoming = serde_json::from_value(json!({
            "_tag": "Request", "id": "12", "tag": "subscribeServerConfig",
            "payload": {}, "headers": []
        }))?;
        assert!(
            matches!(request, Incoming::Request { id: RequestId::String(id), .. } if id == "12")
        );
        let ack: Incoming = serde_json::from_value(json!({"_tag": "Ack", "requestId": 12}))?;
        assert!(matches!(
            ack,
            Incoming::Ack {
                request_id: RequestId::Number(12)
            }
        ));
        Ok(())
    }

    #[test]
    fn failures_use_effect_exit_and_cause_envelopes() -> Result<(), serde_json::Error> {
        let response = Outgoing::Exit {
            request_id: RequestId::String("12".into()),
            exit: Exit::Failure {
                cause: vec![Cause::Fail {
                    error: json!({"message": "unavailable"}),
                }],
            },
        };
        assert_eq!(
            serde_json::to_value(response)?,
            json!({
                "_tag": "Exit", "requestId": "12", "exit": {
                    "_tag": "Failure", "cause": [{"_tag": "Fail", "error": {"message": "unavailable"}}]
                }
            })
        );
        Ok(())
    }

    #[test]
    fn split_socket_frame_preserves_utf8_boundaries() {
        let input = "é".repeat(40); // 80 bytes
        let parts = split_socket_frame(&input, 20);
        assert!(parts.len() > 1);
        for (i, part) in parts.iter().enumerate() {
            assert!(part.len() <= 20);
            if i + 1 < parts.len() {
                assert!(part.starts_with('\u{001e}'));
            } else {
                assert!(!part.starts_with('\u{001e}'));
            }
        }
        let rejoined: String = parts
            .iter()
            .map(|p| p.strip_prefix('\u{001e}').unwrap_or(p))
            .collect();
        assert_eq!(rejoined, input);
    }

    #[test]
    fn ack_window_clamps_to_supported_range() {
        assert_eq!(parse_ack_window(None), 1);
        assert_eq!(parse_ack_window(Some("0")), 1);
        assert_eq!(parse_ack_window(Some("4")), 4);
        assert_eq!(parse_ack_window(Some("99")), 4);
        assert_eq!(parse_ack_window(Some("abc")), 1);
    }

    #[test]
    fn interns_record_ids_and_nested_item_ids() {
        let mut container = json!({
            "thread": { "id": "thr-1", "projectId": "proj-1" },
            "visibleTurnItems": [
                {
                    "sourceThreadId": "thr-1",
                    "sourceItemId": "item-1",
                    "item": { "id": "item-1", "threadId": "thr-1", "relatedIds": ["proj-1", "other"] }
                }
            ]
        });
        let ids = match container.as_object_mut() {
            Some(map) => intern_record_ids(map),
            None => Vec::new(),
        };
        assert!(ids.contains(&Value::String("thr-1".into())));
        assert!(ids.contains(&Value::String("proj-1".into())));
        assert!(ids.contains(&Value::String("item-1".into())));
        assert_eq!(
            container["thread"]["id"],
            container["visibleTurnItems"][0]["sourceThreadId"]
        );
    }
}
