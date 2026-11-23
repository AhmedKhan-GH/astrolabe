//! The background work. One coordinator thread owns the settings, the list of
//! repositories and the watcher; pools of threads read repositories and run
//! remote checks; one thread asks GitHub. Callers send `Cmd`s and receive
//! `Msg`s. No git command runs on the caller's thread.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant, SystemTime};

use super::github::{Error, GitHub, Origin, RateLimit};
use super::github_list::{LIST_MAX_AGE, MEMBERSHIPS_EVERY};
use super::model::{Config, CopyDiff, Discovery, Found, GhListedRepo, GhRepo, Relation, RemoteCheck, Repo, Stats};
use super::watch::{WatchEvent, WatchedRepo, Watcher};
use super::{config, discover, git, paths, related, remote};

const READERS: usize = 4;
const CHECKERS: usize = 3;
/// Every repository is read again this often, in case an event was missed.
const FULL_READ_EVERY: Duration = Duration::from_secs(300);
const DISCOVER_EVERY: Duration = Duration::from_secs(600);
const CONFIG_POLL: Duration = Duration::from_secs(3);
/// GitHub answers younger than this are used without a request.
const GITHUB_MAX_AGE: Duration = Duration::from_secs(6 * 3600);
/// Authenticated GitHub account list is refreshed at most every 5 minutes.
const GITHUB_LIST_EVERY: Duration = LIST_MAX_AGE;
/// Copies are compared once reads have been quiet this long.
const COPIES_QUIET: Duration = Duration::from_millis(1500);

/// What the caller asks for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Cmd {
    /// Refresh the GitHub account list now (ignoring cache age, keeping ETags)
    /// and run a full rescan of watched folders.
    Refresh,
    /// Find repositories again and read them all.
    Rescan,
    /// Run `git ls-remote` now, for one repository or all.
    CheckRemotes(Option<PathBuf>),
    /// Persistently hide a repository from the monitor, leaving its files alone.
    RemoveRepo(PathBuf),
}

/// What the caller receives.
#[derive(Clone, Debug, PartialEq)]
pub enum Msg {
    Config(Box<Config>, Option<String>),
    Discovered(Discovery),
    Stats(PathBuf, Box<Result<Stats, String>>),
    Check(PathBuf, RemoteCheck),
    GitHub(String, GhRepo),
    GitHubList(Vec<GhListedRepo>),
    Copies(Vec<CopyDiff>),
    Rate(RateLimit),
    Busy { reading: usize, checking: usize },
    Refreshing(bool),
    ListChecked {
        at: Option<SystemTime>,
        rate_limited_until: Option<SystemTime>,
    },
    Watching(Result<(), String>),
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum GhReq {
    Repo(String),
    /// Fetch account list; `force: true` uses `Duration::ZERO` (Refresh / membership change),
    /// `force: false` uses `GITHUB_LIST_EVERY` (startup / 5-min schedule).
    List { force: bool },
    /// Check `GET /user/memberships/orgs?state=active`; `seed: true` uses `MEMBERSHIPS_EVERY` on startup,
    /// `seed: false` uses `Duration::ZERO` on the 2-min timer.
    Memberships { seed: bool },
}

enum Event {
    Cmd(Cmd),
    Watch(WatchEvent),
    Discovered(Discovery),
    Read(PathBuf, Box<Result<Stats, String>>),
    Ls(PathBuf, Result<Option<String>, String>, SystemTime),
    Copies(Vec<CopyDiff>, HashMap<(PathBuf, PathBuf), (String, String)>),
    GhListStarted,
    GhListDone {
        list: Option<Vec<GhListedRepo>>,
        checked_at: Option<SystemTime>,
        rate_limited_until: Option<SystemTime>,
        rate: Option<RateLimit>,
    },
    GhRateLimited {
        reset: Option<SystemTime>,
        rate: RateLimit,
    },
}

pub struct Engine {
    tx: Sender<Event>,
    capture: Option<Sender<Cmd>>,
}

impl Engine {
    /// An engine that starts no background threads, useful for `--demo` mode and tests.
    pub fn idle() -> (Engine, Receiver<Msg>) {
        let (tx, _) = mpsc::channel();
        let (_, rx) = mpsc::channel();
        (Engine { tx, capture: None }, rx)
    }

    /// An idle engine that records sent commands instead of dispatching them.
    pub fn recording() -> (Engine, Receiver<Msg>, Receiver<Cmd>) {
        let (tx, _) = mpsc::channel();
        let (_, rx) = mpsc::channel();
        let (capture, commands) = mpsc::channel();
        (Engine { tx, capture: Some(capture) }, rx, commands)
    }

    /// Start the coordinator and worker pools using the standard settings and
    /// cache locations. `notify` is called whenever a [`Msg`] is sent.
    pub fn start(notify: impl Fn() + Send + Sync + 'static) -> (Engine, Receiver<Msg>) {
        Self::start_with_paths(paths::config_file(), paths::cache_dir(), notify)
    }

    /// Start the coordinator and worker pools with explicit settings file and
    /// cache directory paths.
    pub fn start_with_paths(
        config_file: PathBuf,
        cache_dir: PathBuf,
        notify: impl Fn() + Send + Sync + 'static,
    ) -> (Engine, Receiver<Msg>) {
        let (tx, rx) = mpsc::channel();
        let (ui_tx, ui_rx) = mpsc::channel();
        let out = Out { tx: ui_tx, notify: Arc::new(notify) };
        let ev = tx.clone();
        std::thread::Builder::new()
            .name("repo-coordinator".into())
            .spawn(move || Coordinator::new(ev, out, config_file, cache_dir).run(rx))
            .expect("coordinator thread");
        (Engine { tx, capture: None }, ui_rx)
    }

    pub fn send(&self, cmd: Cmd) {
        if let Some(capture) = &self.capture {
            let _ = capture.send(cmd);
            return;
        }
        let _ = self.tx.send(Event::Cmd(cmd));
    }
}

/// The outbound channel: every message triggers the caller's notification callback.
#[derive(Clone)]
struct Out {
    tx: Sender<Msg>,
    notify: Arc<dyn Fn() + Send + Sync>,
}

impl Out {
    fn send(&self, msg: Msg) {
        let _ = self.tx.send(msg);
        (self.notify)();
    }
}

// ---------------------------------------------------------------------------
// Work queues

/// A queue of jobs keyed by path. A path is queued at most once, and a path
/// pushed while it is being worked on is queued again when that finishes, so
/// two threads never work on one path and no change is missed.
struct Queue<J> {
    state: Mutex<QueueState<J>>,
    ready: Condvar,
}

struct QueueState<J> {
    jobs: VecDeque<(PathBuf, J)>,
    queued: HashSet<PathBuf>,
    running: HashSet<PathBuf>,
    again: HashMap<PathBuf, J>,
}

impl<J> Queue<J> {
    fn new() -> Arc<Self> {
        Arc::new(Queue {
            state: Mutex::new(QueueState {
                jobs: VecDeque::new(),
                queued: HashSet::new(),
                running: HashSet::new(),
                again: HashMap::new(),
            }),
            ready: Condvar::new(),
        })
    }

    fn push(&self, path: PathBuf, job: J) {
        let mut s = self.state.lock().unwrap();
        if s.running.contains(&path) {
            s.again.insert(path, job);
        } else if s.queued.insert(path.clone()) {
            s.jobs.push_back((path, job));
            self.ready.notify_one();
        }
    }

    fn pop(&self) -> (PathBuf, J) {
        let mut s = self.state.lock().unwrap();
        loop {
            if let Some((path, job)) = s.jobs.pop_front() {
                s.queued.remove(&path);
                s.running.insert(path.clone());
                return (path, job);
            }
            s = self.ready.wait(s).unwrap();
        }
    }

    fn done(&self, path: &Path) {
        let mut s = self.state.lock().unwrap();
        s.running.remove(path);
        if let Some(job) = s.again.remove(path) {
            s.queued.insert(path.to_owned());
            s.jobs.push_back((path.to_owned(), job));
            self.ready.notify_one();
        }
    }

    fn len(&self) -> usize {
        let s = self.state.lock().unwrap();
        s.jobs.len() + s.running.len()
    }

    fn remove(&self, path: &Path) {
        let mut s = self.state.lock().unwrap();
        s.jobs.retain(|(p, _)| p != path);
        s.queued.remove(path);
        s.again.remove(path);
    }
}

/// An `ls-remote` job: the remote and the ref on it.
type LsJob = (String, String);

// ---------------------------------------------------------------------------
// The coordinator

struct Coordinator {
    ev: Sender<Event>,
    out: Out,
    config_file: PathBuf,
    config: Config,
    config_stamp: Option<SystemTime>,
    found: Vec<Found>,
    discovery_errors: Vec<(PathBuf, String)>,
    stats: HashMap<PathBuf, Stats>,
    /// The raw answer of the last `ls-remote` per repository, and when.
    ls: HashMap<PathBuf, (Result<Option<String>, String>, SystemTime)>,
    last_check: HashMap<PathBuf, Instant>,
    watcher: Option<Watcher>,
    watched: Vec<WatchedRepo>,
    reads: Arc<Queue<()>>,
    checks: Arc<Queue<LsJob>>,
    gh_tx: Sender<GhReq>,
    gh_asked: HashSet<String>,
    last_github_list: Option<Instant>,
    /// HEAD pairs already compared, and the results.
    copies: HashMap<(PathBuf, PathBuf), (String, String)>,
    copy_results: Vec<CopyDiff>,
    copies_due: Option<Instant>,
    copies_running: bool,
    discovering: bool,
    discover_again: bool,
    refresh_discovering: bool,
    gh_list_in_flight: usize,
    refreshing: bool,
    next_full_read: Instant,
    next_discover: Instant,
    next_remote_sweep: Instant,
    next_config_poll: Instant,
    next_github_list: Instant,
    next_github_memberships: Instant,
    busy: (usize, usize),
}

impl Coordinator {
    fn new(ev: Sender<Event>, out: Out, config_file: PathBuf, cache_dir: PathBuf) -> Coordinator {
        let reads = Queue::new();
        for n in 0..READERS {
            let (q, ev) = (reads.clone(), ev.clone());
            std::thread::Builder::new()
                .name(format!("repo-read-{n}"))
                .spawn(move || {
                    loop {
                        let (path, ()) = q.pop();
                        let result = git::read(&path);
                        q.done(&path);
                        if ev.send(Event::Read(path, Box::new(result))).is_err() {
                            return;
                        }
                    }
                })
                .expect("reader thread");
        }
        let checks: Arc<Queue<LsJob>> = Queue::new();
        for n in 0..CHECKERS {
            let (q, ev) = (checks.clone(), ev.clone());
            std::thread::Builder::new()
                .name(format!("repo-check-{n}"))
                .spawn(move || {
                    loop {
                        let (path, (remote, refname)) = q.pop();
                        let result = git::ls_remote(&path, &remote, &refname);
                        q.done(&path);
                        if ev.send(Event::Ls(path, result, SystemTime::now())).is_err() {
                            return;
                        }
                    }
                })
                .expect("check thread");
        }
        let gh_tx = spawn_github(cache_dir.join("github"), ev.clone(), out.clone());
        Self::with_queues(ev, out, config_file, reads, checks, gh_tx)
    }

    fn with_queues(
        ev: Sender<Event>,
        out: Out,
        config_file: PathBuf,
        reads: Arc<Queue<()>>,
        checks: Arc<Queue<LsJob>>,
        gh_tx: Sender<GhReq>,
    ) -> Coordinator {
        let now = Instant::now();
        Coordinator {
            ev,
            out,
            config_file,
            config: Config::defaults(),
            config_stamp: None,
            found: Vec::new(),
            discovery_errors: Vec::new(),
            stats: HashMap::new(),
            ls: HashMap::new(),
            last_check: HashMap::new(),
            watcher: None,
            watched: Vec::new(),
            reads,
            checks,
            gh_tx,
            gh_asked: HashSet::new(),
            last_github_list: None,
            copies: HashMap::new(),
            copy_results: Vec::new(),
            copies_due: None,
            copies_running: false,
            discovering: false,
            discover_again: false,
            refresh_discovering: false,
            gh_list_in_flight: 0,
            refreshing: false,
            next_full_read: now + FULL_READ_EVERY,
            next_discover: now + DISCOVER_EVERY,
            next_remote_sweep: now + Duration::from_secs(remote_minutes(5)),
            next_config_poll: now + CONFIG_POLL,
            next_github_list: now + GITHUB_LIST_EVERY,
            next_github_memberships: now + MEMBERSHIPS_EVERY,
            busy: (usize::MAX, usize::MAX),
        }
    }

    fn run(mut self, rx: Receiver<Event>) {
        self.load_config();
        self.start_watcher();
        self.discover();
        self.request_github_list(false);
        let _ = self.gh_tx.send(GhReq::Memberships { seed: true });
        self.report_refreshing();
        loop {
            let wait = self.next_deadline().saturating_duration_since(Instant::now());
            match rx.recv_timeout(wait) {
                Ok(event) => self.handle(event),
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => return,
            }
            self.tick();
            self.report_busy();
            self.report_refreshing();
        }
    }

    fn next_deadline(&self) -> Instant {
        let mut t = self
            .next_full_read
            .min(self.next_discover)
            .min(self.next_remote_sweep)
            .min(self.next_config_poll)
            .min(self.next_github_list)
            .min(self.next_github_memberships);
        if let Some(due) = self.copies_due {
            t = t.min(due);
        }
        t
    }

    fn handle(&mut self, event: Event) {
        match event {
            Event::Cmd(Cmd::Refresh) => {
                if self.config_changed() {
                    self.load_config();
                    self.start_watcher();
                }
                self.refresh_discovering = true;
                self.next_discover = Instant::now() + DISCOVER_EVERY;
                self.discover();
                self.request_github_list(true);
                self.report_refreshing();
            }
            Event::Cmd(Cmd::Rescan) => {
                if self.config_changed() {
                    self.load_config();
                    self.start_watcher();
                }
                self.next_discover = Instant::now() + DISCOVER_EVERY;
                self.discover();
            }
            Event::Cmd(Cmd::CheckRemotes(None)) => self.check_all(),
            Event::Cmd(Cmd::CheckRemotes(Some(path))) => self.check(&path),
            Event::Cmd(Cmd::RemoveRepo(path)) => {
                let file = self.config_file.clone();
                self.remove_repo(&file, &path);
            }
            Event::Watch(WatchEvent::Changed(path)) => {
                if self.found.iter().any(|f| f.path == path) {
                    self.reads.push(path, ());
                }
            }
            Event::Watch(WatchEvent::NewRepo) => self.discover(),
            Event::Watch(WatchEvent::Rescan) => self.read_all(),
            Event::Discovered(discovery) => self.discovered(discovery),
            Event::Read(path, result) => self.read_done(path, *result),
            Event::Ls(path, result, at) => {
                if self.found.iter().any(|f| f.path == path) {
                    self.ls.insert(path.clone(), (result, at));
                    self.send_check(&path);
                }
            }
            Event::Copies(mut diffs, mut pairs) => {
                self.copies_running = false;
                let ids: HashSet<&PathBuf> = self.found.iter().map(|f| &f.path).collect();
                diffs.retain(|d| ids.contains(&d.a) && ids.contains(&d.b));
                pairs.retain(|(a, b), _| ids.contains(a) && ids.contains(b));
                self.copies = pairs;
                self.copy_results = diffs.clone();
                self.out.send(Msg::Copies(diffs));
            }
            Event::GhListStarted => {
                let now = Instant::now();
                self.last_github_list = Some(now);
                self.next_github_list = now + GITHUB_LIST_EVERY;
                self.gh_list_in_flight += 1;
                self.report_refreshing();
            }
            Event::GhListDone { list, checked_at, rate_limited_until, rate } => {
                self.gh_list_in_flight = self.gh_list_in_flight.saturating_sub(1);
                let had_list = list.is_some();
                if let Some(list) = list {
                    self.out.send(Msg::GitHubList(list));
                }
                if let Some(rate) = rate {
                    self.out.send(Msg::Rate(rate));
                }
                if checked_at.is_some() || rate_limited_until.is_some() || had_list {
                    self.out.send(Msg::ListChecked { at: checked_at, rate_limited_until });
                }
                self.report_refreshing();
            }
            Event::GhRateLimited { reset, rate } => {
                self.out.send(Msg::Rate(rate));
                let until = reset.or_else(|| (rate.remaining == Some(0)).then_some(rate.reset).flatten());
                if until.is_some() {
                    self.out.send(Msg::ListChecked { at: None, rate_limited_until: until });
                }
            }
        }
    }

    fn tick(&mut self) {
        let now = Instant::now();
        if now >= self.next_config_poll {
            self.next_config_poll = now + CONFIG_POLL;
            if self.config_changed() {
                let roots_before = (self.config.roots.clone(), self.config.skip_names.clone());
                self.load_config();
                if roots_before != (self.config.roots.clone(), self.config.skip_names.clone()) {
                    self.start_watcher();
                }
                self.discover();
            }
        }
        if now >= self.next_full_read {
            self.next_full_read = now + FULL_READ_EVERY;
            self.read_all();
        }
        if now >= self.next_discover {
            self.next_discover = now + DISCOVER_EVERY;
            self.discover();
        }
        if now >= self.next_remote_sweep {
            self.next_remote_sweep = now + self.remote_interval();
            self.check_all();
        }
        if now >= self.next_github_memberships {
            self.next_github_memberships = now + MEMBERSHIPS_EVERY;
            let _ = self.gh_tx.send(GhReq::Memberships { seed: false });
        }
        if now >= self.next_github_list {
            self.next_github_list = now + GITHUB_LIST_EVERY;
            self.request_github_list(false);
        }
        if self.copies_due.is_some_and(|t| now >= t) && !self.copies_running {
            self.copies_due = None;
            self.compare_copies();
        }
    }

    fn report_busy(&mut self) {
        let busy = (self.reads.len(), self.checks.len());
        if busy != self.busy {
            self.busy = busy;
            self.out.send(Msg::Busy { reading: busy.0, checking: busy.1 });
        }
    }

    fn report_refreshing(&mut self) {
        let active = self.refresh_discovering || self.gh_list_in_flight > 0;
        if active != self.refreshing {
            self.refreshing = active;
            self.out.send(Msg::Refreshing(active));
        }
    }

    // ---- settings and the watcher

    fn config_changed(&self) -> bool {
        modified(&self.config_file) != self.config_stamp
    }

    fn load_config(&mut self) {
        let file = &self.config_file;
        let (config, error) = config::load(file);
        self.config_stamp = modified(file);
        self.config = config;
        self.next_remote_sweep = Instant::now() + self.remote_interval();
        self.out.send(Msg::Config(Box::new(self.config.clone()), error));
    }

    fn remote_interval(&self) -> Duration {
        Duration::from_secs(remote_minutes(self.config.remote_check_minutes))
    }

    fn remove_repo(&mut self, file: &Path, path: &Path) {
        if !self.found.iter().any(|f| f.path == path) {
            return;
        }
        let config = match config::remove_repo(file, path) {
            Ok(config) => config,
            Err(error) => {
                self.out.send(Msg::Config(Box::new(self.config.clone()), Some(error)));
                return;
            }
        };
        // A removal may race an external settings edit. Keep the settings that
        // existing Found.root indexes refer to until the normal reload handles
        // those edits and restarts the watcher. Only consume the file stamp
        // when removal was the sole settings change.
        let mut other_settings = config.clone();
        other_settings.removed_repos = self.config.removed_repos.clone();
        if other_settings == self.config {
            self.config_stamp = modified(file);
        }
        self.config.removed_repos = config.removed_repos;
        self.next_remote_sweep = Instant::now() + self.remote_interval();
        self.found.retain(|f| !self.config.removes_repo(&f.path));
        self.stats.remove(path);
        self.ls.remove(path);
        self.last_check.remove(path);
        self.reads.remove(path);
        self.checks.remove(path);
        self.copies.retain(|(a, b), _| a != path && b != path);
        self.copy_results.retain(|d| d.a != path && d.b != path);
        self.out.send(Msg::Config(Box::new(self.config.clone()), None));
        self.out.send(Msg::Discovered(Discovery { repos: self.found.clone(), errors: self.discovery_errors.clone() }));
        self.out.send(Msg::Copies(self.copy_results.clone()));
        self.update_watched();
        self.discover();
    }

    fn start_watcher(&mut self) {
        self.watcher = None;
        let roots: Vec<PathBuf> = self.config.roots.iter().map(|r| r.path.clone()).collect();
        let ev = Mutex::new(self.ev.clone());
        let notify = Box::new(move |e: WatchEvent| {
            let _ = ev.lock().unwrap().send(Event::Watch(e));
        });
        match Watcher::start(&roots, self.config.skip_names.clone(), notify) {
            Ok(w) => {
                w.set_repos(self.watched.clone());
                self.watcher = Some(w);
                self.out.send(Msg::Watching(Ok(())));
            }
            Err(e) => self.out.send(Msg::Watching(Err(e))),
        }
    }

    fn update_watched(&mut self) {
        let watched: Vec<WatchedRepo> = self
            .found
            .iter()
            .map(|f| {
                let mut work_trees = vec![f.path.clone()];
                if let Some(s) = self.stats.get(&f.path) {
                    work_trees.extend(s.worktrees.iter().filter(|w| w.path.is_dir()).map(|w| w.path.clone()));
                }
                WatchedRepo { id: f.path.clone(), work_trees, git_dirs: vec![f.git_dir.clone()] }
            })
            .collect();
        if watched != self.watched {
            self.watched = watched;
            if let Some(w) = &self.watcher {
                w.set_repos(self.watched.clone());
            }
        }
    }

    // ---- discovery and reads

    fn discover(&mut self) {
        if self.discovering {
            self.discover_again = true;
            return;
        }
        self.discovering = true;
        let (config, ev) = (self.config.clone(), self.ev.clone());
        std::thread::spawn(move || {
            let _ = ev.send(Event::Discovered(discover::discover(&config)));
        });
    }

    fn discovered(&mut self, mut discovery: Discovery) {
        self.discovering = false;
        discovery.repos.retain(|f| !self.config.removes_repo(&f.path));
        self.discovery_errors = discovery.errors.clone();
        let old_found = std::mem::replace(&mut self.found, discovery.repos.clone());
        let ids: HashSet<&PathBuf> = self.found.iter().map(|f| &f.path).collect();
        for old in &old_found {
            if !ids.contains(&old.path) {
                self.reads.remove(&old.path);
                self.checks.remove(&old.path);
            }
        }
        self.stats.retain(|p, _| ids.contains(p));
        self.ls.retain(|p, _| ids.contains(p));
        self.last_check.retain(|p, _| ids.contains(p));
        let prev_copy_len = self.copy_results.len();
        self.copies.retain(|(a, b), _| ids.contains(a) && ids.contains(b));
        self.copy_results.retain(|d| ids.contains(&d.a) && ids.contains(&d.b));
        self.out.send(Msg::Discovered(discovery));
        if self.copy_results.len() != prev_copy_len {
            self.out.send(Msg::Copies(self.copy_results.clone()));
        }
        self.update_watched();
        self.read_all();
        if std::mem::take(&mut self.discover_again) {
            self.discover();
        }
        if !self.discovering {
            self.refresh_discovering = false;
        }
        self.report_refreshing();
    }

    fn read_all(&mut self) {
        for f in &self.found {
            self.reads.push(f.path.clone(), ());
        }
    }

    fn read_done(&mut self, path: PathBuf, result: Result<Stats, String>) {
        if !self.found.iter().any(|f| f.path == path) {
            return;
        }
        if let Ok(stats) = &result {
            let worktrees_changed =
                self.stats.get(&path).is_none_or(|old| old.worktrees.len() != stats.worktrees.len());
            let head_changed = self.stats.get(&path).is_none_or(|old| old.head_sha != stats.head_sha);
            self.ask_github(stats);
            self.stats.insert(path.clone(), stats.clone());
            if worktrees_changed {
                self.update_watched();
            }
            if head_changed {
                self.copies_due = Some(Instant::now() + COPIES_QUIET);
            }
            // The first read of a repository with an upstream checks its remote.
            if !self.last_check.contains_key(&path) {
                self.check(&path);
            }
            self.send_check(&path);
        }
        self.out.send(Msg::Stats(path, Box::new(result)));
    }

    // ---- remotes

    fn check_all(&mut self) {
        let paths: Vec<PathBuf> = self.found.iter().map(|f| f.path.clone()).collect();
        for p in paths {
            self.check(&p);
        }
    }

    fn check(&mut self, path: &Path) {
        let Some(stats) = self.stats.get(path) else { return };
        if let (Some(remote), Some(refname)) = (&stats.upstream_remote, &stats.upstream_ref) {
            self.last_check.insert(path.to_owned(), Instant::now());
            self.checks.push(path.to_owned(), (remote.clone(), refname.clone()));
        }
    }

    /// Compare the last `ls-remote` answer with the current remote-tracking
    /// ref and tell the caller.
    fn send_check(&self, path: &Path) {
        let (Some((ls, at)), Some(stats)) = (self.ls.get(path), self.stats.get(path)) else { return };
        let tip = remote::tip(stats, ls.clone());
        self.out.send(Msg::Check(path.to_owned(), RemoteCheck { at: *at, tip }));
    }

    fn ask_github(&mut self, stats: &Stats) {
        let Some(slug) =
            stats.main_remote().and_then(|r| remote::parse_url(&r.url)).and_then(|u| remote::github_slug(&u))
        else {
            return;
        };
        if self.gh_asked.insert(slug.to_lowercase()) {
            let _ = self.gh_tx.send(GhReq::Repo(slug));
        }
    }

    fn request_github_list(&mut self, force: bool) {
        let now = Instant::now();
        if !force && self.last_github_list.is_some_and(|t| now.saturating_duration_since(t) < GITHUB_LIST_EVERY) {
            return;
        }
        self.last_github_list = Some(now);
        self.next_github_list = now + GITHUB_LIST_EVERY;
        if force {
            self.next_github_memberships = now + MEMBERSHIPS_EVERY;
        }
        self.gh_list_in_flight += 1;
        let _ = self.gh_tx.send(GhReq::List { force });
    }

    // ---- copies

    fn compare_copies(&mut self) {
        let repos: Vec<Repo> = self
            .found
            .iter()
            .filter_map(|f| {
                let stats = self.stats.get(&f.path)?;
                Some(Repo {
                    found: f.clone(),
                    name: String::new(),
                    ide: None,
                    category: String::new(),
                    stats: Some(Ok(stats.clone())),
                    relation: Relation::GitHub,
                    gh: None,
                    check: None,
                })
            })
            .collect();
        let groups = related::groups(&repos);
        let heads: HashMap<PathBuf, String> =
            self.stats.iter().filter_map(|(p, s)| Some((p.clone(), s.head_sha.clone()?))).collect();
        let mut pairs = Vec::new();
        for group in &groups {
            for (i, a) in group.iter().enumerate() {
                for b in &group[i + 1..] {
                    if let (Some(ha), Some(hb)) = (heads.get(a), heads.get(b)) {
                        pairs.push((a.clone(), b.clone(), ha.clone(), hb.clone()));
                    }
                }
            }
        }
        let known = self.copies.clone();
        let previous = self.copy_results.clone();
        let ev = self.ev.clone();
        self.copies_running = true;
        std::thread::spawn(move || {
            let mut diffs = Vec::new();
            let mut done = HashMap::new();
            for (a, b, ha, hb) in pairs {
                let key = (a.clone(), b.clone());
                let same_heads = known.get(&key) == Some(&(ha.clone(), hb.clone()));
                let cached = previous.iter().find(|d| d.a == a && d.b == b).cloned();
                let diff = match cached {
                    Some(d) if same_heads => d,
                    _ => {
                        let counts = if ha == hb {
                            Some((0, 0))
                        } else {
                            git::compare(&a, &ha, &hb).or_else(|| git::compare(&b, &hb, &ha).map(|(x, y)| (y, x)))
                        };
                        CopyDiff { a: a.clone(), b: b.clone(), counts }
                    }
                };
                done.insert(key, (ha, hb));
                diffs.push(diff);
            }
            let _ = ev.send(Event::Copies(diffs, done));
        });
    }
}

fn remote_minutes(m: u32) -> u64 {
    u64::from(m.max(1)) * 60
}

fn modified(path: &Path) -> Option<SystemTime> {
    std::fs::metadata(path).and_then(|m| m.modified()).ok()
}

fn run_user_repos(gh: &GitHub, max_age: Duration, force: bool, batch_touched_network: &mut bool) -> Event {
    let (list, checked_at, rate_limited_until) = match gh.user_repos(max_age) {
        Ok(fetched) => {
            if !gh.has_token() {
                (Some(Vec::new()), force.then(SystemTime::now), None)
            } else {
                if fetched.origin != Origin::Cache {
                    *batch_touched_network = true;
                }
                let rate_limited_until = match &fetched.origin {
                    Origin::Stale(reason) if reason == "rate limited" => gh.rate().reset,
                    _ => None,
                };
                (Some(fetched.value), Some(fetched.fetched_at), rate_limited_until)
            }
        }
        Err(Error::RateLimited { reset }) => (None, None, Some(reset)),
        Err(_) => (None, None, None),
    };
    Event::GhListDone { list, checked_at, rate_limited_until, rate: Some(gh.rate()) }
}

/// The GitHub thread: repository queries, account listing, and membership checks,
/// answered from the cache while young. The rate limit is read once a batch that
/// hit the network is through.
fn spawn_github(cache_dir: PathBuf, ev: Sender<Event>, out: Out) -> Sender<GhReq> {
    spawn_github_with(GitHub::new(cache_dir), ev, out)
}

fn spawn_github_with(gh: GitHub, ev: Sender<Event>, out: Out) -> Sender<GhReq> {
    let (tx, rx) = mpsc::channel::<GhReq>();
    std::thread::Builder::new()
        .name("repo-github".into())
        .spawn(move || {
            let mut token_at: Option<Instant> = None;
            let mut pending: VecDeque<GhReq> = VecDeque::new();
            let mut batch_touched_network = false;
            loop {
                if pending.is_empty() {
                    match rx.recv() {
                        Ok(req) => pending.push_back(req),
                        Err(_) => return,
                    }
                }
                pending.extend(rx.try_iter());
                let Some(req) = pending.pop_front() else { continue };
                match req {
                    GhReq::Repo(slug) => {
                        if token_at.is_none_or(|t| t.elapsed() >= MEMBERSHIPS_EVERY) {
                            gh.refresh_token();
                            token_at = Some(Instant::now());
                        }
                        if let Ok(fetched) = gh.repo(&slug, GITHUB_MAX_AGE) {
                            if fetched.origin != Origin::Cache {
                                batch_touched_network = true;
                            }
                            out.send(Msg::GitHub(slug.to_lowercase(), fetched.value));
                        }
                    }
                    GhReq::List { force } => {
                        if force {
                            gh.refresh_token();
                            token_at = Some(Instant::now());
                            if let Ok(mc) = gh.org_memberships(Duration::ZERO)
                                && gh.has_token()
                                && mc.origin != Origin::Cache
                            {
                                batch_touched_network = true;
                            }
                        } else if token_at.is_none_or(|t| t.elapsed() >= MEMBERSHIPS_EVERY) {
                            gh.refresh_token();
                            token_at = Some(Instant::now());
                        }
                        let max_age = if force { Duration::ZERO } else { GITHUB_LIST_EVERY };
                        let done = run_user_repos(&gh, max_age, force, &mut batch_touched_network);
                        if ev.send(done).is_err() {
                            return;
                        }
                    }
                    GhReq::Memberships { seed } => {
                        gh.refresh_token();
                        token_at = Some(Instant::now());
                        let max_age = if seed { MEMBERSHIPS_EVERY } else { Duration::ZERO };
                        match gh.org_memberships(max_age) {
                            Ok(mc) => {
                                if gh.has_token() && mc.origin != Origin::Cache {
                                    batch_touched_network = true;
                                }
                                if mc.changed {
                                    if ev.send(Event::GhListStarted).is_err() {
                                        return;
                                    }
                                    let done = run_user_repos(&gh, Duration::ZERO, false, &mut batch_touched_network);
                                    if ev.send(done).is_err() {
                                        return;
                                    }
                                } else if matches!(&mc.origin, Origin::Stale(reason) if reason == "rate limited")
                                    && ev
                                        .send(Event::GhRateLimited { reset: gh.rate().reset, rate: gh.rate() })
                                        .is_err()
                                {
                                    return;
                                }
                            }
                            Err(Error::RateLimited { reset }) => {
                                if ev.send(Event::GhRateLimited { reset: Some(reset), rate: gh.rate() }).is_err() {
                                    return;
                                }
                            }
                            Err(_) => {}
                        }
                    }
                }
                pending.extend(rx.try_iter());
                if pending.is_empty() && batch_touched_network {
                    gh.refresh_limit();
                    out.send(Msg::Rate(gh.rate()));
                    batch_touched_network = false;
                }
            }
        })
        .expect("github thread");
    tx
}

#[cfg(test)]
mod tests {
    use super::*;

    fn coordinator(config: Config, file: PathBuf) -> (Coordinator, Receiver<Msg>) {
        let (ev, _) = mpsc::channel();
        let (tx, rx) = mpsc::channel();
        let (gh, _) = mpsc::channel();
        let mut coordinator =
            Coordinator::with_queues(ev, Out { tx, notify: Arc::new(|| {}) }, file, Queue::new(), Queue::new(), gh);
        coordinator.config = config;
        (coordinator, rx)
    }

    fn fixture() -> (tempfile::TempDir, PathBuf, Config, Discovery) {
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        for name in ["broken", "broken/nested", "sibling"] {
            std::fs::create_dir_all(root.join(name).join(".git")).unwrap();
        }
        std::fs::write(root.join("broken/work.txt"), "unfinished work").unwrap();
        let file = root.join("config.toml");
        std::fs::write(&file, format!("[[root]]\npath = {:?}\ncategory = 'Test'\n", root.to_str().unwrap())).unwrap();
        let (config, error) = config::load(&file);
        assert_eq!(error, None);
        let discovery = discover::discover(&config);
        assert_eq!(discovery.repos.len(), 3);
        (dir, file, config, discovery)
    }

    #[test]
    fn removal_survives_inflight_discovery_read_remote_and_copy_results() {
        let (_dir, file, config, original) = fixture();
        let removed = file.parent().unwrap().join("broken");
        let sibling = file.parent().unwrap().join("sibling");
        let (mut c, output) = coordinator(config, file.clone());
        c.discovered(original.clone());
        output.try_iter().for_each(drop);
        // A worker already has the removed repository; one more read/check is queued.
        assert_eq!(c.reads.pop().0, removed);
        c.reads.push(removed.clone(), ());
        c.checks.push(removed.clone(), ("origin".into(), "refs/heads/main".into()));
        c.last_check.insert(removed.clone(), Instant::now());
        c.discovering = true;
        c.remove_repo(&file, &removed);
        assert!(c.config.removes_repo(&removed));
        assert_eq!(c.found.len(), 2);
        assert!(c.found.iter().any(|f| f.path == removed.join("nested")));
        assert!(!c.watched.iter().any(|w| w.id == removed));
        assert!(!c.last_check.contains_key(&removed));
        assert_eq!(c.checks.len(), 0);
        assert!(c.discover_again);
        let immediate: Vec<_> = output.try_iter().collect();
        assert!(matches!(immediate.first(), Some(Msg::Config(_, None))));
        assert!(immediate.iter().any(|m| matches!(m, Msg::Discovered(d) if d.repos.len() == 2)));
        c.reads.done(&removed);
        assert!(!c.reads.state.lock().unwrap().queued.contains(&removed));
        c.handle(Event::Read(removed.clone(), Box::new(Err("stale failure".into()))));
        c.handle(Event::Ls(removed.clone(), Ok(None), SystemTime::now()));
        c.handle(Event::Copies(
            vec![CopyDiff { a: removed.clone(), b: sibling.clone(), counts: Some((0, 0)) }],
            HashMap::from([((removed.clone(), sibling), ("a".into(), "b".into()))]),
        ));
        assert!(output.try_iter().all(|m| matches!(m, Msg::Copies(d) if d.is_empty())));
        assert!(c.ls.is_empty());
        assert!(c.copies.is_empty());
        c.discovered(original);
        assert_eq!(c.found.len(), 2);
        assert!(c.discovering, "the requested fresh scan must follow the old result");
        let loaded = config::load(&file).0;
        c.discovered(discover::discover(&loaded));
        assert_eq!(c.found.len(), 2);
        assert!(
            output.try_iter().all(|m| !matches!(m, Msg::Discovered(d) if d.repos.iter().any(|f| f.path == removed)))
        );
        assert_eq!(std::fs::read_to_string(removed.join("work.txt")).unwrap(), "unfinished work");
        assert!(removed.join(".git").is_dir());
    }

    #[test]
    fn failed_removal_keeps_repository_visible_and_reports_error() {
        let (_dir, file, config, discovery) = fixture();
        let removed = file.parent().unwrap().join("broken");
        let (mut c, output) = coordinator(config, file.clone());
        c.discovered(discovery);
        output.try_iter().for_each(drop);
        std::fs::write(&file, "invalid = [").unwrap();
        let before = c.found.clone();
        c.remove_repo(&file, &removed);
        assert_eq!(c.found, before);
        assert!(!c.config.removes_repo(&removed));
        assert!(c.watched.iter().any(|w| w.id == removed));
        let messages: Vec<_> = output.try_iter().collect();
        assert_eq!(messages.len(), 1);
        assert!(matches!(&messages[0], Msg::Config(_, Some(error)) if error.contains("could not remove repository")));
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "invalid = [");
    }

    #[test]
    fn removal_does_not_adopt_external_root_edits_before_the_normal_reload() {
        let (_dir, file, mut config, _) = fixture();
        let removed = file.parent().unwrap().join("broken");
        let mut missing = config.roots[0].clone();
        missing.path = file.parent().unwrap().join("missing");
        config.roots.insert(0, missing);
        config.skip_names = vec!["old-skip".into()];
        let original = discover::discover(&config);
        assert!(original.repos.iter().all(|f| f.root == 1));
        let (mut c, output) = coordinator(config.clone(), file.clone());
        c.config_stamp = Some(SystemTime::UNIX_EPOCH);
        c.discovered(original);
        output.try_iter().for_each(drop);
        // The disk now has one root, so adopting it would invalidate root 1.
        let text = std::fs::read_to_string(&file).unwrap();
        std::fs::write(&file, format!("skip_names = ['new-skip']\nremote_check_minutes = 19\n{text}")).unwrap();
        c.remove_repo(&file, &removed);
        assert_eq!(c.config.roots, config.roots);
        assert_eq!(c.config.skip_names, ["old-skip"]);
        assert_eq!(c.config.remote_check_minutes, config.remote_check_minutes);
        assert_eq!(c.config_stamp, Some(SystemTime::UNIX_EPOCH));
        assert_ne!(c.config_stamp, modified(&file), "the normal poll must still detect the external edit");
        for found in &c.found {
            assert_eq!(discover::category(found, &c.config, None), "Test");
        }
        assert!(c.config.removes_repo(&removed));
        let disk = config::load(&file).0;
        assert_eq!(disk.roots.len(), 1);
        assert_eq!(disk.skip_names, ["new-skip"]);
        assert_eq!(disk.remote_check_minutes, 19);
        assert!(disk.removes_repo(&removed));
        let mut ui_config = config;
        for message in output.try_iter() {
            match message {
                Msg::Config(config, None) => ui_config = *config,
                Msg::Discovered(discovery) => {
                    for found in discovery.repos {
                        assert_eq!(discover::category(&found, &ui_config, None), "Test");
                    }
                }
                _ => {}
            }
        }
    }

    #[test]
    fn unknown_repository_cannot_change_settings() {
        let (_dir, file, config, discovery) = fixture();
        let (mut c, output) = coordinator(config, file.clone());
        c.discovered(discovery);
        output.try_iter().for_each(drop);
        let before = std::fs::read_to_string(&file).unwrap();
        c.remove_repo(&file, &file.parent().unwrap().join("unknown"));
        assert_eq!(std::fs::read_to_string(&file).unwrap(), before);
        assert!(output.try_recv().is_err());
    }

    #[test]
    fn recording_engine_captures_commands() {
        let (engine, _rx, cmds) = Engine::recording();
        engine.send(Cmd::Rescan);
        engine.send(Cmd::CheckRemotes(None));
        assert_eq!(cmds.try_recv().unwrap(), Cmd::Rescan);
        assert_eq!(cmds.try_recv().unwrap(), Cmd::CheckRemotes(None));
    }

    #[test]
    fn rescan_reloads_changed_config_and_restarts_watcher_before_discover() {
        let (_dir, file, config, _) = fixture();
        let extra_dir = tempfile::tempdir().unwrap();
        let extra_root = std::fs::canonicalize(extra_dir.path()).unwrap();
        let added_repo = extra_root.join("fresh-root-repo");
        std::fs::create_dir_all(added_repo.join(".git")).unwrap();

        let (ev, ev_rx) = mpsc::channel();
        let (tx, output) = mpsc::channel();
        let (gh, _gh_rx) = mpsc::channel();
        let mut c =
            Coordinator::with_queues(ev, Out { tx, notify: Arc::new(|| {}) }, file.clone(), Queue::new(), Queue::new(), gh);
        c.config = config;
        c.config_stamp = modified(&file);

        // Edit config.toml to add the second root and force a distinct mtime.
        let mut text = std::fs::read_to_string(&file).unwrap();
        text.push_str(&format!("\n[[root]]\npath = {:?}\ncategory = 'Added'\n", extra_root.to_str().unwrap()));
        std::fs::write(&file, &text).unwrap();
        if modified(&file) == c.config_stamp {
            c.config_stamp = Some(SystemTime::UNIX_EPOCH);
        }

        c.handle(Event::Cmd(Cmd::Rescan));
        assert_eq!(c.config.roots.len(), 2);
        assert_eq!(c.config_stamp, modified(&file));

        let messages: Vec<_> = output.try_iter().collect();
        assert!(messages.iter().any(|m| matches!(m, Msg::Config(cfg, None) if cfg.roots.len() == 2)));
        assert!(messages.iter().any(|m| matches!(m, Msg::Watching(_))));

        // The spawned discovery pass uses the newly reloaded config.
        let Event::Discovered(discovery) = ev_rx.recv_timeout(Duration::from_secs(5)).expect("discovery event") else {
            panic!("expected Event::Discovered");
        };
        assert!(discovery.repos.iter().any(|f| f.path == added_repo));
    }

    #[test]
    fn github_list_is_requested_at_most_once_per_5_minutes() {
        let (_dir, file, config, _) = fixture();
        let (ev, _) = mpsc::channel();
        let (tx, _) = mpsc::channel();
        let (gh_tx, gh_rx) = mpsc::channel();
        let mut c = Coordinator::with_queues(ev, Out { tx, notify: Arc::new(|| {}) }, file, Queue::new(), Queue::new(), gh_tx);
        c.config = config;

        c.request_github_list(false);
        assert_eq!(gh_rx.try_recv().ok(), Some(GhReq::List { force: false }));

        // Calling again immediately is throttled by the 5-minute window.
        c.request_github_list(false);
        assert!(gh_rx.try_recv().is_err());

        // Manual refresh (force = true) ignores the 5-minute throttle.
        c.request_github_list(true);
        assert_eq!(gh_rx.try_recv().ok(), Some(GhReq::List { force: true }));
    }

    const USER_REPOS_SINGLE: &str = include_str!("../../tests/fixtures/github/user_repos_single.json");
    const USER_REPOS_SHRUNK: &str = include_str!("../../tests/fixtures/github/user_repos_shrunk.json");
    const ORGS_TWO: &str = include_str!("../../tests/fixtures/github/org_memberships_two.json");
    const ORGS_ONE: &str = include_str!("../../tests/fixtures/github/org_memberships_one.json");
    const RATE_LIMITED_403: &str = include_str!("../../tests/fixtures/github/rate_limited_403.json");

    const ETAG_L1: &str = "W/\"engine-list-1\"";
    const ETAG_L2: &str = "W/\"engine-list-2\"";
    const ETAG_M1: &str = "W/\"engine-orgs-1\"";
    const ETAG_M2: &str = "W/\"engine-orgs-2\"";

    use super::super::github::{RawResponse, Transport};

    type Seen = Vec<(String, Option<String>)>;

    #[derive(Clone, Default)]
    struct TestTransport {
        script: Arc<Mutex<VecDeque<Result<RawResponse, String>>>>,
        seen: Arc<(Mutex<Seen>, Condvar)>,
    }

    impl TestTransport {
        fn push(&self, resp: Result<RawResponse, String>) -> &Self {
            self.script.lock().unwrap().push_back(resp);
            self
        }

        fn requests(&self) -> Seen {
            self.seen.0.lock().unwrap().clone()
        }

        fn wait_requests(&self, count: usize) {
            let (lock, cv) = &*self.seen;
            let mut seen = lock.lock().unwrap();
            let deadline = Instant::now() + Duration::from_secs(5);
            while seen.len() < count {
                let left = deadline.saturating_duration_since(Instant::now());
                assert!(!left.is_zero(), "timed out waiting for {count} requests (got {})", seen.len());
                let (guard, _) = cv.wait_timeout(seen, left).unwrap();
                seen = guard;
            }
        }
    }

    impl Transport for TestTransport {
        fn get(&self, url: &str, etag: Option<&str>, _token: Option<&str>) -> Result<RawResponse, String> {
            if url.ends_with("/rate_limit") {
                return Err("rate_limit skipped in unit test".into());
            }
            let next = self.script.lock().unwrap().pop_front().expect("unscripted request");
            let (lock, cv) = &*self.seen;
            lock.lock().unwrap().push((url.to_owned(), etag.map(str::to_owned)));
            cv.notify_all();
            next
        }
    }

    fn gh_resp(status: u16, etag: Option<&str>, body: &str, remaining: u32, reset: u64) -> RawResponse {
        RawResponse {
            status,
            etag: etag.map(str::to_owned),
            remaining: Some(remaining),
            limit: Some(5000),
            reset: Some(reset),
            retry_after: None,
            body: body.to_owned(),
        }
    }

    fn future_unix_secs(offset: u64) -> u64 {
        SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).unwrap().as_secs() + offset
    }

    fn gh_coordinator(
        config: Config,
        file: PathBuf,
        cache_dir: PathBuf,
        fake: &TestTransport,
        token_source: fn() -> Option<String>,
    ) -> (Coordinator, Receiver<Event>, Receiver<Msg>) {
        let (ev_tx, ev_rx) = mpsc::channel();
        let (msg_tx, msg_rx) = mpsc::channel();
        let out = Out { tx: msg_tx, notify: Arc::new(|| {}) };
        let mut gh = GitHub::with_transport(cache_dir, Box::new(fake.clone()));
        gh.set_token_source(token_source);
        let gh_tx = spawn_github_with(gh, ev_tx.clone(), out.clone());
        let mut c = Coordinator::with_queues(ev_tx, out, file.clone(), Queue::new(), Queue::new(), gh_tx);
        c.config = config;
        c.config_stamp = modified(&file);
        (c, ev_rx, msg_rx)
    }

    #[test]
    fn membership_change_triggers_immediate_full_refresh() {
        let (_dir, file, config, _) = fixture();
        let cache = tempfile::tempdir().unwrap();
        let fake = TestTransport::default();
        let reset = future_unix_secs(3600);

        // Initial list with northstar-labs + cobalt-systems repos, then initial 2-org membership seed.
        let initial_list = r#"[
            {"id":900101,"name":"Sextant-Core","full_name":"Northstar-Labs/Sextant-Core","private":true,"owner":{"login":"Northstar-Labs"},"html_url":"https://github.com/Northstar-Labs/Sextant-Core","default_branch":"main","visibility":"private","pushed_at":"2026-11-18T10:31:40Z"},
            {"id":900102,"name":"orbit-scheduler","full_name":"northstar-labs/orbit-scheduler","private":false,"owner":{"login":"northstar-labs"},"html_url":"https://github.com/northstar-labs/orbit-scheduler","default_branch":"trunk","visibility":"public","pushed_at":"2026-11-17T08:15:00Z"},
            {"id":901102,"name":"kestrel-proto","full_name":"cobalt-systems/kestrel-proto","private":true,"owner":{"login":"cobalt-systems"},"html_url":"https://github.com/cobalt-systems/kestrel-proto","default_branch":"trunk","visibility":"internal","pushed_at":"2026-11-10T09:30:00Z"}
        ]"#;
        fake.push(Ok(gh_resp(200, Some(ETAG_L1), initial_list, 4999, reset)))
            .push(Ok(gh_resp(200, Some(ETAG_M1), ORGS_TWO, 4998, reset)));

        let (mut c, ev_rx, msg_rx) =
            gh_coordinator(config, file, cache.path().to_path_buf(), &fake, || Some("gho_test".into()));

        // Seed initial list and memberships so user_repos.json is fresh (< 5 minutes old).
        c.request_github_list(false);
        c.report_refreshing();
        let _ = c.gh_tx.send(GhReq::Memberships { seed: true });
        let ev = ev_rx.recv_timeout(Duration::from_secs(5)).expect("initial GhListDone");
        assert!(matches!(ev, Event::GhListDone { .. }));
        c.handle(ev);
        fake.wait_requests(2);
        msg_rx.try_iter().for_each(drop);

        // 2-minute membership check returning 304 sends ETAG_M1 and makes NO /user/repos request.
        fake.push(Ok(gh_resp(304, None, "", 4997, reset)));
        c.next_github_memberships = Instant::now() - Duration::from_secs(1);
        c.tick();
        fake.wait_requests(3);

        // 2-minute membership check returning 200 (cobalt-systems removed) triggers immediate /user/repos refresh.
        fake.push(Ok(gh_resp(200, Some(ETAG_M2), ORGS_ONE, 4996, reset)))
            .push(Ok(gh_resp(200, Some(ETAG_L2), USER_REPOS_SHRUNK, 4995, reset)));
        c.next_github_memberships = Instant::now() - Duration::from_secs(1);
        c.tick();

        let started = ev_rx.recv_timeout(Duration::from_secs(5)).expect("GhListStarted");
        assert!(matches!(started, Event::GhListStarted));
        c.handle(started);

        let done = ev_rx.recv_timeout(Duration::from_secs(5)).expect("GhListDone");
        assert!(matches!(done, Event::GhListDone { .. }));
        c.handle(done);

        let reqs = fake.requests();
        assert_eq!(reqs.len(), 5, "unexpected requests: {reqs:?}");
        assert_eq!(reqs[2], ("https://api.github.com/user/memberships/orgs?state=active".into(), Some(ETAG_M1.into())));
        assert_eq!(reqs[3], ("https://api.github.com/user/memberships/orgs?state=active".into(), Some(ETAG_M1.into())));
        assert_eq!(
            reqs[4],
            (
                "https://api.github.com/user/repos?affiliation=owner,organization_member&per_page=100&page=1".into(),
                Some(ETAG_L1.into()),
            )
        );

        let msgs: Vec<Msg> = msg_rx.try_iter().collect();
        let pos_start = msgs.iter().position(|m| matches!(m, Msg::Refreshing(true))).expect("Refreshing(true)");
        let pos_list = msgs
            .iter()
            .position(|m| {
                matches!(
                    m,
                    Msg::GitHubList(list)
                        if list.len() == 2 && !list.iter().any(|r| r.full_name.contains("cobalt-systems"))
                )
            })
            .expect("shrunk GitHubList");
        let pos_checked = msgs
            .iter()
            .position(|m| matches!(m, Msg::ListChecked { at: Some(_), rate_limited_until: None }))
            .expect("ListChecked");
        let pos_end = msgs.iter().rposition(|m| matches!(m, Msg::Refreshing(false))).expect("Refreshing(false)");
        assert!(pos_start < pos_list && pos_list < pos_checked && pos_checked < pos_end, "msgs: {msgs:?}");
    }

    #[test]
    fn manual_refresh_bypasses_cache_age_scans_local_and_reports_rate_limit() {
        use super::super::state::State;

        let (_dir, file, config, _) = fixture();
        let cache = tempfile::tempdir().unwrap();
        let fake = TestTransport::default();
        let reset = future_unix_secs(1800);

        // Seed fresh caches (0s old).
        fake.push(Ok(gh_resp(200, Some(ETAG_L1), USER_REPOS_SINGLE, 4999, reset)))
            .push(Ok(gh_resp(200, Some(ETAG_M1), ORGS_TWO, 4998, reset)));

        let (mut c, ev_rx, msg_rx) =
            gh_coordinator(config.clone(), file.clone(), cache.path().to_path_buf(), &fake, || Some("gho_tok".into()));
        c.request_github_list(false);
        c.report_refreshing();
        let _ = c.gh_tx.send(GhReq::Memberships { seed: true });
        let init_done = ev_rx.recv_timeout(Duration::from_secs(5)).expect("initial list done");
        c.handle(init_done);
        fake.wait_requests(2);
        msg_rx.try_iter().for_each(drop);

        // Immediately send Cmd::Refresh at age 0s: sends If-None-Match, runs discover(), emits Refreshing + ListChecked.
        fake.push(Ok(gh_resp(304, None, "", 4997, reset))).push(Ok(gh_resp(304, None, "", 4996, reset)));
        c.handle(Event::Cmd(Cmd::Refresh));
        assert_eq!(msg_rx.try_recv().ok(), Some(Msg::Refreshing(true)));

        let mut saw_discovered = false;
        let mut saw_list_done = false;
        while !(saw_discovered && saw_list_done) {
            let ev = ev_rx.recv_timeout(Duration::from_secs(5)).expect("refresh event");
            match ev {
                Event::Discovered(_) => saw_discovered = true,
                Event::GhListDone { .. } => saw_list_done = true,
                _ => {}
            }
            c.handle(ev);
        }

        let reqs = fake.requests();
        assert_eq!(reqs.len(), 4);
        assert_eq!(reqs[2], ("https://api.github.com/user/memberships/orgs?state=active".into(), Some(ETAG_M1.into())));
        assert_eq!(
            reqs[3],
            (
                "https://api.github.com/user/repos?affiliation=owner,organization_member&per_page=100&page=1".into(),
                Some(ETAG_L1.into()),
            )
        );
        let msgs: Vec<Msg> = msg_rx.try_iter().collect();
        assert!(msgs.iter().any(|m| matches!(m, Msg::Discovered(d) if d.repos.len() == 3)));
        assert!(msgs.iter().any(|m| matches!(m, Msg::ListChecked { at: Some(_), rate_limited_until: None })));
        assert_eq!(msgs.last(), Some(&Msg::Refreshing(false)));

        // Under a 403 rate limit, manual Refresh reports rate_limited_until.
        let limit_reset = future_unix_secs(2400);
        fake.push(Ok(gh_resp(304, None, "", 4995, limit_reset)))
            .push(Ok(gh_resp(403, None, RATE_LIMITED_403, 0, limit_reset)));
        c.handle(Event::Cmd(Cmd::Refresh));
        let mut saw_discovered = false;
        let mut saw_list_done = false;
        while !(saw_discovered && saw_list_done) {
            let ev = ev_rx.recv_timeout(Duration::from_secs(5)).expect("rate-limited refresh event");
            match ev {
                Event::Discovered(_) => saw_discovered = true,
                Event::GhListDone { .. } => saw_list_done = true,
                _ => {}
            }
            c.handle(ev);
        }
        let mut state = State::new();
        let rate_msgs: Vec<Msg> = msg_rx.try_iter().collect();
        assert!(rate_msgs.iter().any(|m| {
            matches!(
                m,
                Msg::ListChecked { rate_limited_until: Some(t), .. }
                    if *t == SystemTime::UNIX_EPOCH + Duration::from_secs(limit_reset)
            )
        }));
        for m in rate_msgs {
            state.apply(m);
        }
        assert!(!state.refreshing);
        assert_eq!(
            state.rate_limit_reset_at(SystemTime::now()),
            Some(SystemTime::UNIX_EPOCH + Duration::from_secs(limit_reset)),
        );

        // Signed-out Refresh performs local discovery and sets checked_at with zero network requests.
        let anon_cache = tempfile::tempdir().unwrap();
        let anon_fake = TestTransport::default();
        let (mut c_anon, ev_rx_anon, msg_rx_anon) =
            gh_coordinator(config, file, anon_cache.path().to_path_buf(), &anon_fake, || None);
        c_anon.handle(Event::Cmd(Cmd::Refresh));
        let mut saw_discovered = false;
        let mut saw_list_done = false;
        while !(saw_discovered && saw_list_done) {
            let ev = ev_rx_anon.recv_timeout(Duration::from_secs(5)).expect("anon refresh event");
            match ev {
                Event::Discovered(_) => saw_discovered = true,
                Event::GhListDone { .. } => saw_list_done = true,
                _ => {}
            }
            c_anon.handle(ev);
        }
        assert!(anon_fake.requests().is_empty());
        let anon_msgs: Vec<Msg> = msg_rx_anon.try_iter().collect();
        assert!(anon_msgs.iter().any(|m| matches!(m, Msg::Refreshing(true))));
        assert!(anon_msgs.iter().any(|m| matches!(m, Msg::ListChecked { at: Some(_), rate_limited_until: None })));
        assert_eq!(anon_msgs.last(), Some(&Msg::Refreshing(false)));
    }

    #[test]
    fn deleted_local_repo_disappears_at_full_rescan_without_touching_organize() {
        use std::process::Command;

        use super::super::index::Index;
        use super::super::organize::{self, Folder, Organize};
        use super::super::state::State;

        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let alpha = root.join("alpha");
        let beta = root.join("beta");
        std::fs::create_dir_all(&alpha).unwrap();

        let run_git = |cwd: &Path, args: &[&str]| {
            let status = Command::new("git")
                .current_dir(cwd)
                .args(["-c", "user.name=Test", "-c", "user.email=test-local"])
                .args(args)
                .status()
                .expect("git command");
            assert!(status.success(), "git {args:?} failed in {}", cwd.display());
        };
        run_git(&alpha, &["init", "-q", "-b", "main"]);
        std::fs::write(alpha.join("README.md"), "alpha\n").unwrap();
        run_git(&alpha, &["add", "README.md"]);
        run_git(&alpha, &["commit", "-q", "-m", "initial"]);

        // Clone alpha -> beta so both repos share a root commit and produce a CopyDiff.
        let status = Command::new("git")
            .args(["clone", "-q", alpha.to_str().unwrap(), beta.to_str().unwrap()])
            .status()
            .expect("git clone");
        assert!(status.success());

        let config_file = root.join("config.toml");
        std::fs::write(&config_file, format!("[[root]]\npath = {:?}\ncategory = 'Test'\n", root.to_str().unwrap()))
            .unwrap();
        let (config, err) = config::load(&config_file);
        assert_eq!(err, None);

        let organize_file = root.join("organize.toml");
        let mut org = Organize::default();
        org.folders.push(Folder {
            name: "Tracked".into(),
            repos: vec![paths::tilde(&alpha), paths::tilde(&beta)],
            ..Folder::default()
        });
        organize::save(&organize_file, &org).unwrap();
        let org_bytes_before = std::fs::read(&organize_file).unwrap();

        let (ev_tx, ev_rx) = mpsc::channel();
        let (msg_tx, msg_rx) = mpsc::channel();
        let (gh_tx, _gh_rx) = mpsc::channel();
        let mut c = Coordinator::with_queues(
            ev_tx,
            Out { tx: msg_tx, notify: Arc::new(|| {}) },
            config_file,
            Queue::new(),
            Queue::new(),
            gh_tx,
        );
        c.config = config.clone();

        let mut state = State::new();
        state.apply(Msg::Config(Box::new(config), None));

        // Initial discovery, reads, and copy comparison.
        c.discover();
        let ev = ev_rx.recv_timeout(Duration::from_secs(5)).expect("initial discover");
        c.handle(ev);
        for p in [&alpha, &beta] {
            let stats = git::read(p);
            c.handle(Event::Read(p.clone(), Box::new(stats)));
        }
        c.compare_copies();
        let copies_ev = ev_rx.recv_timeout(Duration::from_secs(5)).expect("initial copies");
        c.handle(copies_ev);

        for m in msg_rx.try_iter() {
            state.apply(m);
        }
        state.settle();
        let index_before = Index::build(&state.repos, &org, SystemTime::UNIX_EPOCH);
        assert_eq!(c.found.len(), 2);
        assert_eq!(state.repos.len(), 2);
        assert_eq!(state.copies.len(), 1);
        assert_eq!(index_before.folder_count(&[0]), 2);

        // Queue pending work for beta to confirm full rescan prunes stale queues as well.
        c.reads.push(beta.clone(), ());
        c.checks.push(beta.clone(), ("origin".into(), "refs/heads/main".into()));

        // Delete beta from disk and trigger the 10-minute next_discover tick.
        std::fs::remove_dir_all(&beta).unwrap();
        c.next_discover = Instant::now() - Duration::from_secs(1);
        c.tick();

        let rescan_ev = ev_rx.recv_timeout(Duration::from_secs(5)).expect("10-min rescan");
        assert!(matches!(rescan_ev, Event::Discovered(_)));
        c.handle(rescan_ev);

        for m in msg_rx.try_iter() {
            state.apply(m);
        }
        state.settle();
        let index_after = Index::build(&state.repos, &org, SystemTime::UNIX_EPOCH);

        assert_eq!(c.found.len(), 1);
        assert_eq!(c.found[0].path, alpha);
        assert!(!c.stats.contains_key(&beta));
        assert!(!c.ls.contains_key(&beta));
        assert!(!c.last_check.contains_key(&beta));
        assert!(c.copies.is_empty());
        assert!(c.copy_results.is_empty());
        assert!(!c.reads.state.lock().unwrap().queued.contains(&beta));
        assert!(!c.checks.state.lock().unwrap().queued.contains(&beta));

        assert_eq!(state.repos.len(), 1);
        assert_eq!(state.repos[0].found.path, alpha);
        assert!(state.copies.is_empty());
        assert_eq!(index_after.folder_count(&[0]), 1);
        assert_eq!(std::fs::read(&organize_file).unwrap(), org_bytes_before);
    }
}
