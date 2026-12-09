//! macOS kqueue and sysinfo process tree watcher for local coding agents.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::Duration;

use sysinfo::{Pid, ProcessRefreshKind, ProcessesToUpdate, System, UpdateKind};

use super::model::{AgentId, AgentKind, AgentNode, AgentRunState, LinkState};

/// Process reconciliation interval, matching [`crate::agents::limits::ollama::EVERY`].
pub const RECONCILE_EVERY: Duration = crate::agents::limits::ollama::EVERY;

/// Result of classifying a local process command line as a supported coding agent.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClassifiedAgent {
    pub kind: AgentKind,
    pub label: String,
    pub model: Option<String>,
    pub cwd_override: Option<PathBuf>,
    pub spawn_prompt: Option<String>,
}

/// Raw process metadata captured from the OS process table.
#[derive(Clone, Debug, PartialEq)]
pub struct ObservedProcess {
    pub pid: u32,
    pub ppid: Option<u32>,
    pub exe: Option<PathBuf>,
    pub args: Vec<String>,
    pub cwd: Option<PathBuf>,
    pub started_at: f64,
}

/// Decoded termination status of a watched OS process.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProcExit {
    Clean,
    Failed(i32),
    Unknown,
}

/// Incremental process lifecycle event emitted by [`ProcessWatcher`].
#[derive(Clone, Debug, PartialEq)]
pub enum ProcEvent {
    Upsert(ObservedProcess),
    Exited { pid: u32, exit: ProcExit, at: f64 },
}

/// Decode a Unix `wait(2)` status word (as delivered by macOS `NOTE_EXITSTATUS`)
/// into a [`ProcExit`].
pub fn decode_wait_status(raw: i32) -> ProcExit {
    let signal = raw & 0x7f;
    if signal == 0 {
        let code = (raw >> 8) & 0xff;
        if code == 0 {
            ProcExit::Clean
        } else {
            ProcExit::Failed(code)
        }
    } else if signal != 0x7f {
        ProcExit::Failed(-signal)
    } else {
        ProcExit::Unknown
    }
}

/// Classify a process executable, argument vector, and working directory into a
/// supported local coding agent.
///
/// Processes running inside `probe_dir` or `signin_dir`, RPC daemons, quota
/// probes, and account management commands return `None`.
pub fn classify_command(
    exe: Option<&Path>,
    args: &[String],
    cwd: Option<&Path>,
    probe_dir: &Path,
    signin_dir: &Path,
) -> Option<ClassifiedAgent> {
    if cwd.is_some_and(|dir| is_internal_dir(dir, probe_dir, signin_dir)) {
        return None;
    }

    let prog = program_basename(exe, args);
    let tail = args.get(1..).unwrap_or(&[]);

    if prog == Some("codex") {
        let classified = classify_codex(tail)?;
        if let Some(override_dir) = classified.cwd_override.as_deref() {
            let effective = resolve_cwd(cwd, Some(override_dir));
            if effective
                .as_deref()
                .is_some_and(|dir| is_internal_dir(dir, probe_dir, signin_dir))
            {
                return None;
            }
        }
        return Some(classified);
    }

    if prog == Some("agy") {
        return classify_agy(tail);
    }

    let arg0_name = args
        .first()
        .and_then(|arg0| Path::new(arg0).file_name())
        .and_then(|name| name.to_str())
        .filter(|name| !name.is_empty());
    let exe_name = exe
        .and_then(|path| path.file_name())
        .and_then(|name| name.to_str())
        .filter(|name| !name.is_empty());
    let is_claude_exe =
        exe.is_some_and(|path| path.to_string_lossy().contains("/claude/versions/"));
    let matches_claude =
        prog == Some("claude") || (is_claude_exe && (arg0_name.is_none() || arg0_name == exe_name));
    if matches_claude {
        return classify_claude(tail);
    }

    None
}

fn is_internal_dir(dir: &Path, probe_dir: &Path, signin_dir: &Path) -> bool {
    let under = |root: &Path| !root.as_os_str().is_empty() && dir.starts_with(root);
    under(probe_dir) || under(signin_dir)
}

fn program_basename<'a>(exe: Option<&'a Path>, args: &'a [String]) -> Option<&'a str> {
    args.first()
        .and_then(|arg0| Path::new(arg0).file_name())
        .and_then(|name| name.to_str())
        .filter(|name| !name.is_empty())
        .or_else(|| {
            exe.and_then(|path| path.file_name())
                .and_then(|name| name.to_str())
                .filter(|name| !name.is_empty())
        })
}

fn strip_quotes(value: &str) -> Option<String> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return None;
    }
    let unquoted = if trimmed.len() >= 2
        && ((trimmed.starts_with('"') && trimmed.ends_with('"'))
            || (trimmed.starts_with('\'') && trimmed.ends_with('\'')))
    {
        &trimmed[1..trimmed.len() - 1]
    } else {
        trimmed
    };
    let unquoted = unquoted.trim();
    (!unquoted.is_empty()).then(|| unquoted.to_owned())
}

fn parse_config_model(entry: &str) -> Option<String> {
    let (key, value) = entry.split_once('=')?;
    if key.trim() == "model" {
        strip_quotes(value)
    } else {
        None
    }
}

fn classify_codex(tail: &[String]) -> Option<ClassifiedAgent> {
    let mut saw_exec = false;
    let mut after_double_dash = false;
    let mut model: Option<String> = None;
    let mut cwd_override: Option<PathBuf> = None;
    let mut trailing_prompt: Option<String> = None;

    let mut i = 0;
    while i < tail.len() {
        let arg = &tail[i];
        if !after_double_dash {
            if arg == "--" {
                after_double_dash = true;
                i += 1;
                continue;
            }
            if arg == "--listen" || arg.starts_with("--listen=") {
                return None;
            }
            if arg == "-m" || arg == "--model" {
                if let Some(val) = tail.get(i + 1) {
                    model = strip_quotes(val);
                    i += 2;
                    continue;
                }
                i += 1;
                continue;
            }
            if let Some(val) = arg
                .strip_prefix("-m=")
                .or_else(|| arg.strip_prefix("--model="))
            {
                model = strip_quotes(val);
                i += 1;
                continue;
            }
            if arg == "-c" || arg == "--config" {
                if let Some(val) = tail.get(i + 1) {
                    if let Some(parsed) = parse_config_model(val) {
                        model = Some(parsed);
                    }
                    i += 2;
                    continue;
                }
                i += 1;
                continue;
            }
            if let Some(val) = arg
                .strip_prefix("-c=")
                .or_else(|| arg.strip_prefix("--config="))
            {
                if let Some(parsed) = parse_config_model(val) {
                    model = Some(parsed);
                }
                i += 1;
                continue;
            }
            if arg == "-C" || arg == "--cd" {
                if let Some(val) = tail.get(i + 1) {
                    if let Some(dir) = strip_quotes(val) {
                        cwd_override = Some(PathBuf::from(dir));
                    }
                    i += 2;
                    continue;
                }
                i += 1;
                continue;
            }
            if let Some(val) = arg
                .strip_prefix("-C=")
                .or_else(|| arg.strip_prefix("--cd="))
            {
                if let Some(dir) = strip_quotes(val) {
                    cwd_override = Some(PathBuf::from(dir));
                }
                i += 1;
                continue;
            }
            if is_codex_value_flag(arg) {
                i += if i + 1 < tail.len() { 2 } else { 1 };
                continue;
            }
            if arg.starts_with('-') {
                // Ignore standalone "-" (stdin prompt marker) and unknown boolean/inline flags.
                i += 1;
                continue;
            }
            if !saw_exec {
                if arg == "app-server" {
                    return None;
                }
                if arg == "exec" {
                    saw_exec = true;
                }
                i += 1;
                continue;
            }
            if arg == "app-server" {
                return None;
            }
        }

        if saw_exec && arg != "-" && !arg.is_empty() {
            trailing_prompt = Some(arg.clone());
        }
        i += 1;
    }

    if !saw_exec {
        return None;
    }

    Some(ClassifiedAgent {
        kind: AgentKind::Codex,
        label: AgentKind::Codex.name().to_owned(),
        model,
        cwd_override,
        spawn_prompt: trailing_prompt,
    })
}

fn is_codex_value_flag(arg: &str) -> bool {
    matches!(
        arg,
        "-s" | "--sandbox"
            | "-a"
            | "--ask-for-approval"
            | "-p"
            | "--profile"
            | "-o"
            | "--output-last-message"
            | "--output-schema"
            | "-i"
            | "--image"
            | "--add-dir"
            | "--color"
            | "--local-provider"
            | "--enable"
            | "--disable"
    )
}

fn classify_agy(tail: &[String]) -> Option<ClassifiedAgent> {
    const EXCLUDED_SUBCOMMANDS: &[&str] = &["acp", "login", "auth", "help", "version"];

    let mut after_double_dash = false;
    let mut model: Option<String> = None;
    let mut spawn_prompt: Option<String> = None;
    let mut saw_positional = false;

    let mut i = 0;
    while i < tail.len() {
        let arg = &tail[i];
        if !after_double_dash {
            if arg == "--" {
                after_double_dash = true;
                i += 1;
                continue;
            }
            if arg == "-m" || arg == "--model" {
                if let Some(val) = tail.get(i + 1) {
                    model = strip_quotes(val);
                    i += 2;
                    continue;
                }
                i += 1;
                continue;
            }
            if let Some(val) = arg
                .strip_prefix("-m=")
                .or_else(|| arg.strip_prefix("--model="))
            {
                model = strip_quotes(val);
                i += 1;
                continue;
            }
            if arg == "-p" || arg == "--prompt" {
                if let Some(val) = tail.get(i + 1) {
                    if !val.is_empty() {
                        spawn_prompt = Some(val.clone());
                    }
                    i += 2;
                    continue;
                }
                i += 1;
                continue;
            }
            if let Some(val) = arg
                .strip_prefix("-p=")
                .or_else(|| arg.strip_prefix("--prompt="))
            {
                if !val.is_empty() {
                    spawn_prompt = Some(val.to_owned());
                }
                i += 1;
                continue;
            }
            if is_agy_value_flag(arg) {
                i += if i + 1 < tail.len() { 2 } else { 1 };
                continue;
            }
            if arg.starts_with('-') {
                i += 1;
                continue;
            }
            if !saw_positional {
                saw_positional = true;
                if EXCLUDED_SUBCOMMANDS.contains(&arg.as_str()) {
                    return None;
                }
            }
        }
        i += 1;
    }

    Some(ClassifiedAgent {
        kind: AgentKind::Agy,
        label: AgentKind::Agy.name().to_owned(),
        model,
        cwd_override: None,
        spawn_prompt,
    })
}

fn is_agy_value_flag(arg: &str) -> bool {
    matches!(
        arg,
        "--print-timeout"
            | "--output-format"
            | "--add-dir"
            | "--cwd"
            | "--resume"
            | "--session-id"
            | "--max-turns"
            | "--permission-mode"
            | "--allowedTools"
            | "--disallowedTools"
            | "--append-system-prompt"
            | "--system-prompt"
            | "--mcp-config"
            | "--settings"
            | "--profile"
            | "--effort"
    )
}

fn classify_claude(tail: &[String]) -> Option<ClassifiedAgent> {
    const EXCLUDED_SUBCOMMANDS: &[&str] = &[
        "auth", "login", "logout", "update", "doctor", "mcp", "plugin", "install",
    ];

    let mut after_double_dash = false;
    let mut model: Option<String> = None;
    let mut spawn_prompt: Option<String> = None;
    let mut saw_print = false;
    let mut saw_positional = false;

    let mut i = 0;
    while i < tail.len() {
        let arg = &tail[i];
        if !after_double_dash {
            if arg == "--" {
                after_double_dash = true;
                i += 1;
                continue;
            }
            if arg == "--safe-mode" || arg == "--ripgrep" {
                return None;
            }
            if arg == "-m" || arg == "--model" {
                if let Some(val) = tail.get(i + 1) {
                    model = strip_quotes(val);
                    i += 2;
                    continue;
                }
                i += 1;
                continue;
            }
            if let Some(val) = arg
                .strip_prefix("-m=")
                .or_else(|| arg.strip_prefix("--model="))
            {
                model = strip_quotes(val);
                i += 1;
                continue;
            }
            if arg == "-p" || arg == "--print" {
                saw_print = true;
                if let Some(next) = tail.get(i + 1)
                    && !next.is_empty()
                    && !next.starts_with('-')
                {
                    spawn_prompt = Some(next.clone());
                    i += 2;
                    continue;
                }
                i += 1;
                continue;
            }
            if let Some(val) = arg
                .strip_prefix("-p=")
                .or_else(|| arg.strip_prefix("--print="))
            {
                saw_print = true;
                if !val.is_empty() {
                    spawn_prompt = Some(val.to_owned());
                }
                i += 1;
                continue;
            }
            if is_claude_value_flag(arg) {
                i += if i + 1 < tail.len() { 2 } else { 1 };
                continue;
            }
            if arg.starts_with('-') {
                i += 1;
                continue;
            }
            if !saw_positional && !saw_print {
                saw_positional = true;
                if EXCLUDED_SUBCOMMANDS.contains(&arg.as_str()) {
                    return None;
                }
            } else if saw_print && spawn_prompt.is_none() && !arg.is_empty() {
                spawn_prompt = Some(arg.clone());
            }
        } else if saw_print && spawn_prompt.is_none() && !arg.is_empty() {
            spawn_prompt = Some(arg.clone());
        }
        i += 1;
    }

    Some(ClassifiedAgent {
        kind: AgentKind::Claude,
        label: AgentKind::Claude.name().to_owned(),
        model,
        cwd_override: None,
        spawn_prompt,
    })
}

fn is_claude_value_flag(arg: &str) -> bool {
    matches!(
        arg,
        "--output-format"
            | "--input-format"
            | "--resume"
            | "-r"
            | "--session-id"
            | "--add-dir"
            | "--permission-mode"
            | "--max-turns"
            | "--allowedTools"
            | "--disallowedTools"
            | "--append-system-prompt"
            | "--system-prompt"
            | "--mcp-config"
            | "--settings"
            | "--fallback-model"
            | "--agent"
            | "--effort"
    )
}

fn resolve_cwd(cwd: Option<&Path>, cwd_override: Option<&Path>) -> Option<PathBuf> {
    match (cwd, cwd_override) {
        (_, Some(override_dir)) if override_dir.is_absolute() => Some(override_dir.to_path_buf()),
        (Some(base), Some(override_dir)) => Some(base.join(override_dir)),
        (None, Some(override_dir)) => Some(override_dir.to_path_buf()),
        (Some(base), None) => Some(base.to_path_buf()),
        (None, None) => None,
    }
}

/// Pure in-memory process table that tracks parent-child spawn relationships
/// across all user processes and maintains [`AgentNode`] records for coding agents.
#[derive(Clone, Debug)]
pub struct ProcessTable {
    probe_dir: PathBuf,
    signin_dir: PathBuf,
    parent_map: HashMap<u32, u32>,
    active_pid_to_id: HashMap<u32, AgentId>,
    exited_pid_history: HashMap<u32, Vec<(f64, AgentId)>>,
    last_exited_at: HashMap<u32, f64>,
    nodes: BTreeMap<AgentId, AgentNode>,
    spawn_prompts: BTreeMap<AgentId, String>,
}

impl Default for ProcessTable {
    fn default() -> Self {
        Self::new(
            crate::agents::paths::probe_dir(),
            crate::agents::paths::signin_dir(),
        )
    }
}

impl ProcessTable {
    pub fn new(probe_dir: PathBuf, signin_dir: PathBuf) -> Self {
        Self {
            probe_dir,
            signin_dir,
            parent_map: HashMap::new(),
            active_pid_to_id: HashMap::new(),
            exited_pid_history: HashMap::new(),
            last_exited_at: HashMap::new(),
            nodes: BTreeMap::new(),
            spawn_prompts: BTreeMap::new(),
        }
    }

    /// Apply a single [`ProcEvent`] to the table.
    pub fn apply(&mut self, event: ProcEvent) {
        match event {
            ProcEvent::Upsert(obs) => self.upsert(obs),
            ProcEvent::Exited { pid, exit, at } => self.mark_exited(pid, exit, at),
        }
    }

    /// Apply a batch of [`ProcEvent`] values in order.
    pub fn apply_batch(&mut self, events: impl IntoIterator<Item = ProcEvent>) {
        for event in events {
            self.apply(event);
        }
    }

    /// Mark any still-`Running` OS-PID node whose `pid` is absent from
    /// `live_pids` as exited with [`ProcExit::Unknown`].
    pub fn reconcile_live_pids(&mut self, live_pids: &HashSet<u32>, now: f64) {
        let missing: Vec<u32> = self
            .active_pid_to_id
            .keys()
            .copied()
            .filter(|pid| !live_pids.contains(pid))
            .collect();
        for pid in missing {
            self.mark_exited(pid, ProcExit::Unknown, now);
        }
    }

    /// Return the owning agent for `pid`, walking upward through recorded
    /// parent PIDs until an active or previously observed ancestor agent matches.
    pub fn resolve_owner_agent(&self, pid: u32) -> Option<AgentId> {
        let mut visited = HashSet::new();
        let mut cur = pid;
        while cur != 0 && visited.insert(cur) {
            if let Some(id) = self.active_pid_to_id.get(&cur) {
                return Some(id.clone());
            }
            if let Some((_, id)) = self
                .exited_pid_history
                .get(&cur)
                .and_then(|hist| hist.last())
            {
                return Some(id.clone());
            }
            let Some(&parent) = self.parent_map.get(&cur) else {
                break;
            };
            cur = parent;
        }
        None
    }

    pub fn nodes(&self) -> &BTreeMap<AgentId, AgentNode> {
        &self.nodes
    }

    pub fn nodes_mut(&mut self) -> &mut BTreeMap<AgentId, AgentNode> {
        &mut self.nodes
    }

    pub fn active_pid_to_id(&self) -> &HashMap<u32, AgentId> {
        &self.active_pid_to_id
    }

    pub fn parent_map(&self) -> &HashMap<u32, u32> {
        &self.parent_map
    }

    pub fn spawn_prompts(&self) -> &BTreeMap<AgentId, String> {
        &self.spawn_prompts
    }

    pub fn spawn_prompt(&self, id: &AgentId) -> Option<&str> {
        self.spawn_prompts.get(id).map(String::as_str)
    }

    pub fn agent_for_pid(&self, pid: u32) -> Option<&AgentNode> {
        let id = self.active_pid_to_id.get(&pid)?;
        self.nodes.get(id)
    }

    fn upsert(&mut self, obs: ObservedProcess) {
        let reused_after_exit = self
            .last_exited_at
            .get(&obs.pid)
            .is_some_and(|&at| obs.started_at > at);
        if let Some(ppid) = obs.ppid
            && ppid != 0
        {
            let keep_prior_parent = !reused_after_exit
                && ppid == 1
                && self
                    .parent_map
                    .get(&obs.pid)
                    .is_some_and(|&existing| existing != 1);
            if !keep_prior_parent {
                self.parent_map.insert(obs.pid, ppid);
            }
        }

        let Some(classified) = classify_command(
            obs.exe.as_deref(),
            &obs.args,
            obs.cwd.as_deref(),
            &self.probe_dir,
            &self.signin_dir,
        ) else {
            // A newly recorded intermediate shell may complete a parent chain for
            // already-observed child agents in out-of-order snapshots.
            self.refresh_unresolved_parents();
            return;
        };

        let id = AgentId::new(format!("pid:{}:{}", obs.pid, obs.started_at as u64));

        // If this PID belonged to an earlier agent incarnation whose exit event
        // was missed, close the prior record before inserting the new one.
        if let Some(prev_id) = self.active_pid_to_id.get(&obs.pid)
            && prev_id != &id
        {
            self.mark_exited(obs.pid, ProcExit::Unknown, obs.started_at);
        }

        let effective_cwd = resolve_cwd(obs.cwd.as_deref(), classified.cwd_override.as_deref());
        let parent_id = self.resolve_parent_agent(obs.pid, obs.ppid, obs.started_at, &id);

        if let Some(prompt) = classified.spawn_prompt {
            self.spawn_prompts.entry(id.clone()).or_insert(prompt);
        }

        self.active_pid_to_id.insert(obs.pid, id.clone());
        self.nodes
            .entry(id.clone())
            .and_modify(|node| {
                node.kind = classified.kind;
                node.label = classified.label.clone();
                if classified.model.is_some() {
                    node.model = classified.model.clone();
                }
                if effective_cwd.is_some() {
                    node.cwd = effective_cwd.clone();
                }
                if node.parent_id.is_none() && parent_id.is_some() {
                    node.parent_id = parent_id.clone();
                }
            })
            .or_insert_with(|| AgentNode {
                id,
                pid: Some(obs.pid),
                parent_id,
                kind: classified.kind,
                label: classified.label,
                model: classified.model,
                state: AgentRunState::Running,
                started_at: obs.started_at,
                ended_at: None,
                cwd: effective_cwd,
                link: LinkState::Unlinked,
                tokens: None,
                feed: Vec::new(),
            });

        self.refresh_unresolved_parents();
    }

    fn mark_exited(&mut self, pid: u32, exit: ProcExit, at: f64) {
        self.last_exited_at.insert(pid, at);
        let Some(id) = self.active_pid_to_id.remove(&pid) else {
            return;
        };
        let Some(node) = self.nodes.get_mut(&id) else {
            return;
        };
        let started_at = node.started_at;
        if node.state == AgentRunState::Running {
            node.state = match exit {
                ProcExit::Clean => AgentRunState::Finished,
                ProcExit::Failed(_) | ProcExit::Unknown => AgentRunState::Died,
            };
            node.ended_at = Some(at);
        }
        self.exited_pid_history
            .entry(pid)
            .or_default()
            .push((started_at, id));
    }

    fn resolve_parent_agent(
        &self,
        child_pid: u32,
        fallback_ppid: Option<u32>,
        child_started_at: f64,
        self_id: &AgentId,
    ) -> Option<AgentId> {
        let mut visited = HashSet::new();
        visited.insert(child_pid);

        let mut cur = self.parent_map.get(&child_pid).copied().or(fallback_ppid)?;
        while cur != 0 && visited.insert(cur) {
            if let Some(id) = self.active_pid_to_id.get(&cur)
                && id != self_id
            {
                return Some(id.clone());
            }
            if let Some(hist) = self.exited_pid_history.get(&cur)
                && let Some((_, id)) = hist
                    .iter()
                    .rev()
                    .find(|(started, id)| *started <= child_started_at && id != self_id)
            {
                return Some(id.clone());
            }
            let Some(&next) = self.parent_map.get(&cur) else {
                break;
            };
            cur = next;
        }
        None
    }

    fn refresh_unresolved_parents(&mut self) {
        let updates: Vec<(AgentId, AgentId)> = self
            .nodes
            .values()
            .filter(|node| node.parent_id.is_none())
            .filter_map(|node| {
                let pid = node.pid?;
                let parent = self.resolve_parent_agent(pid, None, node.started_at, &node.id)?;
                Some((node.id.clone(), parent))
            })
            .collect();

        for (child_id, parent_id) in updates {
            if let Some(node) = self.nodes.get_mut(&child_id) {
                node.parent_id = Some(parent_id);
            }
        }
    }
}

fn process_refresh_kind() -> ProcessRefreshKind {
    ProcessRefreshKind::nothing()
        .with_cmd(UpdateKind::Always)
        .with_exe(UpdateKind::Always)
        .with_cwd(UpdateKind::Always)
        .with_user(UpdateKind::OnlyIfNotSet)
        .without_tasks()
}

#[cfg(unix)]
fn is_same_uid(proc_info: &sysinfo::Process, euid: libc::uid_t) -> bool {
    proc_info
        .effective_user_id()
        .is_some_and(|uid| **uid == euid)
        || proc_info.user_id().is_some_and(|uid| **uid == euid)
}

#[cfg(not(unix))]
fn is_same_uid(_proc_info: &sysinfo::Process, _euid: u32) -> bool {
    true
}

fn observed_from_sysinfo(proc_info: &sysinfo::Process) -> ObservedProcess {
    ObservedProcess {
        pid: proc_info.pid().as_u32(),
        ppid: proc_info.parent().map(Pid::as_u32),
        exe: proc_info.exe().map(Path::to_path_buf),
        args: proc_info
            .cmd()
            .iter()
            .map(|s| s.to_string_lossy().into_owned())
            .collect(),
        cwd: proc_info.cwd().map(Path::to_path_buf),
        started_at: proc_info.start_time() as f64,
    }
}

/// Capture one read-only snapshot of all processes owned by the active user.
pub fn snapshot_once() -> Vec<ObservedProcess> {
    let Ok(mut system) = System::new() else {
        return Vec::new();
    };
    system.refresh_processes_specifics(ProcessesToUpdate::All, true, process_refresh_kind());

    #[cfg(unix)]
    // SAFETY: `geteuid` has no preconditions and is thread-safe.
    let euid = unsafe { libc::geteuid() };
    #[cfg(not(unix))]
    let euid = 0u32;

    let mut observed: Vec<ObservedProcess> = system
        .processes()
        .values()
        .filter(|proc_info| is_same_uid(proc_info, euid))
        .map(observed_from_sysinfo)
        .collect();
    observed.sort_by_key(|obs| obs.pid);
    observed
}

#[cfg(target_os = "macos")]
mod macos_watcher {
    use std::collections::HashSet;
    use std::io;
    use std::mem::{size_of, zeroed};
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::thread::{self, JoinHandle};
    use std::time::Instant;

    use sysinfo::{Pid, ProcessesToUpdate, System};

    use super::{
        ProcEvent, ProcExit, RECONCILE_EVERY, decode_wait_status, is_same_uid,
        observed_from_sysinfo, process_refresh_kind,
    };

    /// `<sys/proc_info.h>`: `#define PROC_ALL_PIDS 1`.
    const PROC_ALL_PIDS: u32 = 1;

    /// Live macOS `kqueue` (`EVFILT_PROC`) and `sysinfo` process watcher.
    ///
    /// Dropping the handle writes to the internal wake pipe and joins the
    /// background thread cleanly.
    pub struct ProcessWatcher {
        wake_tx: Option<OwnedFd>,
        thread: Option<JoinHandle<()>>,
    }

    impl ProcessWatcher {
        /// Start watching same-UID processes on a dedicated `"agent-proc-watch"`
        /// thread and deliver incremental [`ProcEvent`] batches to `on_events`.
        pub fn start(on_events: Box<dyn FnMut(Vec<ProcEvent>) + Send>) -> io::Result<Self> {
            // SAFETY: `kqueue` takes no arguments and returns a fresh file descriptor.
            let kq_raw = unsafe { libc::kqueue() };
            if kq_raw < 0 {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: `kq_raw` is a newly created valid descriptor owned solely here.
            let kq = unsafe { OwnedFd::from_raw_fd(kq_raw) };
            set_cloexec(kq.as_raw_fd());

            let mut pipe_fds = [-1 as libc::c_int; 2];
            // SAFETY: `pipe_fds` points to two writable `c_int` slots.
            if unsafe { libc::pipe(pipe_fds.as_mut_ptr()) } != 0 {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: both pipe endpoints were just created and are owned here.
            let wake_rx = unsafe { OwnedFd::from_raw_fd(pipe_fds[0]) };
            let wake_tx = unsafe { OwnedFd::from_raw_fd(pipe_fds[1]) };
            set_cloexec(wake_rx.as_raw_fd());
            set_cloexec(wake_tx.as_raw_fd());
            set_nonblock(wake_rx.as_raw_fd());
            set_nonblock(wake_tx.as_raw_fd());

            let wake_reg = libc::kevent {
                ident: wake_rx.as_raw_fd() as libc::uintptr_t,
                filter: libc::EVFILT_READ,
                flags: libc::EV_ADD | libc::EV_CLEAR,
                fflags: 0,
                data: 0,
                udata: std::ptr::null_mut(),
            };
            // SAFETY: `kq` is open and `wake_reg` points to one initialized `kevent`.
            let rc = unsafe {
                libc::kevent(
                    kq.as_raw_fd(),
                    &wake_reg,
                    1,
                    std::ptr::null_mut(),
                    0,
                    std::ptr::null(),
                )
            };
            if rc < 0 {
                return Err(io::Error::last_os_error());
            }

            let thread = thread::Builder::new()
                .name("agent-proc-watch".into())
                .spawn(move || watch_loop(kq, wake_rx, on_events))?;

            Ok(Self {
                wake_tx: Some(wake_tx),
                thread: Some(thread),
            })
        }
    }

    impl Drop for ProcessWatcher {
        fn drop(&mut self) {
            if let Some(tx) = self.wake_tx.take() {
                let byte: u8 = 1;
                // SAFETY: `tx` is a valid non-blocking pipe write descriptor.
                let _ = unsafe { libc::write(tx.as_raw_fd(), (&raw const byte).cast(), 1) };
                drop(tx);
            }
            if let Some(thread) = self.thread.take() {
                let _ = thread.join();
            }
        }
    }

    fn set_cloexec(fd: libc::c_int) {
        // SAFETY: `fd` is an open descriptor owned by the watcher.
        unsafe {
            let flags = libc::fcntl(fd, libc::F_GETFD);
            if flags >= 0 {
                let _ = libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC);
            }
        }
    }

    fn set_nonblock(fd: libc::c_int) {
        // SAFETY: `fd` is an open descriptor owned by the watcher.
        unsafe {
            let flags = libc::fcntl(fd, libc::F_GETFL);
            if flags >= 0 {
                let _ = libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK);
            }
        }
    }

    fn list_all_pids() -> Vec<u32> {
        // SAFETY: `proc_listpids` with NULL buffer queries required buffer size in bytes.
        let needed = unsafe { libc::proc_listpids(PROC_ALL_PIDS, 0, std::ptr::null_mut(), 0) };
        if needed <= 0 {
            return Vec::new();
        }
        let pid_size = size_of::<libc::pid_t>();
        let cap = (needed as usize / pid_size)
            .saturating_add(1)
            .saturating_mul(2);
        let mut buf = vec![0 as libc::pid_t; cap];
        // SAFETY: `buf` has byte capacity `buf.len() * pid_size`.
        let bytes = unsafe {
            libc::proc_listpids(
                PROC_ALL_PIDS,
                0,
                buf.as_mut_ptr().cast(),
                (buf.len() * pid_size) as libc::c_int,
            )
        };
        if bytes <= 0 {
            return Vec::new();
        }
        let count = (bytes as usize) / pid_size;
        buf.truncate(count);
        buf.into_iter()
            .filter(|&pid| pid > 0)
            .map(|pid| pid as u32)
            .collect()
    }

    /// Attach `EVFILT_PROC` watches to `pids`, returning `(attached, permission_denied)`.
    fn register_proc_watches(
        kq_fd: libc::c_int,
        pids: &[u32],
        watched_pids: &mut HashSet<u32>,
    ) -> (Vec<u32>, Vec<u32>) {
        let mut changes = Vec::new();
        for &pid in pids {
            if pid == 0 || watched_pids.contains(&pid) {
                continue;
            }
            changes.push(libc::kevent {
                ident: pid as libc::uintptr_t,
                filter: libc::EVFILT_PROC,
                flags: libc::EV_ADD | libc::EV_CLEAR | libc::EV_RECEIPT,
                fflags: libc::NOTE_EXIT | libc::NOTE_FORK | libc::NOTE_EXEC | libc::NOTE_EXITSTATUS,
                data: 0,
                udata: std::ptr::null_mut(),
            });
        }
        if changes.is_empty() {
            return (Vec::new(), Vec::new());
        }

        // SAFETY: `libc::kevent` is a plain C struct; zeroed storage is valid for output.
        let mut receipts: Vec<libc::kevent> = vec![unsafe { zeroed() }; changes.len()];
        // SAFETY: `changes` and `receipts` have matching lengths and valid pointers.
        let n = unsafe {
            libc::kevent(
                kq_fd,
                changes.as_ptr(),
                changes.len() as libc::c_int,
                receipts.as_mut_ptr(),
                receipts.len() as libc::c_int,
                std::ptr::null(),
            )
        };
        if n <= 0 {
            return (Vec::new(), Vec::new());
        }

        let mut attached = Vec::new();
        let mut denied = Vec::new();
        for receipt in &receipts[..n as usize] {
            let pid = receipt.ident as u32;
            if receipt.data == 0 {
                if watched_pids.insert(pid) {
                    attached.push(pid);
                }
            } else if receipt.data as libc::c_int == libc::EPERM
                || receipt.data as libc::c_int == libc::EACCES
            {
                denied.push(pid);
            }
        }
        (attached, denied)
    }

    fn full_reconcile(
        kq_fd: libc::c_int,
        euid: libc::uid_t,
        system: &mut System,
        watched_pids: &mut HashSet<u32>,
        ignored_pids: &mut HashSet<u32>,
    ) -> Vec<ProcEvent> {
        system.refresh_processes_specifics(ProcessesToUpdate::All, true, process_refresh_kind());
        ignored_pids.clear();

        let mut live_same_uid = HashSet::new();
        let mut to_watch = Vec::new();
        let mut events = Vec::new();

        for proc_info in system.processes().values() {
            let pid = proc_info.pid().as_u32();
            if is_same_uid(proc_info, euid) {
                live_same_uid.insert(pid);
                if !watched_pids.contains(&pid) {
                    to_watch.push(pid);
                }
                events.push(ProcEvent::Upsert(observed_from_sysinfo(proc_info)));
            } else {
                ignored_pids.insert(pid);
            }
        }

        let now = crate::agents::model::now();
        let disappeared: Vec<u32> = watched_pids
            .iter()
            .copied()
            .filter(|pid| !live_same_uid.contains(pid))
            .collect();
        for pid in disappeared {
            watched_pids.remove(&pid);
            events.push(ProcEvent::Exited {
                pid,
                exit: ProcExit::Unknown,
                at: now,
            });
        }

        let _ = register_proc_watches(kq_fd, &to_watch, watched_pids);
        events
    }

    fn watch_loop(
        kq: OwnedFd,
        wake_rx: OwnedFd,
        mut on_events: Box<dyn FnMut(Vec<ProcEvent>) + Send>,
    ) {
        // SAFETY: `geteuid` has no preconditions.
        let euid = unsafe { libc::geteuid() };
        let Ok(mut system) = System::new() else {
            return;
        };
        let mut watched_pids = HashSet::new();
        let mut ignored_pids = HashSet::new();

        let initial = full_reconcile(
            kq.as_raw_fd(),
            euid,
            &mut system,
            &mut watched_pids,
            &mut ignored_pids,
        );
        if !initial.is_empty() {
            on_events(initial);
        }

        let mut next_reconcile = Instant::now() + RECONCILE_EVERY;
        let wake_ident = wake_rx.as_raw_fd() as libc::uintptr_t;

        loop {
            let remaining = next_reconcile.saturating_duration_since(Instant::now());
            let timeout = libc::timespec {
                tv_sec: remaining.as_secs() as libc::time_t,
                tv_nsec: remaining.subsec_nanos() as libc::c_long,
            };

            let capacity = watched_pids.len().saturating_add(1).max(1);
            // SAFETY: `libc::kevent` is a plain C struct; zeroed storage is valid for output.
            let mut out: Vec<libc::kevent> = vec![unsafe { zeroed() }; capacity];
            // SAFETY: `kq` is open and `out` has capacity `out.len()`.
            let n = unsafe {
                libc::kevent(
                    kq.as_raw_fd(),
                    std::ptr::null(),
                    0,
                    out.as_mut_ptr(),
                    out.len() as libc::c_int,
                    &timeout,
                )
            };

            if n < 0 {
                if io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
                    continue;
                }
                break;
            }

            let mut stop = false;
            let mut saw_fork = false;
            let mut exec_pids = Vec::new();
            let mut exit_events = Vec::new();
            let now = crate::agents::model::now();

            for ev in &out[..n as usize] {
                if ev.filter == libc::EVFILT_READ && ev.ident == wake_ident {
                    stop = true;
                    continue;
                }
                if ev.filter != libc::EVFILT_PROC {
                    continue;
                }
                let pid = ev.ident as u32;
                if ev.fflags & libc::NOTE_FORK != 0 {
                    saw_fork = true;
                }
                if ev.fflags & libc::NOTE_EXEC != 0 {
                    exec_pids.push(pid);
                }
                if ev.fflags & libc::NOTE_EXIT != 0 {
                    watched_pids.remove(&pid);
                    let exit = if ev.fflags & libc::NOTE_EXITSTATUS != 0 {
                        decode_wait_status(ev.data as i32)
                    } else {
                        ProcExit::Unknown
                    };
                    exit_events.push(ProcEvent::Exited { pid, exit, at: now });
                }
            }

            if stop {
                break;
            }

            let mut batch = Vec::new();

            if saw_fork {
                let candidate_pids: Vec<u32> = list_all_pids()
                    .into_iter()
                    .filter(|pid| !watched_pids.contains(pid) && !ignored_pids.contains(pid))
                    .collect();
                // Attach EVFILT_PROC before refreshing sysinfo so an immediate exec is not missed.
                let (attached, denied) =
                    register_proc_watches(kq.as_raw_fd(), &candidate_pids, &mut watched_pids);
                ignored_pids.extend(denied);

                if !attached.is_empty() {
                    let refresh_pids: Vec<Pid> =
                        attached.iter().copied().map(Pid::from_u32).collect();
                    system.refresh_processes_specifics(
                        ProcessesToUpdate::Some(&refresh_pids),
                        true,
                        process_refresh_kind(),
                    );
                    for pid in attached {
                        if let Some(proc_info) = system.process(Pid::from_u32(pid)) {
                            if is_same_uid(proc_info, euid) {
                                batch.push(ProcEvent::Upsert(observed_from_sysinfo(proc_info)));
                            } else {
                                watched_pids.remove(&pid);
                                ignored_pids.insert(pid);
                            }
                        }
                    }
                }
            }

            if !exec_pids.is_empty() {
                exec_pids.sort_unstable();
                exec_pids.dedup();
                let refresh_pids: Vec<Pid> = exec_pids.iter().copied().map(Pid::from_u32).collect();
                system.refresh_processes_specifics(
                    ProcessesToUpdate::Some(&refresh_pids),
                    true,
                    process_refresh_kind(),
                );
                for pid in exec_pids {
                    if let Some(proc_info) = system.process(Pid::from_u32(pid))
                        && is_same_uid(proc_info, euid)
                    {
                        batch.push(ProcEvent::Upsert(observed_from_sysinfo(proc_info)));
                    }
                }
            }

            batch.extend(exit_events);

            if !batch.is_empty() {
                on_events(batch);
            }

            if n == 0 || Instant::now() >= next_reconcile {
                let reconciled = full_reconcile(
                    kq.as_raw_fd(),
                    euid,
                    &mut system,
                    &mut watched_pids,
                    &mut ignored_pids,
                );
                if !reconciled.is_empty() {
                    on_events(reconciled);
                }
                next_reconcile = Instant::now() + RECONCILE_EVERY;
            }
        }
    }
}

#[cfg(target_os = "macos")]
pub use macos_watcher::ProcessWatcher;

#[cfg(not(target_os = "macos"))]
mod fallback_watcher {
    use std::io;

    use super::ProcEvent;

    /// No-op process watcher stub for non-macOS platforms.
    pub struct ProcessWatcher;

    impl ProcessWatcher {
        pub fn start(_on_events: Box<dyn FnMut(Vec<ProcEvent>) + Send>) -> io::Result<Self> {
            Ok(Self)
        }
    }
}

#[cfg(not(target_os = "macos"))]
pub use fallback_watcher::ProcessWatcher;

#[cfg(test)]
mod tests {
    use super::*;

    fn s(items: &[&str]) -> Vec<String> {
        items.iter().map(|item| (*item).to_owned()).collect()
    }

    fn probe() -> &'static Path {
        Path::new("/Users/demo/Library/Application Support/Astrolabe/agents/probe")
    }

    fn signin() -> &'static Path {
        Path::new("/Users/demo/Library/Application Support/Astrolabe/agents/signin")
    }

    #[test]
    fn classify_codex_exec_and_reject_daemons() {
        let cwd = Path::new("/Users/demo/workspace/app");

        let basic = classify_command(
            Some(Path::new("/opt/homebrew/bin/codex")),
            &s(&[
                "codex",
                "exec",
                "-m",
                "gpt-5.4",
                "-C",
                "/Users/demo/workspace/sub",
                "Run unit tests",
            ]),
            Some(cwd),
            probe(),
            signin(),
        )
        .expect("codex exec should classify");
        assert_eq!(basic.kind, AgentKind::Codex);
        assert_eq!(basic.label, "Codex");
        assert_eq!(basic.model.as_deref(), Some("gpt-5.4"));
        assert_eq!(
            basic.cwd_override,
            Some(PathBuf::from("/Users/demo/workspace/sub"))
        );
        assert_eq!(basic.spawn_prompt.as_deref(), Some("Run unit tests"));

        let config_model = classify_command(
            None,
            &s(&[
                "codex",
                "-c",
                "model=\"o3-mini\"",
                "exec",
                "--cd=/Users/demo/repo",
                "--sandbox",
                "workspace-write",
                "-",
            ]),
            Some(cwd),
            probe(),
            signin(),
        )
        .expect("codex exec with -c model should classify");
        assert_eq!(config_model.model.as_deref(), Some("o3-mini"));
        assert_eq!(
            config_model.cwd_override,
            Some(PathBuf::from("/Users/demo/repo"))
        );
        assert_eq!(config_model.spawn_prompt, None);

        // Excluded RPC daemon and listen server.
        assert_eq!(
            classify_command(
                Some(Path::new("/opt/homebrew/bin/codex")),
                &s(&["codex", "app-server", "--listen", "stdio://"]),
                Some(cwd),
                probe(),
                signin(),
            ),
            None
        );
        assert_eq!(
            classify_command(
                Some(Path::new("/opt/homebrew/bin/codex")),
                &s(&["codex", "exec", "--listen", "127.0.0.1:0"]),
                Some(cwd),
                probe(),
                signin(),
            ),
            None
        );
        // Non-exec codex invocation without subcommand is ignored.
        assert_eq!(
            classify_command(
                Some(Path::new("/opt/homebrew/bin/codex")),
                &s(&["codex", "-m", "gpt-5.4"]),
                Some(cwd),
                probe(),
                signin(),
            ),
            None
        );
    }

    #[test]
    fn classify_agy_and_reject_non_agent_subcommands() {
        let cwd = Path::new("/Users/demo/workspace/app");

        let run = classify_command(
            Some(Path::new("/Users/demo/.local/bin/agy")),
            &s(&[
                "agy",
                "--model",
                "gemini-4-neon-xhigh",
                "--output-format",
                "stream-json",
                "--add-dir",
                "/Users/demo/workspace",
                "-p",
                "Implement watcher",
            ]),
            Some(cwd),
            probe(),
            signin(),
        )
        .expect("agy run should classify");
        assert_eq!(run.kind, AgentKind::Agy);
        assert_eq!(run.label, "Gemini");
        assert_eq!(run.model.as_deref(), Some("gemini-4-neon-xhigh"));
        assert_eq!(run.spawn_prompt.as_deref(), Some("Implement watcher"));

        let eq_style = classify_command(
            None,
            &s(&["agy", "-m=gemini-4-carbon-high", "--prompt=Inspect logs"]),
            Some(cwd),
            probe(),
            signin(),
        )
        .expect("agy equals flags should classify");
        assert_eq!(eq_style.model.as_deref(), Some("gemini-4-carbon-high"));
        assert_eq!(eq_style.spawn_prompt.as_deref(), Some("Inspect logs"));

        for excluded in ["acp", "login", "auth", "help", "version"] {
            assert_eq!(
                classify_command(
                    Some(Path::new("/Users/demo/.local/bin/agy")),
                    &s(&["agy", excluded]),
                    Some(cwd),
                    probe(),
                    signin(),
                ),
                None,
                "agy {excluded} should be excluded"
            );
        }
    }

    #[test]
    fn classify_claude_symlinked_version_and_exclusions() {
        let cwd = Path::new("/Users/demo/workspace/app");
        let versioned_exe = Path::new("/Users/demo/.local/share/claude/versions/2.1.332");

        // Standard symlink invocation where argv[0] is "claude" and exe resolves to versions/2.1.332.
        let symlinked = classify_command(
            Some(versioned_exe),
            &s(&[
                "claude",
                "--model",
                "claude-sonnet-4-6",
                "-p",
                "Review module",
            ]),
            Some(cwd),
            probe(),
            signin(),
        )
        .expect("symlinked claude should classify");
        assert_eq!(symlinked.kind, AgentKind::Claude);
        assert_eq!(symlinked.label, "Claude");
        assert_eq!(symlinked.model.as_deref(), Some("claude-sonnet-4-6"));
        assert_eq!(symlinked.spawn_prompt.as_deref(), Some("Review module"));

        // Direct versioned exe path where argv[0] is also the versioned binary.
        let direct_versioned = classify_command(
            Some(versioned_exe),
            &s(&[
                "/Users/demo/.local/share/claude/versions/2.1.332",
                "--model=claude-opus-4-6",
            ]),
            Some(cwd),
            probe(),
            signin(),
        )
        .expect("versioned claude exe should classify");
        assert_eq!(direct_versioned.kind, AgentKind::Claude);
        assert_eq!(direct_versioned.model.as_deref(), Some("claude-opus-4-6"));
        assert_eq!(direct_versioned.spawn_prompt, None);

        // Quota probe with --safe-mode or embedded --ripgrep helper must be rejected.
        assert_eq!(
            classify_command(
                Some(versioned_exe),
                &s(&["claude", "--safe-mode"]),
                Some(cwd),
                probe(),
                signin(),
            ),
            None
        );
        assert_eq!(
            classify_command(
                Some(versioned_exe),
                &s(&["claude", "--ripgrep", "pattern"]),
                Some(cwd),
                probe(),
                signin(),
            ),
            None
        );

        // Multi-call search utilities (`ugrep`, `rg`) backed by the versioned Claude binary must be rejected.
        for helper in ["ugrep", "rg"] {
            assert_eq!(
                classify_command(
                    Some(versioned_exe),
                    &s(&[helper, "-G", "--ignore-files", "pattern"]),
                    Some(cwd),
                    probe(),
                    signin(),
                ),
                None,
                "multi-call helper {helper} on versioned claude binary must be excluded"
            );
        }

        // Non-agent Claude management subcommands must be rejected.
        for sub in [
            "auth", "login", "logout", "update", "doctor", "mcp", "plugin", "install",
        ] {
            assert_eq!(
                classify_command(
                    Some(versioned_exe),
                    &s(&["claude", sub]),
                    Some(cwd),
                    probe(),
                    signin(),
                ),
                None,
                "claude {sub} should be excluded"
            );
        }
    }

    #[test]
    fn classify_excludes_probe_and_signin_directories() {
        assert_eq!(
            classify_command(
                Some(Path::new("/Users/demo/.local/bin/agy")),
                &s(&["agy", "--model", "gemini-4-carbon-high"]),
                Some(probe()),
                probe(),
                signin(),
            ),
            None
        );
        assert_eq!(
            classify_command(
                Some(Path::new("/Users/demo/.local/bin/claude")),
                &s(&["claude"]),
                Some(&signin().join("nested")),
                probe(),
                signin(),
            ),
            None
        );
        assert_eq!(
            classify_command(
                Some(Path::new("/opt/homebrew/bin/codex")),
                &s(&[
                    "codex",
                    "exec",
                    "-C",
                    &probe().display().to_string(),
                    "status"
                ]),
                Some(Path::new("/Users/demo/workspace")),
                probe(),
                signin(),
            ),
            None
        );
    }

    #[test]
    fn decode_wait_status_distinguishes_clean_exit_nonzero_and_signals() {
        assert_eq!(decode_wait_status(0), ProcExit::Clean);
        assert_eq!(decode_wait_status(2 << 8), ProcExit::Failed(2));
        assert_eq!(decode_wait_status(127 << 8), ProcExit::Failed(127));
        assert_eq!(decode_wait_status(9), ProcExit::Failed(-9));
        // Core-dump flag (0x80) combined with SIGSEGV (11).
        assert_eq!(decode_wait_status(11 | 0x80), ProcExit::Failed(-11));
        // Stopped status (0x7f).
        assert_eq!(decode_wait_status(0x7f | (19 << 8)), ProcExit::Unknown);
    }

    #[test]
    fn process_table_resolves_multilevel_spawn_tree_and_reparenting() {
        let mut table = ProcessTable::new(probe().to_path_buf(), signin().to_path_buf());

        // Parent agy (pid 100) -> intermediate zsh (pid 200) -> child codex (pid 300).
        // Feed child before parent to verify order independence too.
        table.apply_batch([
            ProcEvent::Upsert(ObservedProcess {
                pid: 300,
                ppid: Some(200),
                exe: Some(PathBuf::from("/opt/homebrew/bin/codex")),
                args: s(&["codex", "exec", "-m", "gpt-5.4", "Audit link module"]),
                cwd: Some(PathBuf::from("/Users/demo/repo")),
                started_at: 1020.0,
            }),
            ProcEvent::Upsert(ObservedProcess {
                pid: 200,
                ppid: Some(100),
                exe: Some(PathBuf::from("/bin/zsh")),
                args: s(&["zsh", "-c", "nohup codex exec ... &"]),
                cwd: Some(PathBuf::from("/Users/demo/repo")),
                started_at: 1010.0,
            }),
            ProcEvent::Upsert(ObservedProcess {
                pid: 100,
                ppid: Some(1),
                exe: Some(PathBuf::from("/Users/demo/.local/bin/agy")),
                args: s(&["agy", "--model", "gemini-4-carbon-high"]),
                cwd: Some(PathBuf::from("/Users/demo/repo")),
                started_at: 1000.0,
            }),
        ]);

        let parent_id = AgentId::new("pid:100:1000");
        let child_id = AgentId::new("pid:300:1020");

        assert_eq!(table.nodes()[&parent_id].parent_id, None);
        assert_eq!(table.nodes()[&child_id].parent_id, Some(parent_id.clone()));
        assert_eq!(table.spawn_prompt(&child_id), Some("Audit link module"));
        assert_eq!(table.resolve_owner_agent(200), Some(parent_id.clone()));
        assert_eq!(table.resolve_owner_agent(300), Some(child_id.clone()));

        // Intermediate shell exits and child codex is reparented to PID 1 (nohup).
        table.apply(ProcEvent::Exited {
            pid: 200,
            exit: ProcExit::Clean,
            at: 1021.0,
        });
        table.apply(ProcEvent::Upsert(ObservedProcess {
            pid: 300,
            ppid: Some(1),
            exe: Some(PathBuf::from("/opt/homebrew/bin/codex")),
            args: s(&["codex", "exec", "-m", "gpt-5.4", "Audit link module"]),
            cwd: Some(PathBuf::from("/Users/demo/repo")),
            started_at: 1020.0,
        }));

        // True spawn parent (200 -> 100) must remain preserved.
        assert_eq!(table.parent_map().get(&300), Some(&200));
        assert_eq!(table.nodes()[&child_id].parent_id, Some(parent_id.clone()));

        // A child shell spawned by codex (pid 300) resolves to codex as owner agent.
        table.apply(ProcEvent::Upsert(ObservedProcess {
            pid: 400,
            ppid: Some(300),
            exe: Some(PathBuf::from("/bin/sh")),
            args: s(&["sh", "-c", "cat coord.md"]),
            cwd: Some(PathBuf::from("/Users/demo/repo")),
            started_at: 1025.0,
        }));
        assert_eq!(table.resolve_owner_agent(400), Some(child_id.clone()));

        // A grandchild agent started after its parent agent exited still links to that parent
        // when parent.started_at <= grandchild.started_at.
        table.apply(ProcEvent::Exited {
            pid: 300,
            exit: ProcExit::Clean,
            at: 1030.0,
        });
        table.apply(ProcEvent::Upsert(ObservedProcess {
            pid: 401,
            ppid: Some(400),
            exe: Some(PathBuf::from("/Users/demo/.local/bin/claude")),
            args: s(&[
                "claude",
                "--model",
                "claude-sonnet-4-6",
                "-p",
                "Verify report",
            ]),
            cwd: Some(PathBuf::from("/Users/demo/repo")),
            started_at: 1035.0,
        }));
        let grandchild_id = AgentId::new("pid:401:1035");
        assert_eq!(table.nodes()[&grandchild_id].parent_id, Some(child_id));
    }

    #[test]
    fn process_table_tracks_exits_and_reconciles_missing_pids() {
        let mut table = ProcessTable::new(probe().to_path_buf(), signin().to_path_buf());
        let ok_id = AgentId::new("pid:501:2000");
        let fail_id = AgentId::new("pid:502:2001");
        let kill_id = AgentId::new("pid:503:2002");
        let vanished_id = AgentId::new("pid:504:2003");

        for (pid, started_at) in [(501, 2000.0), (502, 2001.0), (503, 2002.0), (504, 2003.0)] {
            table.apply(ProcEvent::Upsert(ObservedProcess {
                pid,
                ppid: Some(1),
                exe: Some(PathBuf::from("/Users/demo/.local/bin/agy")),
                args: s(&["agy", "--model", "gemini-4-neon-xhigh"]),
                cwd: Some(PathBuf::from("/Users/demo/repo")),
                started_at,
            }));
        }

        table.apply(ProcEvent::Exited {
            pid: 501,
            exit: decode_wait_status(0),
            at: 2010.0,
        });
        table.apply(ProcEvent::Exited {
            pid: 502,
            exit: decode_wait_status(2 << 8),
            at: 2011.0,
        });
        table.apply(ProcEvent::Exited {
            pid: 503,
            exit: decode_wait_status(9),
            at: 2012.0,
        });

        assert_eq!(table.nodes()[&ok_id].state, AgentRunState::Finished);
        assert_eq!(table.nodes()[&ok_id].ended_at, Some(2010.0));
        assert_eq!(table.nodes()[&fail_id].state, AgentRunState::Died);
        assert_eq!(table.nodes()[&fail_id].ended_at, Some(2011.0));
        assert_eq!(table.nodes()[&kill_id].state, AgentRunState::Died);
        assert_eq!(table.nodes()[&kill_id].ended_at, Some(2012.0));
        assert_eq!(table.nodes()[&vanished_id].state, AgentRunState::Running);

        // Reconcile when pid 504 is no longer live.
        let live = HashSet::new();
        table.reconcile_live_pids(&live, 2020.0);

        assert_eq!(table.nodes()[&vanished_id].state, AgentRunState::Died);
        assert_eq!(table.nodes()[&vanished_id].ended_at, Some(2020.0));
        // Previously finished agent keeps Finished state and original timestamp.
        assert_eq!(table.nodes()[&ok_id].state, AgentRunState::Finished);
        assert_eq!(table.nodes()[&ok_id].ended_at, Some(2010.0));
        assert!(table.active_pid_to_id().is_empty());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn watcher_reports_child_exit_status_and_stops_cleanly() {
        use std::process::Command;
        use std::sync::{Arc, Mutex};
        use std::time::Instant;

        let events: Arc<Mutex<Vec<ProcEvent>>> = Arc::default();
        let sink = events.clone();
        let watcher = ProcessWatcher::start(Box::new(move |batch| {
            sink.lock().unwrap().extend(batch);
        }))
        .expect("start kqueue watcher");

        // Wait briefly for the initial reconciliation to attach EVFILT_PROC to this test process.
        let deadline = Instant::now() + Duration::from_secs(3);
        let my_pid = std::process::id();
        while Instant::now() < deadline {
            if events
                .lock()
                .unwrap()
                .iter()
                .any(|ev| matches!(ev, ProcEvent::Upsert(obs) if obs.pid == my_pid))
            {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }

        let mut clean_child = Command::new("/bin/sh")
            .args(["-c", "sleep 0.15; exit 0"])
            .spawn()
            .unwrap();
        let clean_pid = clean_child.id();
        let mut fail_child = Command::new("/bin/sh")
            .args(["-c", "sleep 0.15; exit 2"])
            .spawn()
            .unwrap();
        let fail_pid = fail_child.id();

        let _ = clean_child.wait();
        let _ = fail_child.wait();

        let wait_deadline = Instant::now() + Duration::from_secs(3);
        let mut clean_exit = None;
        let mut fail_exit = None;
        while Instant::now() < wait_deadline && (clean_exit.is_none() || fail_exit.is_none()) {
            for ev in events.lock().unwrap().iter() {
                if let ProcEvent::Exited { pid, exit, .. } = ev {
                    if *pid == clean_pid {
                        clean_exit = Some(*exit);
                    } else if *pid == fail_pid {
                        fail_exit = Some(*exit);
                    }
                }
            }
            std::thread::sleep(Duration::from_millis(20));
        }

        assert_eq!(clean_exit, Some(ProcExit::Clean));
        assert_eq!(fail_exit, Some(ProcExit::Failed(2)));

        let drop_start = Instant::now();
        drop(watcher);
        assert!(
            drop_start.elapsed() < Duration::from_secs(2),
            "watcher drop should wake immediately"
        );
    }
}
