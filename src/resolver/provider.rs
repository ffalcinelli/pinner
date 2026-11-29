use crate::core::{BranchName, DependencyName, DependencyRef};
use crate::error::PinnerError;
use crate::resolver::azure::ReqwestAzureProvider;
use crate::resolver::bitbucket::ReqwestBitbucketProvider;
use crate::resolver::circleci::ReqwestCircleCiProvider;
use crate::resolver::forgejo::ReqwestForgejoProvider;
use crate::resolver::github::ReqwestGithubProvider;
use crate::resolver::gitlab::ReqwestGitLabProvider;
use async_trait::async_trait;
use moka::future::Cache;
use reqwest::header::{HeaderMap, HeaderValue, AUTHORIZATION};
use reqwest_middleware::{ClientBuilder, ClientWithMiddleware};
use reqwest_retry::{policies::ExponentialBackoff, RetryTransientMiddleware};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

/// Trait for interacting with a remote provider (GitHub, Bitbucket, etc.).
///
/// Providers are responsible for translating human-readable tags and branches into
/// immutable commit SHAs, and for discovering latest versions.
#[cfg_attr(test, mockall::automock)]
#[async_trait]
pub trait RemoteProvider: Send + Sync {
    /// Fetches the commit SHA for a given action and tag/branch.
    async fn get_commit_sha(
        &self,
        action: &DependencyName,
        tag: &str,
        key: &str,
    ) -> Result<DependencyRef, PinnerError>;

    /// Fetches the latest release tag for a given action.
    ///
    /// If no official releases are found, it should fall back to the default branch.
    async fn get_latest_release(
        &self,
        action: &DependencyName,
        key: &str,
    ) -> Result<String, PinnerError>;

    /// Fetches all tags for a given action, sorted by version or date if possible.
    async fn list_tags(
        &self,
        action: &DependencyName,
        key: &str,
    ) -> Result<Vec<String>, PinnerError>;

    /// Fetches the default branch for a given action (e.g., "main" or "master").
    async fn get_default_branch(
        &self,
        action: &DependencyName,
        key: &str,
    ) -> Result<BranchName, PinnerError>;
}

/// Timeout for a whole HTTP request, so a stalled server cannot hang a run.
pub(crate) const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
/// Timeout for establishing a connection.
pub(crate) const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// Returns a `reqwest` client builder with the defaults every pinner client uses:
/// the `pinner` User-Agent, plus request and connect timeouts.
pub(crate) fn http_client_builder() -> reqwest::ClientBuilder {
    reqwest::Client::builder()
        .user_agent(concat!("pinner/", env!("CARGO_PKG_VERSION")))
        .timeout(REQUEST_TIMEOUT)
        .connect_timeout(CONNECT_TIMEOUT)
}

/// Retry strategy for [`with_retries`]: the default transient-error policy, except
/// that `429 Too Many Requests` is left to [`RateLimitMiddleware`], which honors
/// `retry-after`. Retrying it here as well would multiply the attempts.
struct TransientExceptRateLimit;

impl reqwest_retry::RetryableStrategy for TransientExceptRateLimit {
    fn handle(
        &self,
        res: &Result<reqwest::Response, reqwest_middleware::Error>,
    ) -> Option<reqwest_retry::Retryable> {
        match res {
            Ok(resp) if resp.status() == reqwest::StatusCode::TOO_MANY_REQUESTS => {
                Some(reqwest_retry::Retryable::Fatal)
            }
            _ => reqwest_retry::DefaultRetryableStrategy.handle(res),
        }
    }
}

/// Wraps a client in pinner's standard middleware: [`RateLimitMiddleware`] around
/// three retries with exponential backoff for transient network and server errors.
pub(crate) fn with_retries(client: reqwest::Client) -> ClientWithMiddleware {
    let retry_policy = ExponentialBackoff::builder().build_with_max_retries(3);
    ClientBuilder::new(client)
        .with(RateLimitMiddleware)
        .with(RetryTransientMiddleware::new_with_policy_and_strategy(
            retry_policy,
            TransientExceptRateLimit,
        ))
        .build()
}

/// Rejects a repository name or ref that could change the meaning of the API URL
/// it is interpolated into.
///
/// Both come from scanned YAML, so a value such as `v1/../../other/repo/commits/main`
/// could otherwise make an authenticated request for a different repository, and
/// `?` or `#` would truncate the path. Valid git refs and repository names never
/// contain these characters.
pub(crate) fn validate_url_component(kind: &str, value: &str) -> Result<(), PinnerError> {
    let unsafe_char = value
        .chars()
        .any(|c| c.is_whitespace() || c.is_control() || matches!(c, '?' | '#' | '%' | '\\'));
    let traversal = value.split('/').any(|seg| seg == ".." || seg == ".");
    if value.is_empty() || unsafe_char || traversal {
        return Err(PinnerError::Api(format!(
            "Refusing to resolve {} '{}': it contains characters that are not allowed",
            kind, value
        )));
    }
    Ok(())
}

/// Percent-encodes every byte outside the RFC 3986 unreserved set, so the value
/// can be used as a single URL path segment (e.g. a GitLab ref `release/1.0`
/// becomes `release%2F1.0`).
pub(crate) fn encode_path_segment(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for b in value.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{:02X}", b));
        }
    }
    out
}

/// A decorator that adds caching to any [`RemoteProvider`].
///
/// It uses the `moka` library for high-performance, asynchronous in-memory caching,
/// and `cacache` for persistent disk-based caching.
/// This significantly reduces the number of API calls when the same dependency
/// is used multiple times across different files in a project, and across different runs.
pub struct CachedProvider<T: RemoteProvider> {
    inner: T,
    sha_cache: Cache<(DependencyName, String, String), DependencyRef>,
    release_cache: Cache<(DependencyName, String), String>,
    branch_cache: Cache<(DependencyName, String), BranchName>,
    /// Tag lists, kept in memory only (a fresh list per run) and shared by
    /// concurrent lookups, e.g. `checkout@v3` and `checkout@v4` upgraded together.
    tags_cache: Cache<(DependencyName, String), Arc<Vec<String>>>,
    disk_cache_path: Option<PathBuf>,
    namespace: String,
    offline: bool,
    ttl: Duration,
}

impl<T: RemoteProvider> CachedProvider<T> {
    /// Wraps a provider with a cache.
    ///
    /// Default TTL for memory caches is 1 hour. Persistent disk cache is stored in the provided path if any.
    pub fn new(inner: T, disk_cache_path: Option<PathBuf>, offline: bool, ttl: Duration) -> Self {
        let memory_ttl = if ttl > Duration::from_secs(0) {
            ttl
        } else {
            Duration::from_secs(1)
        };
        Self {
            inner,
            sha_cache: Cache::builder()
                .max_capacity(1000)
                .time_to_live(memory_ttl)
                .build(),
            release_cache: Cache::builder()
                .max_capacity(500)
                .time_to_live(memory_ttl)
                .build(),
            branch_cache: Cache::builder()
                .max_capacity(500)
                .time_to_live(memory_ttl)
                .build(),
            tags_cache: Cache::builder()
                .max_capacity(200)
                .time_to_live(memory_ttl)
                .build(),
            disk_cache_path,
            namespace: String::new(),
            offline,
            ttl,
        }
    }

    /// Scopes disk cache entries to `namespace`, typically derived from the configured
    /// provider URLs, so results cached for one host (e.g. github.com) are never served
    /// for another (e.g. a GitHub Enterprise instance) with the same repository names.
    pub fn with_namespace(mut self, namespace: impl Into<String>) -> Self {
        self.namespace = namespace.into();
        self
    }

    fn disk_key(&self, kind: &str, parts: &[&str]) -> String {
        let mut key = String::new();
        if !self.namespace.is_empty() {
            key.push_str(&self.namespace);
            key.push('|');
        }
        key.push_str(kind);
        for part in parts {
            key.push(':');
            key.push_str(part);
        }
        key
    }

    /// Reads from the disk cache, returning the decoded value if it's within TTL.
    async fn try_read_disk_cache(&self, disk_key: &str) -> Option<String> {
        if let Some(path) = &self.disk_cache_path {
            if let Ok(data) = cacache::read(path, disk_key).await {
                return decode_cached_value(&data, self.ttl);
            }
        }
        None
    }
}

pub(crate) fn encode_cached_value(value: &str) -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    format!("{}:{}", now, value)
}

pub(crate) fn decode_cached_value(data: &[u8], ttl: Duration) -> Option<String> {
    let s = String::from_utf8_lossy(data);
    let parts: Vec<&str> = s.splitn(2, ':').collect();
    if parts.len() == 2 {
        if let Ok(timestamp) = parts[0].parse::<u64>() {
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs();
            if now >= timestamp && now - timestamp < ttl.as_secs() {
                return Some(parts[1].to_string());
            }
        }
    }
    None
}

#[async_trait]
impl<T: RemoteProvider> RemoteProvider for CachedProvider<T> {
    async fn get_commit_sha(
        &self,
        action: &DependencyName,
        tag: &str,
        key: &str,
    ) -> Result<DependencyRef, PinnerError> {
        let mem_key = (action.clone(), tag.to_string(), key.to_string());
        let disk_key = self.disk_key("sha", &[&action.0, tag, key]);
        if self.ttl > Duration::from_secs(0) {
            if let Some(sha) = self.sha_cache.get(&mem_key).await {
                return Ok(sha);
            }

            // Try disk cache
            if let Some(val) = self.try_read_disk_cache(&disk_key).await {
                let sha = DependencyRef::from(val);
                self.sha_cache.insert(mem_key, sha.clone()).await;
                return Ok(sha);
            }
        }

        if self.offline {
            return Err(PinnerError::Offline(format!(
                "Network request for commit SHA of {}@{} is disabled in offline mode",
                action, tag
            )));
        }

        let sha = self.inner.get_commit_sha(action, tag, key).await?;

        // Update caches
        if self.ttl > Duration::from_secs(0) {
            self.sha_cache.insert(mem_key, sha.clone()).await;
            if let Some(path) = &self.disk_cache_path {
                let encoded = encode_cached_value(&sha.to_string());
                let _ = cacache::write(path, &disk_key, encoded.as_bytes()).await;
            }
        }

        Ok(sha)
    }

    async fn get_latest_release(
        &self,
        action: &DependencyName,
        key: &str,
    ) -> Result<String, PinnerError> {
        let mem_key = (action.clone(), key.to_string());
        let disk_key = self.disk_key("release", &[&action.0, key]);
        if self.ttl > Duration::from_secs(0) {
            if let Some(tag) = self.release_cache.get(&mem_key).await {
                return Ok(tag);
            }

            // Try disk cache
            if let Some(val) = self.try_read_disk_cache(&disk_key).await {
                self.release_cache.insert(mem_key, val.clone()).await;
                return Ok(val);
            }
        }

        if self.offline {
            return Err(PinnerError::Offline(format!(
                "Network request for latest release of {} is disabled in offline mode",
                action
            )));
        }

        let tag = self.inner.get_latest_release(action, key).await?;

        // Update caches
        if self.ttl > Duration::from_secs(0) {
            self.release_cache.insert(mem_key, tag.clone()).await;
            if let Some(path) = &self.disk_cache_path {
                let encoded = encode_cached_value(&tag);
                let _ = cacache::write(path, &disk_key, encoded.as_bytes()).await;
            }
        }

        Ok(tag)
    }

    async fn list_tags(
        &self,
        action: &DependencyName,
        key: &str,
    ) -> Result<Vec<String>, PinnerError> {
        if self.offline {
            return Err(PinnerError::Offline(format!(
                "Network request for listing tags of {} is disabled in offline mode",
                action
            )));
        }
        // Tag lists are not cached on disk, to avoid stale version lists.
        let mem_key = (action.clone(), key.to_string());
        let tags = self
            .tags_cache
            .try_get_with(mem_key, async {
                self.inner.list_tags(action, key).await.map(Arc::new)
            })
            .await
            .map_err(|e| e.duplicate())?;
        Ok(tags.as_ref().clone())
    }

    async fn get_default_branch(
        &self,
        action: &DependencyName,
        key: &str,
    ) -> Result<BranchName, PinnerError> {
        let mem_key = (action.clone(), key.to_string());
        let disk_key = self.disk_key("branch", &[&action.0, key]);
        if self.ttl > Duration::from_secs(0) {
            if let Some(branch) = self.branch_cache.get(&mem_key).await {
                return Ok(branch);
            }

            // Try disk cache
            if let Some(val) = self.try_read_disk_cache(&disk_key).await {
                let branch = BranchName(val);
                self.branch_cache.insert(mem_key, branch.clone()).await;
                return Ok(branch);
            }
        }

        if self.offline {
            return Err(PinnerError::Offline(format!(
                "Network request for default branch of {} is disabled in offline mode",
                action
            )));
        }

        let branch = self.inner.get_default_branch(action, key).await?;

        // Update caches
        if self.ttl > Duration::from_secs(0) {
            self.branch_cache.insert(mem_key, branch.clone()).await;
            if let Some(path) = &self.disk_cache_path {
                let encoded = encode_cached_value(&branch.0);
                let _ = cacache::write(path, &disk_key, encoded.as_bytes()).await;
            }
        }

        Ok(branch)
    }
}

/// Returns true if the status and headers mark the response as rate limited:
/// a 429, or a 403 with an exhausted quota or a `retry-after` header. Other
/// 403s are permission errors and are not worth retrying.
fn is_rate_limited(status: reqwest::StatusCode, headers: &HeaderMap) -> bool {
    match status.as_u16() {
        429 => true,
        403 => {
            headers.contains_key("retry-after")
                || ["x-ratelimit-remaining", "ratelimit-remaining"]
                    .iter()
                    .any(|h| headers.get(*h).is_some_and(|v| v == "0"))
        }
        _ => false,
    }
}

/// The longest `RateLimitMiddleware` waits before retrying a rate-limited request.
const MAX_RATE_LIMIT_WAIT_SECS: u64 = 15;

/// Retries rate-limited requests (three attempts in total), waiting as long as `retry-after`
/// or `x-ratelimit-reset` asks when that fits within `MAX_RATE_LIMIT_WAIT_SECS`.
pub struct RateLimitMiddleware;

#[async_trait]
impl reqwest_middleware::Middleware for RateLimitMiddleware {
    async fn handle(
        &self,
        req: reqwest::Request,
        extensions: &mut http::Extensions,
        next: reqwest_middleware::Next<'_>,
    ) -> reqwest_middleware::Result<reqwest::Response> {
        let mut attempts = 0;
        loop {
            let req_to_send = req.try_clone().ok_or_else(|| {
                reqwest_middleware::Error::middleware(std::io::Error::other(
                    "Request is not cloneable",
                ))
            })?;

            let res = next.clone().run(req_to_send, extensions).await;
            match &res {
                Ok(resp) if is_rate_limited(resp.status(), resp.headers()) => {
                    attempts += 1;
                    if attempts >= 3 {
                        return res;
                    }

                    let mut delay_secs = 2;

                    if let Some(retry_after) = resp.headers().get("retry-after") {
                        if let Ok(retry_str) = retry_after.to_str() {
                            if let Ok(secs) = retry_str.parse::<u64>() {
                                delay_secs = secs;
                            }
                        }
                    } else if let Some(reset) = resp.headers().get("x-ratelimit-reset") {
                        if let Ok(reset_str) = reset.to_str() {
                            if let Ok(ts) = reset_str.parse::<i64>() {
                                let now = jiff::Timestamp::now().as_second();
                                if ts > now {
                                    delay_secs = (ts - now) as u64;
                                }
                            }
                        }
                    }

                    // A reset further away than we are willing to wait (e.g. an exhausted
                    // hourly quota) will not clear between attempts: fail fast so the
                    // caller can report when the limit resets.
                    if delay_secs > MAX_RATE_LIMIT_WAIT_SECS {
                        return res;
                    }

                    tracing::warn!(
                        "Hit rate limit or abuse detection (HTTP {}). Retrying in {} seconds (attempt {}/3)...",
                        resp.status(),
                        delay_secs,
                        attempts
                    );

                    tokio::time::sleep(std::time::Duration::from_secs(delay_secs)).await;
                }
                _ => return res,
            }
        }
    }
}

/// Shared HTTP client logic for repository providers.
///
/// It encapsulates:
/// - User-Agent and Authorization headers.
/// - Retry policies (exponential backoff).
/// - Centralized error handling for rate limits and common API failures.
pub struct BaseHttpClient {
    pub client: ClientWithMiddleware,
    pub base_url: String,
    /// Environment variable the token is read from, named in error messages.
    pub token_env_var: String,
    /// Whether requests are authenticated.
    pub has_token: bool,
}

impl BaseHttpClient {
    /// Creates a new `BaseHttpClient`.
    ///
    /// It automatically injects an API token if provided explicitly or via an environment variable.
    pub fn new(
        base_url: String,
        token: Option<String>,
        token_prefix: &str,
        env_var: &str,
    ) -> Result<Self, PinnerError> {
        let mut h = HeaderMap::new();

        // Precedence: explicit token > environment variable. Blank tokens (e.g. an
        // unset CI secret) count as no token.
        let token = token
            .or_else(|| std::env::var(env_var).ok())
            .map(|t| t.trim().to_string())
            .filter(|t| !t.is_empty());

        if let Some(t) = token {
            let auth_val = if token_prefix.is_empty() {
                t
            } else {
                format!("{} {}", token_prefix, t)
            };
            match HeaderValue::from_str(&auth_val) {
                Ok(auth) => {
                    h.insert(AUTHORIZATION, auth);
                }
                Err(_) => tracing::warn!(
                    "Ignoring {} token: it contains characters not allowed in an HTTP header",
                    env_var
                ),
            }
        }
        let has_token = h.contains_key(AUTHORIZATION);

        let reqwest_client = http_client_builder()
            .default_headers(h)
            .build()
            .map_err(|e| PinnerError::Api(format!("Failed to build reqwest client: {}", e)))?;

        let client = with_retries(reqwest_client);

        Ok(Self {
            client,
            base_url,
            token_env_var: env_var.to_string(),
            has_token,
        })
    }

    /// Describes where the token can be configured, e.g.
    /// `--github-token, GITHUB_TOKEN or github_token in .pinner.toml`.
    fn token_sources(&self) -> String {
        let key = self.token_env_var.to_lowercase();
        format!(
            "--{}, {} or {} in .pinner.toml",
            key.replace('_', "-"),
            self.token_env_var,
            key
        )
    }

    /// Converts a `reqwest::Response` into a `PinnerError`.
    ///
    /// It specifically detects rate limiting (429, a 403 with an exhausted quota or
    /// `retry-after`, or a 403 whose body mentions a rate limit, as GitHub's secondary
    /// limits may send no headers) and attempts to parse the `x-ratelimit-reset` or
    /// `retry-after` headers to provide helpful feedback. Other 401/403 responses are
    /// reported as authentication failures.
    pub async fn handle_error(
        &self,
        resp: reqwest::Response,
        action: &DependencyName,
    ) -> PinnerError {
        use std::fmt::Write;
        let status = resp.status();
        let headers = resp.headers().clone();
        let is_rate_limit = is_rate_limited(status, &headers)
            || (status.as_u16() == 403
                && resp
                    .text()
                    .await
                    .is_ok_and(|body| body.to_lowercase().contains("rate limit")));
        match status.as_u16() {
            _ if is_rate_limit => {
                let mut msg = format!(
                    "API rate limit exceeded (HTTP {}) at {}.",
                    status, self.base_url
                );

                // Try to parse the reset timestamp from various headers used by different providers.
                if let Some(reset) = headers.get("x-ratelimit-reset") {
                    if let Ok(reset_str) = reset.to_str() {
                        if let Ok(ts) = reset_str.parse::<i64>() {
                            if let Ok(dt) = jiff::Timestamp::from_second(ts) {
                                let _ = write!(
                                    msg,
                                    " Rate limit resets at {}.",
                                    dt.strftime("%Y-%m-%d %H:%M:%S UTC")
                                );
                            }
                        }
                    }
                } else if let Some(retry) = headers.get("retry-after") {
                    if let Ok(retry_str) = retry.to_str() {
                        let _ = write!(msg, " Retry after {} seconds.", retry_str);
                    }
                }

                if !self.has_token {
                    let _ = write!(msg, " Set {} to increase limits.", self.token_env_var);
                }

                PinnerError::RateLimit(msg)
            }
            401 | 403 if self.has_token => PinnerError::Authentication(format!(
                "HTTP {} at {}: the token (from {}) was rejected for {}",
                status,
                self.base_url,
                self.token_sources(),
                action
            )),
            401 | 403 => PinnerError::Authentication(format!(
                "HTTP {} at {}: {} requires authentication. Set {}",
                status, self.base_url, action, self.token_env_var
            )),
            _ => PinnerError::Api(format!(
                "HTTP {}: Error for action {} at {}",
                status, action, self.base_url
            )),
        }
    }
}

/// Maximum number of pages fetched from a paginated list endpoint.
pub(crate) const MAX_PAGES: usize = 10;

/// Returns the `rel="next"` target of an RFC 8288 `Link` header, as sent by the
/// GitHub, GitLab and Forgejo list endpoints.
fn next_page_link(headers: &HeaderMap) -> Option<String> {
    let link = headers.get(reqwest::header::LINK)?.to_str().ok()?;
    link.split(',').find_map(|part| {
        let (target, params) = part.split_once(';')?;
        params
            .split(';')
            .any(|p| p.trim().eq_ignore_ascii_case(r#"rel="next""#))
            .then(|| {
                target
                    .trim()
                    .trim_start_matches('<')
                    .trim_end_matches('>')
                    .to_string()
            })
    })
}

impl BaseHttpClient {
    /// Sends a GET request and decodes a JSON response.
    ///
    /// Returns `Ok(None)` for `404 Not Found`, so callers can fall back (e.g. from
    /// "latest release" to the default branch) only when the resource does not
    /// exist. Every other failure, including rate limits and rejected tokens, is
    /// returned as an error so it is never mistaken for "not found".
    pub async fn get_json<T: serde::de::DeserializeOwned>(
        &self,
        url: &str,
        action: &DependencyName,
    ) -> Result<Option<T>, PinnerError> {
        let resp = self
            .client
            .get(url)
            .send()
            .await
            .map_err(|e| PinnerError::Api(e.to_string()))?;
        if resp.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(None);
        }
        if !resp.status().is_success() {
            return Err(self.handle_error(resp, action).await);
        }
        resp.json()
            .await
            .map(Some)
            .map_err(|e| PinnerError::Api(format!("Invalid response from {}: {}", url, e)))
    }

    /// Like [`Self::get_json`] for a list endpoint, following `Link: rel="next"`
    /// for up to [`MAX_PAGES`] pages. Next links are only followed on the API's
    /// own host, so the token is never sent elsewhere.
    pub async fn get_json_pages<T: serde::de::DeserializeOwned>(
        &self,
        url: &str,
        action: &DependencyName,
    ) -> Result<Option<Vec<T>>, PinnerError> {
        let mut items = Vec::new();
        let mut next = Some(url.to_string());
        for page in 0..MAX_PAGES {
            let Some(url) = next.take() else { break };
            let resp = self
                .client
                .get(&url)
                .send()
                .await
                .map_err(|e| PinnerError::Api(e.to_string()))?;
            if page == 0 && resp.status() == reqwest::StatusCode::NOT_FOUND {
                return Ok(None);
            }
            if !resp.status().is_success() {
                return Err(self.handle_error(resp, action).await);
            }
            next = next_page_link(resp.headers()).filter(|n| self.is_same_origin(n));
            let mut page_items: Vec<T> = resp
                .json()
                .await
                .map_err(|e| PinnerError::Api(format!("Invalid response from {}: {}", url, e)))?;
            items.append(&mut page_items);
        }
        Ok(Some(items))
    }

    /// Returns true if `url` has the same scheme, host and port as the API base URL.
    fn is_same_origin(&self, url: &str) -> bool {
        match (
            reqwest::Url::parse(url),
            reqwest::Url::parse(&self.base_url),
        ) {
            (Ok(a), Ok(b)) => a.origin() == b.origin(),
            _ => false,
        }
    }

    /// The error reported when a ref does not exist.
    pub fn ref_not_found(&self, action: &DependencyName, reference: &str) -> PinnerError {
        PinnerError::Api(format!(
            "HTTP 404: ref '{}' not found for {} at {}",
            reference, action, self.base_url
        ))
    }
}

#[derive(serde::Deserialize)]
pub struct RefResponse {
    pub sha: String,
}

#[derive(serde::Deserialize)]
pub struct ReleaseResponse {
    pub tag_name: String,
}

#[derive(serde::Deserialize)]
pub struct RepoResponse {
    pub default_branch: String,
}

/// A registry for different remote providers.
///
/// It holds a collection of providers and their associated routing metadata
/// (domains and YAML keys they support).
#[derive(Clone)]
pub struct ProviderRegistry {
    pub providers: Vec<(Arc<dyn RemoteProvider>, ProviderTypeInfo)>,
}

/// Metadata used to route a dependency request to the correct provider.
#[derive(Clone)]
pub struct ProviderTypeInfo {
    /// Domain names that this provider handles (e.g., ["github.com"]).
    pub domains: Vec<String>,
    /// YAML keys that this provider handles (e.g., ["uses", "image"]).
    pub keys: Vec<String>,
    /// Human-readable name of the provider.
    pub variant: String,
}

impl ProviderRegistry {
    /// Initializes the registry with default providers based on the provided configuration.
    pub fn new(config: UnifiedProviderConfig) -> Result<Self, PinnerError> {
        let mut registry = Self {
            providers: Vec::new(),
        };

        // GitHub is the primary provider and also handles Azure tasks (which are hosted on GitHub).
        registry.register_github(&config)?;
        registry.register_azure(&config)?;
        registry.register_bitbucket(&config)?;
        registry.register_gitlab(&config)?;
        registry.register_forgejo(&config)?;
        registry.register_circleci(&config)?;

        Ok(registry)
    }

    fn register_github(&mut self, config: &UnifiedProviderConfig) -> Result<(), PinnerError> {
        self.register(
            Arc::new(ReqwestGithubProvider::new(
                config.github_url.clone(),
                config.github_token.clone(),
            )?) as Arc<dyn RemoteProvider>,
            ProviderTypeInfo {
                domains: vec!["github.com".to_string()],
                keys: vec!["uses".to_string(), "image".to_string()],
                variant: "GitHub".to_string(),
            },
        );
        Ok(())
    }

    fn register_azure(&mut self, _config: &UnifiedProviderConfig) -> Result<(), PinnerError> {
        self.register(
            Arc::new(ReqwestAzureProvider::new()) as Arc<dyn RemoteProvider>,
            ProviderTypeInfo {
                domains: vec![],
                keys: vec!["task".to_string()],
                variant: "Azure".to_string(),
            },
        );
        Ok(())
    }

    fn register_bitbucket(&mut self, config: &UnifiedProviderConfig) -> Result<(), PinnerError> {
        self.register(
            Arc::new(ReqwestBitbucketProvider::new(
                config.bitbucket_url.clone(),
                config.bitbucket_token.clone(),
            )?) as Arc<dyn RemoteProvider>,
            ProviderTypeInfo {
                domains: vec!["bitbucket.org".to_string()],
                keys: vec!["pipe".to_string(), "image".to_string()],
                variant: "Bitbucket".to_string(),
            },
        );
        Ok(())
    }

    fn register_gitlab(&mut self, config: &UnifiedProviderConfig) -> Result<(), PinnerError> {
        self.register(
            Arc::new(ReqwestGitLabProvider::new(
                config.gitlab_url.clone(),
                config.gitlab_token.clone(),
            )?) as Arc<dyn RemoteProvider>,
            ProviderTypeInfo {
                domains: vec!["gitlab.com".to_string()],
                keys: vec![
                    "include".to_string(),
                    "image".to_string(),
                    "ref".to_string(),
                ],
                variant: "GitLab".to_string(),
            },
        );
        Ok(())
    }

    fn register_forgejo(&mut self, config: &UnifiedProviderConfig) -> Result<(), PinnerError> {
        self.register(
            Arc::new(ReqwestForgejoProvider::new(
                config.forgejo_url.clone(),
                config.forgejo_token.clone(),
            )?) as Arc<dyn RemoteProvider>,
            ProviderTypeInfo {
                domains: vec!["codeberg.org".to_string()],
                keys: vec![],
                variant: "Forgejo".to_string(),
            },
        );
        Ok(())
    }

    fn register_circleci(&mut self, config: &UnifiedProviderConfig) -> Result<(), PinnerError> {
        self.register(
            Arc::new(ReqwestCircleCiProvider::new(
                config.circleci_url.clone(),
                config.circleci_token.clone(),
            )?) as Arc<dyn RemoteProvider>,
            ProviderTypeInfo {
                domains: vec![],
                keys: vec!["orbs".to_string()],
                variant: "CircleCi".to_string(),
            },
        );
        Ok(())
    }

    /// Adds a new provider to the registry.
    pub fn register(&mut self, provider: Arc<dyn RemoteProvider>, info: ProviderTypeInfo) {
        self.providers.push((provider, info));
    }

    /// Selects the best provider for a given YAML key and dependency name.
    ///
    /// The routing logic follows this precedence:
    /// 1. Domain match: if the dependency name starts with a known host (e.g.
    ///    `gitlab.com/group/repo` or `https://codeberg.org/o/r`), that provider is
    ///    used, and the host is stripped so the provider sees `group/repo`.
    /// 2. Key match: if the YAML key belongs to a provider (e.g. `pipe` -> Bitbucket).
    /// 3. Fallback: the first registered provider (GitHub).
    ///
    /// Short `uses: owner/repo` references in Forgejo/Gitea workflows go to GitHub:
    /// their runners resolve them against GitHub or a faithful mirror of it, so the
    /// SHAs match, whereas `codeberg.org/owner/repo` is usually a different repository.
    ///
    /// Returns an error only if no provider is registered.
    pub fn route(
        &self,
        key: &str,
        action: &DependencyName,
    ) -> Result<(Arc<dyn RemoteProvider>, &ProviderTypeInfo, DependencyName), PinnerError> {
        let action_str = action.0.as_str();
        let without_scheme = action_str
            .strip_prefix("https://")
            .or_else(|| action_str.strip_prefix("http://"))
            .unwrap_or(action_str);

        for (provider, info) in &self.providers {
            for domain in &info.domains {
                if let Some(rest) = without_scheme
                    .strip_prefix(domain.as_str())
                    .and_then(|r| r.strip_prefix('/'))
                {
                    return Ok((provider.clone(), info, DependencyName::from(rest)));
                }
            }
        }

        let (provider, info) = self
            .providers
            .iter()
            .find(|(_, info)| info.keys.iter().any(|k| k == key))
            .or_else(|| self.providers.first())
            .ok_or_else(|| PinnerError::Config("No remote providers are registered".into()))?;
        Ok((provider.clone(), info, action.clone()))
    }

    /// Returns the provider [`Self::route`] selects.
    pub fn get_provider(
        &self,
        key: &str,
        action: &DependencyName,
    ) -> Result<Arc<dyn RemoteProvider>, PinnerError> {
        Ok(self.route(key, action)?.0)
    }
}

/// Configuration for the UnifiedProvider.
#[derive(Clone)]
pub struct UnifiedProviderConfig {
    pub github_url: String,
    pub github_token: Option<String>,
    pub bitbucket_url: String,
    pub bitbucket_token: Option<String>,
    pub gitlab_url: String,
    pub gitlab_token: Option<String>,
    pub forgejo_url: String,
    pub forgejo_token: Option<String>,
    pub circleci_url: String,
    pub circleci_token: Option<String>,
}

impl Default for UnifiedProviderConfig {
    fn default() -> Self {
        Self {
            github_url: "https://api.github.com".to_string(),
            github_token: None,
            bitbucket_url: "https://api.bitbucket.org/2.0".to_string(),
            bitbucket_token: None,
            // Same defaults as the CLI; the providers append `/api/v4` and `/api/v1`.
            gitlab_url: "https://gitlab.com".to_string(),
            gitlab_token: None,
            forgejo_url: "https://codeberg.org".to_string(),
            forgejo_token: None,
            circleci_url: "https://circleci.com/graphql-unstable".to_string(),
            circleci_token: None,
        }
    }
}

/// A provider that dispatches requests to the appropriate CI platform.
///
/// It acts as a facade over a `ProviderRegistry`, implementing the `RemoteProvider`
/// trait by routing each call to the most suitable underlying provider based on
/// context (YAML key and dependency name).
#[derive(Clone)]
pub struct UnifiedProvider {
    pub registry: ProviderRegistry,
}

impl UnifiedProvider {
    /// Creates a new `UnifiedProvider` from the given configuration.
    pub fn new(config: UnifiedProviderConfig) -> Result<Self, PinnerError> {
        Ok(Self {
            registry: ProviderRegistry::new(config)?,
        })
    }
}

#[async_trait]
impl RemoteProvider for UnifiedProvider {
    async fn get_commit_sha(
        &self,
        action: &DependencyName,
        tag: &str,
        key: &str,
    ) -> Result<DependencyRef, PinnerError> {
        validate_url_component("dependency", &action.0)?;
        validate_url_component("ref", tag)?;
        let (provider, _, action) = self.registry.route(key, action)?;
        provider.get_commit_sha(&action, tag, key).await
    }

    async fn get_latest_release(
        &self,
        action: &DependencyName,
        key: &str,
    ) -> Result<String, PinnerError> {
        validate_url_component("dependency", &action.0)?;
        let (provider, _, action) = self.registry.route(key, action)?;
        provider.get_latest_release(&action, key).await
    }

    async fn list_tags(
        &self,
        action: &DependencyName,
        key: &str,
    ) -> Result<Vec<String>, PinnerError> {
        validate_url_component("dependency", &action.0)?;
        let (provider, _, action) = self.registry.route(key, action)?;
        provider.list_tags(&action, key).await
    }

    async fn get_default_branch(
        &self,
        action: &DependencyName,
        key: &str,
    ) -> Result<BranchName, PinnerError> {
        validate_url_component("dependency", &action.0)?;
        let (provider, _, action) = self.registry.route(key, action)?;
        provider.get_default_branch(&action, key).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use reqwest::{Response, StatusCode};

    #[tokio::test]
    async fn test_cached_list_tags_is_shared_and_keeps_fatal_errors() {
        let mut inner = MockRemoteProvider::new();
        inner
            .expect_list_tags()
            .times(1)
            .returning(|_, _| Ok(vec!["v1".to_string(), "v2".to_string()]));
        let cached = CachedProvider::new(inner, None, false, Duration::from_secs(60));
        let action = DependencyName::from("o/r");
        let (a, b) = tokio::join!(
            cached.list_tags(&action, "uses"),
            cached.list_tags(&action, "uses")
        );
        assert_eq!(a.unwrap(), vec!["v1", "v2"]);
        assert_eq!(b.unwrap(), vec!["v1", "v2"]);

        let mut inner = MockRemoteProvider::new();
        inner
            .expect_list_tags()
            .returning(|_, _| Err(PinnerError::RateLimit("slow down".into())));
        let cached = CachedProvider::new(inner, None, false, Duration::from_secs(60));
        let err = cached.list_tags(&action, "uses").await.unwrap_err();
        assert!(matches!(err, PinnerError::RateLimit(_)) && err.is_fatal());
    }

    #[test]
    fn test_empty_registry_routes_to_an_error() {
        let registry = ProviderRegistry {
            providers: Vec::new(),
        };
        assert!(registry
            .get_provider("uses", &DependencyName::from("o/r"))
            .is_err());
    }

    #[test]
    fn test_validate_url_component() {
        for ok in [
            "actions/checkout",
            "v4.1.0",
            "release/1.0",
            "group/sub/proj",
            "a_b-c.d",
        ] {
            assert!(validate_url_component("ref", ok).is_ok(), "{ok}");
        }
        for bad in [
            "",
            "v1/../../other/repo/commits/main",
            "..",
            "./x",
            "v1?x=1",
            "v1#frag",
            "v1%2F..",
            "v 1",
            "v1\\x",
            "v1\n",
        ] {
            assert!(validate_url_component("ref", bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn test_encode_path_segment() {
        assert_eq!(encode_path_segment("group/proj"), "group%2Fproj");
        assert_eq!(encode_path_segment("release/1.0"), "release%2F1.0");
        assert_eq!(encode_path_segment("v1.2.3-rc_1~x"), "v1.2.3-rc_1~x");
        assert_eq!(encode_path_segment("a b"), "a%20b");
    }

    #[tokio::test]
    async fn test_unified_provider_rejects_traversal_refs() {
        let provider = UnifiedProvider::new(UnifiedProviderConfig {
            github_url: "http://127.0.0.1:9".to_string(),
            ..Default::default()
        })
        .unwrap();
        let err = provider
            .get_commit_sha(
                &DependencyName::from("actions/checkout"),
                "v1/../../../evil/repo/commits/main",
                "uses",
            )
            .await
            .unwrap_err();
        assert!(err.to_string().contains("not allowed"), "{err}");
    }

    #[test]
    fn test_unified_provider_config_default() {
        let config = UnifiedProviderConfig::default();

        assert_eq!(config.github_url, "https://api.github.com");
        assert_eq!(config.github_token, None);

        assert_eq!(config.bitbucket_url, "https://api.bitbucket.org/2.0");
        assert_eq!(config.bitbucket_token, None);

        assert_eq!(config.gitlab_url, "https://gitlab.com");
        assert_eq!(config.gitlab_token, None);

        assert_eq!(config.forgejo_url, "https://codeberg.org");
        assert_eq!(config.forgejo_token, None);

        assert_eq!(config.circleci_url, "https://circleci.com/graphql-unstable");
        assert_eq!(config.circleci_token, None);
    }

    #[test]
    fn test_action_name_display_and_from() {
        let name = DependencyName::from("actions/checkout");
        assert_eq!(format!("{}", name), "actions/checkout");
        assert_eq!(
            DependencyName::from("a".to_string()),
            DependencyName("a".into())
        );
        assert_eq!(DependencyName::from(""), DependencyName("".into()));
        assert_eq!(
            DependencyName::from("".to_string()),
            DependencyName("".into())
        );
    }

    #[test]
    fn test_commit_sha_display_and_from() {
        let sha = DependencyRef::from("a1b2c3d".to_string());
        assert_eq!(format!("{}", sha), "a1b2c3d");
    }

    #[test]
    fn test_branch_name_display_and_from() {
        let branch = BranchName::from("main".to_string());
        assert_eq!(format!("{}", branch), "main");
    }

    #[tokio::test]
    async fn test_handle_api_error() {
        let mut provider =
            ReqwestGithubProvider::new("https://api.github.com".into(), None).unwrap();
        provider.base.has_token = false;
        let action = DependencyName::from("o/r");

        let resp = Response::from(
            http::Response::builder()
                .status(StatusCode::FORBIDDEN)
                .header("x-ratelimit-remaining", "0")
                .body("")
                .unwrap(),
        );
        let err = provider.base.handle_error(resp, &action).await;
        assert!(matches!(err, PinnerError::RateLimit(_)));
        assert!(format!("{}", err).contains("rate limit exceeded"));
        assert!(format!("{}", err).contains("https://api.github.com"));
        assert!(format!("{}", err).contains("Set GITHUB_TOKEN"));

        // A 403 without rate-limit headers is a permission problem, not a rate limit.
        let resp = Response::from(
            http::Response::builder()
                .status(StatusCode::FORBIDDEN)
                .header("x-ratelimit-remaining", "4999")
                .body("")
                .unwrap(),
        );
        let err = provider.base.handle_error(resp, &action).await;
        assert!(matches!(err, PinnerError::Authentication(_)));
        assert!(format!("{}", err).contains("requires authentication. Set GITHUB_TOKEN"));

        let resp = Response::from(
            http::Response::builder()
                .status(StatusCode::UNAUTHORIZED)
                .body("")
                .unwrap(),
        );
        provider.base.has_token = true;
        let err = provider.base.handle_error(resp, &action).await;
        assert!(matches!(err, PinnerError::Authentication(_)));
        assert!(format!("{}", err).contains(
            "token (from --github-token, GITHUB_TOKEN or github_token in .pinner.toml) was rejected"
        ));

        // GitHub secondary rate limits can be a bare 403 that says so in the body.
        let resp = Response::from(
            http::Response::builder()
                .status(StatusCode::FORBIDDEN)
                .header("x-ratelimit-remaining", "4900")
                .body(r#"{"message":"You have exceeded a secondary rate limit."}"#)
                .unwrap(),
        );
        let err = provider.base.handle_error(resp, &action).await;
        assert!(matches!(err, PinnerError::RateLimit(_)));

        // With a token, the rate-limit message does not suggest setting one.
        let resp = Response::from(
            http::Response::builder()
                .status(StatusCode::TOO_MANY_REQUESTS)
                .body("")
                .unwrap(),
        );
        let err = provider.base.handle_error(resp, &action).await;
        assert!(matches!(err, PinnerError::RateLimit(_)));
        assert!(!format!("{}", err).contains("Set GITHUB_TOKEN"));
        provider.base.has_token = false;

        let resp = Response::from(
            http::Response::builder()
                .status(StatusCode::TOO_MANY_REQUESTS)
                .body("")
                .unwrap(),
        );
        let err = provider.base.handle_error(resp, &action).await;
        assert!(matches!(err, PinnerError::RateLimit(_)));
        assert!(format!("{}", err).contains("rate limit exceeded"));
        assert!(format!("{}", err).contains("https://api.github.com"));

        let resp = Response::from(
            http::Response::builder()
                .status(StatusCode::NOT_FOUND)
                .body("")
                .unwrap(),
        );
        let err = provider.base.handle_error(resp, &action).await;
        assert!(matches!(err, PinnerError::Api(_)));
        assert!(format!("{}", err).contains("HTTP 404"));
        assert!(format!("{}", err).contains("o/r"));
        assert!(format!("{}", err).contains("https://api.github.com"));

        let resp = Response::from(
            http::Response::builder()
                .status(StatusCode::INTERNAL_SERVER_ERROR)
                .body("")
                .unwrap(),
        );
        let err = provider.base.handle_error(resp, &action).await;
        assert!(matches!(err, PinnerError::Api(_)));
        assert!(format!("{}", err).contains("HTTP 500"));
        assert!(format!("{}", err).contains("https://api.github.com"));
    }

    #[test]
    #[serial_test::serial]
    fn test_blank_token_is_no_token() {
        std::env::set_var("GITLAB_TOKEN", "");
        let base = BaseHttpClient::new("https://gitlab.com".into(), None, "Bearer", "GITLAB_TOKEN")
            .unwrap();
        std::env::remove_var("GITLAB_TOKEN");
        assert!(!base.has_token);

        let base = BaseHttpClient::new(
            "https://gitlab.com".into(),
            Some("  ".into()),
            "Bearer",
            "GITLAB_TOKEN",
        )
        .unwrap();
        assert!(!base.has_token);

        // A token that cannot be sent as a header is not sent, so it does not count.
        let base = BaseHttpClient::new(
            "https://gitlab.com".into(),
            Some("bad\ntoken".into()),
            "Bearer",
            "GITLAB_TOKEN",
        )
        .unwrap();
        assert!(!base.has_token);

        let base = BaseHttpClient::new(
            "https://gitlab.com".into(),
            Some("token\r\n".into()),
            "Bearer",
            "GITLAB_TOKEN",
        )
        .unwrap();
        assert!(base.has_token);
    }

    #[tokio::test]
    async fn test_permission_403_is_not_retried() {
        let mut server = mockito::Server::new_async().await;
        let m = server
            .mock("GET", "/repos/o/r/commits/v1")
            .with_status(403)
            .with_header("x-ratelimit-remaining", "4999")
            .expect(1)
            .create_async()
            .await;

        let provider = ReqwestGithubProvider::new(server.url(), Some("t".into())).unwrap();
        let err = provider
            .get_commit_sha(&DependencyName::from("o/r"), "v1", "uses")
            .await
            .unwrap_err();
        assert!(matches!(err, PinnerError::Authentication(_)));
        m.assert_async().await;
    }

    #[tokio::test]
    async fn test_handle_rate_limit_names_provider_token() {
        let action = DependencyName::from("o/r");
        let resp = || {
            Response::from(
                http::Response::builder()
                    .status(StatusCode::TOO_MANY_REQUESTS)
                    .body("")
                    .unwrap(),
            )
        };

        let mut gitlab = ReqwestGitLabProvider::new("https://gitlab.com".into(), None).unwrap();
        gitlab.base.has_token = false;
        let err = gitlab.base.handle_error(resp(), &action).await;
        assert!(format!("{}", err).contains("Set GITLAB_TOKEN"));

        let mut forgejo = ReqwestForgejoProvider::new("https://codeberg.org".into(), None).unwrap();
        forgejo.base.has_token = false;
        let err = forgejo.base.handle_error(resp(), &action).await;
        assert!(format!("{}", err).contains("Set FORGEJO_TOKEN"));
    }

    #[tokio::test]
    async fn test_handle_rate_limit_headers() {
        let provider = ReqwestGithubProvider::new("https://api.github.com".into(), None).unwrap();
        let action = DependencyName::from("o/r");

        // Test x-ratelimit-reset
        let ts = 1718374400; // 2024-06-14 14:13:20 UTC
        let resp = Response::from(
            http::Response::builder()
                .status(StatusCode::TOO_MANY_REQUESTS)
                .header("x-ratelimit-reset", ts.to_string())
                .body("")
                .unwrap(),
        );
        let err = provider.base.handle_error(resp, &action).await;
        assert!(format!("{}", err).contains("Rate limit resets at 2024-06-14 14:13:20 UTC"));

        // Test retry-after
        let resp = Response::from(
            http::Response::builder()
                .status(StatusCode::TOO_MANY_REQUESTS)
                .header("retry-after", "60")
                .body("")
                .unwrap(),
        );
        let err = provider.base.handle_error(resp, &action).await;
        assert!(format!("{}", err).contains("Retry after 60 seconds"));
    }

    #[tokio::test]
    async fn test_list_tags_success() {
        let mut server = mockito::Server::new_async().await;
        let _m = server
            .mock("GET", "/repos/o/r/tags")
            .match_query(mockito::Matcher::Any)
            .with_status(200)
            .with_body(r#"[{"name":"v1.0.0"},{"name":"v1.1.0"}]"#)
            .create_async()
            .await;

        let provider = ReqwestGithubProvider::new(server.url(), None).unwrap();
        let tags = provider
            .list_tags(&DependencyName::from("o/r"), "uses")
            .await
            .unwrap();
        assert_eq!(tags, vec!["v1.0.0".to_string(), "v1.1.0".to_string()]);
    }

    #[tokio::test]
    async fn test_list_tags_error() {
        let mut server = mockito::Server::new_async().await;
        let _m = server
            .mock("GET", "/repos/o/r/tags")
            .match_query(mockito::Matcher::Any)
            .with_status(500)
            .create_async()
            .await;

        let provider = ReqwestGithubProvider::new(server.url(), None).unwrap();
        let res = provider
            .list_tags(&DependencyName::from("o/r"), "uses")
            .await;
        assert!(res.is_err());
    }

    #[tokio::test]
    async fn test_get_latest_release_404_fallback() {
        let mut server = mockito::Server::new_async().await;
        let _m1 = server
            .mock("GET", "/repos/o/r/releases/latest")
            .with_status(404)
            .create_async()
            .await;
        let _m2 = server
            .mock("GET", "/repos/o/r")
            .with_status(200)
            .with_body(r#"{"default_branch":"main"}"#)
            .create_async()
            .await;

        let provider = ReqwestGithubProvider::new(server.url(), None).unwrap();
        let tag = provider
            .get_latest_release(&DependencyName::from("o/r"), "uses")
            .await
            .unwrap();
        assert_eq!(tag, "main");
    }

    #[tokio::test]
    async fn test_get_default_branch_server_error_is_reported() {
        let mut server = mockito::Server::new_async().await;
        let _m = server
            .mock("GET", "/repos/o/r")
            .with_status(500)
            .create_async()
            .await;

        // Only a 404 may fall back to "main"; a server error must not look like success.
        let provider = ReqwestGithubProvider::new(server.url(), None).unwrap();
        let err = provider
            .get_default_branch(&DependencyName::from("o/r"), "uses")
            .await
            .unwrap_err();
        assert!(err.to_string().contains("HTTP 500"), "{err}");
    }

    #[tokio::test]
    async fn test_rate_limit_is_not_swallowed_by_fallbacks() {
        let mut server = mockito::Server::new_async().await;
        let _m = server
            .mock("GET", mockito::Matcher::Any)
            .with_status(429)
            .with_header("retry-after", "120")
            .create_async()
            .await;

        let action = DependencyName::from("o/r");
        let forgejo = ReqwestForgejoProvider::new(server.url(), None).unwrap();
        assert!(forgejo
            .list_tags(&action, "uses")
            .await
            .unwrap_err()
            .is_fatal());
        let gitlab = ReqwestGitLabProvider::new(server.url(), None).unwrap();
        assert!(gitlab
            .get_latest_release(&action, "uses")
            .await
            .unwrap_err()
            .is_fatal());
    }

    #[tokio::test]
    async fn test_list_tags_follows_next_links_on_same_host_only() {
        let mut server = mockito::Server::new_async().await;
        let page2 = format!("{}/repos/o/r/tags?per_page=100&page=2", server.url());
        let _p1 = server
            .mock("GET", "/repos/o/r/tags?per_page=100")
            .with_status(200)
            .with_header("link", &format!(r#"<{page2}>; rel="next""#))
            .with_body(r#"[{"name":"v1"}]"#)
            .create_async()
            .await;
        let _p2 = server
            .mock("GET", "/repos/o/r/tags?per_page=100&page=2")
            .with_status(200)
            .with_header("link", r#"<https://evil.example/tags?page=3>; rel="next""#)
            .with_body(r#"[{"name":"v2"}]"#)
            .create_async()
            .await;

        let provider = ReqwestGithubProvider::new(server.url(), None).unwrap();
        let tags = provider
            .list_tags(&DependencyName::from("o/r"), "uses")
            .await
            .unwrap();
        assert_eq!(tags, vec!["v1", "v2"]);
    }

    #[tokio::test]
    async fn test_rate_limited_request_is_not_retried_by_both_layers() {
        let mut server = mockito::Server::new_async().await;
        let m = server
            .mock("GET", "/repos/o/r/commits/v1")
            .with_status(429)
            .with_header("retry-after", "0")
            .expect(3)
            .create_async()
            .await;

        let provider = ReqwestGithubProvider::new(server.url(), None).unwrap();
        let err = provider
            .get_commit_sha(&DependencyName::from("o/r"), "v1", "uses")
            .await
            .unwrap_err();
        assert!(matches!(err, PinnerError::RateLimit(_)), "{err}");
        // Three attempts from RateLimitMiddleware, none added by the retry layer.
        m.assert_async().await;
    }

    #[test]
    fn test_next_page_link() {
        let mut h = HeaderMap::new();
        h.insert(
            reqwest::header::LINK,
            HeaderValue::from_static(
                r#"<https://a/x?page=2>; rel="next", <https://a/x?page=9>; rel="last""#,
            ),
        );
        assert_eq!(next_page_link(&h).as_deref(), Some("https://a/x?page=2"));
        h.insert(
            reqwest::header::LINK,
            HeaderValue::from_static(r#"<https://a/x?page=1>; rel="first""#),
        );
        assert_eq!(next_page_link(&h), None);
    }

    #[test]
    fn test_dto_deserialization() {
        let ref_json = r#"{"sha":"123"}"#;
        let res: RefResponse = serde_json::from_str(ref_json).unwrap();
        assert_eq!(res.sha, "123");

        let rel_json = r#"{"tag_name":"v1"}"#;
        let res: ReleaseResponse = serde_json::from_str(rel_json).unwrap();
        assert_eq!(res.tag_name, "v1");

        let repo_json = r#"{"default_branch":"develop"}"#;
        let res: RepoResponse = serde_json::from_str(repo_json).unwrap();
        assert_eq!(res.default_branch, "develop");

        #[derive(serde::Deserialize)]
        struct BitbucketDCRepoResponse {
            #[serde(rename = "defaultBranch")]
            default_branch: String,
        }

        let bb_json = r#"{"defaultBranch":"prod"}"#;
        let res: BitbucketDCRepoResponse = serde_json::from_str(bb_json).unwrap();
        assert_eq!(res.default_branch, "prod");
    }

    #[tokio::test]
    async fn test_unified_provider_exhaustive() {
        let mut server = mockito::Server::new_async().await;
        let _m1 = server
            .mock("GET", "/repos/o/r/releases/latest")
            .with_status(200)
            .with_body(r#"{"tag_name":"v1"}"#)
            .create_async()
            .await;
        let _m2 = server
            .mock("GET", "/api/v4/projects/o%2Fr/repository/tags")
            .match_query(mockito::Matcher::Any)
            .with_status(200)
            .with_body(r#"[{"name":"v2"}]"#)
            .create_async()
            .await;
        let _m3 = server
            .mock("GET", "/repos/o/r")
            .with_status(404)
            .create_async()
            .await;

        let unified = UnifiedProvider::new(UnifiedProviderConfig {
            github_url: server.url(),
            bitbucket_url: server.url(),
            gitlab_url: server.url(),
            forgejo_url: server.url(),
            circleci_url: server.url(),
            ..Default::default()
        })
        .unwrap();

        let rel = unified
            .get_latest_release(&DependencyName::from("o/r"), "uses")
            .await
            .unwrap();
        assert_eq!(rel, "v1");

        let tags = unified
            .list_tags(&DependencyName::from("o/r"), "include")
            .await
            .unwrap();
        assert_eq!(tags, vec!["v2".to_string()]);

        let branch = unified
            .get_default_branch(&DependencyName::from("o/r"), "none")
            .await
            .unwrap();
        assert_eq!(branch.0, "main");
    }

    #[tokio::test]
    async fn test_unified_provider_error() {
        let unified = UnifiedProvider::new(UnifiedProviderConfig {
            github_url: "http://127.0.0.1:9".into(),
            bitbucket_url: "http://127.0.0.1:9".into(),
            gitlab_url: "http://127.0.0.1:9".into(),
            forgejo_url: "http://127.0.0.1:9".into(),
            circleci_url: "http://127.0.0.1:9".into(),
            ..Default::default()
        })
        .unwrap();
        let res = unified
            .get_commit_sha(&DependencyName::from("o/r"), "v1", "uses")
            .await;
        assert!(res.is_err());
    }

    #[tokio::test]
    async fn test_provider_errors_exhaustive() {
        let mut server = mockito::Server::new_async().await;
        let _m = server
            .mock("GET", mockito::Matcher::Any)
            .with_status(404)
            .create_async()
            .await;

        let gitlab = ReqwestGitLabProvider::new(server.url(), None).unwrap();
        assert!(gitlab
            .get_commit_sha(&DependencyName::from("o/r"), "v1", "")
            .await
            .is_err());
        assert!(gitlab
            .list_tags(&DependencyName::from("o/r"), "")
            .await
            .unwrap()
            .is_empty());
        assert_eq!(
            gitlab
                .get_default_branch(&DependencyName::from("o/r"), "")
                .await
                .unwrap()
                .0,
            "main"
        );

        let forgejo = ReqwestForgejoProvider::new(server.url(), None).unwrap();
        assert!(forgejo
            .get_commit_sha(&DependencyName::from("o/r"), "v1", "")
            .await
            .is_err());
        assert!(forgejo
            .list_tags(&DependencyName::from("o/r"), "")
            .await
            .unwrap()
            .is_empty());
        assert_eq!(
            forgejo
                .get_default_branch(&DependencyName::from("o/r"), "")
                .await
                .unwrap()
                .0,
            "main"
        );

        let bb_cloud = ReqwestBitbucketProvider::with_type(server.url(), None, true).unwrap();
        assert!(bb_cloud
            .get_commit_sha(&DependencyName::from("o/r"), "v1", "")
            .await
            .is_err());
        assert_eq!(
            bb_cloud
                .get_default_branch(&DependencyName::from("o/r"), "")
                .await
                .unwrap()
                .0,
            "main"
        );

        let bb_dc = ReqwestBitbucketProvider::with_type(server.url(), None, false).unwrap();
        assert!(bb_dc
            .get_commit_sha(&DependencyName::from("o/r"), "v1", "")
            .await
            .is_err());
        assert_eq!(
            bb_dc
                .get_default_branch(&DependencyName::from("o/r"), "")
                .await
                .unwrap()
                .0,
            "main"
        );
    }

    #[tokio::test]
    async fn test_gitlab_latest_release() {
        let mut server = mockito::Server::new_async().await;
        let _m = server
            .mock("GET", "/api/v4/projects/o%2Fr/releases")
            .match_query(mockito::Matcher::Any)
            .with_status(200)
            .with_body(r#"[{"tag_name":"v10"}]"#)
            .create_async()
            .await;

        let provider = ReqwestGitLabProvider::new(server.url(), None).unwrap();
        let rel = provider
            .get_latest_release(&DependencyName::from("o/r"), "")
            .await
            .unwrap();
        assert_eq!(rel, "v10");
    }

    #[tokio::test]
    async fn test_forgejo_methods() {
        let mut server = mockito::Server::new_async().await;
        let _m1 = server
            .mock("GET", "/api/v1/repos/o/r/releases/latest")
            .with_status(200)
            .with_body(r#"{"tag_name":"f1"}"#)
            .create_async()
            .await;
        let _m2 = server
            .mock("GET", "/api/v1/repos/o/r/tags")
            .match_query(mockito::Matcher::Any)
            .with_status(200)
            .with_body(r#"[{"name":"t1"}]"#)
            .create_async()
            .await;

        let provider = ReqwestForgejoProvider::new(server.url(), None).unwrap();
        assert_eq!(
            provider
                .get_latest_release(&DependencyName::from("o/r"), "")
                .await
                .unwrap(),
            "f1"
        );
        assert_eq!(
            provider
                .list_tags(&DependencyName::from("o/r"), "")
                .await
                .unwrap(),
            vec!["t1".to_string()]
        );
    }

    #[tokio::test]
    async fn test_gitlab_provider() {
        let mut server = mockito::Server::new_async().await;
        let _m = server
            .mock("GET", "/api/v4/projects/o%2Fr/repository/commits/v1")
            .with_status(200)
            .with_body(r#"{"id":"gitlabsha"}"#)
            .create_async()
            .await;

        let provider = ReqwestGitLabProvider::new(server.url(), None).unwrap();
        let sha = provider
            .get_commit_sha(&DependencyName::from("o/r"), "v1", "include")
            .await
            .unwrap();
        assert_eq!(sha.to_string(), "gitlabsha");
    }

    #[tokio::test]
    async fn test_gitlab_provider_error() {
        let mut server = mockito::Server::new_async().await;
        let _m = server
            .mock("GET", "/api/v4/projects/o%2Fr/repository/commits/v1")
            .with_status(404)
            .create_async()
            .await;

        let provider = ReqwestGitLabProvider::new(server.url(), None).unwrap();
        let res = provider
            .get_commit_sha(&DependencyName::from("o/r"), "v1", "include")
            .await;

        assert!(res.is_err());
        assert!(res.unwrap_err().to_string().contains("HTTP 404"));
    }

    #[tokio::test]
    async fn test_forgejo_provider() {
        let mut server = mockito::Server::new_async().await;
        let _m = server
            .mock("GET", "/api/v1/repos/o/r/git/commits/v1")
            .match_query(mockito::Matcher::Any)
            .with_status(200)
            .with_body(r#"{"sha":"forgejosha"}"#)
            .create_async()
            .await;

        let provider = ReqwestForgejoProvider::new(server.url(), None).unwrap();
        let sha = provider
            .get_commit_sha(&DependencyName::from("o/r"), "v1", "uses")
            .await
            .unwrap();
        assert_eq!(sha.to_string(), "forgejosha");
    }

    #[tokio::test]
    async fn test_forgejo_provider_error() {
        let mut server = mockito::Server::new_async().await;
        let _m = server
            .mock("GET", "/api/v1/repos/o/r/git/commits/v1")
            .match_query(mockito::Matcher::Any)
            .with_status(404)
            .create_async()
            .await;

        let provider = ReqwestForgejoProvider::new(server.url(), None).unwrap();
        let res = provider
            .get_commit_sha(&DependencyName::from("o/r"), "v1", "uses")
            .await;

        assert!(res.is_err());
        assert!(res.unwrap_err().to_string().contains("HTTP 404"));
    }

    #[tokio::test]
    async fn test_bitbucket_cloud_branch_fallback() {
        let mut server = mockito::Server::new_async().await;
        let _m1 = server
            .mock("GET", "/repositories/o/p/refs/tags/v1")
            .with_status(404)
            .create_async()
            .await;
        let _m2 = server
            .mock("GET", "/repositories/o/p/refs/branches/v1")
            .with_status(200)
            .with_body(r#"{"target":{"hash":"branchsha"}}"#)
            .create_async()
            .await;

        let provider = ReqwestBitbucketProvider::with_type(server.url(), None, true).unwrap();
        let sha = provider
            .get_commit_sha(&DependencyName::from("o/p"), "v1", "pipe")
            .await
            .unwrap();
        assert_eq!(sha.to_string(), "branchsha");
    }

    #[tokio::test]
    async fn test_bitbucket_cloud_annotated_tag() {
        let mut server = mockito::Server::new_async().await;
        let _m = server
            .mock("GET", "/repositories/o/p/refs/tags/v1")
            .with_status(200)
            .with_body(r#"{"target":{"hash":"tagsha","target":{"hash":"realsha"}}}"#)
            .create_async()
            .await;

        let provider = ReqwestBitbucketProvider::with_type(server.url(), None, true).unwrap();
        let sha = provider
            .get_commit_sha(&DependencyName::from("o/p"), "v1", "pipe")
            .await
            .unwrap();
        assert_eq!(sha.to_string(), "realsha");
    }

    #[tokio::test]
    async fn test_bitbucket_dc_branch_fallback() {
        let mut server = mockito::Server::new_async().await;
        let _m1 = server
            .mock("GET", "/rest/api/1.0/projects/PROJ/repos/repo/tags/v1")
            .with_status(404)
            .create_async()
            .await;
        let _m2 = server
            .mock(
                "GET",
                "/rest/api/1.0/projects/PROJ/repos/repo/branches?filterText=v1",
            )
            .with_status(200)
            .with_body(r#"{"values":[{"displayId":"v1","latestCommit":"branchsha"}]}"#)
            .create_async()
            .await;

        let provider = ReqwestBitbucketProvider::with_type(server.url(), None, false).unwrap();
        let sha = provider
            .get_commit_sha(&DependencyName::from("PROJ/repo"), "v1", "pipe")
            .await
            .unwrap();
        assert_eq!(sha.to_string(), "branchsha");
    }

    #[test]
    #[serial_test::serial]
    fn test_token_injection() {
        std::env::set_var("GITHUB_TOKEN", "env_token");
        let _client = BaseHttpClient::new(
            "https://api.github.com".to_string(),
            None,
            "Bearer",
            "GITHUB_TOKEN",
        )
        .unwrap();
        // Since we can't easily inspect the private client's default headers,
        // we at least ensure it doesn't crash and we covered the logic path.
        std::env::remove_var("GITHUB_TOKEN");

        let _client2 = BaseHttpClient::new(
            "https://api.github.com".to_string(),
            Some("manual_token".into()),
            "Bearer",
            "GITHUB_TOKEN",
        )
        .unwrap();
        // Covered Some(t) path.
    }

    #[test]
    fn test_provider_registry_routing() {
        let registry = ProviderRegistry::new(UnifiedProviderConfig::default()).unwrap();
        let route = |key: &str, name: &str| {
            let (_, info, action) = registry.route(key, &DependencyName::from(name)).unwrap();
            (info.variant.clone(), action.0)
        };

        // Domain routing strips the host.
        assert_eq!(
            route("include", "gitlab.com/group/repo"),
            ("GitLab".into(), "group/repo".into())
        );
        assert_eq!(
            route("uses", "https://codeberg.org/o/r"),
            ("Forgejo".into(), "o/r".into())
        );
        // A name merely containing a provider word is not a domain match.
        assert_eq!(
            route("uses", "org/forgejo-release"),
            ("GitHub".into(), "org/forgejo-release".into())
        );
        assert_eq!(
            route("uses", "evil.com/gitlab.com/x"),
            ("GitHub".into(), "evil.com/gitlab.com/x".into())
        );

        // Key-based routing.
        assert_eq!(route("pipe", "atlassian/x").0, "Bitbucket");
        assert_eq!(route("orbs", "circleci/node").0, "CircleCi");
        assert_eq!(route("task", "NodeTool").0, "Azure");
        assert_eq!(route("ref", "group/proj").0, "GitLab");

        // Fallback (GitHub).
        assert_eq!(route("uses", "actions/checkout").0, "GitHub");
    }

    #[tokio::test]
    async fn test_disk_cache_is_scoped_by_namespace() {
        let dir = tempfile::tempdir().unwrap();
        let action = DependencyName::from("o/r");
        let cached = |sha: &'static str, calls: usize, namespace: &str| {
            let mut inner = MockRemoteProvider::new();
            inner
                .expect_get_commit_sha()
                .times(calls)
                .returning(move |_, _, _| Ok(DependencyRef::GitSha(sha.to_string())));
            CachedProvider::new(
                inner,
                Some(dir.path().to_path_buf()),
                false,
                Duration::from_secs(3600),
            )
            .with_namespace(namespace)
        };

        let public = cached("aaa", 1, "github=https://api.github.com");
        assert_eq!(
            public.get_commit_sha(&action, "v1", "uses").await.unwrap(),
            DependencyRef::GitSha("aaa".into())
        );

        // A different host must not see the cached entry.
        let enterprise = cached("bbb", 1, "github=https://ghe.example.com/api/v3");
        assert_eq!(
            enterprise
                .get_commit_sha(&action, "v1", "uses")
                .await
                .unwrap(),
            DependencyRef::GitSha("bbb".into())
        );

        // The same host is served from disk without calling the provider.
        let public_again = cached("unused", 0, "github=https://api.github.com");
        assert_eq!(
            public_again
                .get_commit_sha(&action, "v1", "uses")
                .await
                .unwrap(),
            DependencyRef::GitSha("aaa".into())
        );
    }

    #[tokio::test]
    async fn test_provider_caching() {
        let mut s = mockito::Server::new_async().await;
        let _m = s
            .mock("GET", "/repos/o/r/commits/v1")
            .with_status(200)
            .with_body(r#"{"sha":"123"}"#)
            .expect(1) // Only one call expected
            .create_async()
            .await;

        let provider = CachedProvider::new(
            ReqwestGithubProvider::new(s.url(), None).unwrap(),
            None,
            false,
            Duration::from_secs(3600),
        );
        let action = DependencyName::from("o/r");

        let sha1 = provider
            .get_commit_sha(&action, "v1", "uses")
            .await
            .unwrap();
        assert_eq!(sha1.to_string(), "123");

        let sha2 = provider
            .get_commit_sha(&action, "v1", "uses")
            .await
            .unwrap();
        assert_eq!(sha2.to_string(), "123");
        // Second call should hit cache.

        let _m2 = s
            .mock("GET", "/repos/o/r/releases/latest")
            .with_status(200)
            .with_body(r#"{"tag_name":"v2"}"#)
            .expect(1)
            .create_async()
            .await;

        let r1 = provider.get_latest_release(&action, "uses").await.unwrap();
        assert_eq!(r1, "v2");
        let r2 = provider.get_latest_release(&action, "uses").await.unwrap();
        assert_eq!(r2, "v2");

        let _m3 = s
            .mock("GET", "/repos/o/r")
            .with_status(200)
            .with_body(r#"{"default_branch":"main"}"#)
            .expect(1)
            .create_async()
            .await;

        let b1 = provider.get_default_branch(&action, "uses").await.unwrap();
        assert_eq!(b1.0, "main");
        let b2 = provider.get_default_branch(&action, "uses").await.unwrap();
        assert_eq!(b2.0, "main");
    }

    #[tokio::test]
    async fn test_bitbucket_cloud_provider() {
        let mut server = mockito::Server::new_async().await;
        let _m = server
            .mock("GET", "/repositories/o/p/refs/tags/v1")
            .with_status(200)
            .with_body(r#"{"target":{"hash":"cloudsha"}}"#)
            .create_async()
            .await;

        let provider = ReqwestBitbucketProvider::with_type(server.url(), None, true).unwrap();
        let sha = provider
            .get_commit_sha(&DependencyName::from("o/p"), "v1", "pipe")
            .await
            .unwrap();
        assert_eq!(sha.to_string(), "cloudsha");
    }

    #[tokio::test]
    async fn test_bitbucket_dc_provider() {
        let mut server = mockito::Server::new_async().await;
        let _m = server
            .mock("GET", "/rest/api/1.0/projects/PROJ/repos/repo/tags/v1")
            .with_status(200)
            .with_body(r#"{"latestCommit":"dcsha"}"#)
            .create_async()
            .await;

        // Base URL doesn't contain bitbucket.org
        let provider = ReqwestBitbucketProvider::with_type(server.url(), None, false).unwrap();
        assert!(!provider.is_cloud);

        let sha = provider
            .get_commit_sha(&DependencyName::from("PROJ/repo"), "v1", "pipe")
            .await
            .unwrap();
        assert_eq!(sha.to_string(), "dcsha");
    }

    #[tokio::test]
    async fn test_bitbucket_dc_invalid_format() {
        let provider =
            ReqwestBitbucketProvider::with_type("http://bb.local".into(), None, false).unwrap();
        let res = provider
            .get_commit_sha(&DependencyName::from("invalid-format"), "v1", "pipe")
            .await;
        assert!(res.is_err());
        assert!(res
            .unwrap_err()
            .to_string()
            .contains("Invalid Bitbucket action format"));
    }

    #[tokio::test]
    async fn test_unified_provider_routing() {
        let mut server = mockito::Server::new_async().await;
        let _m_github = server
            .mock("GET", "/repos/o/r/commits/v1")
            .with_status(200)
            .with_body(r#"{"sha":"githubsha"}"#)
            .create_async()
            .await;

        let _m_bitbucket = server
            .mock("GET", "/rest/api/1.0/projects/o/repos/p/tags/v1")
            .with_status(200)
            .with_body(r#"{"latestCommit":"bitbucketsha"}"#)
            .create_async()
            .await;

        let unified = UnifiedProvider::new(UnifiedProviderConfig {
            github_url: server.url(),
            bitbucket_url: server.url(),
            gitlab_url: server.url(),
            forgejo_url: server.url(),
            circleci_url: server.url(),
            ..Default::default()
        })
        .unwrap();

        let sha1 = unified
            .get_commit_sha(&DependencyName::from("o/r"), "v1", "uses")
            .await
            .unwrap();
        assert_eq!(sha1.to_string(), "githubsha");

        let sha2 = unified
            .get_commit_sha(&DependencyName::from("o/p"), "v1", "pipe")
            .await
            .unwrap();
        assert_eq!(sha2.to_string(), "bitbucketsha");
    }

    #[tokio::test]
    async fn test_handle_error_rate_limit() {
        let base = BaseHttpClient::new(
            "https://api.github.com".to_string(),
            None,
            "Bearer",
            "GITHUB_TOKEN",
        )
        .unwrap();
        let action = DependencyName::from("actions/checkout");

        // Test 403 with x-ratelimit-reset
        let mut builder = http::Response::builder().status(403);
        builder = builder.header("x-ratelimit-remaining", "0");
        builder = builder.header("x-ratelimit-reset", "1718352000"); // 2024-06-14 08:00:00 UTC
        let resp = builder.body("").unwrap();
        let reqwest_resp = reqwest::Response::from(resp);

        let err = base.handle_error(reqwest_resp, &action).await;
        assert!(matches!(err, PinnerError::RateLimit(_)));
        assert!(err
            .to_string()
            .contains("Rate limit resets at 2024-06-14 08:00:00 UTC"));

        // Test 429 with retry-after
        let mut builder = http::Response::builder().status(429);
        builder = builder.header("retry-after", "60");
        let resp = builder.body("").unwrap();
        let reqwest_resp = reqwest::Response::from(resp);

        let err = base.handle_error(reqwest_resp, &action).await;
        assert!(matches!(err, PinnerError::RateLimit(_)));
        assert!(err.to_string().contains("Retry after 60 seconds"));

        // Test generic error
        let resp = http::Response::builder().status(500).body("").unwrap();
        let reqwest_resp = reqwest::Response::from(resp);
        let err = base.handle_error(reqwest_resp, &action).await;
        assert!(matches!(err, PinnerError::Api(_)));
        assert!(err.to_string().contains("HTTP 500"));
    }

    #[tokio::test]
    async fn test_unified_provider_fallback() {
        let mut server = mockito::Server::new_async().await;
        let _m = server
            .mock("GET", mockito::Matcher::Any)
            .with_status(404)
            .create_async()
            .await;
        let unified = UnifiedProvider::new(UnifiedProviderConfig {
            github_url: server.url(),
            ..Default::default()
        })
        .unwrap();
        let action = DependencyName::from("o/r");
        let key = "unknown";

        // Unknown keys fall back to the first provider (GitHub).
        let res_commit = unified.get_commit_sha(&action, "v1", key).await;
        assert!(res_commit.is_err());

        let res_branch = unified.get_default_branch(&action, key).await;
        assert_eq!(res_branch.unwrap().0, "main");
    }

    #[tokio::test]
    async fn test_cached_provider_offline_mode() {
        let remote = MockRemoteProvider::new();
        let provider = CachedProvider::new(remote, None, true, Duration::from_secs(3600));
        let action = DependencyName::from("o/r");

        let res = provider.get_commit_sha(&action, "v1", "uses").await;
        assert!(res.is_err());
        assert!(matches!(res.unwrap_err(), PinnerError::Offline(_)));

        let res = provider.get_latest_release(&action, "uses").await;
        assert!(res.is_err());
        assert!(matches!(res.unwrap_err(), PinnerError::Offline(_)));

        let res = provider.list_tags(&action, "uses").await;
        assert!(res.is_err());
        assert!(matches!(res.unwrap_err(), PinnerError::Offline(_)));

        let res = provider.get_default_branch(&action, "uses").await;
        assert!(res.is_err());
        assert!(matches!(res.unwrap_err(), PinnerError::Offline(_)));
    }

    #[tokio::test]
    async fn test_rate_limit_middleware_retry_after() {
        let mut server = mockito::Server::new_async().await;
        let m = server
            .mock("GET", "/")
            .with_status(429)
            .with_header("retry-after", "0")
            .expect(3)
            .create_async()
            .await;

        let reqwest_client = reqwest::Client::new();
        let client = reqwest_middleware::ClientBuilder::new(reqwest_client)
            .with(RateLimitMiddleware)
            .build();

        let resp = client.get(server.url()).send().await.unwrap();
        assert_eq!(resp.status().as_u16(), 429);
        m.assert_async().await;
    }

    #[tokio::test]
    async fn test_rate_limit_middleware_x_ratelimit_reset() {
        let mut server = mockito::Server::new_async().await;
        let m = server
            .mock("GET", "/")
            .with_status(403)
            .with_header("x-ratelimit-remaining", "0")
            .with_header("x-ratelimit-reset", "0")
            .expect(3)
            .create_async()
            .await;

        let reqwest_client = reqwest::Client::new();
        let client = reqwest_middleware::ClientBuilder::new(reqwest_client)
            .with(RateLimitMiddleware)
            .build();

        let resp = client.get(server.url()).send().await.unwrap();
        assert_eq!(resp.status().as_u16(), 403);
        m.assert_async().await;
    }

    #[tokio::test]
    async fn test_rate_limit_middleware_distant_reset_fails_fast() {
        let mut server = mockito::Server::new_async().await;
        let reset = (jiff::Timestamp::now().as_second() + 3600).to_string();
        let m = server
            .mock("GET", "/")
            .with_status(403)
            .with_header("x-ratelimit-remaining", "0")
            .with_header("x-ratelimit-reset", &reset)
            .expect(1)
            .create_async()
            .await;

        let reqwest_client = reqwest::Client::new();
        let client = reqwest_middleware::ClientBuilder::new(reqwest_client)
            .with(RateLimitMiddleware)
            .build();

        let start = std::time::Instant::now();
        let resp = client.get(server.url()).send().await.unwrap();
        assert_eq!(resp.status().as_u16(), 403);
        assert!(start.elapsed() < std::time::Duration::from_secs(5));
        m.assert_async().await;
    }

    #[test]
    fn test_encode_decode_cached_value() {
        let val = "my_tag_value";
        let encoded = encode_cached_value(val);

        // Decode within TTL (1 hour) should succeed
        let decoded = decode_cached_value(encoded.as_bytes(), Duration::from_secs(3600));
        assert_eq!(decoded, Some(val.to_string()));

        // Decode with expired TTL should return None
        let decoded_expired = decode_cached_value(encoded.as_bytes(), Duration::from_secs(0));
        assert_eq!(decoded_expired, None);

        // Decode legacy cache entry (no timestamp prefix) should return None
        let decoded_legacy = decode_cached_value(b"legacy_raw_value", Duration::from_secs(3600));
        assert_eq!(decoded_legacy, None);
    }
}
