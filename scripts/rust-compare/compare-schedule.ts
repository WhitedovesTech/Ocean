#!/usr/bin/env node
// Compares when a scheduled task is next due: Node's `Schedule.ts` against the
// Rust server's, over generated cases in several time zones, most of them beside
// a clock change.
//   node scripts/rust-compare/compare-schedule.ts --probe <schedule_probe.exe>
//
// oxlint-disable effecttsgo/node-builtin-import, effecttsgo/global-console, effecttsgo/global-date -- Standalone CLI comparison harness.
import * as NodeChildProcess from "node:child_process";
import * as NodeFS from "node:fs";

import type { ScheduledTaskSchedule } from "@ocean/contracts";
import * as DateTime from "effect/DateTime";

import {
  currentFixedTimeSlot,
  isMissedFixedTimeRun,
  isSameSchedule,
  nextScheduledRunAt,
} from "../../apps/server/src/scheduledTasks/Schedule.ts";
import { runInTestHome } from "./fake-agents.ts";

runInTestHome();

interface Case {
  readonly schedule: ScheduledTaskSchedule;
  readonly other: ScheduledTaskSchedule;
  readonly from: number;
  readonly due: number | null;
  readonly now: number;
}

/** Zones with their clock changes, and where this PC is (no `TZ`). */
const ZONES: ReadonlyArray<readonly [zone: string | null, changes: ReadonlyArray<string>]> = [
  [null, ["2026-03-29", "2026-10-25"]],
  ["Europe/Berlin", ["2026-03-29", "2026-10-25", "2027-03-28"]],
  ["America/New_York", ["2026-03-08", "2026-11-01"]],
  ["Australia/Lord_Howe", ["2026-04-05", "2026-10-04"]],
  // Clocks change at midnight here.
  ["Asia/Beirut", ["2026-03-29", "2026-10-25"]],
  ["America/Santiago", ["2026-04-05", "2026-09-06"]],
  ["Asia/Kolkata", ["2026-06-01"]],
  ["Pacific/Auckland", ["2026-04-05", "2026-09-27"]],
  ["UTC", ["2026-12-31"]],
  // How Windows names a PC set to UTC.
  ["Etc/UTC", ["2026-12-31"]],
];

const HOUR = 3_600_000;

function cases(changes: ReadonlyArray<string>): Case[] {
  let state = 0x9e3779b9;
  const next = (below: number) => {
    state ^= state << 13;
    state ^= state >>> 17;
    state ^= state << 5;
    return (state >>> 0) % below;
  };
  const pick = <T>(items: ReadonlyArray<T>) => items[next(items.length)]!;
  const times = [
    "0:00",
    "00:30",
    "01:00",
    "01:30",
    "01:59",
    "02:00",
    "02:15",
    "02:30",
    "03:00",
    "12:00",
    "23:30",
    "23:59",
    " 09:05 ",
    "9:05",
    "24:00",
    "12:60",
    "noon",
    "1:5",
  ];
  /** Within two days of a clock change, to the minute or just beside it. */
  const moment = () => {
    const midnight = Date.parse(`${pick(changes)}T00:00:00.000Z`);
    return midnight + (next(96) - 48) * HOUR + pick([0, 1, -1, 60_000, -60_000, 1_800_000]);
  };
  const schedule = (): ScheduledTaskSchedule => {
    switch (next(8)) {
      case 0:
        return { type: "once", runAt: new Date(moment()).toISOString() };
      case 1:
        return {
          type: "interval",
          everyMs: pick([1, 60_000, 90_000, HOUR, 24 * HOUR, 7 * 24 * HOUR, 1e16]),
        };
      case 2:
        return { type: "webhook" } as ScheduledTaskSchedule;
      default: {
        const weekdays = pick<ReadonlyArray<number> | undefined>([
          undefined,
          [],
          [0],
          [1, 2, 3, 4, 5],
          [6, 0],
          [3, 3, 1],
          [0, 1, 2, 3, 4, 5, 6],
        ]);
        return {
          type: "fixed_time",
          timeOfDay: pick(times),
          ...(weekdays === undefined ? {} : { weekdays }),
        } as ScheduledTaskSchedule;
      }
    }
  };
  return Array.from({ length: 4_000 }, () => {
    const made = schedule();
    const from = moment();
    return {
      schedule: made,
      other: next(2) === 0 ? made : schedule(),
      from,
      due: pick([null, from, from - next(100) * HOUR, from + next(5) * HOUR, from - 1]),
      now: from + pick([0, 9, 10, 11, 600, 3_000]) * 60_000 + pick([0, 1, -1]),
    };
  });
}

/** What Node says, run in the zone its environment names. */
function answer(input: ReadonlyArray<Case>) {
  const zone = DateTime.zoneMakeLocal();
  const local = (ms: number) => DateTime.setZone(DateTime.makeUnsafe(ms), zone);
  const millis = (read: () => DateTime.DateTime | null | undefined) => {
    // The service stores the time as text, and takes a schedule it cannot
    // write as never due.
    try {
      const found = read();
      if (found == null) return null;
      DateTime.formatIso(DateTime.toUtc(found));
      return DateTime.toEpochMillis(found);
    } catch {
      return null;
    }
  };
  return {
    zone: DateTime.zoneToString(zone),
    cases: input.map(({ schedule, other, from, due, now }) => [
      millis(() =>
        nextScheduledRunAt(
          schedule,
          local(from),
          due === null ? undefined : DateTime.makeUnsafe(due),
        ),
      ),
      isSameSchedule(schedule, other),
      isMissedFixedTimeRun(schedule, DateTime.makeUnsafe(due ?? from), local(now)),
      millis(() => currentFixedTimeSlot(schedule, local(now))),
    ]),
  };
}

const args = process.argv.slice(2);
if (args.includes("--node-side")) {
  process.stdout.write(JSON.stringify(answer(JSON.parse(NodeFS.readFileSync(0, "utf8")))));
} else {
  const probe = args[args.indexOf("--probe") + 1];
  if (!args.includes("--probe") || !probe) throw new Error("Pass --probe <schedule_probe.exe>");
  let failed = 0;
  let passed = 0;
  for (const [zone, changes] of ZONES) {
    const input = cases(changes);
    const env = { ...process.env };
    delete env.TZ;
    if (zone !== null) env.TZ = zone;
    const ask = (program: string, programArgs: string[]) =>
      JSON.parse(
        NodeChildProcess.execFileSync(program, programArgs, {
          env,
          input: JSON.stringify(input),
          encoding: "utf8",
          maxBuffer: 64 * 1024 * 1024,
        }),
      ) as ReturnType<typeof answer>;
    const node = ask(process.execPath, [import.meta.filename, "--node-side"]);
    const rust = ask(probe, []);
    const wrong = input.flatMap((given, index) =>
      JSON.stringify(node.cases[index]) === JSON.stringify(rust.cases[index])
        ? []
        : [{ given, node: node.cases[index], rust: rust.cases[index] }],
    );
    passed += input.length - wrong.length;
    failed += wrong.length;
    // With `TZ` set Node answers ICU's older name for some zones, so the name
    // shown to clients is held to the system's own zone.
    const named = (zone !== null && zone !== "Etc/UTC") || node.zone === rust.zone;
    if (!named) failed++;
    console.log(
      `${wrong.length === 0 && named ? "PASS" : "FAIL"} ${zone ?? "this PC"} (node ${node.zone}, rust ${rust.zone}): ${input.length - wrong.length}/${input.length}`,
    );
    for (const difference of wrong.slice(0, 3)) console.log(`  ${JSON.stringify(difference)}`);
  }
  console.log(`\nSchedule comparison: ${passed} passed, ${failed} failed.`);
  if (failed > 0) process.exitCode = 1;
}
