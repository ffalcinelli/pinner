use crate::core::{BranchName, DependencyName, DependencyRef};
use crate::error::PinnerError;
use crate::resolver::provider::RemoteProvider;
use async_trait::async_trait;

/// Provider for Azure Pipelines tasks (`task: NodeTool@0`).
///
/// Azure Pipelines resolves tasks by name and version from the organization's task
/// catalog; a task reference cannot be pinned to a commit SHA, and writing one
/// (`NodeTool@<sha>`) produces a pipeline Azure refuses to run. Every lookup is
/// therefore declined with a non-fatal error, so the task is reported (as unpinned
/// by `verify`) and left unchanged by `pin` and `upgrade`.
#[derive(Default)]
pub struct ReqwestAzureProvider;

impl ReqwestAzureProvider {
    pub fn new() -> Self {
        Self
    }

    fn unsupported(action: &DependencyName) -> PinnerError {
        PinnerError::Api(format!(
            "Azure Pipelines task {} cannot be pinned to a commit SHA; \
             pin the task version in the pipeline instead",
            action
        ))
    }
}

#[async_trait]
impl RemoteProvider for ReqwestAzureProvider {
    async fn get_commit_sha(
        &self,
        action: &DependencyName,
        _tag: &str,
        _key: &str,
    ) -> Result<DependencyRef, PinnerError> {
        Err(Self::unsupported(action))
    }

    async fn get_latest_release(
        &self,
        action: &DependencyName,
        _key: &str,
    ) -> Result<String, PinnerError> {
        Err(Self::unsupported(action))
    }

    async fn list_tags(
        &self,
        action: &DependencyName,
        _key: &str,
    ) -> Result<Vec<String>, PinnerError> {
        Err(Self::unsupported(action))
    }

    async fn get_default_branch(
        &self,
        action: &DependencyName,
        _key: &str,
    ) -> Result<BranchName, PinnerError> {
        Err(Self::unsupported(action))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_azure_tasks_are_never_pinned_to_a_sha() {
        let azure = ReqwestAzureProvider::new();
        let name = DependencyName::from("NodeTool");

        let err = azure.get_commit_sha(&name, "0", "task").await.unwrap_err();
        assert!(!err.is_fatal(), "a single task must not abort the run");
        assert!(err.to_string().contains("NodeTool"), "{err}");
        assert!(azure.get_latest_release(&name, "task").await.is_err());
        assert!(azure.list_tags(&name, "task").await.is_err());
        assert!(azure.get_default_branch(&name, "task").await.is_err());
    }
}
