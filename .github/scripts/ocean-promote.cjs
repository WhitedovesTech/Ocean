// Promotes an existing Release_Harness prerelease to latest. Nothing is rebuilt.
const { execFileSync } = require("node:child_process");

const REPOSITORY = "WhitedovesTech/Release_Harness";
const SOURCE_REPOSITORY = "WhitedovesTech/Ocean";
const RELEASE_WORKFLOW = ".github/workflows/ocean-release.yml";

const runGh = (args) => execFileSync("gh", args, { encoding: "utf8" });
/** The source repository is private, and the publishing token cannot read it. */
const runSourceGh = (args) =>
  execFileSync("gh", args, {
    encoding: "utf8",
    env: { ...process.env, GH_TOKEN: process.env.SOURCE_GH_TOKEN },
  });

const parseVersion = (tag) =>
  /^v(\d+)\.(\d+)\.(\d+)$/
    .exec(tag ?? "")
    ?.slice(1)
    .map(Number);

function isNewer(candidate, current) {
  const index = candidate.findIndex((part, position) => part !== current[position]);
  return index !== -1 && candidate[index] > current[index];
}

/** The build must come from a release run on main, which publishes only after CI passes. */
function verifySource(tag, [major, minor, patch], body, sourceGh) {
  const [, sha, runId] = /\(commit ([0-9a-f]{40}), run (\d+)\)/.exec(body ?? "") ?? [];
  if (!sha) throw new Error(`${tag} does not name the commit and run that built it.`);
  const run = JSON.parse(sourceGh(["api", `repos/${SOURCE_REPOSITORY}/actions/runs/${runId}`]));
  const fromReleaseRun =
    run.path?.split("@")[0] === RELEASE_WORKFLOW &&
    run.head_branch === "main" &&
    run.head_sha === sha &&
    run.conclusion === "success" &&
    patch === 100 + run.run_number;
  if (!fromReleaseRun) {
    throw new Error(`${tag} was not built by a successful release run on main (run ${runId}).`);
  }
  const source = `repos/${SOURCE_REPOSITORY}/contents/apps/desktop/package.json?ref=${sha}`;
  const manifest = JSON.parse(
    sourceGh(["api", "-H", "Accept: application/vnd.github.raw+json", source]),
  );
  if (!manifest.version.startsWith(`${major}.${minor}.`)) {
    throw new Error(`${tag} does not match version ${manifest.version} at ${sha}.`);
  }
}

/** The release installed apps update to, or undefined before the first promotion. */
function latestTag(gh) {
  try {
    return JSON.parse(gh(["api", `repos/${REPOSITORY}/releases/latest`])).tag_name;
  } catch (error) {
    if (/HTTP 404/.test(`${error.stderr ?? ""}${error.message}`)) return undefined;
    throw new Error("Could not read the current latest release.", { cause: error });
  }
}

function promote(tag, gh = runGh, sourceGh = runSourceGh) {
  const candidate = parseVersion(tag);
  if (!candidate) throw new Error(`Expected a tag like v0.1.150, got ${JSON.stringify(tag)}.`);
  const version = tag.slice(1);

  let release;
  try {
    release = JSON.parse(
      gh([
        "release",
        "view",
        tag,
        "--repo",
        REPOSITORY,
        "--json",
        "isDraft,isPrerelease,assets,body",
      ]),
    );
  } catch (cause) {
    throw new Error(`Could not read release ${tag} on ${REPOSITORY}.`, { cause });
  }
  if (release.isDraft) throw new Error(`${tag} is a draft, not a prerelease.`);
  if (!release.isPrerelease) throw new Error(`${tag} is not a prerelease.`);

  const uploaded = new Set(
    release.assets.filter((asset) => asset.state === "uploaded").map((asset) => asset.name),
  );
  const missing = [
    `Ocean-${version}-x64.exe`,
    `Ocean-${version}-x64.exe.blockmap`,
    "latest.yml",
  ].filter((name) => !uploaded.has(name));
  if (missing.length) throw new Error(`${tag} is missing ${missing.join(", ")}.`);

  verifySource(tag, candidate, release.body, sourceGh);

  const live = latestTag(gh);
  if (live !== undefined && !isNewer(candidate, parseVersion(live) ?? [Infinity])) {
    throw new Error(`${tag} is not newer than ${live}, which installed apps already have.`);
  }

  gh(["release", "edit", tag, "--repo", REPOSITORY, "--prerelease=false", "--latest"]);
}

module.exports = { promote };

if (require.main === module) {
  try {
    if (!process.env.GH_TOKEN) throw new Error("Missing the RELEASE_REPO_TOKEN secret.");
    promote(process.env.TAG);
    console.log(`Promoted ${process.env.TAG} to latest.`);
  } catch (error) {
    console.log(`::error::${error.message}`);
    process.exit(1);
  }
}
