//! What the window knows: the repositories as rows, with their category,
//! relation and GitHub answer, the remote checks and the copies.
//! Fed by the engine's messages; recomputed in one place when anything changes.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use super::engine::Msg;
use super::github::RateLimit;
use super::model::{Config, CopyDiff, Found, GhListedRepo, GhRepo, Relation, RemoteCheck, Repo, Stats};
use super::{discover, github_list, related, remote};

#[derive(Clone, Debug, PartialEq)]
pub struct State {
    pub config: Config,
    pub config_error: Option<String>,
    /// Sorted by path.
    pub repos: Vec<Repo>,
    /// GitHub account repositories with no local clone.
    pub remote_only: Vec<GhListedRepo>,
    index: HashMap<PathBuf, usize>,
    found: Vec<Found>,
    stats: HashMap<PathBuf, Result<Stats, String>>,
    gh: HashMap<String, GhRepo>,
    gh_list: Vec<GhListedRepo>,
    checks: HashMap<PathBuf, RemoteCheck>,
    pub copies: Vec<CopyDiff>,
    pub groups: Vec<Vec<PathBuf>>,
    pub discovery_errors: Vec<(PathBuf, String)>,
    pub discovered: bool,
    pub reading: usize,
    pub checking: usize,
    pub refreshing: bool,
    pub checked_at: Option<SystemTime>,
    pub rate_limited_until: Option<SystemTime>,
    pub rate: RateLimit,
    pub watching: Option<Result<(), String>>,
    /// When the last remote check answered.
    pub last_check: Option<SystemTime>,
    /// Counts the rebuilds of the rows, so views over them know when to follow.
    pub generation: u64,
    dirty: bool,
    meta_dirty: bool,
}

impl Default for State {
    fn default() -> Self {
        Self::new()
    }
}

impl State {
    pub fn new() -> State {
        State {
            config: Config::defaults(),
            config_error: None,
            repos: Vec::new(),
            remote_only: Vec::new(),
            index: HashMap::new(),
            found: Vec::new(),
            stats: HashMap::new(),
            gh: HashMap::new(),
            gh_list: Vec::new(),
            checks: HashMap::new(),
            copies: Vec::new(),
            groups: Vec::new(),
            discovery_errors: Vec::new(),
            discovered: false,
            reading: 0,
            checking: 0,
            refreshing: false,
            checked_at: None,
            rate_limited_until: None,
            rate: RateLimit::default(),
            watching: None,
            last_check: None,
            generation: 0,
            dirty: false,
            meta_dirty: false,
        }
    }

    pub fn rate_limit_reset_at(&self, now: SystemTime) -> Option<SystemTime> {
        self.rate_limited_until
            .filter(|&t| t > now)
            .or_else(|| self.rate.reset.filter(|&t| self.rate.remaining == Some(0) && t > now))
    }

    pub fn apply(&mut self, msg: Msg) {
        match msg {
            Msg::Config(config, error) => {
                let config = *config;
                if self.config == config && self.config_error == error {
                    return;
                }
                self.config = config;
                self.config_error = error;
                self.meta_dirty = true;
            }
            Msg::Discovered(d) => {
                if self.discovered && self.found == d.repos && self.discovery_errors == d.errors {
                    return;
                }
                if !self.discovered || self.discovery_errors != d.errors {
                    self.meta_dirty = true;
                }
                self.found = d.repos;
                self.discovery_errors = d.errors;
                self.discovered = true;
            }
            Msg::Stats(path, result) => {
                let result = *result;
                if self.stats.get(&path) == Some(&result) {
                    return;
                }
                self.stats.insert(path, result);
            }
            Msg::Check(path, check) => {
                self.last_check = Some(self.last_check.map_or(check.at, |t| t.max(check.at)));
                if self.checks.get(&path) == Some(&check) {
                    return;
                }
                self.checks.insert(path, check);
            }
            Msg::GitHub(slug, repo) => {
                if self.gh.get(&slug) == Some(&repo) {
                    return;
                }
                self.gh.insert(slug, repo);
            }
            Msg::GitHubList(list) => {
                let old_keys: HashSet<String> =
                    self.gh_list.iter().map(|r| github_list::github_copy_key(&r.full_name)).collect();
                let new_keys: HashSet<String> =
                    list.iter().map(|r| github_list::github_copy_key(&r.full_name)).collect();
                let gh_before = self.gh.len();
                self.gh.retain(|slug, _| {
                    let key = github_list::github_copy_key(slug);
                    !old_keys.contains(&key) || new_keys.contains(&key)
                });
                let gh_changed = self.gh.len() != gh_before;
                if self.gh_list == list && !gh_changed {
                    return;
                }
                self.gh_list = list;
            }
            Msg::Copies(diffs) => {
                if self.copies == diffs {
                    return;
                }
                self.copies = diffs;
                self.meta_dirty = true;
            }
            Msg::Rate(rate) => {
                if rate.remaining.is_some_and(|r| r > 0) {
                    self.rate_limited_until = None;
                }
                if self.rate != rate {
                    self.rate = rate;
                    self.dirty = true;
                }
                return;
            }
            Msg::Busy { reading, checking } => {
                self.reading = reading;
                self.checking = checking;
                return;
            }
            Msg::Refreshing(r) => {
                self.refreshing = r;
                return;
            }
            Msg::ListChecked { at, rate_limited_until } => {
                if let Some(t) = at {
                    self.checked_at = Some(t);
                }
                self.rate_limited_until = rate_limited_until;
                return;
            }
            Msg::Watching(w) => {
                self.watching = Some(w);
                return;
            }
        }
        self.dirty = true;
    }

    /// Rebuild the rows after messages changed something.
    pub fn settle(&mut self) {
        if !self.dirty {
            return;
        }
        self.dirty = false;
        let ids: HashSet<&PathBuf> = self.found.iter().map(|f| &f.path).collect();
        self.stats.retain(|p, _| ids.contains(p));
        self.checks.retain(|p, _| ids.contains(p));
        let prev_copies_len = self.copies.len();
        self.copies.retain(|d| ids.contains(&d.a) && ids.contains(&d.b));
        let copies_pruned = self.copies.len() != prev_copies_len;
        let new_repos: Vec<Repo> = self.found.iter().map(|f| self.row(f)).collect();
        let new_groups = related::groups(&new_repos);
        let new_remote_only = github_list::remote_only(&self.gh_list, &new_repos);
        let changed = self.meta_dirty
            || copies_pruned
            || new_repos != self.repos
            || new_groups != self.groups
            || new_remote_only != self.remote_only;
        self.meta_dirty = false;
        if changed {
            self.repos = new_repos;
            self.index = self.repos.iter().enumerate().map(|(i, r)| (r.found.path.clone(), i)).collect();
            self.groups = new_groups;
            self.remote_only = new_remote_only;
            self.generation += 1;
        }
    }

    fn row(&self, found: &Found) -> Repo {
        let stats = self.stats.get(&found.path).cloned();
        let ok = stats.as_ref().and_then(|s| s.as_ref().ok());
        let gh = ok.and_then(github_slug).and_then(|slug| self.gh.get(&slug.to_lowercase())).cloned();
        let relation = match ok {
            Some(s) => remote::relation(s, gh.as_ref()),
            // Not read yet: no bucket is shown for it.
            None => Relation::OtherHost(String::new()),
        };
        let name = found.path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        Repo {
            category: discover::category(found, &self.config, gh.as_ref()),
            ide: found.ide,
            name,
            relation,
            check: self.checks.get(&found.path).cloned(),
            gh,
            stats,
            found: found.clone(),
        }
    }

    pub fn repo(&self, id: &Path) -> Option<&Repo> {
        self.index.get(id).map(|&i| &self.repos[i])
    }

    /// Where a repository is among the rows.
    pub fn position(&self, id: &Path) -> Option<usize> {
        self.index.get(id).copied()
    }

    /// The other copies of a repository.
    pub fn copies_of(&self, id: &Path) -> Vec<PathBuf> {
        related::related_to(&self.groups, id)
    }

    /// How `id` and `other` differ in commits: (on id only, on other only).
    pub fn copy_counts(&self, id: &Path, other: &Path) -> Option<Option<(u32, u32)>> {
        self.copies.iter().find_map(|d| {
            if d.a == id && d.b == other {
                Some(d.counts)
            } else if d.a == other && d.b == id {
                Some(d.counts.map(|(x, y)| (y, x)))
            } else {
                None
            }
        })
    }

    pub fn unreadable(&self) -> Vec<&Repo> {
        self.repos.iter().filter(|r| r.error().is_some()).collect()
    }

    pub fn read_count(&self) -> usize {
        self.repos.iter().filter(|r| r.stats.is_some()).count()
    }
}

pub fn github_slug(stats: &Stats) -> Option<String> {
    stats.main_remote().and_then(|r| remote::parse_url(&r.url)).and_then(|u| remote::github_slug(&u))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::repos::model::{Changes, Discovery, Head, IdeSource, Remote};

    fn listed(owner: &str, name: &str) -> GhListedRepo {
        GhListedRepo {
            full_name: format!("{owner}/{name}"),
            name: name.into(),
            owner: owner.into(),
            private: true,
            visibility: "private".into(),
            default_branch: "main".into(),
            pushed_at: None,
            html_url: format!("https://github.com/{owner}/{name}"),
        }
    }

    fn stats_with_remote(url: &str) -> Stats {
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
            commits_total: 0,
            commits_7d: 0,
            commits_30d: 0,
            recent_commits: vec![],
            last_commit: None,
            remotes: vec![Remote { name: "origin".into(), url: url.into() }],
            root_commits: vec![],
            read_at: SystemTime::UNIX_EPOCH,
            read_ms: 0,
        }
    }

    #[test]
    fn remote_only_recomputes_when_list_or_local_stats_arrive() {
        let mut state = State::new();
        state.apply(Msg::GitHubList(vec![
            listed("Northstar-Labs", "sextant-core"),
            listed("northstar-labs", "orbit-scheduler"),
        ]));
        state.settle();
        assert_eq!(state.remote_only.len(), 2);

        let path = PathBuf::from("/demo/workspaces/rust/sextant-core");
        state.apply(Msg::Discovered(Discovery {
            repos: vec![Found {
                path: path.clone(),
                git_dir: path.join(".git"),
                root: 0,
                ide: None,
                ide_source: IdeSource::None,
                langs: vec![],
            }],
            errors: vec![],
        }));
        state.apply(Msg::Stats(path, Box::new(Ok(stats_with_remote("git@github.com:northstar-labs/sextant-core.git")))));
        state.settle();
        assert_eq!(state.remote_only.len(), 1);
        assert_eq!(state.remote_only[0].full_name, "northstar-labs/orbit-scheduler");
    }

    #[test]
    fn org_removal_drops_remote_only_and_stale_gh_while_keeping_local_clone_and_organize() {
        use crate::repos::index::Index;
        use crate::repos::model::{Config, Root};
        use crate::repos::organize::{self, Folder, Organize};

        let tmp = tempfile::tempdir().unwrap();
        let org_path = tmp.path().join("organize.toml");

        let mut org = Organize::default();
        org.tags.insert("github.com/cobalt-systems/kestrel-proto".into(), vec!["client".into()]);
        org.tags.insert("github.com/northstar-labs/sextant-core".into(), vec!["core".into()]);
        org.folders.push(Folder {
            name: "Private".into(),
            query: "private".into(),
            ..Folder::default()
        });
        org.folders.push(Folder {
            name: "Pinned".into(),
            repos: vec![
                "github.com/cobalt-systems/kestrel-proto".into(),
                "github.com/northstar-labs/sextant-core".into(),
            ],
            ..Folder::default()
        });
        organize::save(&org_path, &org).unwrap();
        let org_bytes_before = std::fs::read(&org_path).unwrap();
        let org_before = org.clone();

        let p_sextant = PathBuf::from("/demo/workspaces/rust/sextant-core");
        let p_kestrel = PathBuf::from("/demo/workspaces/rust/kestrel-proto");
        let p_aurora = PathBuf::from("/demo/workspaces/cpp/aurora-kernels");

        let mut state = State::new();
        state.apply(Msg::Config(
            Box::new(Config {
                roots: vec![Root {
                    path: PathBuf::from("/demo/workspaces"),
                    ide: None,
                    category: "Products and tools".into(),
                    detect_third_party: true,
                }],
                ..Config::defaults()
            }),
            None,
        ));
        state.apply(Msg::Discovered(Discovery {
            repos: vec![
                Found {
                    path: p_aurora.clone(),
                    git_dir: p_aurora.join(".git"),
                    root: 0,
                    ide: None,
                    ide_source: IdeSource::None,
                    langs: vec![],
                },
                Found {
                    path: p_kestrel.clone(),
                    git_dir: p_kestrel.join(".git"),
                    root: 0,
                    ide: None,
                    ide_source: IdeSource::None,
                    langs: vec![],
                },
                Found {
                    path: p_sextant.clone(),
                    git_dir: p_sextant.join(".git"),
                    root: 0,
                    ide: None,
                    ide_source: IdeSource::None,
                    langs: vec![],
                },
            ],
            errors: vec![],
        }));
        state.apply(Msg::Stats(
            p_sextant.clone(),
            Box::new(Ok(stats_with_remote("git@github.com:northstar-labs/sextant-core.git"))),
        ));
        state.apply(Msg::Stats(
            p_kestrel.clone(),
            Box::new(Ok(stats_with_remote("git@github.com:cobalt-systems/kestrel-proto.git"))),
        ));
        state.apply(Msg::Stats(
            p_aurora.clone(),
            Box::new(Ok(stats_with_remote("https://github.com/open-forge/aurora-kernels.git"))),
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
            "cobalt-systems/kestrel-proto".into(),
            GhRepo {
                full_name: "cobalt-systems/kestrel-proto".into(),
                private: true,
                visibility: "private".into(),
                can_push: Some(true),
                archived: false,
                fork: false,
                html_url: "https://github.com/cobalt-systems/kestrel-proto".into(),
                default_branch: "trunk".into(),
            },
        ));
        state.apply(Msg::GitHub(
            "open-forge/aurora-kernels".into(),
            GhRepo {
                full_name: "open-forge/aurora-kernels".into(),
                private: false,
                visibility: "public".into(),
                can_push: Some(false),
                archived: false,
                fork: false,
                html_url: "https://github.com/open-forge/aurora-kernels".into(),
                default_branch: "main".into(),
            },
        ));
        state.apply(Msg::GitHubList(vec![
            listed("northstar-labs", "sextant-core"),
            listed("northstar-labs", "orbit-scheduler"),
            listed("cobalt-systems", "kestrel-proto"),
            listed("cobalt-systems", "kestrel-cloud"),
        ]));
        state.settle();

        let index_before = Index::build(&state.repos, &org, SystemTime::UNIX_EPOCH);
        assert_eq!(state.remote_only.len(), 2);
        assert_eq!(state.repo(&p_kestrel).unwrap().relation, Relation::Private);
        assert!(state.repo(&p_kestrel).unwrap().gh.is_some());
        assert_eq!(index_before.folder_count(&[0]), 2);
        assert_eq!(index_before.folder_count(&[1]), 2);

        // User leaves cobalt-systems: GitHub stops listing cobalt-systems repositories.
        let gen_before = state.generation;
        state.apply(Msg::GitHubList(vec![
            listed("northstar-labs", "sextant-core"),
            listed("northstar-labs", "orbit-scheduler"),
        ]));
        state.settle();
        assert_eq!(state.generation, gen_before + 1);

        // Remote-only cobalt-systems repo vanishes from remote_only.
        assert_eq!(state.remote_only.len(), 1);
        assert_eq!(state.remote_only[0].full_name, "northstar-labs/orbit-scheduler");

        // Local clone stays in state.repos as a local repo, with stale org GhRepo metadata dropped.
        assert_eq!(state.repos.len(), 3);
        let kestrel = state.repo(&p_kestrel).expect("local clone must remain in state.repos");
        assert_eq!(kestrel.gh, None);
        assert_eq!(kestrel.relation, Relation::GitHub);

        // Surviving org and third-party GhRepo metadata stay intact.
        assert_eq!(state.repo(&p_sextant).unwrap().relation, Relation::Private);
        assert_eq!(state.repo(&p_aurora).unwrap().gh.as_ref().and_then(|g| g.can_push), Some(false));

        // Folder counts reflect the drop in private repos; pinned local clone stays counted.
        let index_after = Index::build(&state.repos, &org, SystemTime::UNIX_EPOCH);
        assert_eq!(index_after.folder_count(&[0]), 1);
        assert_eq!(index_after.folder_count(&[1]), 2);

        // organize.toml and Organize remain completely untouched.
        assert_eq!(org, org_before);
        assert_eq!(std::fs::read(&org_path).unwrap(), org_bytes_before);
    }

    #[test]
    fn rate_limit_reset_at_and_snapshot_diff_generation() {
        use std::time::Duration;

        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_795_000_000);
        let future = now + Duration::from_secs(900);
        let past = now - Duration::from_secs(10);

        let mut state = State::new();
        let list = vec![listed("northstar-labs", "orbit-scheduler")];
        state.apply(Msg::GitHubList(list.clone()));
        state.settle();
        assert_eq!(state.generation, 1);

        // Re-applying identical GitHubList, Refreshing, ListChecked, or Rate must not bump generation.
        state.apply(Msg::GitHubList(list));
        state.apply(Msg::Refreshing(true));
        state.apply(Msg::ListChecked { at: Some(now), rate_limited_until: Some(future) });
        state.apply(Msg::Refreshing(false));
        state.settle();
        assert_eq!(state.generation, 1);
        assert!(!state.refreshing);
        assert_eq!(state.checked_at, Some(now));
        assert_eq!(state.rate_limit_reset_at(now), Some(future));

        // Expired rate_limited_until is ignored, falling back to rate.reset when remaining == 0.
        state.apply(Msg::ListChecked { at: None, rate_limited_until: Some(past) });
        assert_eq!(state.checked_at, Some(now), "None must preserve previous checked_at");
        assert_eq!(state.rate_limit_reset_at(now), None);

        state.apply(Msg::Rate(RateLimit { remaining: Some(0), limit: Some(5000), reset: Some(future) }));
        state.settle();
        assert_eq!(state.generation, 1);
        assert_eq!(state.rate_limit_reset_at(now), Some(future));

        // Positive remaining rate clears rate_limited_until.
        state.apply(Msg::ListChecked { at: None, rate_limited_until: Some(future) });
        state.apply(Msg::Rate(RateLimit { remaining: Some(4999), limit: Some(5000), reset: Some(future) }));
        assert_eq!(state.rate_limited_until, None);
        assert_eq!(state.rate_limit_reset_at(now), None);
    }
}
