#!/usr/bin/env node
// Compares changing Linear and Jira issues on both servers, against the fakes of
// the tracker comparison: replies, and what was sent for each, down to every
// node of the rich text Markdown is written as.
//   node scripts/rust-compare/compare-tracker-writes-socket.ts \
//     --rust-bin <ocean-server.exe> --work-dir <new folder>
//
// oxlint-disable effecttsgo/global-console -- Standalone CLI comparison harness.
import { createFakeGitHub } from "./fake-github.ts";
import {
  type ApiReply,
  type ApiRequest,
  type Json,
  type Kind,
  openGithubWorkspace,
} from "./github-fixtures.ts";
import { markdownCorpus } from "./markdown-corpus.ts";
import { trackerServers } from "./tracker-servers.ts";
import { DOCUMENTS, jiraRest, linearRefusal, linearRoot } from "./tracker-world.ts";

const workspace = openGithubWorkspace("tracker-writes");
const { repository, seed, scenario, finish, ghRules, sleep, run } = workspace;

const widgets = repository("widgets", { origin: "https://github.com/acme/widgets" });
const shop = repository("shop");
const free = repository("free");
await seed([
  ["widgets", widgets],
  ["shop", shop],
  ["free", free],
]);
// Nothing is signed in to GitHub, so only the trackers answer.
ghRules([]);

const trackerFakes = await trackerServers(run);
const results = {} as Record<Kind, Array<[string, unknown]>>;

/** Refusals a write alone can meet, chosen by what it sends. */
function refusedWrite(request: ApiRequest): ApiReply | undefined {
  if (!request.body.includes("mutation ")) return linearRefusal(request);
  const refuse = (status: number, message: string, code: string) => ({
    status,
    body: { errors: [{ message, extensions: { code } }] },
  });
  if (request.body.includes('"refuse 401"')) return refuse(401, "Who?", "AUTHENTICATION_ERROR");
  if (request.body.includes('"refuse limit"')) return refuse(429, "Slow down", "RATELIMITED");
  if (request.body.includes('"refuse words"')) return refuse(400, " Not that. ", "INPUT_ERROR");
  if (request.body.includes('"refuse shape"')) return { body: { data: { issueCreate: {} } } };
  return undefined;
}

for (const kind of ["node", "rust"] as const) {
  const linear = createFakeGitHub({
    schema: "packages/issue-tracker-linear/schema/linear.graphql",
    root: linearRoot(),
    viewer: {},
    rest: () => undefined,
    intercept: refusedWrite,
  });
  // A read a write refuses is slow, so whatever is read beside it is sent first.
  const slowed = (request: ApiRequest): ApiReply => {
    const reply = linear.api(request);
    return request.body.includes('"OceanIssue"') && request.body.includes('"OPS-5"')
      ? { ...reply, delayMs: 300 }
      : reply;
  };
  const close = await trackerFakes.serve(slowed, jiraRest({ serviceDesk: true }));
  results[kind] = await scenario(
    kind,
    async ({ call, record, socket, limited }) => {
      const ask = async (label: string, method: string, payload: Json) => {
        await call(label, `issues.${method}`, payload);
        record(`${label}: sent`, trackerFakes.takeSent());
      };
      // Node finds a project's repository in the background; ask once and wait.
      for (const projectId of ["widgets", "shop", "free"]) {
        await socket.call("pullRequests.linkedThreads", {
          projectId,
          repository: "a/b",
          number: 1,
        });
      }
      await sleep(1_500);
      await socket.call("issueTrackers.connect", { tracker: "linear", token: "lin_good" });
      await socket.call("issueTrackers.connect", {
        tracker: "jira",
        token: "jira_good",
        fields: { site: trackerFakes.site, email: "ada@acme.test" },
      });
      await socket.call("issueTrackers.bindProject", {
        projectId: "widgets",
        binding: { tracker: "linear", scope: "ENG", additionalScopes: ["OPS"] },
      });
      await socket.call("issueTrackers.bindProject", {
        projectId: "shop",
        binding: { tracker: "jira", scope: "SHOP", additionalScopes: ["OPS", "P0", "P1"] },
      });
      await sleep(300);
      trackerFakes.takeSent();

      const eng = { projectId: "widgets", tracker: "linear", scope: "ENG" };
      const fresh = (title: string, extra: Json = {}) => ({
        title,
        body: "Words.",
        labels: [],
        assignees: [],
        ...extra,
      });
      const create = (label: string, ref: Json, title: string, extra: Json = {}) =>
        ask(label, "create", { ...ref, ...fresh(title, extra) });

      await create("linear create", eng, "A new issue");
      await create("linear create with everything", eng, "All", {
        body: "**Bold** words",
        labels: ["bug", " Urgent "],
        assignees: ["ADA"],
      });
      await create("linear create for an id", eng, "Id", { assignees: ["u-bob"] });
      await create("linear create for an email", eng, "Mail", {
        assignees: ["BOB@acme.test"],
      });
      await create("linear create with an unknown label", eng, "x", { labels: ["nope"] });
      await create("linear create for two", eng, "x", { assignees: ["ada", "bob"] });
      await create("linear create for a stranger", eng, "x", { assignees: ["zed"] });
      await create("linear create refused", eng, "refused");
      await create("linear create of nothing", eng, "nothing");
      await create("linear create unauthorized", eng, "refuse 401");
      await create("linear create rate limited", eng, "refuse limit");
      await create("linear create refused in words", eng, "refuse words");
      await create("linear create with an odd answer", eng, "refuse shape");
      await create("linear create in another team", { ...eng, scope: "OPS" }, "Ops");
      await create("linear create in an unbound team", { ...eng, scope: "XYZ" }, "x");
      await create("linear create without a binding", { ...eng, projectId: "free" }, "Free");
      await create("linear create in no team", { ...eng, projectId: "free", scope: "XYZ" }, "x");
      await create("linear create in an unknown project", { ...eng, projectId: "nope" }, "x");

      const comment = (label: string, ref: Json, key: string, body: string, extra: Json = {}) =>
        ask(label, "comment", { ...ref, key, body, ...extra });
      await comment("linear comment", eng, "ENG-1", "Looks **good**.");
      await comment("linear comment in small letters", eng, " eng-2 ", "Yes");
      await comment("linear comment of spaces", eng, "ENG-1", " \n\t ");
      await comment("linear internal note", eng, "ENG-1", "x", { audience: "internal" });
      await comment("linear public comment", eng, "ENG-1", "x", { audience: "public" });
      await comment("linear comment on another team's", eng, "OPS-5", "x");
      await comment("linear comment on nothing", eng, "ENG-404", "x");
      await comment("linear comment on a number", eng, "#1", "x");
      await comment("linear comment refused", eng, "ENG-1", "refused");
      await comment("linear comment unauthorized", eng, "ENG-1", "refuse 401");

      const update = (label: string, key: string, changes: Json, ref: Json = eng) =>
        ask(label, "update", { ...ref, key, ...changes });
      await update("linear edit nothing", "ENG-1", {});
      await update("linear edit the title", "ENG-1", { title: "Renamed" });
      await update("linear edit the body", "ENG-1", { body: "" });
      await update("linear edit labels", "ENG-1", { labels: ["Feature", "Urgent"] });
      await update("linear clear labels", "ENG-1", { labels: [] });
      await update("linear assign", "ENG-1", { assignees: ["bob"] });
      await update("linear unassign", "ENG-1", { assignees: [] });
      await update("linear edit everything", "ENG-1", {
        title: "T",
        body: "B",
        labels: ["Bug"],
        assignees: ["ada"],
      });
      await update("linear edit with an unknown label", "ENG-1", { labels: ["nope"] });
      await update("linear edit for two", "ENG-1", { assignees: ["ada", "bob"] });
      await update("linear edit another team's", "OPS-5", { title: "x" });
      await update("linear edit another team's labels", "OPS-5", { labels: ["Bug"] });
      await update("linear edit in its team", "OPS-5", { title: "x" }, { ...eng, scope: "OPS" });
      await update("linear edit nothing there", "ENG-404", { title: "x" });
      await update("linear edit a number", "7", { title: "x" });
      await update("linear edit refused", "ENG-1", { title: "refused" });
      await update("linear edit read only", "ENG-1", { title: "x" }, { ...eng, scope: "XYZ" });

      const setState = (label: string, key: string, state: string) =>
        ask(label, "setState", { ...eng, key, state });
      await setState("linear close", "ENG-1", "Done");
      await setState("linear cancel", "ENG-1", "Canceled");
      await setState("linear reopen", "ENG-2", "Todo");
      await setState("linear same state", "ENG-1", "In Progress");
      await setState("linear unknown state", "ENG-1", "done");
      await setState("linear move another team's", "OPS-5", "Done");

      const react = (
        label: string,
        key: string,
        content: string,
        reacted: boolean,
        subjectId?: string,
      ) =>
        ask(label, "react", {
          ...eng,
          key,
          content,
          reacted,
          ...(subjectId === undefined ? {} : { subjectId }),
        });
      await react("linear react", "ENG-1", "heart", true);
      await react("linear react refused", "ENG-1", "thumbs-down", true);
      await react("linear unreact own", "ENG-1", "rocket", false);
      await react("linear unreact what nobody did", "ENG-1", "eyes", false);
      await react("linear react to a comment", "ENG-1", "hooray", true, "c-1");
      await react("linear unreact a comment", "ENG-1", "thumbs-up", false, "c-1");
      await react("linear unreact another's", "ENG-1", "heart", false, "c-1");
      await react("linear react to another issue's comment", "ENG-1", "heart", true, "c-other");
      await react("linear react to a loose comment", "ENG-1", "heart", true, "c-loose");
      await react("linear react to no comment", "ENG-1", "heart", true, "c-gone");
      await react("linear react elsewhere", "OPS-5", "heart", true);

      // A write makes the next read ask again.
      await ask("read", "detail", { ...eng, key: "ENG-1" });
      await ask("read again", "detail", { ...eng, key: "ENG-1" });
      for (const [name, method, extra] of [
        ["comment", "comment", { body: "x" }],
        ["edit", "update", { title: "x" }],
        ["move", "setState", { state: "Done" }],
        ["reaction", "react", { content: "eyes", reacted: true }],
        ["failed edit", "update", { title: "refused" }],
        ["comment never sent", "comment", { body: " " }],
      ] as const) {
        await ask(`linear ${name} then`, method, { ...eng, key: "ENG-1", ...extra });
        await ask(`read after a ${name}`, "detail", { ...eng, key: "ENG-1" });
      }

      const jira = { projectId: "shop", tracker: "jira", scope: "SHOP" };
      await create("jira create", jira, "New");
      await create("jira create with everything", jira, "All", {
        body: "# Head\n\n- [x] done",
        labels: [" web ", "api"],
        assignees: ["ada lovelace"],
      });
      await create("jira create without words", jira, "x", { body: " \n " });
      await create("jira create with a spaced label", jira, "x", { labels: ["two words"] });
      await create("jira create for an email", jira, "x", {
        assignees: ["ACC-ADA@acme.test"],
      });
      await create("jira create for an id", jira, "x", { assignees: ["acc-bot"] });
      await create("jira create for two", jira, "x", { assignees: ["a", "b"] });
      await create("jira create found by search", jira, "x", { assignees: ["Deep Person"] });
      await create("jira create found by id", jira, "x", { assignees: ["acc-far"] });
      await create("jira create for a stranger", jira, "x", { assignees: ["Nobody Here"] });
      await create("jira create for an unknown id", jira, "x", { assignees: ["nobody"] });
      await create("jira create without a Task type", { ...jira, scope: "OPS" }, "x");
      await create("jira create with only sub-tasks", { ...jira, scope: "P0" }, "x");
      await create("jira create with no types", { ...jira, scope: "P1" }, "x");
      await create("jira create in no project", { ...jira, projectId: "free", scope: "NO" }, "x");
      await create("jira create refused", jira, "refuse me");
      await create("jira create answered without a key", jira, "no key");
      await create("jira create answered with nothing", jira, "empty answer");

      for (const audience of [undefined, "public", "internal"]) {
        await comment(`jira ${audience ?? "plain"} reply`, jira, "SHOP-1", "Hi", { audience });
        await comment(`jira ${audience ?? "plain"} comment`, jira, "shop-3", "Hi", { audience });
      }
      await comment("jira comment on another project's", jira, "OPS-1", "x");
      await comment("jira comment on nothing", jira, "SHOP-404", "x");
      await comment("jira comment on a bad key", jira, "SHOP", "x");
      await comment("jira comment refused", jira, "SHOP-1", "refuse me");
      await comment("jira comment answered in words", jira, "SHOP-1", "words back");

      await update("jira edit nothing", "SHOP-1", {}, jira);
      await update("jira edit the title", "SHOP-1", { title: "Renamed" }, jira);
      await update("jira edit the body", "SHOP-1", { body: "New *words*" }, jira);
      await update("jira clear the body", "SHOP-1", { body: "" }, jira);
      await update("jira edit labels", "SHOP-1", { labels: ["a", " b "] }, jira);
      await update("jira edit spaced label", "SHOP-1", { labels: ["a b"] }, jira);
      await update("jira assign", "SHOP-1", { assignees: ["Ada Lovelace"] }, jira);
      await update("jira unassign", "SHOP-1", { assignees: [] }, jira);
      await update("jira assign a stranger", "SHOP-1", { assignees: ["Who Now"] }, jira);
      await update(
        "jira edit everything",
        "SHOP-2",
        { title: "T", body: "B", labels: ["l"], assignees: ["acc-ada"] },
        jira,
      );
      await update("jira edit refused", "SHOP-1", { title: "refuse me" }, jira);
      await update("jira edit answered in words", "SHOP-1", { title: "words back" }, jira);
      await update("jira edit nothing there", "SHOP-404", { body: "x" }, jira);
      await update("jira edit another project's", "OPS-1", { title: "x" }, jira);
      // One description of each kind: written over, or refused.
      for (let index = 0; index < DOCUMENTS.length + 13; index++) {
        await update(`jira edit description ${index}`, `SHOP-${100 + index}`, { body: "x" }, jira);
      }

      const move = (label: string, key: string, state: string) =>
        ask(label, "setState", { ...jira, key, state });
      await move("jira stay", "SHOP-1", "In Progress");
      await move("jira move to one of two", "SHOP-1", "Done");
      await move("jira move by name", "SHOP-1", "Cancel");
      await move("jira move", "SHOP-1", "To Do");
      await move("jira move by its name", "SHOP-1", "Back to do");
      await move("jira move nowhere", "SHOP-1", "Gone");
      await move("jira move refused", "SHOP-2", "To Do");
      await move("jira move another project's", "OPS-1", "Done");

      await ask("jira react", "react", {
        ...jira,
        key: "SHOP-1",
        content: "heart",
        reacted: true,
      });

      // Every node Markdown is written as.
      for (const [index, body] of markdownCorpus().entries()) {
        await comment(`markdown ${index} ${JSON.stringify(body)}`, jira, "SHOP-1", body);
      }

      const reader = await limited(["orchestration:read"]);
      for (const method of ["create", "comment", "update", "setState", "react"]) {
        const reply = await reader.call(`issues.${method}`, {
          ...eng,
          ...fresh("x"),
          key: "ENG-1",
          state: "Done",
          content: "heart",
          reacted: true,
        });
        const exit = reply.exit as { _tag?: string; cause?: Array<{ error?: Json }> };
        record(
          `reader ${method}`,
          exit._tag === "Success" ? "allowed" : exit.cause?.[0]?.error?._tag,
        );
      }
      record("reader sent", trackerFakes.takeSent());

      await socket.call("issueTrackers.connect", { tracker: "linear", token: null });
      await socket.call("issueTrackers.connect", { tracker: "jira", token: null });
      trackerFakes.takeSent();
      await comment("linear disconnected", eng, "ENG-1", "x");
      await comment("jira disconnected", jira, "SHOP-1", "x");
    },
    trackerFakes.env,
  );
  if (linear.lacking.size > 0) console.log(`${kind} fake lacks:`, [...linear.lacking]);
  if (linear.unexpected.length > 0) console.log(`${kind} unexpected:`, linear.unexpected);
  await close();
}

/**
 * Mixtures of punctuation the two Markdown parsers still read differently: how
 * far a link written in the open reaches, emphasis around brackets and code,
 * and a line that carries on a footnote. Nothing written on purpose is here.
 */
const PARSER_GAPS = [
  'markdown 188 " | # ---[r]: /u1. \\r\\n\\n[^1]: )|`][r]: /u~~``http://a.b\\n<": sent',
  'markdown 258 "😀\\n\\nhttp://a.b****\\r\\n ## >[r]: /u!(😀www.x.io ===>**!![:\\\\http://a.b- [x] \\t\\r\\n~": sent',
  'markdown 288 "[r]# <> [r]|**[.`[^1]<\\r\\n`**😀\\n\\n```a@b.coword===~~[r]:**[": sent',
  'markdown 349 "- [x] ![**> é- [x] > Word[r]: /u\\t|**😀<[r]: /u >]&amp;😀😀<": sent',
  'markdown 385 "*:~````1. \\thttp://a.b![*[^1] Word- [x] >[Worda@b.co~~_- :[": sent',
  'markdown 638 ":<br>\\r\\n\\\\é![_\\n\\n- http://a.b)  [^1]: ] ![www.x.io😀[": sent',
  'markdown 648 "\\r\\n]1. > www.x.io**> :![ http://a.b[`===\\n\\r\\n|": sent',
  'markdown 733 "![>:http://a.bhttp://a.b\\\\!]éa@b.co~)>- [ ] ]": sent',
];

finish("Tracker write comparison", results.node, results.rust, {
  differs: {
    "jira create answered with nothing":
      "Node crashes reading the empty answer; Rust says the answer was unexpected",
    ...Object.fromEntries(PARSER_GAPS.map((step) => [step, "the Markdown parsers differ"])),
  },
  known: [
    [
      /^git (rev-parse --show-toplevel$|remote -v$|config --get-regexp )/,
      "the joined server also names repositories with Git calls of its own",
    ],
  ],
});
