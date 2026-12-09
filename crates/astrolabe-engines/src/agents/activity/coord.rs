//! Watched coordination file settings, byte-offset tailing, writer/reader
//! message attribution, and `notify` filesystem watching.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::Write;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use notify::{EventKind, RecommendedWatcher, RecursiveMode, Watcher as _};
use serde::Deserialize;

use crate::agents::activity::model::{AgentId, AgentMessage, MessageKind};
use crate::agents::activity::readers::{FileAccess, FileTouch, LineTailer};
use crate::agents::paths;

#[derive(Debug, Default, Deserialize)]
struct ActivitySettings {
    #[serde(default)]
    watched_files: Vec<String>,
}

/// Formats `path` with a leading `~` when it resides under `home`.
pub fn tilde_with(path: &Path, home: &Path) -> String {
    match path.strip_prefix(home) {
        Ok(rest) if rest.as_os_str().is_empty() => "~".to_owned(),
        Ok(rest) => format!("~/{}", rest.display()),
        Err(_) => path.display().to_string(),
    }
}

/// Loads configured watched coordination file paths from `settings_path`,
/// expanding leading `~` against `home`. Returns an empty list if missing or invalid.
pub fn load_watched_files(settings_path: &Path, home: &Path) -> Vec<PathBuf> {
    let Ok(text) = std::fs::read_to_string(settings_path) else {
        return Vec::new();
    };
    let Ok(parsed) = toml::from_str::<ActivitySettings>(&text) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for raw in parsed.watched_files {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        let expanded = paths::expand_tilde(trimmed, home);
        if !out.contains(&expanded) {
            out.push(expanded);
        }
    }
    out
}

/// Atomically persists `paths` into `settings_path` as `watched_files = [...]`,
/// encoding paths under `home` with `~`.
pub fn save_watched_files(
    settings_path: &Path,
    home: &Path,
    paths_to_save: &[PathBuf],
) -> Result<(), String> {
    let mut encoded = Vec::new();
    for p in paths_to_save {
        let t = tilde_with(p, home);
        if !t.is_empty() && !encoded.contains(&t) {
            encoded.push(t);
        }
    }

    let mut document = std::fs::read_to_string(settings_path)
        .ok()
        .and_then(|text| text.parse::<toml_edit::DocumentMut>().ok())
        .unwrap_or_default();

    let mut array = toml_edit::Array::new();
    for entry in &encoded {
        array.push(entry.as_str());
    }
    document["watched_files"] = toml_edit::value(array);
    let mut content = document.to_string();
    if !content.ends_with('\n') {
        content.push('\n');
    }

    write_atomic(settings_path, &content)
}

fn write_atomic(destination: &Path, content: &str) -> Result<(), String> {
    let parent = destination
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    std::fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;

    static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);
    let (temporary, mut file) = loop {
        let name = format!(
            ".astrolabe-activity-{}-{}.tmp",
            std::process::id(),
            NEXT_TEMP.fetch_add(1, Ordering::Relaxed)
        );
        let candidate = parent.join(name);
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(file) => break (candidate, file),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(format!("{}: {e}", candidate.display())),
        }
    };

    let write_res = (|| {
        file.write_all(content.as_bytes())?;
        file.sync_all()?;
        std::fs::rename(&temporary, destination)
    })();

    if let Err(e) = write_res {
        let _ = std::fs::remove_file(&temporary);
        return Err(format!("{}: {e}", destination.display()));
    }
    Ok(())
}

#[derive(Clone, Debug)]
struct HistoryEntry {
    seq: u64,
    writer: AgentId,
    text: String,
}

#[derive(Clone, Debug)]
struct WatchedEntry {
    display_path: PathBuf,
    match_key: PathBuf,
    tailer: LineTailer,
    last_writer: Option<(AgentId, f64)>,
    readers: BTreeMap<AgentId, u64>,
    history: Vec<HistoryEntry>,
    next_seq: u64,
    pending_unattributed: Vec<(String, f64)>,
}

/// Tracks watched coordination files, agent read/write touches, and emitted
/// directed [`AgentMessage`] records.
#[derive(Clone, Debug, Default)]
pub struct CoordinationTracker {
    entries: Vec<WatchedEntry>,
}

impl CoordinationTracker {
    /// Creates an empty coordination tracker with no watched files.
    pub fn new() -> Self {
        Self::default()
    }

    /// Configured watched file paths in order.
    pub fn watched_files(&self) -> Vec<PathBuf> {
        self.entries
            .iter()
            .map(|e| e.display_path.clone())
            .collect()
    }

    /// Replaces the set of watched coordination files, preserving state for paths
    /// that stay watched.
    ///
    /// When `start_at_end` is `true` (live mode), newly added existing files start
    /// tailing at EOF; when `false` (deterministic tests), they start at byte 0.
    pub fn set_watched_files(&mut self, files: Vec<PathBuf>, start_at_end: bool) {
        let mut old_entries = std::mem::take(&mut self.entries);
        let mut seen_keys: HashSet<PathBuf> = HashSet::new();
        let mut updated = Vec::new();

        for file in files {
            let key = normalize_path(&file);
            if !seen_keys.insert(key.clone()) {
                continue;
            }
            if let Some(pos) = old_entries.iter().position(|e| {
                e.match_key == key
                    || e.display_path == file
                    || normalize_path(&e.display_path) == key
            }) {
                let mut existing = old_entries.remove(pos);
                existing.display_path = file;
                existing.match_key = key;
                updated.push(existing);
            } else {
                let tailer = if start_at_end {
                    LineTailer::at_end(&file)
                } else {
                    LineTailer::new()
                };
                updated.push(WatchedEntry {
                    display_path: file,
                    match_key: key,
                    tailer,
                    last_writer: None,
                    readers: BTreeMap::new(),
                    history: Vec::new(),
                    next_seq: 0,
                    pending_unattributed: Vec::new(),
                });
            }
        }
        self.entries = updated;
    }

    /// Records a structured read or write tool touch on a file path, emitting any
    /// newly attributable or newly consumed [`AgentMessage`]s.
    pub fn record_touch(
        &mut self,
        agent_id: &AgentId,
        cwd: Option<&Path>,
        touch: &FileTouch,
        now: f64,
        next_msg_id: &mut u64,
    ) -> Vec<AgentMessage> {
        let Some(idx) = self.find_entry(&touch.path, cwd) else {
            return Vec::new();
        };
        let entry = &mut self.entries[idx];
        let mut emitted = Vec::new();
        let at = touch.at.unwrap_or(now);

        match touch.access {
            FileAccess::Write => {
                entry.last_writer = Some((agent_id.clone(), at));
                let pending = std::mem::take(&mut entry.pending_unattributed);
                for (text, pending_at) in pending {
                    record_history_and_deliver(
                        entry,
                        agent_id,
                        text,
                        pending_at.max(at),
                        next_msg_id,
                        &mut emitted,
                    );
                }
            }
            FileAccess::Read => {
                let cursor = entry.readers.entry(agent_id.clone()).or_insert(0);
                for item in &entry.history {
                    if item.seq > *cursor {
                        if &item.writer != agent_id {
                            let id = *next_msg_id;
                            *next_msg_id += 1;
                            emitted.push(AgentMessage {
                                id,
                                from: item.writer.clone(),
                                to: agent_id.clone(),
                                kind: MessageKind::CoordinationFile {
                                    path: entry.display_path.clone(),
                                },
                                text: item.text.clone(),
                                at: now,
                            });
                        }
                        *cursor = item.seq;
                    }
                }
            }
        }
        emitted
    }

    /// Inspects a shell command string for reads or writes referencing any watched
    /// file and delegates matched accesses to [`Self::record_touch`].
    pub fn record_command(
        &mut self,
        agent_id: &AgentId,
        cwd: Option<&Path>,
        command: &str,
        now: f64,
        next_msg_id: &mut u64,
    ) -> Vec<AgentMessage> {
        if self.entries.is_empty() || command.trim().is_empty() {
            return Vec::new();
        }
        let mut touches = Vec::new();
        extract_shell_touches(command, &mut touches);
        let mut seen: Vec<(PathBuf, FileAccess)> = Vec::new();
        let mut emitted = Vec::new();
        for (raw_path, access) in touches {
            let path = PathBuf::from(&raw_path);
            let Some(idx) = self.find_entry(&path, cwd) else {
                continue;
            };
            let canonical_target = self.entries[idx].display_path.clone();
            if seen
                .iter()
                .any(|(p, a)| p == &canonical_target && *a == access)
            {
                continue;
            }
            seen.push((canonical_target.clone(), access));
            let touch = FileTouch {
                path: canonical_target,
                access,
                at: Some(now),
            };
            emitted.extend(self.record_touch(agent_id, cwd, &touch, now, next_msg_id));
        }
        emitted
    }

    /// Polls every existing watched file for newly appended lines and emits
    /// directed messages to currently registered readers.
    pub fn poll_files(
        &mut self,
        fallback_writer: Option<&AgentId>,
        now: f64,
        next_msg_id: &mut u64,
    ) -> Vec<AgentMessage> {
        let mut emitted = Vec::new();
        for entry in &mut self.entries {
            let Ok(lines) = entry.tailer.read_new_lines(&entry.display_path) else {
                continue;
            };
            let non_blank: Vec<&str> = lines
                .iter()
                .filter(|line| !line.trim().is_empty())
                .map(|line| line.trim_end())
                .collect();
            if non_blank.is_empty() {
                continue;
            }
            let text = non_blank.join("\n");
            let writer = entry
                .last_writer
                .as_ref()
                .map(|(id, _)| id.clone())
                .or_else(|| fallback_writer.cloned());
            if let Some(writer) = writer {
                let pending = std::mem::take(&mut entry.pending_unattributed);
                for (pending_text, pending_at) in pending {
                    record_history_and_deliver(
                        entry,
                        &writer,
                        pending_text,
                        pending_at,
                        next_msg_id,
                        &mut emitted,
                    );
                }
                record_history_and_deliver(entry, &writer, text, now, next_msg_id, &mut emitted);
            } else {
                entry.pending_unattributed.push((text, now));
            }
        }
        emitted
    }

    fn find_entry(&mut self, candidate: &Path, cwd: Option<&Path>) -> Option<usize> {
        let expanded = expand_candidate_path(candidate, cwd);
        let norm = normalize_path(&expanded);
        if let Some(idx) = self
            .entries
            .iter()
            .position(|e| e.match_key == norm || e.display_path == expanded)
        {
            return Some(idx);
        }
        for (idx, entry) in self.entries.iter_mut().enumerate() {
            let refreshed = normalize_path(&entry.display_path);
            if refreshed == norm {
                entry.match_key = refreshed;
                return Some(idx);
            }
        }
        None
    }
}

fn record_history_and_deliver(
    entry: &mut WatchedEntry,
    writer: &AgentId,
    text: String,
    at: f64,
    next_msg_id: &mut u64,
    out: &mut Vec<AgentMessage>,
) {
    entry.next_seq += 1;
    let seq = entry.next_seq;
    entry.history.push(HistoryEntry {
        seq,
        writer: writer.clone(),
        text: text.clone(),
    });
    for (reader, cursor) in &mut entry.readers {
        if reader != writer {
            let id = *next_msg_id;
            *next_msg_id += 1;
            out.push(AgentMessage {
                id,
                from: writer.clone(),
                to: reader.clone(),
                kind: MessageKind::CoordinationFile {
                    path: entry.display_path.clone(),
                },
                text: text.clone(),
                at,
            });
        }
        *cursor = seq;
    }
}

fn expand_candidate_path(candidate: &Path, cwd: Option<&Path>) -> PathBuf {
    let maybe_tilde = candidate
        .to_str()
        .map(|s| paths::expand_tilde(s, &paths::home()));
    let path = maybe_tilde.as_deref().unwrap_or(candidate);
    if path.is_absolute() {
        path.to_path_buf()
    } else if let Some(dir) = cwd {
        dir.join(path)
    } else {
        path.to_path_buf()
    }
}

/// Normalizes a path by canonicalizing its longest existing ancestor and
/// lexically resolving any remaining tail components.
pub(crate) fn normalize_path(path: &Path) -> PathBuf {
    let lexical = lexical_normalize(path);
    if let Ok(canon) = std::fs::canonicalize(&lexical) {
        return canon;
    }
    let mut tail: Vec<std::ffi::OsString> = Vec::new();
    let mut cur = lexical.as_path();
    while let Some(name) = cur.file_name() {
        tail.push(name.to_os_string());
        let Some(parent) = cur.parent() else { break };
        cur = parent;
        if let Ok(canon_parent) = std::fs::canonicalize(cur) {
            let mut out = canon_parent;
            for part in tail.into_iter().rev() {
                out.push(part);
            }
            return out;
        }
    }
    lexical
}

/// Extracts normalized write-redirection file targets (`>`, `>>`, `&>`) from a
/// shell command, tracking inline `cd <dir>` working-directory changes and
/// nested `sh`/`bash`/`zsh -c` invocations.
pub(crate) fn extract_shell_write_redirects(
    command: &str,
    base_cwd: Option<&Path>,
    home: &Path,
) -> Vec<PathBuf> {
    fn walk(input: &str, mut effective_cwd: Option<PathBuf>, home: &Path, out: &mut Vec<PathBuf>) {
        let tokens = tokenize_shell(input);
        for segment in tokens.split(|t| matches!(t, ShellTok::Sep)) {
            if segment.is_empty() {
                continue;
            }
            let mut words: Vec<&str> = Vec::new();
            let mut i = 0;
            while i < segment.len() {
                match &segment[i] {
                    ShellTok::WriteRedir => {
                        if let Some(ShellTok::Word(target)) = segment.get(i + 1) {
                            if target.contains('$') {
                                i += 2;
                                continue;
                            }
                            let expanded = paths::expand_tilde(target, home);
                            let resolved = if expanded.is_absolute() {
                                expanded
                            } else if let Some(dir) = effective_cwd.as_deref() {
                                dir.join(expanded)
                            } else {
                                expanded
                            };
                            if resolved != Path::new("/dev") && !resolved.starts_with("/dev/") {
                                let norm = normalize_path(&resolved);
                                if !out.contains(&norm) {
                                    out.push(norm);
                                }
                            }
                            i += 2;
                            continue;
                        }
                    }
                    ShellTok::ReadRedir => {
                        if matches!(segment.get(i + 1), Some(ShellTok::Word(_))) {
                            i += 2;
                            continue;
                        }
                    }
                    ShellTok::Word(w) => words.push(w.as_str()),
                    ShellTok::Sep => {}
                }
                i += 1;
            }

            let mut start = 0;
            while start < words.len() {
                let w = words[start];
                if w == "env" || (w.contains('=') && !w.starts_with('/') && !w.starts_with('.')) {
                    start += 1;
                } else {
                    break;
                }
            }
            let cmd_words = &words[start..];
            let Some(&raw_cmd) = cmd_words.first() else {
                continue;
            };
            let cmd = Path::new(raw_cmd)
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or(raw_cmd);
            let args = &cmd_words[1..];

            match cmd {
                "cd" => {
                    if let Some(&dir_arg) = args.iter().find(|a| !a.starts_with('-')) {
                        let expanded = paths::expand_tilde(dir_arg, home);
                        effective_cwd = Some(if expanded.is_absolute() {
                            normalize_path(&expanded)
                        } else if let Some(cur) = effective_cwd.as_deref() {
                            normalize_path(&cur.join(expanded))
                        } else {
                            normalize_path(&expanded)
                        });
                    }
                }
                "sh" | "bash" | "zsh" => {
                    for pair in args.windows(2) {
                        if pair[0].starts_with('-') && pair[0].contains('c') {
                            walk(pair[1], effective_cwd.clone(), home, out);
                        }
                    }
                }
                _ => {}
            }
        }
    }

    let mut out = Vec::new();
    walk(command, base_cwd.map(Path::to_path_buf), home, &mut out);
    out
}

fn lexical_normalize(path: &Path) -> PathBuf {
    let mut parts: Vec<Component<'_>> = Vec::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => match parts.last() {
                Some(Component::Normal(_)) => {
                    parts.pop();
                }
                Some(Component::RootDir | Component::Prefix(_)) => {}
                _ => parts.push(component),
            },
            _ => parts.push(component),
        }
    }
    let mut out = PathBuf::new();
    if parts.is_empty() {
        out.push(".");
    } else {
        for part in parts {
            out.push(part.as_os_str());
        }
    }
    out
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum ShellTok {
    Word(String),
    WriteRedir,
    ReadRedir,
    Sep,
}

fn tokenize_shell(input: &str) -> Vec<ShellTok> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut chars = input.chars().peekable();
    let mut in_single = false;
    let mut in_double = false;

    let flush = |cur: &mut String, out: &mut Vec<ShellTok>| {
        if !cur.is_empty() {
            out.push(ShellTok::Word(std::mem::take(cur)));
        }
    };

    while let Some(ch) = chars.next() {
        if in_single {
            if ch == '\'' {
                in_single = false;
            } else {
                cur.push(ch);
            }
            continue;
        }
        if in_double {
            if ch == '"' {
                in_double = false;
            } else if ch == '\\' {
                if let Some(next) = chars.next()
                    && next != '\n'
                {
                    cur.push(next);
                }
            } else {
                cur.push(ch);
            }
            continue;
        }
        match ch {
            '\'' => in_single = true,
            '"' => in_double = true,
            '\\' => {
                if let Some(next) = chars.next()
                    && next != '\n'
                {
                    cur.push(next);
                }
            }
            '(' | ')' => {
                flush(&mut cur, &mut out);
                out.push(ShellTok::Sep);
            }
            c if c.is_whitespace() => {
                if c == '\n' {
                    flush(&mut cur, &mut out);
                    out.push(ShellTok::Sep);
                } else {
                    flush(&mut cur, &mut out);
                }
            }
            ';' | '|' => {
                flush(&mut cur, &mut out);
                if ch == '|' && chars.peek() == Some(&'|') {
                    chars.next();
                }
                out.push(ShellTok::Sep);
            }
            '&' => {
                if chars.peek() == Some(&'>') {
                    flush(&mut cur, &mut out);
                    chars.next();
                    if chars.peek() == Some(&'>') {
                        chars.next();
                    }
                    out.push(ShellTok::WriteRedir);
                } else if chars.peek() == Some(&'&') {
                    flush(&mut cur, &mut out);
                    chars.next();
                    out.push(ShellTok::Sep);
                } else {
                    flush(&mut cur, &mut out);
                    out.push(ShellTok::Sep);
                }
            }
            '>' => {
                if matches!(cur.as_str(), "1" | "2") {
                    cur.clear();
                } else {
                    flush(&mut cur, &mut out);
                }
                if matches!(chars.peek(), Some('>' | '|')) {
                    chars.next();
                }
                if chars.peek() == Some(&'&') {
                    chars.next();
                    while chars.peek().is_some_and(char::is_ascii_digit) {
                        chars.next();
                    }
                } else {
                    out.push(ShellTok::WriteRedir);
                }
            }
            '<' => {
                if cur == "0" {
                    cur.clear();
                } else {
                    flush(&mut cur, &mut out);
                }
                if chars.peek() == Some(&'<') {
                    chars.next();
                    out.push(ShellTok::Sep);
                } else {
                    out.push(ShellTok::ReadRedir);
                }
            }
            other => cur.push(other),
        }
    }
    flush(&mut cur, &mut out);
    out
}

fn extract_shell_touches(command: &str, out: &mut Vec<(String, FileAccess)>) {
    let tokens = tokenize_shell(command);
    for segment in tokens.split(|t| matches!(t, ShellTok::Sep)) {
        if segment.is_empty() {
            continue;
        }
        let mut words: Vec<&str> = Vec::new();
        let mut i = 0;
        while i < segment.len() {
            match &segment[i] {
                ShellTok::WriteRedir => {
                    if let Some(ShellTok::Word(target)) = segment.get(i + 1) {
                        out.push((target.clone(), FileAccess::Write));
                        i += 2;
                        continue;
                    }
                }
                ShellTok::ReadRedir => {
                    if let Some(ShellTok::Word(target)) = segment.get(i + 1) {
                        out.push((target.clone(), FileAccess::Read));
                        i += 2;
                        continue;
                    }
                }
                ShellTok::Word(w) => words.push(w.as_str()),
                ShellTok::Sep => {}
            }
            i += 1;
        }

        // Skip leading `env` and inline `VAR=value` assignments.
        let mut start = 0;
        while start < words.len() {
            let w = words[start];
            if w == "env" || (w.contains('=') && !w.starts_with('/') && !w.starts_with('.')) {
                start += 1;
            } else {
                break;
            }
        }
        let cmd_words = &words[start..];
        let Some(&raw_cmd) = cmd_words.first() else {
            continue;
        };
        let cmd = Path::new(raw_cmd)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or(raw_cmd);
        let args = &cmd_words[1..];

        match cmd {
            "sh" | "bash" | "zsh" => {
                for pair in args.windows(2) {
                    if pair[0].starts_with('-') && pair[0].contains('c') {
                        extract_shell_touches(pair[1], out);
                    }
                }
            }
            "tee" | "touch" | "truncate" => {
                for &arg in args {
                    if !arg.starts_with('-') {
                        out.push((arg.to_owned(), FileAccess::Write));
                    }
                }
            }
            "cp" | "mv" => {
                let paths: Vec<&str> = args
                    .iter()
                    .copied()
                    .filter(|a| !a.starts_with('-'))
                    .collect();
                if paths.len() >= 2 {
                    for &src in &paths[..paths.len() - 1] {
                        out.push((src.to_owned(), FileAccess::Read));
                    }
                    out.push((paths[paths.len() - 1].to_owned(), FileAccess::Write));
                }
            }
            "sed" => {
                let in_place = args
                    .iter()
                    .any(|a| a.starts_with("-i") || *a == "--in-place");
                let access = if in_place {
                    FileAccess::Write
                } else {
                    FileAccess::Read
                };
                for &arg in args {
                    if !arg.starts_with('-') {
                        out.push((arg.to_owned(), access));
                    }
                }
            }
            "cat" | "head" | "tail" | "less" | "more" | "wc" | "nl" | "bat" | "grep" | "rg"
            | "awk" => {
                for &arg in args {
                    if !arg.starts_with('-') {
                        out.push((arg.to_owned(), FileAccess::Read));
                    }
                }
            }
            _ => {}
        }
    }
}

/// Filesystem events surfaced by [`FileTailWatcher`] for watched transcripts
/// and coordination files.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FileWatchEvent {
    /// One or more paths under a watched target were created or modified.
    Changed(Vec<PathBuf>),
    /// The underlying watcher reported an error or overflow; callers should poll all files.
    Rescan,
}

/// Dynamic wrapper around `notify::RecommendedWatcher` that watches a mutable
/// set of transcript directories and individual files and forwards write/create
/// events directly to a callback.
pub struct FileTailWatcher {
    watcher: RecommendedWatcher,
    watched: HashMap<PathBuf, RecursiveMode>,
}

impl FileTailWatcher {
    /// Starts a `notify` watcher invoking `on_event` on create, modify, or rescan events.
    pub fn new(on_event: impl Fn(FileWatchEvent) + Send + 'static) -> Result<Self, String> {
        let watcher =
            notify::recommended_watcher(move |res: notify::Result<notify::Event>| match res {
                Err(_) => on_event(FileWatchEvent::Rescan),
                Ok(event) if event.need_rescan() => on_event(FileWatchEvent::Rescan),
                Ok(event) => {
                    if matches!(
                        event.kind,
                        EventKind::Create(_) | EventKind::Modify(_) | EventKind::Any
                    ) && !event.paths.is_empty()
                    {
                        on_event(FileWatchEvent::Changed(event.paths));
                    }
                }
            })
            .map_err(|e| e.to_string())?;
        Ok(Self {
            watcher,
            watched: HashMap::new(),
        })
    }

    /// Watches an existing directory either recursively or non-recursively.
    pub fn watch_dir(&mut self, dir: &Path, recursive: bool) -> Result<(), String> {
        let target = std::fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
        let mode = if recursive {
            RecursiveMode::Recursive
        } else {
            RecursiveMode::NonRecursive
        };
        if self.watched.get(&target) == Some(&mode) {
            return Ok(());
        }
        if self.watched.contains_key(&target) {
            let _ = self.watcher.unwatch(&target);
        }
        self.watcher
            .watch(&target, mode)
            .map_err(|e| format!("{}: {e}", target.display()))?;
        self.watched.insert(target, mode);
        Ok(())
    }

    /// Watches a file by registering its nearest existing parent directory so
    /// creation, appends, and atomic renames all trigger callbacks.
    pub fn watch_file(&mut self, file: &Path) -> Result<(), String> {
        let Some((dir, mode)) = watch_target_for_file(file) else {
            return Err(format!(
                "{}: no existing parent directory to watch",
                file.display()
            ));
        };
        self.watch_dir(&dir, matches!(mode, RecursiveMode::Recursive))
    }

    /// Stops watching a previously registered root path.
    pub fn unwatch(&mut self, path: &Path) -> Result<(), String> {
        let target = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        if self.watched.remove(&target).is_some() {
            self.watcher
                .unwatch(&target)
                .map_err(|e| format!("{}: {e}", target.display()))?;
        }
        Ok(())
    }

    /// Reconciles the active watch set against `recursive_dirs` and `files`,
    /// removing stale watches and skipping paths that cannot yet be watched.
    pub fn set_targets(&mut self, recursive_dirs: &[PathBuf], files: &[PathBuf]) {
        let mut desired: HashMap<PathBuf, RecursiveMode> = HashMap::new();
        for dir in recursive_dirs {
            if dir.is_dir() {
                let canon = std::fs::canonicalize(dir).unwrap_or_else(|_| dir.clone());
                desired.insert(canon, RecursiveMode::Recursive);
            }
        }
        for file in files {
            if let Some((dir, mode)) = watch_target_for_file(file) {
                desired
                    .entry(dir)
                    .and_modify(|existing| {
                        if matches!(mode, RecursiveMode::Recursive) {
                            *existing = RecursiveMode::Recursive;
                        }
                    })
                    .or_insert(mode);
            }
        }

        // Drop paths already covered by a recursive ancestor in `desired`.
        let recursive_roots: HashSet<PathBuf> = desired
            .iter()
            .filter(|(_, m)| matches!(m, RecursiveMode::Recursive))
            .map(|(p, _)| p.clone())
            .collect();
        desired.retain(|path, _| {
            !path
                .ancestors()
                .skip(1)
                .any(|anc| recursive_roots.contains(anc))
        });

        let to_remove: Vec<PathBuf> = self
            .watched
            .iter()
            .filter(|(p, m)| desired.get(*p) != Some(*m))
            .map(|(p, _)| p.clone())
            .collect();
        for gone in to_remove {
            let _ = self.watcher.unwatch(&gone);
            self.watched.remove(&gone);
        }

        for (path, mode) in desired {
            if self.watched.get(&path) == Some(&mode) {
                continue;
            }
            if self.watcher.watch(&path, mode).is_ok() {
                self.watched.insert(path, mode);
            }
        }
    }

    /// Currently watched root directories.
    pub fn watched_roots(&self) -> Vec<PathBuf> {
        let mut roots: Vec<PathBuf> = self.watched.keys().cloned().collect();
        roots.sort();
        roots
    }
}

fn watch_target_for_file(file: &Path) -> Option<(PathBuf, RecursiveMode)> {
    if file.is_dir() {
        let canon = std::fs::canonicalize(file).unwrap_or_else(|_| file.to_path_buf());
        return Some((canon, RecursiveMode::NonRecursive));
    }
    if let Some(parent) = file.parent().filter(|p| p.is_dir()) {
        let canon = std::fs::canonicalize(parent).unwrap_or_else(|_| parent.to_path_buf());
        return Some((canon, RecursiveMode::NonRecursive));
    }
    let home_canon = std::fs::canonicalize(paths::home()).ok();
    for ancestor in file.ancestors().skip(1) {
        if !ancestor.is_dir() {
            continue;
        }
        let canon = std::fs::canonicalize(ancestor).unwrap_or_else(|_| ancestor.to_path_buf());
        if canon == Path::new("/") || home_canon.as_deref() == Some(canon.as_path()) {
            return None;
        }
        return Some((canon, RecursiveMode::Recursive));
    }
    None
}

#[cfg(test)]
mod tests {
    use std::fs::OpenOptions;
    use std::io::Write;
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    use super::*;

    #[test]
    fn activity_toml_round_trips_with_tilde_and_deduplicates() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home/tester");
        let settings = dir.path().join("support/Astrolabe/agents/activity.toml");

        let paths_in = vec![
            home.join("workspace/scratch/STATUS.md"),
            PathBuf::from("/opt/shared/BOARD.md"),
            home.join("workspace/scratch/STATUS.md"),
        ];
        save_watched_files(&settings, &home, &paths_in).unwrap();

        let raw = std::fs::read_to_string(&settings).unwrap();
        assert!(
            raw.contains(
                "watched_files = [\"~/workspace/scratch/STATUS.md\", \"/opt/shared/BOARD.md\"]"
            ),
            "{raw}"
        );

        let loaded = load_watched_files(&settings, &home);
        assert_eq!(
            loaded,
            vec![
                home.join("workspace/scratch/STATUS.md"),
                PathBuf::from("/opt/shared/BOARD.md")
            ]
        );

        // Missing file returns empty list cleanly.
        assert_eq!(
            load_watched_files(&dir.path().join("missing.toml"), &home),
            Vec::<PathBuf>::new()
        );
    }

    #[test]
    fn shared_board_emits_immediate_messages_to_registered_readers() {
        let dir = tempfile::tempdir().unwrap();
        let board = dir.path().join("STATUS.md");
        std::fs::write(&board, "").unwrap();

        let lead = AgentId::new("lead");
        let worker_a = AgentId::new("worker-a");
        let worker_b = AgentId::new("worker-b");
        let mut next_id = 1;

        let mut tracker = CoordinationTracker::new();
        tracker.set_watched_files(vec![board.clone()], false);

        // Lead and worker-b inspect the board via structured touch and shell command.
        assert!(
            tracker
                .record_touch(
                    &lead,
                    None,
                    &FileTouch {
                        path: board.clone(),
                        access: FileAccess::Read,
                        at: Some(10.0)
                    },
                    10.0,
                    &mut next_id,
                )
                .is_empty()
        );
        assert!(
            tracker
                .record_command(
                    &worker_b,
                    Some(dir.path()),
                    "cat STATUS.md",
                    11.0,
                    &mut next_id
                )
                .is_empty()
        );

        // Worker-a appends via shell command redirection.
        assert!(
            tracker
                .record_command(
                    &worker_a,
                    Some(dir.path()),
                    "bash -lc 'echo \"worker-a: build green\" >> STATUS.md'",
                    12.0,
                    &mut next_id,
                )
                .is_empty()
        );
        {
            let mut f = OpenOptions::new().append(true).open(&board).unwrap();
            f.write_all(b"worker-a: build green\n").unwrap();
        }

        let msgs = tracker.poll_files(None, 13.0, &mut next_id);
        assert_eq!(msgs.len(), 2);
        assert_eq!(msgs[0].id, 1);
        assert_eq!(msgs[0].from, worker_a);
        assert_eq!(msgs[0].to, lead);
        assert_eq!(
            msgs[0].kind,
            MessageKind::CoordinationFile {
                path: board.clone()
            }
        );
        assert_eq!(msgs[0].text, "worker-a: build green");
        assert_eq!(msgs[1].id, 2);
        assert_eq!(msgs[1].from, worker_a);
        assert_eq!(msgs[1].to, worker_b);
        assert_eq!(msgs[1].text, "worker-a: build green");

        // Re-reading with no new appends emits no duplicate messages.
        assert!(
            tracker
                .record_command(
                    &lead,
                    Some(dir.path()),
                    "head -n 20 STATUS.md",
                    14.0,
                    &mut next_id
                )
                .is_empty()
        );
    }

    #[test]
    fn report_handoff_delivers_message_when_reader_reads_after_writer_appends() {
        let dir = tempfile::tempdir().unwrap();
        let report = dir.path().join("REPORTS/worker.md");
        let worker = AgentId::new("worker-1");
        let lead = AgentId::new("lead");
        let mut next_id = 10;

        let mut tracker = CoordinationTracker::new();
        // Configure watch BEFORE the file or REPORTS directory exists.
        tracker.set_watched_files(vec![report.clone()], true);
        assert!(tracker.poll_files(None, 20.0, &mut next_id).is_empty());

        // Worker creates and writes the report.
        std::fs::create_dir_all(report.parent().unwrap()).unwrap();
        std::fs::write(&report, "# Worker Report\n\nAll tests passed.\n").unwrap();
        assert!(
            tracker
                .record_touch(
                    &worker,
                    None,
                    &FileTouch {
                        path: report.clone(),
                        access: FileAccess::Write,
                        at: Some(21.0)
                    },
                    21.0,
                    &mut next_id,
                )
                .is_empty()
        );
        // No readers registered yet, so poll buffers history without emitting.
        assert!(tracker.poll_files(None, 22.0, &mut next_id).is_empty());

        // Lead reads the report moments later using a relative path against cwd.
        let msgs = tracker.record_touch(
            &lead,
            Some(dir.path()),
            &FileTouch {
                path: PathBuf::from("REPORTS/worker.md"),
                access: FileAccess::Read,
                at: Some(25.0),
            },
            25.0,
            &mut next_id,
        );
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0].id, 10);
        assert_eq!(msgs[0].from, worker);
        assert_eq!(msgs[0].to, lead);
        assert_eq!(
            msgs[0].kind,
            MessageKind::CoordinationFile {
                path: report.clone()
            }
        );
        assert_eq!(msgs[0].text, "# Worker Report\nAll tests passed.");

        // Second read by lead does not duplicate the already-delivered message.
        assert!(
            tracker
                .record_touch(
                    &lead,
                    Some(dir.path()),
                    &FileTouch {
                        path: PathBuf::from("REPORTS/worker.md"),
                        access: FileAccess::Read,
                        at: Some(26.0)
                    },
                    26.0,
                    &mut next_id,
                )
                .is_empty()
        );
    }

    #[test]
    fn notify_before_write_touch_reconciles_without_dropping_messages() {
        let dir = tempfile::tempdir().unwrap();
        let board = dir.path().join("BOARD.md");
        std::fs::write(&board, "").unwrap();

        let lead = AgentId::new("lead");
        let worker = AgentId::new("worker-2");
        let mut next_id = 1;

        let mut tracker = CoordinationTracker::new();
        tracker.set_watched_files(vec![board.clone()], false);
        assert!(
            tracker
                .record_command(
                    &lead,
                    Some(dir.path()),
                    "tail -f BOARD.md",
                    1.0,
                    &mut next_id
                )
                .is_empty()
        );

        // Disk append happens and poll_files runs BEFORE the writer's transcript flushes.
        std::fs::write(&board, "step 2 complete\n").unwrap();
        assert!(tracker.poll_files(None, 2.0, &mut next_id).is_empty());

        // Write touch arrives right afterward and reconciles the buffered line.
        let msgs = tracker.record_command(
            &worker,
            Some(dir.path()),
            "echo 'step 2 complete' | tee -a BOARD.md",
            2.1,
            &mut next_id,
        );
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0].from, worker);
        assert_eq!(msgs[0].to, lead);
        assert_eq!(msgs[0].text, "step 2 complete");
    }

    #[test]
    fn poll_files_uses_fallback_writer_and_shell_cp_mv_redirections() {
        let dir = tempfile::tempdir().unwrap();
        let board = dir.path().join("BOARD.md");
        let draft = dir.path().join("draft.md");
        std::fs::write(&board, "").unwrap();
        std::fs::write(&draft, "from draft\n").unwrap();

        let lead = AgentId::new("lead");
        let worker_fd = AgentId::new("worker-fd");
        let worker_cp = AgentId::new("worker-cp");
        let mut next_id = 1;

        let mut tracker = CoordinationTracker::new();
        tracker.set_watched_files(vec![board.clone()], false);
        assert!(
            tracker
                .record_command(
                    &lead,
                    Some(dir.path()),
                    "wc -l < BOARD.md",
                    1.0,
                    &mut next_id
                )
                .is_empty()
        );

        // No write tool touch yet; fallback_writer from libproc attributes the append.
        std::fs::write(&board, "fd line\n").unwrap();
        let msgs = tracker.poll_files(Some(&worker_fd), 2.0, &mut next_id);
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0].from, worker_fd);
        assert_eq!(msgs[0].to, lead);
        assert_eq!(msgs[0].text, "fd line");

        // `cp draft.md BOARD.md` marks worker_cp as the writer of BOARD.md.
        assert!(
            tracker
                .record_command(
                    &worker_cp,
                    Some(dir.path()),
                    "cp draft.md BOARD.md",
                    3.0,
                    &mut next_id
                )
                .is_empty()
        );
        {
            let mut f = OpenOptions::new().append(true).open(&board).unwrap();
            f.write_all(b"copied line\n").unwrap();
        }
        let msgs = tracker.poll_files(None, 4.0, &mut next_id);
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0].from, worker_cp);
        assert_eq!(msgs[0].to, lead);
        assert_eq!(msgs[0].text, "copied line");
    }

    #[test]
    fn file_tail_watcher_reports_file_writes() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let target = root.join("coord.md");
        std::fs::write(&target, "init\n").unwrap();

        let events: Arc<Mutex<Vec<FileWatchEvent>>> = Arc::default();
        let sink = events.clone();
        let mut watcher = FileTailWatcher::new(move |ev| {
            sink.lock().unwrap().push(ev);
        })
        .unwrap();
        watcher.set_targets(&[], std::slice::from_ref(&target));
        assert_eq!(watcher.watched_roots(), vec![root.clone()]);

        // Give FSEvents a brief moment to settle before appending.
        std::thread::sleep(Duration::from_millis(200));
        events.lock().unwrap().clear();

        {
            let mut f = OpenOptions::new().append(true).open(&target).unwrap();
            f.write_all(b"appended line\n").unwrap();
        }

        let deadline = Instant::now() + Duration::from_secs(3);
        let mut observed = false;
        while Instant::now() < deadline {
            let guard = events.lock().unwrap();
            if guard.iter().any(|ev| match ev {
                FileWatchEvent::Changed(paths) => paths.iter().any(|p| p == &target),
                FileWatchEvent::Rescan => true,
            }) {
                observed = true;
                break;
            }
            drop(guard);
            std::thread::sleep(Duration::from_millis(25));
        }
        assert!(
            observed,
            "expected FileTailWatcher event for {}, got {:?}",
            target.display(),
            events.lock().unwrap()
        );
    }
}
