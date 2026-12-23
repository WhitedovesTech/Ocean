// Matches the names of the project Ocean is based on. Spelled so this file does not match itself.

/**
 * The name, but not the same two characters inside an ordinary word: `uint32` and `Float32` have a
 * letter before them, `VT320` and `INT32` a capital before and a digit after. A letter that only
 * ends an escape (`%3A`, `\n`, `\u0000`) does not count, and neither does one before the word
 * "code". A lone backslash before the `t` makes it a tab. `T[3]BlbkFJ` is how OpenAI's keys spell its own name.
 */
const ESCAPE = String.raw`(?<=%[0-9A-Fa-f]{2}|\\[nrtfvb0]|\\x[0-9A-Fa-f]{2}|\\u[0-9A-Fa-f]{4})`;
export const UPSTREAM_NAME = new RegExp(
  [
    String.raw`(?:(?<![A-Za-z]|(?<!\\)\\)|${ESCAPE})t[3](?![0-9])`,
    String.raw`(?:(?<![A-Z])|${ESCAPE})T[3](?![0-9]|BlbkFJ)`,
    String.raw`[tT][3](?=[-_]?[cC]ode)`,
    "pingdot[g]g",
  ].join("|"),
  "g",
);

/** A long mixed run of base64 characters: integrity hashes, keys and inline data spell anything. */
const isEncodedData = (line: string, at: number) => {
  const isData = (character: string) => /[A-Za-z0-9+/=]/.test(character);
  // A path segment or a word of its own is a name, however long the path around it.
  if (
    /^[^A-Za-z0-9+=]?$/.test(line[at - 1] ?? "") &&
    /^[^A-Za-z0-9+=]?$/.test(line[at + 2] ?? "")
  ) {
    return false;
  }
  let start = at;
  while (start > 0 && isData(line[start - 1]!)) start -= 1;
  let end = at;
  while (end < line.length && isData(line[end]!)) end += 1;
  const run = line.slice(start, end);
  return run.length >= 40 && (run.match(/[0-9]/g)?.length ?? 0) >= 4 && /[a-z]/.test(run);
};

/** A few-letter identifier on a minified line is the minifier's, not a name. */
const isMinifiedIdentifier = (line: string, at: number) => {
  if (line.length < 1000) return false;
  const before = /[A-Za-z0-9_$]*$/.exec(line.slice(0, at))![0];
  const after = /^[A-Za-z0-9_$]*/.exec(line.slice(at))![0];
  if (before.length + after.length > 4) return false;
  // Long lines of recorded data are not minified code: there the name has a path, quote, dash or
  // space beside it, where a minifier's identifier has an operator.
  const previous = line[at - before.length - 1] ?? "";
  const next = line[at + after.length] ?? "";
  return /[,{(.!=:?;&|[]/.test(previous) && /[:(=,){.;\]]/.test(next);
};

/** The positions in one line where the name really appears. */
export const upstreamNamesIn = (line: string): ReadonlyArray<number> =>
  Array.from(line.matchAll(UPSTREAM_NAME), (match) => match.index).filter(
    (at) => !isEncodedData(line, at) && !isMinifiedIdentifier(line, at),
  );

export const carriesUpstreamName = (text: string) =>
  text.split("\n").some((line) => upstreamNamesIn(line).length > 0);
