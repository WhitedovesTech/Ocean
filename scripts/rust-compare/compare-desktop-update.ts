#!/usr/bin/env node
// Another device asking a desktop-hosted environment to update
// (`server.updateServer`, `updateServerWithProgress`, `commitDesktopUpdate`), on
// the Node server and the Rust server. The script plays the desktop app: it
// reads what each server asks on the control pipe and reports back, so nothing
// is checked for, downloaded or installed.
//
//   node scripts/rust-compare/compare-desktop-update.ts \
//     --rust-bin <ocean-server.exe> --work-dir <new folder>
//
// oxlint-disable effecttsgo/node-builtin-import -- Standalone CLI comparison harness.
import * as NodeFS from "node:fs";
import * as NodePath from "node:path";

import { fakeAgentSettings } from "./decoy.ts";
import { type Kind, startDesktop, testProfile } from "./desktop-server.ts";
import { type Json, openWorkspace } from "./socket-servers.ts";
import { compareSteps } from "./steps.ts";

const { args, connect, run, sleep } = openWorkspace("desktop-update");
const rustBin = args[args.indexOf("--rust-bin") + 1]!;
const webDir = NodePath.join(run, "web");

/** The app's updater, as a report carries it. */
const state = (status: string, extra: Json = {}) => ({
  enabled: true,
  status,
  channel: "latest",
  currentVersion: "0.2.0",
  hostArch: "x64",
  appArch: "x64",
  runningUnderArm64Translation: false,
  availableVersion: null,
  downloadedVersion: null,
  releaseNotes: [],
  omittedReleaseCount: 0,
  downloadPercent: null,
  checkedAt: null,
  message: null,
  errorContext: null,
  canRetry: false,
  ...extra,
});

async function ask(kind: Kind, installs: boolean) {
  const steps: Array<[string, unknown]> = [];
  const root = NodePath.join(run, `${kind}-${installs ? "installs" : "cannot"}`);
  const { env } = testProfile(root);
  const home = NodePath.join(root, "ocean");
  NodeFS.mkdirSync(NodePath.join(home, "userdata"), { recursive: true });
  NodeFS.writeFileSync(NodePath.join(home, "userdata", "settings.json"), fakeAgentSettings(root));
  const server = await startDesktop({
    kind,
    rustBin,
    webDir,
    home,
    env,
    settings: installs ? { desktopAppUpdate: true } : {},
  });
  try {
    // As the app, which says hello before anything else.
    server.telemetry({ version: 1, type: "desktopTelemetryHello", electronPid: process.pid });
    const socket = await connect(server);
    /** Ids differ between any two runs. */
    const ids = new Map<string, string>();
    const settle = (value: unknown): unknown =>
      JSON.parse(
        JSON.stringify(value ?? null).replace(
          /[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}/g,
          (id) => {
            if (!ids.has(id)) ids.set(id, `<id ${ids.size + 1}>`);
            return ids.get(id)!;
          },
        ),
      );
    const step = (name: string, value: unknown) => void steps.push([name, settle(value)]);

    const config = (await socket.call("server.getConfig", {})) as {
      exit?: { value?: { environment: { capabilities: Json } } };
    };
    const capabilities = config.exit?.value?.environment.capabilities ?? {};
    step(
      "what the environment offers",
      Object.fromEntries(
        [
          "serverSelfUpdate",
          "serverSelfUpdateProgress",
          "desktopAppUpdate",
          "desktopAppChannelSwitch",
          "serverUpdateStaging",
          "serverInstallation",
        ].map((key) => [key, capabilities[key] ?? null]),
      ),
    );

    /** What the server asked of the app since the last look. */
    let read = 0;
    const asked = async () => {
      await sleep(400);
      const all = server.control().filter((line) => String(line.type).includes("DesktopUpdate"));
      const fresh = all.slice(read);
      read = all.length;
      return fresh;
    };
    const events = (id: number) => socket.events(id).map((event) => event.exit ?? event);
    const ended = (queue: Array<Json>) => queue.some((event) => event.exit !== undefined);

    /** One update asked for, answered by the app with `reports`. */
    const update = async (
      name: string,
      tag: string,
      payload: Json,
      reports: ReadonlyArray<Json>,
    ) => {
      const id = socket.send(tag, payload);
      const [request] = await asked();
      step(`${name}: asked of the app`, request ?? null);
      for (const report of reports) {
        server.telemetry({
          version: 1,
          type: "desktopUpdateStatus",
          requestId: request?.requestId,
          ...report,
        });
        await sleep(150);
      }
      await socket.until(id, ended, name);
      step(`${name}: answer`, events(id));
      return request;
    };
    const progress = "server.updateServerWithProgress";
    const unary = "server.updateServer";
    // The app is asked whether or not it said it installs updates; only what
    // the environment offers differs.
    if (!installs) {
      await update("an app that did not say it installs", unary, { targetVersion: "0.2.1" }, [
        { outcome: "up-to-date", state: state("up-to-date") },
      ]);
      return steps;
    }
    const ready = await update("downloaded and ready", progress, { targetVersion: "0.2.1" }, [
      { state: state("checking") },
      { state: state("downloading", { availableVersion: "0.2.1", downloadPercent: 40 }) },
      { state: state("downloaded", { downloadedVersion: "0.2.1" }) },
      { outcome: "ready-to-install", state: state("downloaded", { downloadedVersion: "0.2.1" }) },
    ]);
    await update("ready, held under an earlier request", unary, { targetVersion: "0.2.1" }, [
      {
        outcome: "ready-to-install",
        preparedRequestId: "earlier",
        state: state("downloaded", { availableVersion: "0.2.1" }),
      },
    ]);
    await update("already newest", unary, { targetVersion: "0.2.1" }, [
      { outcome: "up-to-date", state: state("up-to-date") },
    ]);
    await update(
      "already newest on a switched track",
      unary,
      { targetVersion: "0.2.0", channel: "latest" },
      [{ outcome: "up-to-date", state: state("up-to-date") }],
    );
    await update("failed with a reason", unary, { targetVersion: "0.2.1" }, [
      { outcome: "failed", reason: "No network.", state: state("error", { message: "Other" }) },
    ]);
    await update("failed with the app's message", progress, { targetVersion: "0.2.1" }, [
      { state: state("available", { availableVersion: "0.2.1" }) },
      { outcome: "failed", state: state("error", { message: "The download broke." }) },
    ]);
    await update("failed with no word of why", unary, { targetVersion: "0.2.1" }, [
      { outcome: "failed", state: state("error") },
    ]);
    await update("tracks that differ", unary, { targetVersion: "0.2.1" }, [
      {
        outcome: "failed",
        state: state("error", {
          message: "This build is from another track.",
          trackMismatch: { buildChannel: "nightly" },
          channel: "latest",
        }),
      },
    ]);

    for (const [name, payload] of [
      [
        "to Nightly with no database check",
        { targetVersion: "0.3.0-nightly.20261230.1", channel: "nightly" },
      ],
      [
        "to a track that does not know this database",
        {
          targetVersion: "0.3.0-nightly.20261230.1",
          channel: "nightly",
          targetDatabaseMigration: 1,
        },
      ],
      ["with no version", {}],
      ["to an unknown track", { targetVersion: "0.2.1", channel: "beta" }],
    ] as const) {
      const id = socket.send(unary, payload);
      await socket.until(id, ended, name);
      // A payload the schema refuses is a defect on both; only Node words it.
      const [answer] = events(id) as Array<{ cause?: Array<{ _tag?: string }> }>;
      step(
        `an update ${name}`,
        name === "with no version" || name === "to an unknown track"
          ? { failure: answer?.cause?.[0]?._tag }
          : events(id),
      );
      step(`an update ${name}: asked of the app`, await asked());
    }

    // One at a time, and a caller that gives up cancels it.
    const first = socket.send(unary, { targetVersion: "0.2.1" });
    await asked();
    const second = socket.send(unary, { targetVersion: "0.2.1" });
    await socket.until(second, ended, "a second update");
    step("a second update while one runs", events(second));
    socket.interrupt(first);
    step("giving it up", await asked());
    await update("after giving up", unary, { targetVersion: "0.2.1" }, [
      { outcome: "up-to-date", state: state("up-to-date") },
    ]);

    // The install: the app would end this server. Here it reports a failure.
    const commit = socket.send("server.commitDesktopUpdate", { requestId: ready?.requestId });
    step("commit: asked of the app", await asked());
    server.telemetry({
      version: 1,
      type: "desktopUpdateStatus",
      requestId: ready?.requestId,
      outcome: "failed",
      reason: "The installer did not start.",
      state: state("error"),
    });
    await socket.until(commit, ended, "the commit");
    step("commit: answer", events(commit));
    const again = socket.send("server.commitDesktopUpdate", { requestId: ready?.requestId });
    await socket.until(again, ended, "a commit of a failed install");
    step("commit again: answer", events(again));
  } finally {
    await server.stop();
  }
  return steps;
}

const node = [...(await ask("node", true)), ...(await ask("node", false))];
const rust = [...(await ask("rust", true)), ...(await ask("rust", false))];
NodeFS.writeFileSync(NodePath.join(run, "node.json"), JSON.stringify(node, null, 1));
NodeFS.writeFileSync(NodePath.join(run, "rust.json"), JSON.stringify(rust, null, 1));
process.exitCode = compareSteps("Desktop update", node, rust, args.includes("--show")) ? 1 : 0;
