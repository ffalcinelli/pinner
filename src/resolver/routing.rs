//! Provider routing: the [`ProviderRegistry`] of forge clients and the
//! [`UnifiedProvider`] facade that dispatches each lookup to one of them.

use crate::core::{BranchName, DependencyName, DependencyRef, GITLAB_INSTANCE_VARIABLES};
use crate::error::PinnerError;
use crate::resolver::azure::ReqwestAzureProvider;
use crate::resolver::bitbucket::ReqwestBitbucketProvider;
use crate::resolver::circleci::ReqwestCircleCiProvider;
use crate::resolver::forgejo::ReqwestForgejoProvider;
use crate::resolver::github::ReqwestGithubProvider;
use crate::resolver::gitlab::ReqwestGitLabProvider;
use crate::resolver::http::validate_url_component;
use crate::resolver::provider::RemoteProvider;
use async_trait::async_trait;
use std::sync::Arc;

/// Returns the host of `url`, with the port unless it is the default one.
pub(crate) fn url_host(url: &str) -> Option<String> {
    let url = reqwest::Url::parse(url).ok()?;
    let host = url.host_str()?;
    Some(match url.port() {
        Some(port) => format!("{}:{}", host, port),
        None => host.to_string(),
    })
}

/// Returns `defaults` plus the host (and non-default port) of `api_url`, so a
/// reference naming a self-hosted instance (`https://git.example.com/org/repo@v1`)
/// is routed to the provider configured for it.
fn with_configured_host(defaults: &[&str], api_url: &str) -> Vec<String> {
    let mut domains: Vec<String> = defaults.iter().map(|d| d.to_string()).collect();
    if let Some(host) = url_host(api_url).filter(|h| !domains.contains(h)) {
        domains.push(host);
    }
    domains
}

/// A registry for different remote providers.
///
/// It holds a collection of providers and their associated routing metadata
/// (domains and YAML keys they support).
#[derive(Clone)]
pub struct ProviderRegistry {
    pub providers: Vec<(Arc<dyn RemoteProvider>, ProviderTypeInfo)>,
    /// Host of the configured GitLab instance, where CI/CD components are looked up.
    pub component_host: Option<String>,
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
            component_host: None,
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
                domains: with_configured_host(&["bitbucket.org"], &config.bitbucket_url),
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
                domains: with_configured_host(&["gitlab.com"], &config.gitlab_url),
                keys: vec![
                    "include".to_string(),
                    "image".to_string(),
                    "ref".to_string(),
                    "component".to_string(),
                ],
                variant: "GitLab".to_string(),
            },
        );
        self.component_host = url_host(&config.gitlab_url);
        Ok(())
    }

    fn register_forgejo(&mut self, config: &UnifiedProviderConfig) -> Result<(), PinnerError> {
        self.register(
            Arc::new(ReqwestForgejoProvider::new(
                config.forgejo_url.clone(),
                config.forgejo_token.clone(),
            )?) as Arc<dyn RemoteProvider>,
            ProviderTypeInfo {
                domains: with_configured_host(&["codeberg.org"], &config.forgejo_url),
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
    /// GitLab components (`host/group/project/name`) are handled first: they live on
    /// the instance running the pipeline, so any host other than the configured one is
    /// an error, never a lookup of the same path on the configured instance.
    ///
    /// Otherwise returns an error only if no provider is registered.
    pub fn route(
        &self,
        key: &str,
        action: &DependencyName,
    ) -> Result<(Arc<dyn RemoteProvider>, &ProviderTypeInfo, DependencyName), PinnerError> {
        if key == "component" {
            let project = self.component_project(action)?;
            let (provider, info) = self.provider_for_key(key)?;
            return Ok((provider.clone(), info, project));
        }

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

        let (provider, info) = self.provider_for_key(key)?;
        Ok((provider.clone(), info, action.clone()))
    }

    /// Returns the provider handling `key`, or the first one registered.
    fn provider_for_key(
        &self,
        key: &str,
    ) -> Result<&(Arc<dyn RemoteProvider>, ProviderTypeInfo), PinnerError> {
        self.providers
            .iter()
            .find(|(_, info)| info.keys.iter().any(|k| k == key))
            .or_else(|| self.providers.first())
            .ok_or_else(|| PinnerError::Config("No remote providers are registered".into()))
    }

    /// Returns the project of a component reference, `group/project` for
    /// `$CI_SERVER_FQDN/group/project/name`.
    fn component_project(&self, action: &DependencyName) -> Result<DependencyName, PinnerError> {
        let invalid = || {
            PinnerError::Api(format!(
                "Invalid component {}: expected <host>/<project path>/<component name>",
                action
            ))
        };
        let (host, path) = action.0.split_once('/').ok_or_else(invalid)?;
        let is_configured_host = GITLAB_INSTANCE_VARIABLES.contains(&host)
            || self
                .component_host
                .as_deref()
                .is_some_and(|h| h.eq_ignore_ascii_case(host));
        if !is_configured_host {
            return Err(PinnerError::Api(format!(
                "Component {} is on {}, which is not the configured GitLab instance; \
                 set --gitlab-url to that instance",
                action, host
            )));
        }
        let (project, _name) = path.rsplit_once('/').ok_or_else(invalid)?;
        if !project.contains('/') {
            return Err(invalid());
        }
        Ok(DependencyName::from(project))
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

    async fn tags_for_commit(
        &self,
        action: &DependencyName,
        sha: &str,
        key: &str,
    ) -> Result<Vec<String>, PinnerError> {
        validate_url_component("dependency", &action.0)?;
        let (provider, _, action) = self.registry.route(key, action)?;
        provider.tags_for_commit(&action, sha, key).await
    }
}
