# lolipoper design

lolipoper is an unofficial launcher made by a user of Lolipop! AI Gateway.
It lets you pick a gateway API key, then starts [herdr](https://github.com/herdrdev/herdr)
(a terminal workspace manager). Inside that herdr session, typing `claude`, `codex`,
`pi` or `dsh` runs the CLI through the gateway. dsh is used as `dsh web`.

## Goals

- `npx lolipoper` or `curl ... | sh`, then run `lolipoper`.
- Single-screen full-screen launcher TUI with key picker, remaining budget/usage, expiry, and `?` details overlay.
- Inside the herdr session, `claude` / `codex` / `pi` / `dsh` use the gateway with no extra setup, a single unified right-side `lolipoper` panel shows Gateway status + supported models, and selecting a model applies it to all harnesses strictly inside lolipoper (offering to restart and resume any running `claude` / `codex` / `pi`).
- **Nothing outside lolipoper changes.** Using `claude`, `codex`, `pi`, `dsh` or herdr outside
  lolipoper behaves exactly as before.

## Non-goals

- Forking or patching herdr.
- Installing Claude Code, Codex, pi or dsh. If one is missing, lolipoper shows how to install it.
- Windows native. Other gateways. Telemetry.

## herdr

- Not forked. lolipoper downloads the official release binary from
  `https://github.com/herdrdev/herdr/releases`, checks its SHA-256 digest against a value
  pinned in the source, and stores it in lolipoper's own directory.
- The version is pinned (currently `0.9.5`). Updating it is a pull request that changes the
  version and digests.
- herdr starts as `herdr --session lolipoper` with `HERDR_CONFIG_PATH` pointing at
  lolipoper's own `config.toml`:
  - `[terminal] default_shell` = lolipoper's shell wrapper (also dispatches `LOLIPOPER_PANE` directly to `lolipoper panel` without spawning a shell), and `new_cwd = "home"` is inserted when unset so new panes/tabs/workspaces start in `~` (existing user choices such as `"follow"` are preserved). The initial `herdr` process also starts with `current_dir` set to `$HOME` unless `--cwd <path>` is passed.
  - `[update] version_check = false` and `manifest_check = false` (the version is pinned).
  - `onboarding = false`: herdr's first-run setup offers to install agent integrations,
    which write to `~/.claude`, `~/.codex` and similar, so it is skipped.
  - `[[ui.tab_bar_right]]` runs `lolipoper status-line` to show the active key, remaining/used amount, and a persistent `^B ? help` hint across every tab, workspace, and zoomed pane.
  - `[keys]` migrates unset or colliding `help` to `prefix+shift+h` (`Ctrl+B H`) and `detach` to `prefix+d` (`Ctrl+B d`) while preserving non-conflicting user overrides, and `[[keys.command]]` binds `Ctrl+B ?` (guide & pane recovery popup), `Ctrl+B m` (model selector popup), `Ctrl+B i` (toggle/restore the right-side `lolipoper` panel, or restore a left shell pane if the panel is alone), and `Ctrl+B q` (quit confirmation popup that stops the isolated herdr server and deletes the saved session snapshot on `y`).
  - `lolipoper` waits for the child `herdr` process instead of `exec`, translating intentional stops (`state/intentional-stop`) to exit code 0 with a one-line receipt and printing a detach receipt on `Ctrl+B d`. External shells can also stop and clean up the session via `lolipoper stop` (or `s` in the launcher when a session is running).
  - herdr writes its own settings (theme and so on) back to this file, so lolipoper only
    sets these keys and keeps the rest.
- A single unified right-side pane (`lolipoper`, containing an exact-height Gateway status card above a searchable Models list) is kept in every tab and workspace (skipped automatically on narrow terminals): lolipoper links a local herdr plugin whose `startup`, `tab.created`, and `workspace.created` hooks call `lolipoper ensure-panel`, and `Ctrl+B i` / `ensure-panel` reconcile all tabs idempotently. A per-tab toggle-off is remembered until toggled back on so the plugin does not immediately reopen it.
- Running `lolipoper` from inside an active lolipoper herdr pane is refused to prevent nested self-attachment.
- herdr keeps its sessions (socket, logs, `session.json`) under `$XDG_CONFIG_HOME/herdr`
  and its state under `$XDG_STATE_HOME/herdr`. lolipoper sets both for herdr only
  (`<lolipoper dir>` and `<lolipoper dir>/state`), so the `lolipoper` session never shows
  up in the user's usual `herdr session list`. The shell wrapper puts the user's own
  values back (or unsets them) before starting the user's shell, so tools in panes see
  the original environment.
- `HERDR_*` variables are removed before starting herdr, so running lolipoper inside
  another herdr pane does not attach to that server.
- The shell wrapper starts the user's own shell as a login shell and puts a directory of
  per-CLI shims first in `PATH`. Because login/rc files often prepend to `PATH`, the
  wrapper re-applies the shim directory after the user's rc files run (zsh via `ZDOTDIR`,
  bash via `--rcfile`, fish via `--init-command`). The user's rc files are only sourced,
  never edited.

## Shims

Each shim is a tiny script that calls `lolipoper shim <cli> "$@"`. The shim finds the real
CLI on `PATH` (skipping the shim directory), reads the selected key right before starting
it, and passes it only to that process. The key is never exported into pane environments.
If the CLI is not installed, the shim prints the official install command and exits.

lolipoper copies its own binary to `~/.config/lolipoper/bin/` on every start, so shims keep
working after an `npx` cache is cleaned.

### Claude Code

- `ANTHROPIC_BASE_URL=https://ai-gateway.lolipop.jp`
- `ANTHROPIC_AUTH_TOKEN=<key>`
- `ANTHROPIC_API_KEY` is removed from the child environment. The gateway rejects requests
  that carry more than one auth header, so `apiKeyHelper` (which sends two) is not used.
- Model: passes `--model <id>` and sets `ANTHROPIC_MODEL`, `ANTHROPIC_SMALL_FAST_MODEL`,
  `ANTHROPIC_DEFAULT_HAIKU_MODEL`, `ANTHROPIC_DEFAULT_SONNET_MODEL`, and
  `ANTHROPIC_DEFAULT_OPUS_MODEL` to the single selected model ID (preserving any variable
  or `--model` flag explicitly set by the user).
- `CLAUDE_CODE_MAX_OUTPUT_TOKENS=8192`, unless the user already set it. Before each request
  the gateway reserves "input × price + max_tokens × output price" from the balance and
  returns 402 when that is short ([limits](https://ai-gateway.lolipop.jp/docs/api-reference/limits)).
  Claude Code's large default output limit, times its parallel requests, fails on a
  balance of a few hundred yen. To use another value, set the variable yourself.

### Codex CLI

Configured only with `-c` overrides on the command line; `~/.codex` is not written and
`codex login` is not used:

- `model_provider="lolipop"`
- `model_providers.lolipop` = `{ name, base_url = "https://ai-gateway.lolipop.jp/v1",
  wire_api = "responses", auth = { command = <lolipoper>, args = ["token"] } }`
- `features.apps=false`: always disables ChatGPT app connectors (`mcp__codex_apps__*`),
  which otherwise inject ~500 tools—exceeding Gemini's 512-tool limit (HTTP 400) and
  inflating Claude input past 500k tokens.
- `model_catalog_json`: generated on the fly from the installed Codex binary's own
  `codex debug models` output (copying the highest-priority entry and replacing `slug` and
  `display_name` with the chosen model ID), written to content-addressed `0600` files under
  `~/.config/lolipoper/codex/` and cached per Codex binary and model ID. Because `auth.command`
  triggers Codex to fetch `/models` and log refresh errors against the gateway's OpenAI-format
  response, supplying a local catalog stops those requests without bundling a version-fragile
  static schema; the probe runs with an isolated `CODEX_HOME`, stripped shim `PATH`, recursion
  guard, timeout, and output cap, and falls back to launching Codex without a catalog on any
  failure.

`auth.command` prints the key on stdout when Codex asks for it, so the key is not in any
environment variable.
- Model: passes `--model=<id>` with the gateway `/v1/models` ID directly (no prefix stripping
  or punctuation rewrite). When the active model is a Claude model (`claude-*` or
  `anthropic/*`), adds `-c web_search="disabled"` so the gateway's policy does not reject
  the request.

### pi

pi reads its config from an agent directory, which can be moved with
`PI_CODING_AGENT_DIR`. The shim points it at lolipoper's own directory, which holds a
`models.json` generated from `GET /v1/models`. `~/.pi` is not read or written, so model
changes made inside lolipoper (which pi saves to `settings.json`) stay inside lolipoper.
The provider (`lolipop`, `openai-completions` API) uses pi's `!command` form for
`apiKey` to call `lolipoper token`, and sets `compat.supportsStore = false`: pi sends
`store: false` by default, which the gateway rejects with `400 invalid_request`.
pi has no default model of its own here, so lolipoper writes `defaultModel` in
`settings.json` when it is missing or no longer served: the model picked for Claude Code,
else the first listed model. (`auto` is not used: it is not a text model in the list and
may route a coding agent to a small model.) Other choices made with `/model` are kept.

### dsh

[dsh](https://github.com/deepseek-ai/deepseek-harness) (DeepSeek Harness, npm
`@deepseek-ai/dsh`) has no in-terminal chat; it is used as `dsh web` (a local web UI) or
`dsh headless "<task>"`. Its home directory can be moved with `DSH_HOME`; the shim points it
at lolipoper's `dsh/`, so `~/.dsh` is not read or written. That also means sessions, skills
and the DeepSeek account login in `~/.dsh` are not visible inside lolipoper.
lolipoper writes `dsh/lolipoper.patch.yml` (JSON, which dsh reads as YAML) from
`GET /v1/models`: an `llm-pi-ai` provider `lolipop` (`openai-completions` API, `apiKeyEnv:
LOLIPOP_API_KEY`, `compat.maxTokensField: max_tokens`, `compat.supportsStore: false` as for
pi, every model with `maxTokens: 8192`; dsh otherwise sends `max_tokens: 128000`, which
small-context models reject) and
`agent-default-model` set to the active model (also when the gateway no longer lists it). dsh has no command form for keys, so the shim
reads the key and passes it as `LOLIPOP_API_KEY`, and does not pass the shell's
`DEEPSEEK_API_KEY` on to dsh. (A DeepSeek key saved later through the `dsh web` settings is
up to the user.)
The patch is rewritten for the saved active model under `dsh.lock`, from the fresh list on a
model-list fetch, otherwise from the list already in the patch, so a model pick and a list
refresh in different processes cannot roll each other back, and a missing models cache never
empties it. An unreadable patch is an error, not a silent no-op.
The shim passes the file as a `--patch` overlay, inserted right after the profile name
(`dsh web` is `dsh --profile web`; before the name dsh takes the profile as an app argument).
dsh stacks bundle layers, each profile's own `cordis.patch.yml`, the home
`$DSH_HOME/cordis.patch.yml`, then `--patch` overlays. The `dsh web` settings editor writes
only the profile or home patch (rewriting it as block YAML), never an overlay, so lolipoper's
file stays its own and the model chosen in lolipoper wins over a default picked in `dsh web`
(dsh reports settings an overlay decides as overridden). A model picked for one chat in
`dsh web` is kept per session. Overlays are re-read on every composition, so a running
`dsh web` is not restarted when the model changes.

## Gateway API

Base URL is fixed to `https://ai-gateway.lolipop.jp`. Only debug builds read
`LOLIPOPER_DEBUG_BASE_URL`, so the whole flow can be checked against a local mock.

- `GET /v1/key` — same shape as OpenRouter's `/api/v1/key`; amounts are in JPY.
  `data` has `label`, `limit`, `limit_remaining`, `limit_reset`, `include_byok_in_limit`,
  `budgets`, `effective_budget`, `usage`, `expires_at`.
- `GET /v1/models` — `{ object: "list", data: [{ id, object, created, owned_by,
  output_modality, byokRequired, zdr }] }`. The first entry is `auto`. lolipoper keeps
  only models with `output_modality == "text"` (this drops `auto`, image and other models).
  An answer with no usable model counts as a failure, so it never replaces a list that works;
  the same goes for an empty provider catalog.
- `GET /api/models` (no auth, not in the
  API reference) — `{ models: [{ name, providers, deployments: [{ provider, credentialMode,
  ... }] }], ... }`. lolipoper keeps, per model, the providers of `credentialMode: "platform"`
  deployments in catalog order (`project` is BYOK: without the project's own provider key the
  gateway answers 403, so those providers are never offered). Catalog names are full
  (`anthropic/claude-opus-5-5`); `/v1/models` lists Claude by short IDs, matched by adding
  `anthropic/`. If the catalog cannot be fetched or a model is not in it, nothing about
  providers is shown and the model is passed as before.

## Management API (optional)

A management token (`mgmt_<accountId>_g<gen>_<random>`) is completely optional and configured only from the outer launcher (`t`). When absent, all existing features run with zero extra UI or API calls.

- **Allowed endpoints only** (on `https://ai-gateway.lolipop.jp/console/v1`, same `platform-verifier` TLS / `max_redirects(0)` / 2 MiB limits):
  - `GET /accounts/{accountId}` (verify token, resolve organization display name)
  - `GET /accounts/{accountId}/projects` (list active projects)
  - `GET /accounts/{accountId}/projects/{projectId}/keys` (read `blocked`, budget, `nextBudgetResetAt`, and match saved keys by `remote_key_id` or unique `keyAlias`)
  - `GET /accounts/{accountId}/activity?start=YYYY-MM-DD&end=YYYY-MM-DD` (single JST month-to-date request aggregated into today/month totals per org and per project)
  - `POST /accounts/{accountId}/projects/{projectId}/keys` and `POST .../keys/provisioning/{operationId}/confirm` (issue and activate new API keys with client-generated UUID v4 `operationId`/`attemptId`, supporting `recovery: true` retry on timeout and `confirm` retry within 60 minutes)
- **No destructive operations**: `DELETE`, key revocation/blocking, and member/project/rule mutations are intentionally not implemented.
- **Credential isolation** — The management token uses a dedicated slot outside ordinary API-key lookup. On macOS the Keychain service is derived from the canonical configuration directory. Linux uses a private file inside that directory. The former unscoped macOS Keychain entry has no trustworthy directory association. To upgrade a configuration using that entry, re-enter its token with `t`, then remove the old entry separately in Keychain Access.
- **Management cache** — The launcher and the short-lived `mgmt-refresh` command read the token and write non-secret summaries to `mgmt-cache.json` (mode `0600`). The sidebar reads the cache and launches the command on `r` and every five minutes (±20% jitter) while open. Only one refresh runs per configuration directory. A 429 ends the current pass and backs off exponentially with jitter, using Retry-After as a minimum. Scheduled refreshes pause on 401/403. The launcher is exclusive per configuration directory. Registration, removal, and snapshot publication share a lock, and publication verifies the credential revision before writing. A partial key listing permits exact ID matching only.
- **Issuance controls and divergence from `designer-v4.md`** — Press `a` to paste an existing key and `n` to issue a new one. The expiry presets are 1, 7, 30, 90, 180 and 365 days. These direct controls and fixed presets keep the wizard short and remove the intermediate add-method dialog and custom day input shown in the original design.
- **Console browser opener (`o`)**: Opens the fixed origin `https://ai-gateway.lolipop.jp` (or `/accounts/<accountId>` / `/accounts/<accountId>/tokens` when a validated `accountId` is configured) directly without a shell (`/usr/bin/open` on macOS, `wslview` -> `explorer.exe` on WSL2, `xdg-open` on Linux), falling back to a copyable URL toast on failure.

## Models

lolipoper tracks a **single active model ID** (`models-state.json`) applied across all
four harnesses (`claude`, `codex`, `pi`, `dsh`). At launch lolipoper calls `GET /v1/models`
(filtering to `output_modality == "text"` and dropping unusable entries such as
`openai/gpt-oss-20b`). If the previous selection is still served it is kept; otherwise
`claude-opus-5-5` (or the closest `claude-*` model, else the first listed model) is chosen.
If listing models fails, the previous choice is kept.

### Refreshing without a restart

`r` in the right-side panel or in the `Ctrl+B m` popup fetches everything lolipoper reads from
the gateway again: the model list, which models take `verbosity`, and the provider catalog. In
the panel it also fetches the key status and starts `mgmt-refresh`. (Prices and context lengths
are not read by lolipoper at all.) The key was already used by the popup footer and the error
texts, so no new one was added. The panel names it at the right end of the `MODELS` rule, which
is drawn at every height (the footer is full at 34 columns, and `GUIDE` is dropped on short
panes); a spinner takes its place while a fetch runs.

- **Fetching is on a thread**, so the panel keeps taking keys. A fetch counts as running until
  the catalog and the access checks (see Providers) have ended too; `r` during a fetch waits for
  that one, and presses within five seconds of the last are ignored. After a 429 on any of them the
  panel asks for nothing until the wait is over (`Retry-After`, 1 to 15 minutes; 2 if absent), and
  `r` says how long that is. Fetches and waits are not shared between panels: one fetch is about
  15 small GETs, which does not justify coordinating processes.
- **The result is said only after `r`**, not after the panel's own polls: how many models came
  and went against the list on screen when `r` was pressed, and whether providers changed.
- **A failure keeps the list and the providers on screen** and every file, and shows the reason
  until a fetch succeeds. If only the catalog fails, the models are updated and provider choices
  are hidden (see Providers).
- **Every view shows the newest list**: panels also watch the modification times of
  `model-list.json`, `providers-cache.json` and `provider-access.json`, so a refresh in the popup, another panel, or
  the launcher (after `Ctrl+B d` and coming back, the old panel process is still there) shows
  within half a second.
- **One place decides what is saved**: a fetch carries its key ID and the time it began
  (`Fetch`). Under `dsh.lock`, which every writer of these files takes, `save_model_list` drops
  the list if another key is in use by now or a fetch that began later was already saved for the
  same key, and otherwise writes the pi files, the dsh patch and the caches for the active model
  saved at that moment. A time in the future (the clock was set back) is ignored.
  `save_providers` takes a catalog only if the list of the same fetch is the one saved last, so a
  list that could not be saved takes its catalog with it. The launcher saves its list, and the
  model it picks if the one in use is gone, the same way.
- **A list is shown only for its own key**: `model-list.json` holds the list, the models that
  take `verbosity` and the `Fetch` they came from, so no reader pairs one key with another's list.
  After a key switch the panel shows none until the new key's list arrives. The plain arrays
  0.6.1 reads (`models-cache.json`, `verbosity-models.json`) are written in the same save, so going
  back to it works while the gateway is down. They do not name their key: this version reads them
  only until `model-list.json` exists, and a key switch ends that too.
  `switch_key` takes the same lock, so the key never changes in the middle of a save. (The provider
  catalog is fetched without a key.)
- **"Refreshed" covers what was saved**: if a later fetch overtook this one, its list is shown, and
  the notice says only the list was refreshed unless that fetch's catalog is saved too, which is
  when `providers-cache.json` is newer than `model-list.json`.
- **All files or none**: before a save, the files it may write are read. One that exists but
  cannot be read stops the save, since it could not be put back. If a write fails, only the
  changed files are put back, and one that cannot be is named in the error.
- **Panels do not wait for the lock**: if another process holds it, the panel tries again in its
  next loop (80 ms) and keeps drawing and taking keys. A model picked meanwhile is applied when the
  lock is free, unless the key or the saved choice changed since the pick; `Esc` cancels it. The save itself runs in the panel's loop (about 25 ms for 200
  models on an Apple silicon SSD).
- **A model in use that is no longer listed is never swapped.** The panel and the popup warn
  until another model is picked, the pinned provider is left alone, and the dsh patch keeps the
  model as its default: dsh then stops with `UNKNOWN_MODEL`, as Claude Code, Codex and pi stop
  with the gateway's 404. (Starting lolipoper again still picks a served model, as above.)

How far a refresh reaches CLIs that are already running (checked with Claude Code 2.1.354,
Codex 0.177.4, pi 1.5.2, dsh 0.3.0-rc.4):

| CLI | New models can be picked | Why |
|---|---|---|
| pi | right away | `/model` reads `models.json` each time it opens |
| `dsh web` | right away, on the open page | overlays are re-read when the patch changes |
| Claude Code | after a restart | the model comes from `--model` and `ANTHROPIC_*` at start; `/model <id>` typed by hand works at once, but Claude Code saves it in `~/.claude/settings.json` |
| Codex | after a restart | `model_catalog_json` lists only the active model and is read at start |

For Claude Code and Codex the panel says to pick the model there, which leads to the restart
confirmation below. lolipoper never restarts a CLI without that confirmation.

### Providers

The gateway may serve one model through several providers. Prefixing the model ID with a
provider (`<provider>/<vendor>/<model>`, e.g. `vertex/anthropic/claude-opus-5-5`)
pins the request to it; without a prefix the gateway picks ("auto"). lolipoper never sends
`provider.only` in a body: none of the four harnesses can add body fields, but all of them
pass the model ID through, so the prefix is the one route that reaches all four. The
response header `X-AIGateway-Served-Provider` names the provider that served a request.

- **Default is auto**: nothing is prefixed, so the IDs sent are exactly the ones sent before
  providers existed.
- **One pair is remembered**: `models-state.json` gets `provider` next to `active`. Picking
  another model (or the model row itself) clears it. At launch the pair is kept only while
  the model is still served. When a fresh catalog no longer lists the pinned provider for the
  model, the panel falls back to auto and says so in a notice; this is judged under the lock on
  the pair saved then, so it never undoes a pick just made in another panel.
- **What the harnesses get** (`Models::routed`): the active ID, or with a provider
  `<provider>/<canonical id>`; short Claude IDs become `anthropic/<id>` first
  (`vertex/claude-haiku-5-5` is a 404). Claude Code gets it as `--model` and the
  `ANTHROPIC_*` model variables, Codex as `--model` and the `model_catalog_json` slug
  (`is_claude_model` also recognises `<provider>/anthropic/...`, so `web_search` stays off),
  pi and dsh as an extra entry right after the plain ID in `pi/models.json` and the dsh
  patch, set as the default. Entries with two or more `/` are lolipoper's own and are
  dropped when those lists are read back (gateway IDs have at most one).
- **Catalog fetch**: the panel fetches `/api/models` right after each successful
  `/v1/models` fetch (the model list is shown first, so a slow catalog never holds it back)
  and caches it in `providers-cache.json`, which only fills the panel until that fetch ends.
  A failed catalog fetch hides every provider choice; a saved pin still shows in GATEWAY
  and is still sent, and only a fresh catalog can drop it. When `/v1/models` itself fails, the
  catalog is not fetched and the providers on screen stay. The launch path does not fetch it
  (about 0.45 s more on every launch).
- **Which providers the key may use**: the catalog is public, so it also names providers the
  key may not use (the organization can turn them off in the console). A pin to one is answered
  with 404 `model_not_found`. After the catalog the panel asks `GET /v1/models/{id}/endpoints`
  with the key: a catalog provider missing from the answer is unavailable. No provider is ruled
  out by name in the source (0.7.2 did that to `deepinfra`, which some keys can use).
  - Only models that are in the key's list and have two or more providers in the catalog are
    asked about, at most four at a time. One provider's answer for one model is not carried over
    to another model: what a key may use can differ by model.
  - The marks come after the list and the catalog, so neither waits for them.
  - `provider-access.json` holds the providers that were asked about and denied, with the `Fetch`
    they came from, so one that the catalog gains later is not marked. It is read only for that key,
    and an older fetch never replaces a newer one. If it is missing, another key's or over 15
    minutes old, a panel fetches when it opens instead of waiting for its poll.
  - A pinned provider that turns out unavailable goes back to auto, like one gone from the catalog.
    If that cannot be written to every file, the denial is not saved either.
  - A pick is checked against the saved denials once more under the lock, so a panel that has not
    seen them yet cannot pin such a provider.
  - **Not known is not unavailable**: when a model cannot be checked (an error, an answer of
    another shape or with no endpoints, an older gateway, or no provider name in common with the
    catalog), its rows look and work as before and a pin stays. A 429, a rejected key or a lost
    connection stops the rest of that check. When the list or the catalog cannot be fetched, the
    saved denials are emptied too, so no panel goes on showing old marks.
- **A pick lands everywhere or nowhere**: `apply_models` keeps the bytes of
  `models-state.json`, `pi/models.json`, `pi/settings.json` and the dsh patch, and puts them
  back if any write fails, so Claude Code and Codex never move to a pair pi and dsh lack.

**Panel**: a model one provider serves shows that provider, muted, at the right of its row,
only when the full ID still fits. A model with two or more providers shows `自動` / `auto`
(`自動 (2社)` / `auto (2)`, counting the usable ones, where it fits)
there and its providers as child rows (`├ vertex`, `└ anthropic`) right under it. ↑↓ moves
through all rows and Enter applies the row: the model row means auto, a provider row pins
that provider. A provider the key may not use keeps its row, muted, with `利用不可` /
`unavailable` at the right (`不可` / `n/a` where that does not fit). Enter there changes nothing and
shows one line, `コンソールで許可` / `Allow in console`, until the next key; the footer's Enter label reads `不可` /
`n/a`. The `●` goes on the provider row when pinned. The footer's Enter label reads
`固定` / `pin` on a provider row and `自動` / `auto` on a model row that has a choice. Search
also matches provider names. GATEWAY gets a `経由` / `Via` row under the model (the
provider, `自動 (2社)`, or `vertex 固定`), drawn only when there is something to say; the
compact layout instead appends ` · <provider>` to the model line when pinned, and the
`Ctrl+B m` header reads `現在: <model> · <via>`. When the model list or the catalog changes,
the cursor stays on the same model and provider (on the model's row if the provider is gone).

When the user picks a new model inside herdr, lolipoper writes `models-state.json`,
`pi/settings.json` and `dsh/lolipoper.patch.yml`, then checks for running `claude` / `codex` / `pi` harnesses across
non-panel panes using `herdr api snapshot` / `herdr agent list` and `herdr pane process-info`.
If any interactive harness is running (matched strictly by foreground binary name/`argv0`/`argv[0]`,
never arbitrary command-line arguments), a confirmation modal lets the user restart checked panes
(idle harnesses checked by default; working unchecked; blocked/approval-waiting locked unchecked).
Before sending anything, lolipoper re-verifies the pane is not blocked and still runs the expected
harness, then exits without sending `Enter` (`Esc` → `Ctrl+U` → `Ctrl+C`×2 / `Ctrl+D`), polls
`herdr pane process-info` until every foreground process matches `shell_pid` (fail-closed; never
running a resume command on timeout), and runs `claude --continue`, `codex resume --last`, or
`pi --continue`.

## Key storage

- macOS: Keychain via `/usr/bin/security` (absolute path). When saving, the `add-generic-password`
  command (with the value hex-encoded via `-X`, without `-U`) is written to `/usr/bin/security -i`
  on stdin, so the value never appears in any `argv`, and temporary buffers are zeroized after use.
- Linux / WSL2: a `0600` file under `~/.config/lolipoper/keys/` (`0700` directory). Reading refuses
  key files whose permissions are broader than `0600`.
- Key IDs are 128-bit random hex (`k<32hex>` from `/dev/urandom`) and strictly validated
  (`^k[0-9a-f]{1,32}$`) at every storage entry point.
- No extra keyring dependency.

The non-secret list (key id, label) and the last used key live in
`~/.config/lolipoper/state.json` (mode `0600`, written atomically). All managed directories under
`~/.config/lolipoper/` are tightened to `0700` and managed executables to `0700`.

## Security & threat model

- **Directory & config isolation**: `LOLIPOPER_DIR` and `HOME` must be absolute paths (relative
  `XDG_CONFIG_HOME` is ignored per XDG spec; unset `HOME` fails instead of writing to CWD).
  `bin/shell` restores/unsets `XDG_CONFIG_HOME`, `XDG_STATE_HOME`, and `HERDR_CONFIG_PATH` before
  starting the user's shell, and installs lightweight prompt/`PATH` hooks so dynamic version
  managers (`mise`, `direnv`, `nvm`, `fnm`, `asdf`) cannot silently bypass shims.
- **Competing provider env stripping**: Shims strip external provider keys/routing variables
  (`ANTHROPIC_API_KEY`, `CLAUDE_CODE_USE_BEDROCK/VERTEX/FOUNDRY`, `OPENAI_API_KEY`,
  `GEMINI_API_KEY`, `OPENROUTER_API_KEY`, `DEEPSEEK_API_KEY`, etc.) from child CLI environments so agents cannot
  silently fall back to personal accounts.
- **Transport security**: Production builds enforce `https_only(true)`, `max_redirects(0)`,
  2 MiB response caps, and OS certificate store verification (`platform-verifier`, honoring
  corporate proxy root CAs and `SSL_CERT_FILE`). Debug `LOLIPOPER_DEBUG_BASE_URL` is restricted
  to loopback addresses only (`127.0.0.1`, `localhost`, `[::1]`), and `pi/models.json` `baseUrl` and `dsh/lolipoper.patch.yml` `baseURL`
  are verified/repaired on every launch.
- **Same-UID threat boundary (S-03 / S-17)**: `lolipoper token` refuses to print raw secrets to an
  interactive TTY, and pane shells never export API keys. However, Claude Code receives
  `ANTHROPIC_AUTH_TOKEN` in its process environment (because the gateway rejects duplicate auth
  headers sent by `apiKeyHelper`), and dsh receives `LOLIPOP_API_KEY` (it reads keys only from
  the environment); child commands spawned by either may inherit it, and
  any process running under the same OS user can invoke `lolipoper token` over a pipe or access
  user key storage. When running coding agents against untrusted repositories, always configure a
  spending limit and expiration date on the gateway API key.

## TUI & herdr panels

Full-screen, built with ratatui (`Table`, `List`, `LineGauge`, `Scrollbar`, rounded `Block` with padding, and real cursor positioning via `Frame::set_cursor_position`). Automatically detects Light / Dark terminal backgrounds via `terminal-light` (falling back to 16-color ANSI or monochrome when `NO_COLOR` is set). Locale follows `LC_ALL` -> `LC_MESSAGES` -> `LANG` (`ja*` -> Japanese, otherwise English).

1. **Single-screen launcher**: centered container (max 96 cols on wide terminals), header with tagline (and `● running` badge when the background herdr session is active, plus a 1-line org cost summary only when a management token is configured), `Table` key list (accent rail `▎ `, last-used dot `●`, Unicode-width truncation, balance/usage, blocked/next-reset indicators, expiry), rounded empty-state / add-key / management-token / API-key-issuance wizard / `?` details / delete-confirmation cards, `o` console launcher, and keycap-style footer.
2. **Unified right-side panel (`lolipoper`)**: top `GATEWAY` section pinned to exact content height (key label, `LineGauge` budget bar when limited, usage + next-reset date, expiry, optional cached project/org costs when a management token is configured, and the single active model) directly above a searchable `MODELS` `List` and a compact inline `GUIDE` section (with `o` console shortcut; auto-collapsed on narrow/short panes), plus inline `?` guide view and `q` quit confirmation modal. Never keeps raw keys in memory, never accesses the management token (reads `mgmt-cache.json` only), polls `/v1/key` at 60s ±20% jitter, pauses when detached, stops on 401/403, and backs off on errors while preserving stale data.
3. **Guide hub (`Ctrl+B ?`), quit confirmation (`Ctrl+B q`), and model selector (`Ctrl+B m`)**: `Ctrl+B ?` opens a no-double-border guide popup with 1-key actions (`i` restore panel, `n` new shell, `m` models, `o` console, `q` quit); `Ctrl+B q` opens a confirmation popup (`y` only; `Enter` never quits) showing active workspaces/panes/harnesses before stopping the isolated herdr server. Selecting a model applies it across `claude`, `codex`, `pi`, and `dsh` strictly inside `~/.config/lolipoper/` (`models-state.json`, `pi/settings.json`, and `dsh/lolipoper.patch.yml`), never touching `~/.claude`, `~/.codex`, `~/.pi`, or `~/.dsh`, and offers to safely restart and resume any running `claude` / `codex` / `pi`.

## Distribution

- Rust + ratatui.
- [dist](https://github.com/axodotdev/cargo-dist) builds an npm package (`lolipoper`) and a
  shell installer for macOS arm64/x64 and Linux arm64/x64 (both glibc and static musl, so
  older glibc distributions and Alpine/musl work as well; `herdr` Linux binaries are also
  statically linked).
- Pull requests run cross-target builds (`pr-run-mode = "upload"`) to catch platform
  breakage before release.
- release-please opens a release PR. Merging it creates a **draft** GitHub Release and its
  tag (`v<version>` from 0.2.0 onward via `include-component-in-tag: false`, with
  `force-tag-creation`), then starts `release.yml` with `workflow_dispatch` (a tag pushed
  with `GITHUB_TOKEN` does not start other workflows; `workflow_dispatch` does).
- dist (`dispatch-releases = true`, `create-release = false`, `allow-dirty = ["ci"]`)
  builds the artifacts, uploads them to that draft and publishes it, then runs
  `publish-npm.yml`, which verifies the tarball SHA-256 against `sha256.sum` and publishes
  the npm package with npm Trusted Publishing (OIDC + provenance, no npm token stored).
- Manual recovery commands:
  - If `release-please` fails to dispatch `release.yml` after creating a draft release:
    `gh workflow run release.yml --ref <TAG> -f tag=<TAG>`
  - If GitHub Release succeeded (`host`) but `publish-npm` failed:
    `gh workflow run release.yml --ref <TAG> -f tag=<TAG> -f npm_only=true`
    (runs through `release.yml` so the OIDC workflow claim matches npm Trusted Publishing).
- Both steps are off until the maintainer turns them on with repository variables:
  `RELEASE_ENABLED=true` (release-please) and `NPM_PUBLISH_ENABLED=true` (npm, after
  Trusted Publishing is configured for the package on npmjs.com).
- The shell installer puts `lolipoper` in `~/.local/bin` and, like other dist installers,
  adds that directory to `PATH` in shell profiles unless `LOLIPOPER_NO_MODIFY_PATH=1`.

## License

MIT.
