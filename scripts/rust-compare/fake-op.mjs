// 1Password's `op` as far as reading one secret goes, for comparisons. The
// vault is made up: the item's name says how it answers.
import * as NodeFS from "node:fs";

const [, ...args] = process.argv.slice(2);
NodeFS.appendFileSync(process.env.FAKE_OP_LOG, `${args.join(" ")}\n`);
const item = args.at(-1).split("/").at(-1);
if (item === "locked") {
  process.stderr.write("[ERROR] account is locked\n");
  process.exit(1);
}
const secrets = { good: "sk-good-secret", spaced: "not a key", empty: "  " };
process.stdout.write(secrets[item] ?? "");
