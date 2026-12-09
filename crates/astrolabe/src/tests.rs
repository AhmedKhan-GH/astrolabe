//! Headless `egui_kittest` interaction tests and strictly offscreen `wgpu` PNG
//! captures for the Astrolabe shell, Repos panel, and Agents panel.

use std::path::{Path, PathBuf};
use std::sync::mpsc::channel;
use std::time::{Duration, SystemTime};

use astrolabe_engines::agents::{Provider, limits::xiaomi::Region};
use astrolabe_engines::repos::{
    self, Changes, Cmd, Config, Density, Discovery, Engine as ReposEngine, Folder, Found, GhListedRepo, GhRepo,
    Grouping, Head, Ide, IdeSource, Msg, Nav, Organize, Relation, Remote, Root, Sort, Stats, organize, paths, view,
};
use astrolabe_kit::capture::{CaptureConfig, render_eframe_png};
use egui::accesskit::Role;
use egui::{Key as K, vec2};
use egui_kittest::Harness;
use egui_kittest::kittest::{NodeT, Queryable};

use crate::agents_panel::{AgentsPane, AgentsPanel};
use crate::app::{AstrolabeApp, LaunchOptions, Panel, write_bundle_icon};
use crate::repos_panel::{self, Files, ReposPanel};

fn demo_harness(panel: Panel) -> Harness<'static, AstrolabeApp> {
    Harness::builder()
        .with_size(vec2(1440.0, 900.0))
        .with_pixels_per_point(2.0)
        .build_eframe(move |cc| AstrolabeApp::new(cc, LaunchOptions::demo(panel)))
}

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .expect("workspace root")
        .to_path_buf()
}

fn scratch_dir() -> Option<PathBuf> {
    let dir = std::env::var_os("HOME")
        .map(PathBuf::from)?
        .join(".worktrees")
        .join("astrolabe")
        .join("scratch");
    dir.is_dir().then_some(dir)
}

#[test]
fn cli_launch_options_parse_demo_and_panel() {
    let default = LaunchOptions::from_args(Vec::<String>::new());
    assert_eq!(default, LaunchOptions { demo: false, initial_panel: Panel::Repos, write_bundle_icon: None });

    let demo_agents = LaunchOptions::from_args(["--demo".into(), "--panel".into(), "agents".into()]);
    assert_eq!(demo_agents, LaunchOptions { demo: true, initial_panel: Panel::Agents, write_bundle_icon: None });

    let eq_syntax = LaunchOptions::from_args(["--panel=agents".into(), "--demo".into()]);
    assert_eq!(eq_syntax, LaunchOptions { demo: true, initial_panel: Panel::Agents, write_bundle_icon: None });

    let repos_flag = LaunchOptions::from_args(["--panel=repos".into()]);
    assert_eq!(repos_flag, LaunchOptions { demo: false, initial_panel: Panel::Repos, write_bundle_icon: None });

    let icon_split = LaunchOptions::from_args(["--write-bundle-icon".into(), "out/icon.png".into()]);
    assert_eq!(icon_split.write_bundle_icon, Some(PathBuf::from("out/icon.png")));

    let icon_eq = LaunchOptions::from_args(["--write-bundle-icon=out/icon-eq.png".into()]);
    assert_eq!(icon_eq.write_bundle_icon, Some(PathBuf::from("out/icon-eq.png")));
}

#[test]
fn cli_write_bundle_icon_writes_valid_1024_rgba_png() {
    let dir = tempfile::tempdir().unwrap();
    let out_path = dir.path().join("nested").join("AppIcon-1024.png");
    let opts = LaunchOptions::from_args(["--write-bundle-icon".into(), out_path.to_string_lossy().into_owned()]);
    let target = opts.write_bundle_icon.expect("parsed --write-bundle-icon path");
    write_bundle_icon(&target).expect("write bundle icon PNG");

    let raw = std::fs::read(&target).expect("read written icon PNG");
    assert_eq!(raw.as_slice(), astrolabe_kit::sternbild_tokens::icons::ASTROLABE_PNG_1024);

    let decoded = image::open(&target).expect("decode written icon PNG");
    assert_eq!(decoded.color(), image::ColorType::Rgba8);
    assert_eq!((decoded.width(), decoded.height()), (1024, 1024));
}

#[test]
fn sidebar_switches_between_repos_and_agents() {
    let mut h = demo_harness(Panel::Repos);
    h.run_steps(3);
    assert_eq!(h.state().active_panel, Panel::Repos);
    h.get_by_label("compass-ui");

    h.get_by_label("Agents").click();
    h.run_steps(3);
    assert_eq!(h.state().active_panel, Panel::Agents);
    h.get_by_label("Claude");
    h.get_by_label("atlas-coder:27b");

    h.get_by_label("Repos").click();
    h.run_steps(3);
    assert_eq!(h.state().active_panel, Panel::Repos);
    h.get_by_label("sextant-core");
}

#[test]
fn repos_demo_interactions_grouping_sorting_filtering_and_inspector() {
    let mut h = demo_harness(Panel::Repos);
    h.run_steps(3);
    assert_eq!(h.state().repos.repo_count(), 11);

    // Grouping controls.
    h.get_by_label("App").click();
    h.run_steps(2);
    assert_eq!(h.state().repos.view.grouping, Grouping::App);

    h.get_by_label("Tag").click();
    h.run_steps(2);
    assert_eq!(h.state().repos.view.grouping, Grouping::Tag);

    h.get_by_label("Folder").click();
    h.run_steps(2);
    assert_eq!(h.state().repos.view.grouping, Grouping::Folder);

    h.get_by_label("Flat").click();
    h.run_steps(2);
    assert_eq!(h.state().repos.view.grouping, Grouping::None);

    // Density & sort controls.
    h.get_by_label("Compact").click();
    h.run_steps(2);
    assert_eq!(h.state().repos.view.density, Density::Compact);

    h.get_by_label("Recent").click();
    h.run_steps(2);
    assert_eq!(h.state().repos.view.sort, Sort::Recent);
    assert!(h.state().repos.view.desc);

    h.get_by_label("Comfortable").click();
    h.run_steps(2);
    assert_eq!(h.state().repos.view.density, Density::Comfortable);

    // Clicking an attention chip in Totals view narrows the filter.
    h.get_by_label("4 UNCOMMITTED").click();
    h.run_steps(2);
    assert_eq!(h.state().repos.view.filter, "uncommitted");
    assert!(h.state().repos.shown().len() < 11);
    h.get_by_label("Save As Smart Folder");

    // Clear filter and select a repository to inspect its details.
    h.state_mut().repos.apply(vec![repos_panel::Click::Filter(String::new())]);
    h.run_steps(2);
    h.get_by_label("compass-ui").click();
    h.run_steps(2);
    assert_eq!(h.state().repos.selected().map(|r| r.name.as_str()), Some("compass-ui"));
    assert!(h.query_all_by_label("WebStorm").count() >= 2);
    h.get_by_label("Finder");
    h.get_by_label("Terminal");
    h.get_by_label("GitHub");

    // Keyboard navigation (still sorted by Recent desc: compass-ui -> sextant-core-mirror) and Escape deselect.
    h.key_press(K::ArrowDown);
    h.run_steps(2);
    assert_eq!(h.state().repos.selected().map(|r| r.name.as_str()), Some("sextant-core-mirror"));
    h.key_press(K::Escape);
    h.run_steps(2);
    assert!(h.state().repos.selected().is_none());

    // Re-select compass-ui and add/remove a manual tag in memory (no disk writes).
    h.get_by_label("compass-ui").click();
    h.run_steps(2);
    let id = h.state().repos.selected().unwrap().id().to_owned();
    h.state_mut().repos.apply(vec![repos_panel::Click::AddTag(id.clone(), "Release Prep".into())]);
    h.run_steps(2);
    assert!(h.state().repos.org.all_tags().contains("release-prep"));
    h.state_mut().repos.apply(vec![repos_panel::Click::RemoveTag(id, "release-prep".into())]);
    h.run_steps(2);
}

#[test]
fn repos_modals_and_manage_mode_work_in_memory() {
    let mut h = demo_harness(Panel::Repos);
    h.run_steps(3);
    let initial_folders = h.state().repos.org.folders.len();

    // New Folder modal via sidebar NEW menu.
    h.get_by_label("NEW").click();
    h.run_steps(2);
    h.get_by_label("New Folder").click();
    h.run_steps(2);
    assert!(h.state().repos.new_folder.is_some());
    h.event(egui::Event::Text("Research".into()));
    h.run_steps(1);
    h.get_by_label("Create").click();
    h.run_steps(3);
    assert!(h.state().repos.new_folder.is_none());
    assert_eq!(h.state().repos.org.folders.len(), initial_folders + 1);
    assert_eq!(h.state().repos.view.nav, Nav::Folder(vec!["Research".into()]));

    // Toggle Manage mode and exercise Folders & Tags tabs.
    h.get_by_label("Manage").click();
    h.run_steps(2);
    assert!(h.state().repos.manager.open);
    h.get_by_label("Tags").click();
    h.run_steps(2);
    assert_eq!(h.state().repos.manager.tab, repos_panel::Tab::Tags);
    h.get_by_label("New Tag").click();
    h.run_steps(3);
    assert!(h.state().repos.org.all_tags().contains("new-tag"));
    h.key_press(K::Escape);
    h.run_steps(2);
    assert!(h.state().repos.manager.open);
    h.get_by_label("Done").click();
    h.run_steps(2);
    assert!(!h.state().repos.manager.open);
}

#[test]
fn repos_commands_dispatch_to_engine_recording() {
    let dir = tempfile::tempdir().unwrap();
    let files = Files { organize: dir.path().join("organize.toml"), window: dir.path().join("window.toml") };
    let (engine, rx, commands) = ReposEngine::recording();
    let now = repos::demo_data().now;
    let mut h = Harness::builder().with_size(vec2(1440.0, 900.0)).build_eframe(move |cc| {
        let repos = ReposPanel::with_sources(Some(files), engine, rx, channel().1, false, Some(now));
        let agents = AgentsPanel::demo(&cc.egui_ctx);
        AstrolabeApp::with_panels(cc, Panel::Repos, repos, agents)
    });

    let broken = dir.path().join("broken-repo");
    h.state_mut().repos.state.apply(Msg::Discovered(Discovery {
        repos: vec![Found {
            path: broken.clone(),
            git_dir: broken.join(".git"),
            root: 0,
            ide: Some(Ide::RustRover),
            ide_source: IdeSource::Root,
            langs: vec!["rust".into()],
        }],
        errors: vec![],
    }));
    h.state_mut().repos.state.apply(Msg::Stats(broken.clone(), Box::new(Err("broken .git".into()))));
    h.run_steps(3);

    // Click Refresh -> sends Cmd::Refresh, flips refreshing true, and shows CHECKING on status bar.
    h.get_by_label("Refresh").click();
    h.run_steps(2);
    assert_eq!(commands.try_recv().ok(), Some(Cmd::Refresh));
    assert!(h.state().repos.state.refreshing);
    h.get_by_label("CHECKING");

    // Check finishes -> CHECKING disappears and CHECKED <clock_time> appears.
    let check_time = now - Duration::from_secs(45);
    h.state_mut().repos.state.apply(Msg::ListChecked { at: Some(check_time), rate_limited_until: None });
    h.state_mut().repos.state.apply(Msg::Refreshing(false));
    h.run_steps(2);
    assert!(!h.state().repos.state.refreshing);
    assert!(h.query_by_label("CHECKING").is_none());
    let checked_label = format!("CHECKED {}", view::clock_time(check_time, now));
    h.get_by_label(&checked_label);

    // ⌘R shortcut -> sends Cmd::Refresh and shows CHECKING again.
    h.key_press_modifiers(egui::Modifiers::COMMAND, K::R);
    h.run_steps(2);
    assert_eq!(commands.try_recv().ok(), Some(Cmd::Refresh));
    assert!(h.state().repos.state.refreshing);
    h.get_by_label("CHECKING");

    // Rate limit arrives -> shows RATE LIMITED UNTIL <clock_time> alongside CHECKED time.
    let reset_time = now + Duration::from_secs(1800);
    h.state_mut().repos.state.apply(Msg::Refreshing(false));
    h.state_mut().repos.state.apply(Msg::ListChecked { at: Some(check_time), rate_limited_until: Some(reset_time) });
    h.state_mut().repos.state.apply(Msg::Watching(Err("watcher unavailable".into())));
    h.run_steps(2);
    assert!(h.query_by_label("CHECKING").is_none());
    h.get_by_label(&checked_label);
    h.get_by_label("NOT WATCHING");
    h.get_by_label(&format!("RATE LIMITED UNTIL {}", view::clock_time(reset_time, now)));

    h.get_by_label("Remotes").click();
    h.run_steps(2);
    assert_eq!(commands.try_recv().ok(), Some(Cmd::CheckRemotes(None)));

    h.get_by_label("broken-repo").click();
    h.run_steps(2);
    h.get_by_label("Remove From Monitor").click();
    h.run_steps(2);
    assert_eq!(commands.try_recv().ok(), Some(Cmd::RemoveRepo(broken)));
}

#[test]
fn repos_command_bar_fits_without_overlap_at_supported_sizes() {
    for (w, h_px) in [(1180.0, 640.0), (1440.0, 900.0), (2560.0, 1440.0)] {
        let mut h = Harness::builder()
            .with_size(vec2(w, h_px))
            .with_pixels_per_point(1.0)
            .build_eframe(|cc| AstrolabeApp::new(cc, LaunchOptions::demo(Panel::Repos)));
        h.run_steps(3);

        let filter_rect = h.get_by_role(Role::TextInput).rect();
        let watched_rect = h.get_by_label("Watched Folders").rect();
        let manage_rect = h.get_by_label("Manage").rect();
        let refresh_rect = h.get_by_label("Refresh").rect();
        let remotes_rect = h.get_by_label("Remotes").rect();

        assert!(filter_rect.max.x <= watched_rect.min.x + 1.0, "{w}x{h_px}: filter overlaps Watched Folders");
        assert!(watched_rect.max.x <= manage_rect.min.x + 1.0, "{w}x{h_px}: Watched Folders overlaps Manage");
        assert!(manage_rect.max.x <= refresh_rect.min.x + 1.0, "{w}x{h_px}: Manage overlaps Refresh");
        assert!(refresh_rect.max.x <= remotes_rect.min.x + 1.0, "{w}x{h_px}: Refresh overlaps Remotes");
        assert!(remotes_rect.max.x <= w + 1.0, "{w}x{h_px}: Remotes clips viewport edge");

        // Demo mode Refresh updates checked_at without staying in CHECKING state.
        h.get_by_label("Refresh").click();
        h.run_steps(2);
        assert!(!h.state().repos.state.refreshing);
        assert_eq!(h.state().repos.state.checked_at, Some(h.state().repos.now()));
    }
}

fn synthetic_found(path: PathBuf) -> Found {
    Found {
        git_dir: path.join(".git"),
        path,
        root: 0,
        ide: Some(Ide::RustRover),
        ide_source: IdeSource::Root,
        langs: vec!["rust".into()],
    }
}

fn synthetic_stats(now: SystemTime, remote_url: Option<&str>, commits_total: u32) -> Stats {
    Stats {
        head: Head::Branch("main".into()),
        head_sha: None,
        upstream: None,
        upstream_remote: None,
        upstream_ref: None,
        upstream_tip: None,
        ahead: None,
        behind: None,
        unpushed: None,
        unpushed_commits: vec![],
        changes: Changes::default(),
        oldest_change: None,
        stashes: vec![],
        worktrees: vec![],
        submodules: vec![],
        commits_total,
        commits_7d: 1,
        commits_30d: 4,
        recent_commits: vec![],
        last_commit: None,
        remotes: remote_url.map(|url| vec![Remote { name: "origin".into(), url: url.into() }]).unwrap_or_default(),
        root_commits: vec![],
        read_at: now,
        read_ms: 5,
    }
}

fn synthetic_listed(owner: &str, name: &str, private: bool) -> GhListedRepo {
    let full_name = format!("{owner}/{name}");
    GhListedRepo {
        html_url: format!("https://github.com/{full_name}"),
        full_name,
        name: name.into(),
        owner: owner.into(),
        private,
        visibility: if private { "private" } else { "public" }.into(),
        default_branch: "main".into(),
        pushed_at: None,
    }
}

#[test]
fn repos_view_diff_preserves_selection_scroll_folders_and_tags() {
    let dir = tempfile::tempdir().unwrap();
    let ws = dir.path().join("workspaces");
    let files = Files { organize: dir.path().join("organize.toml"), window: dir.path().join("window.toml") };
    let now = repos::demo_data().now;

    let sextant_path = ws.join("sextant-core");
    let old_local_path = ws.join("old-local");
    let solstice_path = ws.join("solstice-docs");
    let alpha_added_path = ws.join("alpha-added");

    // Seed organize.toml on disk with tags on kept, deleted, and left-org repos, plus pinned & smart folders.
    let mut seeded_org = Organize::default();
    seeded_org
        .tags
        .insert("github.com/northstar-labs/sextant-core".into(), vec!["northstar".into(), "core".into()]);
    seeded_org.tags.insert(paths::tilde(&old_local_path), vec!["northstar".into(), "legacy".into()]);
    seeded_org.tags.insert("github.com/cobalt-systems/kestrel-proto".into(), vec!["client".into()]);
    seeded_org.folders.push(Folder {
        name: "Pinned".into(),
        repos: vec![
            "github.com/cobalt-systems/kestrel-proto".into(),
            "github.com/northstar-labs/sextant-core".into(),
        ],
        ..Folder::default()
    });
    seeded_org.folders.push(Folder {
        name: "Northstar".into(),
        query: "northstar".into(),
        ..Folder::default()
    });
    organize::save(&files.organize, &seeded_org).unwrap();
    let org_bytes_before = std::fs::read(&files.organize).unwrap();
    let org_text_before = std::fs::read_to_string(&files.organize).unwrap();
    let org_before = seeded_org.clone();

    let (engine, rx, _commands) = ReposEngine::recording();
    let org_file = files.organize.clone();
    let mut h = Harness::builder().with_size(vec2(1440.0, 640.0)).build_eframe(move |cc| {
        let repos = ReposPanel::with_sources(Some(files), engine, rx, channel().1, false, Some(now));
        let agents = AgentsPanel::demo(&cc.egui_ctx);
        AstrolabeApp::with_panels(cc, Panel::Repos, repos, agents)
    });

    // Populate initial 15-repo local fleet + GitHub metadata and remote-only list.
    let kept_filler_names = [
        "balsa-kit",
        "cedar-bench",
        "delta-parse",
        "echo-fmt",
        "fjord-http",
        "glacier-db",
        "harbor-proxy",
        "iris-net",
        "juniper-log",
        "linden-cli",
        "quartz-math",
        "zephyr-io",
    ];
    let mut initial_found: Vec<Found> = kept_filler_names.iter().map(|n| synthetic_found(ws.join(n))).collect();
    initial_found.push(synthetic_found(old_local_path.clone()));
    initial_found.push(synthetic_found(sextant_path.clone()));
    initial_found.push(synthetic_found(solstice_path.clone()));
    initial_found.sort_by(|a, b| a.path.cmp(&b.path));

    let state = &mut h.state_mut().repos.state;
    state.apply(Msg::Config(
        Box::new(Config {
            roots: vec![Root {
                path: ws.clone(),
                ide: Some(Ide::RustRover),
                category: "Products and tools".into(),
                detect_third_party: true,
            }],
            ..Config::defaults()
        }),
        None,
    ));
    state.apply(Msg::Discovered(Discovery { repos: initial_found, errors: vec![] }));
    for name in kept_filler_names {
        state.apply(Msg::Stats(ws.join(name), Box::new(Ok(synthetic_stats(now, None, 10)))));
    }
    state.apply(Msg::Stats(old_local_path.clone(), Box::new(Ok(synthetic_stats(now, None, 18)))));
    state.apply(Msg::Stats(
        sextant_path.clone(),
        Box::new(Ok(synthetic_stats(now, Some("git@github.com:northstar-labs/sextant-core.git"), 412))),
    ));
    state.apply(Msg::Stats(
        solstice_path.clone(),
        Box::new(Ok(synthetic_stats(now, Some("https://github.com/example-org/solstice-docs"), 54))),
    ));
    state.apply(Msg::GitHub(
        "northstar-labs/sextant-core".into(),
        GhRepo {
            full_name: "northstar-labs/sextant-core".into(),
            private: true,
            visibility: "private".into(),
            can_push: Some(true),
            archived: false,
            fork: false,
            html_url: "https://github.com/northstar-labs/sextant-core".into(),
            default_branch: "main".into(),
        },
    ));
    state.apply(Msg::GitHub(
        "example-org/solstice-docs".into(),
        GhRepo {
            full_name: "example-org/solstice-docs".into(),
            private: false,
            visibility: "public".into(),
            can_push: Some(true),
            archived: true,
            fork: false,
            html_url: "https://github.com/example-org/solstice-docs".into(),
            default_branch: "main".into(),
        },
    ));
    state.apply(Msg::GitHubList(vec![
        synthetic_listed("northstar-labs", "sextant-core", true),
        synthetic_listed("example-org", "solstice-docs", false),
        synthetic_listed("cobalt-systems", "kestrel-proto", true),
        synthetic_listed("northstar-labs", "orbit-scheduler", true),
    ]));
    h.run_steps(3);

    assert_eq!(h.state().repos.state.repos.len(), 15);
    assert_eq!(h.state().repos.state.remote_only.len(), 2);
    assert_eq!(h.state().repos.index.folder_count(&[0]), 1);
    assert_eq!(h.state().repos.index.folder_count(&[1]), 2);

    // Select sextant-core, let reveal settle, then scroll list via pointer wheel.
    h.state_mut().repos.apply(vec![repos_panel::Click::Select(sextant_path.clone())]);
    h.run_steps(3);
    assert_eq!(h.state().repos.selected().map(|r| r.name.as_str()), Some("sextant-core"));
    assert!(!h.state().repos.reveal);

    let list_hover = h.get_by_label("sextant-core").rect().center();
    h.hover_at(list_hover);
    h.event(egui::Event::MouseWheel {
        unit: egui::MouseWheelUnit::Point,
        delta: vec2(0.0, -40.0),
        phase: egui::TouchPhase::Move,
        source: egui::MouseWheelSource::Unknown,
        modifiers: egui::Modifiers::NONE,
    });
    h.run_steps(2);
    assert!(!h.state().repos.reveal);
    let scroll_before = h.state().repos.list_offset;
    assert!(scroll_before > 0.0, "expected scrollable list offset > 0, got {scroll_before}");

    // Apply snapshot diff: add alpha-added, remove old-local, update sextant-core commits (412 -> 415),
    // and replace GitHubList removing cobalt-systems/kestrel-proto & example-org/solstice-docs while adding nova-agent.
    let mut next_found: Vec<Found> = kept_filler_names.iter().map(|n| synthetic_found(ws.join(n))).collect();
    next_found.push(synthetic_found(alpha_added_path.clone()));
    next_found.push(synthetic_found(sextant_path.clone()));
    next_found.push(synthetic_found(solstice_path.clone()));
    next_found.sort_by(|a, b| a.path.cmp(&b.path));

    let state = &mut h.state_mut().repos.state;
    state.apply(Msg::Discovered(Discovery { repos: next_found, errors: vec![] }));
    state.apply(Msg::Stats(alpha_added_path.clone(), Box::new(Ok(synthetic_stats(now, None, 7)))));
    state.apply(Msg::Stats(
        sextant_path.clone(),
        Box::new(Ok(synthetic_stats(now, Some("git@github.com:northstar-labs/sextant-core.git"), 415))),
    ));
    state.apply(Msg::GitHubList(vec![
        synthetic_listed("northstar-labs", "sextant-core", true),
        synthetic_listed("northstar-labs", "orbit-scheduler", true),
        synthetic_listed("northstar-labs", "nova-agent", true),
    ]));
    h.run_steps(3);

    // New repos appear.
    let repos_panel = &h.state().repos;
    assert!(repos_panel.state.repos.iter().any(|r| r.name == "alpha-added"));
    assert!(repos_panel.shown().iter().any(|&i| repos_panel.state.repos[i].name == "alpha-added"));
    assert!(repos_panel.state.remote_only.iter().any(|r| r.full_name == "northstar-labs/nova-agent"));

    // Removed repos disappear from rows, folder counts, and remote_only.
    assert!(!repos_panel.state.repos.iter().any(|r| r.name == "old-local"));
    assert!(!repos_panel.shown().iter().any(|&i| repos_panel.state.repos[i].name == "old-local"));
    assert_eq!(repos_panel.index.folder_count(&[1]), 1);
    assert!(!repos_panel.state.remote_only.iter().any(|r| r.name == "kestrel-proto"));

    // Left-org local clone stays in state.repos as a local repository.
    let solstice = repos_panel.state.repo(&solstice_path).expect("local clone must remain in state.repos");
    assert_eq!(solstice.name, "solstice-docs");
    assert_eq!(solstice.gh, None);
    assert_eq!(solstice.relation, Relation::GitHub);

    // Changed repo updates in place.
    assert_eq!(repos_panel.selected().unwrap().stats().unwrap().commits_total, 415);

    // Selection stays on sextant-core.
    assert_eq!(repos_panel.selected().map(|r| r.name.as_str()), Some("sextant-core"));

    // Scroll position stays stable.
    assert!(repos_panel.list_offset > 0.0);
    assert!(
        (repos_panel.list_offset - scroll_before).abs() < 1.0,
        "scroll shifted from {scroll_before} to {}",
        repos_panel.list_offset
    );

    // Folders, tags, and on-disk organize.toml remain 100% unchanged.
    assert_eq!(repos_panel.org.folders, org_before.folders);
    assert_eq!(repos_panel.org.tags, org_before.tags);
    assert_eq!(std::fs::read(&org_file).unwrap(), org_bytes_before);
    assert_eq!(std::fs::read_to_string(&org_file).unwrap(), org_text_before);
}

fn select_key_provider(h: &mut Harness<'static, AstrolabeApp>, provider: Provider) {
    h.query_all_by_role(Role::ComboBox).next().expect("provider selector").click();
    h.run_steps(3);
    h.get_by_role(Role::ListBox).get_by_label(provider.name()).click();
    h.run_steps(3);
    assert_eq!(h.state().agents.key_provider, provider);
}

#[test]
fn agents_demo_limits_balances_ollama_and_settings_modal() {
    let mut h = demo_harness(Panel::Agents);
    h.run_steps(3);

    // Every provider has a bundled logo ready immediately.
    for provider in Provider::ALL {
        assert!(h.state().agents.provider_icon(provider).is_some(), "missing logo for {provider:?}");
    }

    // All 13 providers and all 4 Ollama models are rendered.
    for provider in Provider::ALL.into_iter().filter(|p| *p != Provider::Ollama) {
        h.get_by_label(provider.name());
    }
    for model in ["atlas-coder:27b", "cobalt-instruct:8b", "prism-embed:0.6b", "spark-reason:32b"] {
        h.get_by_label(model);
    }
    h.get_by_label("Ollama memory overview");

    // DeepSeek shows currency balances with zero ProgressIndicators.
    h.get_by_role_and_label(Role::Label, "DeepSeek balance: USD 18.40");
    h.get_by_role_and_label(Role::Label, "DeepSeek balance: CNY 125.00");
    let meters: Vec<_> = h.query_all_by_role(Role::ProgressIndicator).collect();
    assert!(meters.len() >= 16);
    assert!(meters.iter().all(|n| !n.accesskit_node().label().unwrap_or_default().contains("DeepSeek")));

    // Settings modal: provider switching clears unsaved input, Xiaomi shows Region selector, Save/Remove update in-memory state.
    h.get_by_label("Settings").click();
    h.run_steps(3);
    assert!(h.state().agents.settings_open);

    h.state_mut().agents.key_input = "unsaved-temp".into();
    select_key_provider(&mut h, Provider::Xiaomi);
    assert!(h.state().agents.key_input.is_empty());
    assert_eq!(h.state().agents.xiaomi_region, Region::China);
    assert_eq!(h.query_all_by_role(Role::ComboBox).count(), 2);

    // Pick Europe region.
    h.query_all_by_role(Role::ComboBox).nth(1).expect("region selector").click();
    h.run_steps(3);
    h.get_by_role(Role::ListBox).get_by_label("Europe").click();
    h.run_steps(3);
    assert_eq!(h.state().agents.xiaomi_region, Region::Europe);

    // Save and remove in demo mode without touching Keychain.
    h.state_mut().agents.key_input = "tp-demo-token".into();
    h.run_steps(1);
    h.get_by_label("Save").click();
    h.run_steps(2);
    assert!(h.state().agents.shared.stored_keys.contains(&Provider::Xiaomi));
    assert!(h.state().agents.key_input.is_empty());

    h.get_by_label("Remove").click();
    h.run_steps(2);
    assert!(!h.state().agents.shared.stored_keys.contains(&Provider::Xiaomi));

    // Switch back to DeepSeek -> region selector disappears.
    select_key_provider(&mut h, Provider::DeepSeek);
    assert_eq!(h.query_all_by_role(Role::ComboBox).count(), 1);

    h.get_by_label("Close").click();
    h.run_steps(2);
    assert!(!h.state().agents.settings_open);
}

#[test]
fn agents_accounts_states_sidebar_and_sign_in_button() {
    let mut h = demo_harness(Panel::Agents);
    h.run_steps(3);

    // All four account states render in demo mode.
    h.get_by_label("Claude account: Signed In");
    h.get_by_label("Grok account: Sign In Needed");
    h.get_by_label("Meta / Muse account: Not Installed");
    h.get_by_label("Qwen account: Unknown");

    // Clicking an enabled Sign In button in demo mode records Provider without opening OS windows.
    h.get_by_label("Sign In Grok").click();
    h.run_steps(2);
    assert_eq!(h.state().agents.demo_sign_ins, vec![Provider::Grok]);

    // Disabled Sign In buttons (API-key-only DeepSeek or uninstalled CLI) do not fire.
    h.get_by_label("Sign In DeepSeek").click();
    h.get_by_label("Sign In Meta / Muse").click();
    h.run_steps(2);
    assert_eq!(h.state().agents.demo_sign_ins, vec![Provider::Grok]);

    // Clicking "Accounts" in the sidebar focuses the Accounts pane.
    let accounts_sidebar = h
        .query_all_by_label("Accounts")
        .find(|n| n.rect().max.x < 300.0)
        .expect("Accounts sidebar item");
    accounts_sidebar.click();
    h.run_steps(2);
    assert_eq!(h.state().agents.focused_pane, AgentsPane::Accounts);

    // Command shortcuts ⌘1 / ⌘2 / ⌘3 focus Limits / Accounts / Ollama panes.
    h.key_press_modifiers(egui::Modifiers::COMMAND, K::Num3);
    h.run_steps(2);
    assert_eq!(h.state().agents.focused_pane, AgentsPane::Ollama);

    h.key_press_modifiers(egui::Modifiers::COMMAND, K::Num2);
    h.run_steps(2);
    assert_eq!(h.state().agents.focused_pane, AgentsPane::Accounts);

    h.key_press_modifiers(egui::Modifiers::COMMAND, K::Num1);
    h.run_steps(2);
    assert_eq!(h.state().agents.focused_pane, AgentsPane::Limits);
}

#[test]
fn agents_three_pane_layout_fits_without_overlap_at_1440_and_2560() {
    for (w, h_px) in [(1440.0, 900.0), (2560.0, 1440.0)] {
        let mut h = Harness::builder()
            .with_size(vec2(w, h_px))
            .with_pixels_per_point(1.0)
            .build_eframe(|cc| AstrolabeApp::new(cc, LaunchOptions::demo(Panel::Agents)));
        h.run_steps(3);

        let limits_header = h
            .query_all_by_label("Account Limits")
            .find(|n| n.rect().min.x > 180.0)
            .expect("Account Limits pane header")
            .rect();
        let accounts_header = h
            .query_all_by_label("Accounts")
            .find(|n| n.rect().min.x > 180.0)
            .expect("Accounts pane header")
            .rect();
        let ollama_header = h.get_by_label("Ollama").rect();

        // Limits (top-left) and Accounts (top-right) sit side-by-side above Ollama (bottom).
        assert!(limits_header.max.x <= accounts_header.min.x + 1.0, "{w}x{h_px}: limits overlaps accounts");
        assert!(limits_header.max.y < ollama_header.min.y, "{w}x{h_px}: limits overlaps ollama");
        assert!(accounts_header.max.y < ollama_header.min.y, "{w}x{h_px}: accounts overlaps ollama");

        // All 13 account rows and Sign In buttons fit cleanly inside the Accounts pane above Ollama.
        let mut prev_bottom = accounts_header.max.y;
        for row in h.state().agents.shared.account_rows() {
            let row_label = format!("{} account: {}", row.provider.name(), row.state.label());
            let row_rect = h.get_by_label(&row_label).rect();
            let btn_rect = h.get_by_label(&format!("Sign In {}", row.provider.name())).rect();
            assert!(row_rect.min.y >= prev_bottom - 1.0, "{w}x{h_px}: row overlap on {row_label}");
            assert!(row_rect.max.y <= ollama_header.min.y + 1.0, "{w}x{h_px}: {row_label} clips past Ollama");
            assert!(btn_rect.min.x >= accounts_header.min.x, "{w}x{h_px}: button clips left on {row_label}");
            assert!(btn_rect.max.x <= accounts_header.max.x + 1.0, "{w}x{h_px}: button clips right on {row_label}");
            assert!(btn_rect.min.y >= row_rect.min.y && btn_rect.max.y <= row_rect.max.y);
            prev_bottom = row_rect.max.y;
        }
    }
}

#[test]
fn offscreen_capture_repos_and_agents_demo_pngs() {
    let cfg = CaptureConfig { size: vec2(1440.0, 900.0), pixels_per_point: 2.0, steps: 5 };
    let capture_dir = std::env::var_os("ASTROLABE_CAPTURE_DIR").map(PathBuf::from);
    let out_dir = capture_dir.clone().unwrap_or_else(|| repo_root().join("docs").join("assets"));

    let repos_path = out_dir.join("repos-panel.png");
    let repos_out = render_eframe_png(&repos_path, &cfg, |cc| {
        let mut app = AstrolabeApp::new(cc, LaunchOptions::demo(Panel::Repos));
        app.repos.select_by_name("compass-ui");
        app
    })
    .expect("offscreen wgpu render for repos-panel.png");
    assert_eq!((repos_out.width, repos_out.height), (2880, 1800));

    let agents_path = out_dir.join("agents-panel.png");
    let agents_out = render_eframe_png(&agents_path, &cfg, |cc| AstrolabeApp::new(cc, LaunchOptions::demo(Panel::Agents)))
        .expect("offscreen wgpu render for agents-panel.png");
    assert_eq!((agents_out.width, agents_out.height), (2880, 1800));

    if capture_dir.is_none()
        && let Some(scratch) = scratch_dir()
    {
        std::fs::copy(&repos_path, scratch.join("repos-panel.png")).expect("copy repos-panel.png to scratch");
        std::fs::copy(&agents_path, scratch.join("agents-panel.png")).expect("copy agents-panel.png to scratch");
    }
}

#[test]
fn activity_snapshot_driven_by_synthetic_codex_agy_claude_and_coordination_logs() {
    use std::fs::OpenOptions;
    use std::io::Write;

    use astrolabe_engines::agents::activity::{
        ActivityEnv, ActivityPipeline, AgentKind, AgentRunState, FeedKind, LinkState, MessageKind,
        link::{ProcOpenFile, ProcOpenFiles, encode_claude_project_dir},
        process::{ObservedProcess, ProcEvent, ProcExit},
    };
    use astrolabe_engines::agents::{Engine, demo_data_at, limits::codex, paths as agent_paths};
    use serde_json::json;

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let home = root.join("home");
    let tmp = root.join("tmp");
    let workspace = root.join("workspace/sextant-parser");
    let workspace_b = root.join("workspace/compass-ui");

    let encoded_ws = encode_claude_project_dir(workspace.to_str().unwrap());
    let claude_session = home.join(".claude/projects").join(&encoded_ws).join("ses-lead.jsonl");
    let claude_pid_meta = home.join(".claude/sessions/5100.json");
    let subagent_output = tmp
        .join("claude-501")
        .join(&encoded_ws)
        .join("tasks/sub42.output");
    let agy_log = workspace.join("scratch/workers/neon-1.log");
    let agy_presence = home.join(".gemini/antigravity-cli/presence/conv-neon-1.lock");
    let codex_rollout = home.join(".codex/sessions/2026/12/08/rollout-2026-12-08T16-00-02-codex1.jsonl");
    let board_path = workspace.join("scratch/BOARD.md");

    for parent in [
        &workspace,
        &workspace_b,
        claude_session.parent().unwrap(),
        claude_pid_meta.parent().unwrap(),
        subagent_output.parent().unwrap(),
        agy_log.parent().unwrap(),
        agy_presence.parent().unwrap(),
        codex_rollout.parent().unwrap(),
        board_path.parent().unwrap(),
    ] {
        std::fs::create_dir_all(parent).unwrap();
    }

    let fixed_now = codex::epoch("2026-12-08T16:05:00Z").unwrap();
    let lead_start = codex::epoch("2026-12-08T15:58:00Z").unwrap();
    let agy_start = codex::epoch("2026-12-08T15:59:30Z").unwrap();
    let codex_start = codex::epoch("2026-12-08T16:00:00Z").unwrap();
    let codex_end = codex::epoch("2026-12-08T16:03:00Z").unwrap();
    let unlinked_start = codex::epoch("2026-12-08T16:04:00Z").unwrap();

    // 1. Hand-written synthetic Claude parent metadata + initial session lines (spawns async subagent + reads BOARD.md).
    std::fs::write(
        &claude_pid_meta,
        json!({
            "pid": 5100,
            "sessionId": "ses-lead",
            "cwd": workspace.to_string_lossy(),
            "startedAt": "2026-12-08T15:58:01Z",
        })
        .to_string(),
    )
    .unwrap();

    let claude_initial_lines = [
        json!({
            "type": "user",
            "timestamp": "2026-12-08T15:58:05Z",
            "sessionId": "ses-lead",
            "cwd": workspace.to_string_lossy(),
            "message": {
                "role": "user",
                "content": "Coordinate parser bounds audit, board update, and test verification."
            }
        }),
        json!({
            "type": "assistant",
            "timestamp": "2026-12-08T15:59:00Z",
            "sessionId": "ses-lead",
            "cwd": workspace.to_string_lossy(),
            "message": {
                "id": "msg-lead-1",
                "model": "claude-opus-4-6",
                "usage": { "input_tokens": 14200, "output_tokens": 920 },
                "content": [{
                    "type": "tool_use",
                    "id": "toolu-agent-1",
                    "name": "Agent",
                    "input": {
                        "description": "Claude Subagent",
                        "model": "claude-sonnet-4-6",
                        "prompt": "Verify parser bounds"
                    }
                }]
            }
        }),
        json!({
            "type": "user",
            "timestamp": "2026-12-08T15:59:02Z",
            "sessionId": "ses-lead",
            "cwd": workspace.to_string_lossy(),
            "toolUseResult": {
                "status": "async_launched",
                "agentId": "sub42",
                "description": "Claude Subagent",
                "prompt": "Verify parser bounds",
                "outputFile": subagent_output.to_string_lossy()
            },
            "message": {
                "role": "user",
                "content": [{
                    "type": "tool_result",
                    "tool_use_id": "toolu-agent-1",
                    "content": "Subagent sub42 launched"
                }]
            }
        }),
        json!({
            "type": "assistant",
            "timestamp": "2026-12-08T16:00:30Z",
            "sessionId": "ses-lead",
            "cwd": workspace.to_string_lossy(),
            "message": {
                "id": "msg-lead-2",
                "model": "claude-opus-4-6",
                "usage": { "input_tokens": 18400, "output_tokens": 1180 },
                "content": [{
                    "type": "tool_use",
                    "id": "toolu-read-1",
                    "name": "Read",
                    "input": {
                        "file_path": "scratch/BOARD.md"
                    }
                }]
            }
        }),
        json!({
            "type": "user",
            "timestamp": "2026-12-08T16:00:31Z",
            "sessionId": "ses-lead",
            "cwd": workspace.to_string_lossy(),
            "message": {
                "role": "user",
                "content": [{
                    "type": "tool_result",
                    "tool_use_id": "toolu-read-1",
                    "content": "board ready"
                }]
            }
        }),
    ];
    std::fs::write(
        &claude_session,
        claude_initial_lines
            .iter()
            .map(serde_json::Value::to_string)
            .collect::<Vec<_>>()
            .join("\n")
            + "\n",
    )
    .unwrap();

    // 2. Hand-written synthetic Claude subagent task transcript.
    let subagent_lines = [
        json!({
            "type": "user",
            "timestamp": "2026-12-08T15:59:03Z",
            "cwd": workspace.to_string_lossy(),
            "message": {
                "role": "user",
                "content": "Verify parser bounds"
            }
        }),
        json!({
            "type": "assistant",
            "timestamp": "2026-12-08T16:00:10Z",
            "cwd": workspace.to_string_lossy(),
            "message": {
                "id": "msg-sub-1",
                "model": "claude-sonnet-4-6",
                "usage": { "input_tokens": 9600, "output_tokens": 610 },
                "content": [{
                    "type": "tool_use",
                    "id": "toolu-grep-1",
                    "name": "Grep",
                    "input": {
                        "path": "crates/parser/src",
                        "pattern": "split_at"
                    }
                }]
            }
        }),
        json!({
            "type": "user",
            "timestamp": "2026-12-08T16:00:12Z",
            "cwd": workspace.to_string_lossy(),
            "message": {
                "role": "user",
                "content": [{
                    "type": "tool_result",
                    "tool_use_id": "toolu-grep-1",
                    "content": "0 unchecked slice splits found"
                }]
            }
        }),
        json!({
            "type": "assistant",
            "timestamp": "2026-12-08T16:01:55Z",
            "cwd": workspace.to_string_lossy(),
            "message": {
                "id": "msg-sub-2",
                "model": "claude-sonnet-4-6",
                "usage": { "input_tokens": 11200, "output_tokens": 1440 },
                "content": [{
                    "type": "text",
                    "text": "All parser slice bounds are checked before indexing."
                }]
            }
        }),
    ];
    std::fs::write(
        &subagent_output,
        subagent_lines
            .iter()
            .map(serde_json::Value::to_string)
            .collect::<Vec<_>>()
            .join("\n")
            + "\n",
    )
    .unwrap();

    // 3. Hand-written synthetic agy stream-json log + presence lock.
    std::fs::write(&agy_presence, "").unwrap();
    let agy_lines = [
        json!({
            "event": "init",
            "conversation_id": "conv-neon-1",
            "model": "gemini-4-neon-xhigh",
            "cwd": workspace.to_string_lossy(),
            "timestamp": "2026-12-08T15:59:31Z"
        }),
        json!({
            "event": "step_update",
            "timestamp": "2026-12-08T15:59:32Z",
            "step_update": {
                "step_index": 0,
                "step_type": "user_input",
                "text": "Update BOARD.md after verifying parser reader"
            }
        }),
        json!({
            "event": "step_update",
            "timestamp": "2026-12-08T16:04:58Z",
            "step_update": {
                "step_index": 1,
                "step_type": "tool",
                "tool_name": "write_file",
                "state": "ACTIVE",
                "tool_info": {
                    "name": "write_file",
                    "parameters": {
                        "Path": board_path.to_string_lossy(),
                        "Content": "neon-1: parser verification green\n"
                    }
                }
            }
        }),
        json!({
            "event": "step_update",
            "timestamp": "2026-12-08T16:04:59Z",
            "step_update": {
                "step_index": 1,
                "step_type": "tool",
                "tool_name": "write_file",
                "state": "DONE",
                "tool_info": {
                    "name": "write_file",
                    "output": "Appended status entry to BOARD.md"
                }
            }
        }),
        json!({
            "event": "step_update",
            "timestamp": "2026-12-08T16:04:59Z",
            "step_update": {
                "step_index": 2,
                "step_type": "agent_response",
                "text": "Status posted to BOARD.md.",
                "usage": {
                    "input_tokens": 28400,
                    "output_tokens": 3920,
                    "total_tokens": 32320
                }
            }
        }),
    ];
    std::fs::write(
        &agy_log,
        agy_lines
            .iter()
            .map(serde_json::Value::to_string)
            .collect::<Vec<_>>()
            .join("\n")
            + "\n",
    )
    .unwrap();

    // 4. Hand-written synthetic Codex rollout for an exited (Died) process.
    let codex_lines = [
        json!({
            "timestamp": "2026-12-08T16:00:02Z",
            "type": "session_meta",
            "payload": {
                "id": "codex1",
                "cwd": workspace.to_string_lossy(),
                "timestamp": "2026-12-08T16:00:02Z"
            }
        }),
        json!({
            "timestamp": "2026-12-08T16:00:03Z",
            "type": "turn_context",
            "payload": {
                "cwd": workspace.to_string_lossy(),
                "model": "gpt-5.4"
            }
        }),
        json!({
            "timestamp": "2026-12-08T16:00:04Z",
            "type": "response_item",
            "payload": {
                "type": "message",
                "role": "user",
                "content": [{ "type": "input_text", "text": "Run parser bounds verification suite" }]
            }
        }),
        json!({
            "timestamp": "2026-12-08T16:01:10Z",
            "type": "response_item",
            "payload": {
                "type": "function_call",
                "name": "exec",
                "call_id": "call-exec-1",
                "arguments": "{\"command\":\"cargo test -p parser-core\"}"
            }
        }),
        json!({
            "timestamp": "2026-12-08T16:02:58Z",
            "type": "response_item",
            "payload": {
                "type": "function_call_output",
                "call_id": "call-exec-1",
                "status": "error",
                "is_error": true,
                "output": "exit code 1: bounds assertion failed on empty slice"
            }
        }),
        json!({
            "timestamp": "2026-12-08T16:02:59Z",
            "type": "event_msg",
            "payload": {
                "type": "token_count",
                "info": {
                    "total_token_usage": {
                        "input_tokens": 11400,
                        "output_tokens": 820,
                        "total_tokens": 12220
                    }
                }
            }
        }),
    ];
    std::fs::write(
        &codex_rollout,
        codex_lines
            .iter()
            .map(serde_json::Value::to_string)
            .collect::<Vec<_>>()
            .join("\n")
            + "\n",
    )
    .unwrap();

    // 5. Watched coordination file starts empty before the worker's live append.
    std::fs::write(&board_path, "").unwrap();

    // Run everything through the REAL ActivityPipeline (ProcessTable + link_* + TranscriptReader + CoordinationTracker).
    let env = ActivityEnv {
        home: home.clone(),
        probe_dir: root.join("probe"),
        signin_dir: root.join("signin"),
        tmp_roots: vec![tmp.clone()],
        settings_file: None,
    };
    let mut pipeline = ActivityPipeline::new(env, false);
    pipeline.set_watched_files(vec![board_path.clone()], false);

    let open_lookup = |pid: u32| -> ProcOpenFiles {
        match pid {
            5100 => ProcOpenFiles {
                cwd: Some(workspace.clone()),
                files: vec![ProcOpenFile {
                    fd: 1,
                    path: PathBuf::from("/dev/ttys001"),
                    readable: true,
                    writable: true,
                }],
            },
            5200 => ProcOpenFiles {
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
                        path: agy_presence.clone(),
                        readable: true,
                        writable: true,
                    },
                ],
            },
            5400 => ProcOpenFiles {
                cwd: Some(workspace_b.clone()),
                files: vec![
                    ProcOpenFile {
                        fd: 0,
                        path: PathBuf::from("/dev/ttys004"),
                        readable: true,
                        writable: true,
                    },
                    ProcOpenFile {
                        fd: 1,
                        path: PathBuf::from("/dev/ttys004"),
                        readable: true,
                        writable: true,
                    },
                ],
            },
            _ => ProcOpenFiles::default(),
        }
    };

    let proc_events = vec![
        ProcEvent::Upsert(ObservedProcess {
            pid: 5100,
            ppid: Some(1),
            exe: Some(PathBuf::from("/opt/synthetic/bin/claude")),
            args: vec!["claude".into()],
            cwd: Some(workspace.clone()),
            started_at: lead_start,
        }),
        ProcEvent::Upsert(ObservedProcess {
            pid: 5150,
            ppid: Some(5100),
            exe: Some(PathBuf::from("/bin/zsh")),
            args: vec!["zsh".into(), "-lc".into(), "spawn-workers".into()],
            cwd: Some(workspace.clone()),
            started_at: lead_start + 30.0,
        }),
        ProcEvent::Upsert(ObservedProcess {
            pid: 5200,
            ppid: Some(5150),
            exe: Some(PathBuf::from("/opt/synthetic/bin/agy")),
            args: vec![
                "agy".into(),
                "--model".into(),
                "gemini-4-neon-xhigh".into(),
                "-p".into(),
                "Update BOARD.md after verifying parser reader".into(),
            ],
            cwd: Some(workspace.clone()),
            started_at: agy_start,
        }),
        ProcEvent::Upsert(ObservedProcess {
            pid: 5300,
            ppid: Some(5150),
            exe: Some(PathBuf::from("/opt/synthetic/bin/codex")),
            args: vec![
                "codex".into(),
                "exec".into(),
                "-m".into(),
                "gpt-5.4".into(),
                "-C".into(),
                workspace.to_string_lossy().into_owned(),
                "Run parser bounds verification suite".into(),
            ],
            cwd: Some(workspace.clone()),
            started_at: codex_start,
        }),
        ProcEvent::Exited {
            pid: 5300,
            exit: ProcExit::Failed(1),
            at: codex_end,
        },
        ProcEvent::Upsert(ObservedProcess {
            pid: 5400,
            ppid: Some(1),
            exe: Some(PathBuf::from("/opt/synthetic/bin/claude")),
            args: vec!["claude".into()],
            cwd: Some(workspace_b.clone()),
            started_at: unlinked_start,
        }),
    ];

    pipeline.ingest_processes(proc_events, open_lookup, fixed_now - 2.0);
    let mid_snap = pipeline.snapshot();
    let sub_before_done = mid_snap
        .agents
        .iter()
        .find(|a| a.pid.is_none())
        .expect("Claude subagent spawned");
    assert_eq!(sub_before_done.state, AgentRunState::Running);
    let stable_sub_id = sub_before_done.id.clone();

    // Parent receives subagent completion tool_result + final reply; worker appends to BOARD.md at fixed_now - 0.15.
    {
        let mut f = OpenOptions::new().append(true).open(&claude_session).unwrap();
        let completion = json!({
            "type": "user",
            "timestamp": "2026-12-08T16:02:00Z",
            "sessionId": "ses-lead",
            "cwd": workspace.to_string_lossy(),
            "toolUseResult": {
                "status": "completed",
                "agentId": "sub42",
                "resolvedModel": "claude-sonnet-4-6",
                "outputFile": subagent_output.to_string_lossy()
            },
            "message": {
                "role": "user",
                "content": [{
                    "type": "tool_result",
                    "tool_use_id": "toolu-agent-1",
                    "content": "Parser bounds verified cleanly."
                }]
            }
        });
        let final_reply = json!({
            "type": "assistant",
            "timestamp": "2026-12-08T16:04:40Z",
            "sessionId": "ses-lead",
            "cwd": workspace.to_string_lossy(),
            "message": {
                "id": "msg-lead-3",
                "model": "claude-opus-4-6",
                "usage": { "input_tokens": 21100, "output_tokens": 1650 },
                "content": [{
                    "type": "text",
                    "text": "Subagent finished bounds audit; Gemini posted BOARD.md status while Codex failed verification."
                }]
            }
        });
        writeln!(f, "{completion}").unwrap();
        writeln!(f, "{final_reply}").unwrap();
    }
    {
        let mut f = OpenOptions::new().append(true).open(&board_path).unwrap();
        writeln!(f, "neon-1: parser verification green").unwrap();
    }

    pipeline.poll_files_with(open_lookup, fixed_now - 0.15);
    let snapshot = pipeline.snapshot();

    // Assert exact 5-agent spawn tree, states, links, feeds, tokens, and messages.
    assert_eq!(snapshot.agents.len(), 5);
    #[derive(Debug, PartialEq)]
    struct TreeRow<'a> {
        pid: Option<u32>,
        label: &'a str,
        kind: AgentKind,
        state: AgentRunState,
        linked: bool,
        depth: usize,
    }
    let tree: Vec<TreeRow<'_>> = snapshot
        .tree_rows()
        .into_iter()
        .map(|(idx, depth)| {
            let a = &snapshot.agents[idx];
            TreeRow {
                pid: a.pid,
                label: a.label.as_str(),
                kind: a.kind,
                state: a.state,
                linked: a.link.is_linked(),
                depth,
            }
        })
        .collect();
    assert_eq!(
        tree,
        vec![
            TreeRow { pid: Some(5100), label: "Claude", kind: AgentKind::Claude, state: AgentRunState::Running, linked: true, depth: 0 },
            TreeRow { pid: None, label: "Claude Subagent", kind: AgentKind::Claude, state: AgentRunState::Finished, linked: true, depth: 1 },
            TreeRow { pid: Some(5200), label: "Gemini", kind: AgentKind::Agy, state: AgentRunState::Running, linked: true, depth: 1 },
            TreeRow { pid: Some(5300), label: "Codex", kind: AgentKind::Codex, state: AgentRunState::Died, linked: true, depth: 1 },
            TreeRow { pid: Some(5400), label: "Claude", kind: AgentKind::Claude, state: AgentRunState::Running, linked: false, depth: 0 },
        ]
    );

    let lead = snapshot.agents.iter().find(|a| a.pid == Some(5100)).unwrap();
    let sub = snapshot.agents.iter().find(|a| a.pid.is_none()).unwrap();
    let gemini = snapshot.agents.iter().find(|a| a.pid == Some(5200)).unwrap();
    let codex_node = snapshot.agents.iter().find(|a| a.pid == Some(5300)).unwrap();
    let unlinked = snapshot.agents.iter().find(|a| a.pid == Some(5400)).unwrap();

    assert_eq!(sub.id, stable_sub_id, "subagent AgentId must remain stable across completion");
    assert_eq!(sub.parent_id.as_ref(), Some(&lead.id));
    assert_eq!(gemini.parent_id.as_ref(), Some(&lead.id));
    assert_eq!(codex_node.parent_id.as_ref(), Some(&lead.id));
    assert_eq!(unlinked.parent_id, None);
    assert_eq!(unlinked.link, LinkState::Unlinked);
    assert!(unlinked.feed.is_empty());

    assert_eq!(lead.model.as_deref(), Some("claude-opus-4-6"));
    assert_eq!(sub.model.as_deref(), Some("claude-sonnet-4-6"));
    assert_eq!(gemini.model.as_deref(), Some("gemini-4-neon-xhigh"));
    assert_eq!(codex_node.model.as_deref(), Some("gpt-5.4"));

    assert!(lead.tokens.is_some_and(|t| t.total_tokens > 0));
    assert!(sub.tokens.is_some_and(|t| t.total_tokens > 0));
    assert!(gemini.tokens.is_some_and(|t| t.total_tokens == 32320));
    assert!(codex_node.tokens.is_some_and(|t| t.total_tokens == 12220));

    assert!(lead.feed.iter().any(|i| i.kind == FeedKind::Prompt));
    assert!(lead.feed.iter().any(|i| i.kind == FeedKind::ToolCall && i.tool.as_deref() == Some("Agent")));
    assert!(lead.feed.iter().any(|i| i.kind == FeedKind::ToolCall && i.tool.as_deref() == Some("Read")));
    assert!(lead.feed.iter().any(|i| i.kind == FeedKind::Reply));

    assert!(sub.feed.iter().any(|i| i.kind == FeedKind::Prompt && i.text == "Verify parser bounds"));
    assert!(sub.feed.iter().any(|i| i.kind == FeedKind::ToolCall && i.tool.as_deref() == Some("Grep")));
    assert!(sub.feed.iter().any(|i| i.kind == FeedKind::ToolResult && i.tool.as_deref() == Some("Grep")));
    assert!(sub.feed.iter().any(|i| i.kind == FeedKind::Reply));

    assert!(gemini.feed.iter().any(|i| i.kind == FeedKind::Prompt));
    assert!(gemini.feed.iter().any(|i| i.kind == FeedKind::ToolCall && i.tool.as_deref() == Some("write_file")));
    assert!(gemini.feed.iter().any(|i| i.kind == FeedKind::ToolResult && i.tool.as_deref() == Some("write_file")));
    assert!(gemini.feed.iter().any(|i| i.kind == FeedKind::Reply));

    assert!(codex_node.feed.iter().any(|i| i.kind == FeedKind::Prompt));
    assert!(codex_node.feed.iter().any(|i| i.kind == FeedKind::ToolCall && i.tool.as_deref() == Some("exec")));
    assert!(codex_node.feed.iter().any(|i| i.kind == FeedKind::ToolResult && i.is_error));

    let spawn_targets: Vec<&astrolabe_engines::agents::AgentId> = snapshot
        .messages
        .iter()
        .filter(|m| m.kind == MessageKind::SpawnPrompt && m.from == lead.id)
        .map(|m| &m.to)
        .collect();
    assert!(spawn_targets.contains(&&sub.id));
    assert!(spawn_targets.contains(&&gemini.id));
    assert!(spawn_targets.contains(&&codex_node.id));

    let coord_msg = snapshot
        .messages
        .iter()
        .find(|m| matches!(m.kind, MessageKind::CoordinationFile { .. }))
        .expect("coordination file message from Gemini to Claude");
    assert_eq!(coord_msg.from, gemini.id);
    assert_eq!(coord_msg.to, lead.id);
    assert_eq!(coord_msg.text, "neon-1: parser verification green");
    assert!((fixed_now - coord_msg.at - 0.15).abs() < 1e-6);

    let mut shared = demo_data_at(fixed_now);
    shared.activity = snapshot.clone();

    let live_labels = ["Claude 5100: Running", "Gemini 5200: Running", "Claude 5400: Running"];
    let tree_labels = [
        "Claude 5100: Running",
        "Claude Subagent: Finished",
        "Gemini 5200: Running",
        "Codex 5300: Died",
        "Claude 5400: Running",
    ];

    // Mount AstrolabeApp with Engine::fixed(shared) at fixed_now and verify UI interactions.
    {
        let shared_ui = shared.clone();
        let mut h = Harness::builder()
            .with_size(vec2(1440.0, 900.0))
            .with_pixels_per_point(1.0)
            .build_eframe(move |cc| {
                let repos = ReposPanel::demo(&cc.egui_ctx);
                let agents = AgentsPanel::with_engine(&cc.egui_ctx, Engine::fixed(shared_ui), true, Some(fixed_now));
                AstrolabeApp::with_panels(cc, Panel::Agents, repos, agents)
            });
        h.run_steps(3);

        h.get_by_label("Activity").click();
        h.run_steps(3);
        assert_eq!(h.state().agents.focused_pane, AgentsPane::Activity);

        // Default live map renders only currently running agents and edges between them.
        for label in live_labels {
            h.get_by_label(label);
        }
        assert!(h.query_by_label("Claude Subagent: Finished").is_none());
        assert!(h.query_by_label("Codex 5300: Died").is_none());
        assert!(h.query_by_label("Message: Claude → Codex · Spawn").is_none());
        h.get_by_label("Message: Gemini → Claude · Watched File");

        // Toggle "Show Finished" to bring back historical session agents and edges in memory.
        h.get_by_label("Show Finished").click();
        h.run_steps(2);
        assert!(h.state().agents.show_finished);
        for label in tree_labels {
            h.get_by_label(label);
        }
        h.get_by_label("Message: Claude → Codex · Spawn");

        // Click each agent and verify its Live Feed content.
        h.get_by_label("Claude 5100: Running").click();
        h.run_steps(2);
        h.get_by_label("Prompt: Coordinate parser bounds audit, board update, and test verification.");
        h.get_by_label("Tool Call Agent: Claude Subagent");
        h.get_by_label("Tool Call Read: scratch/BOARD.md");
        h.get_by_label(
            "Reply: Subagent finished bounds audit; Gemini posted BOARD.md status while Codex failed verification.",
        );

        h.get_by_label("Claude Subagent: Finished").click();
        h.run_steps(2);
        h.get_by_label("Prompt: Verify parser bounds");
        h.get_by_label("Tool Call Grep: crates/parser/src");
        h.get_by_label("Result Grep: 0 unchecked slice splits found");
        h.get_by_label("Reply: All parser slice bounds are checked before indexing.");

        h.get_by_label("Gemini 5200: Running").click();
        h.run_steps(2);
        h.get_by_label("Prompt: Update BOARD.md after verifying parser reader");
        h.get_by_label(&format!("Tool Call write_file: {}", board_path.display()));
        h.get_by_label("Result write_file: Appended status entry to BOARD.md");
        h.get_by_label("Reply: Status posted to BOARD.md.");

        h.get_by_label("Codex 5300: Died").click();
        h.run_steps(2);
        h.get_by_label("Prompt: Run parser bounds verification suite");
        h.get_by_label("Tool Call exec: cargo test -p parser-core");
        h.get_by_label("Result exec: exit code 1: bounds assertion failed on empty slice");

        h.get_by_label("Claude 5400: Running").click();
        h.run_steps(2);
        h.get_by_label("Session Unlinked");

        // Test Watched Files modal add/remove interaction.
        h.get_by_label("Watched Files").click();
        h.run_steps(3);
        assert!(h.state().agents.watched_files_open);
        h.get_by_label(&agent_paths::tilde(&board_path));

        let extra_watch = workspace.join("scratch/NOTES.md");
        h.state_mut().agents.watched_file_input = extra_watch.to_string_lossy().into_owned();
        h.run_steps(1);
        h.get_by_role_and_label(Role::Button, "Add File").click();
        h.run_steps(2);
        assert_eq!(h.state().agents.shared.activity.watched_files.len(), 2);
        assert!(h.state().agents.watched_file_input.is_empty());

        h.query_all_by_role_and_label(Role::Button, "Remove")
            .nth(1)
            .expect("second remove button")
            .click();
        h.run_steps(2);
        assert_eq!(h.state().agents.shared.activity.watched_files, vec![board_path.clone()]);

        h.get_by_role_and_label(Role::Button, "Close").click();
        h.run_steps(2);
        assert!(!h.state().agents.watched_files_open);
    }

    // Verify layout non-overlap across (1180, 640), (1440, 900), and (2560, 1440).
    for (w, h_px) in [(1180.0, 640.0), (1440.0, 900.0), (2560.0, 1440.0)] {
        let shared_layout = shared.clone();
        let mut h = Harness::builder()
            .with_size(vec2(w, h_px))
            .with_pixels_per_point(1.0)
            .build_eframe(move |cc| {
                let repos = ReposPanel::demo(&cc.egui_ctx);
                let agents =
                    AgentsPanel::with_engine(&cc.egui_ctx, Engine::fixed(shared_layout), true, Some(fixed_now));
                AstrolabeApp::with_panels(cc, Panel::Agents, repos, agents)
            });
        h.run_steps(3);
        h.get_by_label("Activity").click();
        h.run_steps(3);
        h.get_by_label("Show Finished").click();
        h.run_steps(2);

        let tree_head = h.get_by_label("Spawn Tree").rect();
        let flow_head = h.get_by_label("Message Flow").rect();
        let feed_head = h.get_by_label("Live Feed").rect();
        assert!(
            tree_head.max.x <= flow_head.min.x + 1.0,
            "{w}x{h_px}: Spawn Tree overlaps Message Flow"
        );
        assert!(
            flow_head.max.x <= feed_head.min.x + 1.0,
            "{w}x{h_px}: Message Flow overlaps Live Feed"
        );

        let mut prev_bottom = tree_head.max.y;
        for label in tree_labels {
            let r = h.get_by_label(label).rect();
            assert!(r.min.y >= prev_bottom - 1.0, "{w}x{h_px}: tree row overlap on {label}");
            assert!(
                r.min.x >= tree_head.min.x - 1.0 && r.max.x <= tree_head.max.x + 1.0,
                "{w}x{h_px}: tree row escapes pane on {label}"
            );
            prev_bottom = r.max.y;
        }

        let graph_rects: Vec<egui::Rect> = tree_labels
            .iter()
            .map(|label| h.get_by_label(&format!("Graph node: {label}")).rect())
            .collect();
        for (i, r) in graph_rects.iter().enumerate() {
            assert!(
                r.min.x >= flow_head.min.x - 1.0 && r.max.x <= flow_head.max.x + 1.0,
                "{w}x{h_px}: graph node {i} escapes flow pane"
            );
            for (j, other) in graph_rects.iter().enumerate().skip(i + 1) {
                assert!(!r.intersects(*other), "{w}x{h_px}: graph node {i} overlaps {j}");
            }
        }
    }

    // Render headless wgpu offscreen PNG snapshot to docs/assets/agent-activity.png (respecting ASTROLABE_CAPTURE_DIR).
    // Normalize the temporary test mount prefix to `/demo` so the saved documentation PNG never contains host paths.
    let root_str = root.to_string_lossy().into_owned();
    let sanitize_str = |s: &str| -> String {
        s.replace(&encoded_ws, "-demo-workspace-sextant-parser")
            .replace(&root_str, "/demo")
    };
    let sanitize_path = |p: &Path| -> PathBuf { PathBuf::from(sanitize_str(&p.to_string_lossy())) };
    let mut shared_png = shared.clone();
    for node in &mut shared_png.activity.agents {
        if let Some(cwd) = &mut node.cwd {
            *cwd = sanitize_path(cwd);
        }
        if let LinkState::Linked { path, .. } = &mut node.link {
            *path = sanitize_path(path);
        }
        for item in &mut node.feed {
            item.text = sanitize_str(&item.text);
        }
    }
    for msg in &mut shared_png.activity.messages {
        if let MessageKind::CoordinationFile { path } = &mut msg.kind {
            *path = sanitize_path(path);
        }
        msg.text = sanitize_str(&msg.text);
    }
    for watched in &mut shared_png.activity.watched_files {
        *watched = sanitize_path(watched);
    }
    for node in &shared_png.activity.agents {
        if let Some(cwd) = &node.cwd {
            assert!(!cwd.to_string_lossy().contains(&root_str));
        }
        if let Some(path) = node.link.path() {
            assert!(!path.to_string_lossy().contains(&root_str));
        }
    }

    let cfg = CaptureConfig {
        size: vec2(1440.0, 900.0),
        pixels_per_point: 2.0,
        steps: 5,
    };
    let capture_dir = std::env::var_os("ASTROLABE_CAPTURE_DIR").map(PathBuf::from);
    let out_dir = capture_dir.unwrap_or_else(|| repo_root().join("docs").join("assets"));
    let activity_png = out_dir.join("agent-activity.png");
    let out = render_eframe_png(&activity_png, &cfg, move |cc| {
        let repos = ReposPanel::demo(&cc.egui_ctx);
        let mut agents = AgentsPanel::with_engine(&cc.egui_ctx, Engine::fixed(shared_png), true, Some(fixed_now));
        agents.focused_pane = AgentsPane::Activity;
        AstrolabeApp::with_panels(cc, Panel::Agents, repos, agents)
    })
    .expect("offscreen wgpu render for agent-activity.png");
    assert_eq!((out.width, out.height), (2880, 1800));

    let meta = std::fs::metadata(&activity_png).expect("rendered agent-activity.png metadata");
    assert!(meta.len() > 0, "rendered agent-activity.png must be non-empty");
    let decoded = image::open(&activity_png).expect("decode rendered agent-activity.png");
    assert_eq!(decoded.color(), image::ColorType::Rgba8);
    assert_eq!((decoded.width(), decoded.height()), (2880, 1800));
    let rgba = decoded.to_rgba8();
    assert!(
        rgba.pixels().any(|p| p.0[3] > 0 && (p.0[0] != 0 || p.0[1] != 0 || p.0[2] != 0)),
        "rendered agent-activity.png must contain non-blank RGBA pixels"
    );
}

#[test]
fn activity_live_map_spawn_exit_fade_parent_dimming_pinned_feed_and_show_finished_toggle() {
    use std::fs::OpenOptions;
    use std::io::Write;

    use astrolabe_engines::agents::activity::{
        ActivityEnv, ActivityPipeline,
        link::{ProcOpenFile, ProcOpenFiles, encode_claude_project_dir},
        process::{ObservedProcess, ProcEvent, ProcExit},
    };
    use astrolabe_engines::agents::{AgentId, Engine, demo_data_at, limits::codex};
    use serde_json::json;

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let home = root.join("home");
    let tmp = root.join("tmp");
    let workspace = root.join("workspace/live-map");
    let snap_dir = root.join("snapshots");

    let encoded_ws = encode_claude_project_dir(workspace.to_str().unwrap());
    let claude_session = home.join(".claude/projects").join(&encoded_ws).join("ses-6100.jsonl");
    let claude_pid_meta = home.join(".claude/sessions/6100.json");
    let agy_log = workspace.join("scratch/workers/w-6200.log");
    let agy_presence = home.join(".gemini/antigravity-cli/presence/conv-6200.lock");
    let codex_rollout = home.join(".codex/sessions/2026/12/08/rollout-2026-12-08T18-00-02-c6300.jsonl");
    let board_path = workspace.join("scratch/LIVE_BOARD.md");

    for parent in [
        &workspace,
        &snap_dir,
        claude_session.parent().unwrap(),
        claude_pid_meta.parent().unwrap(),
        agy_log.parent().unwrap(),
        agy_presence.parent().unwrap(),
        codex_rollout.parent().unwrap(),
        board_path.parent().unwrap(),
    ] {
        std::fs::create_dir_all(parent).unwrap();
    }

    let t0 = codex::epoch("2026-12-08T18:00:00Z").unwrap();
    std::fs::write(
        &claude_pid_meta,
        json!({
            "pid": 6100,
            "sessionId": "ses-6100",
            "cwd": workspace.to_string_lossy(),
            "startedAt": "2026-12-08T18:00:00Z",
        })
        .to_string(),
    )
    .unwrap();
    std::fs::write(
        &claude_session,
        format!(
            "{}\n{}\n",
            json!({
                "type": "user",
                "timestamp": "2026-12-08T18:00:00Z",
                "sessionId": "ses-6100",
                "cwd": workspace.to_string_lossy(),
                "message": { "role": "user", "content": "Coordinate live map workers" }
            }),
            json!({
                "type": "assistant",
                "timestamp": "2026-12-08T18:00:01Z",
                "sessionId": "ses-6100",
                "cwd": workspace.to_string_lossy(),
                "message": {
                    "id": "m-6100-1",
                    "model": "claude-opus-4-6",
                    "usage": { "input_tokens": 1200, "output_tokens": 90 },
                    "content": [{ "type": "text", "text": "Dispatched Gemini and Codex workers." }]
                }
            })
        ),
    )
    .unwrap();

    std::fs::write(&agy_presence, "{}").unwrap();
    std::fs::write(
        &agy_log,
        format!(
            "{}\n{}\n{}\n",
            json!({
                "event": "init",
                "timestamp": "2026-12-08T18:00:01Z",
                "init": {
                    "conversation_id": "conv-6200",
                    "model": "gemini-4-neon-xhigh",
                    "cwd": workspace.to_string_lossy()
                }
            }),
            json!({
                "event": "step_update",
                "timestamp": "2026-12-08T18:00:02Z",
                "step_update": {
                    "step_index": 0,
                    "step_type": "user_input",
                    "text": "Stream live reader verification"
                }
            }),
            json!({
                "event": "step_update",
                "timestamp": "2026-12-08T18:00:02Z",
                "step_update": {
                    "step_index": 1,
                    "step_type": "tool",
                    "tool_name": "write_file",
                    "state": "ACTIVE",
                    "tool_info": {
                        "name": "write_file",
                        "parameters": {
                            "Path": board_path.to_string_lossy(),
                            "Content": "w-6200: streaming ok\n"
                        }
                    }
                }
            })
        ),
    )
    .unwrap();

    std::fs::write(
        &codex_rollout,
        format!(
            "{}\n{}\n{}\n{}\n",
            json!({
                "timestamp": "2026-12-08T18:00:02Z",
                "type": "session_meta",
                "payload": {
                    "id": "c6300",
                    "cwd": workspace.to_string_lossy(),
                    "timestamp": "2026-12-08T18:00:02Z"
                }
            }),
            json!({
                "timestamp": "2026-12-08T18:00:02Z",
                "type": "turn_context",
                "payload": { "cwd": workspace.to_string_lossy(), "model": "gpt-5.4" }
            }),
            json!({
                "timestamp": "2026-12-08T18:00:02Z",
                "type": "response_item",
                "payload": {
                    "type": "message",
                    "role": "user",
                    "content": [{ "type": "input_text", "text": "Check exit fade timing" }]
                }
            }),
            json!({
                "timestamp": "2026-12-08T18:00:03Z",
                "type": "response_item",
                "payload": {
                    "type": "function_call_output",
                    "call_id": "call-6300",
                    "output": "exit code 1: synthetic check failed"
                }
            })
        ),
    )
    .unwrap();
    std::fs::write(&board_path, "boot\n").unwrap();

    let open_lookup = |pid: u32| -> ProcOpenFiles {
        match pid {
            6100 => ProcOpenFiles {
                cwd: Some(workspace.clone()),
                files: vec![
                    ProcOpenFile { fd: 4, path: claude_session.clone(), readable: true, writable: true },
                    ProcOpenFile { fd: 5, path: board_path.clone(), readable: true, writable: false },
                ],
            },
            6200 => ProcOpenFiles {
                cwd: Some(workspace.clone()),
                files: vec![
                    ProcOpenFile { fd: 1, path: agy_log.clone(), readable: false, writable: true },
                    ProcOpenFile { fd: 9, path: agy_presence.clone(), readable: true, writable: true },
                ],
            },
            6300 => ProcOpenFiles {
                cwd: Some(workspace.clone()),
                files: vec![ProcOpenFile { fd: 6, path: codex_rollout.clone(), readable: true, writable: true }],
            },
            _ => ProcOpenFiles::default(),
        }
    };

    let env = ActivityEnv {
        home: home.clone(),
        probe_dir: root.join("probe"),
        signin_dir: root.join("signin"),
        tmp_roots: vec![tmp.clone()],
        settings_file: None,
    };
    let mut pipeline = ActivityPipeline::new(env, true);
    pipeline.set_watched_files(vec![board_path.clone()], true);
    pipeline.poll_files_with(open_lookup, t0);
    pipeline.ingest_processes(
        vec![
            ProcEvent::Upsert(ObservedProcess {
                pid: 6100,
                ppid: Some(1),
                exe: Some(PathBuf::from("/opt/synthetic/bin/claude")),
                args: vec!["claude".into()],
                cwd: Some(workspace.clone()),
                started_at: t0,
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
                    "Stream live reader verification".into(),
                ],
                cwd: Some(workspace.clone()),
                started_at: t0 + 1.0,
            }),
            ProcEvent::Upsert(ObservedProcess {
                pid: 6300,
                ppid: Some(6100),
                exe: Some(PathBuf::from("/opt/synthetic/bin/codex")),
                args: vec![
                    "codex".into(),
                    "exec".into(),
                    "-m".into(),
                    "gpt-5.4".into(),
                    "-C".into(),
                    workspace.to_string_lossy().into_owned(),
                    "Check exit fade timing".into(),
                ],
                cwd: Some(workspace.clone()),
                started_at: t0 + 2.0,
            }),
        ],
        open_lookup,
        t0 + 2.1,
    );
    {
        let mut f = OpenOptions::new().append(true).open(&board_path).unwrap();
        writeln!(f, "w-6200: streaming ok").unwrap();
    }
    pipeline.poll_files_with(open_lookup, t0 + 2.1);

    let spawn_snap = pipeline.snapshot();
    assert_eq!(spawn_snap.agents.len(), 3);
    assert_eq!(spawn_snap.running_count(), 3);
    let codex_id: AgentId = spawn_snap.agents.iter().find(|a| a.pid == Some(6300)).unwrap().id.clone();
    let gemini_id: AgentId = spawn_snap.agents.iter().find(|a| a.pid == Some(6200)).unwrap().id.clone();
    let claude_id: AgentId = spawn_snap.agents.iter().find(|a| a.pid == Some(6100)).unwrap().id.clone();

    let mut base_shared = demo_data_at(t0 + 2.2);
    base_shared.activity = spawn_snap.clone();
    let engine = Engine::fixed(base_shared);
    let shared_arc = engine.shared.clone();

    let mut h = Harness::builder()
        .with_size(vec2(1440.0, 900.0))
        .with_pixels_per_point(1.0)
        .with_step_dt(0.1)
        .wgpu()
        .build_eframe(move |cc| {
            let repos = ReposPanel::demo(&cc.egui_ctx);
            let mut agents = AgentsPanel::with_engine(&cc.egui_ctx, engine, true, Some(t0 + 2.2));
            agents.focused_pane = AgentsPane::Activity;
            AstrolabeApp::with_panels(cc, Panel::Agents, repos, agents)
        });
    h.run_steps(2);

    // 1. Spawn phase: all 3 running agents, connected edges, and messages render on the live map.
    h.get_by_label("Claude 6100: Running");
    h.get_by_label("Gemini 6200: Running");
    h.get_by_label("Codex 6300: Running");
    h.get_by_label("Graph node: Codex 6300: Running");
    h.get_by_label("Message: Claude → Codex · Spawn");
    h.get_by_label("Message: Gemini → Claude · Watched File");

    // Select Codex 6300 before it exits so we verify Live Feed pinning across exit and fade-out.
    h.get_by_label("Codex 6300: Running").click();
    h.run_steps(2);
    assert_eq!(h.state().agents.selected_agent.as_ref(), Some(&codex_id));
    h.get_by_label("Prompt: Check exit fade timing");
    let img_spawn = h.render().expect("wgpu render spawn phase");
    img_spawn.save(snap_dir.join("01-spawn.png")).unwrap();

    // 2. Exit notice phase: Codex 6300 exits (Died) at t0 + 4.0; at t0 + 5.0 (< 5.0 s notice) it stays visible in Died style.
    let t_codex_exit = t0 + 4.0;
    pipeline.ingest_processes(
        vec![ProcEvent::Exited { pid: 6300, exit: ProcExit::Failed(1), at: t_codex_exit }],
        open_lookup,
        t_codex_exit,
    );
    shared_arc.lock().unwrap().activity = pipeline.snapshot();
    h.state_mut().agents.fixed_now = Some(t_codex_exit + 1.0);
    h.step();

    h.get_by_label("Codex 6300: Died");
    h.get_by_label("Graph node: Codex 6300: Died");
    h.get_by_label("Message: Claude → Codex · Spawn");
    {
        let (rows, rem) = h.state().agents.visible_activity_rows(&h.ctx, t_codex_exit + 1.0);
        let codex_row = rows
            .iter()
            .find(|r| h.state().agents.shared.activity.agents[r.agent_idx].id == codex_id)
            .expect("Codex visible during 5 s exit notice");
        assert!((codex_row.opacity - 1.0).abs() < 1e-6);
        assert!(rem.is_some_and(|r| (r - 4.0).abs() < 1e-6));
    }
    let img_notice = h.render().expect("wgpu render exit notice phase");
    img_notice.save(snap_dir.join("02-exit-notice.png")).unwrap();
    assert_ne!(img_spawn.as_raw(), img_notice.as_raw());

    // 3. Fade phase: at t_codex_exit + 5.1 (>= 5.0 s notice), egui fades Codex 1.0 -> 0.0 over 0.3 s, then removes it.
    let t_fade = t_codex_exit + 5.1;
    h.state_mut().agents.fixed_now = Some(t_fade);
    h.step(); // dt = 0.1 s -> mid-fade (0.0 < opacity < 1.0)
    {
        let (rows, _) = h.state().agents.visible_activity_rows(&h.ctx, t_fade);
        let codex_row = rows
            .iter()
            .find(|r| h.state().agents.shared.activity.agents[r.agent_idx].id == codex_id)
            .expect("Codex still present mid-fade");
        assert!(
            codex_row.opacity > 0.0 && codex_row.opacity < 1.0,
            "expected mid-fade opacity in (0.0, 1.0), got {}",
            codex_row.opacity
        );
    }
    h.get_by_label("Codex 6300: Died");
    let img_mid_fade = h.render().expect("wgpu render mid-fade phase");
    img_mid_fade.save(snap_dir.join("03-mid-fade.png")).unwrap();
    assert_ne!(img_notice.as_raw(), img_mid_fade.as_raw());

    // Advance remaining animation frames (>= 0.3 s total) so fade settles to 0.0 and removes Codex from map.
    h.run_steps(5);
    assert!(h.query_by_label("Codex 6300: Died").is_none());
    assert!(h.query_by_label("Graph node: Codex 6300: Died").is_none());
    assert!(
        h.query_by_label("Message: Claude → Codex · Spawn").is_none(),
        "edges and messages to off-map agents must not appear on the live map"
    );
    let img_post_fade = h.render().expect("wgpu render post-fade phase");
    img_post_fade.save(snap_dir.join("04-post-fade.png")).unwrap();
    assert_ne!(img_mid_fade.as_raw(), img_post_fade.as_raw());

    // 4. Pinned Live Feed: Codex remains selected and its Live Feed stays readable until selection changes.
    assert_eq!(h.state().agents.selected_agent.as_ref(), Some(&codex_id));
    h.get_by_label("Prompt: Check exit fade timing");

    h.get_by_label("Gemini 6200: Running").click();
    h.run_steps(2);
    assert_eq!(h.state().agents.selected_agent.as_ref(), Some(&gemini_id));
    h.get_by_label("Prompt: Stream live reader verification");

    // 5. Exited parent with running child: Claude 6100 exits cleanly while Gemini 6200 continues running.
    // Even 20 s after Claude exits, Claude stays on the map dimmed at 0.5 so the tree and edges stay connected.
    let t_parent_exit = t0 + 12.0;
    pipeline.ingest_processes(
        vec![ProcEvent::Exited { pid: 6100, exit: ProcExit::Clean, at: t_parent_exit }],
        open_lookup,
        t_parent_exit,
    );
    shared_arc.lock().unwrap().activity = pipeline.snapshot();
    h.state_mut().agents.fixed_now = Some(t_parent_exit + 20.0);
    h.run_steps(6);

    h.get_by_label("Claude 6100: Finished");
    h.get_by_label("Graph node: Claude 6100: Finished");
    h.get_by_label("Gemini 6200: Running");
    h.get_by_label("Message: Gemini → Claude · Watched File");
    {
        let (rows, _) = h.state().agents.visible_activity_rows(&h.ctx, t_parent_exit + 20.0);
        let parent_row = rows
            .iter()
            .find(|r| h.state().agents.shared.activity.agents[r.agent_idx].id == claude_id)
            .expect("exited parent retained while child runs");
        let child_row = rows
            .iter()
            .find(|r| h.state().agents.shared.activity.agents[r.agent_idx].id == gemini_id)
            .expect("running child visible");
        assert!(
            (parent_row.opacity - 0.5).abs() < 1e-6,
            "exited parent opacity expected 0.5 (disabled_alpha), got {}",
            parent_row.opacity
        );
        assert!((child_row.opacity - 1.0).abs() < 1e-6);
    }
    let img_dimmed = h.render().expect("wgpu render dimmed parent phase");
    img_dimmed.save(snap_dir.join("05-dimmed-parent.png")).unwrap();

    // Now Gemini 6200 finishes too; after its 5 s notice + 0.3 s fade, both parent and child leave the live map.
    let t_child_exit = t_parent_exit + 25.0;
    pipeline.ingest_processes(
        vec![ProcEvent::Exited { pid: 6200, exit: ProcExit::Clean, at: t_child_exit }],
        open_lookup,
        t_child_exit,
    );
    shared_arc.lock().unwrap().activity = pipeline.snapshot();
    h.state_mut().agents.fixed_now = Some(t_child_exit + 10.0);
    h.run_steps(6);

    assert!(h.query_by_label("Claude 6100: Finished").is_none());
    assert!(h.query_by_label("Gemini 6200: Finished").is_none());
    assert!(h.query_by_label("Codex 6300: Died").is_none());
    assert_eq!(h.query_all_by_label("No Active Agents").count(), 2);
    // Selected Gemini 6200's Live Feed remains available even when the live map is empty.
    assert_eq!(h.state().agents.selected_agent.as_ref(), Some(&gemini_id));
    h.get_by_label("Prompt: Stream live reader verification");
    let img_empty = h.render().expect("wgpu render empty live map phase");
    img_empty.save(snap_dir.join("06-after-fade.png")).unwrap();
    assert_ne!(img_dimmed.as_raw(), img_empty.as_raw());

    // 6. "Show Finished" toggle brings back all finished/died agents of this session in memory.
    h.get_by_label("Show Finished").click();
    h.run_steps(2);
    assert!(h.state().agents.show_finished);
    h.get_by_label("Claude 6100: Finished");
    h.get_by_label("Gemini 6200: Finished");
    h.get_by_label("Codex 6300: Died");
    h.get_by_label("Message: Claude → Codex · Spawn");
    h.get_by_label("Message: Gemini → Claude · Watched File");
    let img_toggled = h.render().expect("wgpu render Show Finished toggle phase");
    img_toggled.save(snap_dir.join("07-show-finished.png")).unwrap();
    assert_ne!(img_empty.as_raw(), img_toggled.as_raw());
    assert_ne!(img_dimmed.as_raw(), img_toggled.as_raw());

    // Toggling "Show Finished" OFF returns immediately to the empty live map.
    h.get_by_label("Show Finished").click();
    h.run_steps(2);
    assert!(!h.state().agents.show_finished);
    assert_eq!(h.query_all_by_label("No Active Agents").count(), 2);
}

#[test]
fn bundle_signing_one_time_adhoc_popup_xcode_steps_settings_entry_resign_and_relaunch() {
    use std::sync::Arc;

    use astrolabe_engines::agents::{
        DEMO_NOW_SECS, Engine, demo_data,
        signing::{
            MemorySigningBackend, MemorySigningState, SignatureStatus, SigningConfig, SigningIdentity, load_config,
        },
    };

    let dir = tempfile::tempdir().unwrap();
    let config_path = dir.path().join("signing.toml");
    let bundle_path = dir.path().join("Applications/Astrolabe.app");
    std::fs::create_dir_all(&bundle_path).unwrap();

    // 1. First ad-hoc launch with zero installed certificates shows the one-time popup and Xcode steps.
    {
        let backend = Arc::new(MemorySigningBackend::new(
            MemorySigningState {
                bundle_path: Some(bundle_path.clone()),
                signature: SignatureStatus::AdHoc,
                identities: Vec::new(),
                identities_error: None,
                config: SigningConfig::default(),
                signed_calls: Vec::new(),
                relaunched: Vec::new(),
                resign_error: None,
            },
            Some(config_path.clone()),
        ));
        let backend_mount = backend.clone();
        let mut h = Harness::builder().with_size(vec2(1440.0, 900.0)).with_pixels_per_point(1.0).build_eframe(
            move |cc| {
                let repos = ReposPanel::demo(&cc.egui_ctx);
                let agents = AgentsPanel::with_signing_backend(
                    &cc.egui_ctx,
                    Engine::fixed(demo_data()),
                    true,
                    Some(DEMO_NOW_SECS),
                    backend_mount,
                );
                AstrolabeApp::with_panels(cc, Panel::Repos, repos, agents)
            },
        );
        h.run_steps(3);

        assert!(h.state().agents.signing.open, "one-time popup must open automatically on first ad-hoc launch");
        h.get_by_label("Ad-Hoc Signed");
        h.get_by_label("No valid code-signing identities found");
        h.get_by_label("1. Open Xcode and choose Xcode > Settings.");
        h.get_by_label("2. Select Accounts, pick your Apple Account, and click Manage Certificates.");
        h.get_by_label("3. Click + to create an Apple Development certificate, then click Refresh.");
        h.get_by_label("Astrolabe never creates or imports certificates.");

        let sign_btn = h.get_by_role_and_label(Role::Button, "Sign Bundle");
        assert!(sign_btn.accesskit_node().is_disabled(), "Sign Bundle must be disabled when 0 identities exist");

        h.get_by_role_and_label(Role::Button, "Close").click();
        h.run_steps(2);
        assert!(!h.state().agents.signing.open);
        assert!(load_config(&config_path).adhoc_prompt_shown, "one-time prompt marker must persist to signing.toml");
    }

    // 2. Second ad-hoc launch does NOT reopen the popup automatically; Settings -> Bundle Signing reopens it.
    let alpha = SigningIdentity {
        fingerprint: "1111111111222222222233333333334444444444".into(),
        name: "Apple Development: Synthetic Alpha (TEAM111111)".into(),
    };
    let beta = SigningIdentity {
        fingerprint: "AAAAAAAAAABBBBBBBBBBCCCCCCCCCCDDDDDDDDDD".into(),
        name: "Apple Development: Synthetic Beta (TEAM222222)".into(),
    };
    let backend = Arc::new(MemorySigningBackend::new(
        MemorySigningState {
            bundle_path: Some(bundle_path.clone()),
            signature: SignatureStatus::AdHoc,
            identities: Vec::new(),
            identities_error: None,
            config: SigningConfig::default(),
            signed_calls: Vec::new(),
            relaunched: Vec::new(),
            resign_error: None,
        },
        Some(config_path.clone()),
    ));
    let backend_mount = backend.clone();
    let mut h = Harness::builder().with_size(vec2(1440.0, 900.0)).with_pixels_per_point(1.0).build_eframe(move |cc| {
        let repos = ReposPanel::demo(&cc.egui_ctx);
        let agents = AgentsPanel::with_signing_backend(
            &cc.egui_ctx,
            Engine::fixed(demo_data()),
            true,
            Some(DEMO_NOW_SECS),
            backend_mount,
        );
        AstrolabeApp::with_panels(cc, Panel::Agents, repos, agents)
    });
    h.run_steps(3);
    assert!(!h.state().agents.signing.open, "second ad-hoc launch must not nag with popup again");

    // Open Settings and click the Bundle Signing entry.
    h.get_by_label("Settings").click();
    h.run_steps(3);
    assert!(h.state().agents.settings_open);
    h.get_by_label("Ad-Hoc Signed");
    h.get_by_role_and_label(Role::Button, "Bundle Signing").click();
    h.run_steps(3);
    assert!(!h.state().agents.settings_open);
    assert!(h.state().agents.signing.open);

    // Simulate creating the Apple Development certificate in Xcode, then clicking Refresh.
    backend.update(|s| {
        s.identities = vec![alpha.clone(), beta.clone()];
    });
    h.get_by_role_and_label(Role::Button, "Refresh").click();
    h.run_steps(2);

    h.get_by_label(&alpha.name);
    h.get_by_label(&beta.name).click();
    h.run_steps(2);
    assert_eq!(h.state().agents.signing.selected_fingerprint.as_deref(), Some(beta.fingerprint.as_str()));

    // Pick identity -> re-signs installed bundle, saves choice in signing.toml, and offers Relaunch Now.
    h.get_by_role_and_label(Role::Button, "Sign Bundle").click();
    h.run_steps(3);
    assert!(h.state().agents.signing.signed_relaunch_ready);
    h.get_by_label("Identity Signed");

    let saved = load_config(&config_path);
    assert_eq!(saved.identity.as_deref(), Some(beta.fingerprint.as_str()));
    assert_eq!(saved.identity_name.as_deref(), Some(beta.name.as_str()));
    assert!(saved.adhoc_prompt_shown);
    backend.inspect(|s| {
        assert_eq!(s.signed_calls, vec![(bundle_path.clone(), beta.clone())]);
        assert!(s.relaunched.is_empty());
    });

    h.get_by_role_and_label(Role::Button, "Relaunch Now").click();
    h.run_steps(2);
    assert!(!h.state().agents.signing.open);
    backend.inspect(|s| {
        assert_eq!(s.relaunched, vec![bundle_path.clone()]);
    });
}
