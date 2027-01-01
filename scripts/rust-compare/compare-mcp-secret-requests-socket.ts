#!/usr/bin/env node
// `request_secret` on the Node server and the Rust server: a stand-in agent
// asks, the app's socket answers, and the values are then looked for in the
// databases, the server's output and every answer.
//
//   node scripts/rust-compare/compare-mcp-secret-requests-socket.ts \
//     --rust-bin <ocean-server.exe> --work-dir <new folder>
//
// oxlint-disable effecttsgo/node-builtin-import, effecttsgo/global-date, effecttsgo/global-console -- Standalone CLI comparison harness.
import * as NodeFS from "node:fs";
import * as NodePath from "node:path";

import { type Agent, openAgent } from "./mcp-agent.ts";
import { type Kind, openWorkspace } from "./socket-servers.ts";
import { compareSteps } from "./steps.ts";

const workspace = openWorkspace("mcp-secret-requests");
const { run, args, sleep } = workspace;

type Session = Awaited<ReturnType<Agent["open"]>>;
interface Card {
  readonly id: string;
  readonly type: string;
  readonly secretStatus?: string;
}

async function ask(kind: Kind) {
  const steps: Array<[string, unknown]> = [];
  const agent = await openAgent(workspace, kind, {
    threads: ["main", "held"],
    held: ["held"],
  });
  const state =
    kind === "node" ? NodePath.join(run, "node", "userdata") : NodePath.join(run, "rust-state");
  /** Every value typed into a card or pasted. */
  const typed: Array<string> = [];
  const answers: Array<string> = [];
  const secret = (name: string) => {
    const value = `probe-${name}-value-7f3a`;
    typed.push(value);
    return value;
  };
  const scrub = (value: unknown): unknown =>
    JSON.parse(
      JSON.stringify(value ?? null)
        .replaceAll(JSON.stringify(state).slice(1, -1), "<state>")
        .replaceAll(JSON.stringify(state.replaceAll("\\", "\\\\")).slice(1, -1), "<state>")
        .replace(/secret-ref:[0-9a-f]{32}/g, "secret-ref:<ref>")
        .replace(/(files[\\/]+)[0-9a-f]{32}/g, "$1<file>"),
    ) as unknown;
  try {
    const live = await agent.open(agent.tokenOf("held"));
    const idle = await agent.open(agent.tokenOf("main"));
    const shown = (name: string, answer: Awaited<ReturnType<Session["tool"]>>) => {
      const body = answer.body as {
        result?: { structuredContent?: unknown; content?: unknown; isError?: boolean };
        error?: unknown;
      };
      const result = body.result;
      answers.push(JSON.stringify(answer));
      steps.push([
        name,
        agent.normalise(
          scrub(
            result === undefined
              ? { status: answer.status, error: body.error }
              : { error: result.isError, value: result.structuredContent ?? result.content },
          ),
        ),
      ]);
      return (result?.structuredContent ?? {}) as Record<string, unknown>;
    };
    const call = async (name: string, tool: string, input: object, session: Session = live) =>
      shown(name, await session.tool(tool, input as never));
    const ask = (name: string, input: object, session?: Session) =>
      call(name, "request_secret", { label: "Key", reason: "To test.", ...input }, session);

    const cards = async (): Promise<Array<Card>> => {
      const projection = (await agent.call("orchestration.getThreadProjection", {
        threadId: "held",
      })) as { success: { turnItems: Array<Card> } };
      return projection.success.turnItems.filter((item) => item.type === "secret_request");
    };
    const reply = async (name: string, turnItemId: string, answer: object) => {
      const outcome = (await agent.call("secrets.answerRequest", {
        threadId: "held",
        turnItemId,
        answer,
      })) as { error?: { cause?: unknown } };
      // Rust socket errors carry no `cause`.
      delete outcome.error?.cause;
      steps.push([`${name}: the app is told`, agent.normalise(outcome)]);
    };
    /** The request, answered through the app once its card shows. */
    const answered = async (name: string, input: object, answer: (card: Card) => Promise<void>) => {
      const before = (await cards()).length;
      const pending = live.tool("request_secret", {
        label: "Key",
        reason: "To test.",
        ...input,
      } as never);
      const deadline = Date.now() + 20_000;
      let card: Card | undefined;
      while (card === undefined && Date.now() < deadline) {
        card = (await cards())[before];
        if (card === undefined) await sleep(100);
      }
      if (card === undefined) throw new Error(`${kind}: no card for ${name}`);
      steps.push([`${name}: the card`, agent.normalise(scrub({ ...card, startedAt: null }))]);
      await answer(card);
      const result = shown(`${name}: the agent is told`, await pending);
      const after = (await cards()).find((one) => one.id === card.id)!;
      steps.push([`${name}: the card after`, after.secretStatus]);
      return { result, card };
    };
    const contents = (file: unknown) =>
      typeof file === "string" ? NodeFS.readFileSync(file, "utf8") : null;

    await ask("with no turn under way", {}, idle);
    await ask("fields with a value", { fields: [{ name: "a", label: "A" }], value: "x" });
    await ask("fields as a ref", { fields: [{ name: "a", label: "A" }], delivery: "secretRef" });
    await ask("a pasted value as a ref", { value: "x", delivery: "secretRef" });
    await ask("without a label", { label: "" });

    const pasted = secret("pasted");
    const first = await ask("a pasted value", { value: pasted, clientRequestId: "p" });
    steps.push(["the pasted file holds it", contents(first.file) === pasted]);
    await ask("the same key again", { value: "other", clientRequestId: "p" });
    steps.push(["the file is unchanged", contents(first.file) === pasted]);

    const forSettings = secret("ref");
    const saved = await answered(
      "a ref",
      { url: "https://example.invalid/keys", placeholder: "sk-…" },
      (card) => reply("a ref", card.id, { type: "save", secret: forSettings }),
    );
    await reply("answered twice", saved.card.id, { type: "save", secret: "again" });
    const server = {
      command: "node",
      env: { KEY: { secretRef: saved.result.secretRef, prefix: "Bearer " } },
    };
    await call("the ref fills a setting", "ocean_mcp_server_update", { name: "s", server });
    await call("the ref is used up", "ocean_mcp_server_update", { name: "t", server });
    await call("a ref that is none", "ocean_mcp_server_update", {
      name: "t",
      server: { command: "node", env: { KEY: { secretRef: "secret-ref:nope" } } },
    });

    const inFile = secret("file");
    const file = await answered("a file", { delivery: "file" }, (card) =>
      reply("a file", card.id, { type: "save", secret: inFile }),
    );
    steps.push(["the file holds it", contents(file.result.file) === inFile]);

    const user = secret("user");
    const fields = [
      { name: "user", label: "User", secret: false },
      { name: "pass", label: "Password" },
      { name: "note", label: "Note", optional: true },
    ];
    const both = await answered("fields", { fields }, async (card) => {
      await reply("too few", card.id, { type: "save", values: { user } });
      await reply("an unknown field", card.id, {
        type: "save",
        values: { user, pass: "p", other: "o" },
      });
      await reply("one value for fields", card.id, { type: "save", secret: "x" });
      await reply("fields", card.id, { type: "save", values: { user, pass: secret("pass") } });
    });
    const files = (both.result.files ?? {}) as Record<string, string>;
    steps.push([
      "each field has its file",
      [Object.keys(files).toSorted(), contents(files.user) === user, contents(files.pass)?.length],
    ]);

    await answered("declined", {}, (card) => reply("declined", card.id, { type: "decline" }));
    const late = await answered("timed out", { timeoutMs: 1_200 }, async () => {});
    await reply("after the time", late.card.id, { type: "save", secret: "late" });
    await reply("an unknown card", "turn-item:secret-request:held:nope", { type: "decline" });
    await answered("the turn is stopped", {}, async () => {
      await call("interrupt itself", "ocean_thread_interrupt", { threadId: "held" }, live);
    });
    steps.push(["every card", agent.normalise((await cards()).map((card) => card.secretStatus))]);

    await sleep(500);
    const stored = NodeFS.readdirSync(state)
      .filter((name) => name.includes(".sqlite"))
      .map((name) => NodeFS.readFileSync(NodePath.join(state, name)));
    steps.push([
      "no value in a database",
      stored.length > 0 && typed.every((value) => stored.every((bytes) => !bytes.includes(value))),
    ]);
    steps.push([
      "no value in the server's output",
      typed.every((value) => !agent.server.output().includes(value)),
    ]);
    steps.push([
      "no value in an answer",
      typed.every((value) => answers.every((answer) => !answer.includes(value))),
    ]);
    return steps;
  } finally {
    await agent.close();
  }
}

const node = await ask("node");
if (args.includes("--node-only")) {
  for (const [name, value] of node) console.log(name, JSON.stringify(value).slice(0, 1500));
  process.exit(0);
}
const rust = await ask("rust");
if (args.includes("--show-node")) {
  for (const [name, value] of node) console.log(name, JSON.stringify(value).slice(0, 900));
}
// Equal is not enough for these: a value in both databases would be equal too.
const leaked = [...node, ...rust].filter(
  ([name, value]) => (name.startsWith("no value") || name.endsWith("holds it")) && value !== true,
);
for (const [name] of leaked) console.log(`FAIL ${name}: not true`);
const failed =
  leaked.length + compareSteps("MCP secret requests", node, rust, args.includes("--show"));
NodeFS.rmSync(run, { recursive: true, force: true, maxRetries: 30, retryDelay: 500 });
if (failed > 0) process.exit(1);
