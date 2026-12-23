The Words tarball is a build of `packages/words` from [pierrecomputer/pierre](https://github.com/pierrecomputer/pierre) with changes of our own. Its `fork.json` records the source commit and the upstream base. The changes add opt-in options, all off by default so default output stays byte-identical to upstream:

- `singleTilde: false`: only `~~` strikes.
- `windowsPaths`: backslashes in Windows drive paths stay.
- `codeMeta`: code fence info after the language becomes `data-meta`.
- `sourcePositions`: `data-sourcepos` byte ranges on list items, links, images, code blocks, math and directives.
- `directives`: the named remark-directive text and leaf directives.
- `escapeHtml`: raw HTML renders as escaped text.
- `leadingWhitespace`: spaces typed at the start of paragraph lines show, in `data-leading-whitespace` spans.
- `texDelimiters`: with `math`, `\(…\)` and `\[…\]` are math, as the app's llm-math reads them.
- `autolinkBoundaries`: end ASCII bare URLs before CJK/Arabic punctuation and keep trailing `_`/`~` when not closing emphasis.

Ocean has no fork of the source repository yet: only the built package is here. To change the parser, fork `pierrecomputer/pierre` at the recorded base, port these options, bump `packages/words/package.json` to the next `0.2.2-ocean.N`, run `moon run words:build` and `npm pack` there, then update the path in `apps/web/package.json` and run `vp i`.

Change it at the source, never with a pnpm patch: the next tarball would drop the patch without a trace.
