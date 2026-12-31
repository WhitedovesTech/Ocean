//! A webhook request: checked, logged and run, or held for a while so that
//! requests like it run once (`triggerWebhook`, `webhookDedupe.ts`).

use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::{
    Arc, Condvar, Mutex,
    atomic::{AtomicBool, Ordering},
};

use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};

use super::{
    Job, ScheduledTasks, TaskError, input,
    json::{self as ordered, Json, js_trim},
    lock,
    run::{Delivery, Stopped, Trigger},
    store,
    template::{self, Request},
};
use crate::schedule;

const DELIVERY_RETENTION: i64 = 50;
const BUCKET_RETENTION: i64 = 20;
const LOGS_PER_MINUTE: usize = 10;
const MAX_QUEUED_PER_TASK: i64 = 20;
const RATE_PER_MINUTE: usize = 60;
const LOGGED_BYTES: usize = 64 * 1024;
const LOGGED_PROMPT_UNITS: usize = 64 * 1024;
const PROMPT_UNITS: usize = 120_000;
const PROMPT_TOO_LONG: &str = "The filled-in prompt is too long.";
const RELAY: &str = "delivery:relay:";

/// A request as the route received it.
pub struct Incoming {
    pub hook_id: String,
    pub token: String,
    /// The headers' names lower-cased; the path is filled in here.
    pub request: Request,
    pub body: Vec<u8>,
    pub relay_delivery_id: Option<String>,
    pub received_at: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Delivered {
    /// `outcome` is `accepted`, `duplicate`, `coalesced`, `prompt_too_long`
    /// or `filtered`.
    Accepted {
        delivery_id: String,
        outcome: &'static str,
    },
    NotFound,
    RejectedSignature,
    Disabled,
    /// `rate_limited` or `queue_full`.
    RateLimited(&'static str),
    Expired,
}

/// One minute of accepted requests.
#[derive(Default)]
struct Window {
    accepted: Vec<(i64, u64)>,
    rejected_logged: bool,
}

#[derive(Default)]
struct Memory {
    runs: HashMap<String, Window>,
    checks: HashMap<String, Window>,
    dedupe_logs: HashMap<String, Vec<i64>>,
    filtered_logs: HashMap<String, Vec<i64>>,
    /// Immediate deliveries waiting or running, by task and its creation.
    queued: HashMap<String, i64>,
    permits: HashMap<String, Arc<Permit>>,
    draining: HashSet<String>,
    serial: u64,
}

/// What this process remembers about the hooks between requests.
#[derive(Default)]
pub(crate) struct State(Mutex<Memory>);

impl State {
    pub(crate) fn forget(&self, task_id: &str) {
        let mut memory = lock(&self.0);
        memory.runs.remove(task_id);
        memory.checks.remove(task_id);
        memory.dedupe_logs.remove(task_id);
        memory.filtered_logs.remove(task_id);
        memory.permits.remove(task_id);
    }

    /// A sliding minute. `Err(true)` is the first refusal of a flood.
    fn take(&self, checks: bool, task_id: &str, now: i64) -> Result<u64, bool> {
        let mut memory = lock(&self.0);
        memory.serial += 1;
        let serial = memory.serial;
        let windows = if checks {
            &mut memory.checks
        } else {
            &mut memory.runs
        };
        let window = windows.entry(task_id.to_string()).or_default();
        window.accepted.retain(|(at, _)| now - at < 60_000);
        if window.accepted.len() >= RATE_PER_MINUTE {
            let first = !window.rejected_logged;
            window.rejected_logged = true;
            return Err(first);
        }
        window.accepted.push((now, serial));
        window.rejected_logged = false;
        Ok(serial)
    }

    fn give_back(&self, task_id: &str, serial: u64) {
        if let Some(window) = lock(&self.0).checks.get_mut(task_id) {
            window.accepted.retain(|(_, taken)| *taken != serial);
        }
    }

    fn log_slot(&self, filtered: bool, task_id: &str, now: i64) -> bool {
        let mut memory = lock(&self.0);
        let logs = if filtered {
            &mut memory.filtered_logs
        } else {
            &mut memory.dedupe_logs
        };
        let recent = logs.entry(task_id.to_string()).or_default();
        recent.retain(|at| now - at < 60_000);
        let free = recent.len() < LOGS_PER_MINUTE;
        if free {
            recent.push(now);
        }
        free
    }

    fn running(&self, task_id: &str, now: i64) -> usize {
        lock(&self.0).runs.get(task_id).map_or(0, |window| {
            window
                .accepted
                .iter()
                .filter(|(at, _)| now - at < 60_000)
                .count()
        })
    }

    fn queued(&self, key: &str) -> i64 {
        lock(&self.0).queued.get(key).copied().unwrap_or(0)
    }

    fn count(&self, key: &str, by: i64) {
        let mut memory = lock(&self.0);
        let count = memory.queued.get(key).copied().unwrap_or(0) + by;
        if count <= 0 {
            memory.queued.remove(key);
        } else {
            memory.queued.insert(key.to_string(), count);
        }
    }

    /// A place in the task's line: its runs go one at a time, in the order
    /// their places were taken.
    fn place(&self, task_id: &str) -> Place {
        let permit = lock(&self.0)
            .permits
            .entry(task_id.to_string())
            .or_default()
            .clone();
        let ticket = {
            let mut line = lock(&permit.line);
            line.next += 1;
            line.next - 1
        };
        Place { permit, ticket }
    }
}

#[derive(Default)]
struct Line {
    next: u64,
    serving: u64,
    left: BTreeSet<u64>,
}

#[derive(Default)]
struct Permit {
    line: Mutex<Line>,
    moved: Condvar,
}

pub(crate) struct Place {
    permit: Arc<Permit>,
    ticket: u64,
}

impl Place {
    fn wait(&self) {
        let mut line = lock(&self.permit.line);
        while line.serving != self.ticket {
            line = self
                .permit
                .moved
                .wait(line)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
        }
    }
}

impl Drop for Place {
    fn drop(&mut self) {
        let mut line = lock(&self.permit.line);
        line.left.insert(self.ticket);
        loop {
            let serving = line.serving;
            if !line.left.remove(&serving) {
                break;
            }
            line.serving += 1;
        }
        self.permit.moved.notify_all();
    }
}

/// An accepted delivery waiting to run.
pub struct Immediate {
    task: Value,
    delivery_id: String,
    prompt: String,
    queue: Queued,
    place: Place,
}

/// Counts a delivery against its task's queue until it is gone.
struct Queued {
    tasks: ScheduledTasks,
    key: String,
}

impl Drop for Queued {
    fn drop(&mut self) {
        self.tasks.inner.hooks.count(&self.key, -1);
    }
}

/// An object as JSON text, its keys in the order given.
fn object_text<'a>(fields: impl Iterator<Item = (&'a str, &'a str)>) -> String {
    let quoted = |text: &str| serde_json::to_string(text).unwrap_or_default();
    let fields: Vec<String> = fields
        .map(|(key, value)| format!("{}:{}", quoted(key), quoted(value)))
        .collect();
    format!("{{{}}}", fields.join(","))
}

fn request_text(request: &Request) -> String {
    let quoted = |text: &str| serde_json::to_string(text).unwrap_or_default();
    format!(
        "{{\"method\":{},\"path\":{},\"query\":{},\"headers\":{},\"bodyText\":{}}}",
        quoted(&request.method),
        quoted(&request.path),
        quoted(&request.query),
        object_text(
            request
                .headers
                .iter()
                .map(|(name, value)| (name.as_str(), value.as_str()))
        ),
        quoted(&request.body_text),
    )
}

fn request_of(text: &str) -> Option<Request> {
    let Json::Object(fields) = ordered::parse(text)? else {
        return None;
    };
    let field = |key: &str| fields.iter().find(|(name, _)| name == key).map(|f| &f.1);
    let string = |key: &str| match field(key) {
        Some(Json::String(value)) => Some(value.clone()),
        _ => None,
    };
    let Some(Json::Object(headers)) = field("headers") else {
        return None;
    };
    let headers = headers
        .iter()
        .map(|(name, value)| match value {
            Json::String(value) => Some((name.clone(), value.clone())),
            _ => None,
        })
        .collect::<Option<Vec<_>>>()?;
    Some(Request {
        method: string("method")?,
        path: string("path")?,
        query: string("query")?,
        headers,
        body_text: string("bodyText")?,
    })
}

/// The first 64 KiB, without a character the limit split.
fn logged_body(body: &[u8], text: &str) -> (String, bool) {
    if body.len() <= LOGGED_BYTES {
        return (text.to_string(), false);
    }
    let head = &body[..LOGGED_BYTES];
    let end = match std::str::from_utf8(head) {
        Err(error) if error.error_len().is_none() => error.valid_up_to(),
        _ => head.len(),
    };
    let head = String::from_utf8_lossy(&head[..end]);
    (
        head.strip_prefix('\u{feff}').unwrap_or(&head).to_string(),
        true,
    )
}

/// At most 64 Ki UTF-16 units, without half a pair.
fn logged_prompt(prompt: &str) -> String {
    let mut units = 0;
    prompt
        .chars()
        .take_while(|c| {
            units += c.len_utf16();
            units <= LOGGED_PROMPT_UNITS
        })
        .collect()
}

fn bucket(outcome: &str, error: Option<&str>) -> &'static str {
    if outcome == "filtered" {
        "filtered"
    } else if matches!(outcome, "duplicate" | "coalesced" | "rate_limited")
        || error == Some(PROMPT_TOO_LONG)
    {
        "dedupe"
    } else {
        "main"
    }
}

/// Each kind of suppression keeps its own rows, never a run's history.
fn prune(conn: &Connection, task_id: &str, kind: &str) -> rusqlite::Result<()> {
    let of_row = "CASE WHEN outcome = 'filtered' THEN 'filtered'
        WHEN outcome IN ('duplicate', 'coalesced', 'rate_limited')
          OR error = 'The filled-in prompt is too long.' THEN 'dedupe'
        ELSE 'main' END";
    let keep = if kind == "main" {
        DELIVERY_RETENTION
    } else {
        BUCKET_RETENTION
    };
    conn.execute(
        &format!(
            "DELETE FROM scheduled_task_webhook_deliveries
             WHERE task_id = ?1 AND {of_row} = ?2 AND delivery_id NOT IN (
               SELECT delivery_id FROM scheduled_task_webhook_deliveries
               WHERE task_id = ?1 AND {of_row} = ?2
               ORDER BY received_at DESC, rowid DESC LIMIT ?3)"
        ),
        params![task_id, kind, keep],
    )
    .map(drop)
}

#[derive(Default)]
struct Details<'a> {
    signed: bool,
    missing: &'a [String],
    prompt: Option<&'a str>,
    error: Option<&'a str>,
}

/// What every line of one request's log shares.
struct Arrival<'a> {
    delivery_id: &'a str,
    task_id: &'a str,
    received_at: String,
    incoming: &'a Incoming,
}

impl Arrival<'_> {
    fn log(&self, conn: &Connection, outcome: &str, details: &Details<'_>) -> rusqlite::Result<()> {
        let request = &self.incoming.request;
        let (body, truncated) = logged_body(&self.incoming.body, &request.body_text);
        let headers = template::redact_headers(&request.headers);
        // A deleted task takes no deliveries. A held request retried after a
        // rate limit keeps its id, and the newer attempt replaces the line.
        conn.execute(
            "INSERT INTO scheduled_task_webhook_deliveries (
               delivery_id, task_id, received_at, method, query, headers_json, body,
               body_bytes, body_truncated, outcome, signature_verified,
               missing_fields_json, rendered_prompt, error
             )
             SELECT ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14
             WHERE EXISTS (SELECT 1 FROM scheduled_tasks WHERE task_id = ?2)
             ON CONFLICT (delivery_id) DO UPDATE SET
               outcome = excluded.outcome,
               signature_verified = excluded.signature_verified,
               missing_fields_json = excluded.missing_fields_json,
               rendered_prompt = excluded.rendered_prompt,
               error = excluded.error",
            params![
                self.delivery_id,
                self.task_id,
                self.received_at,
                request.method,
                template::redact_query(&request.query),
                object_text(headers.iter().map(|(n, v)| (n.as_str(), v.as_str()))),
                body,
                self.incoming.body.len() as i64,
                truncated,
                outcome,
                details.signed,
                json!(details.missing).to_string(),
                details.prompt.map(logged_prompt),
                details.error,
            ],
        )?;
        prune(conn, self.task_id, bucket(outcome, details.error))
    }
}

/// The hash of a key template's values, or nothing when one is missing.
fn key(template: &Value, request: &Request) -> String {
    let Some(template) = template.as_str() else {
        return String::new();
    };
    let rendered = template::render(template, request, "", true);
    if !rendered.missing.is_empty() || rendered.prompt.is_empty() {
        return String::new();
    }
    Sha256::digest(rendered.prompt.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn has_replay(conn: &Connection, task_id: &str, key: &str, now: i64) -> rusqlite::Result<bool> {
    if key.is_empty() {
        return Ok(false);
    }
    conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM scheduled_task_webhook_replay_keys
           WHERE task_id = ?1 AND replay_key = ?2 AND expires_at > ?3)",
        params![task_id, key, now],
        |row| row.get(0),
    )
}

fn claim_replay(
    conn: &Connection,
    task_id: &str,
    key: &str,
    delivery_id: &str,
    now: i64,
) -> rusqlite::Result<()> {
    if key.is_empty() {
        return Ok(());
    }
    conn.execute(
        "DELETE FROM scheduled_task_webhook_replay_keys WHERE expires_at <= ?1",
        [now],
    )?;
    conn.execute(
        "INSERT INTO scheduled_task_webhook_replay_keys (task_id, replay_key, delivery_id, expires_at)
         VALUES (?1, ?2, ?3, ?4)",
        params![task_id, key, delivery_id, now + 7 * 24 * 60 * 60 * 1000],
    )
    .map(drop)
}

/// Why a delivery was not admitted; its transaction is rolled back.
enum Refused {
    Rate { first: bool },
    QueueFull,
    Database(rusqlite::Error),
}

impl From<rusqlite::Error> for Refused {
    fn from(error: rusqlite::Error) -> Self {
        Self::Database(error)
    }
}

enum Deduped {
    Run,
    Duplicate,
    Pending,
    Coalesced,
}

/// Whether the delivery's task has room for one more.
fn capacity(
    tasks: &ScheduledTasks,
    conn: &Connection,
    task_id: &str,
    queue_key: &str,
) -> Result<(), Refused> {
    let waiting: i64 = conn.query_row(
        "SELECT COUNT(*) FROM scheduled_task_webhook_pending
         WHERE task_id = ?1 AND state IN ('pending', 'dispatching', 'running')",
        [task_id],
        |row| row.get(0),
    )?;
    if waiting + tasks.inner.hooks.queued(queue_key) >= MAX_QUEUED_PER_TASK {
        return Err(Refused::QueueFull);
    }
    Ok(())
}

impl ScheduledTasks {
    /// Checks, logs and admits a request. What is to run is answered as a job,
    /// so the sender hears back first.
    pub fn trigger_webhook(
        &self,
        mut incoming: Incoming,
    ) -> Result<(Delivered, Option<Job>), TaskError> {
        let Some(id) = input::text(&json!(incoming.hook_id)) else {
            return Ok((Delivered::NotFound, None));
        };
        let Some(row) = self.row(&id)? else {
            return Ok((Delivered::NotFound, None));
        };
        // A wrong token answers like an unknown hook, so the URL does not show
        // which hooks exist.
        if !row
            .webhook_token
            .as_deref()
            .is_some_and(|token| template::constant_time_equals(&incoming.token, token))
        {
            return Ok((Delivered::NotFound, None));
        }
        let task = self.decode(&row)?;
        if task["schedule"]["type"] != "webhook" {
            return Ok((Delivered::NotFound, None));
        }
        incoming.request.path = format!(
            "{}/{}",
            store::WEBHOOK_PREFIX,
            store::encode_component(&incoming.hook_id)
        );
        let delivery_id = match &incoming.relay_delivery_id {
            Some(relay) => format!("{RELAY}{relay}"),
            None => format!("delivery:{}", uuid::Uuid::new_v4()),
        };
        let service = self.clone();
        let secret = row.webhook_secret;
        let failed = TaskError::of(&id, "Could not record webhook delivery.");
        let failure = failed.clone();
        self.inner
            .writer
            .run(move |conn| {
                let mut claimed = false;
                let admitted = service.admit(
                    conn,
                    &task,
                    secret.as_deref(),
                    &incoming,
                    &delivery_id,
                    &mut claimed,
                );
                admitted.map_err(|error| {
                    eprintln!("webhook delivery failed: {error}");
                    if claimed {
                        release_claim(conn, &incoming);
                    }
                    if incoming.relay_delivery_id.is_none() || claimed {
                        let _ = release_replay(conn, &delivery_id);
                    }
                    failure
                })
            })
            .map_err(|_| failed)?
    }

    /// One pass over the writer, so nothing lands between the checks and the
    /// claim on the delivery.
    fn admit(
        &self,
        conn: &Connection,
        task: &Value,
        secret: Option<&str>,
        incoming: &Incoming,
        delivery_id: &str,
        claimed: &mut bool,
    ) -> rusqlite::Result<(Delivered, Option<Job>)> {
        let hooks = &self.inner.hooks;
        let now = self.now();
        let task_id = task["id"].as_str().unwrap_or_default();
        let schedule = &task["schedule"];
        // Anyone can set the relay's header, so a receive time is never later
        // than now.
        let received = incoming
            .received_at
            .as_deref()
            .and_then(|at| schedule::instant(at, &self.inner.zone))
            .map_or(now, |at| at.min(now));
        let accepted = |outcome| {
            Ok((
                Delivered::Accepted {
                    delivery_id: delivery_id.to_string(),
                    outcome,
                },
                None,
            ))
        };
        // Claimed apart from the log, which is trimmed, and for longer than
        // the relay holds a request.
        if let Some(relay) = &incoming.relay_delivery_id {
            let new = conn.execute(
                "INSERT INTO scheduled_task_webhook_relay_deliveries
                   (relay_delivery_id, task_id, seen_at)
                 VALUES (?1, ?2, ?3) ON CONFLICT (relay_delivery_id) DO NOTHING",
                params![relay, task_id, store::iso(now)],
            )?;
            if new == 0 {
                return accepted("duplicate");
            }
            *claimed = true;
            let _ = conn.execute(
                "DELETE FROM scheduled_task_webhook_relay_deliveries WHERE seen_at < ?1",
                [store::iso(now - 48 * 60 * 60 * 1000)],
            );
        }
        let arrival = Arrival {
            delivery_id,
            task_id,
            received_at: store::iso(received),
            incoming,
        };
        // A held request refused for rate stays on the relay, so it gives up
        // its claim.
        let give_up = |claimed: &mut bool| {
            if *claimed {
                release_claim(conn, incoming);
                *claimed = false;
            }
        };
        // Floods are refused before signature work or a log line each; a good
        // request gives its place back.
        let check = match hooks.take(true, task_id, now) {
            Ok(serial) => serial,
            Err(first) => {
                if first {
                    arrival.log(conn, "rate_limited", &Details::default())?;
                }
                give_up(claimed);
                return Ok((Delivered::RateLimited("rate_limited"), None));
            }
        };
        if task["enabled"] != true {
            arrival.log(conn, "disabled", &Details::default())?;
            return Ok((Delivered::Disabled, None));
        }
        let signature = &schedule["signature"];
        let signed = signature.is_object();
        if signed
            && !secret.is_some_and(|secret| {
                template::signed(signature, secret, &incoming.request.headers, &incoming.body)
            })
        {
            arrival.log(conn, "rejected_signature", &Details::default())?;
            return Ok((Delivered::RejectedSignature, None));
        }
        if schedule["maxDeliveryAgeMinutes"]
            .as_i64()
            .is_some_and(|minutes| now - received > minutes * 60_000)
        {
            let details = Details {
                signed,
                ..Details::default()
            };
            arrival.log(conn, "expired", &details)?;
            return Ok((Delivered::Expired, None));
        }
        let filters = schedule["filters"].as_array().cloned().unwrap_or_default();
        if let Some((place, path)) = template::failed_filter(&filters, &incoming.request) {
            if hooks.log_slot(true, task_id, now) {
                let error = format!("Filter {} ({path}) did not match.", place + 1);
                let details = Details {
                    signed,
                    error: Some(&error),
                    ..Details::default()
                };
                arrival.log(conn, "filtered", &details)?;
            }
            hooks.give_back(task_id, check);
            give_up(claimed);
            return accepted("filtered");
        }
        let dedupe = &schedule["dedupe"];
        if !dedupe.is_object() && hooks.running(task_id, now) >= RATE_PER_MINUTE {
            if hooks.take(false, task_id, now) == Err(true) {
                arrival.log(conn, "rate_limited", &Details::default())?;
            }
            give_up(claimed);
            return Ok((Delivered::RateLimited("rate_limited"), None));
        }
        let queue_key = format!(
            "{task_id}\u{0}{}",
            task["createdAt"].as_str().unwrap_or_default()
        );
        let reserve = || {
            hooks
                .take(false, task_id, now)
                .map(drop)
                .map_err(|first| Refused::Rate { first })
        };
        // Answers for a delivery that was not admitted.
        let refused = |claimed: &mut bool, refusal: Refused| match refusal {
            Refused::Database(error) => Err(error),
            refusal => {
                let outcome = match refusal {
                    Refused::QueueFull => "queue_full",
                    _ => "rate_limited",
                };
                if matches!(refusal, Refused::Rate { first: true }) {
                    arrival.log(conn, "rate_limited", &Details::default())?;
                }
                give_up(claimed);
                Ok((Delivered::RateLimited(outcome), None))
            }
        };
        if dedupe.is_object() {
            let deduped = in_transaction(conn, |conn| {
                let replay = key(&dedupe["replayKey"], &incoming.request);
                if has_replay(conn, task_id, &replay, now)? {
                    if hooks.log_slot(false, task_id, now) {
                        arrival.log(
                            conn,
                            "duplicate",
                            &Details {
                                signed,
                                ..Details::default()
                            },
                        )?;
                    }
                    return Ok(Deduped::Duplicate);
                }
                let coalesce = key(&dedupe["coalesceKey"], &incoming.request);
                if coalesce.is_empty() {
                    return Ok(Deduped::Run);
                }
                let pending: Option<String> = conn
                    .query_row(
                        "SELECT delivery_id FROM scheduled_task_webhook_pending
                         WHERE task_id = ?1 AND coalesce_key = ?2 AND state = 'pending'
                           AND due_at > ?3",
                        params![task_id, coalesce, now],
                        |row| row.get(0),
                    )
                    .optional()?;
                let logged = pending.is_none() || hooks.log_slot(false, task_id, now);
                if pending.is_none() {
                    capacity(self, conn, task_id, &queue_key)?;
                    reserve()?;
                }
                let owner = pending.as_deref().unwrap_or(delivery_id);
                claim_replay(conn, task_id, &replay, owner, now)?;
                let request = request_text(&incoming.request);
                if let Some(owner) = &pending {
                    conn.execute(
                        "UPDATE scheduled_task_webhook_pending
                         SET request_json = ?1,
                             delivery_ids_json = json_insert(delivery_ids_json, '$[#]', ?2)
                         WHERE delivery_id = ?3",
                        params![request, delivery_id, owner],
                    )?;
                    replace_logged_request(conn, owner, incoming)?;
                    if logged {
                        arrival.log(
                            conn,
                            "coalesced",
                            &Details {
                                signed,
                                ..Details::default()
                            },
                        )?;
                    }
                    return Ok(Deduped::Coalesced);
                }
                // A window that has passed takes no more, dispatched or not.
                conn.execute(
                    "UPDATE scheduled_task_webhook_pending SET state = 'dispatching'
                     WHERE task_id = ?1 AND coalesce_key = ?2 AND state = 'pending'
                       AND due_at <= ?3",
                    params![task_id, coalesce, now],
                )?;
                let window = dedupe["coalesceWindowSeconds"].as_i64().unwrap_or(120);
                conn.execute(
                    "INSERT INTO scheduled_task_webhook_pending
                       (delivery_id, task_id, coalesce_key, due_at, task_json, request_json,
                        delivery_ids_json)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, json_array(?1))",
                    params![
                        delivery_id,
                        task_id,
                        coalesce,
                        now + window * 1000,
                        task.to_string(),
                        request
                    ],
                )?;
                arrival.log(
                    conn,
                    "accepted",
                    &Details {
                        signed,
                        ..Details::default()
                    },
                )?;
                Ok(Deduped::Pending)
            });
            match deduped {
                Err(refusal) => {
                    hooks.give_back(task_id, check);
                    return refused(claimed, refusal);
                }
                Ok(Deduped::Run) => {}
                Ok(Deduped::Duplicate) => {
                    hooks.give_back(task_id, check);
                    give_up(claimed);
                    return accepted("duplicate");
                }
                Ok(Deduped::Pending) => {
                    hooks.give_back(task_id, check);
                    *claimed = false;
                    return accepted("accepted");
                }
                Ok(Deduped::Coalesced) => {
                    // The request keeps its place, which bounds these writes.
                    *claimed = false;
                    return accepted("coalesced");
                }
            }
        }
        let mut frame = [0_u8; 6];
        if getrandom::fill(&mut frame).is_err() {
            return Err(rusqlite::Error::InvalidQuery);
        }
        let frame: String = frame.iter().map(|byte| format!("{byte:02x}")).collect();
        let prompt = task["prompt"].as_str().unwrap_or_default();
        let rendered = template::render(prompt, &incoming.request, &frame, false);
        // Providers trim before checking, so white space around it is free.
        if js_trim(&rendered.prompt).encode_utf16().count() > PROMPT_UNITS {
            let details = Details {
                signed,
                missing: &rendered.missing,
                prompt: Some(&rendered.prompt),
                error: Some(PROMPT_TOO_LONG),
            };
            arrival.log(conn, "dispatch_failed", &details)?;
            release_replay(conn, delivery_id)?;
            give_up(claimed);
            return accepted("prompt_too_long");
        }
        hooks.give_back(task_id, check);
        let mut queued = false;
        let admitted = in_transaction(conn, |conn| {
            let replay = key(&dedupe["replayKey"], &incoming.request);
            if has_replay(conn, task_id, &replay, now)? {
                if hooks.log_slot(false, task_id, now) {
                    let details = Details {
                        signed,
                        ..Details::default()
                    };
                    arrival.log(conn, "duplicate", &details)?;
                }
                return Ok(false);
            }
            capacity(self, conn, task_id, &queue_key)?;
            reserve()?;
            hooks.count(&queue_key, 1);
            queued = true;
            claim_replay(conn, task_id, &replay, delivery_id, now)?;
            let details = Details {
                signed,
                missing: &rendered.missing,
                prompt: Some(&rendered.prompt),
                error: None,
            };
            arrival.log(conn, "accepted", &details)?;
            Ok(true)
        });
        // Counted until the delivery is done with, or here if it is not run.
        let queue = queued.then(|| Queued {
            tasks: self.clone(),
            key: queue_key.clone(),
        });
        match (admitted, queue) {
            (Err(refusal), _) => refused(claimed, refusal),
            (Ok(true), Some(queue)) => {
                let job = Immediate {
                    task: task.clone(),
                    delivery_id: delivery_id.to_string(),
                    prompt: rendered.prompt,
                    queue,
                    place: hooks.place(task_id),
                };
                // The run owns the delivery now; a retry must keep the claim.
                *claimed = false;
                Ok((
                    Delivered::Accepted {
                        delivery_id: delivery_id.to_string(),
                        outcome: "accepted",
                    },
                    Some(Job::Delivery(Box::new(job))),
                ))
            }
            _ => {
                give_up(claimed);
                accepted("duplicate")
            }
        }
    }

    pub(crate) fn run_immediate(&self, job: Immediate) {
        let Immediate {
            task,
            delivery_id,
            prompt,
            queue,
            place,
        } = job;
        place.wait();
        self.run_delivery(&task, &delivery_id, &prompt);
        drop(queue);
        drop(place);
    }

    pub(crate) fn delivery_completed(&self, delivery_id: &str) -> Result<bool, TaskError> {
        let asked = delivery_id.to_string();
        self.database(
            TaskError::new("Could not read the delivery."),
            move |conn| {
                conn.query_row(
                    "SELECT EXISTS (SELECT 1 FROM scheduled_task_webhook_pending
                       WHERE delivery_id = ?1 AND state = 'completed')",
                    [asked],
                    |row| row.get(0),
                )
            },
        )
    }

    fn mark_delivery_failed(&self, delivery_id: &str, message: &str) {
        let (id, message) = (delivery_id.to_string(), message.to_string());
        let _ = self.database(
            TaskError::new("Could not record the delivery."),
            move |conn| {
                let tx = store::begin(conn)?;
                let task: Option<String> = tx
                    .query_row(
                        "UPDATE scheduled_task_webhook_deliveries
                     SET outcome = 'dispatch_failed', error = ?1
                     WHERE delivery_id = ?2 RETURNING task_id",
                        [&message, &id],
                        |row| row.get(0),
                    )
                    .optional()?;
                // A prompt too long moves the line into the suppression rows.
                if let Some(task) = task {
                    prune(&tx, &task, bucket("dispatch_failed", Some(&message)))?;
                }
                tx.commit()
            },
        );
    }

    fn release_failed(&self, delivery_id: &str) {
        let id = delivery_id.to_string();
        let _ = self.database(
            TaskError::new("Could not release the delivery."),
            move |conn| {
                let tx = store::begin(conn)?;
                release_replay(&tx, &id)?;
                tx.execute(
                "DELETE FROM scheduled_task_webhook_relay_deliveries WHERE relay_delivery_id IN (
                   SELECT substr(value, ?1) FROM scheduled_task_webhook_pending,
                     json_each(delivery_ids_json)
                   WHERE delivery_id = ?2 AND value LIKE 'delivery:relay:%')",
                params![RELAY.len() as i64 + 1, id],
            )?;
                if let Some(relay) = id.strip_prefix(RELAY) {
                    tx.execute(
                        "DELETE FROM scheduled_task_webhook_relay_deliveries
                     WHERE relay_delivery_id = ?1",
                        [relay],
                    )?;
                }
                tx.commit()
            },
        );
    }

    /// Runs one delivery. `false` leaves it stored, to record its end later.
    fn run_delivery(&self, task: &Value, delivery_id: &str, prompt: &str) -> bool {
        let dispatched = AtomicBool::new(false);
        let delivery = Delivery {
            id: delivery_id,
            prompt,
            dispatched: &dispatched,
        };
        match self.run_task(task, Trigger::Webhook, Some(&delivery), None) {
            Ok(ran) => {
                if ran.dispatch_failed {
                    self.mark_delivery_failed(delivery_id, "The run failed to start.");
                    self.release_failed(delivery_id);
                }
                true
            }
            Err(Stopped::Skipped(reason)) => {
                self.mark_delivery_failed(delivery_id, &reason);
                self.release_failed(delivery_id);
                true
            }
            Err(Stopped::Failed(error)) => {
                eprintln!("webhook dispatch failed: {}", error.message);
                let started = dispatched.load(Ordering::Acquire);
                self.mark_delivery_failed(
                    delivery_id,
                    if started {
                        "The run started, but completion could not be recorded."
                    } else {
                        "The run failed to start."
                    },
                );
                if !started {
                    let id = delivery_id.to_string();
                    let task_id = task["id"].as_str().unwrap_or_default().to_string();
                    let created = task["createdAt"].as_str().unwrap_or_default().to_string();
                    let _ =
                        self.database(TaskError::new("Could not count the run."), move |conn| {
                            let tx = store::begin(conn)?;
                            let counted = tx.execute(
                                "UPDATE scheduled_task_webhook_pending SET state = 'failed'
                                 WHERE delivery_id = ?1 AND state = 'running'",
                                [&id],
                            )?;
                            if counted > 0 {
                                tx.execute(
                                    "UPDATE scheduled_tasks SET run_count = run_count + 1
                                     WHERE task_id = ?1 AND created_at = ?2",
                                    [&task_id, &created],
                                )?;
                            }
                            tx.commit()
                        });
                    self.release_failed(delivery_id);
                }
                !started
            }
        }
    }

    /// Takes the held requests whose window has passed; one job per task with
    /// any to run.
    pub(crate) fn due_deliveries(&self) -> Vec<Job> {
        let now = self.now();
        let tasks = self.database(
            TaskError::new("Could not read the held deliveries."),
            move |conn| {
                conn.execute(
                    "UPDATE scheduled_task_webhook_pending SET state = 'dispatching'
                     WHERE state = 'pending' AND due_at <= ?1",
                    [now],
                )?;
                conn.prepare(
                    "SELECT DISTINCT task_id FROM scheduled_task_webhook_pending
                     WHERE state IN ('dispatching', 'running', 'completed', 'failed')",
                )?
                .query_map([], |row| row.get::<_, String>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()
            },
        );
        let draining = lock(&self.inner.hooks.0).draining.clone();
        tasks
            .unwrap_or_default()
            .into_iter()
            .filter(|task| !draining.contains(task))
            .map(|task_id| Job::Deliveries { task_id })
            .collect()
    }

    /// One worker per task drains its held requests in order.
    pub(crate) fn run_deliveries(&self, task_id: &str) {
        if !lock(&self.inner.hooks.0)
            .draining
            .insert(task_id.to_string())
        {
            return;
        }
        let place = self.inner.hooks.place(task_id);
        place.wait();
        while self.run_next_delivery(task_id) {}
        lock(&self.inner.hooks.0).draining.remove(task_id);
    }

    /// Handles the oldest held request. `false` when there is none to go on
    /// with.
    fn run_next_delivery(&self, task_id: &str) -> bool {
        let asked = task_id.to_string();
        let entry = self.database(
            TaskError::of(task_id, "Could not read the held deliveries."),
            move |conn| {
                conn.query_row(
                    "SELECT delivery_id, task_json, request_json, state
                     FROM scheduled_task_webhook_pending
                     WHERE task_id = ?1
                       AND state IN ('dispatching', 'running', 'completed', 'failed')
                     ORDER BY due_at, rowid LIMIT 1",
                    [asked],
                    |row| {
                        Ok((
                            row.get::<_, String>(0)?,
                            row.get::<_, String>(1)?,
                            row.get::<_, String>(2)?,
                            row.get::<_, String>(3)?,
                        ))
                    },
                )
                .optional()
            },
        );
        let Ok(Some((delivery_id, task_json, request_json, state))) = entry else {
            return false;
        };
        let remove = || {
            let id = delivery_id.clone();
            self.database(TaskError::new("Could not drop a delivery."), move |conn| {
                conn.execute(
                    "DELETE FROM scheduled_task_webhook_pending WHERE delivery_id = ?1",
                    [id],
                )
            })
            .is_ok()
        };
        let drop_as = |message: &str| {
            self.mark_delivery_failed(&delivery_id, message);
            self.release_failed(&delivery_id);
            remove()
        };
        if state == "completed" {
            return remove();
        }
        if state == "failed" {
            return drop_as("The run failed to start.");
        }
        // An accepted command belongs to its thread even if the task has been
        // bound elsewhere; it is recorded before anything is sent again.
        if state == "running" {
            match self.record_sent_delivery(task_id, &delivery_id) {
                Ok(true) => return true,
                Ok(false) => {}
                Err(_) => return false,
            }
        }
        let prepared = self.prepare_delivery(task_id, &state, &task_json, &request_json);
        let Some((task, changed, rendered)) = prepared else {
            return drop_as("The pending webhook payload could not be prepared.");
        };
        if js_trim(&rendered.prompt).encode_utf16().count() > PROMPT_UNITS {
            return drop_as(PROMPT_TOO_LONG);
        }
        let (id, prompt, missing) = (
            delivery_id.clone(),
            logged_prompt(&rendered.prompt),
            json!(rendered.missing).to_string(),
        );
        let task_text = changed.then(|| task.to_string());
        let stored = self.database(TaskError::new("Could not record the delivery."), {
            move |conn| {
                if let Some(task) = task_text {
                    conn.execute(
                        "UPDATE scheduled_task_webhook_pending SET task_json = ?1
                         WHERE delivery_id = ?2",
                        [&task, &id],
                    )?;
                }
                conn.execute(
                    "UPDATE scheduled_task_webhook_deliveries
                     SET outcome = 'accepted', error = NULL, rendered_prompt = ?1,
                         missing_fields_json = ?2
                     WHERE delivery_id = ?3",
                    [&prompt, &missing, &id],
                )
                .map(drop)
            }
        });
        if stored.is_err() || !self.run_delivery(&task, &delivery_id, &rendered.prompt) {
            return false;
        }
        remove()
    }

    /// The saved task and prompt of a held request. The task is the one it was
    /// accepted for, with the prompt saved now.
    fn prepare_delivery(
        &self,
        task_id: &str,
        state: &str,
        task_json: &str,
        request_json: &str,
    ) -> Option<(Value, bool, template::Rendered)> {
        // A running one was sent already, so recovery keeps what was sent.
        let current = if state == "dispatching" {
            self.find(task_id).ok()?
        } else {
            None
        };
        let mut task: Value = serde_json::from_str(task_json).ok()?;
        task["id"].as_str()?;
        task["schedule"]["type"].as_str()?;
        let mut changed = false;
        if let Some(current) = current
            && current["createdAt"] == task["createdAt"]
            && current["prompt"] != task["prompt"]
        {
            task["prompt"] = current["prompt"].clone();
            changed = true;
        }
        let request = request_of(request_json)?;
        let mut frame = [0_u8; 6];
        getrandom::fill(&mut frame).ok()?;
        let frame: String = frame.iter().map(|byte| format!("{byte:02x}")).collect();
        let rendered = template::render(task["prompt"].as_str()?, &request, &frame, false);
        Some((task, changed, rendered))
    }

    /// Finishes the books of a delivery whose command was accepted before the
    /// run was recorded. `true` when that handled it.
    fn record_sent_delivery(&self, task_id: &str, delivery_id: &str) -> Result<bool, TaskError> {
        let (task, delivery) = (task_id.to_string(), delivery_id.to_string());
        let fire = format!("{task_id}:webhook:{delivery_id}");
        let recorded = self.database(
            TaskError::of(task_id, "Could not record webhook completion."),
            move |conn| {
                let Some(thread) = store::accepted_thread(conn, &format!("scheduled-task:{fire}"))?
                else {
                    return Ok(false);
                };
                let tx = store::begin(conn)?;
                // Each running window counts once, even when a newer run owns
                // the outcome.
                let counted = tx.execute(
                    "UPDATE scheduled_tasks SET run_count = run_count + 1
                     WHERE task_id = ?1 AND EXISTS (
                       SELECT 1 FROM scheduled_task_webhook_pending
                       WHERE delivery_id = ?2 AND state = 'running')",
                    [&task, &delivery],
                )?;
                if counted == 0 {
                    return Ok(false);
                }
                tx.execute(
                    "UPDATE scheduled_task_webhook_deliveries
                     SET outcome = 'accepted', error = NULL WHERE delivery_id = ?1",
                    [&delivery],
                )?;
                tx.execute(
                    "UPDATE scheduled_tasks
                     SET last_run_status = 'succeeded', last_run_error = NULL,
                         thread_id = CASE
                           WHEN thread_id IS NULL AND thread_mode != 'new_thread' AND enabled = 1
                             AND EXISTS (SELECT 1 FROM orchestration_command_receipts r
                               WHERE r.command_id = ?1 AND r.command_type = 'thread.create')
                           THEN ?2 ELSE thread_id END,
                         pending_outcome_thread_id = ?2, pending_outcome_message_id = ?3
                     WHERE task_id = ?4 AND last_run_webhook_delivery_id = ?5",
                    params![
                        format!("scheduled-task:{fire}"),
                        thread,
                        format!("scheduled-task-message:{fire}"),
                        task,
                        delivery
                    ],
                )?;
                tx.execute(
                    "DELETE FROM scheduled_task_webhook_pending WHERE delivery_id = ?1",
                    [&delivery],
                )?;
                tx.commit()?;
                Ok(true)
            },
        )?;
        if recorded {
            self.changed();
            self.check_outcome(task_id);
        }
        Ok(recorded)
    }

    /// The delivery log, newest first, with outcomes older clients do not know
    /// left out unless asked for.
    pub fn list_webhook_deliveries(&self, input: &Value) -> Result<Value, TaskError> {
        let id = super::id_of(input)?;
        let all = input["acceptAnyOutcome"] == true;
        let asked = id.clone();
        let deliveries = self.database(
            TaskError::of(&id, "Could not list webhook deliveries."),
            move |conn| {
                conn.prepare(&format!(
                    "SELECT {SUMMARY} FROM scheduled_task_webhook_deliveries d
                     WHERE task_id = ?1 ORDER BY received_at DESC, rowid DESC"
                ))?
                .query_map([asked], summary)?
                .collect::<rusqlite::Result<Vec<_>>>()
            },
        )?;
        let shown: Vec<Value> = deliveries
            .into_iter()
            .filter(|delivery| all || known(delivery))
            .collect();
        Ok(json!({ "deliveries": shown }))
    }

    pub fn get_webhook_delivery(&self, input: &Value) -> Result<Value, TaskError> {
        let id = super::id_of(input)?;
        let wanted = input::text(&input["deliveryId"])
            .ok_or_else(|| TaskError::new("Invalid request payload."))?;
        let all = input["acceptAnyOutcome"] == true;
        let asked = id.clone();
        let found = self.database(
            TaskError::of(&id, "Could not load webhook delivery."),
            move |conn| {
                conn.query_row(
                    &format!(
                        "SELECT {SUMMARY}, d.query, d.body, d.body_truncated, d.rendered_prompt
                         FROM scheduled_task_webhook_deliveries d
                         WHERE task_id = ?1 AND delivery_id = ?2"
                    ),
                    [asked, wanted],
                    |row| {
                        let mut delivery = summary(row)?;
                        let headers: String = row.get(4)?;
                        delivery["query"] = json!(row.get::<_, String>(11)?);
                        delivery["headers"] = header_record(&headers);
                        delivery["body"] = json!(row.get::<_, String>(12)?);
                        delivery["bodyTruncated"] = json!(row.get::<_, i64>(13)? == 1);
                        delivery["renderedPrompt"] = json!(row.get::<_, Option<String>>(14)?);
                        Ok(delivery)
                    },
                )
                .optional()
            },
        )?;
        match found.filter(|delivery| all || known(delivery)) {
            Some(delivery) => Ok(json!({ "delivery": delivery })),
            None => Err(TaskError::of(&id, "Webhook delivery not found.")),
        }
    }
}

const SUMMARY: &str = "d.delivery_id, d.task_id, d.received_at, d.method, d.headers_json,
    d.body_bytes, d.outcome, d.signature_verified, d.missing_fields_json, d.error,
    EXISTS (SELECT 1 FROM scheduled_task_webhook_pending p
      WHERE p.delivery_id = d.delivery_id AND p.state IN ('pending', 'dispatching'))";

fn header_record(text: &str) -> Value {
    serde_json::from_str::<HashMap<String, String>>(text)
        .map_or_else(|_| json!({}), |headers| json!(headers))
}

fn summary(row: &rusqlite::Row<'_>) -> rusqlite::Result<Value> {
    let headers = header_record(&row.get::<_, String>(4)?);
    let outcome: String = row.get(6)?;
    let missing: String = row.get(8)?;
    let missing = serde_json::from_str::<Vec<String>>(&missing).unwrap_or_default();
    Ok(json!({
        "id": row.get::<_, String>(0)?,
        "taskId": row.get::<_, String>(1)?,
        "receivedAt": row.get::<_, String>(2)?,
        "method": row.get::<_, String>(3)?,
        "contentType": headers["content-type"],
        "bodyBytes": row.get::<_, i64>(5)?,
        "outcome": outcome,
        "signatureVerified": row.get::<_, i64>(7)? == 1,
        "pendingWindow": outcome == "accepted" && row.get::<_, i64>(10)? == 1,
        "missingFields": missing,
        "error": row.get::<_, Option<String>>(9)?,
    }))
}

/// Outcomes shipped clients decode.
fn known(delivery: &Value) -> bool {
    matches!(
        delivery["outcome"].as_str(),
        Some(
            "accepted"
                | "dispatch_failed"
                | "rejected_signature"
                | "disabled"
                | "rate_limited"
                | "expired"
        )
    )
}

fn replace_logged_request(
    conn: &Connection,
    delivery_id: &str,
    incoming: &Incoming,
) -> rusqlite::Result<()> {
    let request = &incoming.request;
    let (body, truncated) = logged_body(&incoming.body, &request.body_text);
    let headers = template::redact_headers(&request.headers);
    conn.execute(
        "UPDATE scheduled_task_webhook_deliveries SET
           method = ?1, query = ?2, headers_json = ?3, body = ?4, body_bytes = ?5,
           body_truncated = ?6
         WHERE delivery_id = ?7",
        params![
            request.method,
            template::redact_query(&request.query),
            object_text(headers.iter().map(|(n, v)| (n.as_str(), v.as_str()))),
            body,
            incoming.body.len() as i64,
            truncated,
            delivery_id
        ],
    )
    .map(drop)
}

fn release_claim(conn: &Connection, incoming: &Incoming) {
    if let Some(relay) = &incoming.relay_delivery_id {
        let _ = conn.execute(
            "DELETE FROM scheduled_task_webhook_relay_deliveries WHERE relay_delivery_id = ?1",
            [relay],
        );
    }
}

fn release_replay(conn: &Connection, delivery_id: &str) -> rusqlite::Result<()> {
    conn.execute(
        "DELETE FROM scheduled_task_webhook_replay_keys WHERE delivery_id = ?1",
        [delivery_id],
    )
    .map(drop)
}

/// Runs `job` in a transaction that a refusal rolls back.
fn in_transaction<T>(
    conn: &Connection,
    job: impl FnOnce(&Connection) -> Result<T, Refused>,
) -> Result<T, Refused> {
    let tx = store::begin(conn)?;
    let done = job(&tx)?;
    tx.commit()?;
    Ok(done)
}
