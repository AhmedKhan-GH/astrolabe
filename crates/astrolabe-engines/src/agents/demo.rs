//! Deterministic synthetic agent and quota fixtures for `--demo` mode.
//!
//! All paths, versions, account figures, local models, and session residency
//! metrics are completely synthetic.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use super::activity::{
    ActivitySnapshot, AgentId, AgentKind, AgentMessage, AgentNode, AgentRunState, FeedItem, FeedKind, LinkState,
    MessageKind, TokenUsage,
};
use super::engine::Shared;
use super::model::{
    Balance, Limit, Loaded, MemorySample, ModelActivity, OllamaModel, OllamaState, Provider, Status, Window,
};
use super::tools::{Agent, Kind, SignIn};

/// Fixed anchor timestamp (2026-11-18T11:06:40Z) used by [`demo_data`] so
/// repeated calls return identical snapshots.
pub const DEMO_NOW_SECS: f64 = 1_795_000_000.0;

const MIN: f64 = 60.0;
const HOUR: f64 = 3600.0;
const DAY: f64 = 86_400.0;

/// Deterministic synthetic agents engine snapshot anchored at [`DEMO_NOW_SECS`].
pub fn demo_data() -> Shared {
    demo_data_at(DEMO_NOW_SECS)
}

/// Deterministic synthetic agents engine snapshot anchored at `now`.
pub fn demo_data_at(now: f64) -> Shared {
    let mut limits = BTreeMap::new();

    let mut insert = |mut limit: Limit, checked_offset: f64| {
        limit.checked_at = now - checked_offset;
        limits.insert(limit.provider, limit);
    };

    insert(
        Limit::ok(
            Provider::Claude,
            "Claude Max",
            "From /usage in the CLI; the check used 0 tokens",
            vec![
                Window::new("5-hour", 34.0, Some(now + 2.0 * HOUR + 15.0 * MIN)),
                Window::new("Weekly", 62.0, Some(now + 3.0 * DAY + 14.0 * HOUR)),
                Window::new("Weekly · Sonnet", 18.0, Some(now + 3.0 * DAY + 14.0 * HOUR)),
            ],
        ),
        35.0,
    );

    insert(
        Limit::ok(
            Provider::Codex,
            "ChatGPT Pro",
            "As of the last Codex request, 4 min ago",
            vec![
                Window::new("5-hour", 12.0, Some(now + 4.0 * HOUR + 5.0 * MIN)),
                Window::new("Weekly", 48.0, Some(now + 5.0 * DAY + 2.0 * HOUR)),
            ],
        ),
        4.0 * MIN,
    );

    insert(
        Limit::ok(
            Provider::Kimi,
            "Allegretto",
            "From /usage in the CLI",
            vec![
                Window::new("5-hour", 74.0, Some(now + 1.0 * HOUR + 40.0 * MIN)),
                Window::new("Weekly", 29.0, Some(now + 4.0 * DAY + 8.0 * HOUR)),
            ],
        ),
        50.0,
    );

    insert(
        Limit::ok(
            Provider::Glm,
            "Coding Plan Pro",
            "From Z.ai's quota endpoint",
            vec![
                Window::new("5-hour", 41.0, Some(now + 3.0 * HOUR + 10.0 * MIN)),
                Window::new("Weekly", 19.0, Some(now + 6.0 * DAY + 1.0 * HOUR)),
                Window::new("Monthly tools (42/1000)", 4.2, Some(now + 12.0 * DAY)),
            ],
        ),
        45.0,
    );

    insert(
        Limit::ok(
            Provider::Gemini,
            "Google AI Pro",
            "From /usage in agy",
            vec![
                Window::new("5-hour · Claude/GPT", 92.0, Some(now + 45.0 * MIN)),
                Window::new("5-hour · Gemini", 15.0, Some(now + 4.0 * HOUR + 50.0 * MIN)),
                Window::new("Weekly · Claude/GPT", 54.0, Some(now + 2.0 * DAY + 6.0 * HOUR)),
                Window::new("Weekly · Gemini", 22.0, Some(now + 2.0 * DAY + 6.0 * HOUR)),
            ],
        ),
        60.0,
    );

    insert(Limit::new(Provider::Grok, Status::SignInNeeded, "Sign in needed"), 90.0);
    insert(Limit::new(Provider::Meta, Status::NotInstalled, "Install Meta Muse Code"), 90.0);
    insert(Limit::new(Provider::Qwen, Status::Unavailable, "Usage tracking not connected"), 90.0);

    insert(
        Limit::ok(
            Provider::Mistral,
            "Pro",
            "From Mistral's organization Vibe Code budget; pay-as-you-go disabled",
            vec![Window::new("Monthly · Vibe Code", 38.5, Some(now + 13.0 * DAY))],
        ),
        55.0,
    );

    insert(
        Limit::ok(
            Provider::MiniMax,
            "Token Plan",
            "From MiniMax's Token Plan endpoint",
            vec![
                Window::new("5-hour", 27.0, Some(now + 2.0 * HOUR + 55.0 * MIN)),
                Window::new("Weekly", 64.0, Some(now + 4.0 * DAY + 11.0 * HOUR)),
            ],
        ),
        50.0,
    );

    let mut deepseek = Limit::new(Provider::DeepSeek, Status::Ok, "From DeepSeek's balance endpoint");
    deepseek.balances = vec![
        Balance { currency: "USD".into(), available: 18.40 },
        Balance { currency: "CNY".into(), available: 125.00 },
    ];
    insert(deepseek, 40.0);

    insert(
        Limit::ok(
            Provider::Xiaomi,
            "Token Plan pro",
            "From MiMo Token Plan (Europe)",
            vec![Window::new("Token Plan (1850000/10000000 credits)", 18.5, Some(now + 13.0 * DAY))],
        ),
        65.0,
    );

    insert(Limit::new(Provider::Tencent, Status::NotInstalled, "Install Tencent CodeBuddy Code"), 90.0);

    let loaded = vec![
        Loaded {
            name: "atlas-coder:27b".into(),
            size: 26_300_000_000,
            size_vram: 26_300_000_000,
            weights: Some(17_700_000_000),
            context: Some(131_072),
            kv_per_token: Some(65_536),
            expires_at: Some(now + 4.0 * MIN),
        },
        Loaded {
            name: "cobalt-instruct:8b".into(),
            size: 5_400_000_000,
            size_vram: 5_400_000_000,
            weights: Some(4_900_000_000),
            context: Some(16_384),
            kv_per_token: Some(32_768),
            expires_at: Some(now + 9.0 * MIN),
        },
    ];

    let models = vec![
        OllamaModel {
            name: "atlas-coder:27b".into(),
            size: 17_700_000_000,
            family: "atlas".into(),
            parameters: "27B".into(),
            quantization: "Q4_K_M".into(),
        },
        OllamaModel {
            name: "cobalt-instruct:8b".into(),
            size: 4_900_000_000,
            family: "cobalt".into(),
            parameters: "8B".into(),
            quantization: "Q8_0".into(),
        },
        OllamaModel {
            name: "prism-embed:0.6b".into(),
            size: 720_000_000,
            family: "prism".into(),
            parameters: "0.6B".into(),
            quantization: "F16".into(),
        },
        OllamaModel {
            name: "spark-reason:32b".into(),
            size: 20_100_000_000,
            family: "spark".into(),
            parameters: "32B".into(),
            quantization: "Q4_K_M".into(),
        },
    ];

    let mut activity = BTreeMap::new();
    activity.insert(
        "atlas-coder:27b".into(),
        ModelActivity { loaded_seconds: 1_860.0, last_seen: now, peak_bytes: 26_300_000_000 },
    );
    activity.insert(
        "cobalt-instruct:8b".into(),
        ModelActivity { loaded_seconds: 740.0, last_seen: now, peak_bytes: 5_400_000_000 },
    );
    activity.insert(
        "prism-embed:0.6b".into(),
        ModelActivity { loaded_seconds: 215.0, last_seen: now - 14.0 * MIN, peak_bytes: 950_000_000 },
    );

    let pattern: [Option<u64>; 24] = [
        Some(5_400_000_000),
        Some(5_400_000_000),
        Some(5_400_000_000),
        Some(14_200_000_000),
        Some(26_300_000_000),
        Some(26_300_000_000),
        Some(26_300_000_000),
        Some(26_300_000_000),
        Some(31_700_000_000),
        Some(31_700_000_000),
        None,
        Some(31_700_000_000),
        Some(31_700_000_000),
        Some(31_700_000_000),
        Some(31_700_000_000),
        Some(26_300_000_000),
        Some(26_300_000_000),
        Some(31_700_000_000),
        Some(31_700_000_000),
        Some(31_700_000_000),
        Some(31_700_000_000),
        Some(31_700_000_000),
        Some(31_700_000_000),
        Some(31_700_000_000),
    ];
    let memory_history: Vec<MemorySample> = pattern
        .into_iter()
        .enumerate()
        .map(|(i, bytes)| MemorySample { at: now - ((23 - i) as f64) * 25.0, bytes })
        .collect();

    let ollama = OllamaState {
        status: Status::Ok,
        detail: "2 loaded".into(),
        checked_at: now - 3.0,
        loaded,
        installed: models.len(),
        models,
        activity,
        memory_history,
        peak_bytes: 31_700_000_000,
        free_pct: Some(58),
        total_memory: Some(68_719_476_736),
    };

    let agents = vec![
        cli_agent("claude", "Claude Code", Some(Provider::Claude), "/demo/bin/claude", "2.1.325", SignIn::SignedIn("Max".into())),
        cli_agent("codex", "Codex", Some(Provider::Codex), "/demo/bin/codex", "0.168.0", SignIn::SignedIn("ChatGPT".into())),
        cli_agent("kimi", "Kimi Code CLI", Some(Provider::Kimi), "/demo/bin/kimi", "2.6.2", SignIn::SignedIn(String::new())),
        app_agent("ZCode", "Z.ai's desktop app for GLM", Some(Provider::Glm), "/demo/Applications/ZCode.app", "3.18.2", SignIn::SignedIn(String::new())),
        cli_agent("zcode", "ZCode CLI", Some(Provider::Glm), "/demo/bin/zcode", "3.18.2", SignIn::SignedIn(String::new())),
        app_agent("Antigravity", "Google's agent IDE", Some(Provider::Gemini), "/demo/Applications/Antigravity.app", "1.5.9", SignIn::SignedIn("Google".into())),
        cli_agent("agy", "Antigravity CLI", Some(Provider::Gemini), "/demo/bin/agy", "1.5.9", SignIn::SignedIn("Google".into())),
        cli_agent("gemini", "Gemini CLI", Some(Provider::Gemini), "/demo/bin/gemini", "0.7.2", SignIn::SignedIn("Google".into())),
        cli_agent("grok", "Grok Build", Some(Provider::Grok), "/demo/bin/grok", "1.1.0", SignIn::SignedOut),
        missing_agent("muse", "Meta Muse Code", Kind::Cli, Some(Provider::Meta)),
        cli_agent(
            "qwen",
            "Qwen Code",
            Some(Provider::Qwen),
            "/demo/bin/qwen",
            "0.27.3",
            SignIn::Unknown("No saved Qwen OAuth login; a local model or API provider may be configured".into()),
        ),
        cli_agent("vibe", "Mistral Vibe", Some(Provider::Mistral), "/demo/bin/vibe", "1.4.0", SignIn::SignedIn("API key configured".into())),
        cli_agent("mcode", "MiniMax Code CLI", Some(Provider::MiniMax), "/demo/bin/mcode", "0.8.1", SignIn::Unknown("Check your account with /status in MiniMax Code".into())),
        missing_agent("MiniMax Code", "MiniMax Code", Kind::App, Some(Provider::MiniMax)),
        cli_agent("mimo", "Xiaomi MiMo Code", Some(Provider::Xiaomi), "/demo/bin/mimo", "0.7.4", SignIn::SignedIn("Saved login".into())),
        missing_agent("codebuddy", "Tencent CodeBuddy Code", Kind::Cli, Some(Provider::Tencent)),
        missing_agent("CodeBuddy", "Tencent CodeBuddy IDE", Kind::App, Some(Provider::Tencent)),
        cli_agent("opencode", "OpenCode", None, "/demo/bin/opencode", "1.14.2", SignIn::SignedIn(String::new())),
        cli_agent("ollama", "Ollama", Some(Provider::Ollama), "/demo/bin/ollama", "0.40.16", SignIn::NotNeeded),
    ];

    let stored_keys = BTreeSet::from([Provider::Glm, Provider::Mistral, Provider::DeepSeek]);

    Shared {
        limits,
        ollama,
        agents,
        agents_at: Some(now - 90.0),
        probe_left: Vec::new(),
        stored_keys,
        settings_error: None,
        activity: demo_activity_at(now),
    }
}

/// Deterministic synthetic local agent activity snapshot anchored at `now`.
pub fn demo_activity_at(now: f64) -> ActivitySnapshot {
    let root1_id = AgentId::new("pid:4100:1763140200");
    let child1a_id = AgentId::new("sub:ses-4100:a7f2");
    let child1b_id = AgentId::new("pid:4188:1763140410");
    let child1c_id = AgentId::new("pid:4215:1763140500");
    let root2_id = AgentId::new("pid:4302:1763140575");

    let status_file = PathBuf::from("/demo/workspaces/sextant-core/scratch/STATUS.md");

    let agents = vec![
        AgentNode {
            id: root1_id.clone(),
            pid: Some(4100),
            parent_id: None,
            kind: AgentKind::Claude,
            label: "Claude".into(),
            model: Some("claude-opus-4-6".into()),
            state: AgentRunState::Running,
            started_at: now - 420.0,
            ended_at: None,
            cwd: Some(PathBuf::from("/demo/workspaces/sextant-core")),
            link: LinkState::Linked {
                path: PathBuf::from("/demo/sessions/claude/sextant-lead.jsonl"),
                session_id: Some("ses-4100".into()),
            },
            tokens: Some(TokenUsage { input_tokens: 48_200, output_tokens: 6_410, total_tokens: 54_610 }),
            feed: vec![
                FeedItem {
                    at: now - 418.0,
                    kind: FeedKind::Prompt,
                    tool: None,
                    is_error: false,
                    text: "Coordinate the sextant-core parser audit, incremental reader update, and verification suite."
                        .into(),
                },
                FeedItem {
                    at: now - 310.0,
                    kind: FeedKind::ToolCall,
                    tool: Some("Agent".into()),
                    is_error: false,
                    text: "Audit parser invariants across crates".into(),
                },
                FeedItem {
                    at: now - 245.0,
                    kind: FeedKind::ToolCall,
                    tool: Some("Read".into()),
                    is_error: false,
                    text: "/demo/workspaces/sextant-core/scratch/STATUS.md".into(),
                },
                FeedItem {
                    at: now - 244.0,
                    kind: FeedKind::ToolResult,
                    tool: Some("Read".into()),
                    is_error: false,
                    text: "audit: complete · reader: in progress · verify: queued".into(),
                },
                FeedItem {
                    at: now - 12.0,
                    kind: FeedKind::Reply,
                    tool: None,
                    is_error: false,
                    text: "Parser audit completed cleanly. Gemini is updating the incremental byte-offset reader while Codex investigates a fixture checksum failure."
                        .into(),
                },
            ],
        },
        AgentNode {
            id: child1a_id.clone(),
            pid: None,
            parent_id: Some(root1_id.clone()),
            kind: AgentKind::Claude,
            label: "Claude Subagent".into(),
            model: Some("claude-sonnet-4-6".into()),
            state: AgentRunState::Finished,
            started_at: now - 310.0,
            ended_at: Some(now - 140.0),
            cwd: Some(PathBuf::from("/demo/workspaces/sextant-core")),
            link: LinkState::Linked {
                path: PathBuf::from("/demo/tmp/claude-501/sextant-core/tasks/a7f2.output"),
                session_id: Some("a7f2".into()),
            },
            tokens: Some(TokenUsage { input_tokens: 19_400, output_tokens: 2_180, total_tokens: 21_580 }),
            feed: vec![
                FeedItem {
                    at: now - 310.0,
                    kind: FeedKind::Prompt,
                    tool: None,
                    is_error: false,
                    text: "Audit parser invariants across crates".into(),
                },
                FeedItem {
                    at: now - 280.0,
                    kind: FeedKind::ToolCall,
                    tool: Some("Grep".into()),
                    is_error: false,
                    text: "pattern: unwrap\\( path: crates/sextant-parser/src".into(),
                },
                FeedItem {
                    at: now - 279.0,
                    kind: FeedKind::ToolResult,
                    tool: Some("Grep".into()),
                    is_error: false,
                    text: "0 production matches; 4 matches in unit tests".into(),
                },
                FeedItem {
                    at: now - 142.0,
                    kind: FeedKind::Reply,
                    tool: None,
                    is_error: false,
                    text: "All 6 decoder modules maintain bounded line buffers and preserve partial lines until newline flush."
                        .into(),
                },
            ],
        },
        AgentNode {
            id: child1b_id.clone(),
            pid: Some(4188),
            parent_id: Some(root1_id.clone()),
            kind: AgentKind::Agy,
            label: "Gemini".into(),
            model: Some("gemini-4-neon-xhigh".into()),
            state: AgentRunState::Running,
            started_at: now - 210.0,
            ended_at: None,
            cwd: Some(PathBuf::from("/demo/workspaces/sextant-core")),
            link: LinkState::Linked {
                path: PathBuf::from("/demo/workspaces/sextant-core/scratch/workers/w1.log"),
                session_id: Some("conv-4188".into()),
            },
            tokens: Some(TokenUsage { input_tokens: 31_050, output_tokens: 4_890, total_tokens: 35_940 }),
            feed: vec![
                FeedItem {
                    at: now - 210.0,
                    kind: FeedKind::Prompt,
                    tool: None,
                    is_error: false,
                    text: "Implement incremental byte-offset reader".into(),
                },
                FeedItem {
                    at: now - 155.0,
                    kind: FeedKind::ToolCall,
                    tool: Some("edit_file".into()),
                    is_error: false,
                    text: "crates/sextant-core/src/reader.rs (+84 -12)".into(),
                },
                FeedItem {
                    at: now - 154.0,
                    kind: FeedKind::ToolResult,
                    tool: Some("edit_file".into()),
                    is_error: false,
                    text: "Applied truncation reset and newline boundary cursor".into(),
                },
                FeedItem {
                    at: now - 1.0,
                    kind: FeedKind::ToolCall,
                    tool: Some("write_file".into()),
                    is_error: false,
                    text: "/demo/workspaces/sextant-core/scratch/STATUS.md".into(),
                },
                FeedItem {
                    at: now - 0.15,
                    kind: FeedKind::ToolResult,
                    tool: Some("write_file".into()),
                    is_error: false,
                    text: "Appended status line: Reader module verified: 14 unit tests green".into(),
                },
            ],
        },
        AgentNode {
            id: child1c_id.clone(),
            pid: Some(4215),
            parent_id: Some(root1_id.clone()),
            kind: AgentKind::Codex,
            label: "Codex".into(),
            model: Some("gpt-5.4".into()),
            state: AgentRunState::Died,
            started_at: now - 120.0,
            ended_at: Some(now - 35.0),
            cwd: Some(PathBuf::from("/demo/workspaces/sextant-core")),
            link: LinkState::Linked {
                path: PathBuf::from("/demo/sessions/codex/2026/11/14/rollout-4215.jsonl"),
                session_id: Some("thr-4215".into()),
            },
            tokens: Some(TokenUsage { input_tokens: 12_800, output_tokens: 940, total_tokens: 13_740 }),
            feed: vec![
                FeedItem {
                    at: now - 120.0,
                    kind: FeedKind::Prompt,
                    tool: None,
                    is_error: false,
                    text: "Run verification suite on sextant-core".into(),
                },
                FeedItem {
                    at: now - 95.0,
                    kind: FeedKind::ToolCall,
                    tool: Some("exec".into()),
                    is_error: false,
                    text: "cargo test -p sextant-core -- --nocapture".into(),
                },
                FeedItem {
                    at: now - 36.0,
                    kind: FeedKind::ToolResult,
                    tool: Some("exec".into()),
                    is_error: true,
                    text: "exit code 101: fixture checksum mismatch in reader_truncation_test".into(),
                },
            ],
        },
        AgentNode {
            id: root2_id,
            pid: Some(4302),
            parent_id: None,
            kind: AgentKind::Claude,
            label: "Claude".into(),
            model: None,
            state: AgentRunState::Running,
            started_at: now - 45.0,
            ended_at: None,
            cwd: Some(PathBuf::from("/demo/workspaces/compass-ui")),
            link: LinkState::Unlinked,
            tokens: None,
            feed: Vec::new(),
        },
    ];

    let messages = vec![
        AgentMessage {
            id: 1,
            from: root1_id.clone(),
            to: child1a_id,
            kind: MessageKind::SpawnPrompt,
            text: "Audit parser invariants across crates".into(),
            at: now - 310.0,
        },
        AgentMessage {
            id: 2,
            from: root1_id.clone(),
            to: child1b_id.clone(),
            kind: MessageKind::SpawnPrompt,
            text: "Implement incremental byte-offset reader".into(),
            at: now - 210.0,
        },
        AgentMessage {
            id: 3,
            from: root1_id.clone(),
            to: child1c_id,
            kind: MessageKind::SpawnPrompt,
            text: "Run verification suite on sextant-core".into(),
            at: now - 120.0,
        },
        AgentMessage {
            id: 4,
            from: child1b_id,
            to: root1_id,
            kind: MessageKind::CoordinationFile { path: status_file.clone() },
            text: "Reader module verified: 14 unit tests green".into(),
            at: now - 0.15,
        },
    ];

    ActivitySnapshot { agents, messages, watched_files: vec![status_file] }
}

fn cli_agent(
    id: &'static str,
    name: &'static str,
    provider: Option<Provider>,
    path: &str,
    version: &str,
    sign_in: SignIn,
) -> Agent {
    Agent {
        id,
        name,
        kind: Kind::Cli,
        provider,
        path: Some(PathBuf::from(path)),
        target: None,
        version: Some(version.to_owned()),
        app: None,
        sign_in,
    }
}

fn app_agent(
    id: &'static str,
    name: &'static str,
    provider: Option<Provider>,
    path: &str,
    version: &str,
    sign_in: SignIn,
) -> Agent {
    let p = PathBuf::from(path);
    Agent {
        id,
        name,
        kind: Kind::App,
        provider,
        path: Some(p.clone()),
        target: None,
        version: Some(version.to_owned()),
        app: Some(p),
        sign_in,
    }
}

fn missing_agent(id: &'static str, name: &'static str, kind: Kind, provider: Option<Provider>) -> Agent {
    Agent {
        id,
        name,
        kind,
        provider,
        path: None,
        target: None,
        version: None,
        app: None,
        sign_in: SignIn::Unknown("not installed".to_owned()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agents::limits::ollama;
    use crate::agents::model::{UsageLevel, loaded_memory_bytes, sorted_ollama_models, summarize_limits, usage_level};

    #[test]
    fn demo_data_is_deterministic_and_covers_all_providers() {
        let a = demo_data();
        let b = demo_data();
        assert_eq!(a, b);
        assert_eq!(a.limits.len(), Provider::ALL.len() - 1);
        for provider in Provider::ALL.into_iter().filter(|p| *p != Provider::Ollama) {
            assert!(a.limits.contains_key(&provider), "missing {provider:?}");
        }
        assert_eq!(a.agents.len(), 19);
        assert_eq!(a.ollama.status, Status::Ok);
        assert_eq!(a.ollama.loaded.len(), 2);
        assert_eq!(a.ollama.installed, 4);
        assert_eq!(loaded_memory_bytes(&a.ollama), 31_700_000_000);
        assert_eq!(ollama::warning(&a.ollama.loaded[0]), Some(ollama::Warning::VeryLarge));
        assert_eq!(ollama::warning(&a.ollama.loaded[1]), None);
        let ordered = sorted_ollama_models(&a.ollama);
        assert_eq!(ordered[0].name, "atlas-coder:27b");
        assert_eq!(ordered[1].name, "cobalt-instruct:8b");

        let summary = summarize_limits(&a.limits, DEMO_NOW_SECS);
        assert_eq!(summary.total, 13);
        assert_eq!(summary.ok, 9);
        assert_eq!(summary.sign_in_needed, 1);
        assert_eq!(summary.setup, 0);
        assert_eq!(summary.not_installed, 2);
        assert_eq!(summary.unavailable, 1);
        assert_eq!(summary.highest_used_pct, Some(92.0));
        assert_eq!(usage_level(summary.highest_used_pct.unwrap()), UsageLevel::Critical);

        let rows = a.account_rows();
        assert_eq!(rows.len(), 13);
        for state in [
            crate::agents::AccountState::SignedIn,
            crate::agents::AccountState::SignInNeeded,
            crate::agents::AccountState::NotInstalled,
            crate::agents::AccountState::Unknown,
        ] {
            assert!(rows.iter().any(|r| r.state == state), "demo account_rows missing {state:?}");
        }
    }

    #[test]
    fn demo_activity_covers_spawn_tree_states_links_and_in_flight_packet() {
        let a = demo_activity_at(DEMO_NOW_SECS);
        let b = demo_data().activity;
        assert_eq!(a, b);
        assert_eq!(a.agents.len(), 5);
        assert_eq!(a.running_count(), 3);
        assert_eq!(a.messages.len(), 4);
        assert_eq!(a.watched_files, vec![PathBuf::from("/demo/workspaces/sextant-core/scratch/STATUS.md")]);

        let tree: Vec<(&str, usize)> =
            a.tree_rows().iter().map(|&(idx, depth)| (a.agents[idx].id.as_str(), depth)).collect();
        assert_eq!(
            tree,
            vec![
                ("pid:4100:1763140200", 0),
                ("sub:ses-4100:a7f2", 1),
                ("pid:4188:1763140410", 1),
                ("pid:4215:1763140500", 1),
                ("pid:4302:1763140575", 0),
            ]
        );

        assert!(a.agents.iter().any(|n| n.state == AgentRunState::Running));
        assert!(a.agents.iter().any(|n| n.state == AgentRunState::Finished));
        assert!(a.agents.iter().any(|n| n.state == AgentRunState::Died));
        assert!(a.agents.iter().any(|n| n.link.is_linked()));
        assert!(a.agents.iter().any(|n| !n.link.is_linked()));
        assert!(a.agents.iter().flat_map(|n| &n.feed).any(|item| item.is_error));

        let coord = &a.messages[3];
        assert!(matches!(coord.kind, MessageKind::CoordinationFile { .. }));
        assert!((DEMO_NOW_SECS - coord.at - 0.15).abs() < 1e-6);
    }
}
