//! HTTP plumbing shared by the providers: client defaults (User-Agent, timeouts),
//! the retry and rate-limit middleware, [`BaseHttpClient`] with its JSON and
//! pagination helpers, and URL-safety helpers for values taken from scanned YAML.

use crate::core::DependencyName;
use crate::error::PinnerError;
use async_trait::async_trait;
use reqwest::header::{HeaderMap, HeaderValue, AUTHORIZATION};
use reqwest_middleware::{ClientBuilder, ClientWithMiddleware};
use reqwest_retry::{policies::ExponentialBackoff, RetryTransientMiddleware};
use std::time::Duration;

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
pub(crate) struct TransientExceptRateLimit;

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

/// Returns true if the status and headers mark the response as rate limited:
/// a 429, or a 403 with an exhausted quota or a `retry-after` header. Other
/// 403s are permission errors and are not worth retrying.
pub(crate) fn is_rate_limited(status: reqwest::StatusCode, headers: &HeaderMap) -> bool {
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
pub(crate) const MAX_RATE_LIMIT_WAIT_SECS: u64 = 15;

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
pub(crate) fn next_page_link(headers: &HeaderMap) -> Option<String> {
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
    pub(crate) fn is_same_origin(&self, url: &str) -> bool {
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
