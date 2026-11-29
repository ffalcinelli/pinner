use crate::core::{BranchName, DependencyName, DependencyRef};
use crate::error::PinnerError;
use crate::resolver::provider::{BaseHttpClient, RemoteProvider, MAX_PAGES};
use async_trait::async_trait;
use serde::Deserialize;

pub struct ReqwestBitbucketProvider {
    pub base: BaseHttpClient,
    pub is_cloud: bool,
}

impl ReqwestBitbucketProvider {
    pub fn new(base_url: String, token: Option<String>) -> Result<Self, PinnerError> {
        let is_cloud = base_url.contains("bitbucket.org");
        Self::with_type(base_url, token, is_cloud)
    }

    pub fn with_type(
        base_url: String,
        token: Option<String>,
        is_cloud: bool,
    ) -> Result<Self, PinnerError> {
        Ok(Self {
            base: BaseHttpClient::new(base_url, token, "Bearer", "BITBUCKET_TOKEN")?,
            is_cloud,
        })
    }
}

#[derive(Deserialize)]
struct BitbucketCloudRefResponse {
    target: BitbucketCloudTarget,
}

#[derive(Deserialize)]
struct BitbucketCloudTarget {
    hash: String,
    target: Option<BitbucketCloudInnerTarget>,
}

#[derive(Deserialize)]
struct BitbucketCloudInnerTarget {
    hash: String,
}

#[derive(Deserialize)]
struct BitbucketDCRefResponse {
    #[serde(rename = "displayId", default)]
    display_id: String,
    #[serde(rename = "latestCommit")]
    latest_commit: String,
}

#[derive(Deserialize)]
struct BitbucketDCRepoResponse {
    #[serde(rename = "defaultBranch")]
    default_branch: String,
}

impl ReqwestBitbucketProvider {
    /// Splits a Data Center `PROJECT/repo` name.
    fn dc_project_repo<'a>(
        &self,
        action: &'a DependencyName,
    ) -> Result<(&'a str, &'a str), PinnerError> {
        action.0.split_once('/').ok_or_else(|| {
            PinnerError::Api(format!(
                "Invalid Bitbucket action format: {}. Expected 'project/repo'",
                action
            ))
        })
    }

    /// Base URL of a repository's REST resources.
    fn repo_url(&self, action: &DependencyName) -> Result<String, PinnerError> {
        if self.is_cloud {
            Ok(format!("{}/repositories/{}", self.base.base_url, action))
        } else {
            let (project, repo) = self.dc_project_repo(action)?;
            Ok(format!(
                "{}/rest/api/1.0/projects/{}/repos/{}",
                self.base.base_url, project, repo
            ))
        }
    }

    /// Resolves a branch name to its head commit (the fallback when no tag matches).
    async fn branch_sha(
        &self,
        action: &DependencyName,
        branch: &str,
    ) -> Result<Option<String>, PinnerError> {
        if self.is_cloud {
            let url = format!("{}/refs/branches/{}", self.repo_url(action)?, branch);
            let res: Option<BitbucketCloudRefResponse> = self.base.get_json(&url, action).await?;
            return Ok(res.map(|r| r.target.hash));
        }

        #[derive(Deserialize)]
        struct DCBranchResponse {
            values: Vec<BitbucketDCRefResponse>,
        }
        let url = reqwest::Url::parse_with_params(
            &format!("{}/branches", self.repo_url(action)?),
            &[("filterText", branch)],
        )
        .map_err(|e| PinnerError::Api(format!("Invalid Bitbucket URL: {}", e)))?;
        let res: Option<DCBranchResponse> = self.base.get_json(url.as_str(), action).await?;
        // `filterText` is a substring match (`main` also matches `maintenance`), so
        // only an exact name counts.
        Ok(res.and_then(|r| {
            r.values
                .into_iter()
                .find(|v| v.display_id == branch)
                .map(|v| v.latest_commit)
        }))
    }
}

#[async_trait]
impl RemoteProvider for ReqwestBitbucketProvider {
    async fn get_commit_sha(
        &self,
        action: &DependencyName,
        tag: &str,
        _key: &str,
    ) -> Result<DependencyRef, PinnerError> {
        let tags_path = if self.is_cloud { "refs/tags" } else { "tags" };
        let url = format!("{}/{}/{}", self.repo_url(action)?, tags_path, tag);

        let sha = if self.is_cloud {
            let res: Option<BitbucketCloudRefResponse> = self.base.get_json(&url, action).await?;
            res.map(|r| r.target.target.map(|t| t.hash).unwrap_or(r.target.hash))
        } else {
            let res: Option<BitbucketDCRefResponse> = self.base.get_json(&url, action).await?;
            res.map(|r| r.latest_commit)
        };

        // Only a missing tag falls back to a branch of the same name; rate limits
        // and authentication failures are reported as they are.
        let sha = match sha {
            Some(sha) => Some(sha),
            None => self.branch_sha(action, tag).await?,
        };
        sha.map(DependencyRef::from)
            .ok_or_else(|| self.base.ref_not_found(action, tag))
    }

    async fn get_latest_release(
        &self,
        action: &DependencyName,
        key: &str,
    ) -> Result<String, PinnerError> {
        let branch = self.get_default_branch(action, key).await?;
        Ok(branch.0)
    }

    async fn list_tags(
        &self,
        action: &DependencyName,
        _key: &str,
    ) -> Result<Vec<String>, PinnerError> {
        #[derive(Deserialize)]
        struct CloudTagsPage {
            values: Vec<CloudTag>,
            next: Option<String>,
        }
        #[derive(Deserialize)]
        struct CloudTag {
            name: String,
        }
        #[derive(Deserialize)]
        struct DCTagsPage {
            values: Vec<DCTag>,
            #[serde(rename = "isLastPage", default = "default_true")]
            is_last_page: bool,
            #[serde(rename = "nextPageStart")]
            next_page_start: Option<u64>,
        }
        #[derive(Deserialize)]
        struct DCTag {
            #[serde(rename = "displayId")]
            display_id: String,
        }
        fn default_true() -> bool {
            true
        }

        let mut tags = Vec::new();
        if self.is_cloud {
            let mut next = Some(format!("{}/refs/tags?pagelen=100", self.repo_url(action)?));
            for _ in 0..MAX_PAGES {
                let Some(url) = next.take() else { break };
                let Some(page) = self.base.get_json::<CloudTagsPage>(&url, action).await? else {
                    break;
                };
                tags.extend(page.values.into_iter().map(|t| t.name));
                // Same scheme, host and port only, so the token is never sent elsewhere
                // (a prefix check would accept `https://api.bitbucket.org.evil/`).
                next = page.next.filter(|n| self.base.is_same_origin(n));
            }
        } else {
            let base = format!("{}/tags?limit=100", self.repo_url(action)?);
            let mut start = Some(0);
            for _ in 0..MAX_PAGES {
                let Some(offset) = start.take() else { break };
                let url = format!("{}&start={}", base, offset);
                let Some(page) = self.base.get_json::<DCTagsPage>(&url, action).await? else {
                    break;
                };
                tags.extend(page.values.into_iter().map(|t| t.display_id));
                if !page.is_last_page {
                    start = page.next_page_start;
                }
            }
        }
        Ok(tags)
    }

    async fn get_default_branch(
        &self,
        action: &DependencyName,
        _key: &str,
    ) -> Result<BranchName, PinnerError> {
        let url = self.repo_url(action)?;
        let branch = if self.is_cloud {
            #[derive(Deserialize)]
            struct CloudRepo {
                mainbranch: Option<CloudMainBranch>,
            }
            #[derive(Deserialize)]
            struct CloudMainBranch {
                name: String,
            }
            let repo: Option<CloudRepo> = self.base.get_json(&url, action).await?;
            repo.and_then(|r| r.mainbranch).map(|b| b.name)
        } else {
            let repo: Option<BitbucketDCRepoResponse> = self.base.get_json(&url, action).await?;
            repo.map(|r| r.default_branch)
        };
        Ok(BranchName(branch.unwrap_or_else(|| "main".to_string())))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_bitbucket_cloud_get_commit_sha_tag() {
        let mut server = mockito::Server::new_async().await;
        let _m = server
            .mock("GET", "/repositories/o/r/refs/tags/v1")
            .with_status(200)
            .with_body(r#"{"target":{"hash":"cloudsha"}}"#)
            .create_async()
            .await;

        let provider = ReqwestBitbucketProvider::with_type(server.url(), None, true).unwrap();
        let sha = provider
            .get_commit_sha(&DependencyName::from("o/r"), "v1", "uses")
            .await
            .unwrap();
        assert_eq!(sha.to_string(), "cloudsha");
    }

    #[tokio::test]
    async fn test_bitbucket_cloud_get_commit_sha_branch_fallback() {
        let mut server = mockito::Server::new_async().await;
        let _m1 = server
            .mock("GET", "/repositories/o/r/refs/tags/main")
            .with_status(404)
            .create_async()
            .await;
        let _m2 = server
            .mock("GET", "/repositories/o/r/refs/branches/main")
            .with_status(200)
            .with_body(r#"{"target":{"hash":"branchsha"}}"#)
            .create_async()
            .await;

        let provider = ReqwestBitbucketProvider::with_type(server.url(), None, true).unwrap();
        let sha = provider
            .get_commit_sha(&DependencyName::from("o/r"), "main", "uses")
            .await
            .unwrap();
        assert_eq!(sha.to_string(), "branchsha");
    }

    #[tokio::test]
    async fn test_bitbucket_dc_get_commit_sha() {
        let mut server = mockito::Server::new_async().await;
        let _m = server
            .mock("GET", "/rest/api/1.0/projects/PROJ/repos/repo/tags/v1")
            .with_status(200)
            .with_body(r#"{"latestCommit":"dcsha"}"#)
            .create_async()
            .await;

        // Force is_cloud to false by using a non-bitbucket.org URL
        let provider = ReqwestBitbucketProvider::with_type(server.url(), None, false).unwrap();
        let sha = provider
            .get_commit_sha(&DependencyName::from("PROJ/repo"), "v1", "uses")
            .await
            .unwrap();
        assert_eq!(sha.to_string(), "dcsha");
    }

    #[tokio::test]
    async fn test_bitbucket_cloud_get_default_branch() {
        let mut server = mockito::Server::new_async().await;
        let _m = server
            .mock("GET", "/repositories/o/r")
            .with_status(200)
            .with_body(r#"{"mainbranch":{"name":"develop"}}"#)
            .create_async()
            .await;

        let provider = ReqwestBitbucketProvider::with_type(server.url(), None, true).unwrap();
        let branch = provider
            .get_default_branch(&DependencyName::from("o/r"), "uses")
            .await
            .unwrap();
        assert_eq!(branch.0, "develop");
    }

    #[tokio::test]
    async fn test_bitbucket_dc_get_default_branch() {
        let mut server = mockito::Server::new_async().await;
        let _m = server
            .mock("GET", "/rest/api/1.0/projects/P/repos/R")
            .with_status(200)
            .with_body(r#"{"defaultBranch":"master"}"#)
            .create_async()
            .await;

        let provider = ReqwestBitbucketProvider::with_type(server.url(), None, false).unwrap();
        let branch = provider
            .get_default_branch(&DependencyName::from("P/R"), "uses")
            .await
            .unwrap();
        assert_eq!(branch.0, "master");
    }

    #[tokio::test]
    async fn test_bitbucket_dc_get_commit_sha_branch_fallback() {
        let mut server = mockito::Server::new_async().await;
        // Mock tag lookup failure
        let _m1 = server
            .mock("GET", "/rest/api/1.0/projects/P/repos/R/tags/v1")
            .with_status(404)
            .create_async()
            .await;
        // Mock branch lookup success
        let _m2 = server
            .mock(
                "GET",
                "/rest/api/1.0/projects/P/repos/R/branches?filterText=v1",
            )
            .with_status(200)
            .with_body(
                r#"{"values":[{"displayId":"v1-rc","latestCommit":"wrong"},{"displayId":"v1","latestCommit":"dcbranchsha"}]}"#,
            )
            .create_async()
            .await;

        let provider = ReqwestBitbucketProvider::with_type(server.url(), None, false).unwrap();
        let sha = provider
            .get_commit_sha(&DependencyName::from("P/R"), "v1", "uses")
            .await
            .unwrap();
        assert_eq!(sha.to_string(), "dcbranchsha");
    }

    #[tokio::test]
    async fn test_bitbucket_invalid_action_format() {
        let provider =
            ReqwestBitbucketProvider::with_type("http://localhost".to_string(), None, false)
                .unwrap();
        let res = provider
            .get_commit_sha(&DependencyName::from("invalid"), "v1", "uses")
            .await;
        assert!(res.is_err());
    }

    #[tokio::test]
    async fn test_bitbucket_cloud_list_tags() {
        let mut server = mockito::Server::new_async().await;
        let _m = server
            .mock("GET", "/repositories/o/r/refs/tags?pagelen=100")
            .with_status(200)
            .with_body(format!(
                r#"{{"values":[{{"name":"v1"}}],"next":"{}/repositories/o/r/refs/tags?pagelen=100&page=2"}}"#,
                server.url()
            ))
            .create_async()
            .await;
        let _m2 = server
            .mock("GET", "/repositories/o/r/refs/tags?pagelen=100&page=2")
            .with_status(200)
            .with_body(r#"{"values":[{"name":"v2"}]}"#)
            .create_async()
            .await;

        let provider = ReqwestBitbucketProvider::with_type(server.url(), None, true).unwrap();
        let tags = provider
            .list_tags(&DependencyName::from("o/r"), "uses")
            .await
            .unwrap();
        assert_eq!(tags, vec!["v1", "v2"]);
    }

    #[tokio::test]
    async fn test_bitbucket_cloud_list_tags_ignores_foreign_next_links() {
        let mut server = mockito::Server::new_async().await;
        let _m = server
            .mock("GET", "/repositories/o/r/refs/tags?pagelen=100")
            .with_status(200)
            .with_body(format!(
                r#"{{"values":[{{"name":"v1"}}],"next":"{}.evil.example/x"}}"#,
                server.url()
            ))
            .create_async()
            .await;

        let provider = ReqwestBitbucketProvider::with_type(server.url(), None, true).unwrap();
        let tags = provider
            .list_tags(&DependencyName::from("o/r"), "uses")
            .await
            .unwrap();
        assert_eq!(tags, vec!["v1"]);
    }

    #[tokio::test]
    async fn test_bitbucket_dc_list_tags() {
        let mut server = mockito::Server::new_async().await;
        let _m = server
            .mock(
                "GET",
                "/rest/api/1.0/projects/P/repos/R/tags?limit=100&start=0",
            )
            .with_status(200)
            .with_body(r#"{"values":[{"displayId":"v1"}],"isLastPage":false,"nextPageStart":1}"#)
            .create_async()
            .await;
        let _m2 = server
            .mock(
                "GET",
                "/rest/api/1.0/projects/P/repos/R/tags?limit=100&start=1",
            )
            .with_status(200)
            .with_body(r#"{"values":[{"displayId":"v2"}],"isLastPage":true}"#)
            .create_async()
            .await;

        let provider = ReqwestBitbucketProvider::with_type(server.url(), None, false).unwrap();
        let tags = provider
            .list_tags(&DependencyName::from("P/R"), "uses")
            .await
            .unwrap();
        assert_eq!(tags, vec!["v1", "v2"]);
    }
}
