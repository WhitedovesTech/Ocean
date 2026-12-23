import * as Exit from "effect/Exit";
import * as Schema from "effect/Schema";

import { OceanProjectFile } from "@ocean/contracts";

import { fromLenientJson } from "./schemaJson.ts";

export const OceanProjectFileFromJson = fromLenientJson(OceanProjectFile);

const decodeOceanProjectFile = Schema.decodeExit(OceanProjectFileFromJson);

export function parseOceanProjectFile(contents: string): OceanProjectFile | null {
  const decoded = decodeOceanProjectFile(contents);
  return Exit.isSuccess(decoded) ? decoded.value : null;
}
