#!/usr/bin/env node
// Exports all WsRpcGroup (278 methods) and key HTTP/orchestration encoded JSON schemas to IR + Rust serde types.
// Usage: node scripts/rust-contracts/export.ts [--check]
// oxlint-disable effecttsgo/node-builtin-import, effecttsgo/global-console -- Build-time contract exporter script.
import * as NodeChildProcess from "node:child_process";
import * as NodeCrypto from "node:crypto";
import * as NodeFS from "node:fs";
import * as NodeOS from "node:os";
import * as NodePath from "node:path";

import {
  AuthBrowserSessionRequest,
  AuthBrowserSessionResult,
  AuthSessionState,
  AuthWebSocketTicketParams,
  AuthWebSocketTicketResult,
  EnvironmentAuthInvalidError,
  EnvironmentAuthorizationError,
  ExecutionEnvironmentDescriptor,
  OrchestrationV2ShellSnapshot,
  OrchestrationV2ThreadProjection,
  WsRpcGroup,
} from "../../packages/contracts/src/index.ts";
import { RPC_REQUIRED_SCOPES } from "../../apps/server/src/auth/RpcAuthorization.ts";
import * as Option from "effect/Option";
import * as RpcSchema from "effect/rpc/RpcSchema";
import * as Schema from "effect/Schema";
import type * as SchemaAST from "effect/SchemaAST";

const REPO_ROOT = NodePath.resolve(import.meta.dirname, "../..");
const OUT_IR = NodePath.join(REPO_ROOT, "rust/ocean-contracts/contracts/ws_rpc_contracts.json");
const OUT_RS = NodePath.join(REPO_ROOT, "rust/ocean-contracts/src/generated_contracts.rs");
const OUT_CROSSCHECK = NodePath.join(
  REPO_ROOT,
  "rust/ocean-contracts/contracts/crosscheck_examples.json",
);

const WIRE_CODEC_DECLARATION_EXCEPTIONS: Readonly<Record<string, string>> = {
  "server.updateSettings:success": "sparse or full settings codec (compact wire envelope)",
  "peerLinks.subscribeThread:streamSuccess":
    "compacted thread stream codec (idTable/compactItemBodies)",
  "peerLinks.threadHistoryPage:success": "compacted thread history page codec (idTable)",
  "orchestration.getArchivedShellSnapshot:success":
    "compacted archived shell codec (compactShell/idTable)",
  "orchestration.getThreadFamily:success": "compacted thread family codec (compactShell/idTable)",
  "orchestration.getOlderSettledThreads:success":
    "compacted older settled codec (compactShell/idTable)",
  "orchestration.subscribeShell:streamSuccess":
    "compacted shell stream codec (compactShell/idTable)",
  "orchestration.subscribeThread:streamSuccess":
    "compacted thread stream codec (idTable/compactItemBodies)",
};

const DYNAMIC_SCOPE_METHODS = [
  "assets.createUrl",
  "device.easAccount",
  "device.simlockIdentity",
  "git.preparePullRequestThread",
  "git.runStackedAction",
  "guestShare.create",
  "orchestration.dispatchCommand",
  "orchestration.launchThread",
  "peerLinks.pairLink",
  "projects.mutate",
  "secrets.answerRequest",
  "secrets.storePasted",
  "server.checkSecretSource",
  "server.listTextGeneratorModels",
  "server.retryResourceTelemetry",
  "server.updateSettings",
].sort();

type IrType =
  | { readonly k: "any"; readonly reason: string }
  | { readonly k: "unknown" }
  | { readonly k: "never" }
  | { readonly k: "null" }
  | { readonly k: "bool" }
  | { readonly k: "num" }
  | { readonly k: "str" }
  | { readonly k: "lit"; readonly v: string | number | boolean }
  | { readonly k: "script_run_cmd" }
  | { readonly k: "arr"; readonly item: IrType }
  | { readonly k: "non_empty_arr"; readonly item: IrType }
  | { readonly k: "record"; readonly value: IrType }
  | { readonly k: "ref"; readonly id: string; readonly boxed?: boolean };

interface IrField {
  readonly name: string;
  readonly optional: boolean;
  readonly nullable: boolean;
  readonly type: IrType;
}

type IrDef =
  | {
      readonly k: "obj";
      readonly fields: ReadonlyArray<IrField>;
      readonly extra: IrType | null;
    }
  | {
      readonly k: "str_enum";
      readonly values: ReadonlyArray<string>;
    }
  | {
      readonly k: "tagged_union";
      readonly tag: string;
      readonly variants: ReadonlyArray<{ readonly value: string; readonly type: IrType }>;
    }
  | {
      readonly k: "union";
      readonly members: ReadonlyArray<IrType>;
    }
  | {
      readonly k: "alias";
      readonly target: IrType;
    };

const defs = new Map<string, IrDef>();
const exceptions = new Set<string>();
const hashCache = new WeakMap<object, IrType>();
const activeSuspends = new Map<object, string>();
let suspendSeq = 0;

function canonicalJson(value: unknown): string {
  return JSON.stringify(value);
}

function registerDef(def: IrDef): string {
  const hash = NodeCrypto.createHash("sha256")
    .update(canonicalJson(def))
    .digest("hex")
    .slice(0, 12);
  const id = `T_${hash}`;
  if (!defs.has(id)) {
    defs.set(id, def);
  }
  return id;
}

function peelNullable(ast: SchemaAST.AST): { nullable: boolean; inner: SchemaAST.AST } {
  if (ast._tag !== "Union") {
    return { nullable: false, inner: ast };
  }
  const nonNull = ast.types.filter((t) => t._tag !== "Null");
  if (nonNull.length === ast.types.length || nonNull.length === 0) {
    return { nullable: false, inner: ast };
  }
  if (nonNull.length === 1) {
    return { nullable: true, inner: nonNull[0]! };
  }
  return {
    nullable: true,
    inner: { ...ast, types: nonNull } as SchemaAST.AST,
  };
}

function extractLiteralTag(ast: SchemaAST.AST, key: string): string | null {
  if (ast._tag !== "Objects") return null;
  const sig = ast.propertySignatures?.find((p) => p.name === key);
  if (!sig || sig.type.context?.isOptional) return null;
  if (sig.type._tag === "Literal" && typeof sig.type.literal === "string") {
    return sig.type.literal;
  }
  return null;
}

function findDiscriminator(
  types: ReadonlyArray<SchemaAST.AST>,
): { tag: string; entries: Array<{ value: string; ast: SchemaAST.AST }> } | null {
  if (types.length < 2) return null;
  for (const tag of ["_tag", "type", "kind"]) {
    const seen = new Set<string>();
    const entries: Array<{ value: string; ast: SchemaAST.AST }> = [];
    let ok = true;
    for (const member of types) {
      const value = extractLiteralTag(member, tag);
      if (value === null || seen.has(value)) {
        ok = false;
        break;
      }
      seen.add(value);
      entries.push({ value, ast: member });
    }
    if (ok) {
      return { tag, entries };
    }
  }
  return null;
}

function lowerAst(ast: SchemaAST.AST, ctx: string): IrType {
  const isSyntheticUnion = ast._tag === "Union" && !hashCache.has(ast);
  if (!isSyntheticUnion) {
    const cached = hashCache.get(ast);
    if (cached) return cached;
  }
  const activeId = activeSuspends.get(ast);
  if (activeId) {
    return { k: "ref", id: activeId, boxed: true };
  }

  let result: IrType;
  switch (ast._tag) {
    case "String":
      result = { k: "str" };
      break;
    case "Number":
      result = { k: "num" };
      break;
    case "Boolean":
      result = { k: "bool" };
      break;
    case "Null":
    case "Void":
      result = { k: "null" };
      break;
    case "Never":
      result = { k: "never" };
      break;
    case "Unknown":
      result = { k: "unknown" };
      break;
    case "Literal":
      if (
        typeof ast.literal !== "string" &&
        typeof ast.literal !== "number" &&
        typeof ast.literal !== "boolean"
      ) {
        throw new Error(`Unsupported literal value at ${ctx}: ${String(ast.literal)}`);
      }
      result = { k: "lit", v: ast.literal };
      break;
    case "TemplateLiteral": {
      const parts = ast.parts;
      if (
        parts.length === 3 &&
        parts[0]?._tag === "Literal" &&
        parts[0].literal === "script." &&
        parts[1]?._tag === "String" &&
        parts[2]?._tag === "Literal" &&
        parts[2].literal === ".run"
      ) {
        result = { k: "script_run_cmd" };
        break;
      }
      throw new Error(`Unsupported TemplateLiteral at ${ctx}`);
    }
    case "Declaration": {
      const repId = (ast.annotations?.representation as { readonly id?: string } | undefined)?.id;
      if (repId === "effect/schema/Json") {
        exceptions.add("effect/schema/Json -> serde_json::Value");
        result = { k: "any", reason: "effect/schema/Json" };
        break;
      }
      const codecException = WIRE_CODEC_DECLARATION_EXCEPTIONS[ctx];
      if (codecException && typeof ast.annotations?.toCodecJson === "function") {
        exceptions.add(`${ctx} -> serde_json::Value (${codecException})`);
        result = { k: "any", reason: ctx };
        break;
      }
      throw new Error(`Unsupported Declaration at ${ctx}: rep=${String(repId)}`);
    }
    case "Suspend": {
      const id = `S_${String(suspendSeq++).padStart(2, "0")}`;
      activeSuspends.set(ast, id);
      const inner = lowerAst(ast.thunk(), `${ctx}()`);
      activeSuspends.delete(ast);
      defs.set(id, { k: "alias", target: inner });
      result = { k: "ref", id, boxed: true };
      hashCache.set(ast, result);
      return result;
    }
    case "Arrays": {
      const elements = ast.elements ?? [];
      const rest = ast.rest ?? [];
      if (elements.length === 0 && rest.length === 1) {
        result = { k: "arr", item: lowerAst(rest[0]!, `${ctx}[]`) };
        break;
      }
      if (elements.length === 1 && rest.length === 1) {
        const first = lowerAst(elements[0]!, `${ctx}[0]`);
        const tail = lowerAst(rest[0]!, `${ctx}[...]`);
        if (canonicalJson(first) === canonicalJson(tail)) {
          result = { k: "non_empty_arr", item: first };
          break;
        }
      }
      throw new Error(
        `Unsupported tuple/array shape at ${ctx}: elements=${elements.length}, rest=${rest.length}`,
      );
    }
    case "Objects": {
      const props = ast.propertySignatures ?? [];
      const idxs = ast.indexSignatures ?? [];
      if (idxs.some((i) => i.parameter._tag !== "String")) {
        throw new Error(`Unsupported non-string index signature at ${ctx}`);
      }
      if (props.length === 0 && idxs.length === 1) {
        result = { k: "record", value: lowerAst(idxs[0]!.type, `${ctx}{v}`) };
        break;
      }
      if (idxs.length > 1) {
        throw new Error(`Unsupported multiple index signatures at ${ctx}`);
      }
      const fields: IrField[] = [];
      for (const p of props) {
        if (typeof p.name !== "string") {
          throw new Error(`Unsupported non-string property key at ${ctx}`);
        }
        const optional = Boolean(p.type.context?.isOptional);
        const { nullable, inner } = peelNullable(p.type);
        fields.push({
          name: p.name,
          optional,
          nullable,
          type: lowerAst(inner, `${ctx}.${p.name}`),
        });
      }
      fields.sort((a, b) => (a.name < b.name ? -1 : a.name > b.name ? 1 : 0));
      const extra = idxs.length === 1 ? lowerAst(idxs[0]!.type, `${ctx}{v}`) : null;
      const id = registerDef({ k: "obj", fields, extra });
      result = { k: "ref", id };
      break;
    }
    case "Union": {
      const allStrLits = ast.types.every(
        (t) => t._tag === "Literal" && typeof t.literal === "string",
      );
      if (allStrLits) {
        const values = Array.from(
          new Set(ast.types.map((t) => (t as SchemaAST.Literal).literal as string)),
        ).sort();
        const id = registerDef({ k: "str_enum", values });
        result = { k: "ref", id };
        break;
      }
      const disc = findDiscriminator(ast.types);
      if (disc) {
        const variants = disc.entries
          .map((e) => ({ value: e.value, type: lowerAst(e.ast, `${ctx}|${disc.tag}=${e.value}`) }))
          .sort((a, b) => (a.value < b.value ? -1 : a.value > b.value ? 1 : 0));
        const id = registerDef({ k: "tagged_union", tag: disc.tag, variants });
        result = { k: "ref", id };
        break;
      }
      const seen = new Set<string>();
      const members: IrType[] = [];
      for (let i = 0; i < ast.types.length; i++) {
        const lowered = lowerAst(ast.types[i]!, `${ctx}|${i}`);
        const key = canonicalJson(lowered);
        if (!seen.has(key)) {
          seen.add(key);
          members.push(lowered);
        }
      }
      if (members.length === 1) {
        result = members[0]!;
        break;
      }
      const id = registerDef({ k: "union", members });
      result = { k: "ref", id };
      break;
    }
    default:
      throw new Error(`Unsupported SchemaAST tag '${ast._tag}' at ${ctx}`);
  }

  if (!isSyntheticUnion) {
    hashCache.set(ast, result);
  }
  return result;
}

const HTTP_SCHEMAS = {
  ExecutionEnvironmentDescriptor,
  AuthSessionState,
  AuthBrowserSessionRequest,
  AuthBrowserSessionResult,
  AuthWebSocketTicketParams,
  AuthWebSocketTicketResult,
  EnvironmentAuthInvalidError,
  EnvironmentAuthorizationError,
  OrchestrationV2ShellSnapshot,
  OrchestrationV2ThreadProjection,
} as const;

function sanitizeIdent(raw: string, prefix: string): string {
  const parts = raw.replace(/[^a-zA-Z0-9_]+/g, "_").replace(/^_+|_+$/g, "");
  let out = parts.length === 0 ? `${prefix}_empty` : parts;
  if (/^[0-9]/.test(out)) out = `${prefix}_${out}`;
  const reserved = new Set([
    "as",
    "break",
    "const",
    "continue",
    "crate",
    "else",
    "enum",
    "extern",
    "false",
    "fn",
    "for",
    "if",
    "impl",
    "in",
    "let",
    "loop",
    "match",
    "mod",
    "move",
    "mut",
    "pub",
    "ref",
    "return",
    "self",
    "Self",
    "static",
    "struct",
    "super",
    "trait",
    "true",
    "type",
    "unsafe",
    "use",
    "where",
    "while",
    "async",
    "await",
    "dyn",
    "abstract",
    "become",
    "box",
    "do",
    "final",
    "macro",
    "override",
    "priv",
    "try",
    "typeof",
    "unsized",
    "virtual",
    "yield",
    "gen",
  ]);
  if (reserved.has(out) || out.startsWith("r#")) {
    return `${prefix}_${out}`;
  }
  return out;
}

/** The `Schema.Literal` types the code names, by their value as JSON. */
const literalTypes = new Map<string, string>();

function literalType(value: string | number | boolean): string {
  const json = JSON.stringify(value);
  let name = literalTypes.get(json);
  if (name === undefined) {
    name = `Only_${NodeCrypto.createHash("sha256").update(json).digest("hex").slice(0, 12)}`;
    literalTypes.set(json, name);
  }
  return name;
}

function rustType(t: IrType): string {
  switch (t.k) {
    case "any":
    case "unknown":
      return "serde_json::Value";
    case "never":
      return "Never";
    case "null":
      return "UnitVoid";
    case "bool":
      return "bool";
    case "num":
      return "f64";
    case "str":
      return "String";
    case "script_run_cmd":
      return "ScriptRunCommand";
    case "lit":
      return literalType(t.v);
    case "arr":
      return `Vec<${rustType(t.item)}>`;
    case "non_empty_arr":
      return `NonEmptyVec<${rustType(t.item)}>`;
    case "record":
      return `BTreeMap<String, ${rustType(t.value)}>`;
    case "ref":
      return t.boxed ? `Box<${t.id}>` : t.id;
  }
}

function fieldRustType(f: IrField): string {
  const base = rustType(f.type);
  if (f.optional && f.nullable) return `OptNullable<${base}>`;
  if (f.optional) return `Opt<${base}>`;
  if (f.nullable) return `Nullable<${base}>`;
  return base;
}

function escapeRsStr(s: string): string {
  return JSON.stringify(s);
}

function generateRust(
  methods: ReadonlyArray<{
    readonly method: string;
    readonly kind: "unary" | "stream";
    readonly request: IrType;
    readonly response: IrType | null;
    readonly streamItem: IrType | null;
    readonly streamError: IrType | null;
    readonly error: IrType;
    readonly requiredScope: string;
    readonly hasDynamicScopeCheck: boolean;
  }>,
  httpRefs: Record<string, IrType>,
): string {
  const lines: string[] = [
    "// GENERATED BY scripts/rust-contracts/export.ts — DO NOT EDIT.",
    "#![allow(non_camel_case_types, non_snake_case, dead_code, clippy::large_enum_variant, clippy::enum_variant_names, clippy::trivially_copy_pass_by_ref)]",
    "",
    "use std::collections::BTreeMap;",
    "use serde::{Deserialize, Deserializer, Serialize, Serializer, de};",
    "use crate::contract_fields::{Never, NonEmptyVec, Opt, OptNullable, Nullable, ScriptRunCommand, UnitVoid, literal};",
    "",
    `pub const RPC_METHOD_COUNT: usize = ${methods.length};`,
    `pub const RPC_COVERED_COUNT: usize = ${methods.length};`,
    "",
    "pub const RPC_REQUIRED_SCOPES: &[(&str, &str)] = &[",
  ];

  for (const m of methods) {
    lines.push(`    (${escapeRsStr(m.method)}, ${escapeRsStr(m.requiredScope)}),`);
  }
  lines.push("];", "", "pub const RPC_DYNAMIC_SCOPE_METHODS: &[&str] = &[");
  for (const name of DYNAMIC_SCOPE_METHODS) {
    lines.push(`    ${escapeRsStr(name)},`);
  }
  lines.push("];", "");

  lines.push("pub fn required_scope_for_rpc_method(method: &str) -> Option<&'static str> {");
  lines.push(
    "    RPC_REQUIRED_SCOPES.binary_search_by_key(&method, |(k, _)| *k).ok().map(|i| RPC_REQUIRED_SCOPES[i].1)",
  );
  lines.push("}", "");

  for (const [name, ref] of Object.entries(httpRefs).sort(([a], [b]) =>
    a < b ? -1 : a > b ? 1 : 0,
  )) {
    lines.push(`pub type ${name} = ${rustType(ref)};`);
  }
  lines.push("");

  const sortedIds = [...defs.keys()].sort((a, b) => (a < b ? -1 : a > b ? 1 : 0));
  for (const id of sortedIds) {
    const def = defs.get(id)!;
    if (def.k === "alias") {
      lines.push(`pub type ${id} = ${rustType(def.target)};`, "");
      continue;
    }
    if (def.k === "obj") {
      lines.push("#[derive(Debug, Clone, Serialize, Deserialize)]");
      lines.push(`pub struct ${id} {`);
      const usedNames = new Set<string>();
      for (const f of def.fields) {
        let ident = sanitizeIdent(f.name, "f");
        let n = 1;
        while (usedNames.has(ident)) {
          ident = `${sanitizeIdent(f.name, "f")}_${n++}`;
        }
        usedNames.add(ident);
        const serdeAttrs = [`rename = ${escapeRsStr(f.name)}`];
        if (f.optional && f.nullable) {
          serdeAttrs.push("default", 'skip_serializing_if = "OptNullable::is_absent"');
        } else if (f.optional) {
          serdeAttrs.push("default", 'skip_serializing_if = "Opt::is_absent"');
        }
        lines.push(`    #[serde(${serdeAttrs.join(", ")})]`);
        lines.push(`    pub ${ident}: ${fieldRustType(f)},`);
      }
      if (def.extra) {
        let extraIdent = "extra";
        while (usedNames.has(extraIdent)) extraIdent = `${extraIdent}_map`;
        lines.push("    #[serde(flatten)]");
        lines.push(`    pub ${extraIdent}: BTreeMap<String, ${rustType(def.extra)}>,`);
      }
      lines.push("}", "");
      continue;
    }
    if (def.k === "str_enum") {
      lines.push("#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]");
      lines.push(`pub enum ${id} {`);
      const used = new Set<string>();
      for (let i = 0; i < def.values.length; i++) {
        const val = def.values[i]!;
        let variant = sanitizeIdent(val, "V");
        if (used.has(variant)) variant = `V${i}_${variant}`;
        used.add(variant);
        lines.push(`    #[serde(rename = ${escapeRsStr(val)})]`);
        lines.push(`    ${variant},`);
      }
      lines.push("}", "");
      continue;
    }
    if (def.k === "tagged_union") {
      lines.push("#[derive(Debug, Clone)]");
      lines.push(`pub enum ${id} {`);
      for (let i = 0; i < def.variants.length; i++) {
        lines.push(`    V${i}(${rustType(def.variants[i]!.type)}),`);
      }
      lines.push("}");
      lines.push(`impl Serialize for ${id} {`);
      lines.push(
        "    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {",
      );
      lines.push("        match self {");
      for (let i = 0; i < def.variants.length; i++) {
        lines.push(`            Self::V${i}(inner) => inner.serialize(serializer),`);
      }
      lines.push("        }");
      lines.push("    }");
      lines.push("}");
      lines.push(`impl<'de> Deserialize<'de> for ${id} {`);
      lines.push(
        "    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {",
      );
      lines.push("        let value = serde_json::Value::deserialize(deserializer)?;");
      lines.push(
        `        let tag = value.get(${escapeRsStr(def.tag)}).and_then(serde_json::Value::as_str).ok_or_else(|| de::Error::custom("missing string discriminator ${def.tag}"))?;`,
      );
      lines.push("        match tag {");
      for (let i = 0; i < def.variants.length; i++) {
        const v = def.variants[i]!;
        lines.push(
          `            ${escapeRsStr(v.value)} => serde_json::from_value::<${rustType(v.type)}>(value).map(Self::V${i}).map_err(de::Error::custom),`,
        );
      }
      lines.push(
        `            other => Err(de::Error::custom(format!("unknown ${def.tag} variant: {other}"))),`,
      );
      lines.push("        }");
      lines.push("    }");
      lines.push("}", "");
      continue;
    }
    if (def.k === "union") {
      lines.push("#[derive(Debug, Clone, Serialize, Deserialize)]");
      lines.push("#[serde(untagged)]");
      lines.push(`pub enum ${id} {`);
      for (let i = 0; i < def.members.length; i++) {
        lines.push(`    V${i}(${rustType(def.members[i]!)}),`);
      }
      lines.push("}", "");
      continue;
    }
  }

  for (const [json, name] of literalTypes) {
    lines.push(
      `literal!(${name}, ${json.startsWith('"') ? escapeRsStr(JSON.parse(json)) : json});`,
    );
  }
  lines.push("");

  lines.push("pub mod rpc {");
  lines.push("    use super::*;");
  for (const m of methods) {
    const base = sanitizeIdent(m.method.replace(/\./g, "_"), "M");
    lines.push(`    pub type ${base}_Request = ${rustType(m.request)};`);
    if (m.kind === "unary" && m.response) {
      lines.push(`    pub type ${base}_Response = ${rustType(m.response)};`);
    }
    if (m.kind === "stream" && m.streamItem && m.streamError) {
      lines.push(`    pub type ${base}_StreamItem = ${rustType(m.streamItem)};`);
      lines.push(`    pub type ${base}_StreamError = ${rustType(m.streamError)};`);
    }
    lines.push(`    pub type ${base}_Error = ${rustType(m.error)};`);
  }
  lines.push("}", "");

  return lines.join("\n");
}

interface CrossCheckCase {
  readonly id: string;
  readonly schema: string;
  readonly input: unknown;
  readonly expectValid: boolean;
  readonly note: string;
}

const CROSSCHECK_CASES: ReadonlyArray<CrossCheckCase> = [
  {
    id: "auth_browser_session_req_valid",
    schema: "AuthBrowserSessionRequest",
    input: { credential: "PAIRTOKEN123" },
    expectValid: true,
    note: "valid pairing credential",
  },
  {
    id: "auth_browser_session_req_missing_credential",
    schema: "AuthBrowserSessionRequest",
    input: {},
    expectValid: false,
    note: "required field missing",
  },
  {
    id: "auth_browser_session_req_null_credential",
    schema: "AuthBrowserSessionRequest",
    input: { credential: null },
    expectValid: false,
    note: "required non-null string given null",
  },
  {
    id: "auth_invalid_optional_key_absent",
    schema: "EnvironmentAuthInvalidError",
    input: {
      _tag: "EnvironmentAuthInvalidError",
      code: "auth_invalid",
      reason: "missing_credential",
      traceId: "abc",
    },
    expectValid: true,
    note: "optionalKey omitted",
  },
  {
    id: "auth_invalid_optional_key_null_forward_compat",
    schema: "EnvironmentAuthInvalidError",
    input: {
      _tag: "EnvironmentAuthInvalidError",
      code: "auth_invalid",
      reason: "invalid_credential",
      credentialFailureReason: null,
      traceId: "abc",
    },
    expectValid: true,
    note: "ForwardCompatibleOptional accepts null on the encoded wire",
  },
  {
    id: "auth_invalid_dpop_null_rejected",
    schema: "EnvironmentAuthInvalidError",
    input: {
      _tag: "EnvironmentAuthInvalidError",
      code: "auth_invalid",
      reason: "invalid_credential",
      dpopFailureReason: null,
      traceId: "abc",
    },
    expectValid: false,
    note: "optionalKey non-nullable dpopFailureReason must reject null",
  },
  {
    id: "auth_authorization_error_null_required_field_rejected",
    schema: "EnvironmentAuthorizationError",
    input: {
      _tag: "EnvironmentAuthorizationError",
      requiredScope: null,
      message: "denied",
    },
    expectValid: false,
    note: "requiredScope cannot be null",
  },
  {
    id: "auth_authorization_error_missing_required_scope",
    schema: "EnvironmentAuthorizationError",
    input: {
      _tag: "EnvironmentAuthorizationError",
      message: "denied",
    },
    expectValid: false,
    note: "requiredScope cannot be missing",
  },
  {
    id: "auth_authorization_error_valid",
    schema: "EnvironmentAuthorizationError",
    input: {
      _tag: "EnvironmentAuthorizationError",
      requiredScope: "orchestration:read",
      message: "denied",
    },
    expectValid: true,
    note: "valid EnvironmentAuthorizationError",
  },
  {
    id: "auth_authorization_error_valid_with_permission",
    schema: "EnvironmentAuthorizationError",
    input: {
      _tag: "EnvironmentAuthorizationError",
      requiredScope: "settings:write",
      requiredPermission: "settings:write",
      message: "denied",
    },
    expectValid: true,
    note: "optional requiredPermission present",
  },
  {
    id: "shell_snapshot_missing_nullable_rejected",
    schema: "OrchestrationV2ShellSnapshot",
    input: {
      schemaVersion: 2,
      snapshotSequence: 1,
      projects: [],
      threads: [],
      archivedThreads: [],
    },
    expectValid: true,
    note: "olderSettled is optional on shell snapshot",
  },
  {
    id: "shell_snapshot_older_settled_null_rejected",
    schema: "OrchestrationV2ShellSnapshot",
    input: {
      schemaVersion: 2,
      snapshotSequence: 1,
      projects: [],
      threads: [],
      archivedThreads: [],
      olderSettled: null,
    },
    expectValid: false,
    note: "optional non-nullable olderSettled must reject explicit null",
  },
  {
    id: "ws_ticket_params_valid",
    schema: "AuthWebSocketTicketParams",
    input: { use: "rpc" },
    expectValid: true,
    note: "valid rpc ticket use",
  },
  {
    id: "ws_ticket_params_bad_literal",
    schema: "AuthWebSocketTicketParams",
    input: { use: "admin" },
    expectValid: false,
    note: "invalid enum literal rejected",
  },
  {
    id: "ws_ticket_result_valid",
    schema: "AuthWebSocketTicketResult",
    input: { ticket: "tok123", expiresAt: "2026-06-01T12:00:00.000Z" },
    expectValid: true,
    note: "valid ticket result",
  },
  {
    id: "project_shell_missing_nullable_rejected",
    schema: "OrchestrationV2ShellSnapshot",
    input: {
      schemaVersion: 2,
      snapshotSequence: 1,
      projects: [
        {
          id: "proj-1",
          title: "P",
          workspaceRoot: "/p",
          repositoryIdentity: null,
          defaultThreadEnvMode: null,
          scripts: [],
          createdAt: "2026-06-01T12:00:00.000Z",
          updatedAt: "2026-06-01T12:00:00.000Z",
        },
      ],
      threads: [],
      archivedThreads: [],
    },
    expectValid: false,
    note: "required NullOr field defaultModelSelection missing must fail",
  },
  {
    id: "project_shell_explicit_null_accepted",
    schema: "OrchestrationV2ShellSnapshot",
    input: {
      schemaVersion: 2,
      snapshotSequence: 1,
      projects: [
        {
          id: "proj-1",
          title: "P",
          workspaceRoot: "/p",
          repositoryIdentity: null,
          defaultModelSelection: null,
          defaultThreadEnvMode: null,
          scripts: [],
          createdAt: "2026-06-01T12:00:00.000Z",
          updatedAt: "2026-06-01T12:00:00.000Z",
        },
      ],
      threads: [],
      archivedThreads: [],
    },
    expectValid: true,
    note: "required NullOr field defaultModelSelection explicit null succeeds",
  },
];

function verifyCrossChecksInTs(): void {
  let failures = 0;
  for (const tc of CROSSCHECK_CASES) {
    const schema = HTTP_SCHEMAS[tc.schema as keyof typeof HTTP_SCHEMAS];
    if (!schema) {
      throw new Error(`Unknown cross-check schema: ${tc.schema}`);
    }
    const codec = Schema.toEncoded(Schema.toCodecJson(schema));
    let actualValid = true;
    try {
      Schema.decodeUnknownSync(codec)(tc.input);
    } catch {
      actualValid = false;
    }
    if (actualValid !== tc.expectValid) {
      console.error(
        `CROSSCHECK MISMATCH [${tc.id}]: expected valid=${tc.expectValid}, got ${actualValid} (${tc.note})`,
      );
      failures += 1;
    }
  }
  if (failures > 0) {
    throw new Error(`${failures} TypeScript cross-check case(s) failed.`);
  }
  console.log(
    `TS cross-check passed: ${CROSSCHECK_CASES.length}/${CROSSCHECK_CASES.length} cases.`,
  );
}

interface StreamSchemaPair {
  readonly success: Schema.Top;
  readonly error: Schema.Top;
}

function getStreamSchemas(schema: Schema.Top): Option.Option<StreamSchemaPair> {
  const fn = (
    RpcSchema as unknown as {
      readonly getStreamSchemas?: (s: Schema.Top) => Option.Option<StreamSchemaPair>;
    }
  ).getStreamSchemas;
  return typeof fn === "function" ? fn(schema) : Option.none();
}

function formatRust(code: string): string {
  const cargoBinDir = NodePath.join(NodeOS.homedir(), ".cargo/bin");
  const candidates = [
    NodePath.join(cargoBinDir, "rustfmt.exe"),
    NodePath.join(cargoBinDir, "rustfmt"),
    "rustfmt",
  ];
  const bin = candidates.find((p) => p === "rustfmt" || NodeFS.existsSync(p)) ?? "rustfmt";
  const result = NodeChildProcess.spawnSync(bin, ["--edition", "2024"], {
    input: code,
    encoding: "utf8",
    maxBuffer: 32 * 1024 * 1024,
  });
  if (result.status !== 0 || !result.stdout) {
    throw new Error(`rustfmt failed (status=${result.status}): ${result.stderr}`);
  }
  return result.stdout;
}

function main(): void {
  const checkOnly = process.argv.includes("--check");
  const names = [...WsRpcGroup.requests.keys()].sort((a, b) => (a < b ? -1 : a > b ? 1 : 0));

  for (const dyn of DYNAMIC_SCOPE_METHODS) {
    if (!WsRpcGroup.requests.has(dyn)) {
      throw new Error(`Dynamic scope method missing from WsRpcGroup: ${dyn}`);
    }
  }

  const methods = names.map((method) => {
    const rpc = WsRpcGroup.requests.get(method)!;
    if (!Object.hasOwn(RPC_REQUIRED_SCOPES, method)) {
      throw new Error(`RPC method missing from RPC_REQUIRED_SCOPES: ${method}`);
    }
    const requiredScope = RPC_REQUIRED_SCOPES[method as keyof typeof RPC_REQUIRED_SCOPES];
    const request = lowerAst(
      Schema.toEncoded(Schema.toCodecJson(rpc.payloadSchema)).ast,
      `${method}:payload`,
    );
    const ss = getStreamSchemas(rpc.successSchema);
    const error = lowerAst(
      Schema.toEncoded(Schema.toCodecJson(rpc.errorSchema)).ast,
      `${method}:error`,
    );
    if (Option.isSome(ss)) {
      const streamItem = lowerAst(
        Schema.toEncoded(Schema.toCodecJson(ss.value.success)).ast,
        `${method}:streamSuccess`,
      );
      const streamError = lowerAst(
        Schema.toEncoded(Schema.toCodecJson(ss.value.error)).ast,
        `${method}:streamError`,
      );
      return {
        method,
        kind: "stream" as const,
        request,
        response: null,
        streamItem,
        streamError,
        error,
        requiredScope,
        hasDynamicScopeCheck: DYNAMIC_SCOPE_METHODS.includes(method),
      };
    }
    const response = lowerAst(
      Schema.toEncoded(Schema.toCodecJson(rpc.successSchema)).ast,
      `${method}:success`,
    );
    return {
      method,
      kind: "unary" as const,
      request,
      response,
      streamItem: null,
      streamError: null,
      error,
      requiredScope,
      hasDynamicScopeCheck: DYNAMIC_SCOPE_METHODS.includes(method),
    };
  });

  const httpRefs: Record<string, IrType> = {};
  for (const [name, schema] of Object.entries(HTTP_SCHEMAS).sort(([a], [b]) =>
    a < b ? -1 : a > b ? 1 : 0,
  )) {
    httpRefs[name] = lowerAst(Schema.toEncoded(Schema.toCodecJson(schema)).ast, `http:${name}`);
  }

  const sortedDefs = Object.fromEntries(
    [...defs.entries()].sort(([a], [b]) => (a < b ? -1 : a > b ? 1 : 0)),
  );
  const irJson =
    JSON.stringify(
      {
        version: 1,
        coverage: { covered: methods.length, total: names.length },
        exceptions: [...exceptions].sort(),
        dynamicScopeMethods: DYNAMIC_SCOPE_METHODS,
        httpSchemas: httpRefs,
        methods,
        types: sortedDefs,
      },
      null,
      2,
    ) + "\n";

  const rsCode = formatRust(generateRust(methods, httpRefs));
  const crosscheckJson = JSON.stringify(CROSSCHECK_CASES, null, 2) + "\n";

  verifyCrossChecksInTs();

  if (checkOnly) {
    const checks = [
      [OUT_IR, irJson],
      [OUT_RS, rsCode],
      [OUT_CROSSCHECK, crosscheckJson],
    ] as const;
    for (const [filePath, expected] of checks) {
      if (!NodeFS.existsSync(filePath)) {
        throw new Error(`Missing generated file: ${filePath}`);
      }
      const actual = NodeFS.readFileSync(filePath, "utf8");
      const matches = filePath.endsWith(".json")
        ? JSON.stringify(JSON.parse(actual)) === JSON.stringify(JSON.parse(expected))
        : actual === expected;
      if (!matches) {
        throw new Error(`Out-of-date generated file: ${filePath}. Re-run export.ts.`);
      }
    }
    console.log(
      `Reproducibility check passed (${methods.length}/${names.length} RPC methods, ${defs.size} defs).`,
    );
    return;
  }

  NodeFS.mkdirSync(NodePath.dirname(OUT_IR), { recursive: true });
  NodeFS.writeFileSync(OUT_IR, irJson, "utf8");
  NodeFS.writeFileSync(OUT_RS, rsCode, "utf8");
  NodeFS.writeFileSync(OUT_CROSSCHECK, crosscheckJson, "utf8");

  console.log(`Coverage: ${methods.length}/${names.length} WsRpcGroup methods`);
  console.log(`Defs: ${defs.size}, Exceptions: ${exceptions.size}`);
  for (const ex of [...exceptions].sort()) console.log(`  - ${ex}`);
  console.log(`Wrote ${OUT_IR} (${Buffer.byteLength(irJson)} B)`);
  console.log(`Wrote ${OUT_RS} (${Buffer.byteLength(rsCode)} B)`);
  console.log(`Wrote ${OUT_CROSSCHECK} (${Buffer.byteLength(crosscheckJson)} B)`);
}

main();
