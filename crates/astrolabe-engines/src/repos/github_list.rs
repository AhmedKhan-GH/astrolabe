//! Authenticated GitHub account repository listing (`GET /user/repos`) and
//! matching against local clones. Uses the [`GitHub`] client's in-memory token,
//! disk cache, per-page ETags (`If-None-Match`), and rate-limit tracking.

use std::collections::{BTreeSet, HashSet};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use super::github::{API, Error, Fetched, GitHub, Origin, at, now_secs};
pub use super::model::GhListedRepo;
use super::model::Repo;
use super::remote;

/// Minimum interval between GitHub account list refreshes (5 minutes).
pub const LIST_MAX_AGE: Duration = Duration::from_secs(300);

/// Interval between conditional active organization membership checks (2 minutes).
pub const MEMBERSHIPS_EVERY: Duration = Duration::from_secs(120);

/// GitHub REST API maximum page size for `/user/repos`.
pub const PER_PAGE: usize = 100;

/// Defensive upper bound on pages fetched in a single sweep.
const MAX_PAGES: usize = 50;

const CACHE_FILE: &str = "user_repos.json";
const MEMBERSHIPS_CACHE_FILE: &str = "org_memberships.json";

/// Result of checking active organization memberships (`GET /user/memberships/orgs?state=active`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MembershipCheck {
    pub orgs: BTreeSet<String>,
    /// True when a previous organization set was cached and the new active set differs.
    pub changed: bool,
    pub origin: Origin,
    pub fetched_at: SystemTime,
}

// ---- wire and disk formats --------------------------------------------------

#[derive(Deserialize)]
struct WireOwner {
    login: String,
}

#[derive(Deserialize)]
struct WireListedRepo {
    full_name: String,
    name: String,
    owner: WireOwner,
    private: bool,
    visibility: Option<String>,
    #[serde(default)]
    default_branch: String,
    #[serde(default)]
    pushed_at: Option<String>,
    html_url: String,
}

#[derive(Clone, Serialize, Deserialize)]
struct CachedListedRepo {
    full_name: String,
    name: String,
    owner: String,
    private: bool,
    visibility: String,
    default_branch: String,
    pushed_at: Option<i64>,
    html_url: String,
}

impl From<&GhListedRepo> for CachedListedRepo {
    fn from(r: &GhListedRepo) -> Self {
        CachedListedRepo {
            full_name: r.full_name.clone(),
            name: r.name.clone(),
            owner: r.owner.clone(),
            private: r.private,
            visibility: r.visibility.clone(),
            default_branch: r.default_branch.clone(),
            pushed_at: r.pushed_at.map(system_time_to_secs),
            html_url: r.html_url.clone(),
        }
    }
}

impl From<&CachedListedRepo> for GhListedRepo {
    fn from(r: &CachedListedRepo) -> Self {
        GhListedRepo {
            full_name: r.full_name.clone(),
            name: r.name.clone(),
            owner: r.owner.clone(),
            private: r.private,
            visibility: r.visibility.clone(),
            default_branch: r.default_branch.clone(),
            pushed_at: r.pushed_at.and_then(secs_to_system_time),
            html_url: r.html_url.clone(),
        }
    }
}

#[derive(Clone, Serialize, Deserialize)]
struct CachedPage {
    etag: Option<String>,
    repos: Vec<CachedListedRepo>,
}

#[derive(Serialize, Deserialize)]
struct ListCacheEntry {
    /// Unix seconds when GitHub last confirmed the list (200 or 304).
    fetched_at: u64,
    pages: Vec<CachedPage>,
}

#[derive(Deserialize)]
struct WireOrgMembership {
    #[serde(default)]
    state: Option<String>,
    organization: WireOwner,
}

#[derive(Clone, Serialize, Deserialize)]
struct MembershipsCacheEntry {
    etag: Option<String>,
    fetched_at: u64,
    orgs: BTreeSet<String>,
}

/// Parses an ISO-8601 timestamp (such as GitHub's `pushed_at`) into a [`SystemTime`].
pub fn parse_timestamp(text: &str) -> Option<SystemTime> {
    let ts: jiff::Timestamp = text.trim().parse().ok()?;
    secs_to_system_time(ts.as_second())
}

fn secs_to_system_time(secs: i64) -> Option<SystemTime> {
    if secs >= 0 {
        UNIX_EPOCH.checked_add(Duration::from_secs(secs as u64))
    } else {
        UNIX_EPOCH.checked_sub(Duration::from_secs(secs.unsigned_abs()))
    }
}

fn system_time_to_secs(t: SystemTime) -> i64 {
    match t.duration_since(UNIX_EPOCH) {
        Ok(d) => d.as_secs() as i64,
        Err(e) => -(e.duration().as_secs() as i64),
    }
}

/// Parses one page of `GET /user/repos` JSON into [`GhListedRepo`] entries.
pub fn parse_user_repos(body: &str) -> Result<Vec<GhListedRepo>, String> {
    let items: Vec<WireListedRepo> = serde_json::from_str(body).map_err(|e| e.to_string())?;
    Ok(items
        .into_iter()
        .map(|w| {
            let visibility = w.visibility.unwrap_or_else(|| if w.private { "private" } else { "public" }.to_owned());
            let pushed_at = w.pushed_at.as_deref().and_then(parse_timestamp);
            GhListedRepo {
                full_name: w.full_name,
                name: w.name,
                owner: w.owner.login,
                private: w.private,
                visibility,
                default_branch: w.default_branch,
                pushed_at,
                html_url: w.html_url,
            }
        })
        .collect())
}

/// Parses `GET /user/memberships/orgs?state=active` JSON into normalized lowercase
/// active organization logins.
pub fn parse_org_memberships(body: &str) -> Result<BTreeSet<String>, String> {
    let items: Vec<WireOrgMembership> = serde_json::from_str(body).map_err(|e| e.to_string())?;
    let mut orgs = BTreeSet::new();
    for w in items {
        if !w.state.as_deref().is_none_or(|s| s.eq_ignore_ascii_case("active")) {
            continue;
        }
        let login = w.organization.login.trim().to_ascii_lowercase();
        if !login.is_empty() {
            orgs.insert(login);
        }
    }
    Ok(orgs)
}

fn flatten_pages(pages: &[CachedPage]) -> Vec<GhListedRepo> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for page in pages {
        for item in &page.repos {
            if seen.insert(github_copy_key(&item.full_name)) {
                out.push(GhListedRepo::from(item));
            }
        }
    }
    out
}

fn list_url(page: usize) -> String {
    format!("{API}/user/repos?affiliation=owner,organization_member&per_page={PER_PAGE}&page={page}")
}

// ---- matching against local clones ------------------------------------------

/// Canonical lowercase `github.com/{full_name}` key for a GitHub repository.
pub fn github_copy_key(full_name: &str) -> String {
    remote::github_copy_key(full_name)
}

/// Set of lowercase `host/path` keys across all remotes of all local repositories.
pub fn local_remote_keys(repos: &[Repo]) -> HashSet<String> {
    let mut keys = HashSet::new();
    for repo in repos {
        let Some(stats) = repo.stats() else { continue };
        for r in &stats.remotes {
            let Some(url) = remote::parse_url(&r.url) else { continue };
            keys.insert(remote::copy_key(&url));
            if let Some(slug) = remote::github_slug(&url) {
                keys.insert(github_copy_key(&slug));
            }
        }
    }
    keys
}

/// Filters `listed` down to GitHub repositories that have no local clone in `repos`.
pub fn remote_only(listed: &[GhListedRepo], repos: &[Repo]) -> Vec<GhListedRepo> {
    let local = local_remote_keys(repos);
    listed.iter().filter(|r| !local.contains(&github_copy_key(&r.full_name))).cloned().collect()
}

// ---- GitHub client extension ------------------------------------------------

impl GitHub {
    /// Lists repositories for the authenticated account via
    /// `GET /user/repos?affiliation=owner,organization_member&per_page=100&page={n}`.
    ///
    /// When unauthenticated (no `gh` token in memory), returns an empty list cleanly
    /// without making any network request.
    pub fn user_repos(&self, max_age: Duration) -> Result<Fetched<Vec<GhListedRepo>>, Error> {
        let path = self.cache_dir().join(CACHE_FILE);
        let Some(token) = self.current_token() else {
            if path.exists() {
                let _ = std::fs::remove_file(&path);
            }
            return Ok(Fetched { value: Vec::new(), origin: Origin::Cache, fetched_at: UNIX_EPOCH });
        };

        let cached =
            std::fs::read_to_string(&path).ok().and_then(|s| serde_json::from_str::<ListCacheEntry>(&s).ok());
        let stale = |cached: Option<ListCacheEntry>, reason: &str, err: Error| match cached {
            Some(entry) => Ok(Fetched {
                value: flatten_pages(&entry.pages),
                origin: Origin::Stale(reason.to_owned()),
                fetched_at: at(entry.fetched_at),
            }),
            None => Err(err),
        };

        // 1. Fresh enough.
        if let Some(entry) = &cached
            && now_secs().saturating_sub(entry.fetched_at) < max_age.as_secs()
        {
            let entry = cached.unwrap();
            return Ok(Fetched {
                value: flatten_pages(&entry.pages),
                origin: Origin::Cache,
                fetched_at: at(entry.fetched_at),
            });
        }

        // 2. Known rate limit exhausted for authenticated requests.
        if let Some(reset) = self.rate_limited_reset(true) {
            return stale(cached, "rate limited", Error::RateLimited { reset: at(reset) });
        }

        // 3. Conditional paged fetch.
        let mut new_pages: Vec<CachedPage> = Vec::new();
        let mut any_network = false;

        for page in 1..=MAX_PAGES {
            if page > 1
                && let Some(reset) = self.rate_limited_reset(true)
            {
                return stale(cached, "rate limited", Error::RateLimited { reset: at(reset) });
            }
            let url = list_url(page);
            let cached_page = cached.as_ref().and_then(|c| c.pages.get(page - 1));
            let etag = cached_page.and_then(|p| p.etag.as_deref());
            let resp = match self.get_raw(&url, etag, Some(&token)) {
                Ok(resp) => resp,
                Err(msg) => return stale(cached, "offline", Error::Network(msg)),
            };

            match resp.status {
                200 => match parse_user_repos(&resp.body) {
                    Ok(repos) => {
                        any_network = true;
                        let page_len = repos.len();
                        let cached_repos: Vec<CachedListedRepo> = repos.iter().map(CachedListedRepo::from).collect();
                        new_pages.push(CachedPage { etag: resp.etag, repos: cached_repos });
                        if page_len < PER_PAGE {
                            break;
                        }
                    }
                    Err(msg) => return stale(cached, "bad response", Error::Parse(msg)),
                },
                304 => match cached_page {
                    Some(cp) => {
                        let page_len = cp.repos.len();
                        new_pages.push(CachedPage {
                            etag: resp.etag.or_else(|| cp.etag.clone()),
                            repos: cp.repos.clone(),
                        });
                        if page_len < PER_PAGE {
                            break;
                        }
                    }
                    None => return Err(Error::Status(304)),
                },
                403 | 429 if resp.remaining == Some(0) || resp.retry_after.is_some() => {
                    let reset = self.current_reset().unwrap_or_else(|| now_secs() + 60);
                    return stale(cached, "rate limited", Error::RateLimited { reset: at(reset) });
                }
                404 => return Err(Error::NotFound),
                code => return stale(cached, &format!("HTTP {code}"), Error::Status(code)),
            }
        }

        let fetched_at = now_secs();
        let value = flatten_pages(&new_pages);
        let entry = ListCacheEntry { fetched_at, pages: new_pages };
        self.write_json(&path, &entry);
        let origin = if any_network { Origin::Network } else { Origin::NotModified };
        Ok(Fetched { value, origin, fetched_at: at(fetched_at) })
    }

    /// Checks active organization memberships via `GET /user/memberships/orgs?state=active`
    /// using a cached ETag (`org_memberships.json`).
    pub fn org_memberships(&self, max_age: Duration) -> Result<MembershipCheck, Error> {
        let path = self.cache_dir().join(MEMBERSHIPS_CACHE_FILE);
        let Some(token) = self.current_token() else {
            let had_orgs = path.exists()
                && std::fs::read_to_string(&path)
                    .ok()
                    .and_then(|s| serde_json::from_str::<MembershipsCacheEntry>(&s).ok())
                    .is_some_and(|e| !e.orgs.is_empty());
            if had_orgs {
                let _ = std::fs::remove_file(&path);
                let _ = std::fs::remove_file(self.cache_dir().join(CACHE_FILE));
            }
            return Ok(MembershipCheck {
                orgs: BTreeSet::new(),
                changed: had_orgs,
                origin: Origin::Cache,
                fetched_at: UNIX_EPOCH,
            });
        };

        let cached = std::fs::read_to_string(&path)
            .ok()
            .and_then(|s| serde_json::from_str::<MembershipsCacheEntry>(&s).ok());
        let stale = |cached: Option<MembershipsCacheEntry>, reason: &str, err: Error| match cached {
            Some(entry) => Ok(MembershipCheck {
                orgs: entry.orgs,
                changed: false,
                origin: Origin::Stale(reason.to_owned()),
                fetched_at: at(entry.fetched_at),
            }),
            None => Err(err),
        };

        // 1. Fresh enough.
        if let Some(entry) = &cached
            && now_secs().saturating_sub(entry.fetched_at) < max_age.as_secs()
        {
            let entry = cached.unwrap();
            return Ok(MembershipCheck {
                orgs: entry.orgs,
                changed: false,
                origin: Origin::Cache,
                fetched_at: at(entry.fetched_at),
            });
        }

        // 2. Known rate limit exhausted for authenticated requests.
        if let Some(reset) = self.rate_limited_reset(true) {
            return stale(cached, "rate limited", Error::RateLimited { reset: at(reset) });
        }

        // 3. Conditional request.
        let url = format!("{API}/user/memberships/orgs?state=active");
        let etag = cached.as_ref().and_then(|c| c.etag.as_deref());
        let resp = match self.get_raw(&url, etag, Some(&token)) {
            Ok(resp) => resp,
            Err(msg) => return stale(cached, "offline", Error::Network(msg)),
        };

        match resp.status {
            200 => match parse_org_memberships(&resp.body) {
                Ok(orgs) => {
                    let changed = cached.as_ref().is_some_and(|c| c.orgs != orgs);
                    let fetched_at = now_secs();
                    let entry = MembershipsCacheEntry { etag: resp.etag, fetched_at, orgs: orgs.clone() };
                    self.write_json(&path, &entry);
                    Ok(MembershipCheck { orgs, changed, origin: Origin::Network, fetched_at: at(fetched_at) })
                }
                Err(msg) => stale(cached, "bad response", Error::Parse(msg)),
            },
            304 => match cached {
                Some(mut entry) => {
                    entry.fetched_at = now_secs();
                    if resp.etag.is_some() {
                        entry.etag = resp.etag;
                    }
                    self.write_json(&path, &entry);
                    Ok(MembershipCheck {
                        orgs: entry.orgs,
                        changed: false,
                        origin: Origin::NotModified,
                        fetched_at: at(entry.fetched_at),
                    })
                }
                None => Err(Error::Status(304)),
            },
            403 | 429 if resp.remaining == Some(0) || resp.retry_after.is_some() => {
                let reset = self.current_reset().unwrap_or_else(|| now_secs() + 60);
                stale(cached, "rate limited", Error::RateLimited { reset: at(reset) })
            }
            404 => Err(Error::NotFound),
            code => stale(cached, &format!("HTTP {code}"), Error::Status(code)),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::path::PathBuf;
    use std::sync::{Arc, Mutex};

    use super::*;
    use crate::repos::github::{RawResponse, Transport};
    use crate::repos::model::{Changes, Found, Head, IdeSource, Relation, Remote, Stats};

    const SINGLE_PAGE: &str = include_str!("../../tests/fixtures/github/user_repos_single.json");
    const SHRUNK: &str = include_str!("../../tests/fixtures/github/user_repos_shrunk.json");
    const PAGE_1: &str = include_str!("../../tests/fixtures/github/user_repos_page1.json");
    const PAGE_2: &str = include_str!("../../tests/fixtures/github/user_repos_page2.json");
    const ORGS_TWO: &str = include_str!("../../tests/fixtures/github/org_memberships_two.json");
    const ORGS_ONE: &str = include_str!("../../tests/fixtures/github/org_memberships_one.json");
    const RATE_LIMITED: &str = include_str!("../../tests/fixtures/github/rate_limited_403.json");

    const ETAG_1: &str = "W/\"list-page-1-etag\"";
    const ETAG_2: &str = "W/\"list-page-2-etag\"";
    const ETAG_3: &str = "W/\"list-page-3-etag\"";
    const ETAG_M1: &str = "W/\"orgs-etag-1\"";
    const ETAG_M2: &str = "W/\"orgs-etag-2\"";
    const ETAG_M3: &str = "W/\"orgs-etag-3\"";

    type Seen = Vec<(String, Option<String>)>;

    #[derive(Clone, Default)]
    struct Fake {
        script: Arc<Mutex<VecDeque<Result<RawResponse, String>>>>,
        seen: Arc<Mutex<Seen>>,
        tokens: Arc<Mutex<Vec<Option<String>>>>,
    }

    impl Fake {
        fn push(&self, r: Result<RawResponse, String>) -> &Self {
            self.script.lock().unwrap().push_back(r);
            self
        }
        fn requests(&self) -> Seen {
            self.seen.lock().unwrap().clone()
        }
        fn tokens(&self) -> Vec<Option<String>> {
            self.tokens.lock().unwrap().clone()
        }
    }

    impl Transport for Fake {
        fn get(&self, url: &str, etag: Option<&str>, token: Option<&str>) -> Result<RawResponse, String> {
            self.seen.lock().unwrap().push((url.to_owned(), etag.map(str::to_owned)));
            self.tokens.lock().unwrap().push(token.map(str::to_owned));
            self.script.lock().unwrap().pop_front().expect("unscripted request")
        }
    }

    fn resp(status: u16, body: &str) -> RawResponse {
        RawResponse {
            status,
            etag: None,
            remaining: Some(4990),
            limit: Some(5000),
            reset: Some(now_secs() + 3000),
            retry_after: None,
            body: body.to_owned(),
        }
    }

    fn ok_etag(body: &str, etag: &str) -> RawResponse {
        RawResponse { etag: Some(etag.to_owned()), ..resp(200, body) }
    }

    fn rate_limited() -> RawResponse {
        RawResponse { remaining: Some(0), ..resp(403, RATE_LIMITED) }
    }

    struct Env {
        _tmp: tempfile::TempDir,
        dir: PathBuf,
        fake: Fake,
    }

    impl Env {
        fn new() -> Self {
            let tmp = tempfile::tempdir().unwrap();
            let dir = tmp.path().join("cache");
            Env { _tmp: tmp, dir, fake: Fake::default() }
        }

        fn client(&self, token: Option<&str>) -> GitHub {
            let mut gh = GitHub::with_transport(self.dir.clone(), Box::new(self.fake.clone()));
            gh.set_token_source(|| None);
            gh.set_token(token.map(str::to_owned));
            gh
        }

        fn cache_file(&self) -> PathBuf {
            self.dir.join(CACHE_FILE)
        }

        fn memberships_cache_file(&self) -> PathBuf {
            self.dir.join(MEMBERSHIPS_CACHE_FILE)
        }

        fn age_cache(&self, secs: u64) {
            let path = self.cache_file();
            let mut e: ListCacheEntry = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
            e.fetched_at = now_secs() - secs;
            std::fs::write(&path, serde_json::to_vec(&e).unwrap()).unwrap();
        }

        fn age_memberships_cache(&self, secs: u64) {
            let path = self.memberships_cache_file();
            let mut e: MembershipsCacheEntry = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
            e.fetched_at = now_secs() - secs;
            std::fs::write(&path, serde_json::to_vec(&e).unwrap()).unwrap();
        }
    }

    fn local_repo(name: &str, remotes: &[(&str, &str)]) -> Repo {
        let path = PathBuf::from(format!("/demo/workspaces/{name}"));
        let stats = Stats {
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
            remotes: remotes.iter().map(|(n, u)| Remote { name: (*n).into(), url: (*u).into() }).collect(),
            root_commits: vec![],
            read_at: UNIX_EPOCH,
            read_ms: 0,
        };
        Repo {
            found: Found {
                path: path.clone(),
                git_dir: path.join(".git"),
                root: 0,
                ide: None,
                ide_source: IdeSource::None,
                langs: vec![],
            },
            name: name.into(),
            ide: None,
            category: "Products and tools".into(),
            stats: Some(Ok(stats)),
            relation: if remotes.is_empty() { Relation::LocalOnly } else { Relation::GitHub },
            gh: None,
            check: None,
        }
    }

    #[test]
    fn unauthenticated_returns_empty_without_network_call() {
        let env = Env::new();
        let gh = env.client(None);
        let got = gh.user_repos(LIST_MAX_AGE).unwrap();
        assert!(got.value.is_empty());
        assert!(env.fake.requests().is_empty());
        assert!(!env.cache_file().exists());
    }

    #[test]
    fn single_page_parses_fields_and_never_writes_token_to_disk() {
        let env = Env::new();
        env.fake.push(Ok(ok_etag(SINGLE_PAGE, ETAG_1)));
        let gh = env.client(Some("gho_secret_token_999"));
        let got = gh.user_repos(LIST_MAX_AGE).unwrap();
        assert_eq!(got.origin, Origin::Network);
        assert_eq!(got.value.len(), 3);
        assert_eq!(
            got.value[0],
            GhListedRepo {
                full_name: "Northstar-Labs/Sextant-Core".into(),
                name: "Sextant-Core".into(),
                owner: "Northstar-Labs".into(),
                private: true,
                visibility: "private".into(),
                default_branch: "main".into(),
                pushed_at: parse_timestamp("2026-11-18T10:31:40Z"),
                html_url: "https://github.com/Northstar-Labs/Sextant-Core".into(),
            }
        );
        assert_eq!(got.value[1].visibility, "public");
        assert_eq!(got.value[1].default_branch, "trunk");
        assert_eq!(got.value[2].visibility, "private");
        assert_eq!(got.value[2].pushed_at, None);
        assert_eq!(
            env.fake.requests(),
            vec![(
                "https://api.github.com/user/repos?affiliation=owner,organization_member&per_page=100&page=1".into(),
                None,
            )]
        );
        assert_eq!(env.fake.tokens(), vec![Some("gho_secret_token_999".into())]);
        assert_eq!(gh.rate().remaining, Some(4990));
        assert_eq!(gh.rate().limit, Some(5000));

        // Token must never be written to any cache file on disk.
        for entry in std::fs::read_dir(&env.dir).unwrap() {
            let text = std::fs::read_to_string(entry.unwrap().path()).unwrap();
            assert!(!text.contains("gho_secret_token_999"));
        }
    }

    #[test]
    fn paging_fetches_until_page_shorter_than_100() {
        let env = Env::new();
        env.fake.push(Ok(ok_etag(PAGE_1, ETAG_1))).push(Ok(ok_etag(PAGE_2, ETAG_2)));
        let gh = env.client(Some("gho_tok"));
        let got = gh.user_repos(LIST_MAX_AGE).unwrap();
        assert_eq!(got.origin, Origin::Network);
        assert_eq!(got.value.len(), 102);
        assert_eq!(got.value[0].full_name, "northstar-labs/fleet-001");
        assert_eq!(got.value[99].full_name, "northstar-labs/fleet-100");
        assert_eq!(got.value[100].full_name, "northstar-labs/beacon-telemetry");
        assert_eq!(got.value[101].full_name, "cobalt-systems/kestrel-proto");
        assert_eq!(got.value[101].visibility, "internal");
        assert_eq!(
            env.fake.requests(),
            vec![
                (
                    "https://api.github.com/user/repos?affiliation=owner,organization_member&per_page=100&page=1"
                        .into(),
                    None,
                ),
                (
                    "https://api.github.com/user/repos?affiliation=owner,organization_member&per_page=100&page=2"
                        .into(),
                    None,
                ),
            ]
        );

        // Fresh cache serves immediately without requests.
        let cached = gh.user_repos(LIST_MAX_AGE).unwrap();
        assert_eq!(cached.origin, Origin::Cache);
        assert_eq!(cached.value, got.value);
        assert_eq!(env.fake.requests().len(), 2);
    }

    #[test]
    fn exact_100_page_fetches_empty_second_page_and_stops() {
        let env = Env::new();
        env.fake.push(Ok(ok_etag(PAGE_1, ETAG_1))).push(Ok(ok_etag("[]", ETAG_2)));
        let gh = env.client(Some("gho_tok"));
        let got = gh.user_repos(LIST_MAX_AGE).unwrap();
        assert_eq!(got.origin, Origin::Network);
        assert_eq!(got.value.len(), 100);
        assert_eq!(env.fake.requests().len(), 2);
    }

    #[test]
    fn etags_sent_across_pages_and_304_reuses_cache() {
        let env = Env::new();
        env.fake
            .push(Ok(ok_etag(PAGE_1, ETAG_1)))
            .push(Ok(ok_etag(PAGE_2, ETAG_2)))
            .push(Ok(resp(304, "")))
            .push(Ok(resp(304, "")));
        let gh = env.client(Some("gho_tok"));
        let first = gh.user_repos(LIST_MAX_AGE).unwrap();
        assert_eq!(first.value.len(), 102);

        // Age cache past 5 minutes (300s).
        env.age_cache(305);
        let second = gh.user_repos(LIST_MAX_AGE).unwrap();
        assert_eq!(second.origin, Origin::NotModified);
        assert_eq!(second.value, first.value);
        let reqs = env.fake.requests();
        assert_eq!(reqs.len(), 4);
        assert_eq!(reqs[2].1.as_deref(), Some(ETAG_1));
        assert_eq!(reqs[3].1.as_deref(), Some(ETAG_2));

        // fetched_at was refreshed so the next call hits cache without network.
        let third = gh.user_repos(LIST_MAX_AGE).unwrap();
        assert_eq!(third.origin, Origin::Cache);
        assert_eq!(env.fake.requests().len(), 4);
    }

    #[test]
    fn rate_limit_and_offline_fall_back_to_stale_cache() {
        let env = Env::new();
        env.fake
            .push(Ok(ok_etag(SINGLE_PAGE, ETAG_1)))
            .push(Err("offline".into()))
            .push(Ok(rate_limited()));
        let gh = env.client(Some("gho_tok"));
        let first = gh.user_repos(LIST_MAX_AGE).unwrap();
        env.age_cache(950);

        let offline = gh.user_repos(LIST_MAX_AGE).unwrap();
        assert_eq!(offline.origin, Origin::Stale("offline".into()));
        assert_eq!(offline.value, first.value);

        let limited = gh.user_repos(LIST_MAX_AGE).unwrap();
        assert_eq!(limited.origin, Origin::Stale("rate limited".into()));
        assert_eq!(limited.value, first.value);
        assert_eq!(gh.rate().remaining, Some(0));

        // Known exhausted limit prevents further requests.
        let blocked = gh.user_repos(LIST_MAX_AGE).unwrap();
        assert_eq!(blocked.origin, Origin::Stale("rate limited".into()));
        assert_eq!(env.fake.requests().len(), 3);
    }

    #[test]
    fn matches_ssh_https_case_git_suffix_and_secondary_remotes() {
        let mut listed = parse_user_repos(SINGLE_PAGE).unwrap();
        listed.extend(parse_user_repos(PAGE_2).unwrap());
        listed.push(GhListedRepo {
            full_name: "northstar-labs/harbor-proxy".into(),
            name: "harbor-proxy".into(),
            owner: "northstar-labs".into(),
            private: false,
            visibility: "public".into(),
            default_branch: "main".into(),
            pushed_at: None,
            html_url: "https://github.com/northstar-labs/harbor-proxy".into(),
        });
        listed.push(GhListedRepo {
            full_name: "example-org/solstice-docs".into(),
            name: "solstice-docs".into(),
            owner: "example-org".into(),
            private: false,
            visibility: "public".into(),
            default_branch: "main".into(),
            pushed_at: None,
            html_url: "https://github.com/example-org/solstice-docs".into(),
        });

        let locals = vec![
            // SSH SCP syntax + lowercase vs mixed-case full_name + .git suffix
            local_repo("sextant-core", &[("origin", "git@github.com:northstar-labs/sextant-core.git")]),
            // HTTPS without .git + mixed case host/path
            local_repo("orbit-scheduler", &[("origin", "https://GitHub.com/NORTHSTAR-LABS/ORBIT-SCHEDULER")]),
            // Secondary (upstream) remote with ssh:// URL and port
            local_repo(
                "harbor-fork",
                &[
                    ("origin", "https://git.overleaf.example/123456"),
                    ("upstream", "ssh://git@github.com:22/Northstar-Labs/Harbor-Proxy.git"),
                ],
            ),
            // ssh.github.com variant
            local_repo("solstice-docs", &[("origin", "ssh://git@ssh.github.com:443/example-org/solstice-docs.git")]),
            // Local-only repo (no remotes)
            local_repo("meridian-sim", &[]),
        ];

        let remaining = remote_only(&listed, &locals);
        let names: Vec<&str> = remaining.iter().map(|r| r.full_name.as_str()).collect();
        assert_eq!(
            names,
            vec![
                "example-org/empty-draft",
                "northstar-labs/beacon-telemetry",
                "cobalt-systems/kestrel-proto",
            ]
        );
    }

    #[test]
    fn shrinking_list_single_page_and_multi_page_drop_removed_repos() {
        // Single-page shrink: 3 repos -> 2 repos with a new ETag.
        let env = Env::new();
        env.fake.push(Ok(ok_etag(SINGLE_PAGE, ETAG_1))).push(Ok(ok_etag(SHRUNK, ETAG_2)));
        let gh = env.client(Some("gho_tok"));
        let first = gh.user_repos(LIST_MAX_AGE).unwrap();
        assert_eq!(first.value.len(), 3);
        assert!(first.value.iter().any(|r| r.full_name == "example-org/empty-draft"));

        env.age_cache(305);
        let shrunk = gh.user_repos(LIST_MAX_AGE).unwrap();
        assert_eq!(shrunk.origin, Origin::Network);
        assert_eq!(shrunk.value.len(), 2);
        assert!(!shrunk.value.iter().any(|r| r.full_name == "example-org/empty-draft"));
        assert_eq!(env.fake.requests()[1].1.as_deref(), Some(ETAG_1));

        // Multi-page shrink: 2 pages (102 repos) -> 1 page (2 repos), dropping cached page 2.
        let env = Env::new();
        env.fake
            .push(Ok(ok_etag(PAGE_1, ETAG_1)))
            .push(Ok(ok_etag(PAGE_2, ETAG_2)))
            .push(Ok(ok_etag(SHRUNK, ETAG_3)));
        let gh = env.client(Some("gho_tok"));
        let full = gh.user_repos(LIST_MAX_AGE).unwrap();
        assert_eq!(full.value.len(), 102);
        assert!(full.value.iter().any(|r| r.full_name == "cobalt-systems/kestrel-proto"));

        let reduced = gh.user_repos(Duration::ZERO).unwrap();
        assert_eq!(reduced.origin, Origin::Network);
        assert_eq!(reduced.value.len(), 2);
        assert!(!reduced.value.iter().any(|r| r.full_name == "cobalt-systems/kestrel-proto"));
        assert_eq!(env.fake.requests().len(), 3, "page 2 must not be fetched once page 1 is shorter than 100");
        assert_eq!(env.fake.requests()[2].1.as_deref(), Some(ETAG_1));

        // Cached disk entry now holds only the 1-page shrunken result.
        let cached = gh.user_repos(LIST_MAX_AGE).unwrap();
        assert_eq!(cached.origin, Origin::Cache);
        assert_eq!(cached.value.len(), 2);
    }

    #[test]
    fn unchanged_list_honors_5_minute_cache_age_and_304() {
        assert_eq!(LIST_MAX_AGE, Duration::from_secs(300));
        let env = Env::new();
        env.fake.push(Ok(ok_etag(SINGLE_PAGE, ETAG_1))).push(Ok(resp(304, "")));
        let gh = env.client(Some("gho_tok"));
        let first = gh.user_repos(LIST_MAX_AGE).unwrap();
        assert_eq!(first.origin, Origin::Network);

        // Under 5 minutes (290s) hits cache with zero requests.
        env.age_cache(290);
        let hit = gh.user_repos(LIST_MAX_AGE).unwrap();
        assert_eq!(hit.origin, Origin::Cache);
        assert_eq!(hit.value, first.value);
        assert_eq!(env.fake.requests().len(), 1);

        // Past 5 minutes (305s) sends If-None-Match and reuses cache on 304.
        env.age_cache(305);
        let revalidated = gh.user_repos(LIST_MAX_AGE).unwrap();
        assert_eq!(revalidated.origin, Origin::NotModified);
        assert_eq!(revalidated.value, first.value);
        assert_eq!(env.fake.requests().len(), 2);
        assert_eq!(env.fake.requests()[1].1.as_deref(), Some(ETAG_1));
    }

    #[test]
    fn refresh_with_zero_max_age_sends_cached_etags_across_all_pages() {
        let env = Env::new();
        env.fake
            .push(Ok(ok_etag(PAGE_1, ETAG_1)))
            .push(Ok(ok_etag(PAGE_2, ETAG_2)))
            .push(Ok(resp(304, "")))
            .push(Ok(resp(304, "")));
        let gh = env.client(Some("gho_tok"));
        let first = gh.user_repos(LIST_MAX_AGE).unwrap();
        assert_eq!(first.value.len(), 102);

        // Immediately (age 0s), Duration::ZERO ignores LIST_MAX_AGE but sends both cached ETags.
        let refreshed = gh.user_repos(Duration::ZERO).unwrap();
        assert_eq!(refreshed.origin, Origin::NotModified);
        assert_eq!(refreshed.value, first.value);
        let reqs = env.fake.requests();
        assert_eq!(reqs.len(), 4);
        assert_eq!(reqs[2].1.as_deref(), Some(ETAG_1));
        assert_eq!(reqs[3].1.as_deref(), Some(ETAG_2));
    }

    #[test]
    fn org_memberships_tracks_changes_etags_304_and_signout_cleanup() {
        assert_eq!(MEMBERSHIPS_EVERY, Duration::from_secs(120));

        // parse_org_memberships filters non-active and blank entries and lowercases logins.
        let parsed = parse_org_memberships(
            r#"[
                {"state":"active","organization":{"login":" Northstar-Labs "}},
                {"state":"pending","organization":{"login":"invited-org"}},
                {"state":"active","organization":{"login":"  "}},
                {"organization":{"login":"Cobalt-Systems"}}
            ]"#,
        )
        .unwrap();
        assert_eq!(parsed, BTreeSet::from(["cobalt-systems".to_owned(), "northstar-labs".to_owned()]));

        // Signed-out with no cache makes zero network calls and creates no directory.
        let env = Env::new();
        let anon = env.client(None);
        let empty = anon.org_memberships(MEMBERSHIPS_EVERY).unwrap();
        assert!(empty.orgs.is_empty());
        assert!(!empty.changed);
        assert_eq!(empty.origin, Origin::Cache);
        assert!(env.fake.requests().is_empty());
        assert!(!env.dir.exists());

        // Seed two active organizations.
        env.fake
            .push(Ok(ok_etag(ORGS_TWO, ETAG_M1)))
            .push(Ok(resp(304, "")))
            .push(Ok(ok_etag(ORGS_TWO, ETAG_M1)))
            .push(Ok(ok_etag(ORGS_ONE, ETAG_M2)))
            .push(Ok(ok_etag(ORGS_TWO, ETAG_M3)))
            .push(Ok(ok_etag(SINGLE_PAGE, ETAG_1)));
        let gh = env.client(Some("gho_tok"));
        let first = gh.org_memberships(MEMBERSHIPS_EVERY).unwrap();
        assert_eq!(first.origin, Origin::Network);
        assert!(!first.changed, "first check has no previous cache to differ from");
        assert_eq!(first.orgs, BTreeSet::from(["cobalt-systems".to_owned(), "northstar-labs".to_owned()]));
        assert_eq!(
            env.fake.requests()[0],
            ("https://api.github.com/user/memberships/orgs?state=active".into(), None),
        );

        // Fresh cache hit within 2 minutes.
        let hit = gh.org_memberships(MEMBERSHIPS_EVERY).unwrap();
        assert_eq!(hit.origin, Origin::Cache);
        assert!(!hit.changed);
        assert_eq!(env.fake.requests().len(), 1);

        // After 2 minutes, sends If-None-Match and returns changed: false on 304.
        env.age_memberships_cache(125);
        let not_mod = gh.org_memberships(MEMBERSHIPS_EVERY).unwrap();
        assert_eq!(not_mod.origin, Origin::NotModified);
        assert!(!not_mod.changed);
        assert_eq!(env.fake.requests()[1].1.as_deref(), Some(ETAG_M1));

        // 200 with identical org set reports changed: false.
        let same = gh.org_memberships(Duration::ZERO).unwrap();
        assert_eq!(same.origin, Origin::Network);
        assert!(!same.changed);
        assert_eq!(env.fake.requests()[2].1.as_deref(), Some(ETAG_M1));

        // 200 with an org removed reports changed: true.
        let removed = gh.org_memberships(Duration::ZERO).unwrap();
        assert_eq!(removed.origin, Origin::Network);
        assert!(removed.changed);
        assert_eq!(removed.orgs, BTreeSet::from(["northstar-labs".to_owned()]));
        assert_eq!(env.fake.requests()[3].1.as_deref(), Some(ETAG_M1));

        // 200 with an org added back reports changed: true and sends updated ETag.
        let added = gh.org_memberships(Duration::ZERO).unwrap();
        assert_eq!(added.origin, Origin::Network);
        assert!(added.changed);
        assert_eq!(added.orgs, BTreeSet::from(["cobalt-systems".to_owned(), "northstar-labs".to_owned()]));
        assert_eq!(env.fake.requests()[4].1.as_deref(), Some(ETAG_M2));

        // Populate user_repos.json, then sign out: org_memberships removes both cache files and reports changed: true.
        gh.user_repos(LIST_MAX_AGE).unwrap();
        assert!(env.cache_file().exists());
        assert!(env.memberships_cache_file().exists());

        let signed_out = env.client(None);
        let cleared = signed_out.org_memberships(Duration::ZERO).unwrap();
        assert!(cleared.orgs.is_empty());
        assert!(cleared.changed);
        assert!(!env.memberships_cache_file().exists());
        assert!(!env.cache_file().exists());

        // Signed-out user_repos also removes a stale user_repos.json on disk.
        env.fake.push(Ok(ok_etag(SINGLE_PAGE, ETAG_1)));
        gh.user_repos(LIST_MAX_AGE).unwrap();
        assert!(env.cache_file().exists());
        let cleared_list = signed_out.user_repos(LIST_MAX_AGE).unwrap();
        assert!(cleared_list.value.is_empty());
        assert!(!env.cache_file().exists());
    }
}
