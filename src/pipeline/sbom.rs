use crate::error::PinnerError;
use crate::pipeline::purl::package_url;
use crate::pipeline::Pipeline;
use std::path::PathBuf;

#[derive(serde::Serialize)]
struct Sbom {
    #[serde(rename = "bomFormat")]
    bom_format: &'static str,
    #[serde(rename = "specVersion")]
    spec_version: &'static str,
    /// Revision of this document.
    version: u32,
    components: Vec<Component>,
}

#[derive(serde::Serialize, PartialEq, Eq, Hash, Clone)]
struct Component {
    #[serde(rename = "type")]
    component_type: &'static str,
    name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    purl: Option<String>,
}

impl Pipeline {
    /// Exports a CycloneDX SBOM listing every distinct dependency in the provided paths.
    ///
    /// `gitlab_host` is the GitLab instance that `include:` entries refer to.
    pub async fn export_sbom(
        &self,
        paths: &[PathBuf],
        gitlab_host: &str,
    ) -> Result<(), PinnerError> {
        let (tasks, _) = self.scanner.collect_tasks(paths).await?;

        // CycloneDX requires components to be unique.
        let mut seen = std::collections::HashSet::new();
        let components = tasks
            .iter()
            .map(|task| {
                let is_image = task.is_image();
                Component {
                    component_type: if is_image { "container" } else { "library" },
                    name: task.action.to_string(),
                    // Only images have an implied version when none is written.
                    version: task
                        .current_tag
                        .clone()
                        .or_else(|| is_image.then(|| "latest".to_string())),
                    purl: package_url(task, gitlab_host),
                }
            })
            .filter(|c| seen.insert(c.clone()))
            .collect();

        let sbom = Sbom {
            bom_format: "CycloneDX",
            spec_version: "1.5",
            version: 1,
            components,
        };

        println!(
            "{}",
            serde_json::to_string_pretty(&sbom).map_err(|e| PinnerError::Config(e.to_string()))?
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::UpgradeStrategy;
    use crate::resolver::provider::MockRemoteProvider;
    use crate::resolver::registry::MockRegistryProvider;
    use crate::resolver::OsvClient;
    use crate::resolver::Resolver;
    use std::sync::Arc;
    use tempfile::tempdir;

    #[tokio::test]
    async fn test_export_sbom() {
        let dir = tempdir().unwrap();
        let file_path = dir.path().join("action.yml");
        std::fs::write(&file_path, "uses: actions/checkout@v3").unwrap();

        let remote = Arc::new(MockRemoteProvider::new());
        let registry = Arc::new(MockRegistryProvider::new());
        let osv = Arc::new(OsvClient::new(
            None,
            false,
            std::time::Duration::from_secs(0),
        ));
        let resolver = Resolver::new(remote, registry, osv, UpgradeStrategy::Latest, 10);
        let scanner = crate::scanner::Scanner::new(vec![]);
        let patcher = crate::patcher::Patcher::new(
            crate::patcher::Formatter::new(
                crate::cli::OutputFormat::Text,
                false,
                vec![],
                vec![],
                true,
            ),
            Arc::new(crate::patcher::ui::TestUi { response: true }),
            false,
        );
        let pipeline = Pipeline::new(scanner, resolver, patcher);

        let result = pipeline.export_sbom(&[file_path], "gitlab.com").await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn test_export_sbom_container_with_slash() {
        let dir = tempdir().unwrap();
        let file_path = dir.path().join("ci.yml");
        std::fs::write(&file_path, "jobs:\n  test:\n    steps:\n      - uses: docker://cimg/node:18.0\n      - uses: bitbucket/pipe:1.0").unwrap();

        let remote = Arc::new(MockRemoteProvider::new());
        let registry = Arc::new(MockRegistryProvider::new());
        let osv = Arc::new(OsvClient::new(
            None,
            false,
            std::time::Duration::from_secs(0),
        ));
        let resolver = Resolver::new(remote, registry, osv, UpgradeStrategy::Latest, 10);
        let scanner = crate::scanner::Scanner::new(vec![]);
        let patcher = crate::patcher::Patcher::new(
            crate::patcher::Formatter::new(
                crate::cli::OutputFormat::Text,
                false,
                vec![],
                vec![],
                true,
            ),
            Arc::new(crate::patcher::ui::TestUi { response: true }),
            false,
        );
        let pipeline = Pipeline::new(scanner, resolver, patcher);

        let result = pipeline.export_sbom(&[file_path], "gitlab.com").await;
        assert!(result.is_ok());
    }
}
