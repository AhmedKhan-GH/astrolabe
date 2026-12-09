//! Incremental byte-offset transcript readers for Codex, `agy`, and Claude Code sessions.

use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use serde_json::Value;

use crate::agents::activity::model::{AgentKind, FeedItem, FeedKind, TokenUsage};
use crate::agents::limits::codex::{self, RateLimits};

/// Stateful byte-offset tailer that yields only newline-terminated lines.
#[derive(Clone, Debug)]
pub struct LineTailer {
    offset: u64,
    initial_tail_bytes: Option<u64>,
    bootstrapped: bool,
    skip_partial_line: bool,
}

impl Default for LineTailer {
    fn default() -> Self {
        Self::new()
    }
}

fn decode_single_line(bytes: &[u8]) -> String {
    let line = String::from_utf8_lossy(bytes);
    line.strip_suffix('\r').unwrap_or(&line).to_owned()
}

fn split_complete_lines(bytes: &[u8]) -> Vec<String> {
    let text = String::from_utf8_lossy(bytes);
    text.split('\n')
        .map(|line| line.strip_suffix('\r').unwrap_or(line).to_owned())
        .collect()
}

impl LineTailer {
    /// Creates a tailer positioned at byte offset 0.
    pub fn new() -> Self {
        Self {
            offset: 0,
            initial_tail_bytes: None,
            bootstrapped: true,
            skip_partial_line: false,
        }
    }

    /// Creates a tailer that bounds its initial attach on files larger than
    /// `max_bytes` to the first header line at offset 0 plus whole lines within
    /// the last `max_bytes`, then tails all subsequent writes incrementally.
    pub fn with_initial_tail(max_bytes: u64) -> Self {
        Self {
            offset: 0,
            initial_tail_bytes: Some(max_bytes),
            bootstrapped: false,
            skip_partial_line: false,
        }
    }

    /// Creates a tailer positioned at the current byte length of `path`, or 0 if unavailable.
    pub fn at_end(path: &Path) -> Self {
        let offset = std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
        Self {
            offset,
            initial_tail_bytes: None,
            bootstrapped: true,
            skip_partial_line: false,
        }
    }

    /// Current consumed byte offset.
    pub fn offset(&self) -> u64 {
        self.offset
    }

    fn bootstrap_large_file(
        &mut self,
        file: &mut File,
        len: u64,
        max_tail: u64,
    ) -> std::io::Result<Vec<String>> {
        file.seek(SeekFrom::Start(0))?;
        let mut head_buf = Vec::with_capacity(max_tail as usize);
        file.take(max_tail).read_to_end(&mut head_buf)?;
        let (head_end, head_line) = match head_buf.iter().position(|&b| b == b'\n') {
            Some(nl) => ((nl + 1) as u64, Some(decode_single_line(&head_buf[..nl]))),
            None => (0, None),
        };

        let raw_tail_seek = len.saturating_sub(max_tail);
        let tail_seek = raw_tail_seek.max(head_end);
        let aligned_at_line_start = tail_seek == head_end && head_end > 0;

        file.seek(SeekFrom::Start(tail_seek))?;
        let mut tail_buf = Vec::with_capacity((len - tail_seek) as usize);
        file.read_to_end(&mut tail_buf)?;

        let mut out: Vec<String> = head_line.into_iter().collect();
        if aligned_at_line_start {
            if let Some(last_nl) = tail_buf.iter().rposition(|&b| b == b'\n') {
                self.offset = tail_seek + (last_nl + 1) as u64;
                out.extend(split_complete_lines(&tail_buf[..last_nl]));
            } else {
                self.offset = tail_seek;
            }
            return Ok(out);
        }

        match tail_buf.iter().position(|&b| b == b'\n') {
            Some(first_nl) => {
                let whole_start = tail_seek + (first_nl + 1) as u64;
                let rest = &tail_buf[first_nl + 1..];
                if let Some(last_nl) = rest.iter().rposition(|&b| b == b'\n') {
                    self.offset = whole_start + (last_nl + 1) as u64;
                    out.extend(split_complete_lines(&rest[..last_nl]));
                } else {
                    self.offset = whole_start;
                }
            }
            None => {
                self.offset = len;
                self.skip_partial_line = true;
            }
        }
        Ok(out)
    }

    /// Reads newly appended complete lines from `path`, resetting to 0 on truncation.
    ///
    /// Incomplete trailing bytes without a terminating `\n` remain unconsumed until
    /// a subsequent call observes the newline.
    pub fn read_new_lines(&mut self, path: &Path) -> std::io::Result<Vec<String>> {
        let mut file = File::open(path)?;
        let len = file.metadata()?.len();
        if len < self.offset {
            self.offset = 0;
            self.skip_partial_line = false;
            if self.initial_tail_bytes.is_some() {
                self.bootstrapped = false;
            }
        }
        if !self.bootstrapped {
            self.bootstrapped = true;
            if let Some(max_tail) = self.initial_tail_bytes
                && len > max_tail
            {
                return self.bootstrap_large_file(&mut file, len, max_tail);
            }
        }
        if len == self.offset {
            return Ok(Vec::new());
        }
        file.seek(SeekFrom::Start(self.offset))?;
        let mut buf = Vec::with_capacity((len - self.offset) as usize);
        file.read_to_end(&mut buf)?;
        if self.skip_partial_line {
            let Some(first_nl) = buf.iter().position(|&b| b == b'\n') else {
                self.offset += buf.len() as u64;
                return Ok(Vec::new());
            };
            self.offset += (first_nl + 1) as u64;
            self.skip_partial_line = false;
            let rest = &buf[first_nl + 1..];
            let Some(last_nl) = rest.iter().rposition(|&b| b == b'\n') else {
                return Ok(Vec::new());
            };
            self.offset += (last_nl + 1) as u64;
            return Ok(split_complete_lines(&rest[..last_nl]));
        }
        let Some(last_nl) = buf.iter().rposition(|&b| b == b'\n') else {
            return Ok(Vec::new());
        };
        self.offset += (last_nl + 1) as u64;
        Ok(split_complete_lines(&buf[..last_nl]))
    }
}

/// Direction of a file access observed in a transcript tool call.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FileAccess {
    Read,
    Write,
}

/// A file path read or written by an agent tool call.
#[derive(Clone, Debug, PartialEq)]
pub struct FileTouch {
    pub path: PathBuf,
    pub access: FileAccess,
    pub at: Option<f64>,
}

/// Lifecycle update for a Claude subagent spawned via `Agent` or `Task`.
#[derive(Clone, Debug, PartialEq)]
pub struct SubagentSpawn {
    pub tool_use_id: String,
    pub agent_id: Option<String>,
    pub description: Option<String>,
    pub model: Option<String>,
    pub prompt: Option<String>,
    pub output_file: Option<PathBuf>,
    pub finished: bool,
    pub is_error: bool,
    pub at: f64,
}

/// Incremental metadata, feed items, tool touches, and completion signals parsed from transcript lines.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct TranscriptDelta {
    pub session_id: Option<String>,
    pub model: Option<String>,
    pub cwd: Option<PathBuf>,
    pub started_at: Option<f64>,
    pub tokens: Option<TokenUsage>,
    pub rate_limits: Vec<(String, f64, RateLimits)>,
    pub items: Vec<FeedItem>,
    pub subagents: Vec<SubagentSpawn>,
    pub file_touches: Vec<FileTouch>,
    pub command_texts: Vec<(Option<f64>, String)>,
    pub clean_completion: bool,
}

/// Stateful incremental transcript reader supporting Codex, `agy`, and Claude Code streams.
#[derive(Clone, Debug)]
pub struct TranscriptReader {
    kind: AgentKind,
    tailer: LineTailer,
    codex: CodexState,
    agy: AgyState,
    claude: ClaudeState,
}

#[derive(Clone, Debug, Default)]
struct CodexState {
    tool_calls: HashMap<String, String>,
    last_message: Option<(FeedKind, String)>,
}

#[derive(Clone, Debug, Default)]
struct AgyToolStep {
    tool_name: Option<String>,
    call_emitted: bool,
    result_emitted: bool,
    touches_recorded: bool,
}

#[derive(Clone, Debug, Default)]
struct AgyState {
    tool_steps: HashMap<i64, AgyToolStep>,
    user_steps: HashSet<i64>,
    response_deltas: HashMap<i64, String>,
    step_usage: HashMap<i64, TokenUsage>,
    next_anon_step: i64,
    last_prompt: Option<String>,
    last_reply: Option<String>,
}

#[derive(Clone, Debug, Default)]
struct ClaudeState {
    started_at_seen: bool,
    tool_names: HashMap<String, String>,
    usage_by_msg: HashMap<String, (u64, u64)>,
    anon_usage: (u64, u64),
    pending_subagents: HashMap<String, SubagentSpawn>,
    spawn_order: Vec<String>,
}

impl TranscriptReader {
    /// Creates a stateful transcript reader bounded by [`codex::TAIL`] on initial
    /// attach to pre-existing large session files.
    pub fn new(kind: AgentKind) -> Self {
        Self::with_tailer(kind, LineTailer::with_initial_tail(codex::TAIL))
    }

    /// Creates a stateful transcript reader starting at the current end of `path`.
    pub fn at_end(kind: AgentKind, path: &Path) -> Self {
        Self::with_tailer(kind, LineTailer::at_end(path))
    }

    fn with_tailer(kind: AgentKind, tailer: LineTailer) -> Self {
        Self {
            kind,
            tailer,
            codex: CodexState::default(),
            agy: AgyState::default(),
            claude: ClaudeState::default(),
        }
    }

    /// Agent transcript family parsed by this reader.
    pub fn kind(&self) -> AgentKind {
        self.kind
    }

    /// Current consumed byte offset in the tailed file.
    pub fn offset(&self) -> u64 {
        self.tailer.offset()
    }

    /// Tails newly completed lines from `path` and parses them into a [`TranscriptDelta`].
    pub fn poll(&mut self, path: &Path, fallback_now: f64) -> std::io::Result<TranscriptDelta> {
        let lines = self.tailer.read_new_lines(path)?;
        Ok(self.parse_lines(&lines, fallback_now))
    }

    /// Parses complete transcript lines into a [`TranscriptDelta`] while updating internal reader state.
    pub fn parse_lines(&mut self, lines: &[String], fallback_now: f64) -> TranscriptDelta {
        let mut delta = TranscriptDelta::default();
        for line in lines {
            match self.kind {
                AgentKind::Codex => self.parse_codex_line(line, fallback_now, &mut delta),
                AgentKind::Agy => self.parse_agy_line(line, fallback_now, &mut delta),
                AgentKind::Claude => self.parse_claude_line(line, fallback_now, &mut delta),
            }
        }
        delta
    }

    fn parse_codex_line(&mut self, line: &str, fallback_now: f64, delta: &mut TranscriptDelta) {
        let trimmed = line.trim();
        if !trimmed.starts_with('{') {
            return;
        }
        let Ok(val) = serde_json::from_str::<Value>(trimmed) else {
            return;
        };
        let parsed_ts = parse_timestamp_field(&val, "timestamp");
        let at = parsed_ts.unwrap_or(fallback_now);
        let Some(kind) = str_field(&val, "type") else {
            return;
        };
        let payload = val.get("payload");

        match kind {
            "session_meta" => {
                let Some(p) = payload else { return };
                if let Some(id) = str_field(p, "session_id").or_else(|| str_field(p, "id")) {
                    delta.session_id = Some(id.to_owned());
                }
                if let Some(cwd) = str_field(p, "cwd") {
                    delta.cwd = Some(PathBuf::from(cwd));
                }
                if let Some(ts) = parse_timestamp_field(p, "timestamp").or(parsed_ts) {
                    delta.started_at = Some(ts);
                }
                if let Some(model) = p
                    .get("base_instructions")
                    .and_then(|bi| bi.get("provenance"))
                    .and_then(|pr| str_field(pr, "model"))
                    .or_else(|| str_field(p, "model"))
                {
                    delta.model = Some(model.to_owned());
                }
            }
            "turn_context" => {
                let Some(p) = payload else { return };
                if let Some(cwd) = str_field(p, "cwd") {
                    delta.cwd = Some(PathBuf::from(cwd));
                }
                if let Some(model) = str_field(p, "model") {
                    delta.model = Some(model.to_owned());
                }
            }
            "token_usage_record" => {
                let Some(p) = payload else { return };
                if let Some(model) = str_field(p, "model") {
                    delta.model = Some(model.to_owned());
                }
                if let Some(usage) = p
                    .get("thread_token_usage")
                    .or_else(|| p.get("usage"))
                    .and_then(parse_token_usage)
                {
                    delta.tokens = Some(usage);
                }
            }
            "event_msg" => {
                let Some(p) = payload else { return };
                let Some(ptype) = str_field(p, "type") else {
                    return;
                };
                match ptype {
                    "thread_settings_applied" => {
                        if let Some(ts) = p.get("thread_settings") {
                            if let Some(model) = str_field(ts, "model") {
                                delta.model = Some(model.to_owned());
                            }
                            if let Some(cwd) = str_field(ts, "cwd") {
                                delta.cwd = Some(PathBuf::from(cwd));
                            }
                        }
                    }
                    "token_count" => {
                        if let Some(usage) = p
                            .get("info")
                            .and_then(|i| i.get("total_token_usage"))
                            .and_then(parse_token_usage)
                        {
                            delta.tokens = Some(usage);
                        }
                        if let Some(rl) = codex::parse_rate_limit_line(trimmed) {
                            delta.rate_limits.push(rl);
                        }
                    }
                    "item_completed" => {
                        if let Some(item) = p.get("item") {
                            let feed_kind = match str_field(item, "type") {
                                Some("UserMessage" | "user_message") => Some(FeedKind::Prompt),
                                Some("AgentMessage" | "agent_message") => Some(FeedKind::Reply),
                                _ => None,
                            };
                            if let Some(fk) = feed_kind {
                                let text = extract_codex_text(item);
                                self.emit_codex_message(at, fk, text, delta);
                            }
                        }
                    }
                    "user_message" => {
                        let text = str_field(p, "message")
                            .map(str::to_owned)
                            .unwrap_or_else(|| extract_codex_text(p));
                        self.emit_codex_message(at, FeedKind::Prompt, text, delta);
                    }
                    "agent_message" => {
                        let text = str_field(p, "message")
                            .map(str::to_owned)
                            .unwrap_or_else(|| extract_codex_text(p));
                        self.emit_codex_message(at, FeedKind::Reply, text, delta);
                    }
                    "task_complete" | "turn_complete" => {
                        delta.clean_completion = true;
                    }
                    _ => {}
                }
            }
            "response_item" => {
                let Some(p) = payload else { return };
                let Some(ptype) = str_field(p, "type") else {
                    return;
                };
                match ptype {
                    "message" => {
                        let role = str_field(p, "role").unwrap_or("");
                        let fk = match role {
                            "user" => FeedKind::Prompt,
                            "assistant" => FeedKind::Reply,
                            _ => return,
                        };
                        let text = extract_codex_text(p);
                        self.emit_codex_message(at, fk, text, delta);
                    }
                    "function_call" | "custom_tool_call" => {
                        let name = str_field(p, "name").unwrap_or("tool").to_owned();
                        if let Some(call_id) =
                            str_field(p, "call_id").or_else(|| str_field(p, "id"))
                        {
                            self.codex
                                .tool_calls
                                .insert(call_id.to_owned(), name.clone());
                        }
                        let raw_args = if ptype == "function_call" {
                            p.get("arguments").or_else(|| p.get("input"))
                        } else {
                            p.get("input").or_else(|| p.get("arguments"))
                        };
                        let text = raw_args.map(summarize_tool_input).unwrap_or_default();
                        delta.items.push(FeedItem {
                            at,
                            kind: FeedKind::ToolCall,
                            tool: Some(name.clone()),
                            is_error: false,
                            text,
                        });
                        self.codex.last_message = None;
                        if let Some(args) = raw_args {
                            extract_codex_tool_touches(&name, args, at, delta);
                        }
                    }
                    "function_call_output" | "custom_tool_call_output" => {
                        let tool = str_field(p, "call_id")
                            .or_else(|| str_field(p, "id"))
                            .and_then(|id| self.codex.tool_calls.get(id).cloned());
                        let text = p.get("output").map(extract_value_text).unwrap_or_default();
                        let is_error = p.get("is_error").and_then(Value::as_bool).unwrap_or(false)
                            || matches!(str_field(p, "status"), Some("error" | "failed"));
                        delta.items.push(FeedItem {
                            at,
                            kind: FeedKind::ToolResult,
                            tool,
                            is_error,
                            text,
                        });
                        self.codex.last_message = None;
                    }
                    _ => {}
                }
            }
            _ => {}
        }
    }

    fn emit_codex_message(
        &mut self,
        at: f64,
        kind: FeedKind,
        text: String,
        delta: &mut TranscriptDelta,
    ) {
        let key = text.trim();
        if key.is_empty() {
            return;
        }
        if self
            .codex
            .last_message
            .as_ref()
            .is_some_and(|(k, prev)| *k == kind && prev == key)
        {
            return;
        }
        self.codex.last_message = Some((kind, key.to_owned()));
        delta.items.push(FeedItem {
            at,
            kind,
            tool: None,
            is_error: false,
            text,
        });
    }

    fn parse_agy_line(&mut self, line: &str, fallback_now: f64, delta: &mut TranscriptDelta) {
        let trimmed = line.trim();
        if !trimmed.starts_with('{') {
            return;
        }
        let Ok(val) = serde_json::from_str::<Value>(trimmed) else {
            return;
        };
        let step_update = val.get("step_update");
        let parsed_ts = parse_timestamp_field(&val, "timestamp")
            .or_else(|| step_update.and_then(|s| parse_timestamp_field(s, "timestamp")));
        let at = parsed_ts.unwrap_or(fallback_now);
        let Some(event) = str_field(&val, "event") else {
            return;
        };

        match event {
            "init" => {
                let init = val.get("init").unwrap_or(&val);
                if let Some(id) = str_field(&val, "conversation_id")
                    .or_else(|| str_field(init, "conversation_id"))
                    .or_else(|| str_field(&val, "session_id"))
                    .or_else(|| str_field(init, "session_id"))
                {
                    delta.session_id = Some(id.to_owned());
                }
                if let Some(model) = str_field(init, "model").or_else(|| str_field(&val, "model")) {
                    delta.model = Some(model.to_owned());
                }
                if let Some(cwd) = str_field(init, "cwd").or_else(|| str_field(&val, "cwd")) {
                    delta.cwd = Some(PathBuf::from(cwd));
                }
                if let Some(ts) = parsed_ts {
                    delta.started_at = Some(ts);
                }
            }
            "step_update" => {
                let Some(step) = step_update else { return };
                let step_type = str_field(step, "step_type").unwrap_or("");
                let step_index = step
                    .get("step_index")
                    .or_else(|| val.get("step_index"))
                    .and_then(Value::as_i64);

                match step_type {
                    "user_input" => {
                        let text = str_field(step, "text")
                            .or_else(|| str_field(step, "input"))
                            .or_else(|| str_field(step, "prompt"))
                            .or_else(|| step.get("user_input").and_then(|u| str_field(u, "text")))
                            .or_else(|| str_field(step, "content"))
                            .unwrap_or("");
                        let trimmed_text = text.trim();
                        if trimmed_text.is_empty() {
                            return;
                        }
                        if let Some(idx) = step_index
                            && !self.agy.user_steps.insert(idx)
                        {
                            return;
                        }
                        if self.agy.last_prompt.as_deref() == Some(trimmed_text) {
                            return;
                        }
                        self.agy.last_prompt = Some(trimmed_text.to_owned());
                        self.agy.last_reply = None;
                        delta.items.push(FeedItem {
                            at,
                            kind: FeedKind::Prompt,
                            tool: None,
                            is_error: false,
                            text: text.to_owned(),
                        });
                    }
                    "tool" => {
                        let key = step_index.unwrap_or_else(|| {
                            self.agy.next_anon_step -= 1;
                            self.agy.next_anon_step
                        });
                        let tool_info = step.get("tool_info");
                        let name_from_event = str_field(step, "tool_name")
                            .or_else(|| tool_info.and_then(|ti| str_field(ti, "name")));
                        let params = tool_info
                            .and_then(|ti| ti.get("parameters"))
                            .or_else(|| step.get("parameters"));

                        let entry = self.agy.tool_steps.entry(key).or_default();
                        if let Some(name) = name_from_event {
                            entry.tool_name = Some(name.to_owned());
                        }
                        let tool_name = entry.tool_name.clone();

                        if !entry.touches_recorded
                            && let (Some(name), Some(p)) = (tool_name.as_deref(), params)
                            && !p.as_object().is_some_and(serde_json::Map::is_empty)
                        {
                            extract_agy_tool_touches(name, p, at, delta);
                            entry.touches_recorded = true;
                        }

                        let state = str_field(step, "state")
                            .or_else(|| str_field(step, "status"))
                            .unwrap_or("");
                        if state.eq_ignore_ascii_case("ACTIVE") {
                            if !entry.call_emitted {
                                entry.call_emitted = true;
                                delta.items.push(FeedItem {
                                    at,
                                    kind: FeedKind::ToolCall,
                                    tool: tool_name,
                                    is_error: false,
                                    text: params.map(summarize_tool_input).unwrap_or_default(),
                                });
                                self.agy.last_reply = None;
                            }
                        } else if state.eq_ignore_ascii_case("DONE")
                            || state.eq_ignore_ascii_case("ERROR")
                            || state.eq_ignore_ascii_case("FAILED")
                        {
                            if !entry.call_emitted {
                                entry.call_emitted = true;
                                delta.items.push(FeedItem {
                                    at,
                                    kind: FeedKind::ToolCall,
                                    tool: tool_name.clone(),
                                    is_error: false,
                                    text: params.map(summarize_tool_input).unwrap_or_default(),
                                });
                            }
                            if !entry.result_emitted {
                                entry.result_emitted = true;
                                let is_error = !state.eq_ignore_ascii_case("DONE");
                                let output_text = tool_info
                                    .and_then(|ti| ti.get("output"))
                                    .map(extract_value_text)
                                    .filter(|s| !s.is_empty());
                                let error_text = tool_info
                                    .and_then(|ti| ti.get("error"))
                                    .or_else(|| step.get("error"))
                                    .map(extract_value_text)
                                    .filter(|s| !s.is_empty());
                                let text = output_text.or(error_text).unwrap_or_default();
                                delta.items.push(FeedItem {
                                    at,
                                    kind: FeedKind::ToolResult,
                                    tool: tool_name,
                                    is_error,
                                    text,
                                });
                                self.agy.last_reply = None;
                            }
                        }
                    }
                    "agent_response" => {
                        let key = step_index.unwrap_or_else(|| {
                            self.agy.next_anon_step -= 1;
                            self.agy.next_anon_step
                        });
                        if let Some(usage) = step.get("usage").and_then(parse_token_usage) {
                            self.agy.step_usage.insert(key, usage);
                            let mut sum = TokenUsage::default();
                            for u in self.agy.step_usage.values() {
                                sum.input_tokens = sum.input_tokens.saturating_add(u.input_tokens);
                                sum.output_tokens =
                                    sum.output_tokens.saturating_add(u.output_tokens);
                                sum.total_tokens = sum.total_tokens.saturating_add(u.total_tokens);
                            }
                            delta.tokens = Some(sum);
                        }
                        if let Some(chunk) = str_field(step, "text_delta") {
                            self.agy
                                .response_deltas
                                .entry(key)
                                .or_default()
                                .push_str(chunk);
                        }
                        let state = str_field(step, "state")
                            .or_else(|| str_field(step, "status"))
                            .unwrap_or("");
                        if let Some(text) =
                            str_field(step, "text").or_else(|| str_field(step, "response"))
                        {
                            self.agy.response_deltas.remove(&key);
                            self.emit_agy_reply(at, text, delta);
                        } else if state.eq_ignore_ascii_case("DONE")
                            && let Some(assembled) = self.agy.response_deltas.remove(&key)
                        {
                            self.emit_agy_reply(at, &assembled, delta);
                        }
                    }
                    _ => {}
                }
            }
            "result" => {
                let res = val.get("result").unwrap_or(&val);
                if let Some(usage) = res.get("usage").and_then(parse_token_usage) {
                    delta.tokens = Some(usage);
                }
                if let Some(resp) = str_field(res, "response") {
                    self.emit_agy_reply(at, resp, delta);
                }
                if str_field(res, "status").or_else(|| str_field(&val, "status")) == Some("SUCCESS")
                {
                    delta.clean_completion = true;
                }
            }
            _ => {}
        }
    }

    fn emit_agy_reply(&mut self, at: f64, text: &str, delta: &mut TranscriptDelta) {
        let key = text.trim();
        if key.is_empty() {
            return;
        }
        if self.agy.last_reply.as_deref() == Some(key) {
            return;
        }
        self.agy.last_reply = Some(key.to_owned());
        delta.items.push(FeedItem {
            at,
            kind: FeedKind::Reply,
            tool: None,
            is_error: false,
            text: text.to_owned(),
        });
    }

    fn parse_claude_line(&mut self, line: &str, fallback_now: f64, delta: &mut TranscriptDelta) {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            return;
        }
        if !trimmed.starts_with('{') {
            delta.items.push(FeedItem {
                at: fallback_now,
                kind: FeedKind::Reply,
                tool: None,
                is_error: false,
                text: line.to_owned(),
            });
            return;
        }
        let Ok(val) = serde_json::from_str::<Value>(trimmed) else {
            return;
        };
        let parsed_ts = parse_timestamp_field(&val, "timestamp");
        let at = parsed_ts.unwrap_or(fallback_now);
        if let Some(ts) = parsed_ts
            && !self.claude.started_at_seen
        {
            self.claude.started_at_seen = true;
            delta.started_at = Some(ts);
        }
        if let Some(sid) = str_field(&val, "sessionId") {
            delta.session_id = Some(sid.to_owned());
        }
        if let Some(cwd) = str_field(&val, "cwd") {
            delta.cwd = Some(PathBuf::from(cwd));
        }
        let Some(kind) = str_field(&val, "type") else {
            return;
        };

        match kind {
            "attachment" => {
                if let Some(att) = val.get("attachment")
                    && str_field(att, "type") == Some("model")
                    && let Some(model_id) =
                        att.get("identity").and_then(|id| str_field(id, "modelId"))
                {
                    delta.model = Some(model_id.to_owned());
                }
            }
            "system" => {
                if str_field(&val, "subtype") == Some("turn_duration") {
                    delta.clean_completion = true;
                }
            }
            "assistant" => {
                let Some(msg) = val.get("message") else {
                    return;
                };
                if let Some(model) = str_field(msg, "model")
                    && model != "<synthetic>"
                {
                    delta.model = Some(model.to_owned());
                }
                if let Some(usage) = msg.get("usage")
                    && usage.is_object()
                {
                    let input = u64_field(usage, "input_tokens")
                        .saturating_add(u64_field(usage, "cache_read_input_tokens"))
                        .saturating_add(u64_field(usage, "cache_creation_input_tokens"));
                    let output = u64_field(usage, "output_tokens");
                    let key = str_field(msg, "id").or_else(|| str_field(&val, "requestId"));
                    match key {
                        Some(msg_id) => {
                            self.claude
                                .usage_by_msg
                                .entry(msg_id.to_owned())
                                .and_modify(|(prev_in, prev_out)| {
                                    *prev_in = (*prev_in).max(input);
                                    *prev_out = (*prev_out).max(output);
                                })
                                .or_insert((input, output));
                        }
                        None => {
                            self.claude.anon_usage.0 =
                                self.claude.anon_usage.0.saturating_add(input);
                            self.claude.anon_usage.1 =
                                self.claude.anon_usage.1.saturating_add(output);
                        }
                    }
                    let (mut total_in, mut total_out) = self.claude.anon_usage;
                    for &(i, o) in self.claude.usage_by_msg.values() {
                        total_in = total_in.saturating_add(i);
                        total_out = total_out.saturating_add(o);
                    }
                    delta.tokens = Some(TokenUsage {
                        input_tokens: total_in,
                        output_tokens: total_out,
                        total_tokens: total_in.saturating_add(total_out),
                    });
                }
                if let Some(blocks) = msg.get("content").and_then(Value::as_array) {
                    for block in blocks {
                        match str_field(block, "type") {
                            Some("text") => {
                                if let Some(text) = str_field(block, "text")
                                    && !text.trim().is_empty()
                                {
                                    delta.items.push(FeedItem {
                                        at,
                                        kind: FeedKind::Reply,
                                        tool: None,
                                        is_error: false,
                                        text: text.to_owned(),
                                    });
                                }
                            }
                            Some("tool_use") => {
                                let id = str_field(block, "id").unwrap_or("").to_owned();
                                let name = str_field(block, "name").unwrap_or("tool").to_owned();
                                if !id.is_empty() {
                                    self.claude.tool_names.insert(id.clone(), name.clone());
                                }
                                let input = block.get("input");
                                let text = input.map(summarize_tool_input).unwrap_or_default();
                                delta.items.push(FeedItem {
                                    at,
                                    kind: FeedKind::ToolCall,
                                    tool: Some(name.clone()),
                                    is_error: false,
                                    text,
                                });
                                if let Some(inp) = input {
                                    extract_claude_tool_touches(&name, inp, at, delta);
                                    if matches!(name.as_str(), "Agent" | "Task") {
                                        let spawn = SubagentSpawn {
                                            tool_use_id: id.clone(),
                                            agent_id: None,
                                            description: str_field(inp, "description")
                                                .map(str::to_owned),
                                            model: str_field(inp, "model").map(str::to_owned),
                                            prompt: str_field(inp, "prompt").map(str::to_owned),
                                            output_file: None,
                                            finished: false,
                                            is_error: false,
                                            at,
                                        };
                                        if !id.is_empty() {
                                            self.claude
                                                .pending_subagents
                                                .insert(id.clone(), spawn.clone());
                                            self.claude.spawn_order.push(id);
                                        }
                                        delta.subagents.push(spawn);
                                    }
                                }
                            }
                            _ => {}
                        }
                    }
                }
            }
            "user" => {
                if val.get("isMeta").and_then(Value::as_bool) == Some(true) {
                    return;
                }
                let content = val.get("message").and_then(|m| m.get("content"));
                let tool_results: Vec<(String, bool)> = content
                    .and_then(Value::as_array)
                    .map(|blocks| {
                        blocks
                            .iter()
                            .filter(|b| str_field(b, "type") == Some("tool_result"))
                            .filter_map(|b| {
                                let tuid = str_field(b, "tool_use_id")?.to_owned();
                                let is_err =
                                    b.get("is_error").and_then(Value::as_bool).unwrap_or(false);
                                Some((tuid, is_err))
                            })
                            .collect()
                    })
                    .unwrap_or_default();

                let tur = val.get("toolUseResult").filter(|v| v.is_object());
                let tur_status = tur.and_then(|o| str_field(o, "status"));
                let is_async_launch = tur_status == Some("async_launched");
                let mut emitted_subagent_ids: HashSet<String> = HashSet::new();

                if let Some(tur_obj) = tur
                    && let Some(agent_id) = str_field(tur_obj, "agentId")
                {
                    let matched_tuid = tool_results
                        .iter()
                        .find(|(id, _)| self.claude.pending_subagents.contains_key(id))
                        .map(|(id, _)| id.clone())
                        .or_else(|| {
                            self.claude
                                .pending_subagents
                                .iter()
                                .find(|(_, s)| s.agent_id.as_deref() == Some(agent_id))
                                .map(|(id, _)| id.clone())
                        })
                        .or_else(|| tool_results.first().map(|(id, _)| id.clone()))
                        .or_else(|| {
                            self.claude
                                .spawn_order
                                .iter()
                                .rev()
                                .find(|id| {
                                    self.claude
                                        .pending_subagents
                                        .get(*id)
                                        .is_some_and(|s| !s.finished)
                                })
                                .cloned()
                        })
                        .or_else(|| self.claude.spawn_order.last().cloned())
                        .unwrap_or_else(|| agent_id.to_owned());

                    let block_error = tool_results
                        .iter()
                        .find(|(id, _)| id == &matched_tuid)
                        .is_some_and(|(_, err)| *err);
                    let prev = self.claude.pending_subagents.get(&matched_tuid);
                    let spawn = SubagentSpawn {
                        tool_use_id: matched_tuid.clone(),
                        agent_id: Some(agent_id.to_owned()),
                        description: str_field(tur_obj, "description")
                            .map(str::to_owned)
                            .or_else(|| prev.and_then(|p| p.description.clone())),
                        model: str_field(tur_obj, "resolvedModel")
                            .or_else(|| str_field(tur_obj, "model"))
                            .map(str::to_owned)
                            .or_else(|| prev.and_then(|p| p.model.clone())),
                        prompt: str_field(tur_obj, "prompt")
                            .map(str::to_owned)
                            .or_else(|| prev.and_then(|p| p.prompt.clone())),
                        output_file: str_field(tur_obj, "outputFile")
                            .map(PathBuf::from)
                            .or_else(|| prev.and_then(|p| p.output_file.clone())),
                        finished: !is_async_launch,
                        is_error: block_error || matches!(tur_status, Some("error" | "failed")),
                        at,
                    };
                    self.claude
                        .pending_subagents
                        .insert(matched_tuid.clone(), spawn.clone());
                    emitted_subagent_ids.insert(matched_tuid);
                    delta.subagents.push(spawn);
                }

                match content {
                    Some(Value::String(s)) => {
                        if !s.trim().is_empty() {
                            delta.items.push(FeedItem {
                                at,
                                kind: FeedKind::Prompt,
                                tool: None,
                                is_error: false,
                                text: s.clone(),
                            });
                        }
                    }
                    Some(Value::Array(blocks)) => {
                        for block in blocks {
                            match str_field(block, "type") {
                                Some("text") => {
                                    if let Some(text) = str_field(block, "text")
                                        && !text.trim().is_empty()
                                    {
                                        delta.items.push(FeedItem {
                                            at,
                                            kind: FeedKind::Prompt,
                                            tool: None,
                                            is_error: false,
                                            text: text.to_owned(),
                                        });
                                    }
                                }
                                Some("tool_result") => {
                                    let tuid = str_field(block, "tool_use_id");
                                    let tool =
                                        tuid.and_then(|id| self.claude.tool_names.get(id).cloned());
                                    let is_error = block
                                        .get("is_error")
                                        .and_then(Value::as_bool)
                                        .unwrap_or(false);
                                    let text = block
                                        .get("content")
                                        .map(extract_value_text)
                                        .unwrap_or_default();
                                    delta.items.push(FeedItem {
                                        at,
                                        kind: FeedKind::ToolResult,
                                        tool,
                                        is_error,
                                        text,
                                    });
                                    if let Some(tuid) = tuid
                                        && !is_async_launch
                                        && !emitted_subagent_ids.contains(tuid)
                                        && let Some(prev) =
                                            self.claude.pending_subagents.get_mut(tuid)
                                    {
                                        prev.finished = true;
                                        prev.is_error = is_error;
                                        prev.at = at;
                                        delta.subagents.push(prev.clone());
                                        emitted_subagent_ids.insert(tuid.to_owned());
                                    }
                                }
                                _ => {}
                            }
                        }
                    }
                    _ => {}
                }
            }
            _ => {}
        }
    }
}

fn str_field<'a>(obj: &'a Value, key: &str) -> Option<&'a str> {
    obj.get(key)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
}

fn u64_field(obj: &Value, key: &str) -> u64 {
    obj.get(key).and_then(Value::as_u64).unwrap_or(0)
}

fn parse_timestamp_field(obj: &Value, key: &str) -> Option<f64> {
    let v = obj.get(key)?;
    if let Some(s) = v.as_str() {
        return codex::epoch(s);
    }
    v.as_f64()
}

fn parse_token_usage(val: &Value) -> Option<TokenUsage> {
    if !val.is_object() {
        return None;
    }
    let input = val.get("input_tokens").and_then(Value::as_u64);
    let output = val.get("output_tokens").and_then(Value::as_u64);
    let total = val.get("total_tokens").and_then(Value::as_u64);
    if input.is_none() && output.is_none() && total.is_none() {
        return None;
    }
    let input_tokens = input.unwrap_or(0);
    let output_tokens = output.unwrap_or(0);
    let total_tokens = total.unwrap_or_else(|| input_tokens.saturating_add(output_tokens));
    Some(TokenUsage {
        input_tokens,
        output_tokens,
        total_tokens,
    })
}

fn extract_codex_text(obj: &Value) -> String {
    if let Some(s) = obj.as_str() {
        return s.to_owned();
    }
    if let Some(content) = obj.get("content") {
        let joined = extract_value_text(content);
        if !joined.is_empty() {
            return joined;
        }
    }
    if let Some(s) = str_field(obj, "text").or_else(|| str_field(obj, "message")) {
        return s.to_owned();
    }
    String::new()
}

fn extract_value_text(val: &Value) -> String {
    match val {
        Value::String(s) => s.clone(),
        Value::Array(items) => {
            let mut parts = Vec::new();
            for item in items {
                if let Some(s) = item.as_str() {
                    if !s.is_empty() {
                        parts.push(s.to_owned());
                    }
                } else if let Some(s) =
                    str_field(item, "text").or_else(|| str_field(item, "output_text"))
                {
                    parts.push(s.to_owned());
                }
            }
            parts.join("\n")
        }
        Value::Object(_) => {
            if let Some(s) = str_field(val, "text").or_else(|| str_field(val, "output")) {
                s.to_owned()
            } else {
                serde_json::to_string(val).unwrap_or_default()
            }
        }
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

fn parse_maybe_json(val: &Value) -> Option<Value> {
    match val {
        Value::Object(_) => Some(val.clone()),
        Value::String(s) => {
            let trimmed = s.trim();
            if trimmed.starts_with('{') || trimmed.starts_with('[') {
                serde_json::from_str::<Value>(trimmed).ok()
            } else {
                None
            }
        }
        _ => None,
    }
}

fn summarize_tool_input(val: &Value) -> String {
    let parsed = parse_maybe_json(val);
    let target = parsed.as_ref().unwrap_or(val);
    match target {
        Value::String(s) => s.trim().to_owned(),
        Value::Object(map) => {
            if map.is_empty() {
                return String::new();
            }
            for key in [
                "CommandLine",
                "command",
                "cmd",
                "file_path",
                "Path",
                "path",
                "TargetFile",
                "description",
                "pattern",
                "query",
                "url",
                "prompt",
            ] {
                if let Some(v) = map.get(key) {
                    if let Some(s) = v.as_str().filter(|s| !s.trim().is_empty()) {
                        return s.trim().to_owned();
                    }
                    if let Some(arr) = v.as_array() {
                        let joined = join_string_array(arr);
                        if !joined.is_empty() {
                            return joined;
                        }
                    }
                }
            }
            let mut parts = Vec::with_capacity(map.len());
            for (k, v) in map {
                let rendered = match v {
                    Value::String(s) => s.clone(),
                    other => other.to_string(),
                };
                parts.push(format!("{k}={rendered}"));
            }
            parts.join(", ")
        }
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

fn join_string_array(arr: &[Value]) -> String {
    arr.iter()
        .filter_map(Value::as_str)
        .collect::<Vec<_>>()
        .join(" ")
}

fn extract_path_field(obj: &Value, keys: &[&str]) -> Option<PathBuf> {
    keys.iter()
        .find_map(|k| str_field(obj, k))
        .map(PathBuf::from)
}

fn extract_command_string(val: &Value) -> Option<String> {
    let parsed = parse_maybe_json(val);
    let target = parsed.as_ref().unwrap_or(val);
    match target {
        Value::String(s) if !s.trim().is_empty() => Some(s.trim().to_owned()),
        Value::Object(map) => {
            for key in ["CommandLine", "command", "cmd", "script", "argv"] {
                let Some(v) = map.get(key) else { continue };
                if let Some(s) = v.as_str().filter(|s| !s.trim().is_empty()) {
                    return Some(s.trim().to_owned());
                }
                if let Some(arr) = v.as_array() {
                    let joined = join_string_array(arr);
                    if !joined.is_empty() {
                        return Some(joined);
                    }
                }
            }
            None
        }
        _ => None,
    }
}

fn extract_apply_patch_paths(patch_text: &str) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    for line in patch_text.lines() {
        let trimmed = line.trim();
        let candidate = trimmed
            .strip_prefix("*** Update File:")
            .or_else(|| trimmed.strip_prefix("*** Add File:"))
            .or_else(|| trimmed.strip_prefix("*** Delete File:"))
            .or_else(|| trimmed.strip_prefix("*** Move to:"));
        if let Some(raw) = candidate {
            let clean = raw.trim();
            if !clean.is_empty() {
                let p = PathBuf::from(clean);
                if !paths.contains(&p) {
                    paths.push(p);
                }
            }
        }
    }
    paths
}

fn extract_codex_tool_touches(name: &str, args: &Value, at: f64, delta: &mut TranscriptDelta) {
    let base = name.strip_prefix("functions.").unwrap_or(name);
    let parsed = parse_maybe_json(args);
    let obj = parsed.as_ref().unwrap_or(args);
    match base {
        "read_file" | "view_file" | "open_file" | "Read" => {
            if let Some(path) =
                extract_path_field(obj, &["path", "file_path", "Path", "TargetFile", "file"])
            {
                delta.file_touches.push(FileTouch {
                    path,
                    access: FileAccess::Read,
                    at: Some(at),
                });
            }
        }
        "write_file" | "edit_file" | "create_file" | "Write" | "Edit" | "MultiEdit" => {
            if let Some(path) =
                extract_path_field(obj, &["path", "file_path", "Path", "TargetFile", "file"])
            {
                delta.file_touches.push(FileTouch {
                    path,
                    access: FileAccess::Write,
                    at: Some(at),
                });
            }
        }
        "apply_patch" => {
            let mut found = Vec::new();
            if let Some(raw) = args.as_str() {
                found.extend(extract_apply_patch_paths(raw));
            }
            if let Some(text) = str_field(obj, "patch").or_else(|| str_field(obj, "input")) {
                for p in extract_apply_patch_paths(text) {
                    if !found.contains(&p) {
                        found.push(p);
                    }
                }
            }
            if let Some(p) = extract_path_field(obj, &["path", "file_path", "Path", "TargetFile"])
                && !found.contains(&p)
            {
                found.push(p);
            }
            for path in found {
                delta.file_touches.push(FileTouch {
                    path,
                    access: FileAccess::Write,
                    at: Some(at),
                });
            }
        }
        "exec" | "shell" | "shell_command" | "exec_command" | "local_shell" | "run_command"
        | "Bash" | "bash" => {
            if let Some(cmd) = extract_command_string(args) {
                delta.command_texts.push((Some(at), cmd));
            }
        }
        _ => {}
    }
}

fn extract_agy_tool_touches(name: &str, params: &Value, at: f64, delta: &mut TranscriptDelta) {
    match name {
        "read_file" | "view_file" => {
            if let Some(path) =
                extract_path_field(params, &["Path", "path", "file_path", "AbsolutePath"])
            {
                delta.file_touches.push(FileTouch {
                    path,
                    access: FileAccess::Read,
                    at: Some(at),
                });
            }
        }
        "write_file" | "edit_file" | "replace_file_content" | "multi_replace_file_content" => {
            if let Some(path) =
                extract_path_field(params, &["Path", "path", "file_path", "TargetFile"])
            {
                delta.file_touches.push(FileTouch {
                    path,
                    access: FileAccess::Write,
                    at: Some(at),
                });
            }
        }
        "run_command" => {
            if let Some(cmd) = extract_command_string(params) {
                delta.command_texts.push((Some(at), cmd));
            }
        }
        _ => {}
    }
}

fn extract_claude_tool_touches(name: &str, input: &Value, at: f64, delta: &mut TranscriptDelta) {
    match name {
        "Read" | "read_file" => {
            if let Some(path) = extract_path_field(input, &["file_path", "path", "Path"]) {
                delta.file_touches.push(FileTouch {
                    path,
                    access: FileAccess::Read,
                    at: Some(at),
                });
            }
        }
        "Write" | "Edit" | "MultiEdit" | "NotebookEdit" | "write_file" | "edit_file" => {
            if let Some(path) =
                extract_path_field(input, &["file_path", "notebook_path", "path", "Path"])
            {
                delta.file_touches.push(FileTouch {
                    path,
                    access: FileAccess::Write,
                    at: Some(at),
                });
            }
        }
        "Bash" => {
            if let Some(cmd) = extract_command_string(input) {
                delta.command_texts.push((Some(at), cmd));
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use std::fs::OpenOptions;
    use std::io::Write;

    use super::*;

    #[test]
    fn line_tailer_waits_for_newline_advances_exact_offset_and_resets_on_truncation() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("stream.jsonl");
        std::fs::write(&file, "first").unwrap();

        let mut tailer = LineTailer::new();
        assert_eq!(tailer.read_new_lines(&file).unwrap(), Vec::<String>::new());
        assert_eq!(tailer.offset(), 0);

        {
            let mut f = OpenOptions::new().append(true).open(&file).unwrap();
            f.write_all(b" line\r\nsecond\npartial").unwrap();
        }
        let lines = tailer.read_new_lines(&file).unwrap();
        assert_eq!(lines, vec!["first line", "second"]);
        assert_eq!(tailer.offset(), "first line\r\nsecond\n".len() as u64);

        {
            let mut f = OpenOptions::new().append(true).open(&file).unwrap();
            f.write_all(b" tail\n").unwrap();
        }
        let lines = tailer.read_new_lines(&file).unwrap();
        assert_eq!(lines, vec!["partial tail"]);
        assert_eq!(
            tailer.offset(),
            "first line\r\nsecond\npartial tail\n".len() as u64
        );

        // Truncate/rotate to a shorter file and verify offset resets to 0.
        std::fs::write(&file, "rotated\n").unwrap();
        let lines = tailer.read_new_lines(&file).unwrap();
        assert_eq!(lines, vec!["rotated"]);
        assert_eq!(tailer.offset(), "rotated\n".len() as u64);

        // Starting at end skips pre-existing lines.
        let mut live = LineTailer::at_end(&file);
        assert_eq!(live.offset(), "rotated\n".len() as u64);
        assert_eq!(live.read_new_lines(&file).unwrap(), Vec::<String>::new());
        {
            let mut f = OpenOptions::new().append(true).open(&file).unwrap();
            f.write_all(b"fresh\n").unwrap();
        }
        assert_eq!(live.read_new_lines(&file).unwrap(), vec!["fresh"]);
    }

    #[test]
    fn codex_reader_parses_metadata_tools_tokens_limits_and_deduplicates_messages() {
        let lines: Vec<String> = vec![
            r#"{"timestamp":"2026-12-01T10:00:00Z","type":"session_meta","payload":{"id":"codex-sess-1","cwd":"/workspace/demo","timestamp":"2026-12-01T09:59:58Z","base_instructions":{"provenance":{"model":"gpt-5.4-codex"}}}}"#.into(),
            r#"{"timestamp":"2026-12-01T10:00:01Z","type":"turn_context","payload":{"cwd":"/workspace/demo","model":"gpt-5.4"}}"#.into(),
            r#"{"timestamp":"2026-12-01T10:00:02Z","type":"response_item","payload":{"type":"message","role":"developer","content":[{"type":"input_text","text":"system rules"}]}}"#.into(),
            r#"{"timestamp":"2026-12-01T10:00:03Z","type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"Run checks"}]}}"#.into(),
            r#"{"timestamp":"2026-12-01T10:00:03Z","type":"event_msg","payload":{"type":"user_message","message":"Run checks"}}"#.into(),
            r#"{"timestamp":"2026-12-01T10:00:04Z","type":"event_msg","payload":{"type":"item_completed","item":{"type":"UserMessage","content":[{"type":"text","text":"Run checks"}]}}}"#.into(),
            r#"{"timestamp":"2026-12-01T10:00:05Z","type":"response_item","payload":{"type":"function_call","call_id":"call-1","name":"functions.exec","arguments":"{\"cmd\":\"cat STATUS.md\"}"}}"#.into(),
            r#"{"timestamp":"2026-12-01T10:00:06Z","type":"response_item","payload":{"type":"function_call_output","call_id":"call-1","output":"ready"}}"#.into(),
            r#"{"timestamp":"2026-12-01T10:00:07Z","type":"response_item","payload":{"type":"custom_tool_call","call_id":"call-2","name":"apply_patch","input":"*** Begin Patch\n*** Update File: /workspace/demo/REPORTS/w1.md\n@@\n+ok\n*** End Patch"}}"#.into(),
            r#"{"timestamp":"2026-12-01T10:00:08Z","type":"response_item","payload":{"type":"custom_tool_call_output","call_id":"call-2","output":[{"type":"output_text","text":"patched"}]}}"#.into(),
            r#"{"timestamp":"2026-12-01T10:00:09Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":1200,"output_tokens":300,"total_tokens":1500}},"rate_limits":{"limit_id":"codex","limit_name":null,"primary":{"used_percent":18.5,"window_minutes":300,"resets_at":1800000000},"secondary":null,"plan_type":"pro"}}}"#.into(),
            r#"{"timestamp":"2026-12-01T10:00:10Z","type":"response_item","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"Checks passed."}]}}"#.into(),
            r#"{"timestamp":"2026-12-01T10:00:10Z","type":"event_msg","payload":{"type":"agent_message","message":"Checks passed."}}"#.into(),
            r#"{"timestamp":"2026-12-01T10:00:11Z","type":"event_msg","payload":{"type":"task_complete"}}"#.into(),
        ];

        let mut reader = TranscriptReader::new(AgentKind::Codex);
        let delta = reader.parse_lines(&lines, 999.0);

        assert_eq!(delta.session_id.as_deref(), Some("codex-sess-1"));
        assert_eq!(delta.model.as_deref(), Some("gpt-5.4"));
        assert_eq!(delta.cwd, Some(PathBuf::from("/workspace/demo")));
        assert_eq!(delta.started_at, codex::epoch("2026-12-01T09:59:58Z"));
        assert_eq!(
            delta.tokens,
            Some(TokenUsage {
                input_tokens: 1200,
                output_tokens: 300,
                total_tokens: 1500
            })
        );
        assert_eq!(delta.rate_limits.len(), 1);
        assert_eq!(delta.rate_limits[0].0, "codex");
        assert_eq!(
            delta.rate_limits[0]
                .2
                .primary
                .as_ref()
                .and_then(|w| w.used_percent),
            Some(18.5)
        );
        assert!(delta.clean_completion);

        // Developer message excluded; duplicate user/assistant event_msg entries collapsed.
        let summary: Vec<(FeedKind, Option<&str>, &str)> = delta
            .items
            .iter()
            .map(|i| (i.kind, i.tool.as_deref(), i.text.as_str()))
            .collect();
        assert_eq!(
            summary,
            vec![
                (FeedKind::Prompt, None, "Run checks"),
                (FeedKind::ToolCall, Some("functions.exec"), "cat STATUS.md"),
                (FeedKind::ToolResult, Some("functions.exec"), "ready"),
                (
                    FeedKind::ToolCall,
                    Some("apply_patch"),
                    "*** Begin Patch\n*** Update File: /workspace/demo/REPORTS/w1.md\n@@\n+ok\n*** End Patch",
                ),
                (FeedKind::ToolResult, Some("apply_patch"), "patched"),
                (FeedKind::Reply, None, "Checks passed."),
            ]
        );
        assert_eq!(delta.command_texts.len(), 1);
        assert_eq!(delta.command_texts[0].1, "cat STATUS.md");
        assert_eq!(delta.file_touches.len(), 1);
        assert_eq!(
            delta.file_touches[0].path,
            PathBuf::from("/workspace/demo/REPORTS/w1.md")
        );
        assert_eq!(delta.file_touches[0].access, FileAccess::Write);
    }

    #[test]
    fn agy_reader_parses_init_steps_tools_touches_usage_and_result() {
        let lines: Vec<String> = vec![
            "starting agy runtime preamble".into(),
            r#"{"event":"init","conversation_id":"conv-42","init":{"model":"gemini-3-pro","cwd":"/workspace/proj"}}"#.into(),
            r#"{"event":"step_update","step_update":{"step_index":0,"step_type":"user_input","text":"Inspect board"}}"#.into(),
            r#"{"event":"step_update","step_update":{"step_index":1,"step_type":"tool","state":"ACTIVE","tool_name":"read_file","tool_info":{"name":"read_file","parameters":{"Path":"/workspace/proj/BOARD.md"}}}}"#.into(),
            r#"{"event":"step_update","step_update":{"step_index":1,"step_type":"tool","state":"DONE","tool_name":"read_file","tool_info":{"name":"read_file","parameters":{"Path":"/workspace/proj/BOARD.md"},"output":"line one"}}}"#.into(),
            r#"{"event":"step_update","step_update":{"step_index":2,"step_type":"tool","state":"ERROR","tool_name":"run_command","tool_info":{"name":"run_command","parameters":{"CommandLine":"echo ok >> BOARD.md"},"error":"exit 1"}}}"#.into(),
            r#"{"event":"step_update","step_update":{"step_index":3,"step_type":"agent_response","usage":{"input_tokens":500,"output_tokens":120,"total_tokens":620}}}"#.into(),
            r#"{"event":"result","result":{"status":"SUCCESS","response":"Board reviewed.","usage":{"input_tokens":500,"output_tokens":150,"total_tokens":650}}}"#.into(),
        ];

        let mut reader = TranscriptReader::new(AgentKind::Agy);
        let delta = reader.parse_lines(&lines, 100.0);

        assert_eq!(delta.session_id.as_deref(), Some("conv-42"));
        assert_eq!(delta.model.as_deref(), Some("gemini-3-pro"));
        assert_eq!(delta.cwd, Some(PathBuf::from("/workspace/proj")));
        assert_eq!(
            delta.tokens,
            Some(TokenUsage {
                input_tokens: 500,
                output_tokens: 150,
                total_tokens: 650
            })
        );
        assert!(delta.clean_completion);

        let summary: Vec<(FeedKind, Option<&str>, bool, &str)> = delta
            .items
            .iter()
            .map(|i| (i.kind, i.tool.as_deref(), i.is_error, i.text.as_str()))
            .collect();
        assert_eq!(
            summary,
            vec![
                (FeedKind::Prompt, None, false, "Inspect board"),
                (
                    FeedKind::ToolCall,
                    Some("read_file"),
                    false,
                    "/workspace/proj/BOARD.md"
                ),
                (FeedKind::ToolResult, Some("read_file"), false, "line one"),
                (
                    FeedKind::ToolCall,
                    Some("run_command"),
                    false,
                    "echo ok >> BOARD.md"
                ),
                (FeedKind::ToolResult, Some("run_command"), true, "exit 1"),
                (FeedKind::Reply, None, false, "Board reviewed."),
            ]
        );
        assert_eq!(delta.file_touches.len(), 1);
        assert_eq!(
            delta.file_touches[0].path,
            PathBuf::from("/workspace/proj/BOARD.md")
        );
        assert_eq!(delta.file_touches[0].access, FileAccess::Read);
        assert_eq!(
            delta.command_texts,
            vec![(Some(100.0), "echo ok >> BOARD.md".to_owned())]
        );
    }

    #[test]
    fn claude_reader_deduplicates_tokens_tracks_subagents_and_parses_plain_output() {
        let lines: Vec<String> = vec![
            r#"{"timestamp":"2026-12-01T11:00:00Z","type":"attachment","sessionId":"cl-1","cwd":"/workspace/app","attachment":{"type":"model","identity":{"modelId":"claude-opus-4-6"}}}"#.into(),
            r#"{"timestamp":"2026-12-01T11:00:01Z","type":"user","isMeta":true,"message":{"content":"hidden meta"}}"#.into(),
            r#"{"timestamp":"2026-12-01T11:00:02Z","type":"user","message":{"content":"Audit tests and spawn worker"}}"#.into(),
            r#"{"timestamp":"2026-12-01T11:00:03Z","type":"assistant","message":{"id":"msg_1","model":"claude-opus-4-6","usage":{"input_tokens":100,"cache_read_input_tokens":400,"cache_creation_input_tokens":50,"output_tokens":20},"content":[{"type":"text","text":"Starting audit."}]}}"#.into(),
            r#"{"timestamp":"2026-12-01T11:00:04Z","type":"assistant","message":{"id":"msg_1","model":"claude-opus-4-6","usage":{"input_tokens":100,"cache_read_input_tokens":400,"cache_creation_input_tokens":50,"output_tokens":80},"content":[{"type":"tool_use","id":"tu-read","name":"Read","input":{"file_path":"/workspace/app/STATUS.md"}},{"type":"tool_use","id":"tu-async","name":"Agent","input":{"description":"Run worker","model":"claude-sonnet-4-6","prompt":"Check crate"}}]}}"#.into(),
            r#"{"timestamp":"2026-12-01T11:00:05Z","type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"tu-read","is_error":true,"content":[{"type":"text","text":"not found"}]}]}}"#.into(),
            r#"{"timestamp":"2026-12-01T11:00:06Z","type":"user","toolUseResult":{"status":"async_launched","agentId":"agent-async-1","description":"Run worker","resolvedModel":"claude-sonnet-4-6","prompt":"Check crate","outputFile":"/tmp/claude-501/tasks/agent-async-1.output"},"message":{"content":[{"type":"tool_result","tool_use_id":"tu-async","is_error":false,"content":"launched"}]}}"#.into(),
            r#"{"timestamp":"2026-12-01T11:00:07Z","type":"assistant","message":{"id":"msg_2","model":"<synthetic>","usage":{"input_tokens":200,"cache_read_input_tokens":0,"cache_creation_input_tokens":0,"output_tokens":30},"content":[{"type":"tool_use","id":"tu-sync","name":"Task","input":{"description":"Sync helper","prompt":"Summarize"}}]}}"#.into(),
            r#"{"timestamp":"2026-12-01T11:00:09Z","type":"user","toolUseResult":{"status":"completed","agentId":"agent-sync-2","resolvedModel":"claude-haiku-4-5","outputFile":"/tmp/claude-501/tasks/agent-sync-2.output"},"message":{"content":[{"type":"tool_result","tool_use_id":"tu-sync","is_error":false,"content":"summary ready"}]}}"#.into(),
            r#"{"timestamp":"2026-12-01T11:00:10Z","type":"system","subtype":"turn_duration"}"#.into(),
        ];

        let mut reader = TranscriptReader::new(AgentKind::Claude);
        let delta = reader.parse_lines(&lines, 500.0);

        assert_eq!(delta.session_id.as_deref(), Some("cl-1"));
        assert_eq!(delta.model.as_deref(), Some("claude-opus-4-6"));
        assert_eq!(delta.cwd, Some(PathBuf::from("/workspace/app")));
        assert!(delta.clean_completion);
        // msg_1 counted once: input=550, output=max(20,80)=80; msg_2: input=200, output=30 -> 750 / 110 / 860.
        assert_eq!(
            delta.tokens,
            Some(TokenUsage {
                input_tokens: 750,
                output_tokens: 110,
                total_tokens: 860
            })
        );

        // Verify Read touch and is_error tool_result.
        assert_eq!(delta.file_touches.len(), 1);
        assert_eq!(
            delta.file_touches[0].path,
            PathBuf::from("/workspace/app/STATUS.md")
        );
        assert_eq!(delta.file_touches[0].access, FileAccess::Read);
        let err_res = delta
            .items
            .iter()
            .find(|i| i.kind == FeedKind::ToolResult && i.tool.as_deref() == Some("Read"))
            .expect("Read tool result");
        assert!(err_res.is_error);
        assert_eq!(err_res.text, "not found");

        // Subagent lifecycle: initial async spawn, async launch with outputFile, initial sync spawn, sync completion.
        assert_eq!(delta.subagents.len(), 4);
        assert_eq!(delta.subagents[0].tool_use_id, "tu-async");
        assert!(!delta.subagents[0].finished);
        assert_eq!(delta.subagents[1].tool_use_id, "tu-async");
        assert_eq!(
            delta.subagents[1].agent_id.as_deref(),
            Some("agent-async-1")
        );
        assert_eq!(
            delta.subagents[1].output_file,
            Some(PathBuf::from("/tmp/claude-501/tasks/agent-async-1.output"))
        );
        assert!(!delta.subagents[1].finished);
        assert_eq!(delta.subagents[2].tool_use_id, "tu-sync");
        assert!(!delta.subagents[2].finished);
        assert_eq!(delta.subagents[3].tool_use_id, "tu-sync");
        assert_eq!(delta.subagents[3].agent_id.as_deref(), Some("agent-sync-2"));
        assert_eq!(
            delta.subagents[3].model.as_deref(),
            Some("claude-haiku-4-5")
        );
        assert!(delta.subagents[3].finished);
        assert!(!delta.subagents[3].is_error);

        // Plain-text subagent `.output` lines parse cleanly as Reply items.
        let mut sub_reader = TranscriptReader::new(AgentKind::Claude);
        let sub_delta = sub_reader.parse_lines(&["worker stdout line".to_owned()], 600.0);
        assert_eq!(sub_delta.items.len(), 1);
        assert_eq!(sub_delta.items[0].kind, FeedKind::Reply);
        assert_eq!(sub_delta.items[0].text, "worker stdout line");
    }

    #[test]
    fn poll_reads_incrementally_from_file() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("agy.out");
        std::fs::write(
            &file,
            "{\"event\":\"init\",\"conversation_id\":\"c1\",\"init\":{\"model\":\"gemini-3-flash\"}}\n{\"event\":\"result\"",
        )
        .unwrap();

        let mut reader = TranscriptReader::new(AgentKind::Agy);
        let d1 = reader.poll(&file, 10.0).unwrap();
        assert_eq!(d1.session_id.as_deref(), Some("c1"));
        assert_eq!(d1.model.as_deref(), Some("gemini-3-flash"));
        assert!(!d1.clean_completion);

        {
            let mut f = OpenOptions::new().append(true).open(&file).unwrap();
            f.write_all(b",\"result\":{\"status\":\"SUCCESS\",\"response\":\"Done\"}}\n")
                .unwrap();
        }
        let d2 = reader.poll(&file, 12.0).unwrap();
        assert!(d2.clean_completion);
        assert_eq!(d2.items.len(), 1);
        assert_eq!(d2.items[0].kind, FeedKind::Reply);
        assert_eq!(d2.items[0].text, "Done");
    }

    #[test]
    fn codex_and_agy_cover_settings_usage_records_and_direct_file_tools() {
        let codex_lines: Vec<String> = vec![
            r#"{"timestamp":"2026-12-01T12:00:00Z","type":"event_msg","payload":{"type":"thread_settings_applied","thread_settings":{"model":"gpt-5.4-mini","cwd":"/workspace/alt"}}}"#.into(),
            r#"{"timestamp":"2026-12-01T12:00:01Z","type":"response_item","payload":{"type":"function_call","call_id":"c1","name":"read_file","arguments":"{\"path\":\"/workspace/alt/STATUS.md\"}"}}"#.into(),
            r#"{"timestamp":"2026-12-01T12:00:02Z","type":"response_item","payload":{"type":"function_call","call_id":"c2","name":"write_file","arguments":"{\"path\":\"/workspace/alt/OUT.md\",\"content\":\"ok\"}"}}"#.into(),
            r#"{"timestamp":"2026-12-01T12:00:03Z","type":"token_usage_record","payload":{"model":"gpt-5.4-mini","thread_token_usage":{"input_tokens":40,"output_tokens":10}}}"#.into(),
        ];
        let mut codex_reader = TranscriptReader::new(AgentKind::Codex);
        let cd = codex_reader.parse_lines(&codex_lines, 1.0);
        assert_eq!(cd.model.as_deref(), Some("gpt-5.4-mini"));
        assert_eq!(cd.cwd, Some(PathBuf::from("/workspace/alt")));
        assert_eq!(
            cd.tokens,
            Some(TokenUsage {
                input_tokens: 40,
                output_tokens: 10,
                total_tokens: 50
            })
        );
        assert_eq!(cd.file_touches.len(), 2);
        assert_eq!(cd.file_touches[0].access, FileAccess::Read);
        assert_eq!(cd.file_touches[1].access, FileAccess::Write);

        // agy DONE without prior ACTIVE emits both ToolCall and ToolResult and records Write touch.
        let agy_lines: Vec<String> = vec![
            r#"{"event":"step_update","step_update":{"step_index":5,"step_type":"tool","state":"DONE","tool_name":"write_file","tool_info":{"name":"write_file","parameters":{"Path":"/workspace/alt/REPORT.md"},"output":"wrote"}}}"#.into(),
        ];
        let mut agy_reader = TranscriptReader::new(AgentKind::Agy);
        let ad = agy_reader.parse_lines(&agy_lines, 2.0);
        assert_eq!(ad.items.len(), 2);
        assert_eq!(ad.items[0].kind, FeedKind::ToolCall);
        assert_eq!(ad.items[1].kind, FeedKind::ToolResult);
        assert_eq!(ad.file_touches.len(), 1);
        assert_eq!(ad.file_touches[0].access, FileAccess::Write);

        // Claude Write/Edit/Bash and JSONL subagent `.output` lines.
        let claude_sub_lines: Vec<String> = vec![
            r#"{"timestamp":"2026-12-01T12:01:00Z","type":"assistant","message":{"id":"sub-1","model":"claude-sonnet-4-6","usage":{"input_tokens":50,"output_tokens":15},"content":[{"type":"tool_use","id":"t1","name":"Edit","input":{"file_path":"/workspace/alt/STATUS.md"}},{"type":"tool_use","id":"t2","name":"Bash","input":{"command":"cat STATUS.md"}}]}}"#.into(),
        ];
        let mut claude_reader = TranscriptReader::new(AgentKind::Claude);
        let cld = claude_reader.parse_lines(&claude_sub_lines, 3.0);
        assert_eq!(cld.file_touches.len(), 1);
        assert_eq!(cld.file_touches[0].access, FileAccess::Write);
        assert_eq!(cld.command_texts.len(), 1);
        assert_eq!(cld.command_texts[0].1, "cat STATUS.md");
    }

    #[test]
    fn agy_reader_accumulates_streaming_text_deltas_and_multi_step_token_usage() {
        let lines: Vec<String> = vec![
            r#"{"event":"step_update","step_update":{"step_index":1,"state":"ACTIVE","step_type":"agent_response","text_delta":"First part, "}}"#.into(),
            r#"{"event":"step_update","step_update":{"step_index":1,"state":"DONE","step_type":"agent_response","text_delta":"second part.","usage":{"input_tokens":100,"output_tokens":30,"total_tokens":130}}}"#.into(),
            r#"{"event":"step_update","step_update":{"step_index":2,"state":"DONE","step_type":"agent_response","text_delta":"Next turn reply.","usage":{"input_tokens":200,"output_tokens":50,"total_tokens":250}}}"#.into(),
        ];
        let mut reader = TranscriptReader::new(AgentKind::Agy);
        let delta = reader.parse_lines(&lines, 10.0);
        assert_eq!(delta.items.len(), 2);
        assert_eq!(delta.items[0].kind, FeedKind::Reply);
        assert_eq!(delta.items[0].text, "First part, second part.");
        assert_eq!(delta.items[1].kind, FeedKind::Reply);
        assert_eq!(delta.items[1].text, "Next turn reply.");
        assert_eq!(
            delta.tokens,
            Some(TokenUsage {
                input_tokens: 300,
                output_tokens: 80,
                total_tokens: 380,
            })
        );
    }

    #[test]
    fn transcript_reader_bootstraps_oversized_session_from_header_and_tail_then_tails_incrementally()
     {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("oversized-claude.jsonl");
        let mut raw = String::with_capacity((codex::TAIL as usize) + 128 * 1024);

        // Header line at byte 0 holds sessionId, cwd, and initial timestamp.
        raw.push_str(
            r#"{"timestamp":"2026-11-25T10:00:00Z","sessionId":"ses-huge","cwd":"/workspace/synth","type":"ai-title"}"#,
        );
        raw.push('\n');

        // Historical middle lines exceeding `codex::TAIL` so early middle entries fall before the tail window.
        let filler = "x".repeat(4096);
        while raw.len() < 128 * 1024 {
            raw.push_str(&format!(
                r#"{{"timestamp":"2026-11-25T10:01:00Z","type":"user","message":{{"content":"old-{filler}"}}}}"#
            ));
            raw.push('\n');
        }
        let after_old = raw.len();
        while raw.len() < after_old + (codex::TAIL as usize) + 32 * 1024 {
            raw.push_str(&format!(
                r#"{{"timestamp":"2026-12-08T18:00:00Z","type":"custom-title","pad":"{filler}"}}"#
            ));
            raw.push('\n');
        }

        // Active tail lines within the last `codex::TAIL` bytes.
        raw.push_str(
            r#"{"timestamp":"2026-12-08T19:00:00Z","type":"user","message":{"content":"Recent live prompt"}}"#,
        );
        raw.push('\n');
        raw.push_str(
            r#"{"timestamp":"2026-12-08T19:00:02Z","type":"assistant","message":{"id":"m-tail","model":"claude-opus-4-6","usage":{"input_tokens":500,"output_tokens":120},"content":[{"type":"text","text":"Recent live reply"}]}}"#,
        );
        raw.push('\n');
        // Incomplete trailing line without terminating newline.
        raw.push_str(
            r#"{"timestamp":"2026-12-08T19:00:05Z","type":"user","message":{"content":"Pending partial"}}"#,
        );
        std::fs::write(&file, &raw).unwrap();

        let mut reader = TranscriptReader::new(AgentKind::Claude);
        let first = reader.poll(&file, 100.0).unwrap();
        assert_eq!(first.session_id.as_deref(), Some("ses-huge"));
        assert_eq!(first.cwd, Some(PathBuf::from("/workspace/synth")));
        assert_eq!(first.model.as_deref(), Some("claude-opus-4-6"));
        assert_eq!(
            first.tokens,
            Some(TokenUsage {
                input_tokens: 500,
                output_tokens: 120,
                total_tokens: 620,
            })
        );
        assert!(
            !first.items.iter().any(|i| i.text.starts_with("old-")),
            "distant middle history before TAIL window should be skipped"
        );
        assert_eq!(first.items.len(), 2);
        assert_eq!(first.items[0].kind, FeedKind::Prompt);
        assert_eq!(first.items[0].text, "Recent live prompt");
        assert_eq!(first.items[1].kind, FeedKind::Reply);
        assert_eq!(first.items[1].text, "Recent live reply");

        // Complete the trailing partial line and append a large incremental live line (> TAIL).
        let big_live = "y".repeat((codex::TAIL as usize) + 1024);
        {
            let mut f = OpenOptions::new().append(true).open(&file).unwrap();
            writeln!(f).unwrap();
            writeln!(
                f,
                r#"{{"timestamp":"2026-12-08T19:00:06Z","type":"assistant","message":{{"id":"m-big","model":"claude-opus-4-6","content":[{{"type":"text","text":"{big_live}"}}]}}}}"#
            )
            .unwrap();
        }
        let second = reader.poll(&file, 101.0).unwrap();
        assert_eq!(second.items.len(), 2);
        assert_eq!(second.items[0].text, "Pending partial");
        assert_eq!(second.items[1].text.len(), big_live.len());
    }
}
