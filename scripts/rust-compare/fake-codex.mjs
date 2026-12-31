// A stand-in for `codex app-server`: answers each request with the frames of
// one recorded turn, whatever the prompt is, and what a server asks before it
// offers the agent. No account and no network.
//
//   node fake-codex.mjs app-server
import * as NodeFS from "node:fs";
import * as NodeReadline from "node:readline";

// An update comparison reads the version from the stand-in's package file.
const packageFile = process.env.FAKE_CODEX_PACKAGE;
const installed = packageFile
  ? JSON.parse(NodeFS.readFileSync(packageFile, "utf8")).version
  : undefined;
if (installed === "broken") {
  process.stderr.write("stand-in: this release does not start\n");
  process.exit(1);
}

if (process.argv.includes("--version")) {
  process.stdout.write(`codex-cli ${installed ?? "0.156.1"}\n`);
  process.exit(0);
}

const recording = new URL(
  "../../apps/server/testkit/fixtures/simple/codex_transcript.ndjson",
  import.meta.url,
);
const results = new Map();
const after = new Map();
let method;
for (const line of NodeFS.readFileSync(recording, "utf8").split("\n").filter(Boolean)) {
  const entry = JSON.parse(line);
  if (entry.type === "expect_outbound" && entry.frame.method) method = entry.frame.method;
  if (entry.type !== "emit_inbound") continue;
  if (entry.frame.id !== undefined && entry.frame.result !== undefined) {
    results.set(method, entry.frame.result);
  } else {
    after.set(method, [...(after.get(method) ?? []), entry.frame]);
  }
}

// A resumed thread is answered as a started one is.
results.set("thread/resume", results.get("thread/start"));
const model = (id, index) => ({
  id,
  model: id,
  displayName: id,
  description: "",
  hidden: false,
  isDefault: index === 0,
  defaultReasoningEffort: "low",
  supportedReasoningEfforts: [{ reasoningEffort: "low", description: "" }],
});
for (const [name, result] of [
  ["account/read", { account: { type: "apiKey" }, requiresOpenaiAuth: false }],
  ["skills/list", { data: [] }],
  ["model/list", { data: ["gpt-6.3-astra", "gpt-6-luna"].map(model), nextCursor: null }],
  ["config/read", { config: {}, origins: {} }],
  ["configRequirements/read", { requirements: null }],
  ["feedback/upload", { threadId: "fb-123" }],
]) {
  results.set(name, result);
}
if (installed) {
  results.set("initialize", {
    ...results.get("initialize"),
    userAgent: `Ocean/${installed} (Windows 11; x86_64)`,
  });
}

const nativeThread = results.get("thread/start").thread.id;
const nativeTurn = results.get("turn/start").turn.id;
// Each thread and turn gets ids of its own, as the real program's do, also
// when one process holds several threads.
let thread = nativeThread;
let threads = 0;
let turns = 0;
// The turns of each thread, newest first, for a rewind.
const history = new Map();
// The end of a turn that waits to be stopped, by thread.
const stoppable = new Map();
// The recorded reply has one id. A test that keeps several replies asks for
// ids of their own, which the real program always gives.
const unique = process.env.FAKE_UNIQUE_IDS === "1" ? `${process.pid}` : undefined;
const own = (value) => {
  const text = JSON.stringify(value)
    .replaceAll(nativeThread, thread)
    .replaceAll(nativeTurn, `${thread}-turn-${turns}`);
  return JSON.parse(
    unique === undefined
      ? text
      : text.replaceAll(/msg_[0-9a-f]{20,}/g, `msg_${thread}_${turns}_${unique}`),
  );
};
const send = (frame) => process.stdout.write(`${JSON.stringify(frame)}\n`);

// A test that must see what a server told the agent names a file for it.
const log = process.env.FAKE_AGENT_LOG;

NodeReadline.createInterface({ input: process.stdin }).on("line", (line) => {
  const request = JSON.parse(line);
  if (log) {
    NodeFS.appendFileSync(log, `${JSON.stringify({ argv: process.argv.slice(2), ...request })}\n`);
  }
  if (request.id === undefined || request.method === undefined) return;
  if (request.method === "thread/start") {
    threads += 1;
    const own = String(process.pid % 1_000_000).padStart(6, "0");
    thread = `${nativeThread.slice(0, -8)}${own}${String(threads % 100).padStart(2, "0")}`;
  } else if (request.params?.threadId) {
    thread = request.params.threadId;
  }
  if (request.method === "turn/start") {
    turns += 1;
    const { turn } = results.get("turn/start");
    const done = { ...turn, id: `${thread}-turn-${turns}`, items: [], status: "completed" };
    history.set(thread, [done, ...(history.get(thread) ?? [])]);
  }
  // A rewind reads the thread and its turns, then drops the newer ones.
  if (request.method === "thread/turns/list") {
    send({ id: request.id, result: { data: history.get(thread) ?? [], nextCursor: null } });
    return;
  }
  if (request.method === "thread/read" || request.method === "thread/revert") {
    const dropped = (history.get(thread) ?? []).findIndex(
      (turn) => turn.id === request.params.beforeTurnId,
    );
    if (dropped >= 0) history.set(thread, history.get(thread).slice(dropped + 1));
    const { thread: started } = results.get("thread/start");
    const stored = { ...started, historyMode: "paginated", status: { type: "idle" } };
    const reply = { id: request.id, result: own({ thread: stored }) };
    // A test that must act while the provider rewinds holds the answer back.
    const hold = process.env.FAKE_REWIND_HOLD;
    if (!hold || !NodeFS.existsSync(hold)) {
      send(reply);
      return;
    }
    NodeFS.writeFileSync(`${hold}.reached`, "");
    const waiting = setInterval(() => {
      if (NodeFS.existsSync(hold)) return;
      clearInterval(waiting);
      send(reply);
    }, 20);
    return;
  }
  send({ id: request.id, result: own(results.get(request.method) ?? {}) });
  // A test that needs a turn still under way asks for it in the prompt.
  const held = JSON.stringify(request.params ?? null).includes("keep this turn open");
  // The agent process ends on its own while the turn is held.
  if (held && JSON.stringify(request.params ?? null).includes("then exit")) {
    setTimeout(() => process.exit(1), 25_000);
  }
  // Codex reports the end of a turn it was told to stop. A test that needs
  // that asks for a turn open "until stopped".
  if (held && JSON.stringify(request.params ?? null).includes("until stopped")) {
    const completed = after.get("turn/start").find((frame) => frame.method === "turn/completed");
    const end = own(completed);
    end.params.turn.status = "interrupted";
    stoppable.set(thread, end);
  }
  if (request.method === "turn/interrupt" && stoppable.has(thread)) {
    const end = stoppable.get(thread);
    stoppable.delete(thread);
    setTimeout(() => send(end), 40);
  }
  const frames = (after.get(request.method) ?? []).filter(
    (frame) => !(held && frame.method === "turn/completed"),
  );
  // And one that needs a turn to end after it has had time to make its calls.
  const late = JSON.stringify(request.params ?? null).includes("finish this turn later");
  for (const [index, frame] of frames.entries()) {
    const sent = own(frame);
    const wait = late && frame.method === "turn/completed" ? 8_000 : 0;
    setTimeout(() => send(sent), 40 * (index + 1) + wait);
  }
  // A test that needs Codex to ask before it runs one of Ocean's tools.
  if (JSON.stringify(request.params ?? null).includes("ask to run a tool")) {
    const approval = {
      id: 2,
      method: "mcpServer/elicitation/request",
      params: {
        serverName: "ocean",
        threadId: thread,
        turnId: `${thread}-turn-${turns}`,
        mode: "form",
        message: "Allow ocean to run send_to_user?",
        requestedSchema: { type: "object", properties: {} },
        _meta: {
          codex_approval_kind: "mcp_tool_call",
          tool_name: "send_to_user",
          persist: ["session", "always"],
        },
      },
    };
    setTimeout(() => send(approval), 40 * (frames.length + 1));
  }
  // A test whose tool asks its caller has Codex pass the question on, once the
  // test says what it was.
  if (JSON.stringify(request.params ?? null).includes("ask when told")) {
    const asked = `${process.env.FAKE_AGENT_LOG}.ask`;
    const [at, turn] = [thread, turns];
    let count = 0;
    setInterval(() => {
      if (!NodeFS.existsSync(asked)) return;
      const message = NodeFS.readFileSync(asked, "utf8");
      NodeFS.unlinkSync(asked);
      count += 1;
      send({
        id: 9100 + count,
        method: "mcpServer/elicitation/request",
        params: {
          serverName: "ocean",
          threadId: at,
          turnId: `${at}-turn-${turn}`,
          mode: "form",
          message,
          requestedSchema: { type: "object", properties: {} },
        },
      });
    }, 100).unref();
  }
  // A test that needs a question waiting for an answer asks for one too.
  if (JSON.stringify(request.params ?? null).includes("ask a question")) {
    const question = {
      id: 1,
      method: "item/tool/requestUserInput",
      params: {
        threadId: thread,
        turnId: `${thread}-turn-${turns}`,
        itemId: "call_question",
        questions: [
          {
            id: "choice",
            header: "Fixture",
            question: "Which one?",
            isOther: true,
            isSecret: false,
            options: [{ label: "One", description: "The first." }],
          },
        ],
        isBlocking: true,
        autoResolutionMs: null,
      },
    };
    setTimeout(() => send(question), 40 * (frames.length + 1));
  }
});
