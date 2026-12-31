#!/usr/bin/env node
// Writes the shape of the server settings: the order Node writes each object's
// keys in, and what it fills in for a key the file leaves out. The Rust server
// writes `settings.json` by it.
//
//   node scripts/rust-contracts/export-settings-shape.ts
//
// oxlint-disable effecttsgo/node-builtin-import -- Standalone code generator.
import * as NodeFS from "node:fs";
import * as NodePath from "node:path";

import * as Exit from "effect/Exit";
import * as Schema from "effect/Schema";
import type * as SchemaAST from "effect/SchemaAST";

import { ServerSettings } from "../../packages/contracts/src/settings.ts";

/** `null` is a value kept as it is written. */
type Shape =
  | null
  | { struct: Array<[name: string, shape: Shape, fill?: [value: unknown]]>; rest?: Shape }
  | { record: Shape }
  | { array: Shape }
  | { union: Array<Shape> };

/** What decoding puts where the key is missing, as the file would hold it. */
function filled(name: string, type: SchemaAST.AST): [unknown] | undefined {
  const holder = Schema.Struct({ [name]: Schema.make<Schema.Codec<unknown, unknown>>(type) });
  const decoded = Schema.decodeExit(holder)({} as (typeof holder)["Encoded"]);
  if (Exit.isFailure(decoded) || !(name in (decoded.value as object))) return undefined;
  const encoded = Schema.encodeUnknownSync(Schema.fromJsonString(holder))(decoded.value);
  return [(JSON.parse(encoded) as Record<string, unknown>)[name]];
}

/** The file holds the encoded form, which may name keys the decoded one folds away. */
function stored(ast: SchemaAST.AST): SchemaAST.AST {
  const to = ast.encoding?.at(-1)?.to;
  return ast._tag === "Objects" && to?._tag === "Objects" ? stored(to) : ast;
}

function shapeOf(type: SchemaAST.AST): Shape {
  const ast = stored(type);
  switch (ast._tag) {
    case "Suspend":
      return shapeOf(ast.thunk());
    case "Objects": {
      const index = ast.indexSignatures[0];
      if (ast.propertySignatures.length === 0) {
        return index ? { record: shapeOf(index.type) } : null;
      }
      const struct: Array<[string, Shape, [unknown]?]> = ast.propertySignatures.map(
        ({ name, type }) => {
          const fill = filled(String(name), type);
          const shape = shapeOf(type);
          return fill ? [String(name), shape, fill] : [String(name), shape];
        },
      );
      return index ? { struct, rest: shapeOf(index.type) } : { struct };
    }
    case "Arrays": {
      const item = ast.rest[0];
      return item ? { array: shapeOf(item) } : null;
    }
    case "Union": {
      const members = ast.types.map(shapeOf).filter((shape) => shape !== null);
      if (members.length === 0) return null;
      return members.length === 1 ? members[0]! : { union: members };
    }
    default:
      return null;
  }
}

NodeFS.writeFileSync(
  NodePath.join(import.meta.dirname, "../../rust/ocean-server/src/settings_shape.json"),
  `${JSON.stringify(shapeOf(ServerSettings.ast), null, 1)}\n`,
);
