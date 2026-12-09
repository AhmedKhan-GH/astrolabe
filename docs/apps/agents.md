---
kind: reference
---

# Agents

Agents tracks provider quota windows, credit balances, account sign-in states, local Ollama models, live agent activity, and Keychain API keys inside Astrolabe.

![Agents Panel](../assets/agents-panel.png)

The Agents panel displays the command bar, sidebar navigation, `Account Limits`, `Accounts`, `Ollama`, and the status bar.

## Commands

The Agents panel uses the shared shell with a three-pane overview and an `Activity` view. `Account Limits` (`⌘1`) sits on the top left and shows a `<read> OF 13` count. `Accounts` (`⌘2`) sits on the top right and shows a `<signed_in> SIGNED IN` count. `Ollama` (`⌘3`) spans the bottom and shows installed and loaded model counts.

Sidebar items under `Sections` focus any overview pane or switch to `Activity` (`⌘4`). Under `Credentials`, `Stored Keys` opens the `Settings` modal. When `Activity` is active, `Show Finished` toggles completed session agents in memory, and `Watched Files` opens the `Watched Coordination Files` modal.

| Area | Control | Action |
|---|---|---|
| Command Bar | `Check Now` | Wake active live sources whose last check occurred at least 30 seconds ago. |
| Command Bar | `Show Finished` | Toggle `Finished` and `Died` session agents on the `Activity` map in memory. |
| Command Bar | `Watched Files` | Open the `Watched Coordination Files` modal when `Activity` is active. |
| Sidebar Rail | `Account Limits`, `Accounts`, `Ollama Models` | Focus the target pane and show OK, signed-in, or installed counts. |
| Sidebar Rail | `Activity` (`⌘4`) | Switch the workspace to the three-pane `Activity` view. |
| Sidebar Rail | `Stored Keys` | Open the `Settings` modal and show the stored key count. |
| Pane Header | `Account Limits` (`⌘1`), `Accounts` (`⌘2`), `Ollama` (`⌘3`) | Focus any tiled pane and inspect live counts. |
| Status Bar | `CHECKING LIMITS` or `LIMITS CHECKED` | Show active poll state or elapsed time after the newest check. |
| Status Bar | `MEMORY <free>% FREE` | Show free memory percentage on macOS in normal, amber (15% to 29%), or red (below 15%) tone. |
| Status Bar | `PROBE FOLDER NOT EMPTY` | Warn when CLI probes leave unexpected files in the probe folder. |
| Status Bar | `Settings` | Open the `Settings` modal for optional provider keys. |

## Provider Limits

The `Account Limits` pane lists all 13 non-Ollama providers in fixed `Provider::ALL` order. Each row shows a bundled logo or installed app icon, provider name, plan tier, usage windows or balances, and reset times. Absent credentials, uninstalled tools, or failed checks never display a zero-percent bar. Instead, the row shows status text beside the provider name, and pointer hover displays the full source note.

Each live provider runs on a dedicated background thread with a fixed poll interval. Pseudo-terminal probes run inside an empty probe folder and spend zero model tokens. Hosted API readers send credentials only to fixed official endpoints without HTTP redirects.

When a pseudo-terminal probe detects a signed-out screen or login prompt, it sends zero keys and ends its process group immediately. The probe then reports `Sign In Needed`, which appears as `Sign in needed` in `Account Limits`. Pseudo-terminal probes send `Enter` only for the Antigravity trust prompt on the empty probe folder. Timeouts and unrecognized startup screens also end the process group immediately without key input. While a provider shows `Sign In Needed`, Astrolabe stops its background probe until the user clicks `Sign In`. When the Terminal session closes, Astrolabe runs a fresh check and resumes periodic probes if the account is signed in.

| Provider | Source | Interval | Reported Data |
|---|---|---|---|
| `Claude` | Claude Code `/usage` in PTY (`--safe-mode`) | `120 s` | Plan tier, 5-hour and weekly windows, model-scoped windows. |
| `Codex` | Session files under `~/.codex/sessions` | `30 s` | Plan tier, primary 5-hour and secondary weekly windows. |
| `Kimi` | Kimi Code CLI `/usage` in PTY | `120 s` | Plan tier, 5-hour, weekly, or monthly windows. |
| `GLM / ZCode` | Z.ai quota API or ZCode sign-in | `120 s` | Plan tier, 5-hour and weekly windows, monthly tools count. |
| `Gemini` | Antigravity CLI (`agy`) `/usage` in PTY | `120 s` | Plan tier, scoped 5-hour and weekly windows (`Claude/GPT`, `Gemini`). |
| `Grok` | Grok CLI detection and sign-in check | `600 s` | Setup or unavailable status only. |
| `Meta / Muse` | Meta Muse Code CLI detection | `600 s` | Setup or unavailable status only. |
| `Qwen` | Qwen Code CLI detection | `600 s` | Setup or unavailable status only. |
| `Mistral` | Mistral budget API (Keychain, env, or `~/.vibe/.env`) | `120 s` | Plan tier and `Monthly · Vibe Code` budget usage. |
| `MiniMax` | MiniMax international Token Plan API | `120 s` | 5-hour or daily and weekly windows, scoped by model. |
| `DeepSeek` | DeepSeek account balance API | `120 s` | Explicit `USD` and `CNY` credit balances without bars. |
| `Xiaomi / MiMo` | Regional MiMo Token Plan API | `120 s` | Plan tier and credit allowance (`used/total credits`). |
| `Tencent / CodeBuddy` | CodeBuddy CLI or app detection | `600 s` | Setup or unavailable status only. |

## Usage and Resets

Model usage windows draw square bars with a right-aligned percentage and semantic colors from [UI Principles](../interface/ui-principles.md). Percentages below 10% keep one decimal digit when fractional, while all other values round to whole numbers. When a window passes its recorded reset timestamp before the next poll, the bar drops to `0%`.

Currency balances differ from quota windows because credit accounts carry no fixed denominator. DeepSeek renders one `Available Credit` row per currency (`USD` or `CNY`) with the exact balance and no progress bar. Positive balances appear in parchment, while zero balances switch to amber.

The `Resets` column shows relative countdowns beside local wall-clock times, such as `in 2 h 15 min Today 5:21 AM`. Expired windows display `Reset Since Reading`, while balance rows and fixed-term plans display `—`.

| Indicator | Threshold or Rule | Visual Tone |
|---|---|---|
| Normal Quota Bar | Used percentage below `70%` | `OK` (green). |
| Caution Quota Bar | Used percentage from `70%` to `89%` | `WARN` (amber). |
| Critical Quota Bar | Used percentage at or above `90%` | `ERROR` (red). |
| Tool Window Bar | Window name contains ` tools` (excluded from peak usage) | `Neutral` (secondary gray). |
| Currency Balance | Positive credit amount with no bar | `Parchment` text, `WARN` at `0.00`. |
| Reset Countdown | Future timestamp (`now`, `in M min`, `in H h M min`, `in D d H h`) | Secondary countdown with faint local clock. |

## Accounts

The `Accounts` pane lists all 13 non-Ollama providers in `Provider::ALL` order across four columns: `Provider`, `State`, `Checked`, and `Action`. Each row displays the provider icon, name, square status chip, last check time, and `Sign In` button. Status chips use mineral kit tones: `Signed In` (`OK`), `Sign In Needed` (`WARN`), `Not Installed` (`Neutral`), and `Unknown` (`INFO`). `Checked` shows the relative time of the last check, or `—` when no check timestamp exists. The `Sign In` button is active when the provider CLI is present, and pointer hover displays its login command. When the CLI is absent, the button stays disabled with `CLI not installed`, while `DeepSeek` displays `API key in Settings`.

When the user clicks `Sign In`, Astrolabe opens `Terminal.app` with the CLI login command for that provider. Astrolabe writes a private launch script under its application support folder and never writes to `/tmp`. Astrolabe never reads, stores, or passes credentials for CLI sign-in. While a provider shows `Sign In Needed`, Astrolabe stops its background probe until the user clicks `Sign In`. When the Terminal login command exits or the window closes, Astrolabe removes the launch files and checks the provider again. When that check finds the account signed in, Astrolabe resumes periodic quota checks.

| Provider | CLI | Login Command |
|---|---|---|
| `Claude` | `claude` | `claude auth login` |
| `Codex` | `codex` | `codex login` |
| `Kimi` | `kimi` | `kimi login` |
| `GLM / ZCode` | `zcode` | `zcode login zai` |
| `Gemini` | `agy` (fallback `gemini`) | `agy acp --login` (`gemini` when only Gemini CLI is installed) |
| `Grok` | `grok` | `grok login` |
| `Meta / Muse` | `muse` | `muse login` |
| `Qwen` | `qwen` | `qwen` (then `/auth` in the CLI) |
| `Mistral` | `vibe` | `vibe --setup` |
| `MiniMax` | `mcode` | `mcode login` |
| `DeepSeek` | None | API key in `Settings` (no CLI login command) |
| `Xiaomi / MiMo` | `mimo` | `mimo auth login` |
| `Tencent / CodeBuddy` | `codebuddy` | `codebuddy` (then `/login` in the CLI) |

## Fields

The `Ollama` pane polls `http://127.0.0.1:11434` every 5 seconds through `/api/ps` and `/api/tags`. It also queries `/api/show` one time per model to compute KV cache bytes per token in 16-bit precision from attention metadata. The top `Model Memory` band shows loaded memory against physical RAM beside a 10-minute sparkline of up to 121 samples. Failed polls record empty samples, and sleep gaps over three poll intervals break the sparkline rather than bridge absent samples.

Installed models appear in a sorted table with loaded models first and alphabetical order within each group. Pointer hover shows family, parameter count, quantization, GPU footprint, KV cache estimate, unload countdown, and session peak memory. Large contexts or KV caches highlight both `Context` and `KV Est.` cells. Amber starts at `65,536` tokens or `8.0 GB`, and red starts at `131,072` tokens or `16.0 GB`.

| Column | Unit or Format | Meaning |
|---|---|---|
| `Model` | Model tag | Installed or loaded model name with Ollama icon. |
| `Size` | `GB` | Model weight file size on disk from `/api/tags`. |
| `Memory` | `GB` or `Not loaded` | Resident memory reported by Ollama `/api/ps`. |
| `GPU` | `GB` or `—` | Resident VRAM portion, capped at `Memory`. |
| `Context` | Token count | Active context length, colored by alert threshold. |
| `KV Est.` | `GB` | Estimated 16-bit KV cache (`kv_per_token * context`), colored by threshold. |
| `Loaded Time` | `s`, `min`, or `h min` | Cumulative observed session residency without failed polls or sleep gaps. |
| `Last Seen` | `Now` or relative age | Green `Now` while loaded, or elapsed age after the last observed load. |

## Agent Activity

![Agent Activity](../assets/agent-activity.png)

The `Activity` view displays `Spawn Tree`, `Message Flow`, and `Live Feed` in three proportional panes.

`Activity` observes local Codex, Gemini (`agy`), Claude Code, and Claude subagent processes in memory without a daemon or database. Observation stays strictly read-only because Astrolabe never writes to or signals any local agent process or session file. By default, the live map shows only active `Running` agents and dims exited parents at `0.5` opacity while their children run. When an agent exits, it shows `Finished` or `Died` for `5 s` and then fades out over `300 ms`. `Show Finished` restores completed agents of the current session in memory without persistence. When session evidence is absent or ambiguous, Astrolabe marks the agent `Unlinked` and never guesses a transcript.

`Message Flow` in the middle draws directed edges and packets only between agents that appear on the map. A packet moves from sender to receiver along an edge when a spawn prompt or watched-file message occurs. `Live Feed` on the right shows link status, token totals, and chronological prompts, tool calls, results, and replies for the selected agent. If the selected agent finishes and fades off the map, `Live Feed` stays pinned to that agent until the selection changes. Selection links all three panes together, and bronze marks only focus and active selection.

Users configure watched coordination paths through `Watched Files` to open the `Watched Coordination Files` modal. Live mode saves only that path list in `~/Library/Application Support/Astrolabe/agents/activity.toml`, while `--demo` mode keeps the list in memory. Astrolabe keeps all process records, feed items, and message records strictly in memory and drops them on exit. [Agent Activity](../architecture/agent-activity.md) describes the process watcher, transcript readers, session linker, and data shapes in detail.

## Keychain Settings

The API Key Settings modal manages optional credentials for five hosted providers. Astrolabe stores keys only under the `Astrolabe` service in the macOS login Keychain. When a key is absent under `Astrolabe`, Astrolabe imports a standalone agent key once into `Astrolabe` if one is present. Astrolabe leaves the earlier Keychain item unchanged. Each provider worker caches its first Keychain read in private memory. As a result, periodic polls do not cause repeated macOS access prompts.

The modal displays a `Key Stored` or `No Key` chip and masks characters in a password field. Any provider change or modal close clears unsaved input. `Save` commits a non-empty key, `Remove` deletes the stored entry, and `Close` exits without changes. Every explicit save or removal increments a cache revision and discards stale poll results.

| Provider | Keychain Account | Override Scope | Extra Field |
|---|---|---|---|
| `GLM / ZCode` | `glm-coding-plan` | Overrides ZCode sign-in credentials | None. |
| `Mistral` | `mistral-api` | Overrides `MISTRAL_API_KEY` and `~/.vibe/.env` | None. |
| `MiniMax` | `minimax-api` | Overrides international `MINIMAX_API_KEY` | None. |
| `DeepSeek` | `deepseek-api` | Overrides `DEEPSEEK_API_KEY` | None. |
| `Xiaomi / MiMo` | `xiaomi-token-plan` | Overrides MiMo Code auth (`tp-` key) | `Region` (`China`, `Europe`, `Singapore`). |

Xiaomi / MiMo stores the selected region and API key together as one Keychain JSON record. Thus a regional key always routes to its chosen gateway.

When no Z.ai Coding Plan key is stored, Astrolabe reads the encrypted ZCode sign-in at most once per launch and keeps it in memory. A stored Z.ai Coding Plan key in Settings always takes precedence and skips ZCode Keychain access.

When Astrolabe starts with an ad-hoc signature, a one-time `Bundle Signing` dialog explains why macOS repeats Keychain prompts after rebuilds. The dialog lists valid identities from `security find-identity -v -p codesigning`, or shows the Xcode certificate steps (`Settings`, `Accounts`, `Manage Certificates`) when none exist. After a selection, Astrolabe signs its bundle with `codesign --options runtime`, saves the identity in `~/Library/Application Support/Astrolabe/signing.toml`, and offers a relaunch. Users can reopen `Bundle Signing` at any time from `Settings`, and Astrolabe never creates or imports certificates.

## Demo Mode

Start Astrolabe with `--demo --panel agents` to open the Agents panel directly with deterministic fixture data. Demo mode can also start from `astrolabe --demo` after a click on `Agents` in the sidebar.

```bash
astrolabe --demo --panel agents
```

Demo mode loads all 13 providers at a fixed timestamp through `Engine::fixed`. Nine providers show `Ok` limits and `Signed In` accounts across green, amber, red, and neutral bars plus DeepSeek `USD` and `CNY` credit rows. The four non-`Ok` rows cover `SignInNeeded` (`Grok`), `NotInstalled` (`Meta / Muse`, `Tencent / CodeBuddy`), and `Unknown` (`Qwen`, with `Unavailable` limit status). Thus all four account states (`Signed In`, `Sign In Needed`, `Not Installed`, and `Unknown`) appear in `Accounts` with a `9 SIGNED IN` count.

The Ollama pane holds four synthetic models with two loaded, a red `131,072` context highlight, and a 10-minute sparkline with one gap. Demo mode runs zero CLI probes, network calls, or Keychain reads. `Sign In` clicks stay in memory without a `Terminal.app` launch, and `Settings` actions update only in-memory state.

In `--demo` mode, `Activity` loads deterministic synthetic processes, feeds, and an in-flight coordination packet without local process or file access. `Watched Files` edits update only in-memory paths and never touch `~/Library/Application Support/Astrolabe/agents/activity.toml`.
