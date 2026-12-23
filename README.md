<p align="center">
  <img src="./assets/prod/web-icon-192x192.png" width="80" height="80" alt="Ocean logo" />
</p>

<h1 align="center">Ocean</h1>

<p align="center">One desktop app for all your coding agents.</p>

Ocean runs the coding agents already installed on your computer and gives them one interface. It works with Claude Code, Codex, Antigravity, OpenCode and other agents, using the subscriptions you already have.

## What it does

- **Every agent in one place.** Switch models in the middle of a thread, or let one agent hand work to another.
- **A side panel for the work.** Files, diffs, terminals, pull requests, issues and web pages open beside the conversation.
- **A built-in browser.** You and your agents use the same pages: navigate, click, take screenshots, annotate and record.
- **Git built in.** Give a thread its own worktree, review the diff, then commit, push and open a pull request.
- **Your data stays yours.** Ocean keeps its data in `~/.ocean` and sends no usage data.

## What opens in the side panel

| Type             | Formats                                                            |
| ---------------- | ------------------------------------------------------------------ |
| Office documents | Word (.docx), Excel (.xlsx), PowerPoint (.pptx), OpenDocument, RTF |
| Reading          | PDF, EPUB, Markdown, Mermaid diagrams, Jupyter notebooks           |
| Media            | Images, audio, video, fonts                                        |
| Data and code    | Source code, CSV tables, SQLite databases, archives                |
| Web              | HTML files, local dev servers, websites                            |
| Work             | Diffs, terminals, pull requests, issues, subagents, other threads  |

Click a link to open it in the panel. Ctrl+click opens a web link in your default browser instead. To always use that browser, change **Settings → Browser → Open links in**.

## Browsers

- **Browser tabs in the desktop app** use Chromium, through Electron.
- **Agents without a desktop window** use a headless Chrome that Ocean downloads once when it is first needed, controlled through Playwright.

## Status

Ocean is in active development and Windows is the supported platform. Test builds and releases are published to [Release_Harness](https://github.com/WhitedovesTech/Release_Harness/releases).

Not available yet: remote setup over SSH, the WSL backend, and macOS and Linux builds.

### Moving to Rust

| Stage | What changes                                                             | State       |
| ----- | ------------------------------------------------------------------------ | ----------- |
| 1     | Safe releases, separation from the original project, unused apps removed | In progress |
| 2     | Ocean's name in all text, tools and code                                 | Done        |
| 3     | The Node.js server is replaced by a Rust server                          | Planned     |
| 4     | The web interface and Electron are replaced by a native Rust application | Planned     |

The current version stays available until its Rust replacement passes the same tests.

## Development

You need Node.js (the version in `package.json`), pnpm through Vite+, Rust, and the Visual Studio C++ build tools.

```powershell
vp i                      # install dependencies
vp run dev                # run the server and web interface
vp run start:desktop      # run the desktop app after vp run build:desktop
vp run check              # formatting, lint and types
```

| Folder      | Contents                                                      |
| ----------- | ------------------------------------------------------------- |
| `apps/`     | `server`, `web` and `desktop`                                 |
| `packages/` | Shared code, agent connections, source control, SSH, terminal |
| `native/`   | Native helpers                                                |
| `scripts/`  | Build, release and test tools, including end-to-end scenarios |
| `docs/`     | [User guides and internal documentation](./docs/README.md)    |

### Releasing

1. Push to a `ci/*` branch to run every test without publishing.
2. Merge to `main`. When the tests pass, a test build is published as a prerelease. Installed apps ignore it.
3. Run the **Ocean Promote Release** workflow with its version to send it to installed apps.

Read [OCEAN.md](./OCEAN.md) for who works on what and how work is handed over between models.

## Rights

Copyright © 2026 WhitedovesTech. All rights reserved.

Ocean includes open-source software whose authors require their notices to stay with it. They are in [third-party-licenses](./third-party-licenses) and in the app under **Settings → About → Legal**.
