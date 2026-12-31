#!/usr/bin/env node
// What each server says it is, which clients build their screens from. The
// Rust server must say nothing Node does not, and each capability it leaves out
// must be named here; where a method proves one, the method is called to see
// that the list still tells the truth.
//
//   node scripts/rust-compare/compare-descriptor-socket.ts \
//     --rust-bin <ocean-server.exe> --work-dir <new folder>
//
// oxlint-disable effecttsgo/node-builtin-import, effecttsgo/global-fetch -- Standalone CLI comparison harness.
import * as NodeFS from "node:fs";
import * as NodePath from "node:path";

import { type Json, type Kind, openWorkspace } from "./socket-servers.ts";
import { compareSteps } from "./steps.ts";

const { connect, start, run, args } = openWorkspace("descriptor");

/** Node's capabilities the Rust server does not have yet. */
const LACKING = new Set([
  "agentFeedback",
  "agentMcpServerUpdates",
  "cloudMintKeyManifests",
  "environmentThemes",
  "hostPressure",
  "linkClientPairing",
  "linkFence",
  "linkPairingForLink",
  "linkThreadStream",
  "mcpApprovalCodes",
  "mcpHostedApproval",
  "mcpModeLimitHeader",
  "modelCatalogRefresh",
  "npmReleaseLookup",
  "oneTimeSchedules",
  "otlpEndpointCheck",
  "peerLinkPairingCodes",
  "peerLinks",
  "providerWorkspaceSnapshotsOnDemand",
  "questionAttachments",
  "runScopedThreadWait",
  "scheduledTaskGateScripts",
  "secretSourceCheck",
  "scheduledTaskSendMode",
  "scheduledTaskThreadModes",
  "freshContext",
  "serverInstallation",
  "serverResolvedCommandContext",
  "textGeneratorUpdates",
  "threadAutoSettlement",
  "threadAutoSettlementScope",
  "threadForceStop",
  "threadHandoffBlocked",
  "threadImport",
  "usageLimitSources",
  "usageModelAliases",
  "usagePriceOverrides",
  "worktreeLaunchWithoutBaseRef",
]);

/** A method that answers only where the capability holds. */
const METHODS: Readonly<Record<string, string>> = {
  connectionProbe: "server.probe",
  secretSourceCheck: "server.checkSecretSource",
  projectCloneTracking: "projectClone.cancel",
  ignoredFileListing: "projects.listIgnoredFiles",
  pullRequests: "pullRequests.list",
  pullRequestChecks: "pullRequests.checks",
  pullRequestStackActions: "pullRequests.stack",
  linkedThreadRefreshes: "pullRequests.linkedThreads",
  issues: "issues.list",
  issueLinkedThreads: "issues.linkedThreads",
  gitLabIssueSummaries: "issues.summaries",
  threadProjectFromScratch: "projects.ensureScratch",
  issueTrackerAccounts: "issueTrackers.list",
  databaseStorage: "server.getDatabaseStorage",
  storageCleanupRun: "server.runStorageCleanup",
  npmReleaseLookup: "server.getNpmRelease",
  serverSelfUpdate: "server.updateServer",
};

/**
 * The Node server's own files, as the desktop app names them: speech and the
 * browser are claimed only where they are there to run.
 */
const bundle = {
  OCEAN_SPEECH_WORKER: NodePath.resolve("apps/server/dist/bin.mjs"),
  OCEAN_SPEECH_NODE: process.execPath,
};

async function ask(kind: Kind) {
  if (kind === "node") {
    const state = NodePath.join(run, "node", "userdata");
    NodeFS.mkdirSync(state, { recursive: true });
    NodeFS.writeFileSync(
      NodePath.join(state, "settings.json"),
      JSON.stringify({ providers: { codex: { enabled: false }, claudeAgent: { enabled: false } } }),
    );
  } else {
    await (await start(kind, 0, [], bundle)).stop();
    NodeFS.writeFileSync(
      NodePath.join(run, "rust-state", "settings.json"),
      JSON.stringify({ providers: { codex: { enabled: false }, claudeAgent: { enabled: false } } }),
    );
  }
  const server = await start(kind, 0, [], bundle);
  const descriptor = async () => {
    const response = await fetch(`http://127.0.0.1:${server.port}/.well-known/ocean/environment`);
    return (await response.json()) as Json;
  };
  const before = await descriptor();
  const socket = await connect(server);
  const answered = async (method: string) =>
    !JSON.stringify(await socket.call(method, {})).includes("cannot do this yet");
  const methods = new Map<string, boolean>();
  for (const [capability, method] of Object.entries(METHODS)) {
    methods.set(capability, await answered(method));
  }
  await socket.call("server.updateSettings", { patch: { environmentName: "  Named here  " } });
  const after = await descriptor();
  socket.close();
  await server.stop();
  return { before, after, methods };
}

const node = await ask("node");
const rust = await ask("rust");

const capabilities = (descriptor: Json) => descriptor.capabilities as Json;
const nodeCapabilities = capabilities(node.before);
const rustCapabilities = capabilities(rust.before);
const platform = (descriptor: Json) => descriptor.platform;

const expected: Array<[string, unknown]> = [];
const actual: Array<[string, unknown]> = [];
const step = (name: string, want: unknown, got: unknown) => {
  expected.push([name, want]);
  actual.push([name, got]);
};

step("platform", platform(node.before), platform(rust.before));
step("server version", node.before.serverVersion, rust.before.serverVersion);
step(
  "orchestration protocol",
  node.before.orchestrationProtocolVersion,
  rust.before.orchestrationProtocolVersion,
);
step("a name from Settings", node.after.label, rust.after.label);
for (const key of Object.keys(nodeCapabilities).toSorted()) {
  if (key === "voiceSynthesis") {
    // Said outright: a client takes a server that omits it for one that reads aloud.
    step("capability voiceSynthesis is off", false, rustCapabilities[key]);
  } else if (LACKING.has(key)) {
    step(`capability ${key} is left out`, null, rustCapabilities[key] ?? null);
  } else {
    step(`capability ${key}`, nodeCapabilities[key], rustCapabilities[key] ?? null);
  }
}
// Node says neither, which clients take for "all of them".
const OWN: Readonly<Record<string, unknown>> = {
  providerDrivers: ["codex", "claudeAgent", "opencode", "antigravity"],
  managedProviderAccounts: false,
  workflows: false,
  guestLinks: false,
  sourceControlHosts: ["github"],
};
for (const [key, value] of Object.entries(OWN)) {
  step(`capability ${key}`, value, rustCapabilities[key] ?? null);
}
step(
  "no other capability Node lacks",
  [],
  Object.keys(rustCapabilities).filter((key) => !(key in nodeCapabilities) && !(key in OWN)),
);
for (const [capability, method] of Object.entries(METHODS)) {
  step(
    `${method} is ${LACKING.has(capability) ? "not " : ""}answered`,
    !LACKING.has(capability),
    rust.methods.get(capability),
  );
}

const failed = compareSteps("Descriptor", expected, actual, args.includes("--show"));
NodeFS.rmSync(run, { recursive: true, force: true, maxRetries: 30, retryDelay: 500 });
if (failed > 0) process.exit(1);
