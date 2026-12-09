//! Background threads, one per source, each on its own interval. They write
//! into one shared snapshot that the caller reads whenever notified.
//!
//! CHECK NOW wakes the sources, but a source checked less than `MIN_GAP` ago
//! is left alone, so a burst of clicks never polls faster than the intervals
//! intend. When a provider reports `SignInNeeded`, its probe pauses until the
//! user initiates `Cmd::SignIn(provider)` and either completes sign-in or
//! triggers a check while sign-in is active.

use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use super::accounts::{self, AccountState};
use super::limits::{self, claude, codex, glm, hosted, mistral, ollama, tui, xiaomi};
use super::model::{Limit, OllamaState, Provider, Status, now};
use super::tools::{self, Agent};
use super::{keychain, paths, pty, zcode};

/// How often the installed tools and their sign-in are looked at again.
pub const AGENTS_EVERY: Duration = Duration::from_secs(600);
/// The shortest gap between two checks of one source, even on CHECK NOW.
pub const MIN_GAP: Duration = Duration::from_secs(30);

/// Blocking handle returned by a [`TerminalLauncher`] that returns once the
/// login command exits or its Terminal window closes.
pub type LoginWaiter = Box<dyn FnOnce() + Send>;

/// Launches a provider's CLI login command (production opens `Terminal.app`;
/// tests inject a mock closure).
pub type TerminalLauncher =
    Arc<dyn Fn(Provider, &Path, &[&str]) -> io::Result<LoginWaiter> + Send + Sync>;

/// Everything the agents engine exposes.
#[derive(Clone, Debug, PartialEq)]
pub struct Shared {
    pub limits: BTreeMap<Provider, Limit>,
    pub ollama: OllamaState,
    pub agents: Vec<Agent>,
    pub agents_at: Option<f64>,
    /// Files a tool left in the probe folder, which should stay empty.
    pub probe_left: Vec<String>,
    pub stored_keys: BTreeSet<Provider>,
    /// The last settings error, such as a Keychain failure.
    pub settings_error: Option<(Provider, String)>,
    pub activity: super::activity::ActivitySnapshot,
}

impl Default for Shared {
    fn default() -> Shared {
        let limits = Provider::ALL
            .into_iter()
            .filter(|p| *p != Provider::Ollama)
            .map(|p| (p, Limit::new(p, Status::Checking, "First check running")))
            .collect();
        Shared {
            limits,
            ollama: OllamaState::checking(),
            agents: Vec::new(),
            agents_at: None,
            probe_left: Vec::new(),
            stored_keys: BTreeSet::new(),
            settings_error: None,
            activity: super::activity::ActivitySnapshot::default(),
        }
    }
}

impl Shared {
    /// The limits in display order, Ollama aside.
    pub fn limit_list(&self) -> Vec<&Limit> {
        self.limits.values().collect()
    }

    pub fn agent(&self, id: &str) -> Option<&Agent> {
        self.agents.iter().find(|a| a.id == id)
    }
}

pub enum Cmd {
    CheckNow,
    SetKey(Provider, String),
    ForgetKey(Provider),
    SignIn(Provider),
    SetWatchedFiles(Vec<PathBuf>),
}

/// Where the engine reads and writes.
#[derive(Clone, Debug)]
pub struct Config {
    pub home: PathBuf,
    pub probe: PathBuf,
}

impl Config {
    pub fn real() -> Config {
        Config { home: paths::home(), probe: paths::probe_dir() }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Wake {
    Normal,
    Immediate,
}

/// Shared probe pause state for providers that reported `SignInNeeded`.
#[derive(Default)]
struct PauseState {
    paused_signed_out: BTreeSet<Provider>,
    sign_in_active: BTreeSet<Provider>,
    force_immediate: BTreeSet<Provider>,
    sign_in_gen: BTreeMap<Provider, u64>,
}

pub struct Engine {
    pub shared: Arc<Mutex<Shared>>,
    tx: Sender<Cmd>,
}

impl Engine {
    /// An engine that runs nothing: callers read `shared` as it is. Useful for
    /// `--demo` mode and tests.
    pub fn fixed(shared: Shared) -> Engine {
        let (tx, _rx) = channel();
        Engine { shared: Arc::new(Mutex::new(shared)), tx }
    }

    /// Start every source. `notify` is called whenever something changed.
    pub fn start(config: Config, notify: impl Fn() + Send + Sync + 'static) -> Engine {
        let shared = Arc::new(Mutex::new(Shared::default()));
        let notify: Arc<dyn Fn() + Send + Sync> = Arc::new(notify);
        let pause = Arc::new(Mutex::new(PauseState::default()));
        let (tx, rx) = channel();
        let keys: BTreeMap<_, _> = keychain::KEY_PROVIDERS
            .iter()
            .map(|&provider| (provider, Arc::new(Mutex::new(keychain::CachedKey::new(provider)))))
            .collect();
        let mut provider_wakers: BTreeMap<Provider, Sender<Wake>> = BTreeMap::new();

        // Installed tools first: the limit checks need to know where they are.
        let found = Arc::new(Mutex::new(None::<Vec<Agent>>));
        let (agents_waker, agents_rx) = channel();
        {
            let (shared, notify, found, probe) = (shared.clone(), notify.clone(), found.clone(), config.probe.clone());
            std::thread::Builder::new()
                .name("agents".into())
                .spawn(move || {
                    every(AGENTS_EVERY, MIN_GAP, agents_rx, || {
                        let _ = pty::probe_folder(&probe);
                        let list = tools::detect(&tools::Env::real_with_probe(probe.clone()));
                        *found.lock().unwrap() = Some(list.clone());
                        let left = pty::probe_folder(&probe).unwrap_or_default();
                        let mut s = shared.lock().unwrap();
                        for limit in list.iter().filter_map(limits::harnesses::setup) {
                            s.limits.insert(limit.provider, limit);
                        }
                        s.agents = list;
                        s.agents_at = Some(now());
                        s.probe_left = left;
                        drop(s);
                        notify();
                    })
                })
                .expect("agents thread");
        }
        let program = {
            let found = found.clone();
            move |id: &str| -> Option<Option<PathBuf>> {
                let guard = found.lock().unwrap();
                let list = guard.as_ref()?;
                Some(list.iter().find(|a| a.id == id && a.installed()).and_then(|a| a.path.clone()))
            }
        };

        // The pseudo-terminal checks, each waiting for the tool list first.
        type Check = Box<dyn Fn(Option<&Path>) -> Limit + Send>;
        let tuis: Vec<(&str, Provider, Duration, Check)> = vec![
            ("claude", Provider::Claude, claude::EVERY, {
                let c = config.clone();
                Box::new(move |p| claude::check(p, &c.home, &c.probe))
            }),
            ("kimi", Provider::Kimi, tui::KIMI_EVERY, {
                let c = config.clone();
                Box::new(move |p| tui::kimi(p, &c.home, &c.probe))
            }),
            ("agy", Provider::Gemini, tui::AGY_EVERY, {
                let c = config.clone();
                Box::new(move |p| tui::gemini(p, &c.home, &c.probe))
            }),
        ];
        for (id, provider, interval, check) in tuis {
            let (w, r) = channel();
            provider_wakers.insert(provider, w);
            let (shared, notify, program, probe, pause) =
                (shared.clone(), notify.clone(), program.clone(), config.probe.clone(), pause.clone());
            std::thread::Builder::new()
                .name(format!("limits-{id}"))
                .spawn(move || {
                    let path = loop {
                        if let Some(p) = program(id) {
                            break p;
                        }
                        std::thread::sleep(Duration::from_millis(200));
                    };
                    let mut path = path;
                    every_provider(provider, interval, MIN_GAP, pause, r, || {
                        if let Some(p) = program(id) {
                            path = p;
                        }
                        let limit = check(path.as_deref());
                        let left = pty::probe_folder(&probe).unwrap_or_default();
                        let signed_out = {
                            let mut s = shared.lock().unwrap();
                            s.limits.insert(provider, limit);
                            s.probe_left = left;
                            is_provider_signed_out(&s, provider)
                        };
                        notify();
                        signed_out
                    })
                })
                .expect("limits thread");
        }

        // Codex, from its session files.
        {
            let (w, r) = channel();
            provider_wakers.insert(Provider::Codex, w);
            let (shared, notify, program, home, pause) =
                (shared.clone(), notify.clone(), program.clone(), config.home.clone(), pause.clone());
            std::thread::Builder::new()
                .name("limits-codex".into())
                .spawn(move || {
                    every_provider(Provider::Codex, codex::EVERY, MIN_GAP, pause, r, || {
                        let installed = program("codex").is_none_or(|p| p.is_some());
                        let limit = codex::check(&home.join(".codex/sessions"), installed);
                        let signed_out = {
                            let mut s = shared.lock().unwrap();
                            s.limits.insert(Provider::Codex, limit);
                            is_provider_signed_out(&s, Provider::Codex)
                        };
                        notify();
                        signed_out
                    })
                })
                .expect("codex thread");
        }

        // Optional API keys stay in worker-private caches, never in Shared.
        for &provider in keychain::KEY_PROVIDERS {
            let (wake, receive) = channel();
            provider_wakers.insert(provider, wake);
            let (shared, notify, home, pause) =
                (shared.clone(), notify.clone(), config.home.clone(), pause.clone());
            let key = keys[&provider].clone();
            std::thread::Builder::new()
                .name(format!("limits-{provider:?}"))
                .spawn(move || {
                    let mut credentials = zcode::Credentials::default();
                    let interval = match provider {
                        Provider::Glm => glm::EVERY,
                        Provider::Mistral => mistral::EVERY,
                        Provider::Xiaomi => xiaomi::EVERY,
                        _ => hosted::EVERY,
                    };
                    every_provider(provider, interval, MIN_GAP, pause, receive, || {
                        let (stored, revision) = {
                            let mut cache = key.lock().unwrap();
                            (cache.read(), cache.revision())
                        };
                        let has_key = stored.as_ref().is_ok_and(|key| key.is_some());
                        let limit = match stored {
                            Err(error) => Limit::new(provider, Status::Setup, error),
                            Ok(key) => match provider {
                                Provider::Glm => glm::check(&home, key.as_deref(), &mut credentials),
                                Provider::Mistral => {
                                    let key = key.or_else(|| mistral::configured_key(&home));
                                    mistral::check(key.as_deref())
                                }
                                Provider::MiniMax | Provider::DeepSeek => {
                                    let key = match key {
                                        Some(key) => Ok(Some(key)),
                                        None => hosted::configured_key(provider),
                                    };
                                    match key {
                                        Ok(key) => hosted::check(provider, key.as_deref()),
                                        Err(error) => Limit::new(provider, Status::Setup, error),
                                    }
                                }
                                Provider::Xiaomi => xiaomi::check(&home, key.as_deref()),
                                _ => unreachable!("only providers with API keys are polled here"),
                            },
                        };
                        // A key saved or removed during the request makes this
                        // response stale. Serialize publication with mutations.
                        let cache = key.lock().unwrap();
                        if cache.revision() != revision {
                            return false;
                        }
                        let signed_out = {
                            let mut s = shared.lock().unwrap();
                            if has_key {
                                s.stored_keys.insert(provider);
                            } else {
                                s.stored_keys.remove(&provider);
                            }
                            s.limits.insert(provider, limit);
                            is_provider_signed_out(&s, provider)
                        };
                        drop(cache);
                        notify();
                        signed_out
                    })
                })
                .expect("provider quota thread");
        }

        // Ollama and free memory.
        let (ollama_waker, ollama_rx) = channel();
        {
            let (shared, notify, program) = (shared.clone(), notify.clone(), program.clone());
            std::thread::Builder::new()
                .name("ollama".into())
                .spawn(move || {
                    let mut shapes = ollama::Shapes::new();
                    let mut tracker = ollama::Tracker::default();
                    every(ollama::EVERY, MIN_GAP, ollama_rx, || {
                        let installed = program("ollama").is_none_or(|p| p.is_some());
                        let mut state = ollama::check(installed, &mut shapes);
                        tracker.observe(&mut state);
                        let mut s = shared.lock().unwrap();
                        if s.ollama != state {
                            s.ollama = state;
                            drop(s);
                            notify();
                        }
                    })
                })
                .expect("ollama thread");
        }

        let launcher: TerminalLauncher = {
            let signin_dir = config.probe.parent().map(|p| p.join("signin")).unwrap_or_else(paths::signin_dir);
            let home = config.home.clone();
            let shared = shared.clone();
            Arc::new(move |provider, cli_path, args| {
                let agent_id = {
                    let s = shared.lock().unwrap();
                    accounts::login_spec(provider, &s.agents).map_or("cli", |spec| spec.agent_id)
                };
                accounts::launch_terminal_login(&signin_dir, &home, agent_id, cli_path, args)
            })
        };

        let activity_env = super::activity::ActivityEnv::real(&config.home, &config.probe);
        let activity_handle =
            super::activity::ActivityTracker::start(activity_env, shared.clone(), notify.clone());

        spawn_command_thread(
            rx,
            shared.clone(),
            notify,
            pause,
            agents_waker,
            Some(ollama_waker),
            Some(activity_handle),
            provider_wakers,
            keys,
            launcher,
        );

        Engine { shared, tx }
    }

    pub fn send(&self, cmd: Cmd) {
        let _ = self.tx.send(cmd);
    }

    pub fn snapshot(&self) -> Shared {
        self.shared.lock().unwrap().clone()
    }
}

fn is_provider_signed_out(shared: &Shared, provider: Provider) -> bool {
    shared.limits.get(&provider).is_some_and(|l| l.status == Status::SignInNeeded)
        || shared.account_state(provider) == AccountState::SignInNeeded
}

#[allow(clippy::too_many_arguments)]
fn spawn_command_thread(
    rx: Receiver<Cmd>,
    shared: Arc<Mutex<Shared>>,
    notify: Arc<dyn Fn() + Send + Sync>,
    pause: Arc<Mutex<PauseState>>,
    agents_waker: Sender<Wake>,
    ollama_waker: Option<Sender<Wake>>,
    activity_handle: Option<super::activity::ActivityHandle>,
    provider_wakers: BTreeMap<Provider, Sender<Wake>>,
    keys: BTreeMap<Provider, Arc<Mutex<keychain::CachedKey>>>,
    launcher: TerminalLauncher,
) {
    std::thread::Builder::new()
        .name("commands".into())
        .spawn(move || {
            for cmd in rx {
                match cmd {
                    Cmd::CheckNow => {
                        let _ = agents_waker.send(Wake::Normal);
                        if let Some(w) = &ollama_waker {
                            let _ = w.send(Wake::Normal);
                        }
                        if let Some(activity) = &activity_handle {
                            activity.refresh_now();
                        }
                        let mut p = pause.lock().unwrap();
                        for (&provider, w) in &provider_wakers {
                            if p.paused_signed_out.contains(&provider) {
                                if p.sign_in_active.contains(&provider) {
                                    p.paused_signed_out.remove(&provider);
                                    p.force_immediate.insert(provider);
                                    let _ = w.send(Wake::Immediate);
                                }
                            } else {
                                let _ = w.send(Wake::Normal);
                            }
                        }
                    }
                    Cmd::SetKey(provider, key) => {
                        let Some(cache) = keys.get(&provider) else { continue };
                        let result = cache.lock().unwrap().store(&key);
                        drop(key);
                        let mut s = shared.lock().unwrap();
                        if result.is_ok() {
                            s.stored_keys.insert(provider);
                            s.limits.insert(
                                provider,
                                Limit::new(provider, Status::Checking, "Checking updated account"),
                            );
                        }
                        s.settings_error = result.err().map(|e| (provider, e));
                        drop(s);
                        if let Some(wake) = provider_wakers.get(&provider) {
                            let mut p = pause.lock().unwrap();
                            p.paused_signed_out.remove(&provider);
                            p.force_immediate.insert(provider);
                            let _ = wake.send(Wake::Immediate);
                        }
                    }
                    Cmd::ForgetKey(provider) => {
                        let Some(cache) = keys.get(&provider) else { continue };
                        let result = cache.lock().unwrap().forget();
                        let mut s = shared.lock().unwrap();
                        if result.is_ok() {
                            s.stored_keys.remove(&provider);
                            s.limits.insert(
                                provider,
                                Limit::new(provider, Status::Checking, "Checking account credentials"),
                            );
                        }
                        s.settings_error = result.err().map(|e| (provider, e));
                        drop(s);
                        if let Some(wake) = provider_wakers.get(&provider) {
                            let mut p = pause.lock().unwrap();
                            p.paused_signed_out.remove(&provider);
                            p.force_immediate.insert(provider);
                            let _ = wake.send(Wake::Immediate);
                        }
                    }
                    Cmd::SignIn(provider) => {
                        let spec_and_path = {
                            let s = shared.lock().unwrap();
                            accounts::login_spec(provider, &s.agents).and_then(|spec| {
                                let path = s.agent(spec.agent_id).and_then(|a| a.path.clone())?;
                                Some((spec, path))
                            })
                        };
                        let Some((spec, cli_path)) = spec_and_path else { continue };

                        {
                            let mut p = pause.lock().unwrap();
                            p.sign_in_active.insert(provider);
                            *p.sign_in_gen.entry(provider).or_insert(0) += 1;
                        }

                        match (launcher)(provider, &cli_path, spec.args) {
                            Ok(wait_closed) => {
                                let pause = pause.clone();
                                let agents_waker = agents_waker.clone();
                                let provider_waker = provider_wakers.get(&provider).cloned();
                                let _ = std::thread::Builder::new()
                                    .name(format!("signin-{provider:?}"))
                                    .spawn(move || {
                                        wait_closed();
                                        {
                                            let mut p = pause.lock().unwrap();
                                            p.paused_signed_out.remove(&provider);
                                            p.sign_in_active.remove(&provider);
                                            p.force_immediate.insert(provider);
                                            *p.sign_in_gen.entry(provider).or_insert(0) += 1;
                                        }
                                        let _ = agents_waker.send(Wake::Immediate);
                                        if let Some(w) = provider_waker {
                                            let _ = w.send(Wake::Immediate);
                                        }
                                    });
                            }
                            Err(_) => {
                                pause.lock().unwrap().sign_in_active.remove(&provider);
                            }
                        }
                    }
                    Cmd::SetWatchedFiles(files) => {
                        shared.lock().unwrap().activity.watched_files = files.clone();
                        if let Some(activity) = &activity_handle {
                            activity.set_watched_files(files);
                        }
                    }
                }
                notify();
            }
        })
        .expect("command thread");
}

/// Run `job` now and then every `interval`, or sooner when woken, but never
/// twice within `min_gap` for normal wake-ups. `Wake::Immediate` bypasses
/// `min_gap`. Ends when the waking side is gone.
fn every(interval: Duration, min_gap: Duration, wake: Receiver<Wake>, mut job: impl FnMut()) {
    loop {
        let started = Instant::now();
        job();
        let mut due = started + interval;
        loop {
            let wait = due.saturating_duration_since(Instant::now());
            match wake.recv_timeout(wait) {
                Ok(w) => {
                    let mut immediate = w == Wake::Immediate;
                    while let Ok(more) = wake.try_recv() {
                        if more == Wake::Immediate {
                            immediate = true;
                        }
                    }
                    if immediate {
                        break;
                    }
                    // A normal wake-up brings the next check forward, but not
                    // closer than min_gap to the last one.
                    due = due.min(started + min_gap.min(interval));
                }
                Err(RecvTimeoutError::Timeout) => break,
                Err(RecvTimeoutError::Disconnected) => return,
            }
            if Instant::now() >= due {
                break;
            }
        }
    }
}

/// Provider probe loop with pause-while-signed-out. `job` returns `true` when
/// the provider is in `SignInNeeded` state and periodic polling must pause.
fn every_provider(
    provider: Provider,
    interval: Duration,
    min_gap: Duration,
    pause: Arc<Mutex<PauseState>>,
    wake: Receiver<Wake>,
    mut job: impl FnMut() -> bool,
) {
    loop {
        if pause.lock().unwrap().paused_signed_out.contains(&provider) {
            match wake.recv() {
                Ok(_) => {
                    while wake.try_recv().is_ok() {}
                    continue;
                }
                Err(_) => return,
            }
        }

        let gen_before = {
            let mut p = pause.lock().unwrap();
            p.force_immediate.remove(&provider);
            p.sign_in_gen.get(&provider).copied().unwrap_or(0)
        };

        let started = Instant::now();
        let signed_out = job();

        let (now_paused, run_again_now) = {
            let mut p = pause.lock().unwrap();
            let gen_after = p.sign_in_gen.get(&provider).copied().unwrap_or(0);
            if signed_out {
                if gen_after == gen_before {
                    p.paused_signed_out.insert(provider);
                    p.sign_in_active.remove(&provider);
                }
            } else {
                p.paused_signed_out.remove(&provider);
                if gen_after == gen_before {
                    p.sign_in_active.remove(&provider);
                }
            }
            (p.paused_signed_out.contains(&provider), p.force_immediate.contains(&provider))
        };

        if now_paused || run_again_now {
            continue;
        }

        let mut due = started + interval;
        loop {
            if pause.lock().unwrap().force_immediate.contains(&provider) {
                break;
            }
            let wait = due.saturating_duration_since(Instant::now());
            match wake.recv_timeout(wait) {
                Ok(w) => {
                    let mut immediate = w == Wake::Immediate;
                    while let Ok(more) = wake.try_recv() {
                        if more == Wake::Immediate {
                            immediate = true;
                        }
                    }
                    if immediate || pause.lock().unwrap().force_immediate.contains(&provider) {
                        break;
                    }
                    due = due.min(started + min_gap.min(interval));
                }
                Err(RecvTimeoutError::Timeout) => break,
                Err(RecvTimeoutError::Disconnected) => return,
            }
            if Instant::now() >= due {
                break;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agents::model::Window;
    use crate::agents::tools::{Kind, SignIn};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    fn wait_until(timeout: Duration, mut pred: impl FnMut() -> bool) -> bool {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if pred() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        pred()
    }

    fn fake_agent(id: &'static str, provider: Provider, path: &str, sign_in: SignIn) -> Agent {
        Agent {
            id,
            name: id,
            kind: Kind::Cli,
            provider: Some(provider),
            path: Some(PathBuf::from(path)),
            target: None,
            version: Some("1.0.0".into()),
            app: None,
            sign_in,
        }
    }

    type AgentsJob = Box<dyn FnMut(&Arc<Mutex<Shared>>) + Send>;
    type ProbeJob = Box<dyn FnMut() -> Limit + Send>;

    fn start_test_engine(
        initial: Shared,
        agents_job: AgentsJob,
        provider: Provider,
        interval: Duration,
        min_gap: Duration,
        mut probe: ProbeJob,
        launcher: TerminalLauncher,
    ) -> Engine {
        let shared = Arc::new(Mutex::new(initial));
        let notify: Arc<dyn Fn() + Send + Sync> = Arc::new(|| {});
        let pause = Arc::new(Mutex::new(PauseState::default()));
        let (tx, rx) = channel();

        let (agents_waker, agents_rx) = channel();
        {
            let shared = shared.clone();
            let mut agents_job = agents_job;
            std::thread::Builder::new()
                .name("test-agents".into())
                .spawn(move || {
                    every(Duration::from_secs(600), min_gap, agents_rx, || {
                        agents_job(&shared);
                    })
                })
                .expect("test agents thread");
        }

        let (provider_waker, provider_rx) = channel();
        let mut provider_wakers = BTreeMap::new();
        provider_wakers.insert(provider, provider_waker);
        {
            let shared = shared.clone();
            let notify = notify.clone();
            let pause = pause.clone();
            std::thread::Builder::new()
                .name("test-provider".into())
                .spawn(move || {
                    every_provider(provider, interval, min_gap, pause, provider_rx, || {
                        let limit = probe();
                        let signed_out = {
                            let mut s = shared.lock().unwrap();
                            s.limits.insert(provider, limit);
                            is_provider_signed_out(&s, provider)
                        };
                        notify();
                        signed_out
                    })
                })
                .expect("test provider thread");
        }

        spawn_command_thread(
            rx,
            shared.clone(),
            notify,
            pause,
            agents_waker,
            None,
            None,
            provider_wakers,
            BTreeMap::new(),
            launcher,
        );

        Engine { shared, tx }
    }

    #[test]
    fn wake_ups_respect_the_minimum_gap() {
        let runs = Arc::new(AtomicUsize::new(0));
        let (tx, rx) = channel();
        let r = runs.clone();
        let t = std::thread::spawn(move || {
            every(Duration::from_millis(300), MIN_GAP, rx, || {
                r.fetch_add(1, Ordering::SeqCst);
            })
        });
        std::thread::sleep(Duration::from_millis(50));
        assert_eq!(runs.load(Ordering::SeqCst), 1);
        // Many wake-ups within the gap bring one early run at most; with the
        // interval shorter than MIN_GAP the interval is the gap.
        for _ in 0..5 {
            tx.send(Wake::Normal).unwrap();
        }
        std::thread::sleep(Duration::from_millis(400));
        assert_eq!(runs.load(Ordering::SeqCst), 2);
        drop(tx);
        t.join().unwrap();
    }

    #[test]
    fn signed_out_probe_pauses_until_sign_in_and_resumes_after_login() {
        let probe_runs = Arc::new(AtomicUsize::new(0));
        let agents_runs = Arc::new(AtomicUsize::new(0));
        let signed_in = Arc::new(AtomicBool::new(false));
        let launched = Arc::new(Mutex::new(Vec::<(Provider, PathBuf, Vec<String>)>::new()));

        let initial = Shared {
            agents: vec![fake_agent("claude", Provider::Claude, "/fake/bin/claude", SignIn::SignedOut)],
            ..Shared::default()
        };

        let (close_tx, close_rx) = channel::<()>();
        let close_rx = Arc::new(Mutex::new(Some(close_rx)));

        let launcher: TerminalLauncher = {
            let launched = launched.clone();
            let signed_in = signed_in.clone();
            let close_rx = close_rx.clone();
            Arc::new(move |provider, cli_path, args| {
                launched.lock().unwrap().push((
                    provider,
                    cli_path.to_path_buf(),
                    args.iter().map(|s| (*s).to_owned()).collect(),
                ));
                let signed_in = signed_in.clone();
                let rx = close_rx.lock().unwrap().take().expect("single launch");
                Ok(Box::new(move || {
                    let _ = rx.recv();
                    signed_in.store(true, Ordering::SeqCst);
                }))
            })
        };

        let engine = start_test_engine(
            initial,
            {
                let agents_runs = agents_runs.clone();
                let signed_in = signed_in.clone();
                Box::new(move |shared| {
                    agents_runs.fetch_add(1, Ordering::SeqCst);
                    let state = if signed_in.load(Ordering::SeqCst) {
                        SignIn::SignedIn("Max".into())
                    } else {
                        SignIn::SignedOut
                    };
                    let mut s = shared.lock().unwrap();
                    s.agents = vec![fake_agent("claude", Provider::Claude, "/fake/bin/claude", state)];
                    s.agents_at = Some(now());
                })
            },
            Provider::Claude,
            Duration::from_millis(50),
            MIN_GAP,
            {
                let probe_runs = probe_runs.clone();
                let signed_in = signed_in.clone();
                Box::new(move || {
                    probe_runs.fetch_add(1, Ordering::SeqCst);
                    if signed_in.load(Ordering::SeqCst) {
                        Limit::ok(
                            Provider::Claude,
                            "Claude Max",
                            "From /usage",
                            vec![Window::new("5-hour", 10.0, None)],
                        )
                    } else {
                        Limit::new(Provider::Claude, Status::SignInNeeded, "Sign in needed")
                    }
                })
            },
            launcher,
        );

        // First probe runs once and pauses on SignInNeeded.
        assert!(wait_until(Duration::from_secs(2), || probe_runs.load(Ordering::SeqCst) == 1));
        assert!(wait_until(Duration::from_secs(2), || {
            engine.snapshot().account_state(Provider::Claude) == AccountState::SignInNeeded
        }));

        // Stays paused across multiple poll intervals (50ms each).
        std::thread::sleep(Duration::from_millis(250));
        assert_eq!(probe_runs.load(Ordering::SeqCst), 1, "paused provider must not poll on timer ticks");

        // Ordinary CheckNow must not wake a paused SignInNeeded provider.
        engine.send(Cmd::CheckNow);
        std::thread::sleep(Duration::from_millis(180));
        assert_eq!(probe_runs.load(Ordering::SeqCst), 1, "CheckNow must not wake paused provider");

        let agents_before = agents_runs.load(Ordering::SeqCst);

        // Trigger SignIn and verify launcher received exact CLI path and login args.
        engine.send(Cmd::SignIn(Provider::Claude));
        assert!(wait_until(Duration::from_secs(2), || !launched.lock().unwrap().is_empty()));
        assert_eq!(
            *launched.lock().unwrap(),
            vec![(
                Provider::Claude,
                PathBuf::from("/fake/bin/claude"),
                vec!["auth".to_owned(), "login".to_owned()],
            )]
        );

        // Complete the Terminal session after flipping to signed-in.
        close_tx.send(()).unwrap();

        // Post-close check runs immediately, updates Shared to Ok/SignedIn, wakes agents, and resumes polling.
        assert!(wait_until(Duration::from_secs(2), || {
            let s = engine.snapshot();
            s.limits.get(&Provider::Claude).is_some_and(|l| l.status == Status::Ok)
                && s.account_state(Provider::Claude) == AccountState::SignedIn
        }));
        assert!(wait_until(Duration::from_secs(2), || agents_runs.load(Ordering::SeqCst) > agents_before));
        assert!(
            wait_until(Duration::from_secs(2), || probe_runs.load(Ordering::SeqCst) >= 4),
            "periodic polling must resume once signed in"
        );
    }

    #[test]
    fn signed_out_probe_repauses_if_terminal_closes_without_sign_in() {
        let probe_runs = Arc::new(AtomicUsize::new(0));
        let initial = Shared {
            agents: vec![fake_agent("kimi", Provider::Kimi, "/fake/bin/kimi", SignIn::SignedOut)],
            ..Shared::default()
        };

        let launcher: TerminalLauncher = Arc::new(|_provider, _cli_path, _args| {
            // Terminal closes immediately without signing in.
            Ok(Box::new(|| {}))
        });

        let engine = start_test_engine(
            initial,
            Box::new(|_| {}),
            Provider::Kimi,
            Duration::from_millis(50),
            MIN_GAP,
            {
                let probe_runs = probe_runs.clone();
                Box::new(move || {
                    probe_runs.fetch_add(1, Ordering::SeqCst);
                    Limit::new(Provider::Kimi, Status::SignInNeeded, "Sign in needed")
                })
            },
            launcher,
        );

        assert!(wait_until(Duration::from_secs(2), || probe_runs.load(Ordering::SeqCst) == 1));
        std::thread::sleep(Duration::from_millis(180));
        assert_eq!(probe_runs.load(Ordering::SeqCst), 1);

        // SignIn closes while still signed out -> runs one post-close check, then re-pauses.
        engine.send(Cmd::SignIn(Provider::Kimi));
        assert!(wait_until(Duration::from_secs(2), || probe_runs.load(Ordering::SeqCst) == 2));

        std::thread::sleep(Duration::from_millis(250));
        assert_eq!(probe_runs.load(Ordering::SeqCst), 2, "must re-pause when still signed out");

        engine.send(Cmd::CheckNow);
        std::thread::sleep(Duration::from_millis(150));
        assert_eq!(probe_runs.load(Ordering::SeqCst), 2, "must remain paused on CheckNow after re-pause");
    }

    #[test]
    fn post_login_check_bypasses_min_gap_and_long_interval() {
        let probe_runs = Arc::new(AtomicUsize::new(0));
        let signed_in = Arc::new(AtomicBool::new(false));
        let initial = Shared {
            agents: vec![fake_agent("agy", Provider::Gemini, "/fake/bin/agy", SignIn::SignedOut)],
            ..Shared::default()
        };

        let launcher: TerminalLauncher = {
            let signed_in = signed_in.clone();
            Arc::new(move |provider, cli_path, args| {
                assert_eq!(provider, Provider::Gemini);
                assert_eq!(cli_path, Path::new("/fake/bin/agy"));
                assert_eq!(args, &["acp", "--login"]);
                let signed_in = signed_in.clone();
                Ok(Box::new(move || {
                    signed_in.store(true, Ordering::SeqCst);
                }))
            })
        };

        let engine = start_test_engine(
            initial,
            Box::new(|_| {}),
            Provider::Gemini,
            Duration::from_secs(120),
            MIN_GAP,
            {
                let probe_runs = probe_runs.clone();
                let signed_in = signed_in.clone();
                Box::new(move || {
                    probe_runs.fetch_add(1, Ordering::SeqCst);
                    if signed_in.load(Ordering::SeqCst) {
                        Limit::ok(Provider::Gemini, "Google AI Pro", "From /usage", vec![])
                    } else {
                        Limit::new(Provider::Gemini, Status::SignInNeeded, "Sign in needed")
                    }
                })
            },
            launcher,
        );

        assert!(wait_until(Duration::from_secs(2), || probe_runs.load(Ordering::SeqCst) == 1));
        let start = Instant::now();
        engine.send(Cmd::SignIn(Provider::Gemini));
        assert!(wait_until(Duration::from_secs(2), || {
            probe_runs.load(Ordering::SeqCst) == 2
                && engine.snapshot().account_state(Provider::Gemini) == AccountState::SignedIn
        }));
        assert!(start.elapsed() < Duration::from_secs(5), "post-login check must bypass 30s MIN_GAP");
    }

    #[test]
    fn manual_check_now_unpauses_while_sign_in_is_active() {
        let probe_runs = Arc::new(AtomicUsize::new(0));
        let signed_in = Arc::new(AtomicBool::new(false));
        let initial = Shared {
            agents: vec![fake_agent("claude", Provider::Claude, "/fake/bin/claude", SignIn::SignedOut)],
            ..Shared::default()
        };

        let (release_tx, release_rx) = channel::<()>();
        let release_rx = Arc::new(Mutex::new(Some(release_rx)));
        let launched = Arc::new(AtomicBool::new(false));

        let launcher: TerminalLauncher = {
            let release_rx = release_rx.clone();
            let launched = launched.clone();
            Arc::new(move |_provider, _cli_path, _args| {
                launched.store(true, Ordering::SeqCst);
                let rx = release_rx.lock().unwrap().take().expect("single launch");
                Ok(Box::new(move || {
                    let _ = rx.recv();
                }))
            })
        };

        let engine = start_test_engine(
            initial,
            Box::new(|_| {}),
            Provider::Claude,
            Duration::from_secs(120),
            MIN_GAP,
            {
                let probe_runs = probe_runs.clone();
                let signed_in = signed_in.clone();
                Box::new(move || {
                    probe_runs.fetch_add(1, Ordering::SeqCst);
                    if signed_in.load(Ordering::SeqCst) {
                        Limit::ok(Provider::Claude, "Claude Max", "From /usage", vec![])
                    } else {
                        Limit::new(Provider::Claude, Status::SignInNeeded, "Sign in needed")
                    }
                })
            },
            launcher,
        );

        assert!(wait_until(Duration::from_secs(2), || probe_runs.load(Ordering::SeqCst) == 1));
        engine.send(Cmd::SignIn(Provider::Claude));
        assert!(wait_until(Duration::from_secs(2), || launched.load(Ordering::SeqCst)));

        // While Terminal is still open (wait_closed blocked), user completes login and clicks Check Now.
        signed_in.store(true, Ordering::SeqCst);
        engine.send(Cmd::CheckNow);
        assert!(wait_until(Duration::from_secs(2), || {
            probe_runs.load(Ordering::SeqCst) == 2
                && engine.snapshot().account_state(Provider::Claude) == AccountState::SignedIn
        }));

        // Let the mock waiter finish cleanly before dropping engine.
        let _ = release_tx.send(());
    }
}
