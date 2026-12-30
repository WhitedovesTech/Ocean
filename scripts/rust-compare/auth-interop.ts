#!/usr/bin/env node
// Proves real Node <-> Rust SQLite auth table & HMAC token interoperability.
// Usage: node scripts/rust-compare/auth-interop.ts --rust-bin <exe> [--out-dir <dir>]
// oxlint-disable effecttsgo/node-builtin-import, effecttsgo/global-console, effecttsgo/global-date, effecttsgo/global-timers -- Standalone CLI check driving a spawned Rust binary over HTTP.
import * as NodeChildProcess from "node:child_process";
import * as NodeCrypto from "node:crypto";
import * as NodeFS from "node:fs";
import * as NodeHttp from "node:http";
import * as NodeOS from "node:os";
import * as NodePath from "node:path";
import * as NodeSqlite from "node:sqlite";
import { runInTestHome } from "./fake-agents.ts";

runInTestHome();

import { guardEnvironment } from "./fake-agents.ts";

function signToken(key: Buffer, payload: Record<string, unknown>): string {
  const encoded = Buffer.from(JSON.stringify(payload), "utf8").toString("base64url");
  const sig = NodeCrypto.createHmac("sha256", key).update(encoded, "utf8").digest("base64url");
  return `${encoded}.${sig}`;
}

function verifyToken(key: Buffer, token: string): Record<string, unknown> {
  const parts = token.split(".");
  if (parts.length !== 2 || !parts[0] || !parts[1]) {
    throw new Error("Malformed token");
  }
  const expected = NodeCrypto.createHmac("sha256", key)
    .update(parts[0], "utf8")
    .digest("base64url");
  const a = Buffer.from(expected, "utf8");
  const b = Buffer.from(parts[1], "utf8");
  if (a.length !== b.length || !NodeCrypto.timingSafeEqual(a, b)) {
    throw new Error("Invalid HMAC signature");
  }
  return JSON.parse(Buffer.from(parts[0], "base64url").toString("utf8")) as Record<string, unknown>;
}

function httpJson(
  method: string,
  url: string,
  opts: { body?: unknown; headers?: Record<string, string> } = {},
): Promise<{ status: number; headers: NodeHttp.IncomingHttpHeaders; body: string }> {
  const payload = opts.body === undefined ? undefined : JSON.stringify(opts.body);
  return new Promise((resolve, reject) => {
    const headers: Record<string, string> = { ...opts.headers };
    if (payload !== undefined) {
      headers["Content-Type"] = "application/json";
      headers["Content-Length"] = String(Buffer.byteLength(payload));
    }
    const req = NodeHttp.request(url, { method, headers }, (res) => {
      let text = "";
      res.on("data", (c) => (text += c));
      res.on("end", () =>
        resolve({ status: res.statusCode ?? 0, headers: res.headers, body: text }),
      );
    });
    req.on("error", reject);
    if (payload !== undefined) req.write(payload);
    req.end();
  });
}

async function waitForReady(url: string): Promise<void> {
  const deadline = Date.now() + 10000;
  while (Date.now() < deadline) {
    try {
      const res = await httpJson("GET", url);
      if (res.status === 200) return;
    } catch {}
    await new Promise((r) => setTimeout(r, 40));
  }
  throw new Error(`Server did not respond at ${url}`);
}

const args = process.argv.slice(2);
const flag = (name: string) => {
  const idx = args.indexOf(name);
  return idx === -1 ? undefined : args[idx + 1];
};
const rustBin = flag("--rust-bin");
if (!rustBin || !NodeFS.existsSync(rustBin)) {
  throw new Error("Pass --rust-bin <path-to-ocean-server-exe>");
}

const dir =
  flag("--out-dir") ??
  NodePath.join(
    process.env.OCEAN_TEST_PARENT ?? NodeOS.tmpdir(),
    `ocean-auth-interop-${Date.now()}`,
  );
const webDir = NodePath.join(dir, "web");
const secretsDir = NodePath.join(dir, "secrets");
const dbPath = NodePath.join(dir, "statev2.sqlite");
NodeFS.mkdirSync(webDir, { recursive: true });
NodeFS.mkdirSync(secretsDir, { recursive: true });
NodeFS.writeFileSync(NodePath.join(webDir, "index.html"), "<!doctype html>");

// Create Node-format signing key and SQLite auth tables matching migrations 031/032/041/090/091.
const signingKey = NodeCrypto.randomBytes(32);
NodeFS.writeFileSync(NodePath.join(secretsDir, "server-signing-key.bin"), signingKey);

const now = Date.now();
const nowIso = new Date(now).toISOString();
const expMs = now + 3600_000;
const expIso = new Date(expMs).toISOString();
const nodeSessionId = NodeCrypto.randomUUID();
const nodeScopes = [
  "orchestration:read",
  "orchestration:operate",
  "settings:write",
  "access:read",
  "access:write",
];
const nodeCookieToken = signToken(signingKey, {
  v: 1,
  kind: "session",
  sid: nodeSessionId,
  sub: "browser",
  scopes: nodeScopes,
  method: "browser-session-cookie",
  iat: now,
  exp: expMs,
});
const nodePairingCred = "NODEPAIR9999";

const db = new NodeSqlite.DatabaseSync(dbPath);
db.exec(`
  PRAGMA journal_mode = WAL;
  CREATE TABLE effect_sql_migrations (migration_id INTEGER PRIMARY KEY);
  INSERT INTO effect_sql_migrations VALUES (178);
  CREATE TABLE orchestration_v2_projection_threads (
    thread_id TEXT PRIMARY KEY, project_id TEXT NOT NULL, title TEXT NOT NULL,
    default_provider TEXT NOT NULL, runtime_mode TEXT NOT NULL, interaction_mode TEXT NOT NULL,
    active_provider_thread_id TEXT, created_at TEXT NOT NULL, updated_at TEXT NOT NULL,
    archived_at TEXT, deleted_at TEXT, payload_json TEXT NOT NULL,
    provider_instance_id TEXT, fork_run_ids_json TEXT
  );
  CREATE TABLE orchestration_v2_projection_provider_sessions (
    provider_session_id TEXT PRIMARY KEY, thread_id TEXT, driver TEXT,
    provider_instance_id TEXT, payload_json TEXT NOT NULL
  );
  CREATE TABLE auth_pairing_links (
    id TEXT PRIMARY KEY, credential TEXT NOT NULL UNIQUE, method TEXT NOT NULL,
    scopes TEXT NOT NULL, subject TEXT NOT NULL, label TEXT, proof_key_thumbprint TEXT,
    requires_connect_approval INTEGER NOT NULL DEFAULT 0, requested_client_json TEXT,
    connect_denied INTEGER NOT NULL DEFAULT 0, created_at TEXT NOT NULL, expires_at TEXT NOT NULL,
    consumed_at TEXT, revoked_at TEXT
  );
  CREATE TABLE auth_sessions (
    session_id TEXT PRIMARY KEY, subject TEXT NOT NULL, scopes TEXT NOT NULL, method TEXT NOT NULL,
    client_label TEXT, client_ip_address TEXT, client_user_agent TEXT,
    client_device_type TEXT NOT NULL DEFAULT 'unknown', client_os TEXT, client_browser TEXT,
    client_surface TEXT, client_app_version TEXT, proof_key_thumbprint TEXT,
    issued_at TEXT NOT NULL, expires_at TEXT NOT NULL, last_connected_at TEXT, revoked_at TEXT
  );
  CREATE TABLE auth_connect_devices (
    proof_key_thumbprint TEXT PRIMARY KEY, client_json TEXT, approved_at TEXT NOT NULL
  );
`);
db.prepare(
  `INSERT INTO auth_sessions (session_id, subject, scopes, method, client_device_type, issued_at, expires_at)
   VALUES (?, 'browser', ?, 'browser-session-cookie', 'desktop', ?, ?)`,
).run(nodeSessionId, JSON.stringify(nodeScopes), nowIso, expIso);
db.prepare(
  `INSERT INTO auth_pairing_links (id, credential, method, scopes, subject, label, created_at, expires_at)
   VALUES ('node-pl-1', ?, 'one-time-token', ?, 'one-time-token', 'From Node', ?, ?)`,
).run(nodePairingCred, JSON.stringify(nodeScopes), nowIso, expIso);

const port = 4862;
const wireNames = NodeFS.readFileSync(
  NodePath.resolve(import.meta.dirname, "../../rust/ocean-server/src/wire_names.rs"),
  "utf8",
);
const cookiePrefix = wireNames.match(
  /pub const SESSION_COOKIE_PREFIX:\s*&str\s*=\s*"([^"]+)"/,
)?.[1];
const discoveryPath = wireNames.match(/pub const DISCOVERY_PATH:\s*&str\s*=\s*"([^"]+)"/)?.[1];
if (!cookiePrefix || !discoveryPath) throw new Error("Missing wire constants");

const server = NodeChildProcess.spawn(
  rustBin,
  [
    "--web-dir",
    webDir,
    "--db",
    dbPath,
    "--state-dir",
    dir,
    "--environment-id",
    "env-interop",
    "--host",
    "127.0.0.1",
    "--port",
    String(port),
  ],
  { stdio: ["ignore", "pipe", "pipe"], env: guardEnvironment(dir, { ...process.env }) },
);
let serverStderr = "";
server.stderr.on("data", (c) => (serverStderr += c.toString("utf8")));
const pid = server.pid;

try {
  await waitForReady(`http://127.0.0.1:${port}${discoveryPath}`).catch((err) => {
    throw new Error(`${err.message}\nRust stderr:\n${serverStderr}`);
  });

  // 1. Node-minted cookie works in Rust!
  const instanceHash = NodeCrypto.createHash("sha256").update(dir).digest("hex").slice(0, 12);
  const cookieName = `${cookiePrefix}_${port}_${instanceHash}`;
  const nodeCheck = await httpJson("GET", `http://127.0.0.1:${port}/api/auth/session`, {
    headers: { Cookie: `${cookieName}=${nodeCookieToken}` },
  });
  const nodeState = JSON.parse(nodeCheck.body) as Record<string, unknown>;
  if (nodeState.authenticated !== true) {
    throw new Error(`Rust rejected Node-minted cookie: ${nodeCheck.body}`);
  }
  console.log("PASS Node-minted cookie accepted by Rust");

  // 2. Node-minted pairing link exchanges in Rust and mints a Rust cookie!
  const rustLogin = await httpJson("POST", `http://127.0.0.1:${port}/api/auth/browser-session`, {
    body: { credential: nodePairingCred },
  });
  if (rustLogin.status !== 200) {
    throw new Error(
      `Rust rejected Node-minted pairing link: ${rustLogin.status} ${rustLogin.body}`,
    );
  }
  const setCookie = rustLogin.headers["set-cookie"]?.[0];
  if (!setCookie) throw new Error("Missing Set-Cookie from Rust");
  const rustCookiePair = setCookie.split(";")[0]!;
  const rustToken = rustCookiePair.slice(rustCookiePair.indexOf("=") + 1);
  console.log("PASS Node-minted pairing link exchanged by Rust");

  // 3. Rust-minted cookie verifies with Node's HMAC verifier and exists in SQLite!
  const rustClaims = verifyToken(signingKey, rustToken);
  const rustSessionId = String(rustClaims.sid);
  const dbSession = db
    .prepare(
      "SELECT session_id, method, revoked_at, scopes FROM auth_sessions WHERE session_id = ?",
    )
    .get(rustSessionId) as
    | { session_id: string; method: string; revoked_at: string | null; scopes: string }
    | undefined;
  if (
    !dbSession ||
    dbSession.revoked_at !== null ||
    dbSession.method !== "browser-session-cookie"
  ) {
    throw new Error(`Rust session row invalid for Node: ${JSON.stringify(dbSession)}`);
  }
  console.log("PASS Rust-minted cookie verified by Node HMAC + SQLite row");

  // 4. Rust-minted pairing link exists cleanly in SQLite with Node schema columns!
  const minted = await httpJson("POST", `http://127.0.0.1:${port}/api/auth/pairing-token`, {
    headers: { Cookie: rustCookiePair },
    body: { scopes: ["orchestration:read"], label: "From Rust" },
  });
  if (minted.status !== 200) {
    throw new Error(`Rust pairing mint failed: ${minted.status} ${minted.body}`);
  }
  const mintedJson = JSON.parse(minted.body) as { id: string; credential: string };
  const dbLink = db
    .prepare(
      "SELECT id, credential, scopes, consumed_at, revoked_at FROM auth_pairing_links WHERE id = ?",
    )
    .get(mintedJson.id) as
    | {
        id: string;
        credential: string;
        scopes: string;
        consumed_at: string | null;
        revoked_at: string | null;
      }
    | undefined;
  if (!dbLink || dbLink.credential !== mintedJson.credential || dbLink.consumed_at !== null) {
    throw new Error(`Rust pairing link row invalid for Node: ${JSON.stringify(dbLink)}`);
  }
  console.log("PASS Rust-minted pairing link readable by Node SQLite schema");

  // 5. Node revoking Rust session in SQLite immediately fails in Rust!
  db.prepare("UPDATE auth_sessions SET revoked_at = ? WHERE session_id = ?").run(
    new Date().toISOString(),
    rustSessionId,
  );
  const afterNodeRevoke = await httpJson("GET", `http://127.0.0.1:${port}/api/auth/session`, {
    headers: { Cookie: rustCookiePair },
  });
  if (JSON.parse(afterNodeRevoke.body).authenticated !== false) {
    throw new Error(`Rust still accepted session revoked by Node: ${afterNodeRevoke.body}`);
  }
  console.log("PASS Node revocation immediately invalidates Rust session");

  // 6. Rust revoking a session marks revoked_at in SQLite for Node!
  const adminRes = await httpJson("POST", `http://127.0.0.1:${port}/api/auth/clients/revoke`, {
    headers: { Cookie: `${cookieName}=${nodeCookieToken}` },
    body: { sessionId: rustSessionId },
  });
  // Already revoked -> revoked: false; create one more via pairing link to test live Rust->Node revoke.
  if (adminRes.status !== 200) throw new Error(`revoke failed: ${adminRes.body}`);
  const login2 = await httpJson("POST", `http://127.0.0.1:${port}/api/auth/browser-session`, {
    body: { credential: mintedJson.credential },
  });
  const tok2 = (login2.headers["set-cookie"]?.[0] ?? "").split(";")[0]!.split("=")[1]!;
  const sid2 = String(verifyToken(signingKey, tok2).sid);
  const rev2 = await httpJson("POST", `http://127.0.0.1:${port}/api/auth/clients/revoke`, {
    headers: { Cookie: `${cookieName}=${nodeCookieToken}` },
    body: { sessionId: sid2 },
  });
  if (JSON.parse(rev2.body).revoked !== true) {
    throw new Error(`Rust revoke returned unexpected body: ${rev2.body}`);
  }
  const dbRevoked = db
    .prepare("SELECT revoked_at FROM auth_sessions WHERE session_id = ?")
    .get(sid2) as { revoked_at: string | null };
  if (!dbRevoked.revoked_at)
    throw new Error("Rust revocation did not persist revoked_at in SQLite");
  console.log("PASS Rust revocation persisted in SQLite for Node");
  console.log("ALL 6 Node <-> Rust auth interop checks PASSED.");
} finally {
  try {
    process.kill(pid!, "SIGTERM");
  } catch {}
  db.close();
  await new Promise((r) => setTimeout(r, 200));
  NodeFS.rmSync(dir, { recursive: true, force: true });
}
