use colored::Colorize;

use crate::cli::UpgradeStrategy;
use crate::core::version::{is_exact_version, parse_relaxed_semver, Applicability};
use crate::core::{
    is_full_version, is_git_sha, is_hash_ref, is_immutable_ref, orb_version_matches,
    DependencyName, DependencyRef, UpdateResult, UpdateTask,
};
use crate::error::PinnerError;
use crate::resolver::osv::{OsvAssessment, OsvClient};
use crate::resolver::provider::RemoteProvider;
use crate::resolver::registry::RegistryProvider;
use futures::stream::{self, StreamExt};
use std::sync::Arc;

/// The `Resolver` is the high-level engine that maps `UpdateTask`s to `UpdateResult`s.
///
/// It orchestrates the network-intensive process of resolving symbolic tags to hashes,
/// using a `RemoteProvider` for repository-based actions and a `RegistryProvider`
/// for container images. It handles task grouping to minimize redundant requests
/// and manages concurrency.
pub struct Resolver {
    /// The provider used to fetch data from remote CI platforms.
    pub remote: Arc<dyn RemoteProvider>,
    /// The provider used to fetch digests from OCI registries.
    pub registry: Arc<dyn RegistryProvider>,
    /// Client to query the OSV vulnerability database.
    pub osv: Arc<OsvClient>,
    /// The strategy to use when upgrading (e.g., Latest, Major, Minor).
    pub upgrade_strategy: UpgradeStrategy,
    /// Maximum number of concurrent network requests.
    pub concurrency: usize,
}

impl Resolver {
    /// Creates a new `Resolver`.
    pub fn new(
        remote: Arc<dyn RemoteProvider>,
        registry: Arc<dyn RegistryProvider>,
        osv: Arc<OsvClient>,
        upgrade_strategy: UpgradeStrategy,
        concurrency: usize,
    ) -> Self {
        Self {
            remote,
            registry,
            osv,
            upgrade_strategy,
            // `buffer_unordered(0)` never polls its stream and would hang forever.
            concurrency: concurrency.max(1),
        }
    }

    /// Queries the OSV database for vulnerabilities related to a commit SHA.
    pub async fn check_vulnerabilities(&self, commit: &str) -> Result<Option<String>, PinnerError> {
        self.osv.query_commit(commit).await
    }

    /// Queries OSV for a commit and classifies its advisories.
    ///
    /// OSV indexes GitHub Actions advisories by package, not by commit: use
    /// [`Self::assess_dependency`] for `uses:` references.
    pub async fn assess_commit(&self, commit: &str) -> Result<OsvAssessment, PinnerError> {
        self.osv.assess_commit(commit).await
    }

    /// Assesses a dependency pinned to the commit `sha`.
    ///
    /// The commit itself is looked up, and for a GitHub action (`key` is `uses`) so
    /// are the advisories of its repository, which list affected *versions*. The
    /// version is the exact release tag on `sha`, or else the version comment
    /// (`version`). Returns an error if an advisory may apply but the version is not
    /// known precisely enough to tell: that must not look like a clean result.
    pub async fn assess_dependency(
        &self,
        action: &DependencyName,
        sha: &str,
        key: &str,
        version: Option<&str>,
    ) -> Result<OsvAssessment, PinnerError> {
        let mut assessment = self.osv.assess_commit(sha).await?;

        let repository = (key == "uses")
            .then(|| action.github_repository())
            .flatten();
        let Some(repository) = repository else {
            return Ok(assessment);
        };
        let advisories = self.osv.query_package(repository).await?;
        if advisories.is_empty() {
            return Ok(assessment);
        }

        let (tags, tags_error) = match self.remote.tags_for_commit(action, sha, key).await {
            Ok(tags) => (tags, None),
            Err(e) => (Vec::new(), Some(e)),
        };
        let versions = known_versions(&tags, version);

        let mut undecided = Vec::new();
        for package_advisory in advisories {
            match package_advisory.applies_to(&versions) {
                Applicability::Affected => assessment.add(package_advisory.advisory),
                Applicability::Unknown => undecided.push(package_advisory.advisory.id),
                Applicability::NotAffected => {}
            }
        }
        if !assessment.advisories.is_empty() {
            return Ok(assessment);
        }
        if let Some(e) = tags_error {
            return Err(e);
        }
        if !undecided.is_empty() {
            return Err(PinnerError::Api(format!(
                "cannot tell whether {} applies, because no release tag or exact version \
                 comment identifies the version of this commit. Add a comment such as \
                 `# v1.2.3`, or add the reference to `vetted` after reviewing it",
                undecided.join(", ")
            )));
        }
        Ok(assessment)
    }

    /// Resolves a batch of tasks into results.
    ///
    /// This method:
    /// 1. Groups tasks by action and tag to avoid fetching the same hash multiple times.
    /// 2. Dispatches resolution tasks to an asynchronous stream.
    /// 3. Processes tasks concurrently up to the `concurrency` limit.
    /// 4. Filters out non-fatal errors (e.g., a single action failing to resolve)
    ///    while propagating fatal errors (e.g., rate limits).
    pub async fn resolve_tasks(
        &self,
        tasks: Vec<UpdateTask>,
        is_pin: bool,
    ) -> Result<Vec<UpdateResult>, PinnerError> {
        // Group tasks by (action, current_tag, key) to avoid redundant network requests.
        // For example, if 'actions/checkout@v3' is used in 10 files, we only fetch its hash once.
        let mut groups: std::collections::HashMap<
            (String, Option<String>, String),
            Vec<UpdateTask>,
        > = std::collections::HashMap::new();

        for task in tasks {
            let key = (
                task.action.0.clone(),
                task.current_tag.clone(),
                task.key.clone(),
            );
            groups.entry(key).or_default().push(task);
        }

        let futs = groups.into_values().map(|tasks| {
            let remote = self.remote.clone();
            let registry = self.registry.clone();
            let strategy = self.upgrade_strategy.clone();
            // We only need to resolve the first task in the group to get the new hash/tag.
            let sample_task = tasks[0].clone();
            async move {
                let res = if is_pin {
                    Self::resolve_pin(&sample_task, remote, registry).await
                } else {
                    Self::resolve_upgrade(&sample_task, remote, registry, strategy).await
                };

                match res {
                    Ok(Some((sha, tag))) => {
                        let mut results = Vec::new();
                        for task in tasks {
                            results.push(UpdateResult {
                                action: task.action.clone(),
                                path: task.path.clone(),
                                old_tag: task.current_tag.clone(),
                                task,
                                new_sha: sha.clone(),
                                new_tag: tag.clone(),
                            });
                        }
                        Ok(Some(results))
                    }
                    Ok(None) => Ok(None),
                    Err(e) => Err(e),
                }
            }
        });

        // Use a futures stream to handle concurrency. `buffer_unordered` allows up to `self.concurrency`
        // tasks to run in parallel, completing in any order.
        let results: Vec<Result<Vec<UpdateResult>, PinnerError>> = stream::iter(futs)
            .buffer_unordered(self.concurrency)
            .filter_map(|res| async {
                match res {
                    Ok(Some(r)) => Some(Ok(r)),
                    Ok(None) => None,
                    Err(e) if e.is_fatal() => Some(Err(e)),
                    Err(e) => {
                        // Non-fatal errors are reported as warnings and skipped.
                        eprintln!(
                            "{} Skipping action due to error: {}",
                            "warning:".yellow().bold(),
                            e
                        );
                        None
                    }
                }
            })
            .collect()
            .await;

        let mut all_results = Vec::new();
        for res in results {
            all_results.extend(res?);
        }
        Ok(all_results)
    }

    async fn resolve_pin(
        task: &UpdateTask,
        remote: Arc<dyn RemoteProvider>,
        registry: Arc<dyn RegistryProvider>,
    ) -> Result<Option<(DependencyRef, Option<String>)>, PinnerError> {
        if task.key == "orbs" {
            return resolve_orb_pin(task, remote.as_ref()).await;
        }

        if !task.is_rewritable() {
            if task
                .current_tag
                .as_deref()
                .is_some_and(|t| is_immutable_ref(t, &task.key))
            {
                return Ok(None);
            }
            let missing = if task.key == "project" {
                "a `ref:` with a commit SHA"
            } else {
                "an `integrity:` hash"
            };
            return Err(PinnerError::Api(format!(
                "GitLab include {} at {}:{} cannot be pinned automatically; add {} next to it",
                task.action,
                task.path.display(),
                task.line,
                missing
            )));
        }

        if task.is_image() {
            // An image without a tag is pulled as `latest`, so pin exactly that.
            let tag = task.current_tag.as_deref().unwrap_or("latest");
            if is_hash_ref(tag) {
                return Ok(None);
            }
            let digest = registry
                .resolve_digest(task.action.trim_docker_prefix(), tag)
                .await?;
            return Ok(Some((DependencyRef::from(digest), Some(tag.to_string()))));
        }

        match &task.current_tag {
            Some(ver) if task.key == "component" && !is_git_sha(ver) => {
                let version = resolve_component_version(task, ver, remote.as_ref()).await?;
                let sha = remote
                    .get_commit_sha(&task.action, &version, &task.key)
                    .await?;
                Ok(Some((sha, Some(version))))
            }
            Some(ver) if !is_git_sha(ver) => {
                let sha = remote.get_commit_sha(&task.action, ver, &task.key).await?;
                Ok(Some((sha, Some(ver.clone()))))
            }
            _ => Ok(None),
        }
    }

    async fn resolve_upgrade(
        task: &UpdateTask,
        remote: Arc<dyn RemoteProvider>,
        registry: Arc<dyn RegistryProvider>,
        strategy: UpgradeStrategy,
    ) -> Result<Option<(DependencyRef, Option<String>)>, PinnerError> {
        if !task.is_rewritable() {
            return Ok(None);
        }
        let current_tag = task.logical_tag().unwrap_or_default();

        if task.key == "orbs" {
            let tag = remote.get_latest_release(&task.action, &task.key).await?;
            if is_newer(&tag, &current_tag) {
                return Ok(Some((DependencyRef::Version(tag), None)));
            }
            return Ok(None);
        }

        if task.is_image() {
            return resolve_image_tag(task, registry.as_ref()).await;
        }

        if strategy == UpgradeStrategy::Commit {
            return resolve_default_branch(task, remote.as_ref()).await;
        }

        let candidate = select_candidate_tag(task, remote.as_ref(), &strategy)
            .await?
            .filter(|tag| is_newer(tag, &current_tag));

        match candidate {
            Some(tag) if Some(&tag) != task.current_tag.as_ref() => {
                let sha = remote.get_commit_sha(&task.action, &tag, &task.key).await?;
                Ok(Some((sha, Some(tag))))
            }
            _ => Ok(None),
        }
    }

    /// Gets the upgrade candidate version/ref for a task, without applying is_newer checks.
    pub async fn get_upgrade_candidate(
        &self,
        task: &UpdateTask,
    ) -> Result<Option<(DependencyRef, Option<String>)>, PinnerError> {
        let remote = self.remote.as_ref();

        if !task.is_rewritable() {
            return Ok(None);
        }

        if task.key == "orbs" {
            let tag = remote.get_latest_release(&task.action, &task.key).await?;
            return Ok(Some((DependencyRef::Version(tag.clone()), Some(tag))));
        }

        if task.is_image() {
            return resolve_image_tag(task, self.registry.as_ref()).await;
        }

        if self.upgrade_strategy == UpgradeStrategy::Commit {
            return resolve_default_branch(task, remote).await;
        }

        match select_candidate_tag(task, remote, &self.upgrade_strategy).await? {
            Some(tag) => {
                let sha = remote.get_commit_sha(&task.action, &tag, &task.key).await?;
                Ok(Some((sha, Some(tag))))
            }
            None => Ok(None),
        }
    }
}

/// The versions a commit is known by, most reliable source first: exact release tags
/// on the commit, an exact version comment, then partial tags and comments.
///
/// Moving tags are ignored once an exact one is known: a good commit tagged both
/// `v1` and `v1.3.2` must not match an advisory about what `v1` once pointed to.
fn known_versions(tags: &[String], comment: Option<&str>) -> Vec<String> {
    let exact: Vec<String> = tags
        .iter()
        .filter(|t| is_exact_version(t))
        .cloned()
        .collect();
    if !exact.is_empty() {
        return exact;
    }
    match comment {
        Some(c) if is_exact_version(c) => vec![c.to_string()],
        _ if !tags.is_empty() => tags.to_vec(),
        Some(c) => vec![c.to_string()],
        None => Vec::new(),
    }
}

/// Re-resolves the digest for the tag an image tracks.
///
/// The tag comes from the reference itself or, for already pinned images, from the
/// version comment or inline tag (`alpine:3.20@sha256:…`). A digest-pinned image with
/// no recoverable tag is left alone rather than guessed to be `latest`.
async fn resolve_image_tag(
    task: &UpdateTask,
    registry: &dyn RegistryProvider,
) -> Result<Option<(DependencyRef, Option<String>)>, PinnerError> {
    let tag = match task.logical_tag() {
        Some(tag) if is_hash_ref(&tag) => return Ok(None),
        Some(tag) => tag,
        None => "latest".to_string(),
    };
    let digest = registry
        .resolve_digest(task.action.trim_docker_prefix(), &tag)
        .await?;
    Ok(Some((DependencyRef::from(digest), Some(tag))))
}

/// Resolves the head commit of the repository's default branch.
async fn resolve_default_branch(
    task: &UpdateTask,
    remote: &dyn RemoteProvider,
) -> Result<Option<(DependencyRef, Option<String>)>, PinnerError> {
    let branch = remote.get_default_branch(&task.action, &task.key).await?;
    let sha = remote
        .get_commit_sha(&task.action, &branch.0, &task.key)
        .await?;
    Ok(Some((sha, Some(branch.0))))
}

/// Picks the tag an upgrade would move to under `strategy`, without checking that it
/// is newer than the current one.
///
/// - `Latest`: the latest release.
/// - `Major`: the highest tag sharing the current major version.
/// - `Minor`: the highest tag sharing the current major and minor versions.
async fn select_candidate_tag(
    task: &UpdateTask,
    remote: &dyn RemoteProvider,
    strategy: &UpgradeStrategy,
) -> Result<Option<String>, PinnerError> {
    if *strategy == UpgradeStrategy::Latest {
        return Ok(Some(
            remote.get_latest_release(&task.action, &task.key).await?,
        ));
    }

    let current_tag = task.logical_tag().unwrap_or_default();
    let Some(cv) = parse_relaxed_semver(&current_tag) else {
        return Ok(None);
    };

    let tags = remote.list_tags(&task.action, &task.key).await?;
    Ok(tags
        .into_iter()
        .filter_map(|t| parse_relaxed_semver(&t).map(|v| (t, v)))
        // A stable version is never upgraded to a pre-release (`1.3.0-rc.1`).
        .filter(|(_, v)| v.pre.is_empty() || !cv.pre.is_empty())
        .filter(|(_, v)| match strategy {
            UpgradeStrategy::Major => v.major == cv.major,
            UpgradeStrategy::Minor => v.major == cv.major && v.minor == cv.minor,
            _ => false,
        })
        .max_by(|a, b| a.1.cmp(&b.1))
        .map(|(t, _)| t))
}

/// Resolves the version of a GitLab CI/CD component to a tag.
///
/// GitLab resolves `~latest`, `1` and `1.2` to the highest matching release, never a
/// pre-release. Any other version names a tag or branch and is returned as it is.
async fn resolve_component_version(
    task: &UpdateTask,
    version: &str,
    remote: &dyn RemoteProvider,
) -> Result<String, PinnerError> {
    let is_partial = version.split('.').count() <= 2
        && version
            .split('.')
            .all(|p| !p.is_empty() && p.chars().all(|c| c.is_ascii_digit()));
    if version != "~latest" && !is_partial {
        return Ok(version.to_string());
    }
    let tags = remote.list_tags(&task.action, &task.key).await?;
    if tags.iter().any(|t| t == version) {
        // GitLab prefers a tag with exactly this name over a version range.
        return Ok(version.to_string());
    }
    tags.into_iter()
        .filter(|t| is_exact_version(t))
        .filter(|t| version == "~latest" || t.starts_with(&format!("{}.", version)))
        .filter_map(|t| parse_relaxed_semver(&t).map(|v| (t, v)))
        .filter(|(_, v)| v.pre.is_empty())
        .max_by(|a, b| a.1.cmp(&b.1))
        .map(|(t, _)| t)
        .ok_or_else(|| {
            PinnerError::Api(format!(
                "No release of component {} matches {}",
                task.action, version
            ))
        })
}

/// Pins a floating orb reference to a full published version.
///
/// Published orb versions are immutable, so `circleci/node@5` is pinned to the
/// newest `5.x.y` and `volatile` to the newest release. `dev:*` orbs have no
/// published version to pin to and are left as they are.
async fn resolve_orb_pin(
    task: &UpdateTask,
    remote: &dyn RemoteProvider,
) -> Result<Option<(DependencyRef, Option<String>)>, PinnerError> {
    let tag = task.current_tag.as_deref().unwrap_or("volatile");
    if is_full_version(tag) || tag.starts_with("dev:") {
        return Ok(None);
    }
    // Orb version lists are never cached, so offline they cannot be resolved. That
    // must only skip this orb, not abort the run (`Offline` errors are fatal).
    let not_offline = |e: PinnerError| match e {
        PinnerError::Offline(msg) => PinnerError::Api(format!(
            "Skipping orb {}@{} in offline mode: {}",
            task.action, tag, msg
        )),
        other => other,
    };
    let version = if tag == "volatile" {
        remote
            .get_latest_release(&task.action, &task.key)
            .await
            .map_err(not_offline)?
    } else {
        let tags = remote
            .list_tags(&task.action, &task.key)
            .await
            .map_err(not_offline)?;
        let best = tags
            .into_iter()
            .filter(|v| orb_version_matches(tag, v))
            .filter_map(|v| semver::Version::parse(&v).ok().map(|sv| (v, sv)))
            .max_by(|a, b| a.1.cmp(&b.1));
        match best {
            Some((v, _)) => v,
            None => {
                return Err(PinnerError::Api(format!(
                    "No published version of orb {} matches {}",
                    task.action, tag
                )))
            }
        }
    };
    // Keep the floating constraint (`5`, `volatile`) as the version comment.
    Ok(Some((
        DependencyRef::Version(version),
        Some(tag.to_string()),
    )))
}

fn is_newer(new_tag: &str, current_tag: &str) -> bool {
    match (
        parse_relaxed_semver(new_tag),
        parse_relaxed_semver(current_tag),
    ) {
        (Some(new_ver), Some(curr_ver)) => new_ver > curr_ver,
        (Some(_), None) => true,
        (None, Some(_)) => false,
        _ => new_tag != current_tag,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::BranchName;
    use crate::resolver::provider::MockRemoteProvider;
    use crate::resolver::registry::MockRegistryProvider;
    use mockall::predicate::{always, eq};

    #[test]
    fn test_is_newer() {
        assert!(is_newer("v4", "v3"));
        assert!(is_newer("v6.0.3", "v6.0.2"));
        assert!(!is_newer("v4", "v6.0.2"));
        assert!(!is_newer("v6.0.2", "v6.0.2"));
        assert!(is_newer("v4", "main"));
        assert!(!is_newer("main", "v4"));
        assert!(!is_newer("main", "v1.0.0"));
    }

    #[tokio::test]
    async fn test_resolve_upgrade_pinned_higher_than_remote() {
        let mut remote = MockRemoteProvider::new();
        remote
            .expect_get_latest_release()
            .returning(|_, _| Ok("v4".to_string()));

        let registry = MockRegistryProvider::new();
        let task = UpdateTask {
            path: "f.yml".into(),
            action: "actions/checkout".into(),
            current_tag: Some("de0fac2e4500dabe0009e67214ff5f5447ce83dd".to_string()),
            comment: Some("# v6.0.2".to_string()),
            key: "uses".to_string(),
            provider: crate::core::CiProvider::GitHub,
            ..Default::default()
        };

        let res = Resolver::resolve_upgrade(
            &task,
            Arc::new(remote),
            Arc::new(registry),
            UpgradeStrategy::Latest,
        )
        .await
        .unwrap();

        assert_eq!(res, None);
    }

    #[tokio::test]
    async fn test_resolve_upgrade_pinned_equal_to_remote() {
        let mut remote = MockRemoteProvider::new();
        remote
            .expect_get_latest_release()
            .returning(|_, _| Ok("v6.0.2".to_string()));

        let registry = MockRegistryProvider::new();
        let task = UpdateTask {
            path: "f.yml".into(),
            action: "actions/checkout".into(),
            current_tag: Some("de0fac2e4500dabe0009e67214ff5f5447ce83dd".to_string()),
            comment: Some("# v6.0.2".to_string()),
            key: "uses".to_string(),
            provider: crate::core::CiProvider::GitHub,
            ..Default::default()
        };

        let res = Resolver::resolve_upgrade(
            &task,
            Arc::new(remote),
            Arc::new(registry),
            UpgradeStrategy::Latest,
        )
        .await
        .unwrap();

        assert_eq!(res, None);
    }

    #[tokio::test]
    async fn test_resolve_upgrade_pinned_older_than_remote() {
        let mut remote = MockRemoteProvider::new();
        remote
            .expect_get_latest_release()
            .returning(|_, _| Ok("v6.0.3".to_string()));
        remote
            .expect_get_commit_sha()
            .with(
                eq(DependencyName::from("actions/checkout")),
                eq("v6.0.3"),
                eq("uses"),
            )
            .returning(|_, _, _| Ok(DependencyRef::GitSha("new_sha".to_string())));

        let registry = MockRegistryProvider::new();
        let task = UpdateTask {
            path: "f.yml".into(),
            action: "actions/checkout".into(),
            current_tag: Some("de0fac2e4500dabe0009e67214ff5f5447ce83dd".to_string()),
            comment: Some("# v6.0.2".to_string()),
            key: "uses".to_string(),
            provider: crate::core::CiProvider::GitHub,
            ..Default::default()
        };

        let res = Resolver::resolve_upgrade(
            &task,
            Arc::new(remote),
            Arc::new(registry),
            UpgradeStrategy::Latest,
        )
        .await
        .unwrap();

        assert_eq!(
            res,
            Some((
                DependencyRef::GitSha("new_sha".to_string()),
                Some("v6.0.3".to_string())
            ))
        );
    }

    #[tokio::test]
    async fn test_resolve_pin_action() {
        let mut remote = MockRemoteProvider::new();
        remote
            .expect_get_commit_sha()
            .with(
                eq(DependencyName::from("actions/checkout")),
                eq("v3"),
                eq("uses"),
            )
            .returning(|_, _, _| Ok(DependencyRef::GitSha("hash".to_string())));

        let registry = MockRegistryProvider::new();
        let task = UpdateTask {
            path: "f.yml".into(),
            start: 0,
            end: 0,
            action: "actions/checkout".into(),
            current_tag: Some("v3".to_string()),
            comment: None,
            preceding_comments: None,
            image_tag: None,
            key: "uses".to_string(),
            line: 1,
            column: 1,
            provider: crate::core::CiProvider::GitHub,
        };

        let res = Resolver::resolve_pin(&task, Arc::new(remote), Arc::new(registry))
            .await
            .unwrap();
        assert_eq!(
            res,
            Some((
                DependencyRef::GitSha("hash".to_string()),
                Some("v3".to_string())
            ))
        );
    }

    #[tokio::test]
    async fn test_resolve_upgrade_latest() {
        let mut remote = MockRemoteProvider::new();
        remote
            .expect_get_latest_release()
            .returning(|_, _| Ok("v4".to_string()));
        remote
            .expect_get_commit_sha()
            .returning(|_, tag, _| Ok(DependencyRef::GitSha(format!("{}sha", tag))));

        let registry = MockRegistryProvider::new();
        let task = UpdateTask {
            path: "f.yml".into(),
            start: 0,
            end: 0,
            action: "actions/checkout".into(),
            current_tag: Some("v3".to_string()),
            comment: None,
            preceding_comments: None,
            image_tag: None,
            key: "uses".to_string(),
            line: 1,
            column: 1,
            provider: crate::core::CiProvider::GitHub,
        };

        let res = Resolver::resolve_upgrade(
            &task,
            Arc::new(remote),
            Arc::new(registry),
            UpgradeStrategy::Latest,
        )
        .await
        .unwrap();
        assert_eq!(
            res,
            Some((
                DependencyRef::GitSha("v4sha".to_string()),
                Some("v4".to_string())
            ))
        );
    }

    #[tokio::test]
    async fn test_resolve_upgrade_major() {
        let mut remote = MockRemoteProvider::new();
        remote
            .expect_list_tags()
            .returning(|_, _| Ok(vec!["v1.1.0".to_string(), "v2.0.0".to_string()]));
        remote
            .expect_get_commit_sha()
            .returning(|_, tag, _| Ok(DependencyRef::GitSha(format!("{}sha", tag))));

        let registry = MockRegistryProvider::new();
        let task = UpdateTask {
            path: "f.yml".into(),
            start: 0,
            end: 0,
            line: 1,
            column: 1,
            action: "actions/checkout".into(),
            current_tag: Some("v1.0.0".to_string()),
            comment: None,
            preceding_comments: None,
            image_tag: None,
            key: "uses".to_string(),
            provider: crate::core::CiProvider::GitHub,
        };

        let res = Resolver::resolve_upgrade(
            &task,
            Arc::new(remote),
            Arc::new(registry),
            UpgradeStrategy::Major,
        )
        .await
        .unwrap();
        assert_eq!(
            res,
            Some((
                DependencyRef::GitSha("v1.1.0sha".to_string()),
                Some("v1.1.0".to_string())
            ))
        );
    }

    #[tokio::test]
    async fn test_resolve_upgrade_commit() {
        let mut remote = MockRemoteProvider::new();
        remote
            .expect_get_default_branch()
            .returning(|_, _| Ok(BranchName("main".to_string())));
        remote
            .expect_get_commit_sha()
            .returning(|_, tag, _| Ok(DependencyRef::GitSha(format!("{}sha", tag))));

        let registry = MockRegistryProvider::new();
        let task = UpdateTask {
            path: "f.yml".into(),
            start: 0,
            end: 0,
            action: "actions/checkout".into(),
            current_tag: Some("v3".to_string()),
            comment: None,
            preceding_comments: None,
            image_tag: None,
            key: "uses".to_string(),
            line: 1,
            column: 1,
            provider: crate::core::CiProvider::GitHub,
        };

        let res = Resolver::resolve_upgrade(
            &task,
            Arc::new(remote),
            Arc::new(registry),
            UpgradeStrategy::Commit,
        )
        .await
        .unwrap();
        assert_eq!(
            res,
            Some((
                DependencyRef::GitSha("mainsha".to_string()),
                Some("main".to_string())
            ))
        );
    }

    #[tokio::test]
    async fn test_resolve_circleci_orb() {
        let mut remote = MockRemoteProvider::new();
        remote
            .expect_get_latest_release()
            .returning(|_, _| Ok("5.1.0".to_string()));
        let remote = Arc::new(remote);

        let registry = Arc::new(MockRegistryProvider::new());
        let task = UpdateTask {
            path: ".circleci/config.yml".into(),
            start: 0,
            end: 0,
            line: 1,
            column: 1,
            action: "circleci/node".into(),
            current_tag: Some("5.0.0".to_string()),
            comment: None,
            preceding_comments: None,
            image_tag: None,
            key: "orbs".to_string(),
            provider: crate::core::CiProvider::CircleCI,
        };

        // Test Pin (should skip)
        let pin_res = Resolver::resolve_pin(&task, remote.clone(), registry.clone())
            .await
            .unwrap();
        assert!(pin_res.is_none());

        // Test Upgrade
        let upgrade_res =
            Resolver::resolve_upgrade(&task, remote, registry, UpgradeStrategy::Latest)
                .await
                .unwrap();
        assert_eq!(
            upgrade_res,
            Some((DependencyRef::Version("5.1.0".to_string()), None))
        );
    }

    fn orb_task(tag: &str) -> UpdateTask {
        UpdateTask {
            path: ".circleci/config.yml".into(),
            start: 0,
            end: 0,
            line: 1,
            column: 1,
            action: "circleci/node".into(),
            current_tag: Some(tag.to_string()),
            comment: None,
            preceding_comments: None,
            image_tag: None,
            key: "orbs".to_string(),
            provider: crate::core::CiProvider::CircleCI,
        }
    }

    #[tokio::test]
    async fn test_select_candidate_skips_prereleases_for_stable_versions() {
        let mut remote = MockRemoteProvider::new();
        remote.expect_list_tags().returning(|_, _| {
            Ok(vec![
                "v1.2.0".to_string(),
                "v1.3.0-rc.1".to_string(),
                "v1.2.5".to_string(),
                "v2.0.0".to_string(),
            ])
        });
        let mut task = orb_task("v1.2.0");
        task.key = "uses".to_string();
        task.action = "actions/checkout".into();

        let major = select_candidate_tag(&task, &remote, &UpgradeStrategy::Major)
            .await
            .unwrap();
        assert_eq!(major.as_deref(), Some("v1.2.5"));

        // A pre-release may move to a newer pre-release.
        task.current_tag = Some("v1.3.0-rc.0".to_string());
        let minor = select_candidate_tag(&task, &remote, &UpgradeStrategy::Minor)
            .await
            .unwrap();
        assert_eq!(minor.as_deref(), Some("v1.3.0-rc.1"));
    }

    #[tokio::test]
    async fn test_resolve_pin_partial_orb_version() {
        let mut remote = MockRemoteProvider::new();
        remote.expect_list_tags().returning(|_, _| {
            Ok(vec![
                "6.0.0".to_string(),
                "5.10.1".to_string(),
                "5.2.0".to_string(),
                "52.0.0".to_string(),
                "5.11.0-rc.1".to_string(),
            ])
        });
        let remote: Arc<dyn RemoteProvider> = Arc::new(remote);
        let registry: Arc<dyn RegistryProvider> = Arc::new(MockRegistryProvider::new());

        let res = Resolver::resolve_pin(&orb_task("5"), remote.clone(), registry.clone())
            .await
            .unwrap();
        assert_eq!(
            res,
            Some((DependencyRef::Version("5.10.1".into()), Some("5".into())))
        );

        // dev orbs have no published version and are left alone.
        let res = Resolver::resolve_pin(&orb_task("dev:alpha"), remote.clone(), registry.clone())
            .await
            .unwrap();
        assert_eq!(res, None);

        let err = Resolver::resolve_pin(&orb_task("7"), remote, registry)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("No published version"), "{err}");
    }

    #[tokio::test]
    async fn test_resolve_pin_tekton_bundle_uses_registry() {
        let digest = format!("sha256:{}", "b".repeat(64));
        let expected = digest.clone();
        let mut registry = MockRegistryProvider::new();
        registry
            .expect_resolve_digest()
            .withf(|image, tag| image == "gcr.io/tekton-releases/catalog/git-clone" && tag == "0.9")
            .returning(move |_, _| Ok(expected.clone()));
        let mut task = orb_task("0.9");
        task.key = "bundle".to_string();
        task.action = "gcr.io/tekton-releases/catalog/git-clone".into();

        // The remote mock has no expectations: a bundle is never looked up as a repo.
        let res = Resolver::resolve_pin(
            &task,
            Arc::new(MockRemoteProvider::new()),
            Arc::new(registry),
        )
        .await
        .unwrap();
        assert_eq!(res, Some((DependencyRef::from(digest), Some("0.9".into()))));
    }

    #[tokio::test]
    async fn test_resolve_pin_orb_offline_is_not_fatal() {
        let mut remote = MockRemoteProvider::new();
        remote
            .expect_list_tags()
            .returning(|_, _| Err(PinnerError::Offline("no network".into())));
        let err = Resolver::resolve_pin(
            &orb_task("5"),
            Arc::new(remote),
            Arc::new(MockRegistryProvider::new()),
        )
        .await
        .unwrap_err();
        assert!(!err.is_fatal(), "{err}");
    }

    #[tokio::test]
    async fn test_resolve_pin_volatile_orb() {
        let mut remote = MockRemoteProvider::new();
        remote
            .expect_get_latest_release()
            .returning(|_, _| Ok("6.1.0".to_string()));
        let res = Resolver::resolve_pin(
            &orb_task("volatile"),
            Arc::new(remote),
            Arc::new(MockRegistryProvider::new()),
        )
        .await
        .unwrap();
        assert_eq!(
            res,
            Some((
                DependencyRef::Version("6.1.0".into()),
                Some("volatile".into())
            ))
        );
    }

    #[tokio::test]
    async fn test_resolver_concurrency_and_grouping() {
        let mut remote = MockRemoteProvider::new();
        // We expect only ONE call despite TWO tasks, due to grouping.
        remote
            .expect_get_commit_sha()
            .times(1)
            .returning(|_, _, _| Ok(DependencyRef::GitSha("hash".to_string())));

        let osv = Arc::new(OsvClient::new(
            None,
            false,
            std::time::Duration::from_secs(0),
        ));
        let resolver = Resolver::new(
            Arc::new(remote),
            Arc::new(MockRegistryProvider::new()),
            osv,
            UpgradeStrategy::Latest,
            2,
        );

        let tasks = vec![
            UpdateTask {
                path: "f1.yml".into(),
                action: "a/b".into(),
                current_tag: Some("v1".to_string()),
                key: "uses".to_string(),
                ..Default::default()
            },
            UpdateTask {
                path: "f2.yml".into(),
                action: "a/b".into(),
                current_tag: Some("v1".to_string()),
                key: "uses".to_string(),
                ..Default::default()
            },
        ];

        let results = resolver.resolve_tasks(tasks, true).await.unwrap();
        assert_eq!(results.len(), 2);
        assert_eq!(results[0].new_sha.to_string(), "hash");
        assert_eq!(results[1].new_sha.to_string(), "hash");
    }

    #[tokio::test]
    async fn test_resolver_partial_failure() {
        let mut remote = MockRemoteProvider::new();
        // One success, one non-fatal failure
        remote
            .expect_get_commit_sha()
            .with(eq(DependencyName::from("success")), always(), always())
            .returning(|_, _, _| Ok(DependencyRef::GitSha("ok".to_string())));
        remote
            .expect_get_commit_sha()
            .with(eq(DependencyName::from("fail")), always(), always())
            .returning(|_, _, _| Err(PinnerError::Api("non-fatal".into())));

        let osv = Arc::new(OsvClient::new(
            None,
            false,
            std::time::Duration::from_secs(0),
        ));
        let resolver = Resolver::new(
            Arc::new(remote),
            Arc::new(MockRegistryProvider::new()),
            osv,
            UpgradeStrategy::Latest,
            2,
        );

        let tasks = vec![
            UpdateTask {
                action: "success".into(),
                current_tag: Some("v1".to_string()),
                key: "uses".to_string(),
                ..Default::default()
            },
            UpdateTask {
                action: "fail".into(),
                current_tag: Some("v1".to_string()),
                key: "uses".to_string(),
                ..Default::default()
            },
        ];

        let results = resolver.resolve_tasks(tasks, true).await.unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].action.0, "success");
    }

    #[tokio::test]
    async fn test_resolve_pin_docker() {
        let remote = MockRemoteProvider::new();
        let mut registry = MockRegistryProvider::new();
        registry
            .expect_resolve_digest()
            .with(eq("alpine"), eq("latest"))
            .returning(|_, _| Ok("sha256:digest".to_string()));

        let task = UpdateTask {
            path: "f.yml".into(),
            action: "docker://alpine".into(),
            current_tag: Some("latest".to_string()),
            key: "image".to_string(),
            ..Default::default()
        };

        let res = Resolver::resolve_pin(&task, Arc::new(remote), Arc::new(registry))
            .await
            .unwrap();
        assert_eq!(
            res,
            Some((
                DependencyRef::DockerDigest("sha256:digest".to_string()),
                Some("latest".to_string())
            ))
        );
    }

    #[tokio::test]
    async fn test_resolve_upgrade_docker() {
        let remote = MockRemoteProvider::new();
        let mut registry = MockRegistryProvider::new();
        registry
            .expect_resolve_digest()
            .with(eq("alpine"), eq("latest"))
            .returning(|_, _| Ok("sha256:digest".to_string()));

        let task = UpdateTask {
            path: "f.yml".into(),
            action: "docker://alpine".into(),
            current_tag: Some("latest".to_string()),
            key: "image".to_string(),
            ..Default::default()
        };

        let res = Resolver::resolve_upgrade(
            &task,
            Arc::new(remote),
            Arc::new(registry),
            UpgradeStrategy::Latest,
        )
        .await
        .unwrap();
        assert_eq!(
            res,
            Some((
                DependencyRef::DockerDigest("sha256:digest".to_string()),
                Some("latest".to_string())
            ))
        );
    }

    #[tokio::test]
    async fn test_resolve_pin_untagged_image_uses_latest() {
        let mut registry = MockRegistryProvider::new();
        registry
            .expect_resolve_digest()
            .with(eq("alpine"), eq("latest"))
            .returning(|_, _| Ok("sha256:digest".to_string()));

        let task = UpdateTask {
            action: "alpine".into(),
            current_tag: None,
            key: "image".to_string(),
            ..Default::default()
        };

        let res = Resolver::resolve_pin(
            &task,
            Arc::new(MockRemoteProvider::new()),
            Arc::new(registry),
        )
        .await
        .unwrap();
        assert_eq!(
            res,
            Some((
                DependencyRef::DockerDigest("sha256:digest".to_string()),
                Some("latest".to_string())
            ))
        );
    }

    #[tokio::test]
    async fn test_resolve_upgrade_pinned_image_tracks_comment_tag() {
        // The tag is recovered from a version comment or from an inline `name:tag@digest`.
        for (comment, image_tag) in [(Some("# 3.20"), None), (None, Some("3.20"))] {
            let mut registry = MockRegistryProvider::new();
            registry
                .expect_resolve_digest()
                .with(eq("alpine"), eq("3.20"))
                .returning(|_, _| Ok("sha256:new".to_string()));

            let task = UpdateTask {
                action: "alpine".into(),
                current_tag: Some("sha256:old".to_string()),
                comment: comment.map(String::from),
                image_tag: image_tag.map(String::from),
                key: "image".to_string(),
                ..Default::default()
            };
            let res = Resolver::resolve_upgrade(
                &task,
                Arc::new(MockRemoteProvider::new()),
                Arc::new(registry),
                UpgradeStrategy::Latest,
            )
            .await
            .unwrap();
            assert_eq!(
                res,
                Some((
                    DependencyRef::DockerDigest("sha256:new".to_string()),
                    Some("3.20".to_string())
                ))
            );
        }
    }

    #[tokio::test]
    async fn test_resolve_upgrade_digest_without_tag_is_left_alone() {
        let task = UpdateTask {
            action: "alpine".into(),
            current_tag: Some("sha256:old".to_string()),
            key: "image".to_string(),
            ..Default::default()
        };
        let res = Resolver::resolve_upgrade(
            &task,
            Arc::new(MockRemoteProvider::new()),
            Arc::new(MockRegistryProvider::new()),
            UpgradeStrategy::Latest,
        )
        .await
        .unwrap();
        assert_eq!(res, None);
    }

    #[test]
    fn test_known_versions_prefers_exact_tags_then_exact_comment() {
        let v = |tags: &[&str], comment| {
            let tags: Vec<String> = tags.iter().map(|t| t.to_string()).collect();
            known_versions(&tags, comment)
        };
        assert_eq!(v(&["v1", "v1.3.2"], Some("v1")), vec!["v1.3.2"]);
        assert_eq!(v(&["v1"], Some("v1.3.2")), vec!["v1.3.2"]);
        assert_eq!(v(&["v1"], Some("main")), vec!["v1"]);
        assert_eq!(v(&[], Some("v1")), vec!["v1"]);
        assert!(v(&[], None).is_empty());
    }

    #[tokio::test]
    async fn test_resolve_component_versions() {
        let resolve = |version: &'static str| async move {
            let mut remote = MockRemoteProvider::new();
            remote.expect_list_tags().returning(|_, _| {
                Ok(["1.4.2", "1.10.0", "2.0.0-rc.1", "2", "v0.1", "main"]
                    .map(String::from)
                    .to_vec())
            });
            let task = UpdateTask {
                action: "$CI_SERVER_FQDN/g/p/c".into(),
                key: "component".to_string(),
                ..Default::default()
            };
            resolve_component_version(&task, version, &remote).await
        };
        assert_eq!(resolve("~latest").await.unwrap(), "1.10.0");
        assert_eq!(resolve("1").await.unwrap(), "1.10.0");
        assert_eq!(resolve("1.4").await.unwrap(), "1.4.2");
        assert_eq!(resolve("2").await.unwrap(), "2");
        assert_eq!(resolve("1.4.2").await.unwrap(), "1.4.2");
        assert_eq!(resolve("main").await.unwrap(), "main");
        assert!(resolve("3").await.is_err());
    }

    #[tokio::test]
    async fn test_includes_that_cannot_be_rewritten_are_only_reported() {
        for (key, expected) in [("project", "`ref:`"), ("remote", "`integrity:`")] {
            let task = UpdateTask {
                action: "x/y".into(),
                key: key.to_string(),
                ..Default::default()
            };
            let remote = || Arc::new(MockRemoteProvider::new());
            let registry = || Arc::new(MockRegistryProvider::new());
            let err = Resolver::resolve_pin(&task, remote(), registry())
                .await
                .unwrap_err();
            assert!(err.to_string().contains(expected), "{err}");
            assert!(!err.is_fatal());
            let upgrade =
                Resolver::resolve_upgrade(&task, remote(), registry(), UpgradeStrategy::Latest);
            assert_eq!(upgrade.await.unwrap(), None);
        }
    }
}
