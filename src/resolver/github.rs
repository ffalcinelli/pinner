use crate::core::{BranchName, DependencyName, DependencyRef};
use crate::error::PinnerError;
use crate::resolver::provider::{
    BaseHttpClient, RefResponse, ReleaseResponse, RemoteProvider, RepoResponse,
};
use async_trait::async_trait;

/// Default implementation of [`RemoteProvider`] for GitHub using `reqwest`.
pub struct ReqwestGithubProvider {
    pub base: BaseHttpClient,
}

impl ReqwestGithubProvider {
    pub fn new(base_url: String, token: Option<String>) -> Result<Self, PinnerError> {
        Ok(Self {
            base: BaseHttpClient::new(base_url, token, "Bearer", "GITHUB_TOKEN")?,
        })
    }

    async fn fetch_tags(&self, action: &DependencyName) -> Result<Vec<Tag>, PinnerError> {
        let repo = action.repository_path();
        let url = format!("{}/repos/{}/tags?per_page=100", self.base.base_url, repo);
        Ok(self
            .base
            .get_json_pages(&url, action)
            .await?
            .unwrap_or_default())
    }
}

/// An entry of the repository tags endpoint.
#[derive(serde::Deserialize)]
struct Tag {
    name: String,
    /// The tagged commit (annotated tags are already dereferenced).
    commit: Option<RefResponse>,
}

#[async_trait]
impl RemoteProvider for ReqwestGithubProvider {
    async fn get_commit_sha(
        &self,
        action: &DependencyName,
        tag: &str,
        _key: &str,
    ) -> Result<DependencyRef, PinnerError> {
        let repo = action.repository_path();
        let url = format!("{}/repos/{}/commits/{}", self.base.base_url, repo, tag);
        match self.base.get_json::<RefResponse>(&url, action).await? {
            Some(res) => Ok(DependencyRef::from(res.sha)),
            None => Err(self.base.ref_not_found(action, tag)),
        }
    }

    async fn get_latest_release(
        &self,
        action: &DependencyName,
        key: &str,
    ) -> Result<String, PinnerError> {
        let repo = action.repository_path();
        // `releases/latest` already skips drafts and pre-releases.
        let url = format!("{}/repos/{}/releases/latest", self.base.base_url, repo);
        match self.base.get_json::<ReleaseResponse>(&url, action).await? {
            Some(rel) => Ok(rel.tag_name),
            None => Ok(self.get_default_branch(action, key).await?.0),
        }
    }

    async fn list_tags(
        &self,
        action: &DependencyName,
        _key: &str,
    ) -> Result<Vec<String>, PinnerError> {
        let tags = self.fetch_tags(action).await?;
        Ok(tags.into_iter().map(|t| t.name).collect())
    }

    async fn tags_for_commit(
        &self,
        action: &DependencyName,
        sha: &str,
        _key: &str,
    ) -> Result<Vec<String>, PinnerError> {
        let tags = self.fetch_tags(action).await?;
        Ok(tags
            .into_iter()
            .filter(|t| {
                t.commit
                    .as_ref()
                    .is_some_and(|c| c.sha.eq_ignore_ascii_case(sha))
            })
            .map(|t| t.name)
            .collect())
    }

    async fn get_default_branch(
        &self,
        action: &DependencyName,
        _key: &str,
    ) -> Result<BranchName, PinnerError> {
        let repo = action.repository_path();
        let url = format!("{}/repos/{}", self.base.base_url, repo);
        match self.base.get_json::<RepoResponse>(&url, action).await? {
            Some(repo) => Ok(BranchName(repo.default_branch)),
            // An unknown repository has no default branch; the ref lookup reports it.
            None => Ok(BranchName("main".to_string())),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_github_get_commit_sha() {
        let mut server = mockito::Server::new_async().await;
        let _m = server
            .mock("GET", "/repos/o/r/commits/v1")
            .with_status(200)
            .with_body(r#"{"sha":"githubsha"}"#)
            .create_async()
            .await;

        let provider = ReqwestGithubProvider::new(server.url(), None).unwrap();
        let sha = provider
            .get_commit_sha(&DependencyName::from("o/r"), "v1", "uses")
            .await
            .unwrap();
        assert_eq!(sha.to_string(), "githubsha");
    }

    #[tokio::test]
    async fn test_github_get_commit_sha_with_subdir() {
        let mut server = mockito::Server::new_async().await;
        let _m = server
            .mock("GET", "/repos/snyk/actions/commits/v1")
            .with_status(200)
            .with_body(r#"{"sha":"snyksha"}"#)
            .create_async()
            .await;

        let provider = ReqwestGithubProvider::new(server.url(), None).unwrap();
        let sha = provider
            .get_commit_sha(&DependencyName::from("snyk/actions/setup"), "v1", "uses")
            .await
            .unwrap();
        assert_eq!(sha.to_string(), "snyksha");
    }

    #[tokio::test]
    async fn test_github_get_latest_release() {
        let mut server = mockito::Server::new_async().await;
        let _m = server
            .mock("GET", "/repos/o/r/releases/latest")
            .with_status(200)
            .with_body(r#"{"tag_name":"v1.2.3"}"#)
            .create_async()
            .await;

        let provider = ReqwestGithubProvider::new(server.url(), None).unwrap();
        let tag = provider
            .get_latest_release(&DependencyName::from("o/r"), "uses")
            .await
            .unwrap();
        assert_eq!(tag, "v1.2.3");
    }

    #[tokio::test]
    async fn test_tags_for_commit_reaches_github_through_every_layer() {
        use crate::resolver::provider::{CachedProvider, UnifiedProvider, UnifiedProviderConfig};
        use std::time::Duration;

        let mut server = mockito::Server::new_async().await;
        let _m = server
            .mock("GET", "/repos/o/r/tags?per_page=100")
            .with_status(200)
            .with_body(
                r#"[{"name":"v1","commit":{"sha":"abc"}},
                    {"name":"v0.9.0","commit":{"sha":"def"}},
                    {"name":"v1.2.0","commit":{"sha":"ABC"}}]"#,
            )
            .create_async()
            .await;

        let unified = UnifiedProvider::new(UnifiedProviderConfig {
            github_url: server.url(),
            ..Default::default()
        })
        .unwrap();
        let cached = CachedProvider::new(unified, None, false, Duration::from_secs(60));
        // A subdirectory action and an explicit host both name the repository `o/r`.
        for action in ["o/r/sub", "github.com/o/r"] {
            let tags = cached
                .tags_for_commit(&DependencyName::from(action), "abc", "uses")
                .await
                .unwrap();
            assert_eq!(tags, vec!["v1", "v1.2.0"]);
        }
    }
}
