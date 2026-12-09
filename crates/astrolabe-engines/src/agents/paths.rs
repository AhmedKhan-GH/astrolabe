//! Well-known locations on the machine.

use std::path::{Path, PathBuf};

pub fn home() -> PathBuf {
    std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("/"))
}

/// `~/Library/Application Support/Astrolabe/agents`: agent support files and
/// the probe folder.
pub fn support_dir() -> PathBuf {
    home().join("Library/Application Support/Astrolabe/agents")
}

/// `~/Library/Application Support/Astrolabe/agents/probe`: empty probe
/// directory inside [`support_dir`] that every `/usage` and status command runs
/// in.
pub fn probe_dir() -> PathBuf {
    support_dir().join("probe")
}

/// `~/Library/Application Support/Astrolabe/agents/signin`: runtime login
/// wrapper scripts and session markers inside [`support_dir`].
pub fn signin_dir() -> PathBuf {
    support_dir().join("signin")
}

/// `~/Library/Application Support/Astrolabe/agents/activity.toml`: persisted
/// settings for Agent Activity, such as watched coordination files.
pub fn activity_settings_file() -> PathBuf {
    support_dir().join("activity.toml")
}

/// `~/Library/Application Support/Astrolabe/signing.toml`: persisted macOS
/// bundle signing identity shared between the desktop app and `scripts/bundle.sh`.
pub fn signing_config_file() -> PathBuf {
    home().join("Library/Application Support/Astrolabe/signing.toml")
}

/// `~/Library/Caches/astrolabe/agents`: on-disk cache directory for agent
/// assets and icons.
pub fn cache_dir() -> PathBuf {
    home().join("Library/Caches/astrolabe/agents")
}

/// The path with the home folder written as `~`, for display.
pub fn tilde(path: &Path) -> String {
    let home = home();
    match path.strip_prefix(&home) {
        Ok(rest) if rest.as_os_str().is_empty() => "~".to_owned(),
        Ok(rest) => format!("~/{}", rest.display()),
        Err(_) => path.display().to_string(),
    }
}

/// Expand a leading `~` or `~/` against `home`, leaving other paths unchanged.
pub fn expand_tilde(text: &str, home: &Path) -> PathBuf {
    if text == "~" {
        home.to_path_buf()
    } else if let Some(rest) = text.strip_prefix("~/") {
        home.join(rest)
    } else {
        PathBuf::from(text)
    }
}

/// The folders searched for agent commands. An app opened from the Finder gets
/// a minimal `PATH`, so the usual install places are listed here.
pub fn bin_dirs(home: &Path) -> Vec<PathBuf> {
    let mut dirs = vec![
        home.join(".local/bin"),
        PathBuf::from("/opt/homebrew/bin"),
        PathBuf::from("/usr/local/bin"),
        home.join(".opencode/bin"),
        home.join(".grok/bin"),
        home.join(".muse/bin"),
        home.join(".qwen/bin"),
        home.join(".minimax-code/bin"),
        home.join(".mimocode/bin"),
        home.join(".npm-global/bin"),
        home.join(".bun/bin"),
        home.join(".cargo/bin"),
        PathBuf::from("/usr/bin"),
        PathBuf::from("/bin"),
    ];
    if let Some(path) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path) {
            if dir.is_absolute() && !dirs.contains(&dir) {
                dirs.push(dir);
            }
        }
    }
    dirs
}

/// MiMo Code documents MIMOCODE_HOME and XDG overrides, plus both these
/// default credential locations in its macOS/Linux installation guide.
pub(crate) fn mimo_auth_paths(home: &Path) -> Vec<PathBuf> {
    let custom = std::env::var_os("MIMOCODE_HOME").map(PathBuf::from).filter(|p| p.is_absolute());
    let data = std::env::var_os("XDG_DATA_HOME").map(PathBuf::from).filter(|p| p.is_absolute());
    mimo_auth_paths_with(home, custom.as_deref(), data.as_deref())
}

fn mimo_auth_paths_with(home: &Path, custom: Option<&Path>, data: Option<&Path>) -> Vec<PathBuf> {
    if let Some(custom) = custom {
        return vec![custom.join("data/auth.json")];
    }
    if let Some(data) = data {
        return vec![data.join("mimocode/auth.json")];
    }
    vec![home.join("Library/Application Support/mimocode/auth.json"), home.join(".local/share/mimocode/auth.json")]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn astrolabe_agent_paths() {
        let h = home();
        assert_eq!(support_dir(), h.join("Library/Application Support/Astrolabe/agents"));
        assert_eq!(probe_dir(), h.join("Library/Application Support/Astrolabe/agents/probe"));
        assert_eq!(signin_dir(), h.join("Library/Application Support/Astrolabe/agents/signin"));
        assert_eq!(activity_settings_file(), h.join("Library/Application Support/Astrolabe/agents/activity.toml"));
        assert_eq!(signing_config_file(), h.join("Library/Application Support/Astrolabe/signing.toml"));
        assert_eq!(cache_dir(), h.join("Library/Caches/astrolabe/agents"));
    }

    #[test]
    fn tildes() {
        assert_eq!(tilde(&home().join("a/b")), "~/a/b");
        assert_eq!(tilde(&home()), "~");
        assert_eq!(tilde(Path::new("/opt/x")), "/opt/x");
    }

    #[test]
    fn expand_tildes() {
        let h = Path::new("/Users/example");
        assert_eq!(expand_tilde("~", h), PathBuf::from("/Users/example"));
        assert_eq!(expand_tilde("~/a/b", h), PathBuf::from("/Users/example/a/b"));
        assert_eq!(expand_tilde("/opt/x", h), PathBuf::from("/opt/x"));
        assert_eq!(expand_tilde("~other/x", h), PathBuf::from("~other/x"));
        assert_eq!(expand_tilde("relative/file.md", h), PathBuf::from("relative/file.md"));
    }

    #[test]
    fn bin_dirs_start_with_the_install_places() {
        let dirs = bin_dirs(Path::new("/h"));
        assert_eq!(dirs[0], PathBuf::from("/h/.local/bin"));
        assert!(dirs.contains(&PathBuf::from("/opt/homebrew/bin")));
        assert!(dirs.contains(&PathBuf::from("/h/.minimax-code/bin")));
        assert!(dirs.contains(&PathBuf::from("/h/.mimocode/bin")));
    }

    #[test]
    fn mimo_explicit_data_directory_replaces_defaults() {
        let home = Path::new("/h");
        assert_eq!(
            mimo_auth_paths_with(home, Some(Path::new("/custom")), Some(Path::new("/xdg"))),
            vec![PathBuf::from("/custom/data/auth.json")]
        );
        assert_eq!(
            mimo_auth_paths_with(home, None, Some(Path::new("/xdg"))),
            vec![PathBuf::from("/xdg/mimocode/auth.json")]
        );
        assert_eq!(
            mimo_auth_paths_with(home, None, None),
            vec![
                home.join("Library/Application Support/mimocode/auth.json"),
                home.join(".local/share/mimocode/auth.json")
            ]
        );
    }
}
