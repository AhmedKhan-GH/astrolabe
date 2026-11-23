//! Per-provider sign-in state, verified CLI login commands, and Terminal.app
//! login launcher with window-close detection.
//!
//! Astrolabe never reads, stores, or passes provider account credentials during
//! CLI sign-in. Instead, it launches the provider's own CLI login command in a
//! clean `Terminal.app` window and waits for that command or window to close so
//! probes can run a fresh check.

use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use super::engine::Shared;
use super::model::{Provider, Status};
use super::paths;
use super::tools::{Agent, SignIn};

static SESSION_NONCE: AtomicU64 = AtomicU64::new(1);

/// High-level account sign-in state for one provider.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum AccountState {
    SignedIn,
    SignInNeeded,
    NotInstalled,
    Unknown,
}

impl AccountState {
    pub fn label(self) -> &'static str {
        match self {
            Self::SignedIn => "Signed In",
            Self::SignInNeeded => "Sign In Needed",
            Self::NotInstalled => "Not Installed",
            Self::Unknown => "Unknown",
        }
    }
}

/// Verified static CLI login command for a provider.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LoginSpec {
    pub agent_id: &'static str,
    pub binary: &'static str,
    pub args: &'static [&'static str],
    pub display: &'static str,
}

/// Combined sign-in state, last check timestamp, and login command metadata for one provider.
#[derive(Clone, Debug, PartialEq)]
pub struct AccountRow {
    pub provider: Provider,
    pub state: AccountState,
    pub checked_at: Option<f64>,
    pub login: Option<LoginSpec>,
    pub cli_path: Option<PathBuf>,
}

/// Returns the verified CLI login command for `provider`, choosing `gemini`
/// when `gemini` is installed without `agy`.
pub fn login_spec(provider: Provider, agents: &[Agent]) -> Option<LoginSpec> {
    match provider {
        Provider::Claude => Some(LoginSpec {
            agent_id: "claude",
            binary: "claude",
            args: &["auth", "login"],
            display: "claude auth login",
        }),
        Provider::Codex => {
            Some(LoginSpec { agent_id: "codex", binary: "codex", args: &["login"], display: "codex login" })
        }
        Provider::Kimi => Some(LoginSpec { agent_id: "kimi", binary: "kimi", args: &["login"], display: "kimi login" }),
        Provider::Glm => Some(LoginSpec {
            agent_id: "zcode",
            binary: "zcode",
            args: &["login", "zai"],
            display: "zcode login zai",
        }),
        Provider::Gemini => {
            let has_gemini = agents.iter().any(|a| a.id == "gemini" && a.installed());
            let has_agy = agents.iter().any(|a| a.id == "agy" && a.installed());
            if has_gemini && !has_agy {
                Some(LoginSpec { agent_id: "gemini", binary: "gemini", args: &[], display: "gemini" })
            } else {
                Some(LoginSpec {
                    agent_id: "agy",
                    binary: "agy",
                    args: &["acp", "--login"],
                    display: "agy acp --login",
                })
            }
        }
        Provider::Grok => Some(LoginSpec { agent_id: "grok", binary: "grok", args: &["login"], display: "grok login" }),
        Provider::Meta => Some(LoginSpec { agent_id: "muse", binary: "muse", args: &["login"], display: "muse login" }),
        Provider::Qwen => Some(LoginSpec { agent_id: "qwen", binary: "qwen", args: &[], display: "qwen" }),
        Provider::Mistral => {
            Some(LoginSpec { agent_id: "vibe", binary: "vibe", args: &["--setup"], display: "vibe --setup" })
        }
        Provider::MiniMax => {
            Some(LoginSpec { agent_id: "mcode", binary: "mcode", args: &["login"], display: "mcode login" })
        }
        Provider::DeepSeek => None,
        Provider::Xiaomi => Some(LoginSpec {
            agent_id: "mimo",
            binary: "mimo",
            args: &["auth", "login"],
            display: "mimo auth login",
        }),
        Provider::Tencent => {
            Some(LoginSpec { agent_id: "codebuddy", binary: "codebuddy", args: &[], display: "codebuddy" })
        }
        Provider::Ollama => None,
    }
}

impl Shared {
    /// Derives the account sign-in state for `provider` from live limit status,
    /// discovered tools, and stored Keychain API keys.
    pub fn account_state(&self, provider: Provider) -> AccountState {
        let limit = self.limits.get(&provider);
        let login = login_spec(provider, &self.agents);

        if limit.is_some_and(|l| l.status == Status::SignInNeeded) {
            return AccountState::SignInNeeded;
        }
        if limit.is_some_and(|l| l.status == Status::Ok) {
            return AccountState::SignedIn;
        }
        if limit.is_some_and(|l| l.status == Status::NotInstalled) && !self.stored_keys.contains(&provider) {
            return AccountState::NotInstalled;
        }
        if self.agents.is_empty() {
            return AccountState::Unknown;
        }

        let has_key = self.stored_keys.contains(&provider);
        let not_setup = limit.is_none_or(|l| l.status != Status::Setup);

        if provider == Provider::DeepSeek {
            return if has_key && not_setup { AccountState::SignedIn } else { AccountState::Unknown };
        }

        let provider_agents: Vec<&Agent> = self.agents.iter().filter(|a| a.provider == Some(provider)).collect();
        let any_installed = provider_agents.iter().any(|a| a.installed());
        if !any_installed {
            return if has_key && not_setup { AccountState::SignedIn } else { AccountState::NotInstalled };
        }

        let inspected: Vec<&Agent> = match login.and_then(|s| self.agent(s.agent_id)).filter(|a| a.installed()) {
            Some(primary) => vec![primary],
            None => provider_agents.into_iter().filter(|a| a.installed()).collect(),
        };

        if inspected.iter().any(|a| a.sign_in == SignIn::SignedOut) {
            if has_key && not_setup { AccountState::SignedIn } else { AccountState::SignInNeeded }
        } else if inspected.iter().any(|a| matches!(a.sign_in, SignIn::SignedIn(_))) && not_setup {
            AccountState::SignedIn
        } else {
            AccountState::Unknown
        }
    }

    /// Account rows for all 13 non-Ollama providers in [`Provider::ALL`] order.
    pub fn account_rows(&self) -> Vec<AccountRow> {
        Provider::ALL
            .into_iter()
            .filter(|&provider| provider != Provider::Ollama)
            .map(|provider| {
                let limit = self.limits.get(&provider);
                let login = login_spec(provider, &self.agents);
                let cli_path = login.and_then(|s| self.agent(s.agent_id)).and_then(|a| a.path.clone());
                let limit_at =
                    limit.filter(|l| l.status != Status::Checking && l.checked_at > 0.0).map(|l| l.checked_at);
                let agents_at = self.agents_at.filter(|&t| t > 0.0);
                let checked_at = match (limit_at, agents_at) {
                    (Some(a), Some(b)) => Some(a.max(b)),
                    (a, b) => a.or(b),
                };
                AccountRow {
                    provider,
                    state: self.account_state(provider),
                    checked_at,
                    login,
                    cli_path,
                }
            })
            .collect()
    }
}

/// Generated `.command` wrapper script and `.running` marker for one Terminal login session.
#[derive(Clone, Debug)]
pub struct LoginSession {
    pub script: PathBuf,
    pub marker: PathBuf,
}

impl LoginSession {
    /// Blocks until the login command exits or its Terminal window closes, then
    /// removes any remaining marker or script files.
    pub fn wait_closed(self) {
        wait_for_session(
            &self.marker,
            &self.script,
            Duration::from_secs(10),
            Duration::from_millis(100),
            Duration::from_millis(250),
        );
    }
}

/// Strict POSIX single-quoting (`'...'`, escaping `'` as `'\''`).
fn sh_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// Creates a private `.command` wrapper script (`0o700`) and `.running` marker
/// (`0o600`) inside `signin_dir` (which is set to `0o700`). Never writes
/// credentials or touches `/tmp`.
pub fn write_login_script(
    signin_dir: &Path,
    home: &Path,
    agent_id: &str,
    cli_path: &Path,
    args: &[&str],
) -> io::Result<LoginSession> {
    fs::create_dir_all(signin_dir)?;
    fs::set_permissions(signin_dir, fs::Permissions::from_mode(0o700))?;

    let safe_id: String =
        agent_id.chars().filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_').collect();
    let id_part = if safe_id.is_empty() { "cli" } else { safe_id.as_str() };
    let nonce = format!("{}-{}", std::process::id(), SESSION_NONCE.fetch_add(1, Ordering::Relaxed));

    let script = signin_dir.join(format!("signin-{id_part}-{nonce}.command"));
    let marker = signin_dir.join(format!("signin-{id_part}-{nonce}.running"));

    let _marker_file = OpenOptions::new().write(true).create_new(true).mode(0o600).open(&marker)?;
    fs::set_permissions(&marker, fs::Permissions::from_mode(0o600))?;

    let result = (|| -> io::Result<()> {
        let marker_str =
            marker.to_str().ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "non-UTF-8 marker path"))?;
        let script_str =
            script.to_str().ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "non-UTF-8 script path"))?;
        let cli_str =
            cli_path.to_str().ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "non-UTF-8 CLI path"))?;

        let bin_path = paths::bin_dirs(home)
            .into_iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect::<Vec<_>>()
            .join(":");

        let cleanup = format!("rm -f {} {}", sh_quote(marker_str), sh_quote(script_str));
        let mut cmd_line = sh_quote(cli_str);
        for arg in args {
            cmd_line.push(' ');
            cmd_line.push_str(&sh_quote(arg));
        }

        let body = format!(
            "#!/bin/sh\n\
             printf '%s\\n' \"$$\" > {marker_q}\n\
             trap {cleanup_q} EXIT HUP INT TERM\n\
             export PATH={path_q}:\"$PATH\"\n\
             cd \"$HOME\" || exit 1\n\
             {cmd_line}\n",
            marker_q = sh_quote(marker_str),
            cleanup_q = sh_quote(&cleanup),
            path_q = sh_quote(&bin_path),
        );

        let mut file = OpenOptions::new().write(true).create_new(true).mode(0o700).open(&script)?;
        file.write_all(body.as_bytes())?;
        file.flush()?;
        drop(file);
        fs::set_permissions(&script, fs::Permissions::from_mode(0o700))?;
        Ok(())
    })();

    if let Err(err) = result {
        let _ = fs::remove_file(&marker);
        let _ = fs::remove_file(&script);
        return Err(err);
    }

    Ok(LoginSession { script, marker })
}

/// Launches the provider's CLI login command in `Terminal.app` through
/// LaunchServices (`/usr/bin/open -a Terminal <script>`) without AppleScript
/// TCC prompts, and returns a waiter closure that blocks until the command
/// exits or the Terminal window closes.
pub fn launch_terminal_login(
    signin_dir: &Path,
    home: &Path,
    agent_id: &str,
    cli_path: &Path,
    args: &[&str],
) -> io::Result<Box<dyn FnOnce() + Send>> {
    let session = write_login_script(signin_dir, home, agent_id, cli_path, args)?;
    let spawn_result = Command::new("/usr/bin/open")
        .args(["-a", "Terminal"])
        .arg(&session.script)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();

    let mut child = match spawn_result {
        Ok(child) => child,
        Err(err) => {
            let _ = fs::remove_file(&session.marker);
            let _ = fs::remove_file(&session.script);
            return Err(err);
        }
    };

    // Reap `/usr/bin/open` in a detached thread so it never lingers as a zombie.
    std::thread::spawn(move || {
        let _ = child.wait();
    });

    Ok(Box::new(move || session.wait_closed()))
}

fn read_pid(marker: &Path) -> Option<libc::pid_t> {
    let text = fs::read_to_string(marker).ok()?;
    if !text.ends_with('\n') {
        return None;
    }
    let pid: libc::pid_t = text.trim().parse().ok()?;
    (pid > 0).then_some(pid)
}

fn process_alive(pid: libc::pid_t) -> bool {
    if pid <= 0 {
        return false;
    }
    // SAFETY: signal 0 checks process existence without delivering a signal.
    unsafe { libc::kill(pid, 0) == 0 }
}

fn wait_for_session(
    marker: &Path,
    script: &Path,
    startup_wait: Duration,
    startup_step: Duration,
    poll_step: Duration,
) {
    let mut pid: Option<libc::pid_t> = None;
    let start_deadline = Instant::now() + startup_wait;
    loop {
        if !marker.exists() {
            break;
        }
        if let Some(parsed) = read_pid(marker) {
            pid = Some(parsed);
            break;
        }
        if Instant::now() >= start_deadline {
            break;
        }
        std::thread::sleep(startup_step);
    }

    if let Some(pid) = pid {
        while marker.exists() && process_alive(pid) {
            std::thread::sleep(poll_step);
        }
    }

    let _ = fs::remove_file(marker);
    let _ = fs::remove_file(script);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agents::model::Limit;
    use crate::agents::tools::Kind;

    fn installed_agent(id: &'static str, provider: Provider, sign_in: SignIn) -> Agent {
        Agent {
            id,
            name: id,
            kind: Kind::Cli,
            provider: Some(provider),
            path: Some(PathBuf::from(format!("/demo/bin/{id}"))),
            target: None,
            version: Some("1.0.0".into()),
            app: None,
            sign_in,
        }
    }

    fn missing_agent(id: &'static str, provider: Provider) -> Agent {
        Agent {
            id,
            name: id,
            kind: Kind::Cli,
            provider: Some(provider),
            path: None,
            target: None,
            version: None,
            app: None,
            sign_in: SignIn::Unknown("not installed".into()),
        }
    }

    #[test]
    fn login_specs_match_verified_cli_commands() {
        let empty: Vec<Agent> = Vec::new();
        let spec = |agent_id, binary, args, display| Some(LoginSpec { agent_id, binary, args, display });
        let expected: &[(Provider, Option<LoginSpec>)] = &[
            (Provider::Claude, spec("claude", "claude", &["auth", "login"], "claude auth login")),
            (Provider::Codex, spec("codex", "codex", &["login"], "codex login")),
            (Provider::Kimi, spec("kimi", "kimi", &["login"], "kimi login")),
            (Provider::Glm, spec("zcode", "zcode", &["login", "zai"], "zcode login zai")),
            (Provider::Gemini, spec("agy", "agy", &["acp", "--login"], "agy acp --login")),
            (Provider::Grok, spec("grok", "grok", &["login"], "grok login")),
            (Provider::Meta, spec("muse", "muse", &["login"], "muse login")),
            (Provider::Qwen, spec("qwen", "qwen", &[], "qwen")),
            (Provider::Mistral, spec("vibe", "vibe", &["--setup"], "vibe --setup")),
            (Provider::MiniMax, spec("mcode", "mcode", &["login"], "mcode login")),
            (Provider::DeepSeek, None),
            (Provider::Xiaomi, spec("mimo", "mimo", &["auth", "login"], "mimo auth login")),
            (Provider::Tencent, spec("codebuddy", "codebuddy", &[], "codebuddy")),
            (Provider::Ollama, None),
        ];

        for &(provider, want) in expected {
            let actual = login_spec(provider, &empty);
            assert_eq!(actual, want, "login_spec mismatch for {provider:?}");
        }

        // Gemini prefers `gemini` only when `gemini` is installed without `agy`.
        let gemini_only = vec![
            missing_agent("agy", Provider::Gemini),
            installed_agent("gemini", Provider::Gemini, SignIn::SignedOut),
        ];
        assert_eq!(
            login_spec(Provider::Gemini, &gemini_only),
            Some(LoginSpec { agent_id: "gemini", binary: "gemini", args: &[], display: "gemini" })
        );

        let both = vec![
            installed_agent("agy", Provider::Gemini, SignIn::SignedOut),
            installed_agent("gemini", Provider::Gemini, SignIn::SignedOut),
        ];
        assert_eq!(
            login_spec(Provider::Gemini, &both),
            Some(LoginSpec {
                agent_id: "agy",
                binary: "agy",
                args: &["acp", "--login"],
                display: "agy acp --login",
            })
        );
    }

    #[test]
    fn account_state_derivation_covers_all_rules() {
        let mut s = Shared::default();
        assert_eq!(s.account_rows().len(), 13);
        assert!(s.account_rows().iter().all(|r| r.state == AccountState::Unknown));

        s.agents = vec![
            installed_agent("claude", Provider::Claude, SignIn::SignedIn("Max".into())),
            installed_agent("codex", Provider::Codex, SignIn::SignedOut),
            missing_agent("muse", Provider::Meta),
            installed_agent("qwen", Provider::Qwen, SignIn::Unknown("unclear".into())),
            missing_agent("mcode", Provider::MiniMax),
        ];
        s.agents_at = Some(500.0);

        // Rule 1: SignInNeeded limit wins even if agent previously showed SignedIn.
        let mut claude_limit = Limit::new(Provider::Claude, Status::SignInNeeded, "Sign in needed");
        claude_limit.checked_at = 600.0;
        s.limits.insert(Provider::Claude, claude_limit);
        assert_eq!(s.account_state(Provider::Claude), AccountState::SignInNeeded);

        // Rule 2: Ok limit wins.
        let mut codex_limit = Limit::ok(Provider::Codex, "ChatGPT Pro", "ok", vec![]);
        codex_limit.checked_at = 400.0;
        s.limits.insert(Provider::Codex, codex_limit);
        assert_eq!(s.account_state(Provider::Codex), AccountState::SignedIn);

        // Rule 3: NotInstalled without stored key -> NotInstalled.
        s.limits.insert(Provider::Meta, Limit::new(Provider::Meta, Status::NotInstalled, "missing"));
        assert_eq!(s.account_state(Provider::Meta), AccountState::NotInstalled);

        // Stored key overrides NotInstalled when limit is not Setup.
        s.stored_keys.insert(Provider::MiniMax);
        s.limits.insert(Provider::MiniMax, Limit::new(Provider::MiniMax, Status::NotInstalled, "missing"));
        assert_eq!(s.account_state(Provider::MiniMax), AccountState::SignedIn);

        // DeepSeek with/without stored key and with Setup error.
        assert_eq!(s.account_state(Provider::DeepSeek), AccountState::Unknown);
        s.stored_keys.insert(Provider::DeepSeek);
        assert_eq!(s.account_state(Provider::DeepSeek), AccountState::SignedIn);
        s.limits.insert(Provider::DeepSeek, Limit::new(Provider::DeepSeek, Status::Setup, "bad key"));
        assert_eq!(s.account_state(Provider::DeepSeek), AccountState::Unknown);

        // Installed agent with Unknown sign-in -> Unknown.
        assert_eq!(s.account_state(Provider::Qwen), AccountState::Unknown);

        // Checked timestamp takes newest positive between non-Checking limit and agents_at.
        let rows = s.account_rows();
        let claude_row = rows.iter().find(|r| r.provider == Provider::Claude).unwrap();
        assert_eq!(claude_row.checked_at, Some(600.0));
        let codex_row = rows.iter().find(|r| r.provider == Provider::Codex).unwrap();
        assert_eq!(codex_row.checked_at, Some(500.0));
    }

    #[test]
    fn login_script_uses_private_signin_dir_executes_cli_and_cleans_up() {
        // Verify production signin_dir sits inside support_dir, never /tmp.
        let prod_dir = paths::signin_dir();
        assert!(prod_dir.starts_with(paths::support_dir()));
        assert!(!prod_dir.starts_with("/tmp"));

        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        // Include spaces and a single quote in the signin directory path to verify POSIX quoting.
        let signin_dir = tmp.path().join("Application Support/Astrolabe's/agents/signin");
        fs::create_dir_all(&home).unwrap();

        let log_file = tmp.path().join("cli.log");
        let dummy_cli = tmp.path().join("bin dir/dummy-cli");
        fs::create_dir_all(dummy_cli.parent().unwrap()).unwrap();
        fs::write(
            &dummy_cli,
            format!(
                "#!/bin/sh\n\
                 printf 'args:%s\\npwd:%s\\n' \"$*\" \"$(pwd)\" > {}\n\
                 sleep 0.2\n",
                sh_quote(log_file.to_str().unwrap())
            ),
        )
        .unwrap();
        fs::set_permissions(&dummy_cli, fs::Permissions::from_mode(0o755)).unwrap();

        let session = write_login_script(&signin_dir, &home, "claude", &dummy_cli, &["auth", "login"]).unwrap();
        assert!(session.script.starts_with(&signin_dir));
        assert!(session.marker.starts_with(&signin_dir));
        assert!(!session.script.starts_with("/tmp"));
        assert!(!session.marker.starts_with("/tmp"));

        let dir_mode = fs::metadata(&signin_dir).unwrap().permissions().mode() & 0o777;
        let script_mode = fs::metadata(&session.script).unwrap().permissions().mode() & 0o777;
        let marker_mode = fs::metadata(&session.marker).unwrap().permissions().mode() & 0o777;
        assert_eq!(dir_mode, 0o700);
        assert_eq!(script_mode, 0o700);
        assert_eq!(marker_mode, 0o600);

        let contents = fs::read_to_string(&session.script).unwrap();
        assert!(!contents.contains("/tmp"));
        assert!(!contents.contains("API_KEY"));
        assert!(!contents.contains("TOKEN"));
        assert!(contents.contains("'auth' 'login'"));

        // Execute the generated .command script directly in a headless shell (never Terminal.app).
        let mut child = Command::new("/bin/sh")
            .arg(&session.script)
            .env("HOME", &home)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();

        let marker = session.marker.clone();
        let script = session.script.clone();
        let start = Instant::now();
        session.wait_closed();
        let status = child.wait().unwrap();
        assert!(status.success());
        assert!(start.elapsed() < Duration::from_secs(5), "wait_closed took too long");
        assert!(!marker.exists(), "marker file must be removed on exit");
        assert!(!script.exists(), "script file must be removed on exit");

        let logged = fs::read_to_string(&log_file).unwrap();
        assert!(logged.contains("args:auth login\n"), "logged: {logged:?}");
        let expected_home = fs::canonicalize(&home).unwrap();
        assert!(
            logged.contains(&format!("pwd:{}\n", expected_home.display()))
                || logged.contains(&format!("pwd:{}\n", home.display())),
            "logged: {logged:?}"
        );
    }

    #[test]
    fn account_state_labels_are_title_case() {
        assert_eq!(AccountState::SignedIn.label(), "Signed In");
        assert_eq!(AccountState::SignInNeeded.label(), "Sign In Needed");
        assert_eq!(AccountState::NotInstalled.label(), "Not Installed");
        assert_eq!(AccountState::Unknown.label(), "Unknown");
    }
}
