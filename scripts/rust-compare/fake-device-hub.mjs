// The device hub as far as the server asks it, for comparisons. It takes the
// same start arguments as the real one, listens on loopback only, and writes its
// process id where the comparison can check that it is gone.
import * as NodeCrypto from "node:crypto";
import * as NodeFS from "node:fs";
import * as NodeHttp from "node:http";
import * as NodePath from "node:path";

const folder = process.env.FAKE_DEVICES_DIR;
const args = process.argv.slice(2);
const port = Number(args[args.indexOf("--port") + 1]);
const token = "fake-hub-token";

const read = () => {
  try {
    return JSON.parse(NodeFS.readFileSync(NodePath.join(folder, "devices.json"), "utf8"));
  } catch {
    return {};
  }
};
const write = (value) =>
  NodeFS.writeFileSync(NodePath.join(folder, "devices.json"), JSON.stringify(value));
const png = Buffer.from(
  "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhWpkJQAAAABJRU5ErkJggg==",
  "base64",
);

const listing = () => {
  const { booted } = read();
  return {
    simulators: [],
    emulators: [
      {
        id: booted ? "emulator-5554" : "Pixel_Fake",
        name: "Pixel_Fake",
        version: "Android 15.0",
        platform: "android",
        booted: Boolean(booted),
        physical: false,
      },
      {
        id: "PHONE123",
        name: "Sample Phone",
        version: "Android 14.0",
        platform: "android",
        booted: true,
        physical: true,
      },
      {
        id: "Broken_Fake",
        name: "Broken_Fake",
        version: "Android 15.0",
        platform: "android",
        booted: false,
        physical: false,
      },
    ],
  };
};

const answer = (response, status, body, type = "application/json") => {
  response.writeHead(status, {
    "content-type": type,
    "set-cookie": "hub=1",
    "x-hub": "fake",
  });
  response.end(type === "application/json" ? JSON.stringify(body) : body);
};

const server = NodeHttp.createServer((request, response) => {
  const url = new URL(request.url, "http://hub");
  const chunks = [];
  request.on("data", (chunk) => chunks.push(chunk));
  request.on("end", () => {
    const body = Buffer.concat(chunks).toString();
    if (url.pathname === "/readyz" || url.pathname === "/health") return answer(response, 200, {});
    NodeFS.appendFileSync(
      NodePath.join(folder, "requests.log"),
      `${request.method} ${url.pathname}${url.search} ${body}\n`,
    );
    // The device hub doubles as agent-device's daemon: it ends sessions.
    if (url.pathname === "/rpc") {
      const { id } = JSON.parse(body);
      return answer(response, 200, { jsonrpc: "2.0", id, result: { ok: true } });
    }
    if (url.pathname === "/api/devices") return answer(response, 200, listing());
    if (url.pathname === "/api/devices/boot") {
      const { id } = JSON.parse(body);
      if (id === "Broken_Fake") {
        return answer(response, 200, { ok: false, error: "Error: no space left on device" });
      }
      write({ ...read(), booted: true });
      return answer(response, 200, { ok: true, serial: "emulator-5554" });
    }
    if (url.pathname === "/api/devices/shutdown") {
      write({ ...read(), booted: false });
      return answer(response, 200, { ok: true });
    }
    if (url.pathname.endsWith("/health")) {
      return answer(response, 200, { ok: true, status: "streaming" });
    }
    if (url.pathname.endsWith("/api/screenshot")) return answer(response, 200, png, "image/png");
    if (url.pathname.endsWith("/stream.mjpeg")) {
      const part = `--frame\r\nContent-Type: image/jpeg\r\nContent-Length: 4\r\n\r\nJPEG\r\n`;
      response.writeHead(200, { "content-type": "multipart/x-mixed-replace; boundary=frame" });
      response.write(part);
      setTimeout(() => response.end(), 350);
      return;
    }
    if (url.pathname.startsWith("/vendor/")) {
      return answer(response, 200, {
        path: url.pathname,
        query: url.search,
        method: request.method,
        body,
        authorised: request.headers.authorization === `Bearer ${token}`,
        cookie: request.headers.cookie ?? null,
      });
    }
    answer(response, 200, { ok: true });
  });
});

// One text echo per socket: enough to see a message cross the proxy both ways.
server.on("upgrade", (request, socket) => {
  const accept = NodeCrypto.createHash("sha1")
    .update(`${request.headers["sec-websocket-key"]}258EAFA5-E914-47DA-95CA-C5AB0DC85B11`)
    .digest("base64");
  socket.write(
    `HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: ${accept}\r\n\r\n`,
  );
  const hello = Buffer.from(`hub:${new URL(request.url, "http://hub").pathname}`);
  socket.write(Buffer.concat([Buffer.from([0x81, hello.length]), hello]));
  socket.on("data", (data) => {
    if ((data[0] & 0x0f) === 8) return socket.end(Buffer.from([0x88, 0]));
    const length = data[1] & 0x7f;
    const mask = data.subarray(2, 6);
    const text = Buffer.from(data.subarray(6, 6 + length)).map((byte, i) => byte ^ mask[i % 4]);
    const reply = Buffer.concat([Buffer.from("echo:"), text]);
    socket.write(Buffer.concat([Buffer.from([0x81, reply.length]), reply]));
  });
  socket.on("error", () => {});
});

server.listen(port, "127.0.0.1", () => {
  NodeFS.appendFileSync(NodePath.join(folder, "hub.pid"), `${process.pid}\n`);
  NodeFS.writeFileSync(NodePath.join(folder, "hub.port"), String(port));
  console.log(`Open http://127.0.0.1:${port}/?token=${token}`);
});
