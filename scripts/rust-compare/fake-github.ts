// A strict stand-in for GitHub's API. GraphQL runs against GitHub's published
// schema, so an unknown field or a wrong variable is refused and only what was
// asked for comes back. A value this fake should hold but does not is recorded in
// `lacking`, and anything it does not serve in `unexpected`.
//
// oxlint-disable effecttsgo/node-builtin-import -- Standalone CLI comparison harness.
import * as NodeFS from "node:fs";
import * as NodeModule from "node:module";
import * as NodePath from "node:path";

import type { ApiReply, ApiRequest, Json } from "./github-fixtures.ts";

const root = NodePath.join(import.meta.dirname, "..", "..");

interface GraphQLError {
  readonly message: string;
  readonly path?: ReadonlyArray<string | number>;
  readonly extensions?: { readonly type?: unknown };
}

/** The parts of `graphql` used here; `scripts` does not depend on it itself. */
interface GraphQL {
  GraphQLError: new (message: string, options: { extensions: { type: string } }) => Error;
  buildSchema: (sdl: string, options: { assumeValidSDL: boolean }) => object;
  parse: (query: string) => object;
  validate: (schema: object, document: object) => ReadonlyArray<GraphQLError>;
  executeSync: (args: {
    schema: object;
    document: object;
    operationName: string | undefined;
    variableValues: Record<string, unknown> | undefined;
    rootValue: unknown;
    typeResolver: (value: unknown) => string;
    fieldResolver: (
      source: unknown,
      args: unknown,
      context: unknown,
      info: { readonly fieldName: string; readonly parentType: { readonly name: string } },
    ) => unknown;
  }) => { readonly data?: unknown; readonly errors?: ReadonlyArray<GraphQLError> };
}

const graphql = NodeModule.createRequire(NodePath.join(root, "apps/server/package.json"))(
  "graphql",
) as GraphQL;

const schemas = new Map<string, object>();
function schemaAt(path: string) {
  let schema = schemas.get(path);
  if (schema === undefined) {
    const sdl = NodeFS.readFileSync(NodePath.join(root, path), "utf8");
    schemas.set(path, (schema = graphql.buildSchema(sdl, { assumeValidSDL: true })));
  }
  return schema;
}

/** A thing GitHub would not find, answered as GitHub answers it. */
export class NotFound {
  readonly message: string;
  constructor(message: string) {
    this.message = message;
  }
}

/** A refusal the schema allows: a type GitHub puts on the error, and its words. */
export class Refusal {
  readonly type: string;
  readonly message: string;
  constructor(type: string, message: string) {
    this.type = type;
    this.message = message;
  }
}

const offset = (cursor: unknown) =>
  typeof cursor === "string" && cursor.startsWith("c") ? Number(cursor.slice(1)) : null;

/** A connection over `items`, paged by the arguments it is asked with. */
export function connection(items: ReadonlyArray<unknown>, extra: Json = {}) {
  return (args: { first?: number; last?: number; after?: string; before?: string }) => {
    let start = offset(args.after) === null ? 0 : offset(args.after)!;
    let end = offset(args.before) === null ? items.length : offset(args.before)!;
    if (args.first !== undefined && args.first !== null) end = Math.min(end, start + args.first);
    if (args.last !== undefined && args.last !== null) start = Math.max(start, end - args.last);
    const nodes = items.slice(start, end);
    return {
      totalCount: items.length,
      filteredCount: items.length,
      nodes,
      edges: nodes.map((node) => ({ node })),
      pageInfo: {
        hasNextPage: end < items.length,
        endCursor: nodes.length > 0 ? `c${end}` : null,
        hasPreviousPage: start > 0,
        startCursor: nodes.length > 0 ? `c${start}` : null,
      },
      ...extra,
    };
  };
}

export interface RestReply extends ApiReply {}

export interface FakeGitHubOptions {
  /** Root fields of `Query` and `Mutation`, over the fake's data. */
  readonly root: Json;
  /** Answers a REST request, or `undefined` for one the fake does not serve. */
  readonly rest: (request: ApiRequest, url: URL) => RestReply | undefined;
  /** Takes over a request, such as to fail it on purpose. */
  readonly intercept?: (request: ApiRequest, operationName: string | null) => ApiReply | undefined;
  readonly viewer: Json;
  /** Another API's published schema, from the repository root; GitHub's by default. */
  readonly schema?: string;
}

export interface Exchange {
  readonly method: string;
  readonly url: string;
  readonly operationName: string | null;
  readonly variables: unknown;
  readonly query: string | null;
}

export function createFakeGitHub(options: FakeGitHubOptions) {
  const lacking = new Set<string>();
  const unexpected: string[] = [];
  const log: Exchange[] = [];
  const schema = () =>
    schemaAt(options.schema ?? "packages/source-control-github/schema/github.graphql");

  function execute(request: ApiRequest): ApiReply {
    const body = JSON.parse(request.body) as {
      query: string;
      operationName?: string;
      variables?: Record<string, unknown>;
    };
    const refuse = (errors: unknown) => ({ body: { errors } });
    const document = graphql.parse(body.query);
    const invalid = graphql.validate(schema(), document);
    if (invalid.length > 0) {
      unexpected.push(`${body.operationName}: ${invalid[0]!.message}`);
      return refuse(invalid.map((error) => ({ message: error.message })));
    }
    const result = graphql.executeSync({
      schema: schema(),
      document,
      operationName: body.operationName,
      variableValues: body.variables,
      rootValue: options.root,
      typeResolver: (value) => (value as { __typename: string }).__typename,
      fieldResolver: (source, args, _context, info) => {
        const holder = source as Record<string, unknown> | undefined;
        let value = holder?.[info.fieldName];
        if (typeof value === "function") {
          value = (value as (args: unknown) => unknown)(args);
        }
        if (value === undefined) {
          lacking.add(`${info.parentType.name}.${info.fieldName}`);
          throw new Error(`fixture lacks ${info.parentType.name}.${info.fieldName}`);
        }
        if (value instanceof NotFound) {
          throw new graphql.GraphQLError(value.message, {
            extensions: { type: "NOT_FOUND" },
          });
        }
        if (value instanceof Refusal) {
          throw new graphql.GraphQLError(value.message, { extensions: { type: value.type } });
        }
        return value;
      },
    });
    const errors = result.errors?.map((error) => {
      const type = error.extensions?.type;
      // Only the errors this fake means to give; anything else is a fixture that is wrong.
      if (type === undefined) unexpected.push(`${body.operationName}: ${error.message}`);
      return {
        ...(typeof type === "string" ? { type } : {}),
        path: error.path,
        message: error.message,
      };
    });
    return {
      body: {
        ...(result.data === undefined ? {} : { data: result.data }),
        ...(errors === undefined ? {} : { errors }),
      },
    };
  }

  function api(request: ApiRequest): ApiReply {
    const graphqlCall =
      request.method === "POST" && /^\/(api\/)?graphql$/.test(request.url.split("?")[0]!);
    const parsed = graphqlCall
      ? (JSON.parse(request.body) as { query: string; operationName?: string; variables?: unknown })
      : null;
    log.push({
      method: request.method,
      url: request.url,
      operationName: parsed?.operationName ?? null,
      variables: parsed?.variables ?? (request.body || null),
      query: parsed?.query ?? null,
    });
    const taken = options.intercept?.(request, parsed?.operationName ?? null);
    if (taken !== undefined) return taken;
    if (graphqlCall) return execute(request);
    const url = new URL(request.url, "http://github.invalid");
    const reply = options.rest(request, url);
    if (reply !== undefined) return reply;
    unexpected.push(`${request.method} ${request.url}`);
    return { status: 404, body: { message: "Not Found" } };
  }

  return { api, lacking, unexpected, log };
}
