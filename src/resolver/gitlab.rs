use crate::core::{BranchName, DependencyName, DependencyRef};
use crate::error::PinnerError;
use crate::resolver::provider::{encode_path_segment, BaseHttpClient, RemoteProvider};
use async_trait::async_trait;
use serde::Deserialize;

pub struct ReqwestGitLabProvider {
    pub base: BaseHttpClient,
}

impl ReqwestGitLabProvider {
    pub fn new(base_url: String, token: Option<String>) -> Result<Self, PinnerError> {
        Ok(Self {
            base: BaseHttpClient::new(base_url, token, "Bearer", "GITLAB_TOKEN")?,
        })
    }
}

#[async_trait]
impl RemoteProvider for ReqwestGitLabProvider {
    async fn get_commit_sha(
        &self,
        action: &DependencyName,
        tag: &str,
        _key: &str,
    ) -> Result<DependencyRef, PinnerError> {
        #[derive(Deserialize)]
        struct GitLabCommit {
            id: String,
        }

        let url = format!(
            "{}/api/v4/projects/{}/repository/commits/{}",
            self.base.base_url,
            encode_path_segment(&action.0),
            encode_path_segment(tag)
        );
        match self.base.get_json::<GitLabCommit>(&url, action).await? {
            Some(commit) => Ok(DependencyRef::from(commit.id)),
            None => Err(self.base.ref_not_found(action, tag)),
        }
    }

    async fn get_latest_release(
        &self,
        action: &DependencyName,
        key: &str,
    ) -> Result<String, PinnerError> {
        #[derive(Deserialize)]
        struct GitLabRelease {
            tag_name: String,
            #[serde(default)]
            upcoming_release: bool,
        }

        // Releases are listed newest first; upcoming releases are not published yet.
        let url = format!(
            "{}/api/v4/projects/{}/releases?per_page=20",
            self.base.base_url,
            encode_path_segment(&action.0)
        );
        let releases: Vec<GitLabRelease> =
            self.base.get_json(&url, action).await?.unwrap_or_default();
        match releases.into_iter().find(|r| !r.upcoming_release) {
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
        struct GitLabTag {
            name: String,
        }

        let url = format!(
            "{}/api/v4/projects/{}/repository/tags?per_page=100",
            self.base.base_url,
            encode_path_segment(&action.0)
        );
        let tags: Vec<GitLabTag> = self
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
        struct GitLabProject {
            default_branch: Option<String>,
        }

        let url = format!(
            "{}/api/v4/projects/{}",
            self.base.base_url,
            encode_path_segment(&action.0)
        );
        match self.base.get_json::<GitLabProject>(&url, action).await? {
            // An empty project has no default branch yet.
            Some(project) => Ok(BranchName(
                project.default_branch.unwrap_or_else(|| "main".to_string()),
            )),
            // An unknown repository has no default branch; the ref lookup reports it.
            None => Ok(BranchName("main".to_string())),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_gitlab_get_commit_sha() {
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
    async fn test_gitlab_get_default_branch() {
        let mut server = mockito::Server::new_async().await;
        let _m = server
            .mock("GET", "/api/v4/projects/o%2Fr")
            .with_status(200)
            .with_body(r#"{"default_branch":"develop"}"#)
            .create_async()
            .await;

        let provider = ReqwestGitLabProvider::new(server.url(), None).unwrap();
        let branch = provider
            .get_default_branch(&DependencyName::from("o/r"), "")
            .await
            .unwrap();
        assert_eq!(branch.0, "develop");
    }
}
