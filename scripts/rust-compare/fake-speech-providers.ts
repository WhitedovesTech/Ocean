// Stand-ins for every speech provider, on loopback. The key a request carries
// picks how the fake answers. Also serves model files as Hugging Face would.
//
// The Node server reaches it through `redirect-speech.mjs`, the Rust server
// (debug builds) through OCEAN_DEV_SPEECH_ENDPOINT.
//
// oxlint-disable effecttsgo/node-builtin-import -- Standalone CLI comparison harness.
import * as NodeCrypto from "node:crypto";
import * as NodeFS from "node:fs";
import * as NodeHttp from "node:http";
import * as NodeModule from "node:module";
import * as NodePath from "node:path";

export type Seen = Record<string, unknown>;

const digest = (bytes: Uint8Array) =>
  NodeCrypto.createHash("sha256").update(bytes).digest("hex").slice(0, 16);

/** `ws` is a dependency of the workspace, not of this folder. */
function loadWebSocketServer() {
  const store = NodePath.resolve("node_modules", ".pnpm");
  const folder = NodeFS.readdirSync(store).find((name) => /^ws@\d/.test(name));
  if (!folder) throw new Error("The ws package is not installed.");
  const require = NodeModule.createRequire(
    NodePath.join(store, folder, "node_modules", "ws", "package.json"),
  );
  return require("ws").WebSocketServer as new (options: { noServer: true }) => {
    handleUpgrade(request: unknown, socket: unknown, head: unknown, done: (ws: Ws) => void): void;
  };
}

interface Ws {
  on(event: "message", handler: (data: Buffer) => void): void;
  send(data: string | Buffer): void;
  close(code: number, reason: string): void;
}

async function describeBody(type: string, body: Buffer): Promise<unknown> {
  if (type.startsWith("multipart/form-data")) {
    const form = await new Response(new Uint8Array(body), {
      headers: { "content-type": type },
    }).formData();
    const parts: unknown[] = [];
    for (const [name, value] of form.entries()) {
      if (typeof value === "string") parts.push([name, value]);
      else {
        const bytes = new Uint8Array(await value.arrayBuffer());
        parts.push([name, value.name, value.type, bytes.length, digest(bytes)]);
      }
    }
    return parts;
  }
  if (body.length === 0) return null;
  const json = JSON.parse(body.toString("utf8")) as Record<string, any>;
  if (json.input_audio?.data) {
    const audio = Buffer.from(json.input_audio.data, "base64");
    json.input_audio.data = [audio.length, digest(audio)];
  }
  return json;
}

const PARAGRAPH = [
  "Please add a settings screen for the sample app, with a switch for dark mode",
  "and another one for email updates. Keep the layout the same as the account",
  "screen, reuse the existing components, and write the labels in plain words.",
  "When that is done, run the tests and tell me what changed, including anything",
  "you had to leave out because it needs a decision from me first.",
].join(" ");

export async function startFakeProviders(modelsDir: string) {
  const seen: Seen[] = [];
  /** How model files and the OpenRouter catalog answer, by name. */
  const modes = new Map<string, string>();
  const verifiers: string[] = [];
  const WebSocketServer = loadWebSocketServer();
  const sockets = new WebSocketServer({ noServer: true });

  const server = NodeHttp.createServer((request, response) => {
    const chunks: Buffer[] = [];
    request.on("data", (chunk) => chunks.push(chunk as Buffer));
    request.on("end", async () => {
      const url = new URL(request.url!, "http://fake");
      const host = url.pathname.split("/")[1]!;
      const path = url.pathname.slice(host.length + 1);
      const body = Buffer.concat(chunks);
      const reply = (status: number, value: unknown, headers: Record<string, string> = {}) => {
        response.writeHead(status, { "content-type": "application/json", ...headers });
        response.end(typeof value === "string" ? value : JSON.stringify(value));
      };

      if (host === "huggingface.co") {
        const name = path.split("/").at(-1)!;
        const mode = modes.get(name);
        seen.push({ host, path, range: request.headers.range ?? null });
        if (mode === "404") return reply(404, "missing");
        const file = NodePath.join(modelsDir, name);
        if (!NodeFS.existsSync(file)) return reply(404, "missing");
        const bytes = NodeFS.readFileSync(file);
        response.writeHead(200, { "content-length": String(bytes.length) });
        response.end(bytes);
        return;
      }
      // The cleanup tagger's download; never reached for real.
      if (host === "github.com") return reply(404, "missing");

      const auth = String(request.headers.authorization ?? request.headers["xi-api-key"] ?? "");
      const type = String(request.headers["content-type"] ?? "");
      const entry: Seen = {
        host,
        method: request.method,
        path: path + url.search,
        authorization: request.headers.authorization ?? null,
        xiApiKey: request.headers["xi-api-key"] ?? null,
        type: type.split(";")[0] || null,
        body: await describeBody(type, body),
      };

      if (path === "/api/v1/models") {
        seen.push(entry);
        if (modes.get("catalog") === "down") return reply(503, "down");
        return reply(200, {
          data: [
            { id: "openai/whisper-large-v3-turbo", name: "  Whisper Turbo  " },
            { id: "openrouter/auto", name: "Router" },
            { id: "not a model" },
            { id: "vendor/model-two" },
            { id: "vendor/blank-name", name: "   " },
          ],
        });
      }
      if (path === "/api/v1/auth/keys") {
        const sent = JSON.parse(body.toString("utf8")) as Record<string, string>;
        verifiers.push(sent.code_verifier!);
        entry.body = { ...sent, code_verifier: sent.code_verifier!.length };
        seen.push(entry);
        if (sent.code === "bad-code") return reply(403, { error: "no" });
        if (sent.code === "broken-code") return reply(500, { error: "down" });
        return reply(200, { key: "sk-from-sign-in" });
      }

      seen.push(entry);
      const transcript =
        "um so we ship oh shun with kubernetis, sorry, tomorrow.  Äh  and the cluster";
      if (auth.includes("s401")) return reply(401, { error: "denied" });
      if (auth.includes("s402")) return reply(402, { error: "pay" });
      if (auth.includes("s403")) return reply(403, { error: "forbidden" });
      if (auth.includes("s404")) return reply(404, { error: "none" });
      if (auth.includes("s429")) return reply(429, { error: "slow" });
      if (auth.includes("s500")) return reply(500, { error: "down" });
      if (auth.includes("junk")) return reply(200, "not json");
      if (auth.includes("notext")) return reply(200, { words: [] });
      if (auth.includes("moved")) return reply(302, {}, { location: "/elsewhere" });
      return reply(200, { text: transcript });
    });
  });

  // Gemini's Live API: JSON in binary frames, as Google sends it.
  server.on("upgrade", (request, socket, head) => {
    const url = new URL(request.url!, "http://fake");
    const key = url.searchParams.get("key") ?? "";
    seen.push({ host: url.pathname.split("/")[1], path: url.pathname, key });
    if (key.includes("s403")) {
      socket.end("HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\n\r\n");
      return;
    }
    sockets.handleUpgrade(request, socket, head, (ws) => {
      const send = (message: unknown) => ws.send(Buffer.from(JSON.stringify(message)));
      const server = (content: unknown) => send({ serverContent: content });
      let chunks = 0;
      ws.on("message", (data) => {
        const message = JSON.parse(data.toString("utf8")) as Record<string, any>;
        if (message.setup) {
          seen.push({ setup: message.setup });
          if (key.includes("badkey"))
            return ws.close(1007, "API key not valid. Please pass a valid API key.");
          return send({ setupComplete: {} });
        }
        const audio = message.realtimeInput?.audio;
        if (audio) {
          chunks += 1;
          seen.push({
            audio: Buffer.from(audio.data, "base64").length,
            mimeType: audio.mimeType,
          });
          if (chunks === 1) server({ interimInputTranscription: { text: "um we ship" } });
          // Enough to fill several lines, for looking at the live words in the app.
          if (chunks === 2 && key.includes("long"))
            server({ inputTranscription: { text: PARAGRAPH } });
          if (chunks === 3) {
            server({ inputTranscription: { text: "Um, we ship oh shun." } });
            server({ interimInputTranscription: { text: "and then" } });
          }
          if (chunks === 4 && key.includes("quota"))
            ws.close(1011, "Resource has been exhausted (e.g. check quota).");
          if (chunks === 4 && key.includes("expire")) {
            send({ goAway: { timeLeft: "0s" } });
            ws.close(1000, "");
          }
          return;
        }
        if (message.realtimeInput?.audioStreamEnd) {
          seen.push({ audioStreamEnd: true });
          if (key.includes("silent")) return;
          server({ inputTranscription: { text: "And then we test." } });
          server({ turnComplete: true });
        }
      });
    });
  });

  await new Promise<void>((resolve) => server.listen(0, "127.0.0.1", resolve));
  const { port } = server.address() as { port: number };
  return {
    url: `http://127.0.0.1:${port}`,
    seen,
    modes,
    verifiers,
    close: () => {
      server.closeAllConnections();
      server.close();
    },
  };
}
