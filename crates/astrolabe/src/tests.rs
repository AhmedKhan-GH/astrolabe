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
