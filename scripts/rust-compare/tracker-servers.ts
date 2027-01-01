// The addresses the tracker comparisons point both servers at: a fake Linear over
// HTTP, and a fake Jira over HTTPS with a certificate authority of its own.
//
// oxlint-disable effecttsgo/node-builtin-import, effecttsgo/global-timers -- Standalone CLI comparison harness.
import * as NodeChildProcess from "node:child_process";
import * as NodeFS from "node:fs";
import * as NodeHttp from "node:http";
import * as NodeHttps from "node:https";
import * as NodeNet from "node:net";
import * as NodePath from "node:path";

import type { ApiReply, ApiRequest, Json } from "./github-fixtures.ts";

const freePort = () =>
  new Promise<number>((resolve, reject) => {
    const probe = NodeNet.createServer().once("error", reject);
    probe.listen(0, "127.0.0.1", () => {
      const { port } = probe.address() as NodeNet.AddressInfo;
      probe.close(() => resolve(port));
    });
  });

const sorted = (value: unknown): string =>
  JSON.stringify(value, (_key, item: unknown) =>
    item !== null && typeof item === "object" && !Array.isArray(item)
      ? Object.fromEntries(Object.entries(item).toSorted(([a], [b]) => a.localeCompare(b)))
      : item,
  );

/** Makes the certificates in `run` and keeps one port each for both sides. */
export async function trackerServers(run: string) {
  const openssl = (...args: string[]) =>
    NodeChildProcess.execFileSync("openssl", args, { cwd: run, stdio: "pipe" });
  const key = ["-newkey", "rsa:2048", "-nodes"];
  openssl(
    "req",
    "-x509",
    ...key,
    "-days",
    "2",
    "-keyout",
    "ca.key",
    "-out",
    "ca.pem",
    "-subj",
    "/CN=compare ca",
  );
  openssl("req", ...key, "-keyout", "jira.key", "-out", "jira.csr", "-subj", "/CN=127.0.0.1");
  NodeFS.writeFileSync(
    NodePath.join(run, "jira.ext"),
    "subjectAltName=IP:127.0.0.1\nbasicConstraints=CA:FALSE\nextendedKeyUsage=serverAuth\n",
  );
  openssl(
    "x509",
    "-req",
    "-in",
    "jira.csr",
    "-CA",
    "ca.pem",
    "-CAkey",
    "ca.key",
    "-CAcreateserial",
    "-days",
    "2",
    "-extfile",
    "jira.ext",
    "-out",
    "jira.pem",
  );

  const [linearPort, jiraPort] = await Promise.all([freePort(), freePort()]);
  const site = `https://127.0.0.1:${jiraPort}`;
  const basic = `Basic ${Buffer.from("ada@acme.test:jira_good").toString("base64")}`;

  /** What the servers under test sent, in the order it arrived. */
  let sent: Json[] = [];
  function listen(
    server: NodeHttp.Server,
    port: number,
    name: string,
    answer: (request: ApiRequest) => ApiReply,
  ) {
    server.on(
      "request",
      (incoming: NodeHttp.IncomingMessage, response: NodeHttp.ServerResponse) => {
        const chunks: Buffer[] = [];
        incoming.on("data", (chunk: Buffer) => chunks.push(chunk));
        incoming.on("end", () => {
          const headers = Object.fromEntries(
            ["accept", "authorization", "content-type"].flatMap((header) => {
              const value = incoming.headers[header];
              return value === undefined ? [] : [[header, String(value)]];
            }),
          );
          const body = Buffer.concat(chunks).toString();
          const request = {
            method: incoming.method ?? "GET",
            url: incoming.url ?? "/",
            headers,
            body,
          };
          sent.push({
            ...request,
            to: name,
            body: body === "" ? null : (JSON.parse(body) as unknown),
          });
          const reply = answer(request);
          const send = () => {
            response.writeHead(reply.status ?? 200, {
              "content-type": typeof reply.body === "string" ? "text/html" : "application/json",
              ...reply.headers,
            });
            response.end(
              typeof reply.body === "string" ? reply.body : JSON.stringify(reply.body ?? null),
            );
          };
          // A missing issue is slow, so the reads beside it are all sent before it fails.
          const wait = reply.delayMs ?? (reply.status === 404 ? 200 : undefined);
          if (wait === undefined) send();
          else setTimeout(send, wait);
        });
      },
    );
    return new Promise<NodeHttp.Server>((resolve) =>
      server.listen(port, "127.0.0.1", () => resolve(server)),
    );
  }

  return {
    site,
    env: {
      OCEAN_LINEAR_API_URL: `http://127.0.0.1:${linearPort}/graphql`,
      NODE_EXTRA_CA_CERTS: NodePath.join(run, "ca.pem"),
    },
    /** What was sent since the last call, in an order side-by-side reads do not change. */
    takeSent() {
      // Key order in a body means nothing to the server that reads it.
      const taken = sent.map((entry) => sorted(entry)).toSorted();
      sent = [];
      return taken;
    },
    /** Serves one side until the returned function is called. */
    async serve(
      linear: (request: ApiRequest) => ApiReply,
      jira: (request: ApiRequest, url: URL) => ApiReply,
    ) {
      sent = [];
      const servers = await Promise.all([
        listen(NodeHttp.createServer(), linearPort, "linear", linear),
        listen(
          NodeHttps.createServer({
            key: NodeFS.readFileSync(NodePath.join(run, "jira.key")),
            cert: NodeFS.readFileSync(NodePath.join(run, "jira.pem")),
          }),
          jiraPort,
          "jira",
          (request) =>
            request.headers.authorization === basic
              ? jira(request, new URL(request.url, site))
              : { status: 401, body: "Client must be authenticated." },
        ),
      ]);
      return async () => {
        for (const server of servers) {
          server.closeAllConnections();
          await new Promise((resolve) => server.close(resolve));
        }
      };
    },
  };
}
