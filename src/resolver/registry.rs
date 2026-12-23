use crate::core::is_oci_digest;
use crate::error::PinnerError;
use crate::resolver::http::{next_page_link, MAX_PAGES};
use async_trait::async_trait;
use reqwest::header::{ACCEPT, AUTHORIZATION, WWW_AUTHENTICATE};
use reqwest::{Method, StatusCode};
use reqwest_middleware::ClientWithMiddleware;
use serde::Deserialize;
use std::collections::HashMap;

#[cfg(test)]
use mockall::automock;

#[cfg_attr(test, automock)]
#[async_trait]
pub trait RegistryProvider: Send + Sync {
    /// Resolves a docker image tag to its digest.
    async fn resolve_digest(&self, image: &str, tag: &str) -> Result<String, PinnerError>;

    /// Verifies provenance/signature of a docker image.
    async fn verify_provenance(&self, image: &str, digest: &str) -> Result<bool, PinnerError>;
}

/// Media types accepted when fetching a manifest.
///
/// Multi-platform index types come first so a tag always resolves to the digest that
/// covers every platform, never to the single-platform (usually linux/amd64) manifest
/// that spec-compliant registries fall back to when an index is not accepted.
const MANIFEST_ACCEPT: &str = "application/vnd.oci.image.index.v1+json, \
application/vnd.docker.distribution.manifest.list.v2+json, \
application/vnd.oci.image.manifest.v1+json, \
application/vnd.docker.distribution.manifest.v2+json";

/// Host serving the Docker Hub registry API.
pub(crate) const DOCKER_HUB: &str = "registry-1.docker.io";

/// Splits an image name into its registry host and repository path.
///
/// Images without an explicit registry live on Docker Hub, where single-segment
/// names are official images under `library/` (e.g. `alpine` is `library/alpine`).
pub(crate) fn parse_image_ref(image: &str) -> (&str, String) {
    let (registry, repository) = match image.split_once('/') {
        Some((first, rest))
            if first.contains('.') || first.contains(':') || first == "localhost" =>
        {
            match first {
                "docker.io" | "index.docker.io" | DOCKER_HUB => (DOCKER_HUB, rest),
                _ => (first, rest),
            }
        }
        _ => (DOCKER_HUB, image),
    };

    if registry == DOCKER_HUB && !repository.contains('/') {
        (registry, format!("library/{}", repository))
    } else {
        (registry, repository.to_string())
    }
}

/// Parses the parameters of a `WWW-Authenticate: Bearer realm="…",service="…",scope="…"`
/// challenge. Returns `None` for non-Bearer challenges or when no realm is given.
fn parse_bearer_challenge(header: &str) -> Option<HashMap<String, String>> {
    let (scheme, mut rest) = header.trim().split_once(' ')?;
    if !scheme.eq_ignore_ascii_case("bearer") {
        return None;
    }

    let mut params = HashMap::new();
    while !rest.trim().is_empty() {
        let (key, after) = rest.split_once('=')?;
        let after = after.trim_start();
        let (value, remainder) = match after.strip_prefix('"') {
            Some(quoted) => {
                let end = quoted.find('"')?;
                (&quoted[..end], &quoted[end + 1..])
            }
            None => after.split_at(after.find(',').unwrap_or(after.len())),
        };
        params.insert(key.trim().to_ascii_lowercase(), value.trim().to_string());
        rest = remainder.trim_start().trim_start_matches(',');
    }

    params.contains_key("realm").then_some(params)
}

fn build_client() -> ClientWithMiddleware {
    let reqwest_client = crate::resolver::provider::http_client_builder()
        .build()
        .unwrap_or_else(|e| {
            tracing::warn!(
                "Failed to configure the registry HTTP client ({}); using defaults",
                e
            );
            reqwest::Client::new()
        });

    crate::resolver::provider::with_retries(reqwest_client)
}

/// Implementation of [`RegistryProvider`] for OCI-compliant registries.
#[derive(Clone)]
pub struct OciRegistryProvider {
    client: ClientWithMiddleware,
    auth_url: String,
    base_url_template: String,
    username: Option<String>,
    password: Option<String>,
    /// Registry host the explicit `username`/`password` belong to.
    credential_registry: String,
    offline: bool,
}

/// Normalizes a registry host as written by a user (`https://ghcr.io/`, `docker.io`)
/// to the host form produced by [`parse_image_ref`].
fn normalize_registry_host(host: &str) -> String {
    let host = host.trim();
    let host = host
        .strip_prefix("https://")
        .or_else(|| host.strip_prefix("http://"))
        .unwrap_or(host);
    let host = host.split('/').next().unwrap_or(host).to_ascii_lowercase();
    match host.as_str() {
        "docker.io" | "index.docker.io" => DOCKER_HUB.to_string(),
        _ => host,
    }
}

/// Returns true when a token realm URL may receive credentials: it must use
/// `https`, except for loopback hosts (local registries and tests).
fn is_trusted_realm(url: &reqwest::Url) -> bool {
    match url.scheme() {
        "https" => true,
        "http" => matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]")),
        _ => false,
    }
}

impl Default for OciRegistryProvider {
    fn default() -> Self {
        Self::new(None, None)
    }
}

impl OciRegistryProvider {
    pub fn new(username: Option<String>, password: Option<String>) -> Self {
        Self {
            client: build_client(),
            auth_url: "https://auth.docker.io/token".to_string(),
            base_url_template: "https://{registry}/v2/{repository}/manifests/{tag}".to_string(),
            username,
            password,
            credential_registry: DOCKER_HUB.to_string(),
            offline: false,
        }
    }

    /// Sets the registry host the explicit credentials are sent to.
    ///
    /// Explicit credentials are never sent to any other registry, so an image
    /// reference added to a workflow cannot harvest them. `None` keeps Docker Hub.
    pub fn with_credential_registry(mut self, registry: Option<String>) -> Self {
        if let Some(r) = registry.filter(|r| !r.trim().is_empty()) {
            self.credential_registry = normalize_registry_host(&r);
        }
        self
    }

    /// Set offline mode.
    pub fn with_offline(mut self, offline: bool) -> Self {
        self.offline = offline;
        self
    }

    #[cfg(test)]
    pub fn with_base_urls(auth_url: String, base_url_template: String) -> Self {
        Self {
            auth_url,
            base_url_template,
            ..Self::new(None, None)
        }
    }

    /// Fetches an anonymous or authenticated pull token for Docker Hub up front,
    /// saving a round-trip through the 401 challenge. Other registries return an
    /// empty token and are authenticated on demand (see [`Self::fetch_manifest`]).
    async fn get_token(&self, registry: &str, repository: &str) -> Result<String, PinnerError> {
        if registry != DOCKER_HUB {
            return Ok(String::new());
        }
        let url = format!(
            "{}?service=registry.docker.io&scope=repository:{}:pull",
            self.auth_url, repository
        );
        self.request_token(&url, registry).await
    }

    /// Exchanges a Bearer challenge for a token, as described by the OCI distribution
    /// spec. Credentials for `registry` are sent when available.
    async fn token_from_challenge(
        &self,
        challenge: &HashMap<String, String>,
        registry: &str,
        repository: &str,
    ) -> Result<String, PinnerError> {
        let default_scope = format!("repository:{}:pull", repository);
        let mut query = vec![(
            "scope",
            challenge
                .get("scope")
                .map_or(default_scope.as_str(), String::as_str),
        )];
        if let Some(service) = challenge.get("service") {
            query.push(("service", service));
        }
        let url = reqwest::Url::parse_with_params(&challenge["realm"], &query).map_err(|e| {
            PinnerError::Api(format!("Invalid auth realm from {}: {}", registry, e))
        })?;
        if !is_trusted_realm(&url) {
            return Err(PinnerError::Api(format!(
                "Refusing insecure auth realm '{}' from {}: realms must use https",
                url, registry
            )));
        }
        self.request_token(url.as_str(), registry).await
    }

    async fn request_token(&self, url: &str, registry: &str) -> Result<String, PinnerError> {
        let mut rb = self.client.get(url);
        if let (Some(u), Some(p)) = self.get_credentials(registry).await {
            rb = rb.basic_auth(u, Some(p));
        }

        let resp = rb
            .send()
            .await
            .map_err(|e| PinnerError::Api(format!("Failed to send auth request: {}", e)))?;

        if !resp.status().is_success() {
            return Err(PinnerError::Api(format!(
                "Failed to authenticate with {}: {}",
                registry,
                resp.status()
            )));
        }

        #[derive(Deserialize)]
        struct TokenResponse {
            token: Option<String>,
            access_token: Option<String>,
        }

        let res: TokenResponse = resp
            .json()
            .await
            .map_err(|e| PinnerError::Api(e.to_string()))?;
        res.token.or(res.access_token).ok_or_else(|| {
            PinnerError::Api(format!(
                "Auth response from {} contained no token",
                registry
            ))
        })
    }

    /// Returns the credentials to send to `registry`: the explicit ones when it is
    /// the configured credential registry, otherwise any from the Docker credential
    /// helper. The helper is an external process, so it runs on the blocking pool.
    async fn get_credentials(&self, registry: &str) -> (Option<String>, Option<String>) {
        if let (Some(u), Some(p)) = (&self.username, &self.password) {
            if registry == self.credential_registry {
                return (Some(u.clone()), Some(p.clone()));
            }
        }
        let registry = registry.to_string();
        tokio::task::spawn_blocking(move || docker_helper_credentials(&registry))
            .await
            .unwrap_or((None, None))
    }

    async fn send_manifest_request(
        &self,
        method: Method,
        url: &str,
        authorization: Option<&str>,
    ) -> Result<reqwest::Response, PinnerError> {
        let mut rb = self
            .client
            .request(method, url)
            .header(ACCEPT, MANIFEST_ACCEPT);
        if let Some(auth) = authorization {
            rb = rb.header(AUTHORIZATION, auth);
        }
        rb.send()
            .await
            .map_err(|e| PinnerError::Api(format!("Failed to fetch manifest {}: {}", url, e)))
    }

    /// Requests a manifest, authenticating as needed.
    ///
    /// Docker Hub is pre-authenticated; other registries are tried with Basic
    /// credentials (if configured) and, on a `401` Bearer challenge, retried with a
    /// token obtained from the challenge realm. This is what makes anonymous pulls
    /// from GHCR, Quay, GCR and similar registries work.
    async fn fetch_manifest(
        &self,
        method: Method,
        registry: &str,
        repository: &str,
        reference: &str,
    ) -> Result<reqwest::Response, PinnerError> {
        let url = self
            .base_url_template
            .replace("{registry}", registry)
            .replace("{repository}", repository)
            .replace("{tag}", reference);
        self.fetch_authenticated(method, &url, registry, repository)
            .await
    }

    /// Sends a request for `url` on `registry`, authenticating as described for
    /// [`Self::fetch_manifest`].
    async fn fetch_authenticated(
        &self,
        method: Method,
        url: &str,
        registry: &str,
        repository: &str,
    ) -> Result<reqwest::Response, PinnerError> {
        let token = self.get_token(registry, repository).await?;
        let authorization = if !token.is_empty() {
            Some(format!("Bearer {}", token))
        } else if let (Some(u), Some(p)) = self.get_credentials(registry).await {
            Some(format!("Basic {}", b64_encode(&format!("{}:{}", u, p))))
        } else {
            None
        };

        let resp = self
            .send_manifest_request(method.clone(), url, authorization.as_deref())
            .await?;
        if resp.status() != StatusCode::UNAUTHORIZED {
            return Ok(resp);
        }

        let challenge = resp
            .headers()
            .get(WWW_AUTHENTICATE)
            .and_then(|h| h.to_str().ok())
            .and_then(parse_bearer_challenge);
        match challenge {
            Some(challenge) => {
                let token = self
                    .token_from_challenge(&challenge, registry, repository)
                    .await?;
                self.send_manifest_request(method, url, Some(&format!("Bearer {}", token)))
                    .await
            }
            None => Ok(resp),
        }
    }

    /// Like [`Self::fetch_manifest`], but uses `HEAD` (which does not count against
    /// Docker Hub pull limits) and falls back to `GET` for registries that reject it.
    async fn head_manifest(
        &self,
        registry: &str,
        repository: &str,
        reference: &str,
    ) -> Result<reqwest::Response, PinnerError> {
        let resp = self
            .fetch_manifest(Method::HEAD, registry, repository, reference)
            .await?;
        if matches!(
            resp.status(),
            StatusCode::METHOD_NOT_ALLOWED | StatusCode::NOT_IMPLEMENTED
        ) {
            return self
                .fetch_manifest(Method::GET, registry, repository, reference)
                .await;
        }
        Ok(resp)
    }

    /// Returns whether a cosign signature is attached to the image. The signature is
    /// not validated cryptographically.
    ///
    /// Cosign has stored signatures in three places, tried in this order:
    /// 1. the `sha256-<hex>.sig` tag (the default before cosign 3);
    /// 2. the OCI 1.1 referrers of the image;
    /// 3. the `sha256-<hex>` tag, the standard fallback listing the referrers on
    ///    registries without a referrers API, such as GHCR.
    async fn verify_signature(&self, image: &str, digest: &str) -> Result<bool, PinnerError> {
        if self.offline {
            return Err(PinnerError::Offline(format!(
                "Network request to verify OCI signature for {}@{} is disabled in offline mode",
                image, digest
            )));
        }

        let digest_str = if digest.starts_with("sha256:") {
            digest.to_string()
        } else {
            self.resolve_digest(image, digest).await?
        };

        let (registry, repository) = parse_image_ref(image);
        let digest_hex = digest_str.strip_prefix("sha256:").unwrap_or(&digest_str);
        let sig_tag = format!("sha256-{}.sig", digest_hex);

        let resp = self.head_manifest(registry, &repository, &sig_tag).await?;
        if resp.status().is_success() {
            return Ok(true);
        }
        if resp.status() != StatusCode::NOT_FOUND {
            return Err(signature_error(image, &resp));
        }

        if self
            .has_signature_referrer(image, registry, &repository, &digest_str)
            .await?
        {
            return Ok(true);
        }

        let fallback_tag = format!("sha256-{}", digest_hex);
        let resp = self
            .fetch_manifest(Method::GET, registry, &repository, &fallback_tag)
            .await?;
        match resp.status() {
            StatusCode::NOT_FOUND => Ok(false),
            status if status.is_success() => lists_signature(resp, image).await,
            _ => Err(signature_error(image, &resp)),
        }
    }

    /// Looks for a signature through the OCI 1.1 referrers API. Returns `false` too if
    /// the registry does not implement it.
    async fn has_signature_referrer(
        &self,
        image: &str,
        registry: &str,
        repository: &str,
        digest: &str,
    ) -> Result<bool, PinnerError> {
        let first = self
            .base_url_template
            .replace("/manifests/{tag}", "/referrers/{digest}")
            .replace("{registry}", registry)
            .replace("{repository}", repository)
            .replace("{digest}", digest);
        let mut next = Some(first);
        for _ in 0..MAX_PAGES {
            let Some(url) = next.take() else {
                return Ok(false);
            };
            let resp = self
                .fetch_authenticated(Method::GET, &url, registry, repository)
                .await?;
            if matches!(
                resp.status(),
                StatusCode::NOT_FOUND
                    | StatusCode::METHOD_NOT_ALLOWED
                    | StatusCode::NOT_IMPLEMENTED
            ) {
                return Ok(false);
            }
            if !resp.status().is_success() {
                return Err(signature_error(image, &resp));
            }
            next = next_page_on_same_host(&url, resp.headers());
            if lists_signature(resp, image).await? {
                return Ok(true);
            }
        }
        if next.is_none() {
            return Ok(false);
        }
        Err(PinnerError::Api(format!(
            "The registry lists more than {} pages of referrers for {}",
            MAX_PAGES, image
        )))
    }
}

/// Resolves the next page of a paginated registry response. Links to other hosts are
/// ignored, so credentials are never sent there.
fn next_page_on_same_host(url: &str, headers: &reqwest::header::HeaderMap) -> Option<String> {
    let current = reqwest::Url::parse(url).ok()?;
    let next = current.join(&next_page_link(headers)?).ok()?;
    (next.origin() == current.origin()).then(|| next.to_string())
}

fn signature_error(image: &str, resp: &reqwest::Response) -> PinnerError {
    PinnerError::Api(format!(
        "Failed to fetch signature manifest for {}: HTTP {}",
        image,
        resp.status()
    ))
}

/// Returns true if the image index in `resp` lists a cosign signature.
async fn lists_signature(resp: reqwest::Response, image: &str) -> Result<bool, PinnerError> {
    let index: ReferrersIndex = resp
        .json()
        .await
        .map_err(|e| PinnerError::Api(format!("Invalid referrers list for {}: {}", image, e)))?;
    Ok(index.manifests.iter().any(Referrer::is_signature))
}

/// The list of artifacts referring to an image.
#[derive(Deserialize)]
struct ReferrersIndex {
    #[serde(default)]
    manifests: Vec<Referrer>,
}

#[derive(Deserialize)]
struct Referrer {
    #[serde(rename = "artifactType")]
    artifact_type: Option<String>,
    annotations: Option<HashMap<String, String>>,
}

impl Referrer {
    /// Returns true for a cosign signature. Sigstore bundles also carry attestations
    /// (SBOMs, build provenance, …), which are told apart by their predicate type.
    fn is_signature(&self) -> bool {
        self.artifact_type
            .as_deref()
            .is_some_and(|t| t.starts_with("application/vnd.dev.sigstore.bundle"))
            && self
                .annotations
                .as_ref()
                .and_then(|a| a.get("dev.sigstore.bundle.predicateType"))
                .is_some_and(|p| p == "https://sigstore.dev/cosign/sign/v1")
    }
}

/// Looks `registry` up in the Docker credential store (`docker-credential-*`).
fn docker_helper_credentials(registry: &str) -> (Option<String>, Option<String>) {
    let lookup_registry = if registry == DOCKER_HUB || registry == "docker.io" {
        "https://index.docker.io/v1/"
    } else {
        registry
    };

    #[cfg(not(test))]
    {
        use docker_credential::{get_credential, DockerCredential};
        match get_credential(lookup_registry) {
            Ok(DockerCredential::UsernamePassword(username, password)) => {
                (Some(username), Some(password))
            }
            _ => {
                if lookup_registry != registry {
                    if let Ok(DockerCredential::UsernamePassword(username, password)) =
                        get_credential(registry)
                    {
                        return (Some(username), Some(password));
                    }
                }
                (None, None)
            }
        }
    }
    #[cfg(test)]
    {
        let _ = lookup_registry;
        (None, None)
    }
}

fn content_digest(resp: &reqwest::Response) -> Option<String> {
    resp.headers()
        .get("Docker-Content-Digest")
        .and_then(|h| h.to_str().ok())
        .map(|s| s.trim().to_string())
}

#[async_trait]
impl RegistryProvider for OciRegistryProvider {
    async fn resolve_digest(&self, image: &str, tag: &str) -> Result<String, PinnerError> {
        if self.offline {
            return Err(PinnerError::Offline(format!(
                "Network request to resolve OCI digest for {}@{} is disabled in offline mode",
                image, tag
            )));
        }

        let (registry, repository) = parse_image_ref(image);
        let mut resp = self.head_manifest(registry, &repository, tag).await?;

        // A few registries omit the digest header on HEAD responses.
        if resp.status().is_success() && content_digest(&resp).is_none() {
            resp = self
                .fetch_manifest(Method::GET, registry, &repository, tag)
                .await?;
        }

        if !resp.status().is_success() {
            return Err(PinnerError::Api(format!(
                "Failed to fetch manifest for {}:{}: HTTP {}",
                image,
                tag,
                resp.status()
            )));
        }

        let digest = content_digest(&resp).ok_or_else(|| {
            PinnerError::Api(format!(
                "Digest not found in registry response for {}:{}",
                image, tag
            ))
        })?;
        if !is_oci_digest(&digest) {
            return Err(PinnerError::Api(format!(
                "Registry returned an invalid digest '{}' for {}:{}",
                digest, image, tag
            )));
        }
        Ok(digest)
    }

    async fn verify_provenance(&self, image: &str, digest: &str) -> Result<bool, PinnerError> {
        if self.offline {
            return Err(PinnerError::Offline(format!(
                "Network request to verify OCI provenance for {}@{} is disabled in offline mode",
                image, digest
            )));
        }
        self.verify_signature(image, digest).await
    }
}

fn b64_encode(s: &str) -> String {
    use base64::{engine::general_purpose, Engine as _};
    general_purpose::STANDARD.encode(s)
}

#[cfg(test)]
mod tests {
    use super::*;
    use mockito::Server;

    #[test]
    fn test_b64_encode() {
        assert_eq!(b64_encode(""), "");
        assert_eq!(b64_encode("user:pass"), "dXNlcjpwYXNz");
        assert_eq!(b64_encode("hello world"), "aGVsbG8gd29ybGQ=");
    }

    #[tokio::test]
    async fn test_resolve_digest_docker_hub() {
        let mut server = Server::new_async().await;
        let token_resp = r#"{"token":"test-token"}"#;
        let auth_path = "/token";
        let _m1 = server
            .mock("GET", mockito::Matcher::Any)
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(token_resp)
            .create_async()
            .await;

        let digest = "sha256:1111111111111111111111111111111111111111111111111111111111111111";
        let _m2 = server
            .mock("HEAD", "/v2/library/alpine/manifests/latest")
            .with_status(200)
            .with_header("Docker-Content-Digest", digest)
            .create_async()
            .await;

        let mut provider = OciRegistryProvider::new(None, None);
        provider.auth_url = format!("{}{}", server.url(), auth_path);
        provider.base_url_template =
            format!("{}{}", server.url(), "/v2/{repository}/manifests/{tag}");

        let res = provider.resolve_digest("alpine", "latest").await.unwrap();
        assert_eq!(res, digest);
    }

    #[tokio::test]
    async fn test_resolve_digest_ghcr() {
        let mut server = Server::new_async().await;
        let digest = "sha256:2222222222222222222222222222222222222222222222222222222222222222";
        let _m = server
            .mock("HEAD", "/v2/my-org/my-repo/manifests/v1")
            .with_status(200)
            .with_header("Docker-Content-Digest", digest)
            .create_async()
            .await;

        let mut provider = OciRegistryProvider::new(None, None);
        provider.base_url_template =
            format!("{}{}", server.url(), "/v2/{repository}/manifests/{tag}");

        let res = provider
            .resolve_digest("ghcr.io/my-org/my-repo", "v1")
            .await
            .unwrap();
        assert_eq!(res, digest);
    }

    #[tokio::test]
    async fn test_resolve_digest_invalid_token_json() {
        let mut server = Server::new_async().await;
        let _m = server
            .mock("GET", mockito::Matcher::Any)
            .with_status(200)
            .with_body("invalid json")
            .create_async()
            .await;

        let mut provider = OciRegistryProvider::new(None, None);
        provider.auth_url = server.url();

        let res = provider.resolve_digest("alpine", "latest").await;
        assert!(res.is_err());
    }

    #[tokio::test]
    async fn test_oci_auth_headers() {
        let mut server = Server::new_async().await;
        let _m = server
            .mock("HEAD", "/v2/repo/manifests/latest")
            .with_status(200)
            .with_header(
                "Docker-Content-Digest",
                "sha256:1111111111111111111111111111111111111111111111111111111111111111",
            )
            .create_async()
            .await;

        let mut provider = OciRegistryProvider::new(None, None);
        provider.base_url_template =
            format!("{}{}", server.url(), "/v2/{repository}/manifests/{tag}");

        provider
            .resolve_digest("localhost/repo", "latest")
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn test_oci_auth_with_credentials() {
        let mut server = Server::new_async().await;
        let auth = b64_encode("user:pass");
        let _m = server
            .mock("HEAD", "/v2/repo/manifests/latest")
            .match_header("Authorization", format!("Basic {}", auth).as_str())
            .with_status(200)
            .with_header(
                "Docker-Content-Digest",
                "sha256:1111111111111111111111111111111111111111111111111111111111111111",
            )
            .create_async()
            .await;

        let mut provider = OciRegistryProvider::new(Some("user".into()), Some("pass".into()))
            .with_credential_registry(Some("http://localhost/".into()));
        provider.base_url_template =
            format!("{}{}", server.url(), "/v2/{repository}/manifests/{tag}");

        provider
            .resolve_digest("localhost/repo", "latest")
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn test_oci_credentials_not_sent_to_other_registries() {
        let mut server = Server::new_async().await;
        let _m = server
            .mock("HEAD", "/v2/repo/manifests/latest")
            .match_header("Authorization", mockito::Matcher::Missing)
            .with_status(200)
            .with_header("Docker-Content-Digest", DIGEST)
            .create_async()
            .await;

        // Credentials belong to ghcr.io; an image on another host must not get them.
        let mut provider = OciRegistryProvider::new(Some("user".into()), Some("pass".into()))
            .with_credential_registry(Some("ghcr.io".into()));
        provider.base_url_template =
            format!("{}{}", server.url(), "/v2/{repository}/manifests/{tag}");

        let res = provider
            .resolve_digest("evil.example/repo", "latest")
            .await
            .unwrap();
        assert_eq!(res, DIGEST);
    }

    #[test]
    fn test_normalize_registry_host() {
        assert_eq!(normalize_registry_host("docker.io"), DOCKER_HUB);
        assert_eq!(
            normalize_registry_host("https://index.docker.io/v1/"),
            DOCKER_HUB
        );
        assert_eq!(normalize_registry_host(" https://GHCR.io/ "), "ghcr.io");
        assert_eq!(normalize_registry_host("localhost:5000"), "localhost:5000");
    }

    #[test]
    fn test_is_trusted_realm() {
        let ok = |u: &str| is_trusted_realm(&reqwest::Url::parse(u).unwrap());
        assert!(ok("https://auth.example/token"));
        assert!(ok("http://127.0.0.1:1234/token"));
        assert!(ok("http://localhost/token"));
        assert!(!ok("http://auth.example/token"));
        assert!(!ok("ftp://auth.example/token"));
    }

    #[tokio::test]
    async fn test_resolve_digest_rejects_insecure_realm() {
        let mut server = Server::new_async().await;
        let _unauth = server
            .mock("HEAD", "/v2/org/repo/manifests/v1")
            .with_status(401)
            .with_header(
                "WWW-Authenticate",
                r#"Bearer realm="http://evil.example/token",service="x""#,
            )
            .create_async()
            .await;

        let err = provider_for(&server)
            .resolve_digest("ghcr.io/org/repo", "v1")
            .await
            .unwrap_err();
        assert!(err.to_string().contains("insecure auth realm"), "{err}");
    }

    #[tokio::test]
    async fn test_oci_auth_ecr_fallback() {
        let mut server = Server::new_async().await;
        let ecr_registry = "123456789012.dkr.ecr.us-east-1.amazonaws.com";
        let _m = server
            .mock("HEAD", "/v2/my-repo/manifests/latest")
            .with_status(200)
            .with_header(
                "Docker-Content-Digest",
                "sha256:2222222222222222222222222222222222222222222222222222222222222222",
            )
            .create_async()
            .await;

        let mut provider = OciRegistryProvider::new(None, None);
        provider.base_url_template =
            format!("{}{}", server.url(), "/v2/{repository}/manifests/{tag}");

        let res = provider
            .resolve_digest(&format!("{}/my-repo", ecr_registry), "latest")
            .await
            .unwrap();
        assert_eq!(
            res,
            "sha256:2222222222222222222222222222222222222222222222222222222222222222"
        );
    }

    #[tokio::test]
    async fn test_oci_registry_provider_offline_mode() {
        let provider = OciRegistryProvider::new(None, None).with_offline(true);
        let res = provider.resolve_digest("alpine", "latest").await;
        assert!(res.is_err());
        assert!(matches!(res.unwrap_err(), PinnerError::Offline(_)));

        let res = provider.verify_provenance("alpine", "sha256:digest").await;
        assert!(res.is_err());
        assert!(matches!(res.unwrap_err(), PinnerError::Offline(_)));
    }

    #[test]
    fn test_oci_registry_provider_default() {
        let _ = OciRegistryProvider::default();
    }

    #[test]
    fn test_oci_registry_provider_with_base_urls() {
        let _ = OciRegistryProvider::with_base_urls("auth_url".to_string(), "base_url".to_string());
    }

    #[tokio::test]
    async fn test_oci_registry_provider_verify_provenance_mocked() {
        let mut server = Server::new_async().await;
        let _m = server
            .mock("HEAD", "/v2/repo/manifests/sha256-1111111111111111111111111111111111111111111111111111111111111111.sig")
            .with_status(200)
            .create_async()
            .await;

        let mut provider = OciRegistryProvider::new(None, None);
        provider.base_url_template =
            format!("{}{}", server.url(), "/v2/{repository}/manifests/{tag}");

        let res = provider
            .verify_provenance(
                "localhost/repo",
                "sha256:1111111111111111111111111111111111111111111111111111111111111111",
            )
            .await
            .unwrap();
        assert!(res);
    }

    #[tokio::test]
    async fn test_oci_registry_provider_verify_provenance_not_found() {
        let mut server = Server::new_async().await;
        let _m = server
            .mock("HEAD", "/v2/repo/manifests/sha256-1111111111111111111111111111111111111111111111111111111111111111.sig")
            .with_status(404)
            .create_async()
            .await;
        // Neither the referrers API nor the fallback tag exists.
        let others = server
            .mock("GET", mockito::Matcher::Any)
            .with_status(404)
            .expect(2)
            .create_async()
            .await;

        let mut provider = OciRegistryProvider::new(None, None);
        provider.base_url_template =
            format!("{}{}", server.url(), "/v2/{repository}/manifests/{tag}");

        let res = provider
            .verify_provenance(
                "localhost/repo",
                "sha256:1111111111111111111111111111111111111111111111111111111111111111",
            )
            .await
            .unwrap();
        assert!(!res);
        others.assert_async().await;
    }

    #[tokio::test]
    async fn test_oci_registry_provider_verify_provenance_tag_mocked() {
        let mut server = Server::new_async().await;
        let _m1 = server
            .mock("HEAD", "/v2/repo/manifests/latest")
            .with_status(200)
            .with_header(
                "Docker-Content-Digest",
                "sha256:1111111111111111111111111111111111111111111111111111111111111111",
            )
            .create_async()
            .await;
        let _m2 = server
            .mock("HEAD", "/v2/repo/manifests/sha256-1111111111111111111111111111111111111111111111111111111111111111.sig")
            .with_status(200)
            .create_async()
            .await;

        let mut provider = OciRegistryProvider::new(None, None);
        provider.base_url_template =
            format!("{}{}", server.url(), "/v2/{repository}/manifests/{tag}");

        let res = provider
            .verify_provenance("localhost/repo", "latest")
            .await
            .unwrap();
        assert!(res);
    }

    #[tokio::test]
    async fn test_resolve_digest_docker_hub_with_credentials() {
        let mut server = Server::new_async().await;
        let token_resp = r#"{"token":"test-token"}"#;
        let auth_path = "/token";
        let auth = b64_encode("user:pass");
        let _m1 = server
            .mock("GET", mockito::Matcher::Any)
            .match_header("Authorization", format!("Basic {}", auth).as_str())
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(token_resp)
            .create_async()
            .await;

        let digest = "sha256:1111111111111111111111111111111111111111111111111111111111111111";
        let _m2 = server
            .mock("HEAD", "/v2/library/alpine/manifests/latest")
            .with_status(200)
            .with_header("Docker-Content-Digest", digest)
            .create_async()
            .await;

        let mut provider = OciRegistryProvider::new(Some("user".into()), Some("pass".into()));
        provider.auth_url = format!("{}{}", server.url(), auth_path);
        provider.base_url_template =
            format!("{}{}", server.url(), "/v2/{repository}/manifests/{tag}");

        let res = provider.resolve_digest("alpine", "latest").await.unwrap();
        assert_eq!(res, digest);
    }

    #[tokio::test]
    async fn test_resolve_digest_docker_hub_auth_failure() {
        let mut server = Server::new_async().await;
        let auth_path = "/token";
        let _m1 = server
            .mock("GET", mockito::Matcher::Any)
            .with_status(401)
            .create_async()
            .await;

        let mut provider = OciRegistryProvider::new(None, None);
        provider.auth_url = format!("{}{}", server.url(), auth_path);

        let res = provider.resolve_digest("alpine", "latest").await;
        assert!(res.is_err());
    }

    #[tokio::test]
    async fn test_resolve_digest_manifest_failure() {
        let mut server = Server::new_async().await;
        let _m = server
            .mock("HEAD", "/v2/repo/manifests/latest")
            .with_status(404)
            .create_async()
            .await;

        let mut provider = OciRegistryProvider::new(None, None);
        provider.base_url_template =
            format!("{}{}", server.url(), "/v2/{repository}/manifests/{tag}");

        let res = provider.resolve_digest("localhost/repo", "latest").await;
        assert!(res.is_err());
    }

    const DIGEST: &str = "sha256:3333333333333333333333333333333333333333333333333333333333333333";

    fn provider_for(server: &Server) -> OciRegistryProvider {
        OciRegistryProvider::with_base_urls(
            format!("{}/token", server.url()),
            format!("{}{}", server.url(), "/v2/{repository}/manifests/{tag}"),
        )
    }

    #[test]
    fn test_parse_image_ref() {
        assert_eq!(
            parse_image_ref("alpine"),
            (DOCKER_HUB, "library/alpine".to_string())
        );
        assert_eq!(
            parse_image_ref("cimg/base"),
            (DOCKER_HUB, "cimg/base".to_string())
        );
        assert_eq!(
            parse_image_ref("docker.io/alpine"),
            (DOCKER_HUB, "library/alpine".to_string())
        );
        assert_eq!(
            parse_image_ref("docker.io/library/node"),
            (DOCKER_HUB, "library/node".to_string())
        );
        assert_eq!(
            parse_image_ref("ghcr.io/org/repo"),
            ("ghcr.io", "org/repo".to_string())
        );
        assert_eq!(
            parse_image_ref("localhost:5000/repo"),
            ("localhost:5000", "repo".to_string())
        );
    }

    #[test]
    fn test_parse_bearer_challenge() {
        let c = parse_bearer_challenge(
            r#"Bearer realm="https://ghcr.io/token",service="ghcr.io",scope="repository:a/b:pull,push""#,
        )
        .unwrap();
        assert_eq!(c["realm"], "https://ghcr.io/token");
        assert_eq!(c["service"], "ghcr.io");
        assert_eq!(c["scope"], "repository:a/b:pull,push");

        let c = parse_bearer_challenge("bearer realm=https://r/token, service=svc").unwrap();
        assert_eq!(c["realm"], "https://r/token");
        assert_eq!(c["service"], "svc");

        assert!(parse_bearer_challenge(r#"Basic realm="x""#).is_none());
        assert!(parse_bearer_challenge(r#"Bearer service="x""#).is_none());
    }

    #[tokio::test]
    async fn test_resolve_digest_requests_multi_arch_index() {
        let mut server = Server::new_async().await;
        let _m = server
            .mock("HEAD", "/v2/org/repo/manifests/v1")
            .match_header(
                "Accept",
                mockito::Matcher::Regex(
                    r"^application/vnd\.oci\.image\.index\.v1\+json, application/vnd\.docker\.distribution\.manifest\.list\.v2\+json".into(),
                ),
            )
            .with_status(200)
            .with_header("Docker-Content-Digest", DIGEST)
            .create_async()
            .await;

        let res = provider_for(&server)
            .resolve_digest("ghcr.io/org/repo", "v1")
            .await
            .unwrap();
        assert_eq!(res, DIGEST);
    }

    #[tokio::test]
    async fn test_resolve_digest_follows_bearer_challenge() {
        let mut server = Server::new_async().await;
        let challenge = format!(
            r#"Bearer realm="{}/token",service="ghcr.io",scope="repository:org/repo:pull""#,
            server.url()
        );
        let _unauth = server
            .mock("HEAD", "/v2/org/repo/manifests/v1")
            .match_header("Authorization", mockito::Matcher::Missing)
            .with_status(401)
            .with_header("WWW-Authenticate", &challenge)
            .create_async()
            .await;
        let _token = server
            .mock("GET", "/token")
            .match_query(mockito::Matcher::AllOf(vec![
                mockito::Matcher::UrlEncoded("service".into(), "ghcr.io".into()),
                mockito::Matcher::UrlEncoded("scope".into(), "repository:org/repo:pull".into()),
            ]))
            .with_status(200)
            .with_body(r#"{"token":"anon-token"}"#)
            .create_async()
            .await;
        let _auth = server
            .mock("HEAD", "/v2/org/repo/manifests/v1")
            .match_header("Authorization", "Bearer anon-token")
            .with_status(200)
            .with_header("Docker-Content-Digest", DIGEST)
            .create_async()
            .await;

        let res = provider_for(&server)
            .resolve_digest("ghcr.io/org/repo", "v1")
            .await
            .unwrap();
        assert_eq!(res, DIGEST);
    }

    #[tokio::test]
    async fn test_resolve_digest_falls_back_to_get() {
        let mut server = Server::new_async().await;
        let _head = server
            .mock("HEAD", "/v2/org/repo/manifests/v1")
            .with_status(405)
            .create_async()
            .await;
        let _get = server
            .mock("GET", "/v2/org/repo/manifests/v1")
            .with_status(200)
            .with_header("Docker-Content-Digest", DIGEST)
            .create_async()
            .await;

        let res = provider_for(&server)
            .resolve_digest("ghcr.io/org/repo", "v1")
            .await
            .unwrap();
        assert_eq!(res, DIGEST);
    }

    #[tokio::test]
    async fn test_resolve_digest_rejects_invalid_digest() {
        let mut server = Server::new_async().await;
        let _m = server
            .mock("HEAD", "/v2/org/repo/manifests/v1")
            .with_status(200)
            .with_header("Docker-Content-Digest", "sha256:not-a-digest")
            .create_async()
            .await;

        let err = provider_for(&server)
            .resolve_digest("ghcr.io/org/repo", "v1")
            .await
            .unwrap_err();
        assert!(err.to_string().contains("invalid digest"));
    }

    #[tokio::test]
    async fn test_resolve_digest_error_names_image() {
        let mut server = Server::new_async().await;
        let _m = server
            .mock("HEAD", "/v2/org/repo/manifests/v1")
            .with_status(404)
            .create_async()
            .await;

        let err = provider_for(&server)
            .resolve_digest("ghcr.io/org/repo", "v1")
            .await
            .unwrap_err();
        assert!(err.to_string().contains("ghcr.io/org/repo:v1"));
    }

    /// Checks an image whose `.sig` tag does not exist, with the given responses from
    /// the referrers API and the fallback tag.
    async fn verify_with_referrers(
        api: (usize, &str),
        fallback: (usize, &str),
    ) -> Result<bool, PinnerError> {
        let hex = "1".repeat(64);
        let mut server = Server::new_async().await;
        let _sig = server
            .mock("HEAD", mockito::Matcher::Any)
            .with_status(404)
            .create_async()
            .await;
        let _api = server
            .mock("GET", format!("/v2/o/r/referrers/sha256:{hex}").as_str())
            .with_status(api.0)
            .with_body(api.1)
            .create_async()
            .await;
        let _fallback = server
            .mock("GET", format!("/v2/o/r/manifests/sha256-{hex}").as_str())
            .with_status(fallback.0)
            .with_body(fallback.1)
            .create_async()
            .await;
        let mut provider = OciRegistryProvider::new(None, None);
        provider.base_url_template =
            format!("{}{}", server.url(), "/v2/{repository}/manifests/{tag}");
        provider
            .verify_provenance("localhost/o/r", &format!("sha256:{hex}"))
            .await
    }

    #[tokio::test]
    async fn test_signature_found_through_referrers() {
        let bundle = |predicate: &str| {
            format!(
                r#"{{"manifests":[{{"digest":"sha256:0"}},
                    {{"artifactType":"application/vnd.dev.sigstore.bundle.v0.3+json",
                     "annotations":{{"dev.sigstore.bundle.predicateType":"{predicate}"}}}}]}}"#
            )
        };
        let signature = bundle("https://sigstore.dev/cosign/sign/v1");
        let attestation = bundle("https://slsa.dev/provenance/v1");
        let missing = (404, "");

        assert!(verify_with_referrers((200, &signature), missing)
            .await
            .unwrap());
        // GHCR: no referrers API, only the fallback tag.
        assert!(verify_with_referrers(missing, (200, &signature))
            .await
            .unwrap());
        // An attestation is not a signature.
        assert!(!verify_with_referrers((200, &attestation), missing)
            .await
            .unwrap());
        assert!(!verify_with_referrers((200, "{}"), (200, &attestation))
            .await
            .unwrap());
        // A failed lookup is not an unsigned image.
        assert!(verify_with_referrers((403, ""), missing).await.is_err());
        assert!(verify_with_referrers(missing, (403, "")).await.is_err());
        assert!(verify_with_referrers((200, "<html>"), missing)
            .await
            .is_err());
    }

    #[tokio::test]
    async fn test_signature_found_on_a_later_referrers_page() {
        let hex = "1".repeat(64);
        let path = format!("/v2/o/r/referrers/sha256:{hex}");
        let mut server = Server::new_async().await;
        let _sig = server
            .mock("HEAD", mockito::Matcher::Any)
            .with_status(404)
            .create_async()
            .await;
        let _first = server
            .mock("GET", path.as_str())
            .with_header("link", &format!(r#"<{path}?page=2>; rel="next""#))
            .with_body(r#"{"manifests":[]}"#)
            .create_async()
            .await;
        let _second = server
            .mock("GET", format!("{path}?page=2").as_str())
            .with_body(
                r#"{"manifests":[{"artifactType":"application/vnd.dev.sigstore.bundle.v0.3+json",
                    "annotations":{"dev.sigstore.bundle.predicateType":"https://sigstore.dev/cosign/sign/v1"}}]}"#,
            )
            .create_async()
            .await;
        let mut provider = OciRegistryProvider::new(None, None);
        provider.base_url_template =
            format!("{}{}", server.url(), "/v2/{repository}/manifests/{tag}");
        assert!(provider
            .verify_provenance("localhost/o/r", &format!("sha256:{hex}"))
            .await
            .unwrap());
    }
}
