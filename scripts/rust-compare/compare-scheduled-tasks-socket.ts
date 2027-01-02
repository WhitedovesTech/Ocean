#!/usr/bin/env node
// Saves, runs and triggers scheduled tasks on the Node server and the Rust
// server over their real sockets and webhook URLs, with a stand-in for the
// agent program, then closes each server past a due time and starts it again.
//
//   node scripts/rust-compare/compare-scheduled-tasks-socket.ts \
//     --rust-bin <ocean-server.exe> --work-dir <new folder>
//
// oxlint-disable effecttsgo/node-builtin-import, effecttsgo/global-console, effecttsgo/global-date, effecttsgo/global-fetch -- Standalone CLI comparison harness.
import * as NodeCrypto from "node:crypto";
import * as NodeFS from "node:fs";
import * as NodePath from "node:path";
import * as NodeSqlite from "node:sqlite";

import { type Json, type Kind, openWorkspace } from "./socket-servers.ts";
import { canonical, compareSteps } from "./steps.ts";

const { connect, start, run, args, outcomeOf, sleep, project } = openWorkspace("scheduled");

const fake = NodePath.join(run, "codex.cmd");
NodeFS.writeFileSync(
  fake,
  `@echo off\r\nnode "${NodePath.join(import.meta.dirname, "fake-codex.mjs")}" %*\r\n`,
);
const settings = JSON.stringify({
  providers: { codex: { binaryPath: fake }, claudeAgent: { enabled: false } },
});
const second = NodePath.join(run, "second");
NodeFS.mkdirSync(second, { recursive: true });

/** One past moment for both servers, which the restarted ones find in their tables. */
const past = new Date(Date.now() - 3 * 3_600_000).toISOString();

const stateDir = (kind: Kind) =>
  kind === "node" ? NodePath.join(run, "node", "userdata") : NodePath.join(run, "rust-state");

/** Run over a server's database while it is stopped. */
function edit(kind: Kind, statements: ReadonlyArray<[sql: string, ...Array<string | number>]>) {
  const database = new NodeSqlite.DatabaseSync(NodePath.join(stateDir(kind), "statev2.sqlite"));
  try {
    for (const [sql, ...values] of statements) database.prepare(sql).run(...values);
  } finally {
    database.close();
  }
}

/** A value as both servers should give it: what differs by run is named. */
function normaliser() {
  const ids = new Map<string, string>();
  const named = (kind: string, found: string) => {
    if (!ids.has(found)) ids.set(found, `<${kind} ${ids.size + 1}>`);
    return ids.get(found)!;
  };
  const between = (from: unknown, to: unknown) =>
    Math.round((Date.parse(to as string) - Date.parse(from as string)) / 60_000);
  return (value: unknown): unknown =>
    JSON.parse(
      JSON.stringify(value ?? null, (key, part: unknown) => {
        if (key === "cause") return undefined;
        const task = part as Json | null;
        const schedule = task?.schedule as Json | undefined;
        // An interval's next run follows the clock; how far it is does not.
        if (schedule?.type === "interval" && typeof task?.nextRunAt === "string") {
          // A slot missed while closed sets the cadence the next one keeps, exactly.
          const onCadence =
            (Date.parse(task.nextRunAt) - Date.parse(past)) % (schedule.everyMs as number) === 0;
          if (onCadence) return { ...task, nextRunAt: "<on the missed slot's cadence>" };
          const from = (task.lastRunAt ?? task.updatedAt) as string;
          return { ...task, nextRunAt: `<in ${between(from, task.nextRunAt)} minutes>` };
        }
        return part;
      })
        .replace(
          /"(createdAt|updatedAt|lastRunAt|receivedAt)":"[^"]+"/g,
          (_match, name: string) => `"${name}":"<time>"`,
        )
        .replace(/[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}/g, (id) =>
          named("id", id),
        )
        .replace(/(\/api\/hooks\/[^/"]+\/)([A-Za-z0-9_-]{43})/g, (_match, path: string, token) => {
          return `${path}${named("token", token as string)}`;
        })
        .replace(/webhook-data-[0-9a-f]{12}/g, "webhook-data-<frame>")
        .replace(/:1\d{12}:(manual|scheduled)/g, ":<started>:$1"),
    );
}

const hmac = (secret: string, body: string) =>
  `sha256=${NodeCrypto.createHmac("sha256", secret).update(body).digest("hex")}`;

async function ask(kind: Kind) {
  const steps: Array<[string, unknown]> = [];
  const normalise = normaliser();
  const note = (name: string, value: unknown) => steps.push([name, normalise(value)]);

  if (kind === "node") {
    NodeFS.mkdirSync(stateDir(kind), { recursive: true });
  } else {
    // The Rust server makes its state folder itself and refuses one in use.
    await (await start(kind, 0)).stop();
  }
  NodeFS.writeFileSync(NodePath.join(stateDir(kind), "settings.json"), settings);

  let server = await start(kind, 0);
  let socket = await connect(server);
  const call = async (tag: string, payload: Json) =>
    outcomeOf(await socket.call(tag, payload), (value) => value) as Json;
  const step = async (name: string, tag: string, payload: Json) => {
    const result = await call(tag, payload);
    note(name, result);
    return result;
  };

  /** The list as a new subscriber first hears it. */
  const list = async () => {
    const id = socket.send("scheduledTasks.subscribe", {});
    const [first] = await socket.until(id, (queue) => queue.length > 0, "the task list");
    socket.interrupt(id);
    return first as { tasks: Json[]; timeZone?: string };
  };
  const find = async (taskId: string) => (await list()).tasks.find((task) => task.id === taskId);
  /** The task once its last run has ended for good. */
  const settled = async (taskId: string, runs: number) => {
    const deadline = Date.now() + 40_000;
    for (;;) {
      const task = await find(taskId);
      if (
        task &&
        (task.runCount as number) >= runs &&
        task.lastRunStatus !== "running" &&
        task.lastRunInProgress !== true
      ) {
        // The thread's last writes follow the run.
        await sleep(1_000);
        return (await find(taskId))!;
      }
      if (Date.now() > deadline) return task ?? { missing: true };
      await sleep(200);
    }
  };
  const messages = async (threadId: unknown) => {
    const reply = (await call("orchestration.getThreadProjection", {
      threadId: threadId as string,
    })) as { success?: { thread: Json; messages: Json[]; runs: Json[] } };
    const found = reply.success;
    if (!found) return reply;
    return {
      title: found.thread.title,
      titleRenamed: found.thread.titleRenamed,
      createdBy: found.thread.createdBy,
      runs: found.runs.map((one) => [one.status, one.freshContext ?? false]),
      messages: found.messages
        .filter((message) => message.role === "user")
        .map((message) => ({
          text: message.text,
          createdBy: message.createdBy,
          creationSource: message.creationSource,
          scheduledTaskId: message.scheduledTaskId,
        })),
    };
  };

  const base = (title: string, more: Json = {}): Json => ({
    title,
    prompt: `Do ${title}`,
    enabled: true,
    schedule: { type: "interval", everyMs: 3_600_000 },
    projectId: "p1",
    workspaceStrategy: { type: "root" },
    modelSelection: { instanceId: "codex", model: "gpt-6-luna" },
    runtimeMode: "full-access",
    interactionMode: "default",
    ...more,
  });
  const taskOf = (result: Json) => (result.success as { task: Json } | undefined)?.task ?? {};

  try {
    for (const [id, folder] of [
      ["p1", project],
      ["p2", second],
    ] as const) {
      await call("projects.mutate", {
        type: "project.create",
        commandId: id,
        projectId: id,
        title: id,
        workspaceRoot: folder,
      });
    }
    note("an empty list", await list());

    // What a save refuses.
    await step("a time that has passed", "scheduledTasks.upsert", {
      ...base("past"),
      schedule: { type: "once", runAt: "2020-01-01T09:00:00Z" },
    });
    await step("a thread that is not there", "scheduledTasks.upsert", {
      ...base("nowhere"),
      threadId: "no-thread",
    });
    await step("an edit of a task that is gone", "scheduledTasks.upsert", {
      ...base("gone"),
      id: "scheduled-task:gone",
      requireExisting: true,
    });
    for (const [name, broken] of [
      ["an empty title", { title: "   " }],
      ["an interval below a minute", { schedule: { type: "interval", everyMs: 1000 } }],
      ["a day that is not there", { schedule: { type: "once", runAt: "2031-02-30T09:00:00Z" } }],
      ["a time without an offset", { schedule: { type: "once", runAt: "2031-02-03T09:00:00" } }],
      ["an unknown mode", { runtimeMode: "anything" }],
    ] as const) {
      const reply = (await socket.call("scheduledTasks.upsert", { ...base("x"), ...broken })) as {
        exit?: { _tag: string; cause?: Array<{ _tag: string }> };
      };
      note(name, [reply.exit?._tag, reply.exit?.cause?.[0]?._tag]);
    }

    // Saving, editing, pausing.
    const watched = socket.send("scheduledTasks.subscribe", {});
    await socket.until(watched, (queue) => queue.length > 0, "the watched list");
    const interval = taskOf(
      await step("an interval task", "scheduledTasks.upsert", {
        ...base("  interval  "),
        commandId: "cmd-interval",
      }),
    );
    await socket.until(
      watched,
      (queue) => queue.some((chunk) => (chunk.tasks as Json[] | undefined)?.length === 1),
      "the change to reach a subscriber",
    );
    socket.interrupt(watched);
    note("a subscriber heard of it", true);
    await step("the create sent again", "scheduledTasks.upsert", {
      ...base("interval again"),
      commandId: "cmd-interval",
    });
    await step("a fixed time", "scheduledTasks.upsert", {
      ...base("fixed"),
      commandId: "cmd-fixed",
      schedule: { type: "fixed_time", timeOfDay: "9:05", weekdays: [1, 3, 5, 3] },
      gateScript: "exit 1",
    });
    await step("a one-time task", "scheduledTasks.upsert", {
      ...base("once"),
      commandId: "cmd-once",
      schedule: { type: "once", runAt: "2031-03-30T02:30:00+05:30" },
      sendMode: "auto",
    });
    await step("an edit of the prompt", "scheduledTasks.upsert", {
      ...base("fixed"),
      id: "scheduled-task:cmd-fixed",
      prompt: "Do something else",
      schedule: { type: "fixed_time", timeOfDay: "9:05", weekdays: [5, 3, 1] },
    });
    await step("a cleared gate", "scheduledTasks.upsert", {
      ...base("fixed"),
      id: "scheduled-task:cmd-fixed",
      schedule: { type: "fixed_time", timeOfDay: "23:59" },
      gateScript: null,
    });
    await step("paused", "scheduledTasks.setEnabled", {
      id: "scheduled-task:cmd-fixed",
      enabled: false,
    });
    await step("paused again", "scheduledTasks.setEnabled", {
      id: "scheduled-task:cmd-fixed",
      enabled: false,
    });
    await step("resumed", "scheduledTasks.setEnabled", {
      id: "scheduled-task:cmd-fixed",
      enabled: true,
    });
    await step("a toggle of nothing", "scheduledTasks.setEnabled", {
      id: "nothing",
      enabled: true,
    });

    // Runs asked for by hand: a new thread, the same one, a fresh session.
    await step("run a new chat", "scheduledTasks.runNow", { id: interval.id as string });
    const ran = await settled(interval.id as string, 1);
    note("after the run", ran);
    await step("run a second chat", "scheduledTasks.runNow", { id: interval.id as string });
    note("after two runs", await settled(interval.id as string, 2));
    for (const mode of ["continue", "fresh_session"] as const) {
      const made = taskOf(
        await step(`a ${mode} task`, "scheduledTasks.upsert", {
          ...base(mode),
          commandId: `cmd-${mode}`,
          threadMode: mode,
          sendMode: "auto",
        }),
      );
      for (const count of [1, 2]) {
        await step(`${mode} run ${count}`, "scheduledTasks.runNow", { id: made.id as string });
        const after = await settled(made.id as string, count);
        note(`${mode} after run ${count}`, after);
        note(`${mode} thread after run ${count}`, await messages(after.threadId));
      }
    }
    await step("delete the fresh session task", "scheduledTasks.delete", {
      id: "scheduled-task:cmd-fresh_session",
    });
    await step("run a task that is gone", "scheduledTasks.runNow", { id: "nothing" });

    // A thread or project that goes away.
    const bound = (await find("scheduled-task:cmd-continue"))!;
    await step("move a task to another project", "scheduledTasks.upsert", {
      ...base("continue"),
      id: "scheduled-task:cmd-continue",
      projectId: "p2",
    });
    await step("bind a task to that thread", "scheduledTasks.upsert", {
      ...base("archived"),
      commandId: "cmd-archived",
      threadId: bound.threadId as string,
    });
    await call("orchestration.dispatchCommand", {
      type: "thread.archive",
      commandId: "archive",
      threadId: bound.threadId as string,
    });
    await sleep(500);
    await step("run into an archived thread", "scheduledTasks.runNow", {
      id: "scheduled-task:cmd-archived",
    });
    await step("save into an archived thread", "scheduledTasks.upsert", {
      ...base("late"),
      threadId: bound.threadId as string,
    });
    await call("orchestration.dispatchCommand", {
      type: "thread.delete",
      commandId: "delete",
      threadId: bound.threadId as string,
    });
    await sleep(2_000);
    note("its task is deleted", await find("scheduled-task:cmd-archived"));
    const lonely = taskOf(
      await step("a task in the second project", "scheduledTasks.upsert", {
        ...base("second"),
        commandId: "cmd-second",
        projectId: "p2",
      }),
    );
    await call("projects.mutate", { type: "project.delete", commandId: "bye", projectId: "p2" });
    await step("run in a deleted project", "scheduledTasks.runNow", { id: lonely.id as string });

    // Webhooks.
    const hook = taskOf(
      await step("a webhook task", "scheduledTasks.upsert", {
        ...base("hook"),
        commandId: "cmd-hook",
        prompt: "Event {{body.action}} on {{headers.x-event}} for {{query.who}}: {{body.missing}}",
        schedule: {
          type: "webhook",
          signature: { header: "X-Sig", encoding: "hex", prefix: "sha256=", secret: "s3cret" },
          filters: [{ path: "body.action", op: "notEquals", value: "ignored" }],
          dedupe: { replayKey: "{{body.id}}" },
        },
      }),
    );
    const path = (hook.webhook as { path: string }).path;
    const post = async (
      name: string,
      target: string,
      body: string,
      init: { method?: string; headers?: Record<string, string> } = {},
    ) => {
      const method = init.method ?? "POST";
      const response = await fetch(`http://127.0.0.1:${server.port}${target}`, {
        method,
        headers: { "content-type": "application/json", ...init.headers },
        ...(method === "GET" || method === "HEAD" ? {} : { body }),
      });
      const text = await response.text();
      note(name, {
        status: response.status,
        outcome: response.headers.get("x-ocean-hook-outcome"),
        allow: response.headers.get("allow"),
        body: text.startsWith("{") ? JSON.parse(text) : text.length > 0,
      });
    };
    const signed = (body: string) => ({
      headers: { "x-sig": hmac("s3cret", body), "x-event": "push", authorization: "Bearer no" },
    });
    const good = JSON.stringify({ id: 1, action: "opened @here /help $5" });
    await post("an unknown task", "/api/hooks/nothing/token", good);
    await post("a wrong token", `${path}x`, good, signed(good));
    await post("no signature", path, good);
    await post("a bad signature", path, good, { headers: { "x-sig": "sha256=00" } });
    await post("a head request", path, good, { method: "HEAD" });
    await post("a body too large", path, "x".repeat(1024 * 1024 + 1));
    await post("a much larger body", path, "x".repeat(8 * 1024 * 1024));
    const chunked = await fetch(`http://127.0.0.1:${server.port}${path}`, {
      method: "POST",
      body: new Blob(["x".repeat(2 * 1024 * 1024)]).stream(),
      duplex: "half",
    } as RequestInit);
    note("a large body of unannounced length", {
      status: chunked.status,
      outcome: chunked.headers.get("x-ocean-hook-outcome"),
      body: await chunked.text(),
    });
    await post("an accepted request", `${path}?who=a+b&token=zzz`, good, signed(good));
    note("the webhook's run", await settled(hook.id as string, 1));
    await post("the same again", path, good, signed(good));
    const dropped = JSON.stringify({ id: 2, action: "ignored" });
    await post("a filtered request", path, dropped, signed(dropped));
    await step("run a webhook task by hand", "scheduledTasks.runNow", { id: hook.id as string });
    await step("paused hook", "scheduledTasks.setEnabled", {
      id: hook.id as string,
      enabled: false,
    });
    await post("a request to a paused task", path, good, signed(good));
    await step("resumed hook", "scheduledTasks.setEnabled", {
      id: hook.id as string,
      enabled: true,
    });
    const log = await call("scheduledTasks.listWebhookDeliveries", { id: hook.id as string });
    note("the log for an older client", log);
    const full = (await call("scheduledTasks.listWebhookDeliveries", {
      id: hook.id as string,
      acceptAnyOutcome: true,
    })) as { success?: { deliveries: Array<{ id: string }> } };
    note("the whole log", full);
    for (const [index, delivery] of (full.success?.deliveries ?? []).entries()) {
      const read = (await call("scheduledTasks.getWebhookDelivery", {
        id: hook.id as string,
        deliveryId: delivery.id,
        acceptAnyOutcome: true,
      })) as { success?: { delivery: { headers: Json } } };
      // The two requests are sent by the same client, from a port of its own.
      if (read.success) delete read.success.delivery.headers.host;
      note(`delivery ${index + 1}`, read);
    }
    await step("a delivery that is not there", "scheduledTasks.getWebhookDelivery", {
      id: hook.id as string,
      deliveryId: "nothing",
    });
    await step("a new token", "scheduledTasks.rotateWebhookToken", { id: hook.id as string });
    const rotated = ((await find(hook.id as string))!.webhook as { path: string }).path;
    note("the token changed", rotated !== path);
    await post("the old address", path, good, signed(good));
    const third = JSON.stringify({ id: 3, action: "closed" });
    await post("the new address", rotated, third, signed(third));
    note("the second run", await settled(hook.id as string, 2));
    await step("no token to rotate", "scheduledTasks.rotateWebhookToken", {
      id: interval.id as string,
    });

    // A held request: its window is the shortest the contract allows.
    const held = taskOf(
      await step("a task that holds requests", "scheduledTasks.upsert", {
        ...base("held"),
        commandId: "cmd-held",
        prompt: "{{body.n}}",
        schedule: {
          type: "webhook",
          signature: null,
          dedupe: { coalesceKey: "{{body.key}}", coalesceWindowSeconds: 10 },
        },
      }),
    );
    const heldPath = (held.webhook as { path: string }).path;
    await post("the first of a window", heldPath, JSON.stringify({ key: "k", n: 1 }));
    await post("one that joins it", heldPath, JSON.stringify({ key: "k", n: 2 }));
    note(
      "while it is held",
      await call("scheduledTasks.listWebhookDeliveries", {
        id: held.id as string,
        acceptAnyOutcome: true,
      }),
    );
    const sent = await settled(held.id as string, 1);
    note("the held run", sent);
    note("its prompts", promptsOf(kind, held.id as string));

    await step("delete a task", "scheduledTasks.delete", { id: hook.id as string });
    await step("delete it again", "scheduledTasks.delete", { id: hook.id as string });
    note("after the deletes", await list());

    // Closed past a due time, then started again.
    const due = (title: string, schedule: Json, more: Json = {}) =>
      call("scheduledTasks.upsert", {
        ...base(title),
        commandId: `cmd-${title}`,
        schedule,
        ...more,
      });
    const daily = { type: "fixed_time", timeOfDay: "12:00" };
    await due("missed", daily);
    await due("late", { type: "interval", everyMs: 3_600_000 });
    await due("overdue-once", { type: "once", runAt: "2031-01-01T00:00:00Z" });
    await due("cut-short", daily);
    await due("switched-off", daily);
    socket.close();
    await server.stop();
    edit(kind, [
      ...["missed", "late", "overdue-once"].map((title): [string, string, string] => [
        "UPDATE scheduled_tasks SET next_run_at = ? WHERE task_id = ?",
        past,
        `scheduled-task:cmd-${title}`,
      ]),
      [
        "UPDATE scheduled_tasks SET last_run_status = 'running', last_run_at = ?, updated_at = ? WHERE task_id = ?",
        past,
        past,
        "scheduled-task:cmd-cut-short",
      ],
      [
        "UPDATE scheduled_tasks SET enabled = 0, next_run_at = ? WHERE task_id = ?",
        past,
        "scheduled-task:cmd-switched-off",
      ],
    ]);
    server = await start(kind, 0);
    socket = await connect(server);
    // The first pass of the restarted scheduler has happened once it has moved
    // the missed task on.
    const passed = Date.now() + 40_000;
    while ((await find("scheduled-task:cmd-missed"))?.lastRunStatus !== "failed") {
      if (Date.now() > passed) break;
      await sleep(200);
    }
    for (const [title, runs] of [
      ["missed", 0],
      ["late", 1],
      ["overdue-once", 1],
      ["cut-short", 1],
      ["switched-off", 0],
    ] as const) {
      const id = `scheduled-task:cmd-${title}`;
      // A one-time task that completed is removed.
      if (title === "overdue-once") await sleep(8_000);
      const task = runs > 0 ? await settled(id, runs) : await find(id);
      note(`started again: ${title}`, task ?? { removed: true });
    }
    socket.close();
  } finally {
    await server.stop();
  }
  return steps;
}

/** Every message a task has sent, oldest first. */
function promptsOf(kind: Kind, taskId: string) {
  const database = new NodeSqlite.DatabaseSync(NodePath.join(stateDir(kind), "statev2.sqlite"), {
    readOnly: true,
  });
  try {
    return database
      .prepare(
        `SELECT json_extract(payload_json, '$.text') AS text FROM orchestration_v2_projection_messages
         WHERE json_extract(payload_json, '$.scheduledTaskId') = ? ORDER BY created_at`,
      )
      .all(taskId)
      .map((row) => String((row as { text: string }).text));
  } finally {
    database.close();
  }
}

// The Rust engine does not start fresh sessions yet (`messages.rs`), so a
// fresh-session task's later runs fail there. Each step named here must differ
// in exactly that way; once the engine can, this list has to go.
const FRESH = "Ocean cannot do this yet: starting a fresh session";
const KNOWN: ReadonlyMap<string, (rust: string) => boolean> = new Map([
  ["fresh_session run 2", (rust) => rust.includes(FRESH)],
  ["fresh_session after run 2", (rust) => rust.includes(FRESH)],
  ["fresh_session thread after run 2", (rust) => !rust.includes("true]]")],
]);

const node = await ask("node");
const rust = await ask("rust");
let known = 0;
const rest = (steps: Array<[string, unknown]>) => steps.filter(([name]) => !KNOWN.has(name));
let unexpected = 0;
for (const [name, expected] of KNOWN) {
  const ours = canonical(rust.find(([step]) => step === name)?.[1]);
  const theirs = canonical(node.find(([step]) => step === name)?.[1]);
  if (ours !== theirs && expected(ours)) {
    known++;
    console.log(`KNOWN DIFFERENCE ${name}`);
  } else {
    unexpected++;
    console.log(`FAIL ${name}: not the known difference\n  node=${theirs}\n  rust=${ours}`);
  }
}
const failed =
  unexpected + compareSteps("Scheduled task", rest(node), rest(rust), args.includes("--show"));
console.log(`${known} differ until the engine starts fresh sessions.`);
if (failed === 0)
  NodeFS.rmSync(run, { recursive: true, force: true, maxRetries: 10, retryDelay: 300 });
if (failed > 0) process.exit(1);
