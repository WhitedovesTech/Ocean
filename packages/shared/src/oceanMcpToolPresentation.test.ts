import { describe, expect, it } from "vite-plus/test";

import {
  OCEAN_MCP_TOOL_NAMES,
  resolveOceanMcpSummaryAction,
  resolveOceanMcpToolPresentation,
} from "./oceanMcpToolPresentation.ts";

describe("resolveOceanMcpToolPresentation", () => {
  it("recognizes every Ocean tool across provider prefixes and completion suffixes", () => {
    for (const tool of OCEAN_MCP_TOOL_NAMES) {
      const presentation = resolveOceanMcpToolPresentation(tool);
      for (const prefix of [
        "mcp__ocean__",
        "Ocean.",
        "ocean-direct.",
        "mcp__ocean_direct__",
        "ocean/",
        "ocean:",
        "mcp_ocean_",
        "Ocean ",
        "ocean · ",
      ]) {
        expect(resolveOceanMcpToolPresentation(`${prefix}${tool} completed`), tool).toEqual(
          presentation,
        );
      }
      expect(resolveOceanMcpToolPresentation(`mcp__another-server__${tool}`), tool).toBeNull();
    }
  });
});

describe("resolveOceanMcpSummaryAction", () => {
  it("summarizes an action tool by the action each call ran", () => {
    expect(resolveOceanMcpSummaryAction("mcp__ocean__ocean_queue", { action: "list" })).toBe(
      "queue-list",
    );
    expect(resolveOceanMcpSummaryAction("ocean_queue", { action: "edit" })).toBe("queue-edit");
    expect(resolveOceanMcpSummaryAction("ocean_thread_transfer", { action: "status" })).toBe(
      "thread-transfers",
    );
    expect(resolveOceanMcpSummaryAction("ocean_thread_configure", {})).toBe("thread-configuration");
    expect(
      resolveOceanMcpSummaryAction("ocean_thread_configure", {
        toolName: "ocean_thread_configure",
        args: { modelSelection: { provider: "codex", model: "gpt-5" } },
      }),
    ).toBe("thread-configure");
    expect(resolveOceanMcpSummaryAction("schedule_task", { scheduledTaskId: "task-1" })).toBe(
      "schedule-update",
    );
    expect(resolveOceanMcpSummaryAction("delegate_task", { task: "x" })).toBe("delegate");
  });
});
