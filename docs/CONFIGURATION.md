# Configuration reference

`dst` keeps all of its state under `~/.dst`. Configuration is a single YAML
file that follows the DeepSeek Harness patch dialect: plain keys plus
`insert:` rows that shape individual tools.

## Where the file lives

| layer | path | notes |
| --- | --- | --- |
| system | `/etc/dst/config.yml` | optional, read first |
| user | `~/.dst/config.yml` | wins over the system layer; written by `/config` and `/login` |

`/config path` prints the user file. It is created with mode `600` because it
holds the credential.

## Annotated example

```yaml
model: deepseek-flash         # any model id the endpoint advertises
effort: high                  # auto | low | high | max
max_tokens: 4096

api:
  base: https://api.deepseek.com/v1
  key: sk-...                 # API key (mode 600); replaced by dsh_token after /login
  # dsh_token: ...            # DeepSeek Platform token -> x-dsh-auth-token
  retries: 2                  # transient-failure retries per request
  fallback_models: [deepseek-flash]

update:
  channel: nightly            # nightly (rolling main builds) | stable (vX.Y.Z releases) | manual

voice:
  tts_voice: stella           # stella | tide
  # base: https://host:port  # optional self-hosted OpenAI-compatible ASR endpoint
  # key: ...                 # bearer token for voice.base (config is written mode 600)
  # asr_model: ""           # optional `model` form field

tui:
  queued_default: true        # typing during a turn queues instead of interrupting
  auto_send_voice: true       # empty prompt: send on release; with text: insert as dictation
  hw_survey_done: false       # first run offered the hardware-info scan
  status_hw: true             # battery / network / proxy node on the status row (device only)
  notify_sound: "aplay -q /usr/share/APPLaunch/share/audio/launch-wizard-notification.wav"  # "" = silent
  language: en                # en | zh | es | ja | de | it
  mode: normal                # normal | creator

agent:
  max_steps: 0                # model requests per turn; 0 = unlimited (DSH default)
  subagents: true             # offer the `task` tool (model-spawned sub-agents)

goal:
  max_rounds: 256             # continuation rounds per goal; 0 = unlimited
  max_steps: 0                # steps inside one goal round; 0 = unlimited
  judge: true                 # model judges complete/blocked via update_goal

compaction:
  enabled: true
  threshold_tokens: 512000    # absolute pressure cap
  keep_messages: 2            # minimum trailing messages kept verbatim
  max_tokens: 8192            # output budget of the summary call
  # model: deepseek-flash     # optional separate summariser model

tools:
  call_timeout_ms: 60000      # default executor deadline

context:
  time: true                  # inject the attributed clock reading
  time_refresh_secs: 600      # 0 = inject on every step

skills:
  disabled: []                # skill names hidden from the catalog and the skill tool

sandbox:
  mode: auto                  # auto | strict | full
  judge_model: ""             # model for the auto-mode judge; empty = session model
  judge_max_tokens: 48        # verdict budget, minimum 8

# DSH-style patch rows: shape a tool's config or switch it off
insert:
  - id: speak
    name: speak
    disabled: true
  - id: search
    name: search
    config: { max_results: 5 }
```

## Key reference

### Top level

| key | default | meaning |
| --- | --- | --- |
| `model` | `deepseek-flash` | model id sent in every request |
| `effort` | `auto` | reasoning effort: `auto`, `low`, `high`, `max` |
| `max_tokens` | `4096` | output budget per request |

### `api`

| key | default | meaning |
| --- | --- | --- |
| `base` | `https://api.deepseek.com/v1` | OpenAI-compatible base URL; must be HTTPS |
| `key` | empty | API key, sent as `Authorization: Bearer` |
| `dsh_token` | empty | DeepSeek Platform token from `/login`, sent as `x-dsh-auth-token` |
| `retries` | `2` | retries per request on transient failures |
| `fallback_models` | empty | models tried in order when the primary keeps failing |

Setting `key` clears `dsh_token`, so the newer credential is never shadowed.

### `tui` and `voice`

| key | default | meaning |
| --- | --- | --- |
| `tui.queued_default` | `true` | queue input while a turn runs (`Shift+Enter` overtakes) |
| `tui.voice_latch` | `true` | Latched talk: hold Tab ~0.5 s to start, release and speak, tap Tab or Enter to stop (Esc cancels), up to 90 s. `false` = classic hold-to-talk (release stops, 30 s cap). The Cardputer launcher locks the screen on a 3 s Tab hold, so latched is the default. |
| `tui.auto_send_voice` | `true` | send on release when the prompt was empty; with text in the prompt the take is always inserted as dictation (no auto-send, no overwrite) |
| `tui.language` | `en` | UI language: `en`, `zh`, `es`, `ja`, `de`, `it` |
| `tui.mode` | `normal` | `normal` or `creator` (see `docs/CREATOR.md`) |
| `tui.tips_shown` | `false` | one-time first-run tips already shown |
| `tui.status_hw` | `true` | right-aligned `86%+ W JP-01` on the idle status row: battery (`+` = charging), `W`/`E`/`WE`/`--` for Wi-Fi/Ethernet up, and the proxy node mihomo is using (`127.0.0.1:9090`; omitted when unreachable). Polled in a background thread every 20 s; hidden when there is no battery/net info (Mac, desktop) |
| `tui.notify_sound` | `aplay -q /usr/share/APPLaunch/share/audio/launch-wizard-notification.wav` | shell command played when dst needs the user while it runs detached in the background (launcher app, `tools/cardputer/dst-app`): a turn finished and it is back at the prompt, an `ask_user` question, an approval prompt or a plan review opened. Only when `DST_DTACH_SOCK` is set and no dtach client is attached; started in its own process group with no output, failures logged to `~/.dst/logs/notify.log`. Empty string = silent. Only written to the file when it differs from the default |
| `tui.hw_survey_done` | `false` | first run offered to scan the hardware into the `hardware-info` skill (set once, either answer) |
| `voice.tts_voice` | `stella` | `stella` or `tide` |
| `voice.base` | empty | separate HTTPS speech endpoint. When set, push-to-talk ASR is enabled on any `api.base`: the take is uploaded as a 16 kHz mono s16 WAV (`file`) to `{voice.base}/v1/audio/transcriptions` (a trailing `/v1` on the base is tolerated); the reply is `{"text": ...}`. ASR only: the `speak` TTS tool stays official-API-only. Non-HTTPS is refused |
| `voice.key` | empty | bearer token sent as `Authorization: Bearer` to `voice.base` only (never the chat key, never logged, not shown by `/config`). Empty = no auth header |
| `voice.asr_model` | empty | optional `model` form field for the transcription request |

### `update`

| key | default | meaning |
| --- | --- | --- |
| `update.channel` | `manual` | This build ships through the CardputerZero AppStore, which handles updates, so the default is `manual`. `nightly` = rolling build replaced on every commit to `main` (SHA-256 compared against the running binary); `stable` = newest `vX.Y.Z` release (version compared). On startup dst checks the channel in the background and asks `[Y]es/[N]o` when a newer build exists; `/update` checks and installs on demand, `/update stable|nightly` switches the channel (saved here). `manual` skips the startup check entirely (`/update` still works) — use it for a locally built fork, which the upstream channel would otherwise offer to "update" back to upstream. Downloads are SHA-256 verified, the binary is replaced atomically in place and dst re-execs itself. |

### Budgets

| key | default | meaning |
| --- | --- | --- |
| `agent.max_steps` | `0` | steps per turn; `0` = unlimited |
| `agent.subagents` | `true` | register the `task` tool: the model may delegate self-contained work to an in-process sub-agent (fresh context, at most 30 rounds, one at a time); only its final report (≤ 8 KB) enters the conversation and its tokens count as side usage. `false` removes the tool and its prompt section |
| `goal.max_rounds` | `256` | goal continuation rounds; `0` = unlimited |
| `goal.max_steps` | `0` | steps per goal round; `0` = unlimited |
| `goal.judge` | `true` | model self-judges completion |
| `tools.call_timeout_ms` | `60000` | deadline for tools that declare none |
| `context.time` | `true` | inject the clock reading into the step context |
| `context.time_refresh_secs` | `600` | minimum gap between clock injections; `0` = every step |

### Compaction

| key | default | meaning |
| --- | --- | --- |
| `compaction.enabled` | `true` | automatic compaction at `agent/pre-step` |
| `compaction.threshold_tokens` | `512000` | absolute pressure cap; the window ratio and headroom still clamp it |
| `compaction.keep_messages` | `2` | minimum trailing messages kept verbatim |
| `compaction.max_tokens` | `8192` | output budget of the summary call |
| `compaction.model` | empty | summariser model; empty = the session model |

### Sandbox

| key | default | meaning |
| --- | --- | --- |
| `sandbox.mode` | `auto` | `auto`, `strict`, `full` |
| `sandbox.judge_model` | empty | model used to judge ambiguous calls; empty = session model |
| `sandbox.judge_max_tokens` | `48` | verdict budget, minimum 8 |

`sandbox.mode` also sets the starting permission mode (`Shift+Tab` cycles it
during a session):

| `sandbox.mode` | starting mode | calls no rule decides |
| --- | --- | --- |
| `auto` | `acceptEdits` | danger rules refuse; anything else unknown gets the short LLM judge |
| `strict` | `default` | the user is asked (`1 Yes` / `2 don't ask again` / `3 No + feedback`) |
| `full` | `bypass` | run (bypass is only in the `Shift+Tab` cycle in this mode) |

Read-only calls never prompt. In `default` mode workspace file edits ask
first (with a diff); in `acceptEdits` they run; in `plan` only read-only
tools run until the model's `exit_plan_mode` plan is approved.

### Permission rules (`settings.json`)

Rules live in `~/.dst/settings.json` (written by `/permissions`; other keys in
the file are kept) and, read-only, in `./.dst/settings.json` of the workspace:

```json
{
  "permissions": {
    "allow": ["bash(git status:*)", "bash(ls:*)", "edit_file(/home/pi/proj/**)"],
    "ask":   ["bash(git push:*)"],
    "deny":  ["fetch(domain:example.com)", "bash(rm -rf:*)"],
    "defaultMode": "acceptEdits"
  }
}
```

| rule | matches |
| --- | --- |
| `bash(git status:*)` | a command whose words start with `git status` (`git statusx` does not match) |
| `bash(make test)` | exactly that command; `*` anywhere is a wildcard |
| `edit_file(/home/pi/proj/**)` | `write_file`/`edit_file` on paths under the glob (`**` crosses directories, `*` and `?` stay within one; `~/` works) |
| `read_file(./docs)` | a path or anything below it (relative paths are against the workspace) |
| `fetch(domain:github.com)` | URLs on that host or its subdomains |
| `bash`, `mcp__server` | every call of the tool / of that MCP server |

Order: **deny wins**, then ask, then allow. A compound shell line
(`a && b`, `a | b`) is denied or asked if any segment matches, and allowed
only when every segment is allowed by a rule or is read-only; `$(...)` and
backticks never match an allow rule. Tool names accept Claude Code spellings
(`Bash`, `Edit`, `Write`, `Read`, `WebFetch`). `defaultMode` (`default`,
`acceptEdits`, `plan`, `bypassPermissions`) overrides the starting mode;
"don't ask again" answers are session rules until `/permissions` saves them.

### Device hardware tools

Registered only when the hardware is present, so a Mac or desktop never sees
them (`dst --tools` shows what this machine got). No configuration; files used:

| tool | needs | permission class |
| --- | --- | --- |
| `device_status` | Linux `/proc` + sysfs (battery, `ip`, `nmcli`, mihomo REST on `127.0.0.1:9090` all optional) | safe, read-only |
| `imu` | an IIO device with `in_accel_*_raw` (BMI270) | safe, read-only; the step counter is reported only when `in_steps_en` is already on or writable without root |
| `camera_capture` | `rpicam-still` (or `libcamera-still`) | safe when it only writes one JPEG into `~/.dst/tmp/camera-<ms>.jpg` (newest 6 kept); with `look: true` the photo is uploaded to the model, so it goes through the permission gate (asks in `default`, judge in `auto`; allow for good with the rule `camera_capture`). Always rotated 180° for the Cardputer Zero's sensor mounting; `ev` (−4..4) and `metering` (`centre`/`spot`/`average`) help with backlight |
| `ir` | `ir-ctl` and a lirc receiver (`gpio_ir_recv`) and/or transmitter (`gpio-ir-tx`) under `/sys/class/rc` | `receive`/`list`/`save` safe; `send` is not safe: `auto` mode asks the judge (which treats device control as unsafe, so the model escalates with `request_user_approval` and you get the pop-up), `strict` always asks, `full` runs it |

Learned IR codes live in `~/.dst/ir-codes.json` (`{"tv power": "nec:0x00ff"}`;
raw captures are stored as `raw:+9000 -4500 ...`). The last received code is
kept in `~/.dst/tmp/ir-last.txt` so `ir save` with only a name stores it.

## Patch rows (`insert:`)

DSH composes plugin lists as rows of `{ id, name, config, disabled }`. dst uses
the same shape to target a tool by `name`:

```yaml
insert:
  - id: speak          # unique row id
    name: speak        # tool to patch
    disabled: true     # removed from the registry and from the prompt
  - id: my-search
    name: search
    config:            # arbitrary per-tool config, handed to the tool
      max_results: 5
```

## Home layout (`~/.dst`)

```
~/.dst/
  config.yml     settings + credential (mode 600)
  sessions/      resumable conversation logs (<timestamp>.json, title inside)
  checkpoints/   turn checkpoints for /rewind
  skills/        skill packages: <name>/SKILL.md, optional meta.json, .history/vN.md
  mcp.json       MCP server definitions
  jobs.json      cron and file-watch jobs
  usage.json     cumulative token totals for /usage
  history        input history (mode 600)
  cache/         transient audio and scratch files
  logs/          voice.log, mcp.log
  tmp/           per-run temporary files, app_test logs, saved tool output, camera JPEGs
  ir-codes.json  learned IR codes (`ir save` / `ir receive name=...`)
```

## Endpoint capabilities

The DeepSeek official API exposes speech (`/v1/tools/asr`, `/v1/tools/tts`) and
the server-side web tools (`search`, `fetch`, `ocr`). On any other base URL those
tools are removed from the registry, the model is told they are unavailable,
and the `/config` wizard warns before you switch. Exception: setting
`voice.base` re-enables push-to-talk ASR (only) through that endpoint; `speak`
and the web tools remain gated on the official API, and the system prompt tells
the model that text-to-speech is unavailable while voice input works.
`dst --tools` prints the effective set and the capability decision (`speech`
is ASR or TTS; `asr`/`tts` break it down):

```text
$ dst --tools
base=https://api.deepseek.com/v1
official=true
web_tools=true speech=true asr=true tts=true
mode=normal
tools=artifact,bash,create_goal,...
```

## Environment and test hooks

Self-update hooks: `DST_NO_UPDATE_CHECK=1` disables the startup check;
`DST_UPDATE_BASE` points the updater at another mirror (tests); `DST_UPDATE_FORCE=1`
enables `/update` in developer builds (which default to "update disabled").

These exist for the simulator and the live walkthrough. None is set on the
device:

| variable | used by |
| --- | --- |
| `DST_MOCK_SPEECH=1` | fakes the recorder/ASR and logs TTS instead of playing |
| `DST_MOCK_ASR_TEXT` | transcript returned by the fake ASR |
| `DST_MOCK_TTS_MS` | fake TTS playback duration |
| `DST_BIN` | binary under test for `tools/sim`; binary started by `tools/cardputer/dst-app` |
| `DST_DTACH_SOCK` | set by `dst-app`: the dtach socket dst runs under (enables `tui.notify_sound`) |
| `DST_LIVE_BASE`, `DST_LIVE_MODEL` | endpoint for `tools/sim/run_live.py` |

## Deployment variables (host side)

`tools/deploy/deploy.sh` cross-compiles on the host and pushes the binary over
SSH; nothing is built on the device (a release build on the 446 MB box gets
OOM-killed).

| variable | default | meaning |
| --- | --- | --- |
| `DST_SSH_KEY` | empty | SSH private key (`IdentitiesOnly`) |
| `DST_SSH_PASSWORD` | empty | password auth via `sshpass`; also piped to remote `sudo -S` |
| `DST_BUILD_ONLY=1` | `0` | cross-compile + verify the ELF, never SSH (same as `--build-only`) |
| `DST_NO_RESTART=1` | `0` | install the binary but leave `cpzterm.service` running (same as `--no-restart`) |
| `DST_CARGO_TARGET_DIR` | `/tmp/aarch64-zbuild` | cargo target dir for the cross build |
| `DST_ZIG_CC` | `/tmp/zigcc/zig-cc` | zig linker wrapper for `aarch64-unknown-linux-gnu` |
| `DST_JOBS` | `1` | cargo jobs (LTO + one codegen unit is serial anyway) |
| `DST_REMOTE_TMP` | `/tmp/dst.new` | upload path on the device |
| `DST_REMOTE_BIN` | `/usr/local/bin/dst` | install path on the device |
| `DST_SERVICE` | `cpzterm.service` | systemd unit restarted after install |
| `DST_RESTART_WAIT` | `10` | seconds to wait for the unit to become active |
