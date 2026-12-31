// Compares what two servers answered, step by step. Shared by the socket
// comparisons.
//
// oxlint-disable effecttsgo/global-console -- Standalone CLI comparison harness.

/** Object key order says nothing in JSON; everything else must be the same. */
export function canonical(value: unknown): string {
  return JSON.stringify(value, (_key, part: unknown) =>
    part && typeof part === "object" && !Array.isArray(part)
      ? Object.fromEntries(Object.entries(part).toSorted(([a], [b]) => (a < b ? -1 : 1)))
      : part,
  );
}

/** Prints one line per step and returns how many differ. */
export function compareSteps(
  what: string,
  node: ReadonlyArray<[string, unknown]>,
  rust: ReadonlyArray<[string, unknown]>,
  show: boolean,
): number {
  let failed = 0;
  const count = Math.max(node.length, rust.length);
  for (let index = 0; index < count; index++) {
    const [name, expected] = node[index] ?? ["(no more)", null];
    const actual = rust[index]?.[1] ?? null;
    if (canonical(expected) === canonical(actual)) {
      console.log(show ? `PASS ${name} ${canonical(actual)}` : `PASS ${name}`);
    } else {
      failed++;
      console.log(`FAIL ${name}\n  node=${canonical(expected)}\n  rust=${canonical(actual)}`);
    }
  }
  console.log(`\n${what} socket comparison: ${count - failed} passed, ${failed} failed.`);
  return failed;
}
