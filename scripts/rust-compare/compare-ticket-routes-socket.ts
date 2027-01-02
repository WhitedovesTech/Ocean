#!/usr/bin/env node
// Signs in to every route the desktop window opens with a ticket, without the
// cookie, and compares what each server lets through, the first and second time.
// Known differences, both accepted: the Rust server takes an rpc ticket once where
// Node takes it again, and with no browser installed it answers a preview download
// or upload with 503 where Node answers 404 or 400.
//
//   node scripts/rust-compare/compare-ticket-routes-socket.ts
//     --rust-bin <ocean-server.exe> --work-dir <folder>
// oxlint-disable effecttsgo/global-fetch -- Standalone CLI comparison harness.
import { type Kind, openWorkspace } from "./socket-servers.ts";
import { compareSteps } from "./steps.ts";

const { start, sleep } = openWorkspace("ticket-routes");

async function see(kind: Kind) {
  const server = await start(kind, 0);
  const steps: Array<[string, unknown]> = [];
  const base = `127.0.0.1:${server.port}`;
  try {
    const ticket = async (use: "media" | "rpc") => {
      const path =
        use === "rpc" ? "/api/auth/websocket-ticket" : "/api/auth/websocket-ticket/media";
      const response = await fetch(`http://${base}${path}`, {
        method: "POST",
        headers: { cookie: server.cookie },
      });
      return encodeURIComponent(((await response.json()) as { ticket: string }).ticket);
    };
    // Only the sign-in is compared: what a route answers once let in depends on
    // what is installed. A refusal's body names a trace of its own.
    const http = async (name: string, path: string, method = "GET") => {
      const response = await fetch(`http://${base}${path}`, { method });
      const body = await response.text();
      const refused = response.status === 401 || response.status === 403;
      const code = /"code":"([a-z_]+)"/.exec(body)?.[1] ?? null;
      steps.push([name, refused ? [response.status, code] : "let in"]);
    };
    const socket = async (name: string, path: string) => {
      const opened = await new Promise<string>((resolve) => {
        const ws = new WebSocket(`ws://${base}${path}`);
        const done = (result: string) => {
          resolve(result);
          ws.close();
        };
        ws.addEventListener("open", () => done("let in"));
        ws.addEventListener("error", () => done("refused"));
        void sleep(10_000).then(() => done("no answer"));
      });
      steps.push([name, opened]);
    };
    const media = await ticket("media");
    const rpc = await ticket("rpc");
    for (const attempt of ["first", "again"]) {
      await http(`a download, ${attempt}`, `/api/preview-stream/download?wsTicket=${media}`);
      await http(`an upload, ${attempt}`, `/api/preview-stream/upload?wsTicket=${media}`, "POST");
      await socket(`a browser view, ${attempt}`, `/api/preview-stream/ws?wsTicket=${media}`);
      await socket(`a preview tunnel, ${attempt}`, `/api/preview/tunnel?port=1&wsTicket=${media}`);
      await socket(`dictation, ${attempt}`, `/ws/voice?wsTicket=${media}`);
    }
    await http("a download by an rpc ticket", `/api/preview-stream/download?wsTicket=${rpc}`);
    await socket("dictation by an rpc ticket", `/ws/voice?wsTicket=${rpc}`);
    await http("a download by a made-up ticket", "/api/preview-stream/download?wsTicket=made.up");
    await http("a download with no sign-in", "/api/preview-stream/download");
    await socket("the chat socket by a media ticket", `/ws?wsTicket=${media}`);
    await socket("the chat socket by its ticket", `/ws?wsTicket=${rpc}`);
  } finally {
    await server.stop();
  }
  return steps;
}

const node = await see("node");
const rust = await see("rust");
process.exitCode = compareSteps("Ticket route", node, rust, false) === 0 ? 0 : 1;
