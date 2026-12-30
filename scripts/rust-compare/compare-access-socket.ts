#!/usr/bin/env node
// Signs clients in, out and away on the Node server and the Rust server, and
// compares the access list's live events. It also checks that the events add up
// to the snapshot a new viewer is sent.
//
//   node scripts/rust-compare/compare-access-socket.ts \
//     --rust-bin <ocean-server.exe> --work-dir <new folder>
//
// oxlint-disable effecttsgo/node-builtin-import, effecttsgo/global-console, effecttsgo/global-fetch -- Standalone CLI comparison harness.
import * as NodeFS from "node:fs";

import { type Json, type Kind, openWorkspace } from "./socket-servers.ts";

const { connect, start, run, sleep, args } = openWorkspace("access");

const PHONE =
  "Mozilla/5.0 (iPhone; CPU iPhone OS 17_0 like Mac OS X) AppleWebKit/605.1.15 Mobile/15E148 Safari/604.1";
const DESKTOP =
  "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/130.0 Safari/537.36 Edg/130.0";

type Server = Awaited<ReturnType<typeof start>>;

async function post(server: Server, path: string, init: RequestInit) {
  const response = await fetch(`http://127.0.0.1:${server.port}${path}`, {
    method: "POST",
    ...init,
  });
  if (!response.ok) throw new Error(`${path}: ${response.status} ${await response.text()}`);
  return response;
}

const json = (server: Server, path: string, body: Json) =>
  post(server, path, {
    headers: { "content-type": "application/json", cookie: server.cookie },
    body: JSON.stringify(body),
  });

interface Event {
  readonly type: string;
  readonly payload: Json;
}

async function ask(kind: Kind, port: number) {
  const server = await start(kind, port);
  try {
    const socket = await connect(server);
    const id = socket.send("subscribeAuthAccess", {});
    const events = () => socket.events(id) as unknown as Event[];
    let seen = 0;
    const steps: Array<[string, Event[]]> = [];
    /** The events one action causes, once no more arrive. */
    const step = async (name: string, action: () => Promise<unknown>) => {
      const result = await action();
      let count = -1;
      while (count !== events().length) {
        count = events().length;
        await sleep(400);
      }
      steps.push([name, events().slice(seen)]);
      seen = events().length;
      return result;
    };
    await step("snapshot", async () => {});

    const credential = async (name: string, body: Json) => {
      const response = (await step(name, async () =>
        (await json(server, "/api/auth/pairing-token", body)).json(),
      )) as { id: string; credential: string };
      return response;
    };
    const phone = await credential("pairing link", {
      label: "A phone",
      scopes: ["orchestration:read", "filesystem:read"],
    });
    await step("bearer sign-in", () =>
      post(server, "/oauth/token", {
        headers: { "content-type": "application/x-www-form-urlencoded", "user-agent": PHONE },
        body: new URLSearchParams({
          grant_type: "urn:ietf:params:oauth:grant-type:token-exchange",
          subject_token: phone.credential,
          subject_token_type: "urn:ocean:params:oauth:token-type:environment-bootstrap",
          requested_token_type: "urn:ietf:params:oauth:token-type:access_token",
          client_label: "Pocket",
          client_os: "iOS",
        }).toString(),
      }),
    );
    // A link without a label keeps the name the client gives.
    const bare = await credential("unnamed link", { scopes: ["orchestration:read"] });
    await step("named by the client", () =>
      post(server, "/oauth/token", {
        headers: { "content-type": "application/x-www-form-urlencoded", "user-agent": DESKTOP },
        body: new URLSearchParams({
          grant_type: "urn:ietf:params:oauth:grant-type:token-exchange",
          subject_token: bare.credential,
          subject_token_type: "urn:ocean:params:oauth:token-type:environment-bootstrap",
          requested_token_type: "urn:ietf:params:oauth:token-type:access_token",
          client_label: "Desk",
          client_device_type: "desktop",
        }).toString(),
      }),
    );
    const browser = await credential("browser link", { scopes: ["access:read", "access:write"] });
    let cookie = "";
    await step("browser sign-in", async () => {
      const response = await post(server, "/api/auth/browser-session", {
        headers: { "content-type": "application/json", "user-agent": DESKTOP },
        body: JSON.stringify({ credential: browser.credential }),
      });
      cookie = response.headers.getSetCookie()[0]!.split(";")[0]!;
    });
    const unused = await credential("unused link", {});
    await step("link revoked", () =>
      json(server, "/api/auth/pairing-links/revoke", { id: unused.id }),
    );
    let other: Awaited<ReturnType<typeof connect>> | undefined;
    await step("client connects", async () => {
      other = await connect(server, cookie);
    });
    await step("client disconnects", async () => other!.close());

    const snapshot = async () => {
      const viewer = await connect(server);
      const request = viewer.send("subscribeAuthAccess", {});
      await viewer.until(request, (queue) => queue.length > 0, "snapshot");
      const first = viewer.events(request)[0] as unknown as Event;
      viewer.close();
      // The viewer's own connection is told to everyone else.
      await sleep(600);
      seen = events().length;
      return first.payload as {
        pairingLinks: Json[];
        clientSessions: Json[];
        connectDevices: Json[];
      };
    };
    const before = await snapshot();
    const phoneSession = before.clientSessions.find(
      (session) => (session.client as Json).deviceType === "mobile",
    )!;
    await step("client revoked", () =>
      json(server, "/api/auth/clients/revoke", { sessionId: phoneSession.sessionId }),
    );
    await step("others revoked", () => json(server, "/api/auth/clients/revoke-others", {}));

    // Every event applied in turn must give what a new viewer is told.
    const clients = new Map<string, Json>();
    const links = new Map<string, Json>();
    for (const event of events()) {
      if (event.type === "snapshot") {
        clients.clear();
        links.clear();
        const payload = event.payload as { clientSessions: Json[]; pairingLinks: Json[] };
        for (const session of payload.clientSessions) {
          clients.set(session.sessionId as string, session);
        }
        for (const link of payload.pairingLinks) links.set(link.id as string, link);
      } else if (event.type === "clientUpserted") {
        clients.set(event.payload.sessionId as string, event.payload);
      } else if (event.type === "clientRemoved") {
        clients.delete(event.payload.sessionId as string);
      } else if (event.type === "pairingLinkUpserted") {
        links.set(event.payload.id as string, event.payload);
      } else if (event.type === "pairingLinkRemoved") {
        links.delete(event.payload.id as string);
      }
    }
    const last = await snapshot();
    const byId = (rows: Iterable<Json>, key: string) =>
      [...rows]
        .map((row) => ({ ...row, current: undefined }))
        .toSorted((a, b) => String((a as Json)[key]).localeCompare(String((b as Json)[key])));
    const added = {
      clients:
        canonical(byId(clients.values(), "sessionId")) ===
        canonical(byId(last.clientSessions, "sessionId")),
      links: canonical(byId(links.values(), "id")) === canonical(byId(last.pairingLinks, "id")),
    };
    steps.push(["events add up to the snapshot", [{ type: "check", payload: added }]]);
    socket.close();
    return steps;
  } finally {
    await server.stop();
  }
}

/** Object key order says nothing in JSON; everything else must be the same. */
function canonical(value: unknown): string {
  return JSON.stringify(value, (_key, part: unknown) =>
    part && typeof part === "object" && !Array.isArray(part)
      ? Object.fromEntries(Object.entries(part).toSorted(([a], [b]) => (a < b ? -1 : 1)))
      : part,
  );
}

/** Ids and times differ by nature; each new one is named in order of appearance. */
function named(steps: Array<[string, Event[]]>) {
  const ids = new Map<string, string>();
  return steps.map(([name, events]): [string, unknown] => [
    name,
    JSON.parse(
      JSON.stringify(
        events.map((event) => ({ type: event.type, payload: event.payload })),
        (key, value: unknown) => {
          if (typeof value !== "string") return value;
          if (["id", "sessionId"].includes(key)) {
            if (!ids.has(value)) ids.set(value, `id${ids.size}`);
            return ids.get(value);
          }
          return /^\d{4}-\d\d-\d\dT/.test(value) ? "<time>" : value;
        },
      ),
    ),
  ]);
}

const expected = named(await ask("node", 4977));
const actual = named(await ask("rust", 4978));
let failed = 0;
for (let index = 0; index < expected.length; index++) {
  const [name, value] = expected[index]!;
  const other = actual[index]?.[1] ?? null;
  // Each server's first list holds its own sign-in, made at its own start.
  if (canonical(value) === canonical(other)) {
    console.log(args.includes("--show") ? `PASS ${name} ${canonical(other)}` : `PASS ${name}`);
  } else {
    failed++;
    console.log(`FAIL ${name}\n  node=${canonical(value)}\n  rust=${canonical(other)}`);
  }
}
console.log(`\nAccess socket comparison: ${expected.length - failed} passed, ${failed} failed.`);
NodeFS.rmSync(run, { recursive: true, force: true, maxRetries: 10, retryDelay: 300 });
if (failed > 0) process.exit(1);
