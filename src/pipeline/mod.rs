use crate::cli::OutputFormat;
use crate::error::PinnerError;
use crate::patcher::formatter::HashSecurityStatus;
use crate::patcher::report::{self, VerifyFinding, VerifyStatus};
use crate::patcher::Patcher;
use crate::resolver::{OsvVerdict, Resolver};
use crate::scanner::Scanner;
use colored::Colorize;
use futures::stream::{self, StreamExt};
use std::collections::HashMap;
use std::path::PathBuf;

pub mod init;
pub mod pr;
mod purl;
pub mod sbom;
pub mod scan;

/// A remote verification check that could not be completed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CheckKind {
    /// The OSV vulnerability lookup for a commit.
    Osv,
    /// The cosign signature lookup for an image.
    Signature,
}

/// A pinned reference to check remotely. Findings with equal targets share one check.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
struct CheckTarget {
    action: String,
    reference: String,
    /// The YAML key and version comment, which only matter for pinned commits: they
    /// decide which advisories apply. `None` for images.
    commit: Option<(String, Option<String>)>,
}

impl CheckTarget {
    fn new(finding: &VerifyFinding) -> Self {
        let task = &finding.task;
        let reference = finding.reference().to_string();
        let commit = crate::core::is_git_sha(&reference).then(|| {
            let version = task.logical_tag().filter(|t| !crate::core::is_hash_ref(t));
            (task.key.clone(), version)
        });
        Self {
            action: task.action.to_string(),
            reference,
            commit,
        }
    }
}

/// The central orchestration point for the Pinner pipeline.
///
/// It connects the three phases of execution:
/// 1. **Scanner**: Find dependencies in the file system.
/// 2. **Resolver**: Fetch immutable hashes from remote APIs.
/// 3. **Patcher**: Apply changes to files on disk.
pub struct Pipeline {
    scanner: Scanner,
    resolver: Resolver,
    patcher: Patcher,
}

impl Pipeline {
    /// Creates a new `Pipeline`.
    pub fn new(scanner: Scanner, resolver: Resolver, patcher: Patcher) -> Self {
        Self {
            scanner,
            resolver,
            patcher,
        }
    }

    /// Returns a reference to the pipeline's scanner.
    pub fn scanner(&self) -> &Scanner {
        &self.scanner
    }

    /// Returns a reference to the pipeline's resolver.
    pub fn resolver(&self) -> &Resolver {
        &self.resolver
    }

    /// Returns a reference to the pipeline's patcher.
    pub fn patcher(&self) -> &Patcher {
        &self.patcher
    }

    /// Automatically pins all symbolic action tags and image tags to hashes.
    pub async fn pin(&self, paths: &[PathBuf]) -> Result<(), PinnerError> {
        let (tasks, file_contents) = self.scanner.collect_tasks(paths).await?;
        let results = self.resolver.resolve_tasks(tasks, true).await?;
        self.patcher.apply_changes(results, file_contents).await
    }

    /// Upgrades dependencies to newer versions based on the configured strategy.
    pub async fn upgrade(&self, paths: &[PathBuf], interactive: bool) -> Result<(), PinnerError> {
        let (tasks, file_contents) = self.scanner.collect_tasks(paths).await?;
        let mut results = self.resolver.resolve_tasks(tasks, false).await?;

        if interactive {
            results = self.patcher.ui.prompt_upgrade(results)?;
        }

        self.patcher.apply_changes(results, file_contents).await
    }

    /// Verifies that all dependencies in the provided paths are pinned to an immutable hash.
    ///
    /// Each dependency is classified (see [`VerifyStatus`]); with `check_osv`, pinned
    /// commits are looked up in OSV and pinned images are checked for a cosign
    /// signature. The findings are then rendered in the configured output format.
    pub async fn verify(
        &self,
        paths: &[PathBuf],
        check_osv: bool,
        strict: bool,
    ) -> Result<crate::core::VerificationResult, PinnerError> {
        let (tasks, _, skipped_files) = self.scanner.collect_tasks_reporting(paths).await?;
        let formatter = &self.patcher.formatter;

        if !formatter.quiet && formatter.format == OutputFormat::Text {
            eprintln!("{}", "Verifying workflow dependencies...".bold());
        }

        let mut findings: Vec<VerifyFinding> = tasks
            .into_iter()
            .map(|task| {
                let status = match task.current_tag.as_deref() {
                    Some(tag) if crate::core::is_immutable_ref(tag, &task.key) => {
                        match formatter.check_ref_security(
                            &task.action.to_string(),
                            task.image_tag.as_deref(),
                            tag,
                        ) {
                            HashSecurityStatus::Vetted => VerifyStatus::Vetted,
                            HashSecurityStatus::Compromised => VerifyStatus::Compromised,
                            HashSecurityStatus::NotChecked => VerifyStatus::Pinned,
                        }
                    }
                    _ => VerifyStatus::Unpinned,
                };
                VerifyFinding {
                    task,
                    status,
                    advisories: Vec::new(),
                }
            })
            .collect();

        let mut unchecked = if check_osv {
            self.apply_remote_checks(&mut findings, strict).await
        } else {
            Vec::new()
        };
        // A file that could not be read was never checked, so it cannot pass.
        unchecked.extend(
            skipped_files
                .into_iter()
                .map(|reason| format!("unreadable file ({})", reason)),
        );

        if strict {
            for f in findings
                .iter_mut()
                .filter(|f| f.status == VerifyStatus::Pinned)
            {
                f.status = VerifyStatus::NotVetted;
            }
        }

        if !formatter.quiet {
            match formatter.format {
                OutputFormat::Text => eprint!("{}", report::render_text(&findings, strict)),
                OutputFormat::Github => print!("{}", report::render_github(&findings, strict)),
                OutputFormat::Markdown => {
                    print!("{}", report::render_markdown(&findings, strict))
                }
                OutputFormat::Junit => print!("{}", report::render_junit(&findings, strict)),
                OutputFormat::Json => {}
            }
        }

        if !unchecked.is_empty() && !formatter.quiet {
            eprintln!(
                "{} {} check(s) could not be completed, so verification cannot pass: {}",
                "error:".red().bold(),
                unchecked.len(),
                unchecked.join(", ")
            );
        }

        let mut result = build_verification_result(findings, strict);
        result.unchecked = unchecked;
        Ok(result)
    }

    /// Queries OSV for pinned commits and checks pinned images for a cosign signature,
    /// downgrading findings accordingly. Identical references are checked once and up
    /// to `resolver.concurrency` checks run at a time.
    ///
    /// Returns the `name@ref` of every reference whose check could not be completed:
    /// OSV lookups always, signature lookups only in `strict` mode (where an unsigned
    /// image fails). A check that could not run must never look like a passing one.
    async fn apply_remote_checks(
        &self,
        findings: &mut [VerifyFinding],
        strict: bool,
    ) -> Vec<String> {
        let mut targets: Vec<CheckTarget> = findings
            .iter()
            .filter(|f| {
                f.status == VerifyStatus::Pinned
                    && !matches!(f.task.key.as_str(), "orbs" | "remote")
            })
            .map(CheckTarget::new)
            .collect();
        targets.sort();
        targets.dedup();

        type Outcome = Result<Option<(VerifyStatus, Vec<String>)>, CheckKind>;
        let outcomes: HashMap<CheckTarget, Outcome> = stream::iter(targets)
            .map(|target| async move {
                let outcome = self.remote_check(&target).await;
                (target, outcome)
            })
            .buffer_unordered(self.resolver.concurrency.max(1))
            .collect()
            .await;

        for f in findings.iter_mut() {
            if f.status != VerifyStatus::Pinned {
                continue;
            }
            if let Some(Ok(Some((status, advisories)))) = outcomes.get(&CheckTarget::new(f)) {
                f.status = *status;
                f.advisories = advisories.clone();
            }
        }

        let mut unchecked: Vec<String> = outcomes
            .into_iter()
            .filter(|(_, outcome)| match outcome {
                Err(CheckKind::Osv) => true,
                Err(CheckKind::Signature) => strict,
                Ok(_) => false,
            })
            .map(|(target, _)| format!("{}@{}", target.action, target.reference))
            .collect();
        unchecked.sort();
        unchecked.dedup();
        unchecked
    }

    /// Returns the downgraded status (and OSV advisory IDs) for a pinned reference,
    /// `None` when the check passes, or which check could not be completed.
    async fn remote_check(
        &self,
        target: &CheckTarget,
    ) -> Result<Option<(VerifyStatus, Vec<String>)>, CheckKind> {
        let quiet = self.patcher.formatter.quiet;
        let (action, reference) = (target.action.as_str(), target.reference.as_str());

        let Some((key, version)) = &target.commit else {
            let image = action.strip_prefix("docker://").unwrap_or(action);
            return match self
                .resolver
                .registry
                .verify_provenance(image, reference)
                .await
            {
                Ok(true) => Ok(None),
                Ok(false) => Ok(Some((VerifyStatus::Unsigned, Vec::new()))),
                Err(e) => {
                    if !quiet {
                        eprintln!(
                            "{} Could not verify OCI provenance for {}@{} due to error: {}",
                            "warning:".yellow().bold(),
                            image,
                            reference,
                            e
                        );
                    }
                    Err(CheckKind::Signature)
                }
            };
        };

        let assessment = self
            .resolver
            .assess_dependency(&action.into(), reference, key, version.as_deref())
            .await;
        match assessment {
            Ok(assessment) => {
                let status = match assessment.verdict {
                    OsvVerdict::Clean => return Ok(None),
                    OsvVerdict::Vulnerable => VerifyStatus::Vulnerable,
                    OsvVerdict::Compromised => VerifyStatus::Compromised,
                };
                Ok(Some((status, assessment.ids())))
            }
            Err(e) => {
                if !quiet {
                    eprintln!(
                        "{} Could not check OSV for {}@{}: {}",
                        "warning:".yellow().bold(),
                        action,
                        reference,
                        e
                    );
                }
                Err(CheckKind::Osv)
            }
        }
    }

    /// Forcibly sets a specific action to a provided hash across all files, optionally overriding the tag comment.
    ///
    /// Fails if `action` does not occur in `paths`, or if `hash` is not an immutable
    /// reference (a full commit SHA or OCI digest) for every occurrence.
    pub async fn set(
        &self,
        paths: &[PathBuf],
        action: &str,
        hash: &str,
        tag_override: Option<&str>,
    ) -> Result<(), PinnerError> {
        let (tasks, file_contents) = self.scanner.collect_tasks(paths).await?;
        let matching: Vec<_> = tasks.into_iter().filter(|t| t.action.0 == action).collect();

        if matching.is_empty() {
            return Err(PinnerError::Config(format!(
                "No occurrences of {} found in the scanned files (the name must match exactly, e.g. actions/checkout)",
                action
            )));
        }
        if let Some(task) = matching.iter().find(|t| !t.is_rewritable()) {
            return Err(PinnerError::Config(format!(
                "GitLab include {} at {}:{} has no version to replace; edit the file to pin it",
                action,
                task.path.display(),
                task.line
            )));
        }
        if let Some(task) = matching
            .iter()
            .find(|t| !crate::core::is_immutable_ref(hash, &t.key))
        {
            return Err(PinnerError::Config(format!(
                "{} is not a full commit SHA (40 hex characters) or image digest (sha256:<64 hex characters>), as required for {} at {}:{}",
                hash,
                action,
                task.path.display(),
                task.line
            )));
        }

        let results = matching
            .into_iter()
            .map(|task| crate::core::UpdateResult {
                action: task.action.clone(),
                path: task.path.clone(),
                old_tag: task.current_tag.clone(),
                new_sha: crate::core::DependencyRef::from(hash.to_string()),
                new_tag: tag_override
                    .map(String::from)
                    .or_else(|| task.logical_tag()),
                task,
            })
            .collect();

        self.patcher.apply_changes(results, file_contents).await
    }
}

/// Collects the findings into the serializable verification result.
fn build_verification_result(
    findings: Vec<VerifyFinding>,
    strict: bool,
) -> crate::core::VerificationResult {
    use crate::core::{
        CompromisedDependency, NonVettedDependency, UnpinnedDependency, UnsignedDependency,
        VulnerableDependency,
    };

    let mut result = crate::core::VerificationResult {
        strict,
        ..Default::default()
    };
    for f in findings {
        let VerifyFinding {
            task,
            status,
            advisories,
        } = f;
        match status {
            VerifyStatus::Unpinned => result.unpinned.push(UnpinnedDependency {
                path: task.path,
                action: task.action,
                tag: task.current_tag,
                line: task.line,
                column: task.column,
            }),
            VerifyStatus::Compromised => result.compromised.push(CompromisedDependency {
                path: task.path,
                action: task.action,
                hash: task.current_tag.unwrap_or_default(),
                advisories,
                line: task.line,
                column: task.column,
            }),
            VerifyStatus::Vulnerable => result.vulnerable.push(VulnerableDependency {
                path: task.path,
                action: task.action,
                hash: task.current_tag.unwrap_or_default(),
                advisories,
                line: task.line,
                column: task.column,
            }),
            VerifyStatus::Unsigned => result.unsigned.push(UnsignedDependency {
                path: task.path,
                action: task.action,
                digest: task.current_tag.unwrap_or_default(),
                line: task.line,
                column: task.column,
            }),
            VerifyStatus::NotVetted => result.non_vetted.push(NonVettedDependency {
                path: task.path,
                action: task.action,
                tag: task.current_tag,
                line: task.line,
                column: task.column,
            }),
            VerifyStatus::Pinned | VerifyStatus::Vetted => {}
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::UpgradeStrategy;
    use crate::patcher::Formatter;
    use crate::resolver::provider::MockRemoteProvider;
    use crate::resolver::registry::MockRegistryProvider;
    use std::fs;
    use std::sync::Arc;
    use std::time::Duration;
    use tempfile::tempdir;

    fn set_pipeline() -> Pipeline {
        let resolver = Resolver::new(
            Arc::new(MockRemoteProvider::new()),
            Arc::new(MockRegistryProvider::new()),
            Arc::new(crate::resolver::OsvClient::new(
                None,
                false,
                Duration::from_secs(0),
            )),
            UpgradeStrategy::Latest,
            1,
        );
        let patcher = Patcher::new(
            Formatter::new(crate::cli::OutputFormat::Text, true, vec![], vec![], true),
            Arc::new(crate::patcher::ui::TestUi { response: true }),
            false,
        );
        Pipeline::new(Scanner::new(vec![]), resolver, patcher)
    }

    #[tokio::test]
    async fn test_pipeline_set_rejects_invalid_hash_and_unknown_action() {
        let dir = tempdir().unwrap();
        let f = dir.path().join("f.yml");
        let original = "uses: actions/checkout@v3\nimage: alpine:3.20\n";
        fs::write(&f, original).unwrap();
        let pipeline = set_pipeline();
        let paths = std::slice::from_ref(&f);

        let err = pipeline
            .set(paths, "actions/checkout", "not-a-sha", None)
            .await
            .unwrap_err();
        assert!(matches!(err, PinnerError::Config(_)));
        assert!(err.to_string().contains("not a full commit SHA"));

        // A truncated SHA is not accepted either.
        assert!(pipeline
            .set(paths, "actions/checkout", "1111111", None)
            .await
            .is_err());

        let err = pipeline
            .set(paths, "actions/nope", &"1".repeat(40), None)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("No occurrences of actions/nope"));

        assert_eq!(fs::read_to_string(&f).unwrap(), original);
    }

    #[tokio::test]
    async fn test_pipeline_verify_github_format() {
        let dir = tempdir().unwrap();
        let f = dir.path().join("f.yml");
        fs::write(&f, "uses: actions/checkout@v3").unwrap();

        let scanner = Scanner::new(vec![]);
        let osv_client = Arc::new(crate::resolver::OsvClient::new(
            None,
            false,
            Duration::from_secs(0),
        ));
        let resolver = Resolver::new(
            Arc::new(MockRemoteProvider::new()),
            Arc::new(MockRegistryProvider::new()),
            osv_client,
            UpgradeStrategy::Latest,
            1,
        );
        let ui = Arc::new(crate::patcher::ui::TestUi { response: true });

        let patcher = Patcher::new(
            Formatter::new(
                crate::cli::OutputFormat::Github,
                false,
                vec![],
                vec![],
                true,
            ),
            ui,
            false,
        );
        let pipeline = Pipeline::new(scanner, resolver, patcher);

        let res = pipeline
            .verify(std::slice::from_ref(&f), false, false)
            .await
            .unwrap();
        assert!(!res.is_success());
    }

    #[tokio::test]
    async fn test_pipeline_verify_markdown_format() {
        let dir = tempdir().unwrap();
        let f = dir.path().join("f.yml");
        fs::write(&f, "uses: actions/checkout@v3\nuses: actions/setup-node@1111111111111111111111111111111111111111").unwrap();

        let scanner = Scanner::new(vec![]);
        let osv_client = Arc::new(crate::resolver::OsvClient::new(
            None,
            false,
            Duration::from_secs(0),
        ));
        let resolver = Resolver::new(
            Arc::new(MockRemoteProvider::new()),
            Arc::new(MockRegistryProvider::new()),
            osv_client,
            UpgradeStrategy::Latest,
            1,
        );
        let ui = Arc::new(crate::patcher::ui::TestUi { response: true });

        let patcher = Patcher::new(
            Formatter::new(
                crate::cli::OutputFormat::Markdown,
                false,
                vec!["actions/setup-node@1111111111111111111111111111111111111111".to_string()],
                vec![],
                true,
            ),
            ui,
            false,
        );
        let pipeline = Pipeline::new(scanner, resolver, patcher);

        let res = pipeline
            .verify(std::slice::from_ref(&f), false, false)
            .await
            .unwrap();
        assert!(!res.is_success());
    }

    #[tokio::test]
    async fn test_pipeline_verify_junit_format() {
        let dir = tempdir().unwrap();
        let f = dir.path().join("f.yml");
        fs::write(&f, "uses: actions/checkout@v3").unwrap();

        let scanner = Scanner::new(vec![]);
        let osv_client = Arc::new(crate::resolver::OsvClient::new(
            None,
            false,
            Duration::from_secs(0),
        ));
        let resolver = Resolver::new(
            Arc::new(MockRemoteProvider::new()),
            Arc::new(MockRegistryProvider::new()),
            osv_client,
            UpgradeStrategy::Latest,
            1,
        );
        let ui = Arc::new(crate::patcher::ui::TestUi { response: true });

        let patcher = Patcher::new(
            Formatter::new(crate::cli::OutputFormat::Junit, false, vec![], vec![], true),
            ui,
            false,
        );
        let pipeline = Pipeline::new(scanner, resolver, patcher);

        let res = pipeline
            .verify(std::slice::from_ref(&f), false, false)
            .await
            .unwrap();
        assert!(!res.is_success());
    }

    #[tokio::test]
    async fn test_pipeline_verify_all_formats_and_statuses() {
        let dir = tempdir().unwrap();
        let f = dir.path().join("f.yml");
        fs::write(&f, "uses: actions/checkout@v3\nuses: actions/setup-node@1111111111111111111111111111111111111111\nuses: docker://node:18").unwrap();

        let ui = Arc::new(crate::patcher::ui::TestUi { response: true });

        // Test with OutputFormat::Github
        {
            let scanner = Scanner::new(vec![]);
            let osv_client = Arc::new(crate::resolver::OsvClient::new(
                None,
                false,
                Duration::from_secs(0),
            ));
            let resolver = Resolver::new(
                Arc::new(MockRemoteProvider::new()),
                Arc::new(MockRegistryProvider::new()),
                osv_client,
                UpgradeStrategy::Latest,
                1,
            );
            let patcher_github = Patcher::new(
                Formatter::new(
                    crate::cli::OutputFormat::Github,
                    false,
                    vec![],
                    vec![],
                    true,
                ),
                ui.clone(),
                false,
            );
            let pipeline_github = Pipeline::new(scanner, resolver, patcher_github);
            let res_github = pipeline_github
                .verify(std::slice::from_ref(&f), false, true)
                .await
                .unwrap();
            assert!(!res_github.is_success());
        }

        // Test with OutputFormat::Junit
        {
            let scanner = Scanner::new(vec![]);
            let osv_client = Arc::new(crate::resolver::OsvClient::new(
                None,
                false,
                Duration::from_secs(0),
            ));
            let resolver = Resolver::new(
                Arc::new(MockRemoteProvider::new()),
                Arc::new(MockRegistryProvider::new()),
                osv_client,
                UpgradeStrategy::Latest,
                1,
            );
            let patcher_junit = Patcher::new(
                Formatter::new(crate::cli::OutputFormat::Junit, false, vec![], vec![], true),
                ui,
                false,
            );
            let pipeline_junit = Pipeline::new(scanner, resolver, patcher_junit);
            let res_junit = pipeline_junit
                .verify(std::slice::from_ref(&f), false, true)
                .await
                .unwrap();
            assert!(!res_junit.is_success());
        }
    }

    struct MockPromptUi {
        called: std::sync::Arc<std::sync::Mutex<bool>>,
    }

    impl crate::patcher::ui::UserInterface for MockPromptUi {
        fn confirm_patch(&self, _path: &std::path::Path) -> Result<bool, PinnerError> {
            Ok(true)
        }
        fn auto_confirm(&self) -> bool {
            true
        }
        fn select_items(&self, _prompt: &str, items: &[String]) -> Result<Vec<usize>, PinnerError> {
            Ok((0..items.len()).collect())
        }
        fn report_success(&self, _path: &std::path::Path) {}
        fn report_skipped(&self, _path: &std::path::Path) {}
        fn prompt_upgrade(
            &self,
            results: Vec<crate::core::UpdateResult>,
        ) -> Result<Vec<crate::core::UpdateResult>, crate::error::PinnerError> {
            *self.called.lock().unwrap() = true;
            Ok(results)
        }
    }

    #[tokio::test]
    async fn test_pipeline_upgrade_non_interactive() {
        let dir = tempdir().unwrap();
        let f = dir.path().join("f.yml");
        fs::write(&f, "uses: actions/checkout@v3").unwrap();

        let scanner = Scanner::new(vec![]);
        let mut remote = MockRemoteProvider::new();
        remote
            .expect_get_latest_release()
            .returning(|_, _| Ok("v4".to_string()));
        remote
            .expect_get_commit_sha()
            .returning(|_, tag, _| Ok(crate::core::DependencyRef::GitSha(format!("{}sha", tag))));

        let osv_client = Arc::new(crate::resolver::OsvClient::new(
            None,
            false,
            Duration::from_secs(0),
        ));
        let resolver = Resolver::new(
            Arc::new(remote),
            Arc::new(MockRegistryProvider::new()),
            osv_client,
            UpgradeStrategy::Latest,
            1,
        );

        let called = std::sync::Arc::new(std::sync::Mutex::new(false));
        let ui = Arc::new(MockPromptUi {
            called: called.clone(),
        });

        let patcher = Patcher::new(
            Formatter::new(crate::cli::OutputFormat::Text, false, vec![], vec![], true),
            ui,
            false,
        );
        let pipeline = Pipeline::new(scanner, resolver, patcher);

        pipeline
            .upgrade(std::slice::from_ref(&f), false)
            .await
            .unwrap();

        assert!(
            !*called.lock().unwrap(),
            "prompt_upgrade should not be called in non-interactive mode"
        );
        let content = fs::read_to_string(&f).unwrap();
        assert!(
            content.contains("v4sha"),
            "File should be patched with the new sha"
        );
    }

    #[tokio::test]
    async fn test_pipeline_upgrade_interactive() {
        let dir = tempdir().unwrap();
        let f = dir.path().join("f.yml");
        fs::write(&f, "uses: actions/checkout@v3").unwrap();

        let scanner = Scanner::new(vec![]);
        let mut remote = MockRemoteProvider::new();
        remote
            .expect_get_latest_release()
            .returning(|_, _| Ok("v4".to_string()));
        remote
            .expect_get_commit_sha()
            .returning(|_, tag, _| Ok(crate::core::DependencyRef::GitSha(format!("{}sha", tag))));

        let osv_client = Arc::new(crate::resolver::OsvClient::new(
            None,
            false,
            Duration::from_secs(0),
        ));
        let resolver = Resolver::new(
            Arc::new(remote),
            Arc::new(MockRegistryProvider::new()),
            osv_client,
            UpgradeStrategy::Latest,
            1,
        );

        let called = std::sync::Arc::new(std::sync::Mutex::new(false));
        let ui = Arc::new(MockPromptUi {
            called: called.clone(),
        });

        let patcher = Patcher::new(
            Formatter::new(crate::cli::OutputFormat::Text, false, vec![], vec![], true),
            ui,
            false,
        );
        let pipeline = Pipeline::new(scanner, resolver, patcher);

        pipeline
            .upgrade(std::slice::from_ref(&f), true)
            .await
            .unwrap();

        assert!(
            *called.lock().unwrap(),
            "prompt_upgrade should be called in interactive mode"
        );
        let content = fs::read_to_string(&f).unwrap();
        assert!(
            content.contains("v4sha"),
            "File should be patched with the new sha"
        );
    }

    #[tokio::test]
    async fn test_pipeline_pin() {
        let dir = tempdir().unwrap();
        let f = dir.path().join("f.yml");
        fs::write(&f, "uses: actions/checkout@v3").unwrap();

        let scanner = Scanner::new(vec![]);
        let mut remote = MockRemoteProvider::new();
        remote
            .expect_get_commit_sha()
            .returning(|_, tag, _| Ok(crate::core::DependencyRef::GitSha(format!("{}sha", tag))));

        let osv_client = Arc::new(crate::resolver::OsvClient::new(
            None,
            false,
            Duration::from_secs(0),
        ));
        let resolver = Resolver::new(
            Arc::new(remote),
            Arc::new(MockRegistryProvider::new()),
            osv_client,
            UpgradeStrategy::Latest,
            1,
        );

        let ui = Arc::new(crate::patcher::ui::TestUi { response: true });

        let patcher = Patcher::new(
            Formatter::new(crate::cli::OutputFormat::Text, false, vec![], vec![], true),
            ui,
            false,
        );
        let pipeline = Pipeline::new(scanner, resolver, patcher);

        pipeline.pin(std::slice::from_ref(&f)).await.unwrap();

        let content = fs::read_to_string(&f).unwrap();
        assert!(
            content.contains("v3sha"),
            "File should be pinned with the new sha"
        );
    }

    fn verify_pipeline(
        registry: MockRegistryProvider,
        check_format: crate::cli::OutputFormat,
    ) -> Pipeline {
        let resolver = Resolver::new(
            Arc::new(MockRemoteProvider::new()),
            Arc::new(registry),
            Arc::new(crate::resolver::OsvClient::new(
                None,
                false,
                Duration::from_secs(0),
            )),
            UpgradeStrategy::Latest,
            4,
        );
        let patcher = Patcher::new(
            Formatter::new(check_format, true, vec![], vec![], true),
            Arc::new(crate::patcher::ui::TestUi { response: true }),
            false,
        );
        Pipeline::new(Scanner::new(vec![]), resolver, patcher)
    }

    #[tokio::test]
    async fn test_pipeline_verify_fails_on_unreadable_files() {
        let dir = tempdir().unwrap();
        fs::write(
            dir.path().join("good.yml"),
            format!("uses: a/b@{}", "1".repeat(40)),
        )
        .unwrap();
        // Not UTF-8: its dependencies cannot be checked.
        fs::write(dir.path().join("bad.yml"), [0xff, 0xfe, b'x']).unwrap();

        let res = verify_pipeline(MockRegistryProvider::new(), crate::cli::OutputFormat::Text)
            .verify(&[dir.path().to_path_buf()], false, false)
            .await
            .unwrap();
        assert!(!res.is_success());
        assert_eq!(res.unchecked.len(), 1);
        assert!(res.unchecked[0].contains("bad.yml"), "{:?}", res.unchecked);
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn test_pipeline_verify_fails_when_checks_cannot_run() {
        let dir = tempdir().unwrap();
        let f = dir.path().join("f.yml");
        let digest = format!("sha256:{}", "1".repeat(64));
        fs::write(
            &f,
            format!(
                "steps:\n  - uses: a/b@{}\njobs:\n  j:\n    container: alpine@{}\n",
                "2".repeat(40),
                digest
            ),
        )
        .unwrap();
        // Nothing listens here, so every OSV query fails.
        std::env::set_var("PINNER_OSV_URL", "http://127.0.0.1:9");

        for strict in [false, true] {
            let mut registry = MockRegistryProvider::new();
            registry
                .expect_verify_provenance()
                .returning(|_, _| Err(PinnerError::Api("registry down".into())));
            let res = verify_pipeline(registry, crate::cli::OutputFormat::Text)
                .verify(std::slice::from_ref(&f), true, strict)
                .await
                .unwrap();
            let commit = format!("a/b@{}", "2".repeat(40));
            let expected = if strict {
                vec![commit, format!("alpine@{}", digest)]
            } else {
                // Signature checks only matter in strict mode.
                vec![commit]
            };
            assert_eq!(res.unchecked, expected);
            assert!(!res.is_success());
        }
        std::env::remove_var("PINNER_OSV_URL");
    }

    #[tokio::test]
    async fn test_pipeline_verify_unsigned_image_warns_unless_strict() {
        let dir = tempdir().unwrap();
        let f = dir.path().join("f.yml");
        let digest = format!("sha256:{}", "1".repeat(64));
        fs::write(
            &f,
            format!(
                "jobs:\n  a:\n    container: alpine@{d}\n    services:\n      db:\n        image: alpine@{d}\n",
                d = digest
            ),
        )
        .unwrap();

        for strict in [false, true] {
            let mut registry = MockRegistryProvider::new();
            // Identical references are checked only once.
            registry
                .expect_verify_provenance()
                .times(1)
                .returning(|_, _| Ok(false));
            let pipeline = verify_pipeline(registry, crate::cli::OutputFormat::Text);

            let res = pipeline
                .verify(std::slice::from_ref(&f), true, strict)
                .await
                .unwrap();
            assert_eq!(res.unsigned.len(), 2);
            assert!(res.compromised.is_empty());
            assert!(res.non_vetted.is_empty());
            assert_eq!(res.is_success(), !strict);
        }
    }

    #[tokio::test]
    async fn test_pipeline_verify_provenance_error_keeps_finding() {
        let dir = tempdir().unwrap();
        let f = dir.path().join("f.yml");
        fs::write(&f, format!("image: alpine@sha256:{}", "1".repeat(64))).unwrap();

        let mut registry = MockRegistryProvider::new();
        registry
            .expect_verify_provenance()
            .returning(|_, _| Err(PinnerError::Api("boom".into())));
        let pipeline = verify_pipeline(registry, crate::cli::OutputFormat::Text);

        let res = pipeline
            .verify(std::slice::from_ref(&f), true, false)
            .await
            .unwrap();
        assert!(res.is_success());
        assert!(res.unsigned.is_empty());
    }
}
