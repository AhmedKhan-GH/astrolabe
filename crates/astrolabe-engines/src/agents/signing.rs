//! Read-only macOS code-signing inspection, `security find-identity` discovery,
//! atomic `signing.toml` persistence shared with `scripts/bundle.sh`, and
//! user-initiated `.app` bundle re-signing. Astrolabe never creates or imports
//! signing certificates.

use std::ffi::OsString;
use std::io::{self, Read, Write};
use std::os::fd::OwnedFd;
use std::os::unix::{net::UnixStream, process::CommandExt};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use serde::Deserialize;

use super::paths;

/// Persisted signing preferences stored at `~/Library/Application Support/Astrolabe/signing.toml`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SigningConfig {
    /// Signing identity passed to `codesign --sign` (40-hex SHA-1 hash or common name).
    pub identity: Option<String>,
    /// Human-readable common name displayed in Settings and the signing dialog.
    pub identity_name: Option<String>,
    /// True once the one-time ad-hoc launch popup has been shown.
    pub adhoc_prompt_shown: bool,
}

#[derive(Debug, Default, Deserialize)]
struct RawSigningConfig {
    #[serde(default)]
    identity: Option<String>,
    #[serde(default)]
    identity_name: Option<String>,
    #[serde(default)]
    adhoc_prompt_shown: bool,
}

/// A valid code-signing identity reported by `security find-identity -v -p codesigning`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SigningIdentity {
    /// 40-character uppercase hexadecimal SHA-1 certificate fingerprint.
    pub fingerprint: String,
    /// Certificate subject common name.
    pub name: String,
}

impl SigningIdentity {
    /// Short 12-character SHA-1 prefix for compact UI display.
    pub fn short_fingerprint(&self) -> &str {
        self.fingerprint.get(..12).unwrap_or(&self.fingerprint)
    }
}

/// Detected code-signature status of the running Astrolabe executable.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SignatureStatus {
    /// Running from a standalone binary outside a `.app` bundle (for example `cargo run`).
    Unbundled,
    /// Running from an `.app` bundle signed ad-hoc (`codesign --sign -`).
    AdHoc,
    /// Running from an `.app` bundle signed with a certificate authority.
    Identity { authority: String },
    /// Signature inspection failed or returned an unrecognized format.
    Unknown(String),
}

impl SignatureStatus {
    pub fn is_adhoc(&self) -> bool {
        matches!(self, Self::AdHoc)
    }
}

/// Complete snapshot of bundle signature state, available Keychain identities, and saved config.
#[derive(Clone, Debug)]
pub struct SigningSnapshot {
    pub bundle_path: Option<PathBuf>,
    pub signature: SignatureStatus,
    pub identities: Vec<SigningIdentity>,
    pub identities_error: Option<String>,
    pub config: SigningConfig,
}

/// Pluggable backend for live macOS signing tools vs deterministic in-memory tests.
pub trait SigningBackend: Send + Sync {
    fn probe(&self) -> SigningSnapshot;
    fn save_config(&self, config: &SigningConfig) -> Result<(), String>;
    fn resign_bundle(&self, bundle: &Path, identity: &SigningIdentity) -> Result<(), String>;
    fn relaunch_bundle(&self, bundle: &Path) -> Result<(), String>;
}

/// Resolves `<Bundle>.app` when `exe` sits at `<Bundle>.app/Contents/MacOS/<binary>`.
pub fn bundle_path_from_exe(exe: &Path) -> Option<PathBuf> {
    let macos_dir = exe.parent()?;
    if macos_dir.file_name()?.to_str()? != "MacOS" {
        return None;
    }
    let contents_dir = macos_dir.parent()?;
    if contents_dir.file_name()?.to_str()? != "Contents" {
        return None;
    }
    let bundle_dir = contents_dir.parent()?;
    let ext = bundle_dir.extension()?.to_str()?;
    if !ext.eq_ignore_ascii_case("app") {
        return None;
    }
    Some(bundle_dir.to_path_buf())
}

/// Parses `codesign -dv --verbose=2 <bundle>` output into [`SignatureStatus`].
pub fn parse_codesign_dv(output: &str) -> SignatureStatus {
    let mut is_adhoc = false;
    let mut leaf_authority: Option<String> = None;

    for raw_line in output.lines() {
        let line = raw_line.trim();
        if line == "Signature=adhoc"
            || (line.starts_with("CodeDirectory ") && line.contains("(adhoc)"))
        {
            is_adhoc = true;
        } else if let Some(auth) = line.strip_prefix("Authority=") {
            let trimmed = auth.trim();
            if !trimmed.is_empty() && leaf_authority.is_none() {
                leaf_authority = Some(trimmed.to_owned());
            }
        }
    }

    if is_adhoc {
        SignatureStatus::AdHoc
    } else if let Some(authority) = leaf_authority {
        SignatureStatus::Identity { authority }
    } else {
        let first = output
            .lines()
            .map(str::trim)
            .find(|l| !l.is_empty())
            .unwrap_or("Unrecognized codesign output");
        SignatureStatus::Unknown(first.to_owned())
    }
}

/// Parses `security find-identity -v -p codesigning` output into valid [`SigningIdentity`] entries.
pub fn parse_find_identity(output: &str) -> Vec<SigningIdentity> {
    let mut out: Vec<SigningIdentity> = Vec::new();

    for raw_line in output.lines() {
        let trimmed = raw_line.trim();
        let Some((index_part, rest)) = trimmed.split_once(')') else {
            continue;
        };
        if index_part.is_empty() || !index_part.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let rest = rest.trim_start();
        if rest.len() < 42 {
            continue;
        }
        let (hash_part, after_hash) = rest.split_at(40);
        if !hash_part.bytes().all(|b| b.is_ascii_hexdigit()) {
            continue;
        }
        if !after_hash.starts_with(char::is_whitespace) {
            continue;
        }
        let quoted = after_hash.trim_start();
        let Some(inner) = quoted.strip_prefix('"') else {
            continue;
        };
        let Some((name, trailing)) = inner.rsplit_once('"') else {
            continue;
        };
        // Skip entries carrying trailing CSSMERR_* or revocation status annotations.
        if !trailing.trim().is_empty() {
            continue;
        }
        let clean_name = name.trim();
        if clean_name.is_empty() {
            continue;
        }
        let fingerprint = hash_part.to_ascii_uppercase();
        if !out
            .iter()
            .any(|existing| existing.fingerprint == fingerprint)
        {
            out.push(SigningIdentity {
                fingerprint,
                name: clean_name.to_owned(),
            });
        }
    }

    out
}

/// Loads [`SigningConfig`] from `path`, returning defaults when absent or malformed.
pub fn load_config(path: &Path) -> SigningConfig {
    let Ok(text) = std::fs::read_to_string(path) else {
        return SigningConfig::default();
    };
    let Ok(raw) = toml::from_str::<RawSigningConfig>(&text) else {
        return SigningConfig::default();
    };
    let clean = |opt: Option<String>| {
        opt.map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty() && !has_unsafe_chars(s))
    };
    SigningConfig {
        identity: clean(raw.identity),
        identity_name: clean(raw.identity_name),
        adhoc_prompt_shown: raw.adhoc_prompt_shown,
    }
}

/// Atomically writes [`SigningConfig`] to `path` in a format readable by both Rust and `scripts/bundle.sh`.
pub fn save_config(path: &Path, cfg: &SigningConfig) -> Result<(), String> {
    if let Some(id) = &cfg.identity
        && (id.trim().is_empty() || has_unsafe_chars(id))
    {
        return Err("Signing identity contains unsupported characters".into());
    }
    if let Some(name) = &cfg.identity_name
        && has_unsafe_chars(name)
    {
        return Err("Signing identity label contains unsupported characters".into());
    }

    let mut doc = std::fs::read_to_string(path)
        .ok()
        .and_then(|t| t.parse::<toml_edit::DocumentMut>().ok())
        .unwrap_or_default();

    match cfg
        .identity
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(id) => doc["identity"] = toml_edit::value(id),
        None => {
            doc.remove("identity");
        }
    }
    match cfg
        .identity_name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(name) => doc["identity_name"] = toml_edit::value(name),
        None => {
            doc.remove("identity_name");
        }
    }
    doc["adhoc_prompt_shown"] = toml_edit::value(cfg.adhoc_prompt_shown);

    let mut content = doc.to_string();
    if !content.ends_with('\n') {
        content.push('\n');
    }
    write_atomic(path, &content)
}

fn has_unsafe_chars(value: &str) -> bool {
    value.contains('"') || value.contains('\n') || value.contains('\r') || value.contains('\0')
}

/// Validates `bundle` and `identity` and builds the exact `codesign` argument list.
pub fn resign_args(bundle: &Path, identity: &str) -> Result<Vec<OsString>, String> {
    let trimmed = identity.trim();
    if trimmed.is_empty() || trimmed == "-" || has_unsafe_chars(trimmed) {
        return Err("Choose a valid code-signing identity".into());
    }
    let ext_ok = bundle
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("app"));
    if !ext_ok {
        return Err("Target path is not a macOS .app bundle".into());
    }
    Ok(vec![
        OsString::from("--force"),
        OsString::from("--deep"),
        OsString::from("--options"),
        OsString::from("runtime"),
        OsString::from("--sign"),
        OsString::from(trimmed),
        bundle.as_os_str().to_os_string(),
    ])
}

/// Live macOS implementation backed by `/usr/bin/codesign`, `/usr/bin/security`, and `signing.toml`.
pub struct MacSigningBackend {
    config_path: PathBuf,
}

impl Default for MacSigningBackend {
    fn default() -> Self {
        Self::new(paths::signing_config_file())
    }
}

impl MacSigningBackend {
    pub fn new(config_path: PathBuf) -> Self {
        Self { config_path }
    }

    fn current_bundle_path() -> Option<PathBuf> {
        let exe = std::env::current_exe().ok()?;
        bundle_path_from_exe(&exe).or_else(|| {
            let canon = exe.canonicalize().ok()?;
            bundle_path_from_exe(&canon)
        })
    }

    fn inspect_bundle(bundle: &Path) -> SignatureStatus {
        let mut cmd = Command::new("/usr/bin/codesign");
        cmd.args(["-dv", "--verbose=2"]).arg(bundle);
        match run_command_combined(cmd, Duration::from_secs(5)) {
            Ok((status, bytes)) => {
                let text = String::from_utf8_lossy(&bytes);
                if status.success() || text.contains("Signature=") || text.contains("Authority=") {
                    parse_codesign_dv(&text)
                } else {
                    SignatureStatus::Unknown(first_line(&text, "codesign inspection failed"))
                }
            }
            Err(err) => SignatureStatus::Unknown(format!("codesign could not run: {err}")),
        }
    }

    fn query_identities() -> Result<Vec<SigningIdentity>, String> {
        let mut cmd = Command::new("/usr/bin/security");
        cmd.args(["find-identity", "-v", "-p", "codesigning"]);
        let (status, bytes) = run_command_combined(cmd, Duration::from_secs(5))
            .map_err(|e| format!("Could not query Keychain identities: {e}"))?;
        let text = String::from_utf8_lossy(&bytes);
        if !status.success() {
            return Err(first_line(&text, "security find-identity failed"));
        }
        Ok(parse_find_identity(&text))
    }
}

impl SigningBackend for MacSigningBackend {
    fn probe(&self) -> SigningSnapshot {
        let config = load_config(&self.config_path);
        let bundle_path = Self::current_bundle_path();
        let signature = match bundle_path.as_deref() {
            Some(bundle) => Self::inspect_bundle(bundle),
            None => SignatureStatus::Unbundled,
        };
        let (identities, identities_error) = match Self::query_identities() {
            Ok(list) => (list, None),
            Err(err) => (Vec::new(), Some(err)),
        };
        SigningSnapshot {
            bundle_path,
            signature,
            identities,
            identities_error,
            config,
        }
    }

    fn save_config(&self, config: &SigningConfig) -> Result<(), String> {
        save_config(&self.config_path, config)
    }

    fn resign_bundle(&self, bundle: &Path, identity: &SigningIdentity) -> Result<(), String> {
        if !bundle.is_dir() {
            return Err(format!("Bundle folder not found: {}", bundle.display()));
        }
        let args = resign_args(bundle, &identity.fingerprint)?;
        let mut sign_cmd = Command::new("/usr/bin/codesign");
        sign_cmd.args(&args);
        let (status, bytes) = run_command_combined(sign_cmd, Duration::from_secs(30))
            .map_err(|e| format!("codesign failed to start: {e}"))?;
        if !status.success() {
            let text = String::from_utf8_lossy(&bytes);
            return Err(first_line(&text, "codesign could not sign Astrolabe.app"));
        }

        let mut verify_cmd = Command::new("/usr/bin/codesign");
        verify_cmd.args(["--verify", "--verbose"]).arg(bundle);
        let (v_status, v_bytes) = run_command_combined(verify_cmd, Duration::from_secs(10))
            .map_err(|e| format!("codesign verification failed to start: {e}"))?;
        if !v_status.success() {
            let text = String::from_utf8_lossy(&v_bytes);
            return Err(first_line(
                &text,
                "Signed bundle failed codesign verification",
            ));
        }
        Ok(())
    }

    fn relaunch_bundle(&self, bundle: &Path) -> Result<(), String> {
        let ext_ok = bundle
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("app"));
        if !ext_ok || !bundle.is_dir() {
            return Err("Astrolabe bundle path is not available for relaunch".into());
        }
        let pid = std::process::id().to_string();
        Command::new("/bin/sh")
            .args([
                "-c",
                "while kill -0 \"$1\" 2>/dev/null; do sleep 0.1; done; exec /usr/bin/open \"$2\"",
                "--",
                &pid,
            ])
            .arg(bundle)
            .process_group(0)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| format!("Could not schedule relaunch: {e}"))?;
        Ok(())
    }
}

/// Deterministic in-memory signing backend for `--demo` mode and UI tests,
/// optionally mirroring config writes to an isolated `config_path`.
pub struct MemorySigningBackend {
    state: Mutex<MemorySigningState>,
    config_path: Option<PathBuf>,
}

#[derive(Clone, Debug)]
pub struct MemorySigningState {
    pub bundle_path: Option<PathBuf>,
    pub signature: SignatureStatus,
    pub identities: Vec<SigningIdentity>,
    pub identities_error: Option<String>,
    pub config: SigningConfig,
    pub signed_calls: Vec<(PathBuf, SigningIdentity)>,
    pub relaunched: Vec<PathBuf>,
    pub resign_error: Option<String>,
}

impl MemorySigningBackend {
    pub fn demo() -> Self {
        Self::new(
            MemorySigningState {
                bundle_path: Some(PathBuf::from("/demo/Applications/Astrolabe.app")),
                signature: SignatureStatus::AdHoc,
                identities: Vec::new(),
                identities_error: None,
                // Suppressed on initial `--demo` launch so demo views render unobscured;
                // still accessible via Settings -> Bundle Signing.
                config: SigningConfig {
                    identity: None,
                    identity_name: None,
                    adhoc_prompt_shown: true,
                },
                signed_calls: Vec::new(),
                relaunched: Vec::new(),
                resign_error: None,
            },
            None,
        )
    }

    pub fn new(mut initial: MemorySigningState, config_path: Option<PathBuf>) -> Self {
        if let Some(path) = &config_path
            && path.exists()
        {
            initial.config = load_config(path);
        }
        Self {
            state: Mutex::new(initial),
            config_path,
        }
    }

    pub fn inspect<R>(&self, f: impl FnOnce(&MemorySigningState) -> R) -> R {
        let guard = self.state.lock().unwrap();
        f(&guard)
    }

    pub fn update(&self, f: impl FnOnce(&mut MemorySigningState)) {
        let mut guard = self.state.lock().unwrap();
        f(&mut guard);
    }
}

impl SigningBackend for MemorySigningBackend {
    fn probe(&self) -> SigningSnapshot {
        let mut guard = self.state.lock().unwrap();
        if let Some(path) = &self.config_path
            && path.exists()
        {
            guard.config = load_config(path);
        }
        SigningSnapshot {
            bundle_path: guard.bundle_path.clone(),
            signature: guard.signature.clone(),
            identities: guard.identities.clone(),
            identities_error: guard.identities_error.clone(),
            config: guard.config.clone(),
        }
    }

    fn save_config(&self, config: &SigningConfig) -> Result<(), String> {
        if let Some(path) = &self.config_path {
            save_config(path, config)?;
        }
        let mut guard = self.state.lock().unwrap();
        guard.config = config.clone();
        Ok(())
    }

    fn resign_bundle(&self, bundle: &Path, identity: &SigningIdentity) -> Result<(), String> {
        let _ = resign_args(bundle, &identity.fingerprint)?;
        let mut guard = self.state.lock().unwrap();
        if let Some(err) = &guard.resign_error {
            return Err(err.clone());
        }
        guard
            .signed_calls
            .push((bundle.to_path_buf(), identity.clone()));
        guard.signature = SignatureStatus::Identity {
            authority: identity.name.clone(),
        };
        Ok(())
    }

    fn relaunch_bundle(&self, bundle: &Path) -> Result<(), String> {
        let mut guard = self.state.lock().unwrap();
        guard.relaunched.push(bundle.to_path_buf());
        Ok(())
    }
}

fn run_command_combined(
    mut command: Command,
    timeout: Duration,
) -> io::Result<(ExitStatus, Vec<u8>)> {
    let (mut reader, writer) = UnixStream::pair()?;
    let stderr = Stdio::from(OwnedFd::from(writer.try_clone()?));
    let mut child = command
        .process_group(0)
        .stdin(Stdio::null())
        .stdout(Stdio::from(OwnedFd::from(writer)))
        .stderr(stderr)
        .spawn()?;
    drop(command);

    let deadline = Instant::now() + timeout;
    let timed_out = || io::Error::from(io::ErrorKind::TimedOut);
    let mut output = Vec::new();
    let mut chunk = [0_u8; 8192];
    let read_res: io::Result<ExitStatus> = (|| {
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(timed_out());
            }
            reader.set_read_timeout(Some(remaining))?;
            match reader.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => output.extend_from_slice(&chunk[..n]),
                Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => return Err(timed_out()),
                Err(err) => return Err(err),
            }
        }
        loop {
            if let Some(status) = child.try_wait()? {
                return Ok(status);
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(timed_out());
            }
            std::thread::sleep(remaining.min(Duration::from_millis(2)));
        }
    })();

    match read_res {
        Ok(status) => Ok((status, output)),
        Err(err) => {
            let _ = child.kill();
            let _ = child.wait();
            Err(err)
        }
    }
}

fn first_line(text: &str, fallback: &str) -> String {
    text.lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or(fallback)
        .to_owned()
}

fn write_atomic(destination: &Path, content: &str) -> Result<(), String> {
    let parent = destination
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    std::fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;

    static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);
    let (temporary, mut file) = loop {
        let name = format!(
            ".astrolabe-signing-{}-{}.tmp",
            std::process::id(),
            NEXT_TEMP.fetch_add(1, Ordering::Relaxed)
        );
        let candidate = parent.join(name);
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(file) => break (candidate, file),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(format!("{}: {e}", candidate.display())),
        }
    };

    let write_res = (|| {
        file.write_all(content.as_bytes())?;
        file.sync_all()?;
        drop(file);
        std::fs::rename(&temporary, destination)
    })();
    if let Err(err) = write_res {
        let _ = std::fs::remove_file(&temporary);
        return Err(format!("{}: {err}", destination.display()));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bundle_path_from_exe_resolves_macos_app_bundles_and_rejects_cargo_binaries() {
        assert_eq!(
            bundle_path_from_exe(Path::new(
                "/Applications/Astrolabe.app/Contents/MacOS/astrolabe"
            )),
            Some(PathBuf::from("/Applications/Astrolabe.app"))
        );
        assert_eq!(
            bundle_path_from_exe(Path::new(
                "/demo/Applications/Astrolabe.app/Contents/MacOS/astrolabe"
            )),
            Some(PathBuf::from("/demo/Applications/Astrolabe.app"))
        );
        assert_eq!(
            bundle_path_from_exe(Path::new("/demo/workspace/target/debug/astrolabe")),
            None
        );
        assert_eq!(
            bundle_path_from_exe(Path::new("/demo/Astrolabe.notapp/Contents/MacOS/astrolabe")),
            None
        );
    }

    #[test]
    fn parse_codesign_dv_distinguishes_adhoc_identity_and_unknown_signatures() {
        let adhoc = "\
Executable=/demo/Applications/Astrolabe.app/Contents/MacOS/astrolabe
Identifier=local.astrolabe
CodeDirectory v=20400 size=50120 flags=0x2(adhoc) hashes=1560+3 location=embedded
Signature=adhoc
TeamIdentifier=not set
";
        assert_eq!(parse_codesign_dv(adhoc), SignatureStatus::AdHoc);
        assert!(parse_codesign_dv(adhoc).is_adhoc());

        let apple_dev = "\
Executable=/demo/Applications/Astrolabe.app/Contents/MacOS/astrolabe
Identifier=local.astrolabe
CodeDirectory v=20500 size=50120 flags=0x10000(runtime) hashes=1560+3 location=embedded
Signature size=4792
Authority=Apple Development: Example Builder (TEAM123456)
Authority=Apple Worldwide Developer Relations Certification Authority
Authority=Apple Root CA
TeamIdentifier=TEAM123456
";
        assert_eq!(
            parse_codesign_dv(apple_dev),
            SignatureStatus::Identity {
                authority: "Apple Development: Example Builder (TEAM123456)".into()
            }
        );

        assert_eq!(
            parse_codesign_dv("object is not signed at all"),
            SignatureStatus::Unknown("object is not signed at all".into())
        );
    }

    #[test]
    fn parse_find_identity_extracts_valid_identities_deduplicates_and_skips_revoked_lines() {
        let empty = "     0 valid identities found\n";
        assert!(parse_find_identity(empty).is_empty());

        let sample = "\
  1) 0123456789abcdef0123456789abcdef01234567 \"Apple Development: Example Builder (TEAM123456)\"
  2) 0123456789ABCDEF0123456789ABCDEF01234567 \"Apple Development: Example Builder (TEAM123456)\"
  3) FEDCBA9876543210FEDCBA9876543210FEDCBA98 \"Developer ID Application: Example Studio (TEAM654321)\"
  4) 1111111111111111111111111111111111111111 \"Apple Development: Revoked Cert (TEAM000000)\" (CSSMERR_TP_CERT_REVOKED)
     3 valid identities found
";
        let parsed = parse_find_identity(sample);
        assert_eq!(
            parsed,
            vec![
                SigningIdentity {
                    fingerprint: "0123456789ABCDEF0123456789ABCDEF01234567".into(),
                    name: "Apple Development: Example Builder (TEAM123456)".into(),
                },
                SigningIdentity {
                    fingerprint: "FEDCBA9876543210FEDCBA9876543210FEDCBA98".into(),
                    name: "Developer ID Application: Example Studio (TEAM654321)".into(),
                },
            ]
        );
        assert_eq!(parsed[0].short_fingerprint(), "0123456789AB");
    }

    #[test]
    fn signing_config_round_trips_atomically_and_matches_bundle_script_extractor() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("signing.toml");
        assert_eq!(load_config(&path), SigningConfig::default());

        let cfg = SigningConfig {
            identity: Some("0123456789ABCDEF0123456789ABCDEF01234567".into()),
            identity_name: Some("Apple Development: Example Builder (TEAM123456)".into()),
            adhoc_prompt_shown: true,
        };
        save_config(&path, &cfg).unwrap();
        assert_eq!(load_config(&path), cfg);

        // Verify the exact awk extractor used by scripts/bundle.sh picks `identity` (not `identity_name`).
        let mut cmd = Command::new("/usr/bin/awk");
        cmd.args([
            "-F\"",
            "/^[[:space:]]*identity[[:space:]]*=/{print $2; exit}",
        ])
        .arg(&path);
        let (status, out) = run_command_combined(cmd, Duration::from_secs(5)).unwrap();
        assert!(status.success());
        assert_eq!(
            String::from_utf8_lossy(&out).trim(),
            "0123456789ABCDEF0123456789ABCDEF01234567"
        );
    }

    #[test]
    fn resign_args_build_exact_codesign_runtime_invocation_and_reject_invalid_targets() {
        let args = resign_args(
            Path::new("/demo/Applications/Astrolabe.app"),
            "0123456789ABCDEF0123456789ABCDEF01234567",
        )
        .unwrap();
        assert_eq!(
            args,
            vec![
                OsString::from("--force"),
                OsString::from("--deep"),
                OsString::from("--options"),
                OsString::from("runtime"),
                OsString::from("--sign"),
                OsString::from("0123456789ABCDEF0123456789ABCDEF01234567"),
                OsString::from("/demo/Applications/Astrolabe.app"),
            ]
        );

        assert!(
            resign_args(
                Path::new("/demo/bin/astrolabe"),
                "0123456789ABCDEF0123456789ABCDEF01234567"
            )
            .is_err()
        );
        assert!(resign_args(Path::new("/demo/Applications/Astrolabe.app"), "-").is_err());
        assert!(resign_args(Path::new("/demo/Applications/Astrolabe.app"), "  ").is_err());
        assert!(resign_args(Path::new("/demo/Applications/Astrolabe.app"), "bad\"quote").is_err());
    }
}
