//! Deterministic [`ActivityPipeline`] state machine and live [`ActivityTracker`]
//! background coordinator wiring process watching, session linking, incremental
//! transcript reading, and watched coordination files into [`Shared`].

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Instant;

use crate::agents::activity::coord::{self, CoordinationTracker, FileTailWatcher, FileWatchEvent};
use crate::agents::activity::link::{self, CodexCandidate, ProcOpenFiles};
use crate::agents::activity::model::{
    ActivitySnapshot, AgentId, AgentKind, AgentMessage, AgentNode, AgentRunState, FeedKind,
    LinkState, MessageKind,
};
use crate::agents::activity::process::{self, ProcEvent, ProcExit, ProcessTable, ProcessWatcher};
use crate::agents::activity::readers::{
    FileAccess, FileTouch, SubagentSpawn, TranscriptDelta, TranscriptReader,
};
use crate::agents::engine::Shared;
use crate::agents::limits::codex::{self, RateLimits};
use crate::agents::model::{Provider, now as epoch_now};
use crate::agents::paths;

/// Filesystem roots and settings location used by [`ActivityPipeline`] and [`ActivityTracker`].
#[derive(Clone, Debug)]
pub struct ActivityEnv {
    pub home: PathBuf,
    pub probe_dir: PathBuf,
    pub signin_dir: PathBuf,
    pub tmp_roots: Vec<PathBuf>,
    pub settings_file: Option<PathBuf>,
}

impl ActivityEnv {
    /// Constructs the real local environment for `home` and `probe_dir`.
    pub fn real(home: &Path, probe_dir: &Path) -> Self {
        let mut tmp_roots = Vec::new();
        let mut seen_canon = HashSet::new();
        let mut push_tmp = |candidate: PathBuf| {
            if candidate.as_os_str().is_empty() {
                return;
            }
            let canon = std::fs::canonicalize(&candidate).unwrap_or_else(|_| candidate.clone());
            if seen_canon.insert(canon) {
                tmp_roots.push(candidate);
            }
        };
        if let Some(tmpdir) = std::env::var_os("TMPDIR") {
            push_tmp(PathBuf::from(tmpdir));
        }
        push_tmp(PathBuf::from("/private/tmp"));

        Self {
            home: home.to_path_buf(),
            probe_dir: probe_dir.to_path_buf(),
            signin_dir: paths::signin_dir(),
            tmp_roots,
            settings_file: Some(
                home.join("Library/Application Support/Astrolabe/agents/activity.toml"),
            ),
        }
    }
}

struct UnlinkedCodex {
    id: AgentId,
    pid: Option<u32>,
    running: bool,
    cwd: Option<PathBuf>,
    started_at: f64,
}

#[derive(Clone, Debug, Default)]
struct SubagentLinkHint {
    parent_link_path: Option<PathBuf>,
    agent_id: Option<String>,
    output_file: Option<PathBuf>,
}

/// Pure deterministic activity state machine driven by both the live
/// [`ActivityTracker`] thread and synthetic-log snapshot tests.
#[derive(Clone, Debug)]
pub struct ActivityPipeline {
    env: ActivityEnv,
    procs: ProcessTable,
    live_pids: HashSet<u32>,
    explicit_failures: HashSet<AgentId>,
    readers: HashMap<AgentId, (PathBuf, TranscriptReader)>,
    subagent_nodes: BTreeMap<AgentId, AgentNode>,
    subagent_by_tool: HashMap<(AgentId, String), AgentId>,
    subagent_hints: HashMap<AgentId, SubagentLinkHint>,
    shell_redirect_spawners: HashMap<PathBuf, BTreeSet<AgentId>>,
    spawn_emitted: HashSet<AgentId>,
    coord: CoordinationTracker,
    messages: Vec<AgentMessage>,
    next_msg_id: u64,
    start_watched_at_end: bool,
    codex_rate_limits: BTreeMap<String, (f64, RateLimits)>,
    codex_rate_limits_dirty: bool,
}

impl ActivityPipeline {
    /// Creates an activity pipeline and loads initial watched coordination files
    /// from `env.settings_file` when present.
    pub fn new(env: ActivityEnv, start_watched_at_end: bool) -> Self {
        let procs = ProcessTable::new(env.probe_dir.clone(), env.signin_dir.clone());
        let mut coord = CoordinationTracker::new();
        if let Some(settings_file) = env.settings_file.as_deref()
            && settings_file.is_file()
        {
            let initial = coord::load_watched_files(settings_file, &env.home);
            if !initial.is_empty() {
                coord.set_watched_files(initial, start_watched_at_end);
            }
        }
        Self {
            env,
            procs,
            live_pids: HashSet::new(),
            explicit_failures: HashSet::new(),
            readers: HashMap::new(),
            subagent_nodes: BTreeMap::new(),
            subagent_by_tool: HashMap::new(),
            subagent_hints: HashMap::new(),
            shell_redirect_spawners: HashMap::new(),
            spawn_emitted: HashSet::new(),
            coord,
            messages: Vec::new(),
            next_msg_id: 1,
            start_watched_at_end,
            codex_rate_limits: BTreeMap::new(),
            codex_rate_limits_dirty: false,
        }
    }

    /// Replaces the watched coordination file list and optionally persists it
    /// to `env.settings_file`.
    pub fn set_watched_files(&mut self, files: Vec<PathBuf>, persist: bool) {
        self.coord
            .set_watched_files(files, self.start_watched_at_end);
        if persist && let Some(settings) = self.env.settings_file.as_deref() {
            let _ =
                coord::save_watched_files(settings, &self.env.home, &self.coord.watched_files());
        }
    }

    /// Reconciles active OS processes against `live_pids`, closing any missing
    /// process with [`ProcExit::Unknown`].
    pub fn reconcile_live_pids(&mut self, live_pids: &HashSet<u32>, now: f64) {
        self.live_pids = live_pids.clone();
        self.procs.reconcile_live_pids(live_pids, now);
    }

    /// Applies raw process events without polling transcripts or watched files.
    fn apply_process_events(&mut self, events: impl IntoIterator<Item = ProcEvent>) {
        for event in events {
            match &event {
                ProcEvent::Upsert(obs) => {
                    self.live_pids.insert(obs.pid);
                }
                ProcEvent::Exited { pid, exit, .. } => {
                    self.live_pids.remove(pid);
                    if matches!(exit, ProcExit::Failed(_))
                        && let Some(id) = self.procs.active_pid_to_id().get(pid)
                    {
                        self.explicit_failures.insert(id.clone());
                    }
                }
            }
            self.procs.apply(event);
        }
    }

    fn apply_and_link_processes(
        &mut self,
        events: impl IntoIterator<Item = ProcEvent>,
        open_lookup: &impl Fn(u32) -> ProcOpenFiles,
    ) -> HashMap<u32, ProcOpenFiles> {
        self.apply_process_events(events);
        let mut open_cache: HashMap<u32, ProcOpenFiles> = HashMap::new();
        self.link_unlinked_with_cache(open_lookup, &mut open_cache);
        open_cache
    }

    /// Applies process events, resolves unlinked sessions, and polls transcripts
    /// and watched coordination files.
    pub fn ingest_processes(
        &mut self,
        events: impl IntoIterator<Item = ProcEvent>,
        open_lookup: impl Fn(u32) -> ProcOpenFiles,
        now: f64,
    ) {
        let mut open_cache = self.apply_and_link_processes(events, &open_lookup);
        self.poll_files_inner(&open_lookup, &mut open_cache, now);
    }

    /// Links any newly resolvable sessions and polls all linked transcripts and
    /// watched coordination files.
    pub fn poll_files_with(&mut self, open_lookup: impl Fn(u32) -> ProcOpenFiles, now: f64) {
        let mut open_cache: HashMap<u32, ProcOpenFiles> = HashMap::new();
        self.link_unlinked_with_cache(&open_lookup, &mut open_cache);
        self.poll_files_inner(&open_lookup, &mut open_cache, now);
    }

    /// Returns the recursive watch directories and individual file targets
    /// currently needed by [`FileTailWatcher`].
    pub fn watch_targets(&self) -> (Vec<PathBuf>, Vec<PathBuf>) {
        let mut watch_dirs = vec![
            self.env.home.join(".codex/sessions"),
            self.env.home.join(".claude/projects"),
            self.env.home.join(".claude/sessions"),
        ];
        #[cfg(unix)]
        // SAFETY: `geteuid` has no preconditions and is thread-safe.
        let uid = unsafe { libc::geteuid() };
        for root in &self.env.tmp_roots {
            #[cfg(unix)]
            watch_dirs.push(root.join(format!("claude-{uid}")));
            #[cfg(not(unix))]
            watch_dirs.push(root.clone());
        }

        let mut watch_files = self.coord.watched_files();
        for node in self
            .procs
            .nodes()
            .values()
            .chain(self.subagent_nodes.values())
        {
            if let Some(path) = node.link.path() {
                let p = path.to_path_buf();
                if !watch_files.contains(&p) {
                    watch_files.push(p);
                }
            }
        }

        (watch_dirs, watch_files)
    }

    /// Returns updated Codex rate limits collected from tailed rollouts since the
    /// last call, clearing the dirty flag.
    pub fn take_updated_codex_rate_limits(
        &mut self,
    ) -> Option<BTreeMap<String, (f64, RateLimits)>> {
        if !self.codex_rate_limits_dirty || self.codex_rate_limits.is_empty() {
            return None;
        }
        self.codex_rate_limits_dirty = false;
        Some(self.codex_rate_limits.clone())
    }

    /// Builds an immutable [`ActivitySnapshot`] combining OS-process agents and
    /// Claude subagent nodes in deterministic order.
    pub fn snapshot(&self) -> ActivitySnapshot {
        let mut agents: Vec<AgentNode> = self
            .procs
            .nodes()
            .values()
            .chain(self.subagent_nodes.values())
            .cloned()
            .collect();
        agents.sort_by(|a, b| {
            a.started_at
                .total_cmp(&b.started_at)
                .then_with(|| a.id.cmp(&b.id))
        });
        ActivitySnapshot {
            agents,
            messages: self.messages.clone(),
            watched_files: self.coord.watched_files(),
        }
    }

    fn link_unlinked_with_cache(
        &mut self,
        open_lookup: &impl Fn(u32) -> ProcOpenFiles,
        open_cache: &mut HashMap<u32, ProcOpenFiles>,
    ) {
        let mut claimed_codex: HashSet<PathBuf> = HashSet::new();
        let mut unlinked_agy: Vec<(AgentId, Option<u32>, bool)> = Vec::new();
        let mut unlinked_claude: Vec<(AgentId, Option<u32>, bool, f64)> = Vec::new();
        let mut unlinked_codex: Vec<UnlinkedCodex> = Vec::new();
        let mut cwd_backfills: Vec<(AgentId, PathBuf)> = Vec::new();

        for (id, node) in self.procs.nodes() {
            match &node.link {
                LinkState::Linked { path, .. } => {
                    if node.kind == AgentKind::Codex {
                        claimed_codex.insert(path.clone());
                    }
                }
                LinkState::Unlinked => {
                    let running = node.state == AgentRunState::Running;
                    match node.kind {
                        AgentKind::Agy => unlinked_agy.push((id.clone(), node.pid, running)),
                        AgentKind::Claude => {
                            unlinked_claude.push((id.clone(), node.pid, running, node.started_at));
                        }
                        AgentKind::Codex => {
                            unlinked_codex.push(UnlinkedCodex {
                                id: id.clone(),
                                pid: node.pid,
                                running,
                                cwd: node.cwd.clone(),
                                started_at: node.started_at,
                            });
                        }
                    }
                }
            }
        }

        let mut get_open = |pid: Option<u32>, running: bool| -> ProcOpenFiles {
            if running && let Some(pid) = pid {
                open_cache
                    .entry(pid)
                    .or_insert_with(|| open_lookup(pid))
                    .clone()
            } else {
                ProcOpenFiles::default()
            }
        };

        let mut new_links: Vec<(AgentId, LinkState)> = Vec::new();

        for (id, pid, running) in unlinked_agy {
            let open = get_open(pid, running);
            if let Some(cwd) = &open.cwd {
                cwd_backfills.push((id.clone(), cwd.clone()));
            }
            let linked = link::link_agy(&open, &self.env.home);
            if linked.is_linked() {
                new_links.push((id, linked));
            }
        }

        for (id, pid, running, started_at) in unlinked_claude {
            let open = get_open(pid, running);
            if let Some(cwd) = &open.cwd {
                cwd_backfills.push((id.clone(), cwd.clone()));
            }
            if let Some(pid) = pid {
                let linked = link::link_claude(pid, started_at, &open, &self.env.home);
                if linked.is_linked() {
                    new_links.push((id, linked));
                }
            }
        }

        if !unlinked_codex.is_empty() {
            let mut candidates = Vec::with_capacity(unlinked_codex.len());
            for item in unlinked_codex {
                let open = get_open(item.pid, item.running);
                let effective_cwd = item.cwd.or_else(|| {
                    open.cwd.clone().inspect(|c| {
                        cwd_backfills.push((item.id.clone(), c.clone()));
                    })
                });
                candidates.push(CodexCandidate {
                    id: item.id,
                    cwd: effective_cwd,
                    started_at: item.started_at,
                    open,
                });
            }
            let sessions_dir = self.env.home.join(".codex/sessions");
            for (id, linked) in link::link_codex(&candidates, &sessions_dir, &claimed_codex) {
                if linked.is_linked() {
                    new_links.push((id, linked));
                }
            }
        }

        // Backfill cwd for any already-linked running agent still missing cwd.
        let missing_cwd: Vec<(AgentId, u32)> = self
            .procs
            .nodes()
            .iter()
            .filter(|(_, node)| {
                node.state == AgentRunState::Running && node.cwd.is_none() && node.link.is_linked()
            })
            .filter_map(|(id, node)| Some((id.clone(), node.pid?)))
            .collect();
        for (id, pid) in missing_cwd {
            let open = open_cache.entry(pid).or_insert_with(|| open_lookup(pid));
            if let Some(cwd) = &open.cwd {
                cwd_backfills.push((id, cwd.clone()));
            }
        }

        let nodes = self.procs.nodes_mut();
        for (id, cwd) in cwd_backfills {
            if let Some(node) = nodes.get_mut(&id)
                && node.cwd.is_none()
            {
                node.cwd = Some(cwd);
            }
        }
        for (id, linked) in new_links {
            if let Some(node) = nodes.get_mut(&id) {
                node.link = linked;
            }
        }
    }

    fn poll_files_inner(
        &mut self,
        open_lookup: &impl Fn(u32) -> ProcOpenFiles,
        open_cache: &mut HashMap<u32, ProcOpenFiles>,
        now: f64,
    ) {
        // 1. Poll all linked OS-process agents in deterministic start-time order.
        let mut proc_targets: Vec<(f64, AgentId, AgentKind, PathBuf)> = self
            .procs
            .nodes()
            .values()
            .filter_map(|node| {
                let path = node.link.path()?.to_path_buf();
                Some((node.started_at, node.id.clone(), node.kind, path))
            })
            .collect();
        proc_targets.sort_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.cmp(&b.1)));

        for (_, id, kind, path) in proc_targets {
            if let Some(delta) = self.poll_one_reader(&id, kind, &path, now) {
                self.apply_transcript_delta(&id, false, delta, now);
            }
        }

        // 2. Retry linking any unlinked subagents and poll all linked subagents
        // (including newly linked ones created in step 1) in the same pass.
        let mut polled_subagents: HashSet<AgentId> = HashSet::new();
        loop {
            self.retry_unlinked_subagents();

            let mut sub_targets: Vec<(f64, AgentId, AgentKind, PathBuf)> = self
                .subagent_nodes
                .values()
                .filter(|node| !polled_subagents.contains(&node.id))
                .filter_map(|node| {
                    let path = node.link.path()?.to_path_buf();
                    Some((node.started_at, node.id.clone(), node.kind, path))
                })
                .collect();
            if sub_targets.is_empty() {
                break;
            }
            sub_targets.sort_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.cmp(&b.1)));

            for (_, id, kind, path) in sub_targets {
                polled_subagents.insert(id.clone());
                if let Some(delta) = self.poll_one_reader(&id, kind, &path, now) {
                    self.apply_transcript_delta(&id, true, delta, now);
                }
            }
        }

        // 3. Resolve parent-child edges for reparented `nohup ... > <log>` workers
        // when uniquely one ancestor agent redirected output to the child's linked log,
        // then emit SpawnPrompt messages.
        self.resolve_redirected_parents();
        self.emit_missing_spawn_prompts();

        // 4. Inspect open FDs of live processes for watched coordination files
        // and poll watched files for newly appended lines.
        if !self.coord.watched_files().is_empty() {
            let mut active_pids: Vec<u32> = self
                .live_pids
                .iter()
                .chain(self.procs.active_pid_to_id().keys())
                .copied()
                .collect();
            active_pids.sort_unstable();
            active_pids.dedup();

            for pid in active_pids {
                let Some(owner) = self.procs.resolve_owner_agent(pid) else {
                    continue;
                };
                let open = open_cache
                    .entry(pid)
                    .or_insert_with(|| open_lookup(pid))
                    .clone();
                for file in &open.files {
                    if file.path == Path::new("/dev") || file.path.starts_with("/dev/") {
                        continue;
                    }
                    let access = if file.writable {
                        Some(FileAccess::Write)
                    } else if file.readable {
                        Some(FileAccess::Read)
                    } else {
                        None
                    };
                    if let Some(access) = access {
                        let touch = FileTouch {
                            path: file.path.clone(),
                            access,
                            at: Some(now),
                        };
                        let emitted = self.coord.record_touch(
                            &owner,
                            open.cwd.as_deref(),
                            &touch,
                            now,
                            &mut self.next_msg_id,
                        );
                        self.messages.extend(emitted);
                    }
                }
            }

            let coord_msgs = self.coord.poll_files(None, now, &mut self.next_msg_id);
            self.messages.extend(coord_msgs);
        }
    }

    fn poll_one_reader(
        &mut self,
        id: &AgentId,
        kind: AgentKind,
        path: &Path,
        now: f64,
    ) -> Option<TranscriptDelta> {
        let replace = self
            .readers
            .get(id)
            .is_none_or(|(prev_path, reader)| prev_path != path || reader.kind() != kind);
        if replace {
            self.readers.insert(
                id.clone(),
                (path.to_path_buf(), TranscriptReader::new(kind)),
            );
        }
        let (_, reader) = self.readers.get_mut(id)?;
        reader.poll(path, now).ok()
    }

    fn apply_transcript_delta(
        &mut self,
        id: &AgentId,
        is_subagent: bool,
        delta: TranscriptDelta,
        now: f64,
    ) {
        let explicit_failed = self.explicit_failures.contains(id);
        let (node_cwd, node_model, node_link_path) = {
            let node_opt = if is_subagent {
                self.subagent_nodes.get_mut(id)
            } else {
                self.procs.nodes_mut().get_mut(id)
            };
            let Some(node) = node_opt else {
                return;
            };
            if let Some(model) = &delta.model {
                node.model = Some(model.clone());
            }
            if node.cwd.is_none()
                && let Some(cwd) = &delta.cwd
            {
                node.cwd = Some(cwd.clone());
            }
            if let Some(tokens) = delta.tokens {
                node.tokens = Some(tokens);
            }
            if let LinkState::Linked { session_id, .. } = &mut node.link
                && session_id.is_none()
                && let Some(sid) = &delta.session_id
            {
                *session_id = Some(sid.clone());
            }
            if !delta.items.is_empty() {
                node.feed.extend(delta.items);
            }
            if delta.clean_completion && node.state == AgentRunState::Died && !explicit_failed {
                node.state = AgentRunState::Finished;
            }
            (
                node.cwd.clone(),
                node.model.clone(),
                node.link.path().map(Path::to_path_buf),
            )
        };

        for (limit_id, at, rl) in delta.rate_limits {
            if self
                .codex_rate_limits
                .get(&limit_id)
                .is_none_or(|(prev_at, _)| at >= *prev_at)
            {
                self.codex_rate_limits.insert(limit_id, (at, rl));
                self.codex_rate_limits_dirty = true;
            }
        }

        for touch in &delta.file_touches {
            let touch_now = touch.at.unwrap_or(now);
            let emitted = self.coord.record_touch(
                id,
                node_cwd.as_deref(),
                touch,
                touch_now,
                &mut self.next_msg_id,
            );
            self.messages.extend(emitted);
        }
        for (cmd_at, cmd) in &delta.command_texts {
            for target in
                coord::extract_shell_write_redirects(cmd, node_cwd.as_deref(), &self.env.home)
            {
                self.shell_redirect_spawners
                    .entry(target)
                    .or_default()
                    .insert(id.clone());
            }
            let emitted = self.coord.record_command(
                id,
                node_cwd.as_deref(),
                cmd,
                cmd_at.unwrap_or(now),
                &mut self.next_msg_id,
            );
            self.messages.extend(emitted);
        }

        for sub in delta.subagents {
            self.apply_subagent_spawn(
                id,
                node_model.as_deref(),
                node_cwd.as_deref(),
                node_link_path.as_deref(),
                sub,
            );
        }
    }

    fn apply_subagent_spawn(
        &mut self,
        parent_id: &AgentId,
        parent_model: Option<&str>,
        parent_cwd: Option<&Path>,
        parent_link_path: Option<&Path>,
        sub: SubagentSpawn,
    ) {
        let tool_key = if !sub.tool_use_id.is_empty() {
            sub.tool_use_id.clone()
        } else {
            sub.agent_id.clone().unwrap_or_default()
        };
        let key = (parent_id.clone(), tool_key);
        let sub_node_id = if let Some(existing) = self.subagent_by_tool.get(&key) {
            existing.clone()
        } else {
            let suffix = sub
                .agent_id
                .as_deref()
                .filter(|s| !s.is_empty())
                .unwrap_or(&key.1);
            let id = AgentId::new(format!("sub:{parent_id}:{suffix}"));
            self.subagent_by_tool.insert(key, id.clone());
            id
        };

        let hint = self.subagent_hints.entry(sub_node_id.clone()).or_default();
        if let Some(p) = parent_link_path {
            hint.parent_link_path = Some(p.to_path_buf());
        }
        if let Some(aid) = &sub.agent_id {
            hint.agent_id = Some(aid.clone());
        }
        if let Some(out) = &sub.output_file {
            hint.output_file = Some(out.clone());
        }
        let hint_snapshot = hint.clone();

        let node = self
            .subagent_nodes
            .entry(sub_node_id.clone())
            .or_insert_with(|| AgentNode {
                id: sub_node_id.clone(),
                pid: None,
                parent_id: Some(parent_id.clone()),
                kind: AgentKind::Claude,
                label: sub
                    .description
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("Claude Subagent")
                    .to_owned(),
                model: sub
                    .model
                    .clone()
                    .or_else(|| parent_model.map(str::to_owned)),
                state: AgentRunState::Running,
                started_at: sub.at,
                ended_at: None,
                cwd: parent_cwd.map(Path::to_path_buf),
                link: LinkState::Unlinked,
                tokens: None,
                feed: Vec::new(),
            });

        if let Some(desc) = sub
            .description
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            node.label = desc.to_owned();
        }
        if let Some(model) = sub.model.as_deref().filter(|s| !s.is_empty()) {
            node.model = Some(model.to_owned());
        } else if node.model.is_none()
            && let Some(model) = parent_model
        {
            node.model = Some(model.to_owned());
        }
        if node.cwd.is_none()
            && let Some(cwd) = parent_cwd
        {
            node.cwd = Some(cwd.to_path_buf());
        }

        if !node.link.is_linked() {
            let resolved =
                resolve_subagent_link(&hint_snapshot, &self.env.home, &self.env.tmp_roots);
            if resolved.is_linked() {
                node.link = resolved;
            }
        }

        if sub.finished {
            if sub.is_error {
                self.explicit_failures.insert(sub_node_id.clone());
                node.state = AgentRunState::Died;
            } else {
                node.state = AgentRunState::Finished;
            }
            node.ended_at.get_or_insert(sub.at);
        }

        if !self.spawn_emitted.contains(&sub_node_id)
            && let Some(prompt) = sub
                .prompt
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
        {
            self.spawn_emitted.insert(sub_node_id.clone());
            let id = self.next_msg_id;
            self.next_msg_id += 1;
            self.messages.push(AgentMessage {
                id,
                from: parent_id.clone(),
                to: sub_node_id,
                kind: MessageKind::SpawnPrompt,
                text: prompt.to_owned(),
                at: sub.at,
            });
        }
    }

    fn retry_unlinked_subagents(&mut self) {
        let updates: Vec<(AgentId, LinkState)> = self
            .subagent_nodes
            .iter()
            .filter(|(_, node)| !node.link.is_linked() && node.state == AgentRunState::Running)
            .filter_map(|(id, _)| {
                let hint = self.subagent_hints.get(id)?;
                let resolved = resolve_subagent_link(hint, &self.env.home, &self.env.tmp_roots);
                resolved.is_linked().then(|| (id.clone(), resolved))
            })
            .collect();
        for (id, linked) in updates {
            if let Some(node) = self.subagent_nodes.get_mut(&id) {
                node.link = linked;
            }
        }
    }

    fn creates_parent_cycle(&self, candidate_parent: &AgentId, child_id: &AgentId) -> bool {
        let mut cur = Some(candidate_parent);
        let mut hops = 0usize;
        let max_hops = self.procs.nodes().len() + self.subagent_nodes.len() + 1;
        while let Some(id) = cur {
            if id == child_id || hops > max_hops {
                return true;
            }
            cur = self
                .procs
                .nodes()
                .get(id)
                .or_else(|| self.subagent_nodes.get(id))
                .and_then(|n| n.parent_id.as_ref());
            hops += 1;
        }
        false
    }

    fn resolve_redirected_parents(&mut self) {
        if self.shell_redirect_spawners.is_empty() {
            return;
        }
        let updates: Vec<(AgentId, AgentId)> = self
            .procs
            .nodes()
            .values()
            .filter(|node| node.parent_id.is_none())
            .filter_map(|node| {
                let link_path = node.link.path()?;
                let norm = coord::normalize_path(link_path);
                let spawners = self.shell_redirect_spawners.get(&norm)?;
                let valid: Vec<&AgentId> = spawners
                    .iter()
                    .filter(|cand_id| {
                        if *cand_id == &node.id || self.creates_parent_cycle(cand_id, &node.id) {
                            return false;
                        }
                        let parent_started = self
                            .procs
                            .nodes()
                            .get(*cand_id)
                            .or_else(|| self.subagent_nodes.get(*cand_id))
                            .map(|p| p.started_at);
                        // Allow 1.0s POSIX `time_t` process start-time rounding tolerance.
                        parent_started.is_some_and(|t| t <= node.started_at + 1.0)
                    })
                    .collect();
                (valid.len() == 1).then(|| (node.id.clone(), valid[0].clone()))
            })
            .collect();

        let nodes = self.procs.nodes_mut();
        for (child_id, parent_id) in updates {
            if let Some(node) = nodes.get_mut(&child_id)
                && node.parent_id.is_none()
            {
                node.parent_id = Some(parent_id);
            }
        }
    }

    fn emit_missing_spawn_prompts(&mut self) {
        let mut pending: Vec<(f64, AgentId, AgentId, String)> = Vec::new();

        for node in self.procs.nodes().values() {
            let Some(parent_id) = &node.parent_id else {
                continue;
            };
            if self.spawn_emitted.contains(&node.id) {
                continue;
            }
            let prompt_and_at = self
                .procs
                .spawn_prompt(&node.id)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|s| (node.started_at, s.to_owned()))
                .or_else(|| {
                    node.feed
                        .iter()
                        .find(|item| item.kind == FeedKind::Prompt && !item.text.trim().is_empty())
                        .map(|item| (item.at, item.text.trim().to_owned()))
                });
            if let Some((at, text)) = prompt_and_at {
                pending.push((at, parent_id.clone(), node.id.clone(), text));
            }
        }

        for node in self.subagent_nodes.values() {
            let Some(parent_id) = &node.parent_id else {
                continue;
            };
            if self.spawn_emitted.contains(&node.id) {
                continue;
            }
            if let Some(item) = node
                .feed
                .iter()
                .find(|item| item.kind == FeedKind::Prompt && !item.text.trim().is_empty())
            {
                pending.push((
                    item.at,
                    parent_id.clone(),
                    node.id.clone(),
                    item.text.trim().to_owned(),
                ));
            }
        }

        pending.sort_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.2.cmp(&b.2)));

        for (at, from, to, text) in pending {
            if self.spawn_emitted.insert(to.clone()) {
                let id = self.next_msg_id;
                self.next_msg_id += 1;
                self.messages.push(AgentMessage {
                    id,
                    from,
                    to,
                    kind: MessageKind::SpawnPrompt,
                    text,
                    at,
                });
            }
        }
    }
}

fn resolve_subagent_link(hint: &SubagentLinkHint, home: &Path, tmp_roots: &[PathBuf]) -> LinkState {
    if let Some(agent_id) = hint.agent_id.as_deref() {
        let linked = link::link_claude_subagent(
            hint.parent_link_path.as_deref(),
            agent_id,
            hint.output_file.as_deref(),
            home,
            tmp_roots,
        );
        if linked.is_linked() {
            return linked;
        }
    }
    if let Some(output_file) = hint.output_file.as_deref()
        && output_file.exists()
    {
        return LinkState::Linked {
            path: output_file.to_path_buf(),
            session_id: hint.agent_id.clone(),
        };
    }
    LinkState::Unlinked
}

enum TrackerMsg {
    Procs(Vec<ProcEvent>),
    Files(FileWatchEvent),
    SetWatchedFiles(Vec<PathBuf>),
    RefreshNow,
    Stop,
}

/// Handle to a running [`ActivityTracker`] background thread.
///
/// Dropping the handle cleanly stops the coordinator thread along with its
/// internal process and filesystem watchers.
pub struct ActivityHandle {
    tx: Sender<TrackerMsg>,
    thread: Option<JoinHandle<()>>,
}

impl ActivityHandle {
    /// Updates the watched coordination file set and persists it to settings.
    pub fn set_watched_files(&self, files: Vec<PathBuf>) {
        let _ = self.tx.send(TrackerMsg::SetWatchedFiles(files));
    }

    /// Triggers an immediate process reconciliation, session linking, and file poll.
    pub fn refresh_now(&self) {
        let _ = self.tx.send(TrackerMsg::RefreshNow);
    }
}

impl Drop for ActivityHandle {
    fn drop(&mut self) {
        let _ = self.tx.send(TrackerMsg::Stop);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Live local agent activity tracker driving [`ActivityPipeline`] from
/// [`ProcessWatcher`] and [`FileTailWatcher`] on a dedicated background thread.
pub struct ActivityTracker;

impl ActivityTracker {
    /// Starts the `"agent-activity"` background thread and returns its control handle.
    pub fn start(
        env: ActivityEnv,
        shared: Arc<Mutex<Shared>>,
        notify: Arc<dyn Fn() + Send + Sync>,
    ) -> ActivityHandle {
        let (tx, rx) = mpsc::channel();
        let watcher_tx = tx.clone();
        let thread = thread::Builder::new()
            .name("agent-activity".into())
            .spawn(move || run_tracker_loop(env, shared, notify, watcher_tx, rx))
            .expect("agent-activity thread");
        ActivityHandle {
            tx,
            thread: Some(thread),
        }
    }
}

fn publish_snapshot(
    env: &ActivityEnv,
    pipeline: &mut ActivityPipeline,
    shared: &Arc<Mutex<Shared>>,
    notify: &Arc<dyn Fn() + Send + Sync>,
    last_published: &mut Option<ActivitySnapshot>,
    now: f64,
) {
    let snap = pipeline.snapshot();
    let snap_changed = last_published.as_ref() != Some(&snap);
    let codex_rl = pipeline.take_updated_codex_rate_limits();
    if !snap_changed && codex_rl.is_none() {
        return;
    }

    let mut updated_shared = false;
    {
        let mut guard = shared.lock().unwrap();
        if snap_changed {
            guard.activity = snap.clone();
            *last_published = Some(snap);
            updated_shared = true;
        }
        if let Some(delta_limits) = codex_rl {
            let mut merged = codex::latest(&env.home.join(".codex/sessions"));
            for (id, (at, rl)) in delta_limits {
                if merged.get(&id).is_none_or(|(prev_at, _)| at >= *prev_at) {
                    merged.insert(id, (at, rl));
                }
            }
            let max_at = merged.values().map(|(at, _)| *at).fold(0.0_f64, f64::max);
            let prev_at = guard
                .limits
                .get(&Provider::Codex)
                .map_or(0.0, |limit| limit.checked_at);
            if !merged.is_empty() && max_at > prev_at {
                guard
                    .limits
                    .insert(Provider::Codex, codex::to_limit(&merged, now));
                updated_shared = true;
            }
        }
    }
    if updated_shared {
        notify();
    }
}

fn sync_watch_targets(
    pipeline: &ActivityPipeline,
    file_watcher: &mut Option<FileTailWatcher>,
    last_targets: &mut Option<(Vec<PathBuf>, Vec<PathBuf>)>,
    force: bool,
) {
    let Some(watcher) = file_watcher.as_mut() else {
        return;
    };
    let targets = pipeline.watch_targets();
    if force || last_targets.as_ref() != Some(&targets) {
        watcher.set_targets(&targets.0, &targets.1);
        *last_targets = Some(targets);
    }
}

#[derive(Default)]
struct LoopBatch {
    stop: bool,
    need_reconcile: bool,
    need_poll_now: bool,
    need_target_resync: bool,
    saw_file_event: bool,
    proc_events: Vec<ProcEvent>,
    watched_update: Option<Vec<PathBuf>>,
}

impl LoopBatch {
    fn absorb(&mut self, msg: TrackerMsg) {
        match msg {
            TrackerMsg::Stop => self.stop = true,
            TrackerMsg::Procs(events) => self.proc_events.extend(events),
            TrackerMsg::Files(FileWatchEvent::Changed(paths)) => {
                if !paths.is_empty() {
                    self.saw_file_event = true;
                }
            }
            TrackerMsg::Files(FileWatchEvent::Rescan) => {
                self.saw_file_event = true;
                self.need_target_resync = true;
            }
            TrackerMsg::SetWatchedFiles(files) => {
                self.watched_update = Some(files);
                self.need_poll_now = true;
                self.need_target_resync = true;
            }
            TrackerMsg::RefreshNow => {
                self.need_reconcile = true;
                self.need_target_resync = true;
            }
        }
    }
}

fn run_tracker_loop(
    env: ActivityEnv,
    shared: Arc<Mutex<Shared>>,
    notify: Arc<dyn Fn() + Send + Sync>,
    watcher_tx: Sender<TrackerMsg>,
    rx: mpsc::Receiver<TrackerMsg>,
) {
    let mut pipeline = ActivityPipeline::new(env.clone(), true);
    let mut last_published: Option<ActivitySnapshot> = None;

    let file_tx = watcher_tx.clone();
    let mut file_watcher = FileTailWatcher::new(move |ev| {
        let _ = file_tx.send(TrackerMsg::Files(ev));
    })
    .ok();

    let mut last_targets: Option<(Vec<PathBuf>, Vec<PathBuf>)> = None;
    sync_watch_targets(&pipeline, &mut file_watcher, &mut last_targets, true);
    publish_snapshot(
        &env,
        &mut pipeline,
        &shared,
        &notify,
        &mut last_published,
        epoch_now(),
    );

    let proc_tx = watcher_tx;
    let proc_watcher = ProcessWatcher::start(Box::new(move |events| {
        let _ = proc_tx.send(TrackerMsg::Procs(events));
    }))
    .ok();

    if proc_watcher.is_none() {
        let now = epoch_now();
        let obs = process::snapshot_once();
        let live_pids: HashSet<u32> = obs.iter().map(|p| p.pid).collect();
        pipeline.reconcile_live_pids(&live_pids, now);
        let mut open_cache = pipeline.apply_and_link_processes(
            obs.into_iter().map(ProcEvent::Upsert),
            &link::inspect_open_files,
        );
        publish_snapshot(
            &env,
            &mut pipeline,
            &shared,
            &notify,
            &mut last_published,
            now,
        );
        pipeline.poll_files_inner(&link::inspect_open_files, &mut open_cache, now);
        sync_watch_targets(&pipeline, &mut file_watcher, &mut last_targets, true);
        publish_snapshot(
            &env,
            &mut pipeline,
            &shared,
            &notify,
            &mut last_published,
            now,
        );
    }

    let mut next_reconcile = Instant::now() + process::RECONCILE_EVERY;
    let mut file_poll_due: Option<Instant> = None;

    loop {
        let now_inst = Instant::now();
        let next_deadline = match file_poll_due {
            Some(due) => due.min(next_reconcile),
            None => next_reconcile,
        };
        let wait = next_deadline.saturating_duration_since(now_inst);

        let mut batch = LoopBatch::default();
        match rx.recv_timeout(wait) {
            Ok(msg) => {
                batch.absorb(msg);
                while let Ok(more) = rx.try_recv() {
                    batch.absorb(more);
                }
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }

        if batch.stop {
            break;
        }

        let now_inst = Instant::now();
        if now_inst >= next_reconcile {
            batch.need_reconcile = true;
            batch.need_target_resync = true;
        }
        if batch.saw_file_event {
            file_poll_due.get_or_insert(now_inst + crate::repos::watch::QUIET);
        }
        if file_poll_due.is_some_and(|due| now_inst >= due) {
            batch.need_poll_now = true;
        }

        let now_epoch = epoch_now();

        if let Some(files) = batch.watched_update {
            pipeline.set_watched_files(files, true);
        }

        if batch.need_reconcile {
            if !batch.proc_events.is_empty() {
                pipeline.apply_process_events(batch.proc_events);
            }
            let obs = process::snapshot_once();
            let live_pids: HashSet<u32> = obs.iter().map(|p| p.pid).collect();
            pipeline.reconcile_live_pids(&live_pids, now_epoch);
            let mut open_cache = pipeline.apply_and_link_processes(
                obs.into_iter().map(ProcEvent::Upsert),
                &link::inspect_open_files,
            );
            publish_snapshot(
                &env,
                &mut pipeline,
                &shared,
                &notify,
                &mut last_published,
                now_epoch,
            );
            pipeline.poll_files_inner(&link::inspect_open_files, &mut open_cache, now_epoch);
            file_poll_due = None;
            next_reconcile = Instant::now() + process::RECONCILE_EVERY;
            sync_watch_targets(&pipeline, &mut file_watcher, &mut last_targets, true);
            publish_snapshot(
                &env,
                &mut pipeline,
                &shared,
                &notify,
                &mut last_published,
                now_epoch,
            );
        } else if !batch.proc_events.is_empty() {
            let mut open_cache =
                pipeline.apply_and_link_processes(batch.proc_events, &link::inspect_open_files);
            publish_snapshot(
                &env,
                &mut pipeline,
                &shared,
                &notify,
                &mut last_published,
                now_epoch,
            );
            pipeline.poll_files_inner(&link::inspect_open_files, &mut open_cache, now_epoch);
            file_poll_due = None;
            sync_watch_targets(
                &pipeline,
                &mut file_watcher,
                &mut last_targets,
                batch.need_target_resync,
            );
            publish_snapshot(
                &env,
                &mut pipeline,
                &shared,
                &notify,
                &mut last_published,
                now_epoch,
            );
        } else if batch.need_poll_now {
            pipeline.poll_files_with(link::inspect_open_files, now_epoch);
            file_poll_due = None;
            sync_watch_targets(
                &pipeline,
                &mut file_watcher,
                &mut last_targets,
                batch.need_target_resync,
            );
            publish_snapshot(
                &env,
                &mut pipeline,
                &shared,
                &notify,
                &mut last_published,
                now_epoch,
            );
        } else if batch.need_target_resync {
            sync_watch_targets(&pipeline, &mut file_watcher, &mut last_targets, true);
        }
    }

    drop(proc_watcher);
    drop(file_watcher);
}

#[cfg(test)]
mod tests {
    use std::fs::OpenOptions;
    use std::io::Write;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use super::*;
    use crate::agents::activity::link::ProcOpenFile;
    use crate::agents::activity::process::ObservedProcess;

    fn test_env(root: &Path) -> ActivityEnv {
        ActivityEnv {
            home: root.join("home"),
            probe_dir: root.join("probe"),
            signin_dir: root.join("signin"),
            tmp_roots: vec![root.join("tmp")],
            settings_file: Some(root.join("support/activity.toml")),
        }
    }

    #[test]
    fn incremental_partial_lines_wait_for_newline_and_update_feed_and_coordination_packet() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let env = test_env(&root);
        let workspace = root.join("workspace");
        let agy_log = workspace.join("workers/worker-1.log");
        let presence_lock = env
            .home
            .join(".gemini/antigravity-cli/presence/conv-1.lock");
        let board = workspace.join("BOARD.md");
        let claude_proj = env
            .home
            .join(".claude/projects")
            .join(link::encode_claude_project_dir(workspace.to_str().unwrap()));
        let claude_session = claude_proj.join("ses-1.jsonl");
        let claude_pid_meta = env.home.join(".claude/sessions/6100.json");

        std::fs::create_dir_all(agy_log.parent().unwrap()).unwrap();
        std::fs::create_dir_all(presence_lock.parent().unwrap()).unwrap();
        std::fs::create_dir_all(&claude_proj).unwrap();
        std::fs::create_dir_all(claude_pid_meta.parent().unwrap()).unwrap();

        std::fs::write(&presence_lock, "").unwrap();
        std::fs::write(&board, "").unwrap();
        std::fs::write(
            &claude_pid_meta,
            format!(
                r#"{{"pid":6100,"sessionId":"ses-1","cwd":"{}","startedAt":1700000000}}"#,
                workspace.display()
            ),
        )
        .unwrap();
        std::fs::write(
            &claude_session,
            format!(
                concat!(
                    r#"{{"type":"user","timestamp":"2026-12-08T16:00:00Z","sessionId":"ses-1","cwd":"{ws}","message":{{"role":"user","content":"Monitor BOARD.md"}}}}"#,
                    "\n",
                    r#"{{"type":"assistant","timestamp":"2026-12-08T16:00:05Z","sessionId":"ses-1","cwd":"{ws}","message":{{"id":"m1","model":"claude-opus-4-6","content":[{{"type":"tool_use","id":"tu_r1","name":"Read","input":{{"file_path":"{board}"}}}}]}}}}"#,
                    "\n"
                ),
                ws = workspace.display(),
                board = board.display(),
            ),
        )
        .unwrap();
        std::fs::write(
            &agy_log,
            format!(
                r#"{{"event":"init","conversation_id":"conv-1","model":"gemini-4-neon-xhigh","cwd":"{}","timestamp":"2026-12-08T16:00:10Z"}}"#,
                workspace.display()
            ) + "\n",
        )
        .unwrap();

        let mut pipeline = ActivityPipeline::new(env.clone(), false);
        pipeline.set_watched_files(vec![board.clone()], true);

        // Verify persistence round-trip via settings_file.
        let reloaded = ActivityPipeline::new(env, false);
        assert_eq!(reloaded.snapshot().watched_files, vec![board.clone()]);

        let events = vec![
            ProcEvent::Upsert(ObservedProcess {
                pid: 6100,
                ppid: Some(1),
                exe: Some(PathBuf::from("/opt/synthetic/bin/claude")),
                args: vec!["claude".into()],
                cwd: Some(workspace.clone()),
                started_at: 1_700_000_000.0,
            }),
            ProcEvent::Upsert(ObservedProcess {
                pid: 6200,
                ppid: Some(6100),
                exe: Some(PathBuf::from("/opt/synthetic/bin/agy")),
                args: vec![
                    "agy".into(),
                    "--model".into(),
                    "gemini-4-neon-xhigh".into(),
                    "-p".into(),
                    "Write status to board".into(),
                ],
                cwd: Some(workspace.clone()),
                started_at: 1_700_000_010.0,
            }),
        ];

        let open_lookup = |pid: u32| -> ProcOpenFiles {
            if pid == 6200 {
                ProcOpenFiles {
                    cwd: Some(workspace.clone()),
                    files: vec![
                        ProcOpenFile {
                            fd: 5,
                            path: agy_log.clone(),
                            readable: false,
                            writable: true,
                        },
                        ProcOpenFile {
                            fd: 82,
                            path: presence_lock.clone(),
                            readable: true,
                            writable: true,
                        },
                    ],
                }
            } else {
                ProcOpenFiles::default()
            }
        };

        pipeline.ingest_processes(events, open_lookup, 1_700_000_020.0);
        let snap1 = pipeline.snapshot();
        assert_eq!(snap1.agents.len(), 2);
        assert!(snap1.agents.iter().all(|a| a.link.is_linked()));
        assert_eq!(snap1.messages.len(), 1);
        assert_eq!(snap1.messages[0].kind, MessageKind::SpawnPrompt);

        // Append partial JSONL line (no trailing '\n') to agy_log and partial line to BOARD.md.
        let tool_line = format!(
            r#"{{"event":"step_update","timestamp":"2026-12-08T16:00:25Z","step_update":{{"step_index":1,"step_type":"tool","tool_name":"write_file","state":"DONE","tool_info":{{"name":"write_file","parameters":{{"Path":"{}"}},"output":"ok"}}}}}}"#,
            board.display()
        );
        {
            let mut f = OpenOptions::new().append(true).open(&agy_log).unwrap();
            f.write_all(tool_line.as_bytes()).unwrap();
        }
        {
            let mut f = OpenOptions::new().append(true).open(&board).unwrap();
            f.write_all(b"worker-1: partial status").unwrap();
        }

        pipeline.poll_files_with(open_lookup, 1_700_000_025.0);
        let snap2 = pipeline.snapshot();
        let agy_node = snap2
            .agents
            .iter()
            .find(|a| a.kind == AgentKind::Agy)
            .unwrap();
        assert!(
            agy_node.feed.is_empty(),
            "partial JSONL line without newline must not appear in feed yet"
        );
        assert_eq!(
            snap2.messages.len(),
            1,
            "partial coordination line without newline must not emit message yet"
        );

        // Flush newlines on both files and poll again.
        {
            let mut f = OpenOptions::new().append(true).open(&agy_log).unwrap();
            f.write_all(b"\n").unwrap();
        }
        {
            let mut f = OpenOptions::new().append(true).open(&board).unwrap();
            f.write_all(b" complete\n").unwrap();
        }

        pipeline.poll_files_with(open_lookup, 1_700_000_026.0);
        let snap3 = pipeline.snapshot();
        let agy_node = snap3
            .agents
            .iter()
            .find(|a| a.kind == AgentKind::Agy)
            .unwrap();
        assert_eq!(agy_node.feed.len(), 2);
        assert_eq!(agy_node.feed[0].kind, FeedKind::ToolCall);
        assert_eq!(agy_node.feed[1].kind, FeedKind::ToolResult);

        let coord_msg = snap3
            .messages
            .iter()
            .find(|m| matches!(m.kind, MessageKind::CoordinationFile { .. }))
            .expect("coordination packet emitted after newline flush");
        assert_eq!(coord_msg.from, agy_node.id);
        assert_eq!(coord_msg.to, snap3.agents[0].id);
        assert_eq!(coord_msg.text, "worker-1: partial status complete");
        assert_eq!(coord_msg.at, 1_700_000_026.0);

        // Reconcile missing agy PID -> ProcExit::Unknown (Died), then clean_completion upgrades to Finished.
        pipeline.reconcile_live_pids(&HashSet::from([6100]), 1_700_000_030.0);
        let snap4 = pipeline.snapshot();
        assert_eq!(
            snap4
                .agents
                .iter()
                .find(|a| a.kind == AgentKind::Agy)
                .unwrap()
                .state,
            AgentRunState::Died
        );
        {
            let mut f = OpenOptions::new().append(true).open(&agy_log).unwrap();
            writeln!(
                f,
                r#"{{"event":"result","status":"SUCCESS","response":"Done"}}"#
            )
            .unwrap();
        }
        pipeline.poll_files_with(open_lookup, 1_700_000_031.0);
        let snap5 = pipeline.snapshot();
        assert_eq!(
            snap5
                .agents
                .iter()
                .find(|a| a.kind == AgentKind::Agy)
                .unwrap()
                .state,
            AgentRunState::Finished
        );
    }

    #[test]
    fn activity_tracker_start_set_watched_refresh_and_clean_stop_lifecycle() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let env = test_env(&root);
        std::fs::create_dir_all(&env.home).unwrap();
        std::fs::create_dir_all(&env.probe_dir).unwrap();
        std::fs::create_dir_all(&env.signin_dir).unwrap();
        std::fs::create_dir_all(&env.tmp_roots[0]).unwrap();

        let board = root.join("workspace/BOARD.md");
        std::fs::create_dir_all(board.parent().unwrap()).unwrap();
        std::fs::write(&board, "initial\n").unwrap();

        let shared = Arc::new(Mutex::new(Shared::default()));
        let notifications = Arc::new(AtomicUsize::new(0));
        let notify_counter = notifications.clone();
        let notify: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            notify_counter.fetch_add(1, Ordering::SeqCst);
        });

        let handle = ActivityTracker::start(env.clone(), shared.clone(), notify);
        handle.set_watched_files(vec![board.clone()]);
        handle.refresh_now();

        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            if shared.lock().unwrap().activity.watched_files == vec![board.clone()] {
                break;
            }
            thread::sleep(Duration::from_millis(20));
        }

        assert_eq!(
            shared.lock().unwrap().activity.watched_files,
            vec![board.clone()]
        );
        assert!(notifications.load(Ordering::SeqCst) >= 1);

        let settings = env.settings_file.as_ref().unwrap();
        assert!(
            settings.is_file(),
            "expected activity.toml persisted at {}",
            settings.display()
        );
        assert_eq!(coord::load_watched_files(settings, &env.home), vec![board]);

        // Dropping the handle stops the background thread and watchers cleanly.
        drop(handle);
    }

    #[test]
    fn descendant_shell_open_fd_attributes_watched_file_and_explicit_failure_stays_died() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let env = test_env(&root);
        let workspace = root.join("workspace");
        let board = workspace.join("STATUS.md");
        let rollout_dir = env.home.join(".codex/sessions/2026/12/08");
        let rollout = rollout_dir.join("rollout-2026-12-08T16-00-02-c1.jsonl");
        std::fs::create_dir_all(&workspace).unwrap();
        std::fs::create_dir_all(&rollout_dir).unwrap();
        std::fs::write(&board, "").unwrap();
        std::fs::write(
            &rollout,
            format!(
                concat!(
                    r#"{{"timestamp":"2026-12-08T16:00:02Z","type":"session_meta","payload":{{"id":"c1","cwd":"{ws}","timestamp":"2026-12-08T16:00:02Z"}}}}"#,
                    "\n",
                    r#"{{"timestamp":"2026-12-08T16:00:03Z","type":"event_msg","payload":{{"type":"task_complete"}}}}"#,
                    "\n"
                ),
                ws = workspace.display(),
            ),
        )
        .unwrap();

        let mut pipeline = ActivityPipeline::new(env, false);
        pipeline.set_watched_files(vec![board.clone()], false);

        let start = codex::epoch("2026-12-08T16:00:00Z").unwrap();
        let events = vec![
            ProcEvent::Upsert(ObservedProcess {
                pid: 7100,
                ppid: Some(1),
                exe: Some(PathBuf::from("/opt/synthetic/bin/claude")),
                args: vec!["claude".into()],
                cwd: Some(workspace.clone()),
                started_at: start,
            }),
            ProcEvent::Upsert(ObservedProcess {
                pid: 7101,
                ppid: Some(7100),
                exe: Some(PathBuf::from("/bin/zsh")),
                args: vec!["zsh".into(), "-lc".into(), "cat STATUS.md".into()],
                cwd: Some(workspace.clone()),
                started_at: start + 1.0,
            }),
            ProcEvent::Upsert(ObservedProcess {
                pid: 7200,
                ppid: Some(7100),
                exe: Some(PathBuf::from("/opt/synthetic/bin/codex")),
                args: vec!["codex".into(), "exec".into(), "Check status".into()],
                cwd: Some(workspace.clone()),
                started_at: start,
            }),
            ProcEvent::Upsert(ObservedProcess {
                pid: 7201,
                ppid: Some(7200),
                exe: Some(PathBuf::from("/bin/zsh")),
                args: vec!["zsh".into(), "-lc".into(), "echo ok >> STATUS.md".into()],
                cwd: Some(workspace.clone()),
                started_at: start + 2.0,
            }),
        ];

        let open_lookup = |pid: u32| -> ProcOpenFiles {
            match pid {
                7101 => ProcOpenFiles {
                    cwd: Some(workspace.clone()),
                    files: vec![ProcOpenFile {
                        fd: 3,
                        path: board.clone(),
                        readable: true,
                        writable: false,
                    }],
                },
                7201 => ProcOpenFiles {
                    cwd: Some(workspace.clone()),
                    files: vec![ProcOpenFile {
                        fd: 4,
                        path: board.clone(),
                        readable: false,
                        writable: true,
                    }],
                },
                _ => ProcOpenFiles::default(),
            }
        };

        // Append line written by descendant shell 7201 while descendant shell 7101 reads it.
        std::fs::write(&board, "shell-fd handoff\n").unwrap();
        pipeline.ingest_processes(events, open_lookup, start + 5.0);

        let snap = pipeline.snapshot();
        let claude = snap.agents.iter().find(|a| a.pid == Some(7100)).unwrap();
        let codex_node = snap.agents.iter().find(|a| a.pid == Some(7200)).unwrap();
        let coord = snap
            .messages
            .iter()
            .find(|m| matches!(m.kind, MessageKind::CoordinationFile { .. }))
            .expect("descendant shell FD coordination message");
        assert_eq!(coord.from, codex_node.id);
        assert_eq!(coord.to, claude.id);
        assert_eq!(coord.text, "shell-fd handoff");

        // Explicit ProcExit::Failed(1) must remain Died even if a clean_completion line arrives.
        pipeline.ingest_processes(
            vec![ProcEvent::Exited {
                pid: 7200,
                exit: ProcExit::Failed(1),
                at: start + 10.0,
            }],
            open_lookup,
            start + 10.0,
        );
        {
            let mut f = OpenOptions::new().append(true).open(&rollout).unwrap();
            writeln!(
                f,
                r#"{{"timestamp":"2026-12-08T16:00:10Z","type":"event_msg","payload":{{"type":"turn_complete"}}}}"#
            )
            .unwrap();
        }
        pipeline.poll_files_with(open_lookup, start + 11.0);
        let after = pipeline.snapshot();
        assert_eq!(
            after
                .agents
                .iter()
                .find(|a| a.pid == Some(7200))
                .unwrap()
                .state,
            AgentRunState::Died
        );
    }

    #[test]
    fn activity_env_real_sets_settings_file_and_deduplicates_tmp_roots() {
        let env = ActivityEnv::real(Path::new("/demo/home"), Path::new("/demo/probe"));
        assert_eq!(
            env.settings_file,
            Some(PathBuf::from(
                "/demo/home/Library/Application Support/Astrolabe/agents/activity.toml"
            ))
        );
        assert!(env.tmp_roots.iter().any(|p| p == Path::new("/private/tmp")));
        assert!(!env.tmp_roots.is_empty());
    }

    #[test]
    fn oversized_transcript_and_nohup_redirect_worker_publish_and_resolve_parent() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let env = test_env(&root);
        let workspace = root.join("workspace/scratch");
        let lead_log = workspace.join("lead.log");
        let worker_log = workspace.join("workers/neon-1.log");
        let claude_proj = env
            .home
            .join(".claude/projects")
            .join(link::encode_claude_project_dir(workspace.to_str().unwrap()));
        let claude_session = claude_proj.join("ses-big.jsonl");

        std::fs::create_dir_all(worker_log.parent().unwrap()).unwrap();
        std::fs::create_dir_all(&claude_proj).unwrap();

        // Synthetic oversized Claude session (> codex::TAIL) with a finished unlinked subagent in the tail.
        let mut big = String::with_capacity((codex::TAIL as usize) + 32 * 1024);
        big.push_str(&format!(
            r#"{{"timestamp":"2026-12-01T10:00:00Z","sessionId":"ses-big","cwd":"{}","type":"ai-title"}}"#,
            workspace.display()
        ));
        big.push('\n');
        let pad = "z".repeat(4096);
        while big.len() < (codex::TAIL as usize) + 16 * 1024 {
            big.push_str(&format!(
                r#"{{"timestamp":"2026-12-01T10:01:00Z","type":"custom-title","pad":"{pad}"}}"#
            ));
            big.push('\n');
        }
        big.push_str(
            r#"{"timestamp":"2026-12-08T18:00:00Z","type":"assistant","message":{"id":"m1","model":"claude-opus-4-6","content":[{"type":"tool_use","id":"tu-sub","name":"Agent","input":{"description":"Audit crate","prompt":"Run checks"}}]}}"#,
        );
        big.push('\n');
        big.push_str(
            r#"{"timestamp":"2026-12-08T18:00:10Z","type":"user","toolUseResult":{"status":"completed","agentId":"gone-sub"},"message":{"content":[{"type":"tool_result","tool_use_id":"tu-sub","is_error":false,"content":"done"}]}}"#,
        );
        big.push('\n');
        std::fs::write(&claude_session, &big).unwrap();

        // Parent `agy` lead launches background `nohup` worker with line continuations and stdout redirect.
        std::fs::write(
            &lead_log,
            format!(
                concat!(
                    r#"{{"event":"init","timestamp":"2026-12-08T18:01:00Z","conversation_id":"conv-lead","model":"gemini-4-carbon-high","cwd":"{ws}"}}"#,
                    "\n",
                    r#"{{"event":"step_update","step_update":{{"step_index":1,"state":"DONE","step_type":"tool","tool_name":"run_command","tool_info":{{"name":"run_command","parameters":{{"CommandLine":"cd {ws} && \\\nnohup nice -n 10 agy --model gemini-4-neon-xhigh -p \"Verify parser\" > workers/neon-1.log 2>&1 &"}},"output":"started"}}}}}}"#,
                    "\n"
                ),
                ws = workspace.display()
            ),
        )
        .unwrap();
        std::fs::write(
            &worker_log,
            format!(
                r#"{{"event":"init","timestamp":"2026-12-08T18:01:02Z","conversation_id":"conv-worker","model":"gemini-4-neon-xhigh","cwd":"{}"}}{}"#,
                workspace.display(),
                "\n"
            ),
        )
        .unwrap();

        let mut pipeline = ActivityPipeline::new(env, true);
        let events = vec![
            ProcEvent::Upsert(ObservedProcess {
                pid: 8100,
                ppid: Some(1),
                exe: Some(PathBuf::from("/opt/synthetic/bin/claude")),
                args: vec!["claude".into()],
                cwd: Some(workspace.clone()),
                started_at: 1_700_000_000.0,
            }),
            ProcEvent::Upsert(ObservedProcess {
                pid: 8200,
                ppid: Some(1),
                exe: Some(PathBuf::from("/opt/synthetic/bin/agy")),
                args: vec![
                    "agy".into(),
                    "--model".into(),
                    "gemini-4-carbon-high".into(),
                    "-p".into(),
                    "Lead brief".into(),
                ],
                cwd: Some(workspace.clone()),
                started_at: 1_700_000_100.0,
            }),
            // Worker reparented to PID 1 (`launchd`) after intermediate `nohup` shell exited.
            ProcEvent::Upsert(ObservedProcess {
                pid: 8201,
                ppid: Some(1),
                exe: Some(PathBuf::from("/opt/synthetic/bin/agy")),
                args: vec![
                    "agy".into(),
                    "--model".into(),
                    "gemini-4-neon-xhigh".into(),
                    "-p".into(),
                    "Verify parser".into(),
                ],
                cwd: Some(workspace.clone()),
                started_at: 1_700_000_102.0,
            }),
        ];

        let open_lookup = |pid: u32| -> ProcOpenFiles {
            match pid {
                8100 => ProcOpenFiles {
                    cwd: Some(workspace.clone()),
                    files: vec![ProcOpenFile {
                        fd: 5,
                        path: claude_session.clone(),
                        readable: true,
                        writable: true,
                    }],
                },
                8200 => ProcOpenFiles {
                    cwd: Some(workspace.clone()),
                    files: vec![ProcOpenFile {
                        fd: 6,
                        path: lead_log.clone(),
                        readable: false,
                        writable: true,
                    }],
                },
                8201 => ProcOpenFiles {
                    cwd: Some(workspace.clone()),
                    files: vec![ProcOpenFile {
                        fd: 6,
                        path: worker_log.clone(),
                        readable: false,
                        writable: true,
                    }],
                },
                _ => ProcOpenFiles::default(),
            }
        };

        pipeline.ingest_processes(events, open_lookup, 1_700_000_105.0);
        let snap = pipeline.snapshot();

        let claude_node = snap.agents.iter().find(|a| a.pid == Some(8100)).unwrap();
        assert_eq!(claude_node.model.as_deref(), Some("claude-opus-4-6"));
        assert!(claude_node.link.is_linked());

        let lead_node = snap.agents.iter().find(|a| a.pid == Some(8200)).unwrap();
        let worker_node = snap.agents.iter().find(|a| a.pid == Some(8201)).unwrap();
        assert_eq!(worker_node.parent_id.as_ref(), Some(&lead_node.id));

        let spawn_msg = snap
            .messages
            .iter()
            .find(|m| m.from == lead_node.id && m.to == worker_node.id)
            .expect("spawn prompt message from lead to reparented nohup worker");
        assert_eq!(spawn_msg.kind, MessageKind::SpawnPrompt);
        assert_eq!(spawn_msg.text, "Verify parser");
    }
}
