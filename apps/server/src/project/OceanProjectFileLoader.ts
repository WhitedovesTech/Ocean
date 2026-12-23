import * as Context from "effect/Context";
import * as Effect from "effect/Effect";
import * as FileSystem from "effect/FileSystem";
import * as Layer from "effect/Layer";
import * as Option from "effect/Option";
import * as Path from "effect/Path";
import * as Schema from "effect/Schema";

import { OCEAN_PROJECT_FILE_NAME, type OceanProjectFile } from "@ocean/contracts";
import { OceanProjectFileFromJson } from "@ocean/shared/oceanProjectFile";

const decodeOceanProjectFileJson = Schema.decodeEffect(OceanProjectFileFromJson);

export class OceanProjectFileLoadError extends Schema.TaggedError<OceanProjectFileLoadError>()(
  "OceanProjectFileLoadError",
  {
    operation: Schema.Literals(["read", "decode"]),
    workspaceRoot: Schema.String,
    filePath: Schema.String,
    cause: Schema.Defect(),
  },
) {
  override get message(): string {
    return `Failed to ${this.operation} ${OCEAN_PROJECT_FILE_NAME} at ${this.filePath}.`;
  }
}

export class OceanProjectFileLoader extends Context.Service<
  OceanProjectFileLoader,
  {
    /** Never fails; missing/unreadable/invalid files return none, with warnings for invalid files. */
    readonly load: (workspaceRoot: string) => Effect.Effect<Option.Option<OceanProjectFile>>;
  }
>()("@ocean/server/project/OceanProjectFileLoader") {}

const logOceanProjectFileLoadError = (error: OceanProjectFileLoadError) =>
  Effect.logWarning(error).pipe(
    Effect.annotateLogs({
      operation: error.operation,
      workspaceRoot: error.workspaceRoot,
      filePath: error.filePath,
      errorTag: error._tag,
    }),
  );

/** @public */
export const make = Effect.gen(function* () {
  const fileSystem = yield* FileSystem.FileSystem;
  const path = yield* Path.Path;

  const load: OceanProjectFileLoader["Service"]["load"] = Effect.fn("OceanProjectFileLoader.load")(
    function* (workspaceRoot) {
      const filePath = path.join(workspaceRoot, OCEAN_PROJECT_FILE_NAME);
      const raw = yield* fileSystem.readFileString(filePath).pipe(
        Effect.asSome,
        Effect.catchTags({
          PlatformError: (error) =>
            error.reason._tag === "NotFound"
              ? Effect.succeed(Option.none<string>())
              : logOceanProjectFileLoadError(
                  new OceanProjectFileLoadError({
                    operation: "read",
                    workspaceRoot,
                    filePath,
                    cause: error,
                  }),
                ).pipe(Effect.as(Option.none<string>())),
        }),
      );
      if (Option.isNone(raw)) {
        return Option.none<OceanProjectFile>();
      }
      return yield* decodeOceanProjectFileJson(raw.value).pipe(
        Effect.asSome,
        Effect.catchTags({
          SchemaError: (error) =>
            logOceanProjectFileLoadError(
              new OceanProjectFileLoadError({
                operation: "decode",
                workspaceRoot,
                filePath,
                cause: error,
              }),
            ).pipe(Effect.as(Option.none<OceanProjectFile>())),
        }),
      );
    },
  );

  return OceanProjectFileLoader.of({ load });
});

export const layer = Layer.effect(OceanProjectFileLoader, make);
