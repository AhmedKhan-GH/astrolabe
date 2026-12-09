---
kind: concept
---

# Agent Activity

Agent Activity provides a live, read-only view of local coding agents in Astrolabe on macOS. It observes active processes, parent-child spawn trees, session transcripts, and inter-agent messages in memory without a daemon or database.

```mermaid
flowchart LR
    proc[macOS kqueue and sysinfo] -->|spawns and exits| engine[Activity Tracker]
    files[Transcripts and Watched Files] -->|notify and byte offsets| engine
    fds[libproc Open Files] -->|session paths| engine
    engine -->|immutable snapshot| view[Agents Activity View]
```

Live observation data flow from macOS kernel events, file descriptors, and local transcripts into the Agents workspace.

## Observation Sources

Agent Activity tracks three local CLI coding agents: Codex, Gemini through `agy`, and Claude Code. All observation stays strictly read-only. Astrolabe never writes to, signals, wraps, or injects data into any observed agent process or session file. It also performs zero network requests for activity observation.

Each supported agent exposes process metadata through the macOS kernel and writes structured JSON lines to local files. Background readers combine kernel process events with incremental file tails to keep an up-to-date snapshot in memory.

| Agent | Command Match | Transcript Location | Link Signal |
|---|---|---|---|
| `Codex` | `codex exec` (`-m <model>`) | `~/.codex/sessions/**/rollout-*.jsonl` | Working folder and start time |
| `Gemini` | `agy` (`--model <model>`) | Standard output `stream-json` file | Open write file descriptors via `libproc` |
| `Claude Code` | `claude` | `~/.claude/projects/<folder>/<session>.jsonl` | Open files via `libproc` and `~/.claude/sessions/<pid>.json` |
| `Claude Subagent` | Parent `Agent` or `Task` call | `$TMPDIR/claude-<uid>/.../tasks/*.output` | Spawn call `agentId` and `outputFile` in parent transcript |

## Process Watcher

A dedicated background thread tracks process creation, execution, and termination on macOS. At startup, the watcher captures an initial process table snapshot through `sysinfo` for the active user ID. It records process IDs, parent process IDs, executable paths, command arguments, working folders, and start timestamps.

The watcher attaches a `kqueue` `EVFILT_PROC` filter with `NOTE_EXIT`, `NOTE_FORK`, `NOTE_EXEC`, and `NOTE_EXITSTATUS` to each user process. When `NOTE_FORK` arrives, the watcher inspects new process IDs, registers `EVFILT_PROC` on them, and records their initial parent IDs. Thus the spawn tree preserves the true parent even if an intermediate shell exits and reparents a child to `launchd`.

When `NOTE_EXEC` arrives, `sysinfo` refreshes the command arguments of that process ID. The classifier matches `codex exec` (with `-m` or `--model`), `agy` (with `--model`), and `claude`. It excludes multi-call search helpers, internal RPC daemons, login commands, and Astrolabe quota probes that execute inside the isolated probe folder.

The watcher builds the hierarchical spawn tree by traversal of the recorded parent ID map to the nearest ancestor agent. While a process exists, its state stays `Running`. When `NOTE_EXIT` arrives, `NOTE_EXITSTATUS` distinguishes clean exit code zero (`Finished`) from a non-zero status or signal termination (`Died`).

## Transcript Readers

File readers watch transcript folders and active output files through `notify` filesystem events. Each tracked file maintains an explicit byte offset in memory. On initial attachment to an existing file above `TAIL`, the reader parses line zero plus whole lines from the final `TAIL` bytes. When `notify` reports a write, the reader seeks to the saved offset and reads through the last newline byte. Partial lines at the end of a file stay unconsumed until the writer flushes a newline. If a file truncates below the saved offset, the reader resets the offset to zero.

The Codex reader extends `astrolabe_engines::agents::limits::codex` to parse full `rollout-*.jsonl` streams alongside quota windows. It extracts `session_meta` working folders and timestamps, `turn_context` models, user prompts, assistant replies, tool calls, tool outputs, and `token_count` totals.

The `agy` reader parses `stream-json` events from the standard output file of each linked `agy` process. It reads `init` metadata (`conversation_id`, `model`, `cwd`), `step_update` tool activations and results, and `result` responses with token totals.

The Claude Code reader tails project session files under `~/.claude/projects/<folder>/<session>.jsonl`. It also tails subagent task transcripts under `$TMPDIR/claude-<uid>/.../tasks/*.output` and `/private/tmp/claude-<uid>/.../tasks/*.output`. It extracts user prompts, assistant text blocks, `tool_use` inputs, `tool_result` outputs, and message token usage deduplicated by message ID.

## Session Linking

The session linker connects each observed agent process to at most one transcript file. When evidence is absent or ambiguous, Astrolabe marks the agent `Unlinked` and never guesses a transcript.

For `agy`, the linker queries `libproc` (`proc_pidinfo` with `PROC_PIDLISTFDS` and `proc_pidfdinfo` with `PROC_PIDFDVNODEPATHINFO`). It collects regular files opened for write access outside `~/.gemini/antigravity-cli/` internal runtime directories. When `agy` opens a presence lock or conversation database, the linker also verifies the `conversation_id` against the transcript `init` record. A unique candidate file produces a `Linked` state, while terminal attachments or ambiguous candidates remain `Unlinked`. If a reparented background child links to a file that uniquely one older agent targeted by shell output redirection, it records that parent edge.

For Claude Code processes, the linker first inspects open regular file descriptors via `libproc` for a single active transcript. If the process closes descriptors between appends, the linker reads `~/.claude/sessions/<pid>.json` and checks the recorded process ID and start time. It then encodes the working folder name and resolves `~/.claude/projects/<folder>/<sessionId>.jsonl`. For Claude subagents, the linker pairs `Agent` or `Task` `tool_use` blocks with `toolUseResult` `agentId` and shallow `tasks/*.output` paths without `scratchpad` traversal.

For Codex, the linker matches the canonical working folder (`-C` flag or process `cwd`) against `session_meta.payload.cwd`. It requires `session_meta.payload.timestamp` to fall within one POSIX second before process start and `MIN_GAP` (`30 s`) after start. If exactly one process and one rollout match that window, or an open rollout descriptor confirms identity, the linker links them. Multiple indistinguishable candidates remain `Unlinked`.

## Inter-Agent Messages

Agent Activity records two classes of directed messages between agents in memory. First, a spawn prompt creates a message from a parent agent to its child agent when the child starts. The prompt text comes from command-line prompt flags (`-p` or `--prompt`), positional `codex exec` arguments, or parent `Agent` tool inputs.

Second, lines appended to watched coordination files create messages from the writer agent to reader agents. Users configure the watched file paths as an explicit setting through the `Watched Files` control in the Activity view. Live mode stores only that path list in `~/Library/Application Support/Astrolabe/agents/activity.toml`, while `--demo` mode keeps settings in memory.

When `notify` reports new lines on a watched coordination file, the byte-offset tailer reads the appended text. The tracker identifies the writer from open write descriptors in `libproc` or the most recent write tool call for that path. It identifies readers from open read descriptors or transcript read tool calls for that path and emits directed messages to each reader.

## Data Shapes

All activity types reside in `astrolabe_engines::agents::activity` with zero UI crate dependencies. `Shared` holds one immutable `ActivitySnapshot` that the desktop shell reads on each frame. Timestamps use `f64` seconds from the Unix epoch, consistent with `astrolabe_engines::agents::model`.

`ActivitySnapshot` contains `agents: Vec<AgentNode>`, `messages: Vec<AgentMessage>`, and `watched_files: Vec<PathBuf>`. Each `AgentNode` holds `id` (`AgentId`), optional OS `pid`, optional `parent_id`, `kind` (`Codex`, `Agy`, or `Claude`), `label`, and `model`. It also holds `state` (`Running`, `Finished`, or `Died`), `started_at`, `ended_at`, `cwd`, `link` (`Linked` or `Unlinked`), `tokens` (`TokenUsage`), and `feed` (`Vec<FeedItem>`).

Each `FeedItem` stores `at`, `kind` (`Prompt`, `ToolCall`, `ToolResult`, or `Reply`), optional `tool` name, `is_error`, and `text`. Each `AgentMessage` stores `id`, `from`, `to`, `kind` (`SpawnPrompt` or `CoordinationFile`), `text`, and `at`. When Astrolabe exits, all in-memory process, feed, and message records drop cleanly without persistence.

## Activity View

The `Activity` view sits inside the `Agents` panel and follows `astrolabe-kit` mineral tokens, square geometry, and `1 px` structural rules. Users switch between the quota panes and `Activity` (`⌘4`) from the `Agents` sidebar rail without overlap or hidden state. Three proportional horizontal panes divide the workspace from left to right:

- `Spawn Tree` on the left lists hierarchical agent rows with provider icons, agent names, models, status chips, and elapsed ages.
- `Message Flow` in the middle draws directed spawn and coordination edges with live packets that travel from sender to receiver.
- `Live Feed` on the right displays summary metadata, link state, token totals, and chronological prompts, tool calls, results, and replies for the active selection.

Selection links all three panes together, and bronze (`color::ACCENT`) marks only focus and active selection. `Running` uses `StatusTone::Ok`, `Finished` uses `StatusTone::Neutral`, `Died` uses `StatusTone::Error`, and packet categories use `StatusTone::Info` and `StatusTone::Ok`. When a message occurs, its packet moves along the edge over `sternbild_tokens::motion::duration::MOVE_MS` with `sternbild_tokens::motion::easing::STANDARD`. Once all packets and exit fades finish, continuous animation repaints stop.

By default, `Activity` operates as a live map and displays only agents that run now. When an agent exits, the map marks it `Finished` or `Died` and holds it in a recessed exit style for `5 s`. That `5 s` exit notice matches the `EVERY` reconciliation cycle in `astrolabe_engines::agents::limits::ollama`, thus an operator notices short-lived exits across one poll cycle. After `5 s`, `egui::Context::animate_value_with_time` fades the exited agent out over `300 ms` (`egui::style::ScrollAnimation::default().duration.max`) and removes it from the map. If a parent exits while its children run, the parent stays on the map at `egui::Visuals::default().disabled_alpha` (`0.5`) until its descendants finish. Thus the spawn tree stays connected, and edges and packets connect only agents that appear on the map.

The `Show Finished` toggle in the command bar restores all `Finished` and `Died` agents of the active session in memory without persistence. When a selected agent finishes and fades from the live map, `Live Feed` keeps that agent visible until the selection changes.

## Reference Constants

Every timing, limit, and layout constant in Agent Activity derives from `egui` defaults, `sternbild-tokens`, POSIX definitions, or shared Astrolabe engine constants.

| Constant | Value | Named Reference |
|---|---|---|
| Tree row indent | `18.0 pt` | `egui::Style::default().spacing.indent` |
| Minimum control height | `20.0 pt` | `egui::Style::default().spacing.interact_size.y` and `sternbild_tokens::app::KEY_BUTTON` |
| Row and header heights | `22.0 pt` / `24.0 pt` | `sternbild_tokens::app::ROW` and `sternbild_tokens::app::PANE_HEADER` |
| Packet transit duration | `300 ms` | `sternbild_tokens::motion::duration::MOVE_MS` and `egui::style::ScrollAnimation::default().duration.max` |
| Packet easing curve | `[0.2, 0.65, 0.3, 1.0]` | `sternbild_tokens::motion::easing::STANDARD` |
| Watcher debounce window | `300 ms` | `QUIET` in `crates/astrolabe-engines/src/repos/watch.rs` |
| Process reconciliation interval | `5 s` | `EVERY` in `crates/astrolabe-engines/src/agents/limits/ollama.rs` |
| Exit notice hold | `5 s` | `EVERY` in `crates/astrolabe-engines/src/agents/limits/ollama.rs` (one process reconciliation cycle) |
| Exit fade duration | `300 ms` | `egui::style::ScrollAnimation::default().duration.max` and `sternbild_tokens::motion::duration::MOVE_MS` |
| Exited ancestor opacity | `0.5` | `egui::Visuals::default().disabled_alpha` |
| Codex start-time link window | `-1 s` to `+30 s` | POSIX `time_t` 1-second quantum and `MIN_GAP` in `crates/astrolabe-engines/src/agents/engine.rs` |
| Active age repaint interval | `1 s` | POSIX `time_t` 1-second resolution of `astrolabe_engines::agents::elapsed` |
| Initial transcript tail window | `512 KiB` | `TAIL` in `crates/astrolabe-engines/src/agents/limits/codex.rs` |
| Kernel path buffer size | `4096 B` | `libc::PROC_PIDPATHINFO_MAXSIZE` (`<sys/proc_info.h>`) |
