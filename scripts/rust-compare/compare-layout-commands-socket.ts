#!/usr/bin/env node
// Compares workspace.layoutCommands and workspace.approveLayoutCommands between
// the Node and Rust servers over their real sockets.
//
//   node scripts/rust-compare/compare-layout-commands-socket.ts \
//     --rust-bin <ocean-server.exe> --work-dir <new folder>
//
// oxlint-disable effecttsgo/node-builtin-import -- Standalone CLI comparison harness.
import * as NodeFS from "node:fs";
import * as NodePath from "node:path";

import { type Json, type Kind, openWorkspace } from "./socket-servers.ts";
import { compareSteps } from "./steps.ts";

const { connect, start, restrictedCookie, run, args, outcomeOf } = openWorkspace("layout-commands");

const write = (path: string, contents: string) => {
  NodeFS.mkdirSync(NodePath.dirname(path), { recursive: true });
  NodeFS.writeFileSync(path, contents);
};

function build(kind: Kind) {
  const base = NodePath.join(run, `lc-${kind}`);
  const p1 = NodePath.join(base, "p1");
  const p2 = NodePath.join(base, "p2");
  const pEmpty = NodePath.join(base, "p-empty");
  const pBad = NodePath.join(base, "p-bad");
  NodeFS.mkdirSync(p1, { recursive: true });
  NodeFS.mkdirSync(p2, { recursive: true });
  NodeFS.mkdirSync(pEmpty, { recursive: true });
  NodeFS.mkdirSync(pBad, { recursive: true });

  write(
    NodePath.join(p1, "ocean.json"),
    JSON.stringify({
      worktreeLayout: {
        create: "echo create-v1",
        remove: "echo remove-v1",
      },
    }),
  );
  write(
    NodePath.join(p2, "ocean.json"),
    JSON.stringify({
      worktreeLayout: {
        create: "  echo create-v1  ",
      },
    }),
  );
  write(NodePath.join(pBad, "ocean.json"), JSON.stringify({ worktreeLayout: { remove: "only" } }));

  return { base, p1, p2, pEmpty, pBad };
}

async function ask(kind: Kind) {
  const fixture = build(kind);
  const steps: Array<[string, unknown]> = [];
  const server = await start(kind, 0);
  try {
    const socket = await connect(server);
    const call = async (name: string, tag: string, payload: Json, on = socket) => {
      const result = outcomeOf(await on.call(tag, payload), (value) =>
        JSON.parse(
          JSON.stringify(value ?? null, (key, part: unknown) =>
            key === "cause" ? undefined : part,
          ),
        ),
      ) as { failure?: string };
      steps.push([name, result.failure === "Die" ? { failure: "Die" } : result]);
    };

    const register = async (id: string, workspaceRoot: string) => {
      await call("register", "projects.mutate", {
        type: "project.create",
        commandId: `c-${id}`,
        projectId: id,
        title: id,
        workspaceRoot,
      });
      steps.pop();
    };
    await register("p1", fixture.p1);
    await register("p2", fixture.p2);
    await register("p-empty", fixture.pEmpty);
    await register("p-bad", fixture.pBad);

    await call("list unknown project", "workspace.layoutCommands", { projectId: "nope" });
    await call("list blank project", "workspace.layoutCommands", { projectId: "  " });
    await call("list empty project", "workspace.layoutCommands", { projectId: "p-empty" });
    await call("list invalid ocean.json", "workspace.layoutCommands", { projectId: "p-bad" });
    await call("list unapproved p1", "workspace.layoutCommands", { projectId: "p1" });
    await call("list trimmed p2", "workspace.layoutCommands", { projectId: "p2" });

    // Approve create only for p1; remove and p2 stay unapproved.
    await call("approve p1 create", "workspace.approveLayoutCommands", {
      projectId: "p1",
      approvals: [{ kind: "create", command: "echo create-v1" }],
    });
    await call("list p2 still unapproved", "workspace.layoutCommands", { projectId: "p2" });
    // Approval hashes the exact string: a trailing space must NOT approve the trimmed command.
    await call("approve p2 with trailing space", "workspace.approveLayoutCommands", {
      projectId: "p2",
      approvals: [{ kind: "create", command: "echo create-v1 " }],
    });

    // Changing one character invalidates approval.
    write(
      NodePath.join(fixture.p1, "ocean.json"),
      JSON.stringify({
        worktreeLayout: {
          create: "echo create-v1!",
          remove: "echo remove-v1",
        },
      }),
    );
    await call("list p1 after one-char change", "workspace.layoutCommands", { projectId: "p1" });

    // Restore original text -> old exact approval still matches.
    write(
      NodePath.join(fixture.p1, "ocean.json"),
      JSON.stringify({
        worktreeLayout: {
          create: "echo create-v1",
          remove: "echo remove-v1",
        },
      }),
    );
    await call("list p1 restored", "workspace.layoutCommands", { projectId: "p1" });

    // Approve remove, then withdraw create with null.
    await call("approve remove and withdraw create", "workspace.approveLayoutCommands", {
      projectId: "p1",
      approvals: [
        { kind: "remove", command: "echo remove-v1" },
        { kind: "create", command: null },
      ],
    });

    // Oversized approval command is a contract defect.
    await call("approve oversized command", "workspace.approveLayoutCommands", {
      projectId: "p1",
      approvals: [{ kind: "create", command: "x".repeat(4097) }],
    });

    // Permissions: filesystem:read can list but not approve; terminal:read can do neither.
    const readOnly = await connect(server, await restrictedCookie(server, ["filesystem:read"]));
    await call(
      "list with filesystem:read",
      "workspace.layoutCommands",
      { projectId: "p1" },
      readOnly,
    );
    await call(
      "approve with filesystem:read",
      "workspace.approveLayoutCommands",
      { projectId: "p1", approvals: [{ kind: "create", command: "echo create-v1" }] },
      readOnly,
    );
    readOnly.close();

    const narrow = await connect(server, await restrictedCookie(server, ["terminal:read"]));
    await call("list with terminal:read", "workspace.layoutCommands", { projectId: "p1" }, narrow);
    narrow.close();

    socket.close();
  } finally {
    await server.stop();
  }
  return steps;
}

const node = await ask("node");
const rust = await ask("rust");
const failed = compareSteps("Layout commands", node, rust, args.includes("--show"));
NodeFS.rmSync(run, { recursive: true, force: true, maxRetries: 10, retryDelay: 300 });
if (failed > 0) process.exit(1);
