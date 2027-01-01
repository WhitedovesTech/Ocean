// Stand-ins for the package managers an update would run. Nothing is downloaded:
// an "install" writes a version into the stand-in package's own file. A control
// file says what the newest versions are and how an install ends.
//
//   node fake-installers.mjs <tool> <arguments...>
import * as NodeChildProcess from "node:child_process";
import * as NodeFS from "node:fs";
import * as NodePath from "node:path";

const [tool, ...args] = process.argv.slice(2);
const control = JSON.parse(NodeFS.readFileSync(process.env.FAKE_INSTALL_CONTROL, "utf8"));
NodeFS.appendFileSync(
  `${process.env.FAKE_INSTALL_CONTROL}.log`,
  `${JSON.stringify([tool, ...args])}\n`,
);
const out = (text) => process.stdout.write(`${text}\n`);
const read = (file) => JSON.parse(NodeFS.readFileSync(file, "utf8"));
const write = (file, version) => NodeFS.writeFileSync(file, JSON.stringify({ version }));
const manifest = (prefix, name) =>
  NodePath.join(prefix, "node_modules", ...name.split("/"), "package.json");
const after = (flag) => args[args.indexOf(flag) + 1];
/** `@scope/name@1.2.3` as its name and version. */
const spec = (text) => {
  const at = text.lastIndexOf("@");
  return at > 0 ? [text.slice(0, at), text.slice(at + 1)] : [text, "latest"];
};
const latestOf = (name) => control.latest[name] ?? null;

/** Ends as the control file says an install of `file` to `version` should. */
async function install(file, version) {
  const mode = control.mode ?? "ok";
  if (mode === "fail") {
    process.stderr.write(
      "npm error code EACCES\nnpm error syscall mkdir\n" +
        "npm error Error: EACCES: permission denied, mkdir 'stand-in'\n" +
        "npm error A complete log of this run can be found in: stand-in.log\n",
    );
    process.exit(243);
  }
  out("fetching 1 package");
  // Long enough for both servers to show the step.
  await new Promise((resolve) => setTimeout(resolve, mode === "slow" ? 6_000 : 700));
  if (mode === "broken") write(file, "broken");
  else if (mode !== "noop") write(file, version);
  out("added 1 package in 2s");
}

if (tool === "npm") {
  const [command] = args;
  if (command === "view") {
    const [name] = spec(args[3]);
    if (latestOf(name) === null) process.exit(1);
    out(JSON.stringify(latestOf(name)));
  } else if (command === "outdated") {
    const name = args.at(-1);
    const latest = latestOf(name);
    if (latest !== null && read(manifest(after("--prefix"), name)).version !== latest) {
      out(JSON.stringify({ [name]: { latest } }));
      process.exit(1);
    }
    out("{}");
  } else if (command === "ls") {
    const name = args.at(-1);
    const { version } = read(manifest(after("--prefix"), name));
    out(JSON.stringify({ dependencies: { [name]: { version } } }));
  } else if (command === "install") {
    const [name, version] = spec(args.at(-1));
    await install(
      manifest(after("--prefix"), name),
      version === "latest" ? latestOf(name) : version,
    );
  } else process.exit(1);
} else if (tool === "pnpm") {
  if (args[0] === "--version") out("10.5.0");
  else if (args[0] === "outdated") {
    const name = args.at(-1);
    out(JSON.stringify({ [name]: { latest: latestOf(name) } }));
    process.exit(1);
  } else process.exit(1);
} else if (tool === "bun") {
  if (args[0] !== "outdated") process.exit(1);
  const name = args.at(-1);
  out("| Package | Current | Update | Latest |");
  out(`| ${name} | 0.156.1 | 0.156.1 | ${latestOf(name)} * |`);
} else if (tool === "volta") {
  // `volta run <command> ...` is what the stand-in shim asks for.
  if (args[0] !== "run") process.exit(1);
  const child = NodeChildProcess.spawn(
    process.execPath,
    [NodePath.join(import.meta.dirname, "fake-codex.mjs"), ...args.slice(2)],
    {
      stdio: "inherit",
      env: { ...process.env, FAKE_CODEX_PACKAGE: process.env.FAKE_VOLTA_PACKAGE },
    },
  );
  child.on("exit", (code) => process.exit(code ?? 1));
} else if (tool === "codex-update") {
  const [file] = args;
  out(`updating in ${process.env.CODEX_HOME}`);
  await install(file, latestOf("codex-channel"));
} else if (tool === "choco") {
  out(`claude-code|${latestOf("choco")}`);
} else if (tool === "version") {
  const [file] = args;
  out(`${read(file).version} (stand-in)`);
} else process.exit(1);
