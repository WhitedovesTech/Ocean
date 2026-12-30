// A failing run's checks, jobs, logs and re-runs, which the fake pull request
// world does not serve. Shared by the pull request tool comparisons.
import type { ApiReply, Json } from "./github-fixtures.ts";
import type { createWorld } from "./pr-world.ts";

type World = ReturnType<typeof createWorld>;

const job = (run_: number, id: number) =>
  `https://github.com/acme/widgets/actions/runs/${run_}/job/${id}`;
const log = Array.from({ length: 400 }, (_, index) => `line ${index} \u{1F600}`).join("\n");

/** What the fake world does not serve: a failing run's jobs, logs and re-runs. */
export function actions(method: string, path: string): ApiReply | undefined {
  const rest = /^\/repos\/acme\/widgets\/(.+)$/.exec(path.replace(/^\/api\/v3/, ""))?.[1];
  if (rest === undefined) return undefined;
  if (method === "POST") {
    if (rest === "actions/runs/100/rerun-failed-jobs") return { status: 201, body: {} };
    if (rest === "actions/jobs/601/rerun") return { status: 403, body: { message: "Not yet" } };
    if (/^actions\/jobs\/\d+\/rerun$/.test(rest)) return { status: 201, body: {} };
    return undefined;
  }
  const missing = { status: 404, body: { message: "Not Found" } };
  switch (rest) {
    case "actions/jobs/501/logs":
      return { body: `${log}\n` };
    case "actions/jobs/502/logs":
      return missing;
    case "actions/jobs/601/logs":
      return { status: 500, body: { message: "Server Error" } };
    case "check-runs/502":
      return { body: { conclusion: "failure", output: { title: "Billing", summary: null } } };
    case "check-runs/502/annotations?per_page=50":
      return { body: [{ annotation_level: "failure", message: "No minutes left" }] };
    case "check-runs/601":
    case "check-runs/601/annotations?per_page=50":
      return missing;
    case "actions/jobs/1":
    case "actions/jobs/501":
    case "actions/jobs/502":
      return { body: { run_id: 100 } };
    case "actions/jobs/601":
      return { body: { run_id: 200 } };
    case "actions/runs/100/jobs?filter=latest&per_page=100":
      return {
        body: {
          total_count: 2,
          jobs: [
            { id: 501, conclusion: "failure" },
            { id: 502, conclusion: "failure" },
          ],
        },
      };
    default:
      return undefined;
  }
}

/** Gives pull request 7 three failing checks beside its own. */
export function addFailingChecks(world: World) {
  const pull = world.repositories.get("acme/widgets")!.prs.get(7) as unknown as {
    statusCheckRollup: { contexts: ReturnType<World["contexts"]> };
  };
  const checks = pull.statusCheckRollup.contexts({}).nodes as Json[];
  const failed = (name: string, url: string, conclusion = "FAILURE") => ({
    ...checks[0]!,
    name,
    conclusion,
    detailsUrl: url,
    checkSuite: { workflowRun: null },
  });
  pull.statusCheckRollup.contexts = world.contexts([
    ...checks,
    failed("unit", job(100, 501)),
    failed("types", job(100, 502), "CANCELLED"),
    failed("slow", job(200, 601)),
  ]);
}
