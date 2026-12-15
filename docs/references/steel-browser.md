# Steel Browser Reference (Commands + Modes)

This reference defines how `steel browser` runs and the contracts of its session commands.

## How Commands Run

Each `steel browser` action is one HTTP request to the session's commands API:

- `POST /v1/sessions/{sessionId}/commands` with the API key, a random `Idempotency-Key`, and `after` (the last operation id the CLI received).
- `steel browser status` and `steel browser cancel` use `GET /v1/sessions/{sessionId}/commands/executions/{executionId}` and `POST .../cancel`. The CLI also uses the `GET` to wait for a command that is still running.
- The browser engine runs inside the session next to Chrome. It holds refs, tabs, dialogs, and the execution records.
- The CLI keeps no process running. It stores per-session state in `~/.config/steel/browser-sessions/<name>.json`.

The full command list is in [./steel-browser-commands.md](./steel-browser-commands.md).

## Endpoint Resolution

The API URL is chosen in this order:

1. `--api-url <url>`
2. `--local`: `browser.apiUrl` in `~/.config/steel/config.json`, or `http://localhost:3000/v1`
3. `STEEL_API_URL`
4. `https://api.steel.dev/v1`

URLs on `steel.dev` are Steel Cloud and need an API key. Any other URL is treated as self-hosted.

## Steel-Owned Command Contracts

### `steel browser start`

Purpose: create a session and print stable fields. If the name already has a session, the old one is released first.

Main flags:

- `--local`
- `--api-url <url>`
- `--session <name>`
- `--stealth`
- `--proxy <url>`
- `--use-proxy`
- `--project <id>`
- `--timeout <ms>`
- `--inactivity-timeout <ms>` (default 600000; `0` turns it off)
- `--solve-captcha`
- `--namespace <name>`
- `--credentials`
- `--profile <name>`
- `--update-profile`
- `--metadata <key=value>` (repeatable)

Flag semantics:

- `--stealth` asks for the Stealth browser:
  - `stealth = true`: the Stealth browser, with humanized interactions and
    automatic CAPTCHA solving
  - `solveCaptcha = true`
  - If the account is not verified (`stealth_browser_locked`), the session starts
    again without the Stealth browser and CAPTCHA solving, and the output
    carries a note in `data.notes`. Interactions are still humanized.
  - If the plan refuses CAPTCHA solving (`plan_feature_unavailable` or
    `deposit_required`), the session starts again on the Stealth browser
    without it, with a note in `data.notes`.
  - On `stealth_browser_locked` and `deposit_required`, the note carries the link
    to verify the account (the API's `unlockUrl`). Pass it to your user: adding
    $10 of credits once turns on the Stealth browser, CAPTCHA solving and Steel
    proxies.
- Without `--stealth`, the CLI sends no `stealth`, so the session gets the
  account's default browser.
- `--solve-captcha` enables CAPTCHA solving for new sessions:
  - `solveCaptcha = true`
  - If the plan refuses it, the command fails. It is never dropped.
- `--proxy <url>` sets `proxyUrl` on session creation (your own proxy). It must be
  a URL. The Sessions API may return `proxySource: "external"` rather than
  echoing the proxy URL in responses.
- `--use-proxy` sets `useProxy = true` (a Steel residential proxy).
  `--proxy residential` is read the same way, with a note.
- `--project <id>` sets `projectId`. An organization-wide API key needs it.
  `STEEL_PROJECT_ID` sets it when the flag is absent.
- `--namespace <name>` sets the credential namespace for the session. Credentials
  stored under this namespace will be available for injection.
- `--credentials` enables credential injection for the session. Sends
  `credentials: {}` in the session creation payload.
- `--profile <name>` loads a previously imported browser profile (cookies, local
  storage, etc.) into the session. An unknown name is an error unless
  `--update-profile` is also set.
- `--update-profile` saves session state back to the profile when the session ends,
  and creates the profile if it does not exist yet. Requires `--profile`.
- `--inactivity-timeout <ms>` releases the session after this long without
  commands, CDP messages, or live-view input. Commands count as activity.
- `--metadata <key=value>` attaches customer metadata to the new session. Values
  are sent as strings. Find sessions later with
  `steel sessions list --metadata key=value`, and change it with
  `steel sessions metadata`. Steel Cloud only.

Output fields:

- `id`
- `mode`
- `name` (when set)
- `live_url` (when available)
- `connect_url` (when available)
- `replacedSessionId` and `replacedSessionReleased` (JSON only, when the name already
  had a session; `false` means the old session could not be released and is still running)

Security contract:

- `connect_url` is safe for logs and transcripts. Sensitive query values
  (`apiKey`, `token`, and aliases) are redacted as `REDACTED`.
- If a workflow needs a fully-authenticated CDP URL, combine the session `id`
  with `STEEL_API_KEY` instead of scraping secrets from CLI output.

Agent parsing contract:

- Parse `id` as the stable handle for follow-up commands.
- Treat `connect_url` as display metadata, not a secret-bearing credential.
- Prefer `--session <name>` for cross-command and cross-process continuity.
- `--session <session-id>` drives a session created elsewhere (SDK, MCP, dashboard).
  `steel browser stop --all` forgets these sessions without stopping them.

### `steel browser stop`

Purpose: stop active session(s).

Main flags:

- `--session <name>`
- `--all`
- `--local`
- `--api-url <url>`

### `steel browser sessions`

Purpose: list the local sessions that are still live.

Output note:

- Each row has `id`, `name`, `mode`, `status`, and `viewerUrl` (JSON).
- Sessions that ended are removed from local state.

### `steel browser live`

Purpose: print current active session live-view URL.

Main flags:

- `--session <name>`
- `--local`
- `--api-url <url>`

### `steel browser captcha solve`

Purpose: manually trigger CAPTCHA solving for a target session. Without flags it
solves every CAPTCHA detected in the session. `--page-id`, `--url`, or
`--task-id` solves only the one it names. `steel browser captcha status` lists
the page and task ids.

Main flags:

- `--session <name|id>`
- `--page-id <id>`
- `--url <url>`
- `--task-id <id>`
- `--local`
- `--api-url <url>`

API mapping:

- Endpoint: `POST /v1/sessions/{sessionId}/captchas/solve`
- Request body: optional `pageId`, `url`, `taskId`
- Response: `success` + optional `message`

### `steel browser captcha status`

Purpose: print the overall CAPTCHA status, then one line per page and per task:

```text
solving turnstile
page 9F3C2A1B https://example.com/login
  task 7d1e turnstile solving
```

Pass the page id to `--page-id` and the task id to `--task-id`. `--page-id` on
`status` checks only that page. `--json` returns the same ids under `data.pages`.

Main flags:

- `--session <name|id>`
- `--page-id <id>`
- `-w, --wait`, `--timeout <ms>`, `--interval <ms>`

## Profile Persistence

Profiles let sessions start with pre-existing browser state (cookies, local storage, IndexedDB, etc.) imported from a local Chrome installation.

Setup (macOS only, run by user):

```bash
steel profile import --name myapp          # import Chrome profile to Steel
steel profile sync --name myapp            # re-sync local changes to Steel
steel profile list                         # list saved profiles
steel profile delete --name myapp          # remove local metadata
```

Usage in sessions:

```bash
steel browser start --session job --profile myapp                # load profile
steel browser start --session job --profile myapp --update-profile  # load + save back
```

Profile metadata is stored at `~/.config/steel/profiles/<name>.json`.

## Local Runtime

Self-hosted steel-browser serves the commands API only when it runs with
`ENABLE_COMMANDS_API=true`. Without it, browser actions fail with
`missing_capability`. `steel dev start` does not turn it on yet.
It also needs steel-browser from 2026-11-09 or later. Older builds do not
serve the execution routes or the `find` target form.

## Troubleshooting (Agent-Focused)

- `auth_required` with `data.login`: you are not signed in, and a sign-in has
  started. Show the user `data.login.verificationUrl` and the code
  `data.login.userCode`. After they approve, run the same command again.
- `auth_required` without `data.login` (CI, or another API URL): set
  `STEEL_API_KEY` in the job env.
- `Failed to reach Steel session API ...` in local mode:
  verify `steel dev start` is running and endpoint resolution matches expected
  host/port.
- Commands open a fresh browser unexpectedly:
  ensure all steps share the same `--session <name>`.
- `stale_ref`: take a new snapshot (`steel browser snapshot -i`) and use the new refs.
- `tab_required`: several tabs are open. Pick one with `steel browser tab switch <tab>`.
- `dialog_pending`: a dialog blocks the tab, and commands cannot answer it. Close
  it in the live view (`steel browser live`), or run `steel browser tab new`, then
  `steel browser tab close <tab>`.
- `This is the stored result of an earlier run`: the same command already ran
  after the last response the CLI received. Nothing ran again.
- `delivery_failed`: the API could not reach the browser. Run the same command
  again; it will not run twice.
- `No active live session found` from `steel browser live`:
  run `steel browser start` first, then retry `steel browser live`.
- CAPTCHA solving notes:
  - CAPTCHA solving requires a paid Steel plan.
  - `--stealth` enables auto solving; wait and monitor with screenshots.
  - `--solve-captcha` enables manual solving; use `steel browser captcha solve`.
  - Default sessions do not solve captchas; restart with CAPTCHA solving enabled and navigate back.
  - Proxy + CAPTCHA solving together is a strong anti-bot evasion combination.
- Need hard reset of stale session mapping:
  run `steel browser stop --all` and start a fresh named session.

## Related Docs

- [./steel-browser-commands.md](./steel-browser-commands.md)
- [./agent-troubleshooting.md](./agent-troubleshooting.md)
- [../cli-reference.md](../cli-reference.md)
