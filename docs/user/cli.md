# CLI reference (`ocean`)

The `ocean` command runs and manages Ocean servers, background services, remote access, threads, workflows, and diagnostics. Run `ocean --help` or `ocean <command> --help` for full flags.

The desktop app includes `ocean`; see [Install Ocean](./install.md#command-line).

## Running and connecting

| Command                        | Description                                                                                                                         |
| ------------------------------ | ----------------------------------------------------------------------------------------------------------------------------------- |
| `ocean [path]` / `ocean start` | Start a foreground server and open the web app (optionally in a project directory).                                                 |
| `ocean serve`                  | Start the server without opening a browser (`--lan`, `--tailscale-serve`, `--host`, `--port`, `--base-dir`).                        |
| `ocean app [path]`             | Open a directory as a project/thread in the running desktop app.                                                                    |
| `ocean up`                     | Interactive setup for remote access (Ocean Connect and/or LAN) plus background service (`--connect`, `--lan`, `--no-lan`, `--yes`). |
| `ocean connect`                | Manage Ocean Connect (`ocean connect`, `--for <email>`, `request`, `status`, `login`, `logout`, `link`, `unlink`).                  |
| `ocean status`                 | Show how other devices can reach this host (`--json`).                                                                              |
| `ocean pair`                   | Generate a one-time pairing URL / QR code (`--tailscale`, `--scope <scope>`).                                                       |

## Background service and updates

| Command                  | Description                                                                                                                                         |
| ------------------------ | --------------------------------------------------------------------------------------------------------------------------------------------------- |
| `ocean service`          | Manage the background service (`install`, `status`, `restart`, `uninstall`, `protect [--undo]`). See [Background service](./background-service.md). |
| `ocean update [version]` | Update `ocean` and the service (`--channel nightly`, `--allow-downgrade`, `--yes`).                                                                 |
| `ocean install`          | Install this version as the `ocean` command. To install the background service, run `ocean service install`.                                        |
| `ocean uninstall`        | Remove the launcher, background service, and downloaded versions (keeps `~/.ocean/userdata` and `service.env`).                                     |

## Threads, projects, and workflows

| Command          | Description                                                                                                                                                                                                                   |
| ---------------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `ocean thread`   | Script threads on the host (`start`, `send`, `show`, `configure`, `list`; supports `--wait`, `--json`, `--worktree`, `--provider`, `--model`, `--option`). See [Host scripts](./outside-agents.md#host-scripts-ocean-thread). |
| `ocean project`  | Manage projects on the host (e.g. `ocean project add <path> --track <folder>`).                                                                                                                                               |
| `ocean workflow` | Start and steer durable workflows (`start`, `list`, `show`, `resume`, `cancel`, `questions`, `signal`, `withdraw`, `hooks`, `store`). See [Workflows](./workflows.md).                                                        |

## Environments, auth, themes, and policy

| Command             | Description                                                                                                                                                                              |
| ------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `ocean environment` | Name this environment on every device (`ocean environment name "Big Box"`, `--reset`), or link peer environments (`link <addr> --pairing-code <code> --access <mode>`, `--from <file>`). |
| `ocean auth`        | Manage pairing codes, sessions, and Ocean Connect device approvals (`pairing create`, `session list/revoke/issue`, `connect-device list/approve/revoke`).                                |
| `ocean theme`       | Manage server-published themes (`set <id>`, `clear`, `show`). See [Appearance](./appearance.md#environment-themes).                                                                      |
| `ocean policy`      | Validate, inspect, and generate MDM/GPO templates for [managed policies](./managed-policy.md) (`check`, `show`, `settings`, `templates`).                                                |

## Diagnostics and maintenance

| Command               | Description                                                                                                |
| --------------------- | ---------------------------------------------------------------------------------------------------------- |
| `ocean doctor`        | Inspect database size and reclaim disk space (`--dry-run`, `--fix`); names a settings file it cannot read. |
| `ocean browser setup` | One-time Linux host setup (AppArmor sandbox profile, libraries, fonts) for the headless preview browser.   |
| `ocean browser open`  | Open a URL in the thread's built-in browser or the default browser; Linux terminals use it as `BROWSER`.   |
| `ocean trace summary` | Summarize local server trace latency and errors (`--since 30m`, `--limit 50`).                             |
| `ocean triage`        | Launch Claude Code, Codex, or Antigravity in your terminal with the Ocean triage playbook.                 |
| `ocean feedback`      | Send or inspect agent feedback reports (`list [--json]`, `--kind`, `--subject`, `--expected`, `--actual`). |
