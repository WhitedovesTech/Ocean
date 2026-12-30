// agent-device as far as the server asks it, for comparisons. Its "daemon" is
// the fake hub, which answers /health, so no further process is started.
import * as NodeFS from "node:fs";
import * as NodePath from "node:path";

const folder = process.env.FAKE_DEVICES_DIR;
const args = process.argv.slice(2);
NodeFS.appendFileSync(
  NodePath.join(folder, "commands.log"),
  `agent-device ${args[0]} ${args[1] === "stop" ? "stop" : ""}\n`,
);

if (args[0] === "devices") {
  const httpPort = Number(NodeFS.readFileSync(NodePath.join(folder, "hub.port"), "utf8"));
  NodeFS.writeFileSync(
    NodePath.join(process.env.AGENT_DEVICE_STATE_DIR, "daemon.json"),
    JSON.stringify({ httpPort, token: "fake", version: "0.22.0", processStartTime: "now" }),
  );
  console.log("[]");
} else if (args[0] === "daemon" && args[1] === "stop") {
  NodeFS.rmSync(NodePath.join(args[3], "daemon.json"), { force: true });
}
