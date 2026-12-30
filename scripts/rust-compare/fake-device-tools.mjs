// adb, emulator, ffmpeg and ssh as far as device support asks them, for
// comparisons. What is running is kept in one file the fake hub also reads.
import * as NodeFS from "node:fs";
import * as NodePath from "node:path";

const folder = process.env.FAKE_DEVICES_DIR;
const [name, ...args] = process.argv.slice(2);
NodeFS.appendFileSync(NodePath.join(folder, "commands.log"), `${[name, ...args].join(" ")}\n`);

const read = () => {
  try {
    return JSON.parse(NodeFS.readFileSync(NodePath.join(folder, "devices.json"), "utf8"));
  } catch {
    return {};
  }
};
const write = (value) =>
  NodeFS.writeFileSync(NodePath.join(folder, "devices.json"), JSON.stringify(value));
const say = (text) => process.stdout.write(`${text}\n`);

const settings = {
  "settings get system font_scale": "1.15",
  "settings get global animator_duration_scale": "0",
  "settings get global wifi_on": "1",
  "cmd uimode night": "Night mode: yes",
  "dumpsys window": "  mCurrentFocus=Window{1a2b u0 com.example.sample/com.example.sample.Main}",
  "wm size": "Physical size: 1080x2400",
  "getprop sys.boot_completed": "1",
};

if (name === "ffmpeg") {
  say(" V..... libx264              libx264 H.264");
} else if (name === "emulator") {
  if (args[0] === "-list-avds") say("Pixel_Fake\nBroken_Fake");
} else if (name === "adb") {
  const state = read();
  if (args[0] === "devices") {
    say("List of devices attached");
    say("PHONE123\tdevice");
    if (state.booted) say("emulator-5554\tdevice");
  } else if (args[0] === "-s" && args[2] === "shell") {
    const command = args
      .slice(3)
      .map((word) => word.replace(/^'(.*)'$/, "$1"))
      .join(" ");
    const known = settings[command];
    if (command.startsWith("input keyevent") || command.startsWith("am start")) say("");
    if (command.includes("fail.example")) {
      process.stderr.write("Error: Activity not started\n");
      process.exit(1);
    }
    // A later read shows what the last change asked for.
    if (command.startsWith("cmd uimode night ") && command !== "cmd uimode night") {
      write({ ...state, night: command.endsWith("yes") ? "yes" : "no" });
    }
    if (command === "cmd uimode night") say(`Night mode: ${state.night ?? "yes"}`);
    else if (known !== undefined) say(known);
  }
} else {
  process.stderr.write("fake host is not reachable\n");
  process.exit(255);
}
