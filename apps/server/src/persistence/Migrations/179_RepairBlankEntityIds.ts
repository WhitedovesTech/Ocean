import * as Effect from "effect/Effect";
import * as SqlClient from "effect/sql/SqlClient";

// [table without its prefix, id column]
const TABLES = [
  ["provider_threads", "provider_thread_id"],
  ["runs", "run_id"],
  ["run_attempts", "attempt_id"],
  ["nodes", "node_id"],
  ["subagents", "subagent_id"],
  ["provider_sessions", "provider_session_id"],
  ["provider_turns", "provider_turn_id"],
  ["runtime_requests", "runtime_request_id"],
  ["messages", "message_id"],
  ["plans", "plan_id"],
  ["turn_items", "turn_item_id"],
  ["checkpoint_scopes", "scope_id"],
  ["checkpoints", "checkpoint_id"],
  ["context_handoffs", "context_handoff_id"],
  ["context_transfers", "context_transfer_id"],
] as const;

/**
 * A server stored a provider thread with an empty id, which no reader accepts: the chat cannot be
 * shown and the Node server does not start. Removes records and stored events whose own id is
 * empty, and nothing else.
 */
export default Effect.gen(function* () {
  const sql = yield* SqlClient.SqlClient;
  const blank = (column: string) => `${column} IS NOT NULL AND trim(${column}) = ''`;

  for (const [table, id] of TABLES) {
    yield* sql.unsafe(`DELETE FROM orchestration_v2_projection_${table} WHERE ${blank(id)}`);
  }
  yield* sql.unsafe(
    `DELETE FROM orchestration_v2_turn_item_positions WHERE ${blank("turn_item_id")}`,
  );
  // Stored events are sent again to a client that resumes.
  yield* sql.unsafe(`
    DELETE FROM orchestration_events
    WHERE application_event_version = 2 AND json_type(payload_json, '$.id') = 'text'
      AND trim(json_extract(payload_json, '$.id')) = ''`);
});
