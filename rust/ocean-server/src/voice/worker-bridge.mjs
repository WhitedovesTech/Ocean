// Preloaded into the Node speech worker so the Rust server can drive it: the
// worker's message channel becomes one JSON line each way on its stdio.
import * as NodeReadline from "node:readline";

const PREFIX = "\u0001ocean:";
process.send = (message, callback) => {
  process.stdout.write(`${PREFIX}${JSON.stringify(message)}\n`, () => callback?.());
  return true;
};
const lines = NodeReadline.createInterface({ input: process.stdin });
const waiting = [];
const deliver = () => {
  // The worker starts listening only once its own modules have loaded.
  if (process.listenerCount("message") === 0) return void setImmediate(deliver);
  while (waiting.length > 0) process.emit("message", waiting.shift());
};
lines.on("line", (line) => {
  const message = JSON.parse(line);
  if (typeof message.pcm === "string") {
    const bytes = Buffer.from(message.pcm, "base64");
    message.pcm = new Float32Array(
      bytes.buffer.slice(bytes.byteOffset, bytes.byteOffset + bytes.length),
    );
  }
  waiting.push(message);
  if (waiting.length === 1) deliver();
});
// Exit teardown under in-flight native inference segfaults, so terminate without it.
lines.on("close", () => process.kill(process.pid, "SIGKILL"));
