# Install Ocean

Ocean runs coding agents on your computer (or server) and lets you control them from the desktop app or a web browser. Install Ocean on the machine where your agents will run first.

## Requirements

You need at least one installed, authenticated coding agent (provider) before starting a thread. You can launch Ocean first and set up providers from the [Welcome page](./welcome-page.md) or **Settings → Providers**.

## Desktop app

Download the Windows installer from [Ocean's releases](https://github.com/WhitedovesTech/Release_Harness/releases).

## Command line

The desktop app includes `ocean` (see [The `ocean` command](#the-ocean-command)). Ocean publishes no standalone command-line download yet.

| Task                          | Command                                                                    |
| ----------------------------- | -------------------------------------------------------------------------- |
| Start server and open web app | `ocean` (or `ocean ./my-project`)                                          |
| Start server without browser  | `ocean serve`                                                              |
| Set up remote access          | `ocean up` ([Remote access](./remote-access.md))                           |
| Run in the background         | `ocean service install` ([Background service](./background-service.md))    |
| Reclaim database space        | `ocean doctor` ([Details](./background-service.md#reclaim-database-space)) |
| Uninstall                     | `ocean uninstall`                                                          |

If `ocean` reports a server is already running, connect with `ocean pair` or pass a separate `--base-dir`. Run `ocean --help` for all commands.

### The `ocean` command

The desktop app bundles `ocean` and sets it up on first launch (manage anytime under **Settings → About → ocean command**). Use **Add to PATH** if needed, then open a new terminal.

- **Open a folder in the running desktop app**: Run `ocean app` (or `ocean app ../my-project`) from a terminal, or drag folders from your file manager onto the desktop sidebar.

### Windows Subsystem for Linux

Select a WSL distro in **Settings → Sharing & access** to run agents and projects inside WSL (install provider CLIs inside that distro). Ocean manages its own server runtime inside WSL automatically. With **WSL only** on, the `ocean` command installs inside that distro, where it uses the same server and data as the app.

## Providers

Open **Settings → Providers** (web or desktop), select the environment, and enable the providers you use. Installation and sign-in always happen on the **environment's machine**.

| Provider         | Install and authenticate                                                                                                                | Guide                                     |
| ---------------- | --------------------------------------------------------------------------------------------------------------------------------------- | ----------------------------------------- |
| **Codex**        | **Set up** on the Welcome page installs [Codex CLI](https://developers.openai.com/codex/cli) and signs in, or run `codex login`.        | [Codex](./providers-codex.md)             |
| **Claude**       | **Set up** on the Welcome page installs [Claude Code](https://claude.com/product/claude-code) and signs in, or run `claude auth login`. | [Claude](./providers-claude.md)           |
| **Grok Build**   | Enable Grok Build and sign in in Settings, or set `CURSOR_API_KEY`.                                                                     | [Grok Build](./providers-grok.md)         |
| **Antigravity**  | **Set up** on the Welcome page installs Google's CLI (or the managed runtime) and signs in with Google.                                 | [Antigravity](./providers-antigravity.md) |
| **OpenCode**     | Install [OpenCode](https://opencode.ai) and run `opencode auth login`.                                                                  | [OpenCode](./providers-opencode.md)       |
| **Kiro**         | Install [Kiro CLI](https://kiro.dev/docs/cli/) and run `kiro-cli login`.                                                                | [Kiro](./providers-kiro.md)               |
| **Pi**           | Install [Pi](./providers-pi.md) (Node.js 22.19+) and run `pi` → `/login`.                                                               | [Pi](./providers-pi.md)                   |
| **Muse Code**    | Install [Muse Code](https://dev.meta.ai/docs/muse-code) and run `muse login`.                                                           | [Muse Code](./providers-muse.md)          |
| **fx**           | Install [fx](https://fx.sh) and run `fx login`.                                                                                         | [fx](./providers-fx.md)                   |
| **ACP Registry** | Add GitHub Copilot and other agents in **Settings → Providers → Add provider → Show more**.                                             | [ACP](./providers-acp.md)                 |

- **Binary path**: If a CLI isn't on the server's `PATH` (common with version managers), set **Binary path** in the provider's settings.
- **Updates**: Click **Update now** on outdated provider cards (supports Homebrew, mise `latest`, npm/pnpm/Yarn/Bun/Volta/Vite+, or the CLI's own updater; update Nix, Chocolatey, or pinned mise installs manually).
- **Multiple instances**: Add extra provider instances for separate accounts, API keys, or custom endpoints (mark secret env vars as sensitive).

### Provider check timeouts

If a working CLI times out during Ocean's readiness check, increase its probe deadline (in milliseconds) in the server's environment (or systemd override / `service.env`) and restart:

```bash
OCEAN_CODEX_PROBE_TIMEOUT_MS=60000 OCEAN_CLAUDE_PROBE_TIMEOUT_MS=60000 ocean serve
```

| Provider     | Environment variable                  |
| ------------ | ------------------------------------- |
| Codex        | `OCEAN_CODEX_PROBE_TIMEOUT_MS`        |
| Claude       | `OCEAN_CLAUDE_PROBE_TIMEOUT_MS`       |
| Grok Build   | `OCEAN_CURSOR_PROBE_TIMEOUT_MS`       |
| Antigravity  | `OCEAN_ANTIGRAVITY_PROBE_TIMEOUT_MS`  |
| Kiro         | `OCEAN_KIRO_PROBE_TIMEOUT_MS`         |
| fx           | `OCEAN_FX_PROBE_TIMEOUT_MS`           |
| Pi           | `OCEAN_PI_PROBE_TIMEOUT_MS`           |
| Muse Code    | `OCEAN_MUSE_PROBE_TIMEOUT_MS`         |
| OpenCode     | `OCEAN_OPENCODE_PROBE_TIMEOUT_MS`     |
| ACP Registry | `OCEAN_ACP_REGISTRY_PROBE_TIMEOUT_MS` |

## Next steps

- [User guide index](./README.md): overview of how Ocean works.
- [Working with threads](./thread-sidebar.md): start tasks and organize parallel work.
- [Permission modes](./permission-modes.md): control when agents ask before acting.
- [Remote access](./remote-access.md): connect from another device.
- [Updating Ocean](./updating.md): keep apps, servers, and providers up to date.
