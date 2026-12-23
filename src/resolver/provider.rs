//! The [`RemoteProvider`] trait implemented by every forge client.
//!
//! The supporting pieces live in their own modules and are re-exported here, so
//! `crate::resolver::provider::*` paths keep working:
//! [`http`](crate::resolver::http) (client defaults, retries, [`BaseHttpClient`]),
//! [`cache`](crate::resolver::cache) ([`CachedProvider`]) and
//! [`routing`](crate::resolver::routing) ([`ProviderRegistry`], [`UnifiedProvider`]).

use crate::core::{BranchName, DependencyName, DependencyRef};
use crate::error::PinnerError;
use async_trait::async_trait;

pub use crate::resolver::cache::CachedProvider;
pub(crate) use crate::resolver::cache::{decode_cached_value, encode_cached_value};
pub(crate) use crate::resolver::http::{
    encode_path_segment, http_client_builder, with_retries, MAX_PAGES,
};
pub use crate::resolver::http::{
    BaseHttpClient, RateLimitMiddleware, RefResponse, ReleaseResponse, RepoResponse,
};
pub use crate::resolver::routing::{
    ProviderRegistry, ProviderTypeInfo, UnifiedProvider, UnifiedProviderConfig,
};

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

    /// Returns the tags that currently point at the commit `sha`.
    ///
    /// The default is an empty list, for providers that cannot look this up.
    /// Decorators and facades must forward the call, or the result is lost.
    async fn tags_for_commit(
        &self,
        _action: &DependencyName,
        _sha: &str,
        _key: &str,
    ) -> Result<Vec<String>, PinnerError> {
        Ok(Vec::new())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::resolver::bitbucket::ReqwestBitbucketProvider;
    use crate::resolver::forgejo::ReqwestForgejoProvider;
    use crate::resolver::github::ReqwestGithubProvider;
    use crate::resolver::gitlab::ReqwestGitLabProvider;
    use crate::resolver::http::*;
    use crate::resolver::routing::*;
    use reqwest::header::{HeaderMap, HeaderValue};
    use reqwest::{Response, StatusCode};
    use std::time::Duration;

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

    #[tokio::test]
    async fn test_cached_list_tags_is_not_shared_with_zero_ttl() {
        let mut inner = MockRemoteProvider::new();
        inner
            .expect_list_tags()
            .times(2)
            .returning(|_, _| Ok(vec!["v1".to_string()]));
        let cached = CachedProvider::new(inner, None, false, Duration::ZERO);
        let action = DependencyName::from("o/r");
        assert_eq!(cached.list_tags(&action, "uses").await.unwrap(), vec!["v1"]);
        assert_eq!(cached.list_tags(&action, "uses").await.unwrap(), vec!["v1"]);
    }

    #[test]
    fn test_routing_honors_configured_self_hosted_hosts() {
        let registry = ProviderRegistry::new(UnifiedProviderConfig {
            forgejo_url: "https://git.example.com".to_string(),
            gitlab_url: "https://gitlab.example.com:8443".to_string(),
            ..Default::default()
        })
        .unwrap();
        let route = |name: &str| {
            let (_, info, action) = registry.route("uses", &DependencyName::from(name)).unwrap();
            (info.variant.clone(), action.0)
        };
        assert_eq!(
            route("https://git.example.com/org/act"),
            ("Forgejo".into(), "org/act".into())
        );
        assert_eq!(
            route("gitlab.example.com:8443/group/proj"),
            ("GitLab".into(), "group/proj".into())
        );
        // Codeberg is still recognized next to the configured host.
        assert_eq!(route("codeberg.org/o/r").0, "Forgejo");
    }

    #[test]
    fn test_empty_registry_routes_to_an_error() {
        let registry = ProviderRegistry {
            providers: Vec::new(),
            component_host: None,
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

    #[test]
    fn test_component_routing_stays_on_the_configured_instance() {
        let registry = ProviderRegistry::new(UnifiedProviderConfig {
            gitlab_url: "https://gitlab.example.com:8443".to_string(),
            ..Default::default()
        })
        .unwrap();
        let route = |name: &str| {
            registry
                .route("component", &DependencyName::from(name))
                .map(|(_, info, project)| (info.variant.clone(), project.0))
        };
        for host in [
            "$CI_SERVER_FQDN",
            "${CI_SERVER_HOST}",
            "gitlab.example.com:8443",
        ] {
            assert_eq!(
                route(&format!("{host}/group/sub/project/name")).unwrap(),
                ("GitLab".into(), "group/sub/project".into())
            );
        }
        // Another instance: the same path here is a different project.
        let err = route("gitlab.com/group/project/name").unwrap_err();
        assert!(
            err.to_string().contains("not the configured GitLab"),
            "{err}"
        );
        assert!(!err.is_fatal());
        assert!(route("$CI_SERVER_FQDN/project/name").is_err());
        assert!(route("name").is_err());
    }
}
