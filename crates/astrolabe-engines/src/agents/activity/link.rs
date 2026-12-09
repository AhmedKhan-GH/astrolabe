//! Session linking between observed agent processes and local transcripts.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs::File;
use std::io::{BufRead, BufReader, Read};
use std::path::{Component, Path, PathBuf};

use serde_json::Value;

use super::model::{AgentId, LinkState};

/// POSIX `time_t` 1-second resolution quantum used as the lower bound tolerance
/// when matching process start timestamps against rollout `session_meta` times.
const POSIX_TIME_T_QUANTUM_SECS: f64 = 1.0;

/// One open file descriptor observed on a local process via `libproc`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ProcOpenFile {
    pub fd: i32,
    pub path: PathBuf,
    pub readable: bool,
    pub writable: bool,
}

/// Snapshot of a process's current working directory and open vnode files.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ProcOpenFiles {
    pub cwd: Option<PathBuf>,
    pub files: Vec<ProcOpenFile>,
}

/// Candidate `codex exec` process considered for batch rollout linking.
#[derive(Clone, Debug, PartialEq)]
pub struct CodexCandidate {
    pub id: AgentId,
    pub cwd: Option<PathBuf>,
    pub started_at: f64,
    pub open: ProcOpenFiles,
}

/// Inspect the current working directory and open vnode file descriptors of
/// `pid` in read-only mode using macOS `libproc`.
pub fn inspect_open_files(pid: u32) -> ProcOpenFiles {
    #[cfg(target_os = "macos")]
    {
        macos::inspect_open_files(pid)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = pid;
        ProcOpenFiles::default()
    }
}

#[cfg(target_os = "macos")]
mod macos {
    use std::ffi::OsStr;
    use std::mem::{size_of, size_of_val, zeroed};
    use std::os::unix::ffi::OsStrExt;
    use std::path::PathBuf;

    use super::{ProcOpenFile, ProcOpenFiles};

    /// `<sys/proc_info.h>`: `#define PROC_PIDFDVNODEPATHINFO 2`.
    const PROC_PIDFDVNODEPATHINFO: libc::c_int = 2;
    /// `<sys/fcntl.h>`: `#define FREAD 0x00000001`.
    const FREAD: u32 = 0x0000_0001;
    /// `<sys/fcntl.h>`: `#define FWRITE 0x00000002`.
    const FWRITE: u32 = 0x0000_0002;

    /// `<sys/proc_info.h>`: `struct proc_fileinfo`.
    #[repr(C)]
    struct ProcFileInfo {
        fi_openflags: u32,
        fi_status: u32,
        fi_offset: libc::off_t,
        fi_type: i32,
        fi_guardflags: u32,
    }

    /// `<sys/proc_info.h>`: `struct vnode_fdinfowithpath`.
    #[repr(C)]
    struct VnodeFdInfoWithPath {
        pfi: ProcFileInfo,
        pvip: libc::vnode_info_path,
    }

    fn decode_vnode_path(vip: &libc::vnode_info_path) -> Option<PathBuf> {
        let max_len = size_of_val(&vip.vip_path).min(libc::PROC_PIDPATHINFO_MAXSIZE as usize);
        // SAFETY: `vip.vip_path` is a contiguous `[c_char; MAXPATHLEN]` byte array inside `vnode_info_path`.
        let bytes =
            unsafe { std::slice::from_raw_parts(vip.vip_path.as_ptr().cast::<u8>(), max_len) };
        let nul = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
        if nul == 0 {
            return None;
        }
        Some(PathBuf::from(OsStr::from_bytes(&bytes[..nul])))
    }

    pub(super) fn inspect_open_files(pid: u32) -> ProcOpenFiles {
        if pid == 0 || pid > i32::MAX as u32 {
            return ProcOpenFiles::default();
        }
        let pid_i32 = pid as libc::c_int;

        // SAFETY: `proc_vnodepathinfo` is a plain C struct; zeroed memory is valid.
        let mut vnode_info: libc::proc_vnodepathinfo = unsafe { zeroed() };
        let vnode_size = size_of::<libc::proc_vnodepathinfo>() as libc::c_int;
        // SAFETY: buffer pointer and byte size match `proc_vnodepathinfo`.
        let rc = unsafe {
            libc::proc_pidinfo(
                pid_i32,
                libc::PROC_PIDVNODEPATHINFO,
                0,
                (&raw mut vnode_info).cast(),
                vnode_size,
            )
        };
        let cwd = if rc == vnode_size {
            decode_vnode_path(&vnode_info.pvi_cdir)
        } else {
            None
        };

        // SAFETY: NULL buffer queries the required byte size for `PROC_PIDLISTFDS`.
        let needed = unsafe {
            libc::proc_pidinfo(pid_i32, libc::PROC_PIDLISTFDS, 0, std::ptr::null_mut(), 0)
        };
        if needed <= 0 {
            return ProcOpenFiles {
                cwd,
                files: Vec::new(),
            };
        }

        let fd_size = size_of::<libc::proc_fdinfo>();
        let cap = (needed as usize / fd_size)
            .saturating_add(1)
            .saturating_mul(2);
        // SAFETY: `proc_fdinfo` is a plain C struct; zeroed storage is valid.
        let mut fds: Vec<libc::proc_fdinfo> = vec![unsafe { zeroed() }; cap];
        // SAFETY: buffer pointer and byte size match `fds`.
        let got_bytes = unsafe {
            libc::proc_pidinfo(
                pid_i32,
                libc::PROC_PIDLISTFDS,
                0,
                fds.as_mut_ptr().cast(),
                (fds.len() * fd_size) as libc::c_int,
            )
        };
        if got_bytes <= 0 {
            return ProcOpenFiles {
                cwd,
                files: Vec::new(),
            };
        }

        let count = (got_bytes as usize) / fd_size;
        let mut files = Vec::new();
        let info_size = size_of::<VnodeFdInfoWithPath>() as libc::c_int;

        for entry in &fds[..count] {
            if entry.proc_fdtype as libc::c_int != libc::PROX_FDTYPE_VNODE {
                continue;
            }
            // SAFETY: `VnodeFdInfoWithPath` is `#[repr(C)]` matching `struct vnode_fdinfowithpath`.
            let mut info: VnodeFdInfoWithPath = unsafe { zeroed() };
            // SAFETY: buffer pointer and byte size match `VnodeFdInfoWithPath`.
            let got = unsafe {
                libc::proc_pidfdinfo(
                    pid_i32,
                    entry.proc_fd,
                    PROC_PIDFDVNODEPATHINFO,
                    (&raw mut info).cast(),
                    info_size,
                )
            };
            if got == info_size
                && let Some(path) = decode_vnode_path(&info.pvip)
            {
                files.push(ProcOpenFile {
                    fd: entry.proc_fd,
                    path,
                    readable: (info.pfi.fi_openflags & FREAD) != 0,
                    writable: (info.pfi.fi_openflags & FWRITE) != 0,
                });
            }
        }

        ProcOpenFiles { cwd, files }
    }
}

fn canonical_or_raw(path: &Path) -> PathBuf {
    path.canonicalize().unwrap_or_else(|_| path.to_path_buf())
}

fn path_starts_with(path: &Path, prefix: &Path) -> bool {
    if path.starts_with(prefix) {
        return true;
    }
    canonical_or_raw(path).starts_with(canonical_or_raw(prefix))
}

fn is_dev_path(path: &Path) -> bool {
    path == Path::new("/dev") || path.starts_with("/dev/")
}

fn is_non_regular_existing(path: &Path) -> bool {
    std::fs::metadata(path).is_ok_and(|meta| !meta.is_file())
}

fn read_first_line(path: &Path) -> Option<String> {
    let max_bytes = crate::agents::limits::codex::TAIL;
    let file = File::open(path).ok()?;
    let file_len = file.metadata().map(|m| m.len()).unwrap_or(0);
    let mut reader = BufReader::new(file.take(max_bytes));
    let mut line = String::new();
    let n = reader.read_line(&mut line).ok()?;
    if n == 0 || (!line.ends_with('\n') && file_len > max_bytes) {
        return None;
    }
    let trimmed = line.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

fn parse_agy_init_conversation_id(line: &str) -> Option<String> {
    let value: Value = serde_json::from_str(line).ok()?;
    if value.get("event").and_then(Value::as_str) != Some("init") {
        return None;
    }
    value
        .get("conversation_id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .map(str::to_owned)
}

/// Link an `agy` process to its stdout `stream-json` transcript from open file
/// descriptors and optional `presence/<id>.lock` or `conversations/<id>.db`
/// identity confirmation.
pub fn link_agy(open: &ProcOpenFiles, home: &Path) -> LinkState {
    let agy_dir = home.join(".gemini/antigravity-cli");
    let presence_dir = agy_dir.join("presence");
    let conv_dir = agy_dir.join("conversations");

    let mut open_conv_ids = BTreeSet::new();
    let mut seen_canon = HashSet::new();
    let mut candidates: Vec<(PathBuf, Option<String>)> = Vec::new();

    for file in &open.files {
        if let Some(name) = file.path.file_name().and_then(|s| s.to_str()) {
            if path_starts_with(&file.path, &presence_dir)
                && let Some(id) = name.strip_suffix(".lock")
                && !id.is_empty()
            {
                open_conv_ids.insert(id.to_owned());
            } else if path_starts_with(&file.path, &conv_dir)
                && let Some(id) = name.strip_suffix(".db")
                && !id.is_empty()
            {
                open_conv_ids.insert(id.to_owned());
            }
        }

        if !file.writable
            || is_dev_path(&file.path)
            || path_starts_with(&file.path, &agy_dir)
            || is_non_regular_existing(&file.path)
        {
            continue;
        }

        let canon = canonical_or_raw(&file.path);
        if seen_canon.insert(canon) {
            let init_cid =
                read_first_line(&file.path).and_then(|line| parse_agy_init_conversation_id(&line));
            candidates.push((file.path.clone(), init_cid));
        }
    }

    if !open_conv_ids.is_empty() {
        let matched: Vec<(PathBuf, String)> = candidates
            .iter()
            .filter_map(|(path, init_cid)| {
                let cid = init_cid.as_ref()?;
                open_conv_ids
                    .contains(cid)
                    .then(|| (path.clone(), cid.clone()))
            })
            .collect();
        if matched.len() == 1 {
            let (path, cid) = matched.into_iter().next().unwrap();
            return LinkState::Linked {
                path,
                session_id: Some(cid),
            };
        }
        if matched.len() > 1 {
            return LinkState::Unlinked;
        }
    }

    if candidates.len() == 1 {
        let (path, init_cid) = candidates.into_iter().next().unwrap();
        let conflicts = init_cid
            .as_ref()
            .is_some_and(|cid| !open_conv_ids.is_empty() && !open_conv_ids.contains(cid));
        if conflicts {
            return LinkState::Unlinked;
        }
        let session_id = init_cid.or_else(|| {
            if open_conv_ids.len() == 1 {
                open_conv_ids.into_iter().next()
            } else {
                None
            }
        });
        return LinkState::Linked { path, session_id };
    }

    LinkState::Unlinked
}

/// Encode a working directory path into Claude Code's `~/.claude/projects/<dir>`
/// folder name by replacing every non-ASCII-alphanumeric character with `'-'`.
pub fn encode_claude_project_dir(cwd: &str) -> String {
    cwd.chars()
        .map(|ch| if ch.is_ascii_alphanumeric() { ch } else { '-' })
        .collect()
}

fn path_has_component(path: &Path, target: &str) -> bool {
    path.components()
        .any(|comp| matches!(comp, Component::Normal(name) if name.to_str() == Some(target)))
}

fn parse_claude_stream_json_header(line: &str) -> Option<Option<String>> {
    let value: Value = serde_json::from_str(line).ok()?;
    let obj = value.as_object()?;
    obj.get("type").and_then(Value::as_str)?;
    let session_id = obj
        .get("session_id")
        .or_else(|| obj.get("sessionId"))
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .map(str::to_owned);
    Some(session_id)
}

fn parse_claude_session_started_at(value: &Value) -> Option<f64> {
    if let Some(ts) = value.as_f64() {
        return Some(if ts > 1e11 { ts / 1000.0 } else { ts });
    }
    value.as_str().and_then(crate::agents::limits::codex::epoch)
}

/// Link a Claude Code process to its JSONL transcript using open file
/// descriptors first, then `~/.claude/sessions/<pid>.json` with PID and start
/// time validation.
pub fn link_claude(pid: u32, started_at: f64, open: &ProcOpenFiles, home: &Path) -> LinkState {
    let claude_dir = home.join(".claude");
    let projects_dir = claude_dir.join("projects");

    // Step 1a: unique open `.jsonl` directly under `~/.claude/projects`.
    let mut project_seen = HashSet::new();
    let mut project_files = Vec::new();
    for file in &open.files {
        if path_starts_with(&file.path, &projects_dir)
            && file.path.extension().and_then(|ext| ext.to_str()) == Some("jsonl")
            && !path_has_component(&file.path, "subagents")
            && !is_non_regular_existing(&file.path)
        {
            let canon = canonical_or_raw(&file.path);
            if project_seen.insert(canon) {
                project_files.push(file.path.clone());
            }
        }
    }
    if project_files.len() == 1 {
        let path = project_files.into_iter().next().unwrap();
        let session_id = path.file_stem().and_then(|s| s.to_str()).map(str::to_owned);
        return LinkState::Linked { path, session_id };
    }

    // Step 1b: unique writable stdout `stream-json` file outside `/dev/` and `~/.claude/`.
    if project_files.is_empty() {
        let mut stream_seen = HashSet::new();
        let mut stream_files: Vec<(PathBuf, Option<String>)> = Vec::new();
        for file in &open.files {
            if !file.writable
                || is_dev_path(&file.path)
                || path_starts_with(&file.path, &claude_dir)
                || is_non_regular_existing(&file.path)
            {
                continue;
            }
            let first_line = read_first_line(&file.path);
            let parsed = match first_line.as_deref() {
                Some(line) => match parse_claude_stream_json_header(line) {
                    Some(sid) => Some(sid),
                    None => continue,
                },
                None if file.fd == 1 => Some(None),
                None => continue,
            };
            let canon = canonical_or_raw(&file.path);
            if stream_seen.insert(canon) {
                stream_files.push((file.path.clone(), parsed.flatten()));
            }
        }
        if stream_files.len() == 1 {
            let (path, session_id) = stream_files.into_iter().next().unwrap();
            return LinkState::Linked { path, session_id };
        }
    }

    // Step 2: `~/.claude/sessions/<pid>.json`.
    let session_file = claude_dir.join("sessions").join(format!("{pid}.json"));
    let Ok(text) = std::fs::read_to_string(&session_file) else {
        return LinkState::Unlinked;
    };
    let Ok(value) = serde_json::from_str::<Value>(&text) else {
        return LinkState::Unlinked;
    };
    let Some(json_pid) = value
        .get("pid")
        .and_then(Value::as_u64)
        .and_then(|p| u32::try_from(p).ok())
    else {
        return LinkState::Unlinked;
    };
    if json_pid != pid {
        return LinkState::Unlinked;
    }

    if started_at > 0.0
        && let Some(session_started_at) = value
            .get("startedAt")
            .and_then(parse_claude_session_started_at)
        && (session_started_at - started_at).abs() > crate::agents::MIN_GAP.as_secs_f64()
    {
        return LinkState::Unlinked;
    }

    let Some(session_id) = value
        .get("sessionId")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty() && !id.contains('/') && !id.contains('\\'))
        .map(str::to_owned)
    else {
        return LinkState::Unlinked;
    };

    let filename = format!("{session_id}.jsonl");
    if let Some(cwd) = value
        .get("cwd")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        let direct = projects_dir
            .join(encode_claude_project_dir(cwd))
            .join(&filename);
        if direct.is_file() {
            return LinkState::Linked {
                path: direct,
                session_id: Some(session_id),
            };
        }
        if let Ok(canon_cwd) = Path::new(cwd).canonicalize()
            && let Some(canon_str) = canon_cwd.to_str()
        {
            let encoded_canon = projects_dir
                .join(encode_claude_project_dir(canon_str))
                .join(&filename);
            if encoded_canon.is_file() {
                return LinkState::Linked {
                    path: encoded_canon,
                    session_id: Some(session_id),
                };
            }
        }
    }

    // Fallback: unique `~/.claude/projects/*/<sessionId>.jsonl`.
    let mut matches = Vec::new();
    let mut seen = HashSet::new();
    if let Ok(entries) = std::fs::read_dir(&projects_dir) {
        for entry in entries.flatten() {
            let dir = entry.path();
            if !dir.is_dir() {
                continue;
            }
            let candidate = dir.join(&filename);
            if candidate.is_file() && seen.insert(canonical_or_raw(&candidate)) {
                matches.push(candidate);
            }
        }
    }

    if matches.len() == 1 {
        return LinkState::Linked {
            path: matches.into_iter().next().unwrap(),
            session_id: Some(session_id),
        };
    }

    LinkState::Unlinked
}

fn check_claude_task_candidate(
    tasks_dir: &Path,
    filename: &str,
    seen: &mut HashSet<PathBuf>,
    out: &mut Vec<PathBuf>,
) {
    let candidate = tasks_dir.join(filename);
    if candidate.exists() && seen.insert(canonical_or_raw(&candidate)) {
        out.push(candidate);
    }
}

fn collect_claude_task_outputs_in_dir(
    claude_dir: &Path,
    filename: &str,
    seen: &mut HashSet<PathBuf>,
    out: &mut Vec<PathBuf>,
) {
    // 1. Direct `claude-*/tasks/<agent_id>.output`.
    check_claude_task_candidate(&claude_dir.join("tasks"), filename, seen, out);

    let Ok(projects) = std::fs::read_dir(claude_dir) else {
        return;
    };
    for project in projects.flatten() {
        let Ok(file_type) = project.file_type() else {
            continue;
        };
        if !file_type.is_dir() {
            continue;
        }
        let name = project.file_name();
        if matches!(
            name.to_str(),
            Some("tasks" | "scratchpad" | "bundled-skills" | "bash-edit-diff")
        ) {
            continue;
        }
        let project_path = project.path();
        // 2. Project-level `claude-*/<project>/tasks/<agent_id>.output`.
        check_claude_task_candidate(&project_path.join("tasks"), filename, seen, out);

        let Ok(sessions) = std::fs::read_dir(&project_path) else {
            continue;
        };
        for session in sessions.flatten() {
            let Ok(sft) = session.file_type() else {
                continue;
            };
            if !sft.is_dir() {
                continue;
            }
            let sname = session.file_name();
            if matches!(sname.to_str(), Some("tasks" | "scratchpad")) {
                continue;
            }
            // 3. Session-level `claude-*/<project>/<session>/tasks/<agent_id>.output`
            // without descending into `scratchpad` or deeper temporary trees.
            check_claude_task_candidate(&session.path().join("tasks"), filename, seen, out);
        }
    }
}

/// Link a Claude Code subagent task to its transcript file using the parent
/// tool result `output_file`, sibling `<session>/subagents/agent-<id>.jsonl`,
/// or a unique match under `claude-*/**/tasks/<agent_id>.output`.
pub fn link_claude_subagent(
    parent_session_path: Option<&Path>,
    agent_id: &str,
    output_file: Option<&Path>,
    home: &Path,
    tmp_roots: &[PathBuf],
) -> LinkState {
    if agent_id.is_empty()
        || agent_id.contains('/')
        || agent_id.contains('\\')
        || agent_id.contains("..")
    {
        return LinkState::Unlinked;
    }

    if let Some(path) = output_file
        && path.exists()
    {
        return LinkState::Linked {
            path: path.to_path_buf(),
            session_id: Some(agent_id.to_owned()),
        };
    }

    let subagent_file = format!("agent-{agent_id}.jsonl");
    if let Some(parent_path) = parent_session_path
        && let (Some(parent_dir), Some(session_stem)) =
            (parent_path.parent(), parent_path.file_stem())
    {
        let sibling = parent_dir
            .join(session_stem)
            .join("subagents")
            .join(&subagent_file);
        if sibling.exists() {
            return LinkState::Linked {
                path: sibling,
                session_id: Some(agent_id.to_owned()),
            };
        }
    }

    let task_filename = format!("{agent_id}.output");
    let mut matches = Vec::new();
    let mut seen = HashSet::new();

    for root in tmp_roots {
        let Ok(entries) = std::fs::read_dir(root) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            if !file_type.is_dir() {
                continue;
            }
            let name = entry.file_name();
            if name.to_str().is_some_and(|s| s.starts_with("claude-")) {
                collect_claude_task_outputs_in_dir(
                    &entry.path(),
                    &task_filename,
                    &mut seen,
                    &mut matches,
                );
            }
        }
    }

    if matches.len() == 1 {
        return LinkState::Linked {
            path: matches.into_iter().next().unwrap(),
            session_id: Some(agent_id.to_owned()),
        };
    }
    if matches.len() > 1 {
        return LinkState::Unlinked;
    }

    // Fallback under `~/.claude/projects/*/*/subagents/agent-<agent_id>.jsonl` when unambiguous.
    let projects_dir = home.join(".claude/projects");
    let mut home_matches = Vec::new();
    let mut home_seen = HashSet::new();
    if let Ok(projects) = std::fs::read_dir(&projects_dir) {
        for project in projects.flatten() {
            let project_path = project.path();
            if !project_path.is_dir() {
                continue;
            }
            let Ok(sessions) = std::fs::read_dir(&project_path) else {
                continue;
            };
            for session in sessions.flatten() {
                let session_path = session.path();
                if !session_path.is_dir() {
                    continue;
                }
                let candidate = session_path.join("subagents").join(&subagent_file);
                if candidate.exists() && home_seen.insert(canonical_or_raw(&candidate)) {
                    home_matches.push(candidate);
                }
            }
        }
    }

    if home_matches.len() == 1 {
        return LinkState::Linked {
            path: home_matches.into_iter().next().unwrap(),
            session_id: Some(agent_id.to_owned()),
        };
    }

    LinkState::Unlinked
}

struct CodexRolloutMeta {
    path: PathBuf,
    canon_cwd: PathBuf,
    epoch: f64,
    session_id: Option<String>,
}

fn is_rollout_filename(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.starts_with("rollout-") && name.ends_with(".jsonl"))
}

fn read_codex_session_meta_value(path: &Path) -> Option<Value> {
    let line = read_first_line(path)?;
    let value: Value = serde_json::from_str(&line).ok()?;
    (value.get("type").and_then(Value::as_str) == Some("session_meta")).then_some(value)
}

fn extract_codex_session_id(meta: &Value) -> Option<String> {
    let payload = meta.get("payload")?;
    payload
        .get("session_id")
        .or_else(|| payload.get("id"))
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .map(str::to_owned)
}

fn read_codex_rollout_meta(path: &Path) -> Option<CodexRolloutMeta> {
    let meta = read_codex_session_meta_value(path)?;
    let payload = meta.get("payload")?;
    let cwd_str = payload
        .get("cwd")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())?;
    let epoch = payload
        .get("timestamp")
        .and_then(Value::as_str)
        .or_else(|| meta.get("timestamp").and_then(Value::as_str))
        .and_then(crate::agents::limits::codex::epoch)?;
    let session_id = extract_codex_session_id(&meta);

    Some(CodexRolloutMeta {
        path: path.to_path_buf(),
        canon_cwd: canonical_or_raw(Path::new(cwd_str)),
        epoch,
        session_id,
    })
}

fn collect_rollout_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        let path = entry.path();
        if file_type.is_dir() {
            collect_rollout_files(&path, out);
        } else if is_rollout_filename(&path) {
            out.push(path);
        }
    }
}

/// Link a batch of `codex exec` candidates to unclaimed `rollout-*.jsonl` files
/// under `sessions_dir`.
///
/// Direct open file descriptors are linked first; remaining candidates match
/// `(cwd, start_time)` only when a candidate matches uniquely one rollout and
/// no other candidate matches that rollout.
pub fn link_codex(
    candidates: &[CodexCandidate],
    sessions_dir: &Path,
    claimed: &HashSet<PathBuf>,
) -> BTreeMap<AgentId, LinkState> {
    let mut results: BTreeMap<AgentId, LinkState> = candidates
        .iter()
        .map(|c| (c.id.clone(), LinkState::Unlinked))
        .collect();
    let mut claimed_canon: HashSet<PathBuf> = claimed.iter().map(|p| canonical_or_raw(p)).collect();

    // Step 1: direct open rollout file descriptors under `sessions_dir`.
    let mut open_rollouts_per_cand: Vec<Vec<(PathBuf, PathBuf)>> =
        Vec::with_capacity(candidates.len());
    let mut rollout_holder_count: HashMap<PathBuf, usize> = HashMap::new();

    for cand in candidates {
        let mut seen = HashSet::new();
        let mut mine = Vec::new();
        for file in &cand.open.files {
            if is_rollout_filename(&file.path) && path_starts_with(&file.path, sessions_dir) {
                let canon = canonical_or_raw(&file.path);
                if !claimed_canon.contains(&canon) && seen.insert(canon.clone()) {
                    *rollout_holder_count.entry(canon.clone()).or_insert(0) += 1;
                    mine.push((file.path.clone(), canon));
                }
            }
        }
        open_rollouts_per_cand.push(mine);
    }

    let mut remaining_indices = Vec::new();
    for (idx, cand) in candidates.iter().enumerate() {
        let mine = &open_rollouts_per_cand[idx];
        if mine.len() == 1 {
            let (path, canon) = &mine[0];
            if rollout_holder_count.get(canon).copied().unwrap_or(0) == 1
                && claimed_canon.insert(canon.clone())
            {
                let session_id =
                    read_codex_session_meta_value(path).and_then(|v| extract_codex_session_id(&v));
                results.insert(
                    cand.id.clone(),
                    LinkState::Linked {
                        path: path.clone(),
                        session_id,
                    },
                );
                continue;
            }
        }
        remaining_indices.push(idx);
    }

    if remaining_indices.is_empty() {
        return results;
    }

    // Step 2: `(canonical_cwd, start_time)` window matching against unclaimed rollouts.
    let mut rollout_paths = Vec::new();
    collect_rollout_files(sessions_dir, &mut rollout_paths);
    rollout_paths.sort();

    let mut rollouts = Vec::new();
    let mut seen_rollouts = HashSet::new();
    for path in rollout_paths {
        let canon = canonical_or_raw(&path);
        if claimed_canon.contains(&canon) || !seen_rollouts.insert(canon) {
            continue;
        }
        if let Some(meta) = read_codex_rollout_meta(&path) {
            rollouts.push(meta);
        }
    }

    let min_gap_secs = crate::agents::MIN_GAP.as_secs_f64();
    let mut cand_matches: Vec<Vec<usize>> = vec![Vec::new(); remaining_indices.len()];
    let mut rollout_matches: Vec<Vec<usize>> = vec![Vec::new(); rollouts.len()];

    for (rem_pos, &cand_idx) in remaining_indices.iter().enumerate() {
        let cand = &candidates[cand_idx];
        let Some(cwd) = cand.cwd.as_deref().or(cand.open.cwd.as_deref()) else {
            continue;
        };
        let cand_cwd = canonical_or_raw(cwd);
        let lo = cand.started_at - POSIX_TIME_T_QUANTUM_SECS;
        let hi = cand.started_at + min_gap_secs;

        for (r_idx, rollout) in rollouts.iter().enumerate() {
            if rollout.canon_cwd == cand_cwd && rollout.epoch >= lo && rollout.epoch <= hi {
                cand_matches[rem_pos].push(r_idx);
                rollout_matches[r_idx].push(rem_pos);
            }
        }
    }

    for (rem_pos, &cand_idx) in remaining_indices.iter().enumerate() {
        if cand_matches[rem_pos].len() != 1 {
            continue;
        }
        let r_idx = cand_matches[rem_pos][0];
        if rollout_matches[r_idx].len() != 1 {
            continue;
        }
        let rollout = &rollouts[r_idx];
        results.insert(
            candidates[cand_idx].id.clone(),
            LinkState::Linked {
                path: rollout.path.clone(),
                session_id: rollout.session_id.clone(),
            },
        );
    }

    results
}

#[cfg(test)]
mod tests {
    use super::*;

    fn open_file(fd: i32, path: PathBuf, readable: bool, writable: bool) -> ProcOpenFile {
        ProcOpenFile {
            fd,
            path,
            readable,
            writable,
        }
    }

    #[test]
    fn link_agy_handles_duplicated_stdout_presence_tty_and_conflicts() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        let agy_dir = home.join(".gemini/antigravity-cli");
        let cli_log = agy_dir.join("log/cli-100.log");
        let crash_log = agy_dir.join("crashes/crash_100.log");
        let lock_file = agy_dir.join("presence/conv-alpha.lock");
        let worker_log = home.join("scratch/worker-alpha.log");
        let other_log = home.join("scratch/worker-beta.log");

        std::fs::create_dir_all(cli_log.parent().unwrap()).unwrap();
        std::fs::create_dir_all(crash_log.parent().unwrap()).unwrap();
        std::fs::create_dir_all(lock_file.parent().unwrap()).unwrap();
        std::fs::create_dir_all(worker_log.parent().unwrap()).unwrap();
        std::fs::write(&cli_log, "").unwrap();
        std::fs::write(&crash_log, "").unwrap();
        std::fs::write(&lock_file, "").unwrap();
        std::fs::write(
            &worker_log,
            "{\"event\":\"init\",\"conversation_id\":\"conv-alpha\"}\n{\"event\":\"result\"}\n",
        )
        .unwrap();
        std::fs::write(
            &other_log,
            "{\"event\":\"init\",\"conversation_id\":\"conv-other\"}\n",
        )
        .unwrap();

        // Case 1: duplicated 5w/6w stdout + 1w internal cli-*.log + presence/<id>.lock -> Linked.
        let open_dup = ProcOpenFiles {
            cwd: Some(home.to_path_buf()),
            files: vec![
                open_file(1, cli_log.clone(), false, true),
                open_file(2, crash_log.clone(), false, true),
                open_file(4, lock_file.clone(), true, true),
                open_file(5, worker_log.clone(), false, true),
                open_file(6, worker_log.clone(), false, true),
            ],
        };
        assert_eq!(
            link_agy(&open_dup, home),
            LinkState::Linked {
                path: worker_log.clone(),
                session_id: Some("conv-alpha".into())
            }
        );

        // Case 2: TTY-only + internal cli log -> Unlinked.
        let open_tty = ProcOpenFiles {
            cwd: Some(home.to_path_buf()),
            files: vec![
                open_file(0, PathBuf::from("/dev/ttys001"), true, true),
                open_file(1, cli_log.clone(), false, true),
                open_file(2, PathBuf::from("/dev/ttys001"), true, true),
                open_file(4, lock_file.clone(), true, true),
            ],
        };
        assert_eq!(link_agy(&open_tty, home), LinkState::Unlinked);

        // Case 3: two writable files with no presence lock disambiguation -> Unlinked.
        let open_ambiguous = ProcOpenFiles {
            cwd: Some(home.to_path_buf()),
            files: vec![
                open_file(1, cli_log.clone(), false, true),
                open_file(5, worker_log.clone(), false, true),
                open_file(6, other_log.clone(), false, true),
            ],
        };
        assert_eq!(link_agy(&open_ambiguous, home), LinkState::Unlinked);

        // Case 4: single candidate whose init.conversation_id conflicts with open presence lock -> Unlinked.
        let open_conflict = ProcOpenFiles {
            cwd: Some(home.to_path_buf()),
            files: vec![
                open_file(4, lock_file.clone(), true, true),
                open_file(5, other_log.clone(), false, true),
            ],
        };
        assert_eq!(link_agy(&open_conflict, home), LinkState::Unlinked);

        // Case 5: two writable files disambiguated by matching presence/<id>.lock -> Linked.
        let open_disambiguated = ProcOpenFiles {
            cwd: Some(home.to_path_buf()),
            files: vec![
                open_file(4, lock_file, true, true),
                open_file(5, worker_log.clone(), false, true),
                open_file(6, other_log, false, true),
            ],
        };
        assert_eq!(
            link_agy(&open_disambiguated, home),
            LinkState::Linked {
                path: worker_log,
                session_id: Some("conv-alpha".into())
            }
        );
    }

    #[test]
    fn link_claude_uses_session_file_project_encoding_and_rejects_stale_pid() {
        assert_eq!(
            encode_claude_project_dir("/Users/demo/work_dir/app.1"),
            "-Users-demo-work-dir-app-1"
        );

        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        let project_cwd = home.join("repo_alpha");
        std::fs::create_dir_all(&project_cwd).unwrap();

        let encoded = encode_claude_project_dir(&project_cwd.display().to_string());
        let transcript = home
            .join(".claude/projects")
            .join(&encoded)
            .join("sess-77.jsonl");
        std::fs::create_dir_all(transcript.parent().unwrap()).unwrap();
        std::fs::write(&transcript, "{\"type\":\"user\"}\n").unwrap();

        let session_meta = home.join(".claude/sessions/4242.json");
        std::fs::create_dir_all(session_meta.parent().unwrap()).unwrap();
        // Millisecond startedAt within MIN_GAP of process start 1700000000.0.
        std::fs::write(
            &session_meta,
            format!(
                "{{\"pid\":4242,\"sessionId\":\"sess-77\",\"cwd\":\"{}\",\"startedAt\":1700000005000}}",
                project_cwd.display()
            ),
        )
        .unwrap();

        // Valid PID and timestamp within MIN_GAP -> Linked.
        let linked = link_claude(4242, 1_700_000_000.0, &ProcOpenFiles::default(), home);
        assert_eq!(
            linked,
            LinkState::Linked {
                path: transcript.clone(),
                session_id: Some("sess-77".into())
            }
        );

        // Stale recycled PID whose process started much later (outside MIN_GAP) -> Unlinked.
        let stale = link_claude(4242, 1_700_000_500.0, &ProcOpenFiles::default(), home);
        assert_eq!(stale, LinkState::Unlinked);

        // Mismatched PID inside JSON -> Unlinked.
        let bad_pid_file = home.join(".claude/sessions/4243.json");
        std::fs::write(
            &bad_pid_file,
            format!(
                "{{\"pid\":9999,\"sessionId\":\"sess-77\",\"cwd\":\"{}\",\"startedAt\":1700000000}}",
                project_cwd.display()
            ),
        )
        .unwrap();
        assert_eq!(
            link_claude(4243, 1_700_000_000.0, &ProcOpenFiles::default(), home),
            LinkState::Unlinked
        );

        // Direct open project `.jsonl` descriptor links immediately without session file.
        let open_project = ProcOpenFiles {
            cwd: Some(project_cwd),
            files: vec![open_file(7, transcript.clone(), true, true)],
        };
        assert_eq!(
            link_claude(8888, 1_700_000_000.0, &open_project, home),
            LinkState::Linked {
                path: transcript,
                session_id: Some("sess-77".into())
            }
        );
    }

    #[test]
    fn link_claude_subagent_resolves_output_file_sibling_and_tmp_task_symlink() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let tmp_root = tmp.path().join("tmp");

        let parent_session = home.join(".claude/projects/-Users-demo-repo/parent-1.jsonl");
        let subagent_jsonl =
            home.join(".claude/projects/-Users-demo-repo/parent-1/subagents/agent-sub1.jsonl");
        let tasks_dir = tmp_root.join("claude-501/-Users-demo-repo/parent-1/tasks");
        let task_output = tasks_dir.join("sub2.output");
        let task_target =
            home.join(".claude/projects/-Users-demo-repo/parent-1/subagents/agent-sub2.jsonl");

        std::fs::create_dir_all(subagent_jsonl.parent().unwrap()).unwrap();
        std::fs::create_dir_all(&tasks_dir).unwrap();
        std::fs::write(&parent_session, "").unwrap();
        std::fs::write(&subagent_jsonl, "{\"type\":\"assistant\"}\n").unwrap();
        std::fs::write(&task_target, "{\"type\":\"assistant\"}\n").unwrap();

        #[cfg(unix)]
        std::os::unix::fs::symlink(&task_target, &task_output).unwrap();
        #[cfg(not(unix))]
        std::fs::write(&task_output, "{\"type\":\"assistant\"}\n").unwrap();

        // 1. Explicit output_file takes precedence.
        assert_eq!(
            link_claude_subagent(
                Some(&parent_session),
                "sub2",
                Some(&task_output),
                &home,
                std::slice::from_ref(&tmp_root),
            ),
            LinkState::Linked {
                path: task_output.clone(),
                session_id: Some("sub2".into())
            }
        );

        // 2. Sibling `<parent_dir>/<session_stem>/subagents/agent-<id>.jsonl`.
        assert_eq!(
            link_claude_subagent(
                Some(&parent_session),
                "sub1",
                None,
                &home,
                std::slice::from_ref(&tmp_root),
            ),
            LinkState::Linked {
                path: subagent_jsonl,
                session_id: Some("sub1".into())
            }
        );

        // 3. Unique `tmp_roots` match `claude-*/**/tasks/<id>.output` (including symlink).
        assert_eq!(
            link_claude_subagent(None, "sub2", None, &home, std::slice::from_ref(&tmp_root)),
            LinkState::Linked {
                path: task_output,
                session_id: Some("sub2".into())
            }
        );

        // 4. Unknown subagent remains Unlinked even when deep `scratchpad` trees exist.
        let deep_scratch =
            tmp_root.join("claude-501/-Users-demo-repo/parent-1/scratchpad/a/b/c/tasks");
        std::fs::create_dir_all(&deep_scratch).unwrap();
        std::fs::write(deep_scratch.join("missing.output"), "ignored").unwrap();
        assert_eq!(
            link_claude_subagent(Some(&parent_session), "missing", None, &home, &[tmp_root]),
            LinkState::Unlinked
        );

        // 5. Oversized binary file without a newline is bounded by `codex::TAIL` in `read_first_line`.
        let binary_blob = tmp.path().join("huge-no-newline.bin");
        std::fs::write(
            &binary_blob,
            vec![b'x'; (crate::agents::limits::codex::TAIL as usize) + 4096],
        )
        .unwrap();
        assert_eq!(read_first_line(&binary_blob), None);
    }

    fn write_rollout(path: &Path, cwd: &Path, iso_ts: &str, session_id: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let line = format!(
            "{{\"timestamp\":\"{iso_ts}\",\"type\":\"session_meta\",\"payload\":{{\"id\":\"{session_id}\",\"timestamp\":\"{iso_ts}\",\"cwd\":\"{}\"}}}}\n",
            cwd.display()
        );
        std::fs::write(path, line).unwrap();
    }

    #[test]
    fn link_codex_matches_unique_window_rejects_ambiguous_and_uses_open_fd() {
        let tmp = tempfile::tempdir().unwrap();
        let repo_a = tmp.path().join("repo-a");
        let repo_b = tmp.path().join("repo-b");
        let sessions = tmp.path().join(".codex/sessions");
        std::fs::create_dir_all(&repo_a).unwrap();
        std::fs::create_dir_all(&repo_b).unwrap();

        let base_ts = crate::agents::limits::codex::epoch("2026-12-08T12:00:00Z").unwrap();
        let r_unique = sessions.join("2026/12/08/rollout-2026-12-08T12-00-02-u1.jsonl");
        let r_late = sessions.join("2026/12/08/rollout-2026-12-08T12-01-00-late.jsonl");
        let r_ambig_1 = sessions.join("2026/12/08/rollout-2026-12-08T12-00-01-a1.jsonl");
        let r_ambig_2 = sessions.join("2026/12/08/rollout-2026-12-08T12-00-03-a2.jsonl");

        write_rollout(&r_unique, &repo_a, "2026-12-08T12:00:02Z", "sid-unique");
        write_rollout(&r_late, &repo_b, "2026-12-08T12:01:00Z", "sid-late");

        // 1. Unique (cwd, start_time) within [-1s, +MIN_GAP] links; outside MIN_GAP stays Unlinked.
        let id_unique = AgentId::new("pid:10:1");
        let id_outside = AgentId::new("pid:11:1");
        let res = link_codex(
            &[
                CodexCandidate {
                    id: id_unique.clone(),
                    cwd: Some(repo_a.clone()),
                    started_at: base_ts,
                    open: ProcOpenFiles::default(),
                },
                CodexCandidate {
                    id: id_outside.clone(),
                    cwd: Some(repo_b.clone()),
                    started_at: base_ts,
                    open: ProcOpenFiles::default(),
                },
            ],
            &sessions,
            &HashSet::new(),
        );
        assert_eq!(
            res[&id_unique],
            LinkState::Linked {
                path: r_unique.clone(),
                session_id: Some("sid-unique".into())
            }
        );
        assert_eq!(res[&id_outside], LinkState::Unlinked);

        // 2. Two simultaneous codex exec in the same cwd with no open FD -> BOTH Unlinked.
        let repo_c = tmp.path().join("repo-c");
        std::fs::create_dir_all(&repo_c).unwrap();
        write_rollout(&r_ambig_1, &repo_c, "2026-12-08T12:00:01Z", "sid-a1");
        write_rollout(&r_ambig_2, &repo_c, "2026-12-08T12:00:03Z", "sid-a2");

        let id_c1 = AgentId::new("pid:20:1");
        let id_c2 = AgentId::new("pid:21:1");
        let ambig = link_codex(
            &[
                CodexCandidate {
                    id: id_c1.clone(),
                    cwd: Some(repo_c.clone()),
                    started_at: base_ts,
                    open: ProcOpenFiles::default(),
                },
                CodexCandidate {
                    id: id_c2.clone(),
                    cwd: Some(repo_c.clone()),
                    started_at: base_ts + 1.0,
                    open: ProcOpenFiles::default(),
                },
            ],
            &sessions,
            &HashSet::new(),
        );
        assert_eq!(ambig[&id_c1], LinkState::Unlinked);
        assert_eq!(ambig[&id_c2], LinkState::Unlinked);

        // 3. Disambiguated when candidate 1 holds an open FD to rollout 1 -> both link deterministically.
        let disambig = link_codex(
            &[
                CodexCandidate {
                    id: id_c1.clone(),
                    cwd: Some(repo_c.clone()),
                    started_at: base_ts,
                    open: ProcOpenFiles {
                        cwd: Some(repo_c.clone()),
                        files: vec![open_file(9, r_ambig_1.clone(), true, true)],
                    },
                },
                CodexCandidate {
                    id: id_c2.clone(),
                    cwd: Some(repo_c.clone()),
                    started_at: base_ts + 1.0,
                    open: ProcOpenFiles::default(),
                },
            ],
            &sessions,
            &HashSet::new(),
        );
        assert_eq!(
            disambig[&id_c1],
            LinkState::Linked {
                path: r_ambig_1,
                session_id: Some("sid-a1".into())
            }
        );
        assert_eq!(
            disambig[&id_c2],
            LinkState::Linked {
                path: r_ambig_2.clone(),
                session_id: Some("sid-a2".into())
            }
        );

        // 4. Flat directory layout, -1.0s POSIX quantum boundary, and claimed exclusion.
        let flat_sessions = tmp.path().join("flat-codex");
        let repo_d = tmp.path().join("repo-d");
        std::fs::create_dir_all(&repo_d).unwrap();
        let r_quantum = flat_sessions.join("rollout-quantum.jsonl");
        // Rollout timestamp is 1.0s before process start (within POSIX time_t quantum).
        write_rollout(&r_quantum, &repo_d, "2026-12-08T11:59:59Z", "sid-quantum");
        let id_d = AgentId::new("pid:30:1");
        let flat_res = link_codex(
            &[CodexCandidate {
                id: id_d.clone(),
                cwd: Some(repo_d.clone()),
                started_at: base_ts,
                open: ProcOpenFiles::default(),
            }],
            &flat_sessions,
            &HashSet::new(),
        );
        assert_eq!(
            flat_res[&id_d],
            LinkState::Linked {
                path: r_quantum.clone(),
                session_id: Some("sid-quantum".into())
            }
        );

        // Already-claimed rollout is skipped.
        let mut claimed = HashSet::new();
        claimed.insert(r_quantum);
        let claimed_res = link_codex(
            &[CodexCandidate {
                id: id_d.clone(),
                cwd: Some(repo_d),
                started_at: base_ts,
                open: ProcOpenFiles::default(),
            }],
            &flat_sessions,
            &claimed,
        );
        assert_eq!(claimed_res[&id_d], LinkState::Unlinked);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn inspect_open_files_reads_current_process_cwd_and_descriptors() {
        use std::fs::OpenOptions;

        let tmp = tempfile::tempdir().unwrap();
        let rw_path = tmp.path().join("synthetic-rw.log");
        let ro_path = tmp.path().join("synthetic-ro.log");
        std::fs::write(&rw_path, "init\n").unwrap();
        std::fs::write(&ro_path, "read\n").unwrap();

        let _rw_handle = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&rw_path)
            .unwrap();
        let _ro_handle = OpenOptions::new().read(true).open(&ro_path).unwrap();

        let open = inspect_open_files(std::process::id());
        let expected_cwd = canonical_or_raw(&std::env::current_dir().unwrap());
        assert_eq!(
            open.cwd.as_deref().map(canonical_or_raw),
            Some(expected_cwd)
        );

        let rw_canon = canonical_or_raw(&rw_path);
        let ro_canon = canonical_or_raw(&ro_path);

        let rw_entry = open
            .files
            .iter()
            .find(|f| canonical_or_raw(&f.path) == rw_canon)
            .expect("read-write temp file should be reported");
        assert!(rw_entry.readable);
        assert!(rw_entry.writable);

        let ro_entry = open
            .files
            .iter()
            .find(|f| canonical_or_raw(&f.path) == ro_canon)
            .expect("read-only temp file should be reported");
        assert!(ro_entry.readable);
        assert!(!ro_entry.writable);
    }

    #[test]
    fn live_smoke_process_and_open_files() {
        let probe_dir = crate::agents::paths::probe_dir();
        let signin_dir = crate::agents::paths::signin_dir();
        let home = crate::agents::paths::home();
        let processes = super::super::process::snapshot_once();
        let self_pid = std::process::id();
        assert!(
            processes.iter().any(|obs| obs.pid == self_pid),
            "snapshot_once must observe the active same-UID test process"
        );

        let mut matched_agents = 0usize;
        for obs in &processes {
            let Some(classified) = super::super::process::classify_command(
                obs.exe.as_deref(),
                &obs.args,
                obs.cwd.as_deref(),
                &probe_dir,
                &signin_dir,
            ) else {
                continue;
            };
            matched_agents += 1;
            let open = inspect_open_files(obs.pid);
            // Exercise the read-only linker paths without printing or asserting personal content.
            match classified.kind {
                super::super::model::AgentKind::Agy => {
                    let _ = link_agy(&open, &home);
                }
                super::super::model::AgentKind::Claude => {
                    let _ = link_claude(obs.pid, obs.started_at, &open, &home);
                }
                super::super::model::AgentKind::Codex => {
                    let candidate = CodexCandidate {
                        id: AgentId::new(format!("pid:{}:{}", obs.pid, obs.started_at as u64)),
                        cwd: classified.cwd_override.or_else(|| obs.cwd.clone()),
                        started_at: obs.started_at,
                        open,
                    };
                    let _ =
                        link_codex(&[candidate], &home.join(".codex/sessions"), &HashSet::new());
                }
            }
        }

        if matched_agents == 0 {
            eprintln!(
                "live_smoke_process_and_open_files: skipped (no local coding agents running)"
            );
        } else {
            let env = super::super::tracker::ActivityEnv::real(&home, &probe_dir);
            let mut pipeline = super::super::tracker::ActivityPipeline::new(env, true);
            pipeline.ingest_processes(
                processes
                    .into_iter()
                    .map(super::super::process::ProcEvent::Upsert),
                inspect_open_files,
                crate::agents::model::now(),
            );
            let snap = pipeline.snapshot();
            assert!(
                snap.agents.len() >= matched_agents,
                "expected at least {matched_agents} live agents in pipeline snapshot, got {}",
                snap.agents.len()
            );
        }
    }
}
