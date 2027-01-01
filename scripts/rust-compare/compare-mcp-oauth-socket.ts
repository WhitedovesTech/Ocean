#!/usr/bin/env node
// Compare MCP OAuth sign-in RPCs (mcpGateway.servers, mcpGateway.signIn.start/complete,
// mcpGateway.signOut, provider.mcpSignIn.start/complete) across Node and Rust
// using a local fake authorization server only. Secrets are never printed.
// oxlint-disable effecttsgo/node-builtin-import -- Standalone comparison.
import * as NodeCrypto from "node:crypto";
import * as NodeFS from "node:fs";
import * as NodeHttp from "node:http";
import * as NodePath from "node:path";
import { type Kind, openWorkspace } from "./socket-servers.ts";
import { compareSteps } from "./steps.ts";

const workspace = openWorkspace("mcp-oauth");
const { args, run, start, connect, outcomeOf } = workspace;

interface FakeAuthState {
  port: number;
  lastChallenge: string | null;
  lastState: string | null;
  lastRedirectUri: string | null;
  tokenCalls: number;
  tokenSawMatchingVerifier: boolean;
  close: () => Promise<void>;
}

async function startFakeAuthServer(): Promise<FakeAuthState> {
  const state: FakeAuthState = {
    port: 0,
    lastChallenge: null,
    lastState: null,
    lastRedirectUri: null,
    tokenCalls: 0,
    tokenSawMatchingVerifier: false,
    close: async () => {},
  };
  let baseUrl = "";
  const server = NodeHttp.createServer((req, res) => {
    const url = new URL(req.url ?? "/", baseUrl);
    if (
      url.pathname === "/.well-known/oauth-protected-resource/mcp" ||
      url.pathname === "/.well-known/oauth-protected-resource"
    ) {
      res.writeHead(200, { "content-type": "application/json" });
      res.end(
        JSON.stringify({
          resource: `${baseUrl}/mcp`,
          authorization_servers: [baseUrl],
          scopes_supported: ["read"],
        }),
      );
      return;
    }
    if (url.pathname === "/.well-known/oauth-authorization-server") {
      res.writeHead(200, { "content-type": "application/json" });
      res.end(
        JSON.stringify({
          issuer: baseUrl,
          authorization_endpoint: `${baseUrl}/authorize`,
          token_endpoint: `${baseUrl}/token`,
          registration_endpoint: `${baseUrl}/register`,
          token_endpoint_auth_methods_supported: ["none"],
        }),
      );
      return;
    }
    if (req.method === "POST" && url.pathname === "/register") {
      res.writeHead(200, { "content-type": "application/json" });
      res.end(JSON.stringify({ client_id: "fake-client-id" }));
      return;
    }
    if (req.method === "POST" && url.pathname === "/token") {
      let body = "";
      req.on("data", (chunk) => {
        body += chunk.toString();
      });
      req.on("end", () => {
        state.tokenCalls += 1;
        const params = new URLSearchParams(body);
        const verifier = params.get("code_verifier") ?? "";
        const computed = NodeCrypto.createHash("sha256").update(verifier).digest("base64url");
        state.tokenSawMatchingVerifier =
          params.get("grant_type") === "authorization_code" &&
          params.get("code") === "fake-auth-code" &&
          computed === state.lastChallenge &&
          params.get("redirect_uri") === state.lastRedirectUri;
        if (!state.tokenSawMatchingVerifier) {
          res.writeHead(400, { "content-type": "application/json" });
          res.end(JSON.stringify({ error: "invalid_grant" }));
          return;
        }
        res.writeHead(200, { "content-type": "application/json" });
        res.end(
          JSON.stringify({
            access_token: "fake-access-token-value",
            refresh_token: "fake-refresh-token-value",
            expires_in: 3600,
          }),
        );
      });
      return;
    }
    if (req.method === "HEAD" && url.pathname === "/mcp") {
      res.writeHead(401);
      res.end();
      return;
    }
    res.writeHead(404);
    res.end();
  });
  await new Promise<void>((resolve) => server.listen(0, "127.0.0.1", resolve));
  const address = server.address();
  if (!address || typeof address === "string") throw new Error("no auth server port");
  state.port = address.port;
  baseUrl = `http://127.0.0.1:${state.port}`;
  state.close = () => new Promise<void>((resolve) => server.close(() => resolve()));
  return state;
}

function hasSecretFile(stateDir: string): boolean {
  const dir = NodePath.join(stateDir, "secrets");
  if (!NodeFS.existsSync(dir)) return false;
  return NodeFS.readdirSync(dir).some(
    (name) => name.startsWith("mcp-client-oauth-") && name.endsWith(".bin"),
  );
}

async function runSide(kind: Kind) {
  const auth = await startFakeAuthServer();
  const state =
    kind === "node" ? NodePath.join(run, "node", "userdata") : NodePath.join(run, "rust-state");
  await (await start(kind, 0)).stop();
  const settingsPath = NodePath.join(state, "settings.json");
  const settings = NodeFS.existsSync(settingsPath)
    ? (JSON.parse(NodeFS.readFileSync(settingsPath, "utf8")) as Record<string, unknown>)
    : {};
  settings.mcpGatewayEnabled = true;
  settings.mcpServers = {
    fake: {
      enabled: true,
      transport: { type: "http", url: `http://127.0.0.1:${auth.port}/mcp` },
    },
  };
  NodeFS.writeFileSync(settingsPath, JSON.stringify(settings, null, 2));

  const server = await start(kind, 0);
  const client = await connect(server);
  const steps: Array<[string, unknown]> = [];
  try {
    const initial = outcomeOf(await client.call("mcpGateway.servers", {}), (v) => v) as {
      success?: { servers?: Array<{ name: string; signIn: string }> };
    };
    const initServers = (initial.success?.servers ?? []).map((s) => ({
      name: s.name,
      signIn: s.signIn,
    }));
    steps.push(["servers before sign-in", { ok: "success" in initial, servers: initServers }]);

    const started = outcomeOf(
      await client.call("mcpGateway.signIn.start", { server: "fake" }),
      (v) => v,
    ) as { success?: { authorizationUrl?: string } };
    const authUrlText = started.success?.authorizationUrl ?? "";
    const authUrl = authUrlText ? new URL(authUrlText) : null;
    auth.lastChallenge = authUrl?.searchParams.get("code_challenge") ?? null;
    auth.lastState = authUrl?.searchParams.get("state") ?? null;
    auth.lastRedirectUri = authUrl?.searchParams.get("redirect_uri") ?? null;
    steps.push([
      "signIn.start",
      {
        ok: "success" in started,
        hasChallenge: (auth.lastChallenge?.length ?? 0) > 0,
        method: authUrl?.searchParams.get("code_challenge_method") ?? null,
        hasState: (auth.lastState?.length ?? 0) > 0,
        loopbackRedirect: auth.lastRedirectUri?.startsWith("http://127.0.0.1:") ?? false,
      },
    ]);

    const badState = outcomeOf(
      await client.call("mcpGateway.signIn.complete", {
        server: "fake",
        callbackUrl: `${auth.lastRedirectUri}?code=fake-auth-code&state=wrong-state`,
      }),
      (v) => v,
    ) as { success?: unknown; error?: { _tag?: string } };
    steps.push([
      "signIn.complete wrong state",
      {
        ok: "success" in badState,
        tag: badState.error?._tag ?? null,
        leakedCode: JSON.stringify(badState).includes("fake-auth-code"),
      },
    ]);

    const completed = outcomeOf(
      await client.call("mcpGateway.signIn.complete", {
        server: "fake",
        callbackUrl: `${auth.lastRedirectUri}?code=fake-auth-code&state=${encodeURIComponent(auth.lastState ?? "")}`,
      }),
      (v) => v,
    ) as { success?: { signedInAt?: string } };
    const compText = JSON.stringify(completed);
    steps.push([
      "signIn.complete valid",
      {
        ok: "success" in completed,
        hasSignedInAt: typeof completed.success?.signedInAt === "string",
        pkceVerified: auth.tokenSawMatchingVerifier,
        secretStored: hasSecretFile(state),
        leakedToken:
          compText.includes("fake-access-token-value") ||
          compText.includes("fake-refresh-token-value"),
      },
    ]);

    const after = outcomeOf(await client.call("mcpGateway.servers", {}), (v) => v) as {
      success?: { servers?: Array<{ name: string; signIn: string }> };
    };
    const afterServers = (after.success?.servers ?? []).map((s) => ({
      name: s.name,
      signIn: s.signIn,
    }));
    steps.push(["servers after sign-in", { ok: "success" in after, servers: afterServers }]);

    const signedOut = outcomeOf(
      await client.call("mcpGateway.signOut", { server: "fake" }),
      (v) => v,
    ) as { success?: unknown };
    steps.push(["signOut", { ok: "success" in signedOut, secretCleared: !hasSecretFile(state) }]);

    const afterOut = outcomeOf(await client.call("mcpGateway.servers", {}), (v) => v) as {
      success?: { servers?: Array<{ name: string; signIn: string }> };
    };
    const afterOutServers = (afterOut.success?.servers ?? []).map((s) => ({
      name: s.name,
      signIn: s.signIn,
    }));
    steps.push(["servers after sign-out", { ok: "success" in afterOut, servers: afterOutServers }]);

    const providerMissing = outcomeOf(
      await client.call("provider.mcpSignIn.start", {
        threadId: "no-such-thread",
        providerThreadId: "no-such-pt",
        server: "missing",
      }),
      (v) => v,
    ) as { success?: unknown; error?: { _tag?: string } };
    steps.push([
      "provider.mcpSignIn.start missing",
      {
        ok: "success" in providerMissing,
        tag: providerMissing.error?._tag ?? null,
      },
    ]);

    return steps;
  } finally {
    client.close();
    await server.stop();
    await auth.close();
  }
}

const node = await runSide("node");
const rust = await runSide("rust");
const failed = compareSteps("MCP OAuth", node, rust, args.includes("--show"));
NodeFS.rmSync(run, { recursive: true, force: true, maxRetries: 30, retryDelay: 500 });
if (failed) process.exitCode = 1;
