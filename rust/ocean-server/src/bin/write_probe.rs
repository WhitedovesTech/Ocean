#![forbid(unsafe_code)]

use std::{
    error::Error,
    io::{BufRead, Read, Write},
    path::{Path, PathBuf},
};

use ocean_server::{
    commands::{self, DispatchContext},
    ownership::{OwnerLock, OwnershipError},
    writer::{CommitOutcome, WriteFaultPoint, WriterError, WriterHandle},
};
use serde_json::{Value, json};

#[path = "write_probe/effects.rs"]
mod effects;

fn main() -> Result<(), Box<dyn Error>> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let Some(cmd) = args.first().map(String::as_str) else {
        return Err(
            "Usage: write_probe <hold-lock|dispatch|dispatch-batch|apply-events|search-text|effects> ..."
                .into(),
        );
    };
    match cmd {
        "hold-lock" => run_hold_lock(&args[1..]),
        "dispatch" => run_dispatch(&args[1..]),
        "dispatch-batch" => run_dispatch_batch(&args[1..]),
        "apply-events" => run_apply_events(&args[1..]),
        "search-text" => run_search_text(),
        "effects" => effects::run(flag_value(&args[1..], "--db").ok_or("Missing --db")?),
        other => Err(format!("Unknown subcommand: {other}").into()),
    }
}

fn flag_value<'a>(args: &'a [String], name: &str) -> Option<&'a str> {
    let mut i = 0;
    while i + 1 < args.len() {
        if args[i] == name {
            return Some(args[i + 1].as_str());
        }
        i += 1;
    }
    None
}

fn has_flag(args: &[String], name: &str) -> bool {
    args.iter().any(|a| a == name)
}

fn parse_fault(raw: Option<&str>) -> Result<Option<WriteFaultPoint>, String> {
    match raw {
        None => Ok(None),
        Some("before-begin") => Ok(Some(WriteFaultPoint::BeforeBegin)),
        Some("after-events-before-commit") => Ok(Some(WriteFaultPoint::AfterEventsBeforeCommit)),
        Some("after-commit") => Ok(Some(WriteFaultPoint::AfterCommit)),
        Some(other) => Err(format!("Unknown fault point: {other}")),
    }
}

fn run_hold_lock(args: &[String]) -> Result<(), Box<dyn Error>> {
    let Some(dir_raw) = args.first() else {
        return Err("Usage: write_probe hold-lock <state-dir>".into());
    };
    let lock = match OwnerLock::acquire(Path::new(dir_raw)) {
        Ok(lock) => lock,
        Err(err @ OwnershipError::AlreadyOwned { .. }) => {
            eprintln!("{err}");
            std::process::exit(78);
        }
        Err(err) => return Err(err.into()),
    };
    let mut out = std::io::stdout();
    writeln!(out, "LOCKED {}", lock.path().display())?;
    out.flush()?;
    let stdin = std::io::stdin();
    let mut line = String::new();
    let _ = stdin.lock().read_line(&mut line);
    drop(lock);
    Ok(())
}

fn outcome_to_json(outcome: &CommitOutcome) -> Value {
    let events: Vec<Value> = outcome
        .stored_events
        .iter()
        .map(|se| {
            json!({
                "sequence": se.sequence,
                "commandId": se.command_id,
                "eventId": se.event.event_id,
                "threadId": se.event.thread_id,
                "eventType": se.event.event_type,
                "occurredAt": se.event.occurred_at,
                "actorKind": se.event.actor_kind(),
                "payload": se.event.payload,
                "metadata": se.event.metadata_json(),
            })
        })
        .collect();
    json!({
        "ok": true,
        "committed": outcome.committed,
        "replayed": outcome.replayed,
        "cancelledEffectCount": outcome.cancelled_effect_count,
        "receipt": {
            "commandId": outcome.receipt.command_id,
            "threadId": outcome.receipt.thread_id,
            "commandType": outcome.receipt.command_type,
            "acceptedAt": outcome.receipt.accepted_at,
            "resultSequence": outcome.receipt.result_sequence,
            "status": outcome.receipt.status,
            "error": outcome.receipt.error,
        },
        "events": events,
        "stats": {
            "walBytesBefore": outcome.stats.wal_bytes_before,
            "walBytesAfter": outcome.stats.wal_bytes_after,
            "dbBytesBefore": outcome.stats.db_bytes_before,
            "dbBytesAfter": outcome.stats.db_bytes_after,
            "commitsTotal": outcome.stats.commits_total,
            "rollbacksTotal": outcome.stats.rollbacks_total,
            "replaysTotal": outcome.stats.replays_total,
            "elapsedUs": outcome.stats.elapsed_us,
        }
    })
}

fn execute_one(
    writer: &WriterHandle,
    payload: Value,
    clock_iso: Option<&str>,
    thread_groups_enabled: bool,
    fault: Option<WriteFaultPoint>,
    record_rejection: bool,
) -> (Value, bool) {
    let command_id = payload
        .get("commandId")
        .and_then(Value::as_str)
        .unwrap_or("missing")
        .to_string();
    let thread_id = commands::command_thread_id(&payload)
        .unwrap_or("unknown")
        .to_string();
    let mut ctx = match clock_iso {
        Some(iso) => match DispatchContext::fixed(iso, thread_groups_enabled) {
            Some(c) => c,
            None => {
                return (
                    json!({ "ok": false, "kind": "invalid_clock", "message": "Invalid --clock ISO timestamp" }),
                    false,
                );
            }
        },
        None => DispatchContext::from_system_clock(thread_groups_enabled),
    };
    ctx.fault_point = fault;
    let payload_for_plan = payload.clone();
    match writer.execute_command(command_id.clone(), move |conn| {
        commands::plan_dispatch_command(conn, &payload_for_plan, &ctx)
    }) {
        Ok(outcome) => (outcome_to_json(&outcome), false),
        Err(WriterError::FaultInjected(point)) => (
            json!({
                "ok": false,
                "kind": "fault",
                "faultPoint": format!("{point:?}")
            }),
            true,
        ),
        Err(WriterError::Busy(msg)) => (
            json!({ "ok": false, "kind": "busy", "message": msg }),
            false,
        ),
        Err(WriterError::Full(msg)) => (
            json!({ "ok": false, "kind": "full", "message": msg }),
            false,
        ),
        Err(WriterError::Rejected {
            command_id: cid,
            command_type: ctype,
            message,
        }) => {
            if record_rejection {
                let accepted_at = clock_iso
                    .map(ToOwned::to_owned)
                    .unwrap_or_else(ocean_server::time::now_iso_utc);
                let _ = writer.commit_rejected(ocean_server::writer::CommandReceipt {
                    command_id: cid.clone(),
                    thread_id,
                    command_type: ctype.clone(),
                    accepted_at,
                    result_sequence: 0,
                    status: "rejected".to_string(),
                    error: Some(message.clone()),
                });
            }
            (
                json!({
                    "ok": false,
                    "kind": "rejected",
                    "commandId": cid,
                    "commandType": ctype,
                    "message": message
                }),
                false,
            )
        }
        Err(other) => (
            json!({ "ok": false, "kind": "error", "message": other.to_string() }),
            false,
        ),
    }
}

fn run_dispatch(args: &[String]) -> Result<(), Box<dyn Error>> {
    let db = PathBuf::from(flag_value(args, "--db").ok_or("Missing --db")?);
    let state_dir = PathBuf::from(flag_value(args, "--state-dir").ok_or("Missing --state-dir")?);
    let clock = flag_value(args, "--clock");
    let thread_groups = has_flag(args, "--thread-groups");
    let fault = parse_fault(flag_value(args, "--fault"))?;
    let crash_on_fault = has_flag(args, "--crash-on-fault");
    let record_rejection = has_flag(args, "--record-rejection");
    let max_pages: Option<i64> = flag_value(args, "--max-pages").and_then(|v| v.parse().ok());
    let json_arg = args.last().ok_or("Missing command JSON argument")?;
    let payload: Value = if json_arg == "-" {
        let mut buf = String::new();
        std::io::stdin().read_to_string(&mut buf)?;
        serde_json::from_str(&buf)?
    } else {
        serde_json::from_str(json_arg)?
    };

    let lock = OwnerLock::acquire(&state_dir)?;
    let writer = WriterHandle::open(db, lock)?;
    if let Some(pages) = max_pages {
        writer.set_max_page_count(pages)?;
    }
    let (result, hit_fault) = execute_one(
        &writer,
        payload,
        clock,
        thread_groups,
        fault,
        record_rejection,
    );
    if hit_fault && crash_on_fault {
        std::process::exit(99);
    }
    println!("{result}");
    writer.shutdown();
    Ok(())
}

fn run_dispatch_batch(args: &[String]) -> Result<(), Box<dyn Error>> {
    let db = PathBuf::from(flag_value(args, "--db").ok_or("Missing --db")?);
    let state_dir = PathBuf::from(flag_value(args, "--state-dir").ok_or("Missing --state-dir")?);
    let default_clock = flag_value(args, "--clock");
    let default_groups = has_flag(args, "--thread-groups");

    let lock = OwnerLock::acquire(&state_dir)?;
    let writer = WriterHandle::open(db, lock)?;
    let stdin = std::io::stdin();
    let mut stdout = std::io::stdout();
    for line in stdin.lock().lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        let envelope: Value = serde_json::from_str(&line)?;
        let (payload, clock, groups, record_rejection) = match envelope.get("command") {
            Some(cmd) => (
                cmd.clone(),
                envelope
                    .get("clock")
                    .and_then(Value::as_str)
                    .or(default_clock),
                envelope
                    .get("threadGroupsEnabled")
                    .and_then(Value::as_bool)
                    .unwrap_or(default_groups),
                envelope
                    .get("recordRejection")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
            ),
            None => (envelope, default_clock, default_groups, false),
        };
        let (res, _) = execute_one(&writer, payload, clock, groups, None, record_rejection);
        writeln!(stdout, "{res}")?;
        stdout.flush()?;
    }
    writer.shutdown();
    Ok(())
}

fn run_apply_events(args: &[String]) -> Result<(), Box<dyn Error>> {
    let db = PathBuf::from(flag_value(args, "--db").ok_or("Missing --db")?);
    let state_dir = PathBuf::from(flag_value(args, "--state-dir").ok_or("Missing --state-dir")?);
    let lock = OwnerLock::acquire(&state_dir)?;
    let writer = WriterHandle::open(db, lock)?;
    let mut raw = String::new();
    std::io::stdin().read_to_string(&mut raw)?;
    let items: Vec<Value> = serde_json::from_str(&raw)?;
    let mut grouped: Vec<(
        String,
        String,
        String,
        Vec<ocean_server::writer::PendingEvent>,
    )> = Vec::new();
    for item in items {
        let cmd_id = item
            .get("commandId")
            .and_then(Value::as_str)
            .unwrap_or("replay-cmd")
            .to_string();
        let thread_id = item
            .get("threadId")
            .and_then(Value::as_str)
            .unwrap_or("unknown")
            .to_string();
        let occurred_at = item
            .get("occurredAt")
            .and_then(Value::as_str)
            .unwrap_or("1970-01-01T00:00:00.000Z")
            .to_string();
        let ev = ocean_server::writer::PendingEvent {
            event_id: item
                .get("eventId")
                .and_then(Value::as_str)
                .unwrap_or("ev")
                .to_string(),
            thread_id: thread_id.clone(),
            event_type: item
                .get("eventType")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            occurred_at: occurred_at.clone(),
            payload: item.get("payload").cloned().unwrap_or(Value::Null),
            run_id: item.get("runId").and_then(Value::as_str).map(String::from),
            node_id: item.get("nodeId").and_then(Value::as_str).map(String::from),
            driver: item.get("driver").and_then(Value::as_str).map(String::from),
            provider_instance_id: item
                .get("providerInstanceId")
                .and_then(Value::as_str)
                .map(String::from),
            raw_event_id: item
                .get("rawEventId")
                .and_then(Value::as_str)
                .map(String::from),
            cleanup: item.get("cleanup").and_then(Value::as_bool),
        };
        if let Some(last) = grouped.last_mut()
            && last.0 == cmd_id
        {
            last.3.push(ev);
        } else {
            grouped.push((cmd_id, thread_id, occurred_at, vec![ev]));
        }
    }
    let mut committed = 0usize;
    let mut event_count = 0usize;
    for (cmd_id, thread_id, accepted_at, events) in grouped {
        event_count += events.len();
        let cid_clone = cmd_id.clone();
        writer.execute_command(cmd_id, move |conn| {
            // These events are Node's stored ones, already positioned. Record
            // their positions so the writer keeps them.
            for event in &events {
                if event.event_type == "turn-item.updated" {
                    conn.execute(
                        "INSERT OR REPLACE INTO orchestration_v2_turn_item_positions
                           (thread_id, turn_item_id, ordinal) VALUES (?1, ?2, ?3)",
                        (
                            &event.thread_id,
                            event.payload.get("id").and_then(Value::as_str),
                            event.payload.get("ordinal").and_then(Value::as_i64),
                        ),
                    )
                    .map_err(ocean_server::writer::WriterError::from_sqlite)?;
                }
            }
            Ok(ocean_server::writer::CommitCommandPlan {
                command_id: cid_clone,
                thread_id,
                command_type: "replay.apply".to_string(),
                accepted_at,
                events,
                effects: Vec::new(),
                cancel_unsettled_effects: None,
                keep_stored_context_usage: false,
                fault_point: None,
            })
        })?;
        committed += 1;
    }
    writer.shutdown();
    println!(
        "{}",
        json!({ "ok": true, "commands": committed, "events": event_count })
    );
    Ok(())
}

fn run_search_text() -> Result<(), Box<dyn Error>> {
    let mut raw = String::new();
    std::io::stdin().read_to_string(&mut raw)?;
    let inputs: Vec<String> = serde_json::from_str(&raw)?;
    let results: Vec<Value> = inputs
        .iter()
        .map(|text| {
            let search_text = ocean_server::message_search::readable_search_text(text);
            let plain = ocean_server::message_search::plain_search_text(text);
            let cjk = ocean_server::message_search::cjk_search_pairs(
                search_text.as_deref().unwrap_or(text),
            );
            json!({
                "searchText": search_text,
                "plain": plain,
                "cjkBigrams": cjk,
            })
        })
        .collect();
    println!("{}", Value::Array(results));
    Ok(())
}
