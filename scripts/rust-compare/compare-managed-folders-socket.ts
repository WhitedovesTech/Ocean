#!/usr/bin/env node
// Makes the "No project" folder and new named projects on the Node server and
// the Rust server, over their real sockets, and compares the answers, the
// stored projects and the files and commits left on disk.
//
//   node scripts/rust-compare/compare-managed-folders-socket.ts \
//     --rust-bin <ocean-server.exe> --work-dir <new folder>
//
// oxlint-disable effecttsgo/node-builtin-import -- Standalone CLI comparison harness.
import * as NodeChildProcess from "node:child_process";
import * as NodeFS from "node:fs";
import * as NodePath from "node:path";

import { type Json, type Kind, openWorkspace } from "./socket-servers.ts";
import { compareSteps } from "./steps.ts";

const { connect, start, restrictedCookie, run, args, outcomeOf } = openWorkspace("managed");
const home = NodePath.join(run, "home");
const identity = NodePath.join(home, ".gitconfig");

const git = (cwd: string, ...args: string[]) =>
  NodeChildProcess.spawnSync("git", args, { cwd, encoding: "utf8" }).stdout;

async function ask(kind: Kind) {
  const base = kind === "node" ? NodePath.join(run, "node") : run;
  const steps: Array<[string, unknown]> = [];
  const server = await start(kind, 0);
  try {
    const socket = await connect(server);
    const ids = new Map<string, string>();
    const normalise = (value: unknown): unknown =>
      JSON.parse(
        JSON.stringify(value ?? null, (key, part: unknown) => {
          if (key === "cause") return undefined;
          if (typeof part !== "string") return part;
          if (/^\d{4}-\d\d-\d\dT/.test(part)) return "<time>";
          return part.replaceAll(base, "<base>").replace(/[0-9a-f]{8}-[0-9a-f-]{27}/g, (id) => {
            if (!ids.has(id)) ids.set(id, `<id${ids.size}>`);
            return ids.get(id)!;
          });
        }),
      );
    const call = async (name: string, tag: string, payload: Json, on = socket) => {
      const reply = await on.call(tag, payload);
      const result = outcomeOf(reply, normalise) as { failure?: string };
      steps.push([name, result.failure === "Die" ? { failure: "Die" } : result]);
      return outcomeOf(reply, (value) => value) as {
        success?: { projectId?: string; workspaceRoot?: string };
      };
    };
    /** The stored project, as an update that changes nothing answers it. */
    let updates = 0;
    const project = (name: string, projectId: string | undefined) =>
      call(`project ${name}`, "projects.mutate", {
        type: "project.update",
        commandId: `look-${updates++}`,
        projectId: projectId ?? "none",
      });
    const files = (name: string, root: string | undefined) => {
      const read = (path: string) => {
        try {
          return NodeFS.readFileSync(NodePath.join(root ?? "", path), "utf8");
        } catch {
          return null;
        }
      };
      steps.push([
        `files ${name}`,
        root && {
          readme: read("README.md"),
          icon: read("assets/icon.svg"),
          log: git(root, "log", "--format=%s", "--name-only"),
          branch: git(root, "symbolic-ref", "--short", "HEAD"),
          status: git(root, "status", "--porcelain"),
        },
      ]);
    };

    // What the clients read before they offer a thread without a project or a new one.
    const reply = (await socket.call("server.getConfig", {})).exit as {
      value?: Record<string, unknown>;
    };
    steps.push([
      "config offers",
      normalise(
        Object.fromEntries(
          ["scratchWorkspaceRoot", "newProjectsRoot", "threadFind", "threadFindProgressive"].map(
            (key) => [key, reply.value?.[key] ?? null],
          ),
        ),
      ),
    ]);
    const first = await call("scratch", "projects.ensureScratch", {});
    await call("scratch again", "projects.ensureScratch", {});
    await project("scratch", first.success?.projectId);
    steps.push(["scratch folder", NodeFS.existsSync(NodePath.join(base, "scratch"))]);

    const create = async (name: string, value: string) => {
      const made = await call(`create ${name}`, "projects.createNew", { name: value });
      await project(name, made.success?.projectId);
      files(name, made.success?.workspaceRoot);
    };
    await create("without a Git identity", "My Demo!");
    NodeFS.writeFileSync(
      identity,
      "[user]\n\tname = Test\n\temail = test@example.invalid\n[init]\n\tdefaultBranch = trunk\n",
    );
    await create("a second of the name", "  My Demo!  ");
    await create("accents", 'Éclair & <Crème> "brûlée"');
    await create("reserved", "CON");
    await create("no letters", "!!!");
    await create("one word", "x");
    await call("blank name", "projects.createNew", { name: "   " });
    await call("long name", "projects.createNew", { name: "n".repeat(201) });
    await call("no name", "projects.createNew", {});
    NodeFS.rmSync(identity);

    const narrow = await connect(server, await restrictedCookie(server, ["terminal:read"]));
    await call("scratch without permission", "projects.ensureScratch", {}, narrow);
    await call("create without permission", "projects.createNew", { name: "n" }, narrow);
    narrow.close();
    socket.close();
  } finally {
    await server.stop();
    NodeFS.rmSync(identity, { force: true });
  }
  return steps;
}

const node = await ask("node");
NodeFS.rmSync(NodePath.join(run, "scratch"), { recursive: true, force: true });
NodeFS.rmSync(NodePath.join(run, "projects"), { recursive: true, force: true });
const rust = await ask("rust");
const failed = compareSteps("Managed folders", node, rust, args.includes("--show"));
NodeFS.rmSync(run, { recursive: true, force: true, maxRetries: 10, retryDelay: 300 });
if (failed > 0) process.exit(1);
