//! Pure domain types for live local agent activity tracking.
//! Times are seconds since the Unix epoch, as `f64`.

use std::collections::HashMap;
use std::fmt;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// Stable identifier for an observed agent process or subagent task.
#[derive(Clone, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct AgentId(pub String);

impl AgentId {
    pub fn new(id: impl Into<String>) -> Self {
        Self(id.into())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for AgentId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Supported local coding agent CLI families.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum AgentKind {
    Codex,
    Agy,
    Claude,
}

impl AgentKind {
    pub const fn provider(self) -> crate::agents::Provider {
        match self {
            AgentKind::Codex => crate::agents::Provider::Codex,
            AgentKind::Agy => crate::agents::Provider::Gemini,
            AgentKind::Claude => crate::agents::Provider::Claude,
        }
    }

    pub const fn name(self) -> &'static str {
        match self {
            AgentKind::Codex => "Codex",
            AgentKind::Agy => "Gemini",
            AgentKind::Claude => "Claude",
        }
    }

    pub const fn cli_name(self) -> &'static str {
        match self {
            AgentKind::Codex => "codex",
            AgentKind::Agy => "agy",
            AgentKind::Claude => "claude",
        }
    }
}

/// Lifecycle state of an observed agent run.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum AgentRunState {
    Running,
    Finished,
    Died,
}

impl AgentRunState {
    pub const fn label(self) -> &'static str {
        match self {
            AgentRunState::Running => "Running",
            AgentRunState::Finished => "Finished",
            AgentRunState::Died => "Died",
        }
    }
}

/// Transcript linking state for an observed agent process or subagent.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum LinkState {
    #[default]
    Unlinked,
    Linked {
        path: PathBuf,
        session_id: Option<String>,
    },
}

impl LinkState {
    pub fn is_linked(&self) -> bool {
        matches!(self, LinkState::Linked { .. })
    }

    pub fn path(&self) -> Option<&Path> {
        match self {
            LinkState::Unlinked => None,
            LinkState::Linked { path, .. } => Some(path.as_path()),
        }
    }

    pub fn session_id(&self) -> Option<&str> {
        match self {
            LinkState::Unlinked => None,
            LinkState::Linked { session_id, .. } => session_id.as_deref(),
        }
    }
}

/// Cumulative token counts reported by an agent transcript.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TokenUsage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub total_tokens: u64,
}

/// Category of an entry in an agent's chronological activity feed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum FeedKind {
    Prompt,
    ToolCall,
    ToolResult,
    Reply,
}

impl FeedKind {
    pub const fn label(self) -> &'static str {
        match self {
            FeedKind::Prompt => "Prompt",
            FeedKind::ToolCall => "Tool Call",
            FeedKind::ToolResult => "Result",
            FeedKind::Reply => "Reply",
        }
    }
}

/// A single chronological event extracted from an agent's transcript.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct FeedItem {
    pub at: f64,
    pub kind: FeedKind,
    pub tool: Option<String>,
    pub is_error: bool,
    pub text: String,
}

/// Observed local agent process or subagent node in the spawn tree.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AgentNode {
    pub id: AgentId,
    pub pid: Option<u32>,
    pub parent_id: Option<AgentId>,
    pub kind: AgentKind,
    pub label: String,
    pub model: Option<String>,
    pub state: AgentRunState,
    pub started_at: f64,
    pub ended_at: Option<f64>,
    pub cwd: Option<PathBuf>,
    pub link: LinkState,
    pub tokens: Option<TokenUsage>,
    pub feed: Vec<FeedItem>,
}

impl AgentNode {
    /// Elapsed runtime in seconds at `now`, clamped to non-negative values.
    pub fn age_secs(&self, now: f64) -> f64 {
        (self.ended_at.unwrap_or(now) - self.started_at).max(0.0)
    }
}

/// Source category for a directed inter-agent message.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum MessageKind {
    SpawnPrompt,
    CoordinationFile { path: PathBuf },
}

impl MessageKind {
    pub fn label(&self) -> &'static str {
        match self {
            MessageKind::SpawnPrompt => "Spawn",
            MessageKind::CoordinationFile { .. } => "Watched File",
        }
    }
}

/// A directed message observed between two agents.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AgentMessage {
    pub id: u64,
    pub from: AgentId,
    pub to: AgentId,
    pub kind: MessageKind,
    pub text: String,
    pub at: f64,
}

/// Immutable snapshot of all observed agent processes, feeds, and messages.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ActivitySnapshot {
    pub agents: Vec<AgentNode>,
    pub messages: Vec<AgentMessage>,
    pub watched_files: Vec<PathBuf>,
}

impl ActivitySnapshot {
    pub fn agent(&self, id: &AgentId) -> Option<&AgentNode> {
        self.agents.iter().find(|a| &a.id == id)
    }

    pub fn running_count(&self) -> usize {
        self.agents
            .iter()
            .filter(|a| a.state == AgentRunState::Running)
            .count()
    }

    /// Return `(agent_index, depth)` pairs in deterministic pre-order traversal.
    ///
    /// Roots are nodes whose `parent_id` is `None` or absent from `self.agents`,
    /// with cycle guarding so every agent appears exactly once. Siblings at each
    /// level are ordered by `(started_at.total_cmp(...), id)`.
    pub fn tree_rows(&self) -> Vec<(usize, usize)> {
        let n = self.agents.len();
        if n == 0 {
            return Vec::new();
        }

        let mut id_to_idx: HashMap<&AgentId, usize> = HashMap::with_capacity(n);
        for (i, agent) in self.agents.iter().enumerate() {
            id_to_idx.entry(&agent.id).or_insert(i);
        }

        let mut children: Vec<Vec<usize>> = vec![Vec::new(); n];
        let mut roots: Vec<usize> = Vec::new();

        for (i, agent) in self.agents.iter().enumerate() {
            match agent
                .parent_id
                .as_ref()
                .and_then(|pid| id_to_idx.get(pid).copied())
            {
                Some(parent_idx) if parent_idx != i => children[parent_idx].push(i),
                _ => roots.push(i),
            }
        }

        let cmp_agents = |&a: &usize, &b: &usize| {
            let lhs = &self.agents[a];
            let rhs = &self.agents[b];
            lhs.started_at
                .total_cmp(&rhs.started_at)
                .then_with(|| lhs.id.cmp(&rhs.id))
        };

        roots.sort_by(cmp_agents);
        for list in &mut children {
            list.sort_by(cmp_agents);
        }

        let mut visited = vec![false; n];
        let mut rows = Vec::with_capacity(n);

        fn walk(
            idx: usize,
            depth: usize,
            children: &[Vec<usize>],
            visited: &mut [bool],
            rows: &mut Vec<(usize, usize)>,
        ) {
            if visited[idx] {
                return;
            }
            visited[idx] = true;
            rows.push((idx, depth));
            for &child in &children[idx] {
                walk(child, depth + 1, children, visited, rows);
            }
        }

        for root in roots {
            walk(root, 0, &children, &mut visited, &mut rows);
        }

        // Guard against disconnected parent cycles so every agent appears once.
        if rows.len() < n {
            let mut remaining: Vec<usize> = (0..n).filter(|&i| !visited[i]).collect();
            remaining.sort_by(cmp_agents);
            for idx in remaining {
                walk(idx, 0, &children, &mut visited, &mut rows);
            }
        }

        rows
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agents::Provider;

    fn node(
        id: &str,
        parent_id: Option<&str>,
        started_at: f64,
        ended_at: Option<f64>,
    ) -> AgentNode {
        AgentNode {
            id: AgentId::new(id),
            pid: None,
            parent_id: parent_id.map(AgentId::new),
            kind: AgentKind::Claude,
            label: id.to_owned(),
            model: None,
            state: if ended_at.is_some() {
                AgentRunState::Finished
            } else {
                AgentRunState::Running
            },
            started_at,
            ended_at,
            cwd: None,
            link: LinkState::Unlinked,
            tokens: None,
            feed: Vec::new(),
        }
    }

    #[test]
    fn kind_and_state_metadata_and_link_helpers() {
        assert_eq!(AgentKind::Codex.provider(), Provider::Codex);
        assert_eq!(AgentKind::Agy.provider(), Provider::Gemini);
        assert_eq!(AgentKind::Claude.provider(), Provider::Claude);
        assert_eq!(AgentKind::Codex.name(), "Codex");
        assert_eq!(AgentKind::Agy.name(), "Gemini");
        assert_eq!(AgentKind::Claude.name(), "Claude");
        assert_eq!(AgentKind::Codex.cli_name(), "codex");
        assert_eq!(AgentKind::Agy.cli_name(), "agy");
        assert_eq!(AgentKind::Claude.cli_name(), "claude");

        assert_eq!(AgentRunState::Running.label(), "Running");
        assert_eq!(AgentRunState::Finished.label(), "Finished");
        assert_eq!(AgentRunState::Died.label(), "Died");

        assert_eq!(FeedKind::Prompt.label(), "Prompt");
        assert_eq!(FeedKind::ToolCall.label(), "Tool Call");
        assert_eq!(FeedKind::ToolResult.label(), "Result");
        assert_eq!(FeedKind::Reply.label(), "Reply");

        assert_eq!(MessageKind::SpawnPrompt.label(), "Spawn");
        assert_eq!(
            MessageKind::CoordinationFile {
                path: PathBuf::from("/tmp/coord.md")
            }
            .label(),
            "Watched File"
        );

        let unlinked = LinkState::default();
        assert!(!unlinked.is_linked());
        assert_eq!(unlinked.path(), None);
        assert_eq!(unlinked.session_id(), None);

        let linked = LinkState::Linked {
            path: PathBuf::from("/tmp/session.jsonl"),
            session_id: Some("sess-1".into()),
        };
        assert!(linked.is_linked());
        assert_eq!(linked.path(), Some(Path::new("/tmp/session.jsonl")));
        assert_eq!(linked.session_id(), Some("sess-1"));
    }

    #[test]
    fn age_secs_uses_ended_at_or_now_and_clamps_to_zero() {
        let running = node("run", None, 100.0, None);
        assert_eq!(running.age_secs(145.5), 45.5);
        assert_eq!(running.age_secs(80.0), 0.0);

        let finished = node("done", None, 100.0, Some(130.0));
        assert_eq!(finished.age_secs(500.0), 30.0);

        let inverted = node("inv", None, 100.0, Some(90.0));
        assert_eq!(inverted.age_secs(500.0), 0.0);
    }

    #[test]
    fn tree_rows_orders_siblings_and_preserves_nested_depth() {
        let snap = ActivitySnapshot {
            agents: vec![
                node("c-child-late", Some("a-root"), 30.0, None),
                node("d-grandchild", Some("b-child-early"), 25.0, None),
                node("b-child-early", Some("a-root"), 20.0, None),
                node("z-root-tie-b", None, 5.0, None),
                node("a-root", None, 10.0, Some(50.0)),
                node("z-root-tie-a", None, 5.0, None),
            ],
            messages: Vec::new(),
            watched_files: Vec::new(),
        };

        assert_eq!(snap.running_count(), 5);
        assert_eq!(
            snap.agent(&AgentId::new("d-grandchild"))
                .map(|n| n.started_at),
            Some(25.0)
        );

        let rows = snap.tree_rows();
        let ordered: Vec<(&str, usize)> = rows
            .iter()
            .map(|&(idx, depth)| (snap.agents[idx].id.as_str(), depth))
            .collect();

        assert_eq!(
            ordered,
            vec![
                ("z-root-tie-a", 0),
                ("z-root-tie-b", 0),
                ("a-root", 0),
                ("b-child-early", 1),
                ("d-grandchild", 2),
                ("c-child-late", 1),
            ]
        );
    }

    #[test]
    fn tree_rows_treats_missing_parents_as_roots_and_guards_cycles() {
        let snap = ActivitySnapshot {
            agents: vec![
                node("orphan", Some("missing-parent"), 40.0, None),
                node("self-loop", Some("self-loop"), 10.0, None),
                node("cycle-b", Some("cycle-a"), 30.0, None),
                node("cycle-a", Some("cycle-b"), 20.0, None),
                node("cycle-leaf", Some("cycle-b"), 35.0, None),
            ],
            messages: Vec::new(),
            watched_files: Vec::new(),
        };

        let rows = snap.tree_rows();
        let ordered: Vec<(&str, usize)> = rows
            .iter()
            .map(|&(idx, depth)| (snap.agents[idx].id.as_str(), depth))
            .collect();

        assert_eq!(
            ordered,
            vec![
                ("self-loop", 0),
                ("orphan", 0),
                ("cycle-a", 0),
                ("cycle-b", 1),
                ("cycle-leaf", 2),
            ]
        );
    }
}
