use crate::core::{BranchName, DependencyName, DependencyRef};
use crate::error::PinnerError;
use crate::resolver::provider::{BaseHttpClient, RemoteProvider};
use async_trait::async_trait;
use serde::Deserialize;

pub struct ReqwestForgejoProvider {
    pub base: BaseHttpClient,
}

impl ReqwestForgejoProvider {
    pub fn new(base_url: String, token: Option<String>) -> Result<Self, PinnerError> {
        Ok(Self {
            base: BaseHttpClient::new(base_url, token, "token", "FORGEJO_TOKEN")?,
        })
    }
}

#[async_trait]
impl RemoteProvider for ReqwestForgejoProvider {
    async fn get_commit_sha(
        &self,
        action: &DependencyName,
        tag: &str,
        _key: &str,
    ) -> Result<DependencyRef, PinnerError> {
        #[derive(Deserialize)]
        struct ForgejoCommit {
            sha: String,
        }

        // `git/commits/{ref}` accepts tags (dereferencing annotated ones) and
        // branches; `/commits/{ref}` only exists for its `/status` sub-routes.
        let repo = action.repository_path();
        let url = format!(
            "{}/api/v1/repos/{}/git/commits/{}?stat=false&verification=false&files=false",
            self.base.base_url, repo, tag
        );
        match self.base.get_json::<ForgejoCommit>(&url, action).await? {
            Some(commit) => Ok(DependencyRef::from(commit.sha)),
            None => Err(self.base.ref_not_found(action, tag)),
        }
    }

    async fn get_latest_release(
        &self,
        action: &DependencyName,
        key: &str,
    ) -> Result<String, PinnerError> {
        #[derive(Deserialize)]
        struct ForgejoRelease {
            tag_name: String,
        }

        // `releases/latest` skips drafts and pre-releases.
        let repo = action.repository_path();
        let url = format!(
            "{}/api/v1/repos/{}/releases/latest",
            self.base.base_url, repo
        );
        match self.base.get_json::<ForgejoRelease>(&url, action).await? {
            Some(rel) => Ok(rel.tag_name),
            None => Ok(self.get_default_branch(action, key).await?.0),
        }
    }

    async fn list_tags(
        &self,
        action: &DependencyName,
        _key: &str,
    ) -> Result<Vec<String>, PinnerError> {
        #[derive(Deserialize)]
        struct ForgejoTag {
            name: String,
        }

        // Forgejo caps `limit` at 50 by default.
        let repo = action.repository_path();
        let url = format!("{}/api/v1/repos/{}/tags?limit=50", self.base.base_url, repo);
        let tags: Vec<ForgejoTag> = self
            .base
            .get_json_pages(&url, action)
            .await?
            .unwrap_or_default();
        Ok(tags.into_iter().map(|t| t.name).collect())
    }

    async fn get_default_branch(
        &self,
        action: &DependencyName,
        _key: &str,
    ) -> Result<BranchName, PinnerError> {
        #[derive(Deserialize)]
        struct ForgejoRepo {
            default_branch: String,
        }

        let repo = action.repository_path();
        let url = format!("{}/api/v1/repos/{}", self.base.base_url, repo);
        match self.base.get_json::<ForgejoRepo>(&url, action).await? {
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
    async fn test_forgejo_get_commit_sha() {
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
    async fn test_forgejo_get_latest_release() {
        let mut server = mockito::Server::new_async().await;
        let _m = server
            .mock("GET", "/api/v1/repos/o/r/releases/latest")
            .with_status(200)
            .with_body(r#"{"tag_name":"v2.0.0"}"#)
            .create_async()
            .await;

        let provider = ReqwestForgejoProvider::new(server.url(), None).unwrap();
        let tag = provider
            .get_latest_release(&DependencyName::from("o/r"), "uses")
            .await
            .unwrap();
        assert_eq!(tag, "v2.0.0");
    }

    #[tokio::test]
    async fn test_forgejo_list_tags() {
        let mut server = mockito::Server::new_async().await;
        let _m = server
            .mock("GET", "/api/v1/repos/o/r/tags")
            .match_query(mockito::Matcher::Any)
            .with_status(200)
            .with_body(r#"[{"name":"v1"},{"name":"v2"}]"#)
            .create_async()
            .await;

        let provider = ReqwestForgejoProvider::new(server.url(), None).unwrap();
        let tags = provider
            .list_tags(&DependencyName::from("o/r"), "uses")
            .await
            .unwrap();
        assert_eq!(tags, vec!["v1", "v2"]);
    }

    #[tokio::test]
    async fn test_forgejo_get_default_branch() {
        let mut server = mockito::Server::new_async().await;
        let _m = server
            .mock("GET", "/api/v1/repos/o/r")
            .with_status(200)
            .with_body(r#"{"default_branch":"develop"}"#)
            .create_async()
            .await;

        let provider = ReqwestForgejoProvider::new(server.url(), None).unwrap();
        let branch = provider
            .get_default_branch(&DependencyName::from("o/r"), "uses")
            .await
            .unwrap();
        assert_eq!(branch.0, "develop");
    }
}
