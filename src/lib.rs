//! Pinner is a high-performance utility for securing CI/CD workflows by pinning
//! mutable tags (like `@v1`) to immutable commit SHAs.
//!
//! It supports GitHub Actions, GitLab CI/CD, Bitbucket Pipelines, Forgejo,
//! and OCI container registries. It uses a precise AST-based parser to
//! ensure that YAML formatting and comments are preserved.

pub mod cli;
pub mod config;
pub mod core;
pub mod error;
pub mod patcher;
pub mod pipeline;
pub mod resolver;
pub mod scanner;

pub use cli::{Cli, Commands};
pub use error::PinnerError;
pub use patcher::{Formatter, Patcher};
pub use pipeline::init::{
    init_project, init_project_with_options, init_project_with_selection, install_git_hook,
    install_git_hook_with_options, SetupOptions,
};
pub use pipeline::Pipeline;
pub use resolver::{CachedProvider, RegistryProvider, RemoteProvider, Resolver};
pub use scanner::Scanner;

/// CI configuration paths discovered (relative to the current directory) when
/// no `--workflows` argument is given.
pub const DEFAULT_WORKFLOW_PATHS: &[&str] = &[
    ".github/workflows",
    ".github/actions",
    "action.yml",
    "action.yaml",
    "bitbucket-pipelines.yml",
    "bitbucket-pipelines.yaml",
    ".gitlab-ci.yml",
    ".circleci/config.yml",
    ".travis.yml",
    "appveyor.yml",
    ".forgejo/workflows",
    ".gitea/workflows",
    "azure-pipelines.yml",
    "azure-pipelines.yaml",
    "buildspec.yml",
    "buildspec.yaml",
];

#[doc(hidden)]
pub struct TestCwdGuard {
    orig: std::path::PathBuf,
}

impl TestCwdGuard {
    pub fn new<P: AsRef<std::path::Path>>(new_dir: P) -> Self {
        let orig = std::env::current_dir().unwrap_or_else(|_| {
            std::env::var("CARGO_MANIFEST_DIR")
                .map(std::path::PathBuf::from)
                .unwrap_or_else(|_| std::env::temp_dir())
        });
        let _ = std::env::set_current_dir(new_dir);
        Self { orig }
    }
}

impl Drop for TestCwdGuard {
    fn drop(&mut self) {
        let _ = std::env::set_current_dir(&self.orig);
    }
}

use std::path::PathBuf;
use std::sync::Arc;

/// Runs a command, loading configuration from the current directory and the
/// user's global configuration files.
pub async fn run<G: RemoteProvider + 'static, R: RegistryProvider + 'static>(
    cli: Cli,
    remote: G,
    registry: R,
    paths: Vec<PathBuf>,
) -> Result<(), PinnerError> {
    let config = crate::config::Config::load()?;
    run_with_config(cli, &config, remote, registry, paths).await
}

/// Runs a command with an already loaded configuration.
pub async fn run_with_config<G: RemoteProvider + 'static, R: RegistryProvider + 'static>(
    cli: Cli,
    config: &crate::config::Config,
    remote: G,
    registry: R,
    paths: Vec<PathBuf>,
) -> Result<(), PinnerError> {
    if cli.offline {
        match cli.command {
            Commands::Verify {
                check_osv: true, ..
            } => {
                return Err(PinnerError::Offline(
                    "Cannot check OSV when offline mode is enabled".into(),
                ));
            }
            Commands::Scan { .. } => {
                return Err(PinnerError::Offline(
                    "Cannot run scan in offline mode".into(),
                ));
            }
            _ => {}
        }
    }
    let upgrade_strategy = match &cli.command {
        Commands::Upgrade {
            upgrade_strategy, ..
        }
        | Commands::Scan { upgrade_strategy } => upgrade_strategy.clone(),
        _ => crate::cli::UpgradeStrategy::Latest,
    };
    let scanner = Scanner::new(cli.ignore.clone());
    let references = |list: &Option<Vec<crate::config::SecurityEntry>>| -> Vec<String> {
        list.iter().flatten().map(|e| e.reference.clone()).collect()
    };
    let vetted = references(&config.vetted);
    let compromised = references(&config.compromised);
    for entry in vetted.iter().filter(|e| !is_vettable_entry(e)) {
        tracing::warn!(
            "Ignoring vetted entry `{}`: vetting applies to a reviewed hash, so use `name@hash` \
             (a bare name no longer vets every hash of a dependency)",
            entry
        );
    }

    let formatter = Formatter::new(
        cli.format.clone(),
        cli.quiet,
        vetted,
        compromised,
        !config.no_security_feedback.unwrap_or(false),
    );
    let disk_cache = if cli.no_cache {
        None
    } else {
        dirs::cache_dir().map(|mut p| {
            p.push("pinner");
            p
        })
    };

    let cache_ttl = if cli.no_cache {
        std::time::Duration::from_secs(0)
    } else {
        std::time::Duration::from_secs(cli.cache_ttl.unwrap_or(3600))
    };

    let osv_client = Arc::new(resolver::OsvClient::new(
        disk_cache.clone(),
        cli.offline,
        cache_ttl,
    ));
    let resolver = Resolver::new(
        Arc::new(
            CachedProvider::new(remote, disk_cache, cli.offline, cache_ttl)
                .with_namespace(cache_namespace(&cli)),
        ),
        Arc::new(registry),
        osv_client,
        upgrade_strategy,
        cli.concurrency.unwrap_or(10),
    );
    let ui = Arc::new(crate::patcher::ui::ConsoleUi::new(cli.yes));
    let patcher = Patcher::new(formatter, ui, cli.dry_run);

    let pipeline = Pipeline::new(scanner, resolver, patcher);

    match cli.command {
        Commands::Pin => pipeline.pin(&paths).await?,
        Commands::Upgrade { interactive, .. } => pipeline.upgrade(&paths, interactive).await?,
        Commands::Verify {
            check_osv, strict, ..
        } => {
            let result = pipeline.verify(&paths, check_osv, strict).await?;
            if cli.format == crate::cli::OutputFormat::Json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&result)
                        .map_err(|e| PinnerError::Api(e.to_string()))?
                );
            }
            if !result.is_success() {
                return Err(PinnerError::VerificationFailed(
                    "Some dependencies are not pinned, are compromised or vulnerable, are not \
                     vetted, or could not be checked"
                        .into(),
                ));
            }
        }
        Commands::Set { action, hash, tag } => {
            pipeline.set(&paths, &action, &hash, tag.as_deref()).await?
        }
        Commands::InstallHook => install_git_hook_with_options(SetupOptions {
            yes: cli.yes,
            dry_run: cli.dry_run,
        })?,
        Commands::Init => init_project_with_options(SetupOptions {
            yes: cli.yes,
            dry_run: cli.dry_run,
        })?,
        Commands::ExportSbom => pipeline.export_sbom(&paths).await?,
        Commands::Scan { .. } => pipeline.scan(&paths, cli.yes).await?,
        Commands::PrCreate { message, branch } => {
            let remote = crate::pipeline::pr::PrRemote {
                github_url: cli.github_url.clone(),
                gitlab_url: cli.gitlab_url.clone(),
                github_token: cli.github_token.clone(),
                gitlab_token: cli.gitlab_token.clone(),
            };
            pipeline
                .pr_create(&paths, &branch, &message, &remote)
                .await?;
        }
        Commands::GenerateCompletion { .. } => {}
    }

    Ok(())
}

/// Returns true if a `vetted` entry names a hash: a bare hash or `name@hash`.
fn is_vettable_entry(entry: &str) -> bool {
    let entry = entry.trim();
    crate::core::is_hash_ref(entry)
        || entry
            .rsplit_once('@')
            .is_some_and(|(_, h)| crate::core::is_hash_ref(h))
}

/// Builds the disk-cache namespace from the configured provider URLs, so cached
/// lookups are never shared between different hosts.
fn cache_namespace(cli: &Cli) -> String {
    format!(
        "github={},gitlab={},bitbucket={},forgejo={},circleci={}",
        cli.github_url, cli.gitlab_url, cli.bitbucket_url, cli.forgejo_url, cli.circleci_url
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::UpgradeStrategy;
    use crate::resolver::provider::MockRemoteProvider;
    use crate::resolver::registry::MockRegistryProvider;
    use std::fs;
    use std::time::Duration;
    use tempfile::tempdir;

    #[tokio::test]
    async fn test_pipeline_verify() {
        let dir = tempdir().unwrap();
        let f = dir.path().join("f.yml");
        fs::write(&f, "uses: actions/checkout@v3").unwrap();

        let scanner = Scanner::new(vec![]);
        let osv_client = Arc::new(resolver::OsvClient::new(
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
            Formatter::new(crate::cli::OutputFormat::Text, true, vec![], vec![], true),
            ui,
            false,
        );
        let pipeline = Pipeline::new(scanner, resolver, patcher);

        let res = pipeline
            .verify(std::slice::from_ref(&f), false, false)
            .await
            .unwrap();
        assert!(!res.is_success()); // v3 is not pinned

        fs::write(
            &f,
            "uses: actions/checkout@a1b2c3d4e5f6a1b2c3d4e5f6a1b2c3d4e5f6a1b2",
        )
        .unwrap();
        let res = pipeline
            .verify(std::slice::from_ref(&f), false, false)
            .await
            .unwrap();
        assert!(res.is_success());
    }

    #[tokio::test]
    async fn test_pipeline_set() {
        let dir = tempdir().unwrap();
        let f = dir.path().join("f.yml");
        fs::write(&f, "uses: actions/checkout@v3").unwrap();

        let scanner = Scanner::new(vec![]);
        let osv_client = Arc::new(resolver::OsvClient::new(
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
            Formatter::new(crate::cli::OutputFormat::Text, true, vec![], vec![], true),
            ui,
            false,
        );
        let pipeline = Pipeline::new(scanner, resolver, patcher);

        pipeline
            .set(
                std::slice::from_ref(&f),
                "actions/checkout",
                "1111111111111111111111111111111111111111",
                None,
            )
            .await
            .unwrap();
        let content = fs::read_to_string(&f).unwrap();
        assert!(content.contains("actions/checkout@1111111111111111111111111111111111111111 # v3"));

        // Test with explicit tag override
        pipeline
            .set(
                std::slice::from_ref(&f),
                "actions/checkout",
                "2222222222222222222222222222222222222222",
                Some("v4.0.0"),
            )
            .await
            .unwrap();
        let content2 = fs::read_to_string(&f).unwrap();
        assert!(
            content2.contains("actions/checkout@2222222222222222222222222222222222222222 # v4.0.0")
        );
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn test_pipeline_scan() {
        let mut osv_server = mockito::Server::new_async().await;
        std::env::set_var("PINNER_OSV_URL", osv_server.url());

        // Mock clean commit
        let _m1 = osv_server
            .mock("POST", "/")
            .match_body(mockito::Matcher::JsonString(
                r#"{"commit":"1111111111111111111111111111111111111111"}"#.to_string(),
            ))
            .with_status(200)
            .with_body(r#"{"vulns":[]}"#)
            .create_async()
            .await;

        // Mock compromised commit (supply chain attack)
        let _m2 = osv_server
            .mock("POST", "/")
            .match_body(mockito::Matcher::JsonString(
                r#"{"commit":"2222222222222222222222222222222222222222"}"#.to_string(),
            ))
            .with_status(200)
            .with_body(r#"{"vulns":[{"id":"GHSA-1","summary":"Malicious package backdoored"}]}"#)
            .create_async()
            .await;

        // Mock standard vulnerable commit
        let _m3 = osv_server
            .mock("POST", "/")
            .match_body(mockito::Matcher::JsonString(
                r#"{"commit":"3333333333333333333333333333333333333333"}"#.to_string(),
            ))
            .with_status(200)
            .with_body(r#"{"vulns":[{"id":"GHSA-2","summary":"Standard DoS vulnerability"}]}"#)
            .create_async()
            .await;

        // Any other commit (e.g. upgrade candidates) has no advisories.
        let _m_rest = osv_server
            .mock("POST", "/")
            .with_status(200)
            .with_body(r#"{"vulns":[]}"#)
            .create_async()
            .await;

        let dir = tempdir().unwrap();
        let f = dir.path().join("f.yml");
        fs::write(&f, "jobs:\n  test:\n    steps:\n      - uses: clean@1111111111111111111111111111111111111111\n      - uses: comp@2222222222222222222222222222222222222222\n      - uses: vuln@3333333333333333333333333333333333333333").unwrap();

        let scanner = Scanner::new(vec![]);

        let mut remote = MockRemoteProvider::new();
        remote.expect_get_latest_release().returning(|action, _| {
            if action.0 == "clean" {
                Ok("v1.2.3".to_string())
            } else if action.0 == "comp" {
                Ok("v2.0.0".to_string())
            } else {
                Ok("v3.0.0".to_string())
            }
        });

        remote.expect_get_commit_sha().returning(|action, _tag, _| {
            if action.0 == "clean" {
                Ok(crate::core::DependencyRef::GitSha(
                    "9999999999999999999999999999999999999999".to_string(),
                ))
            } else if action.0 == "comp" {
                Ok(crate::core::DependencyRef::GitSha(
                    "8888888888888888888888888888888888888888".to_string(),
                ))
            } else {
                Ok(crate::core::DependencyRef::GitSha(
                    "7777777777777777777777777777777777777777".to_string(),
                ))
            }
        });

        let osv_client = Arc::new(resolver::OsvClient::new(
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
            Formatter::new(crate::cli::OutputFormat::Text, true, vec![], vec![], true),
            ui,
            false,
        );
        let pipeline = Pipeline::new(scanner, resolver, patcher);

        // Run scan with yes=true
        let _guard = TestCwdGuard::new(dir.path());

        // A compromised dependency makes scan fail, after the config is updated.
        let err = pipeline
            .scan(std::slice::from_ref(&f), true)
            .await
            .unwrap_err();
        assert!(matches!(err, PinnerError::VerificationFailed(_)), "{err}");

        // Check that .pinner.toml was updated
        let toml_content = fs::read_to_string(".pinner.toml").unwrap();
        // Assert structured format is serialized properly
        assert!(toml_content.contains("ref = \"clean@1111111111111111111111111111111111111111\""));
        assert!(toml_content.contains("ref = \"comp@2222222222222222222222222222222222222222\""));
        assert!(toml_content.contains("timestamp ="));
        assert!(!toml_content.contains("vuln@3333333333333333333333333333333333333333")); // standard vulnerable NOT auto-added

        std::env::remove_var("PINNER_OSV_URL");
    }

    #[tokio::test]
    async fn test_local_override_precedence() {
        use crate::config::Config;
        use crate::patcher::formatter::HashSecurityStatus;

        let parse = |s: &str| -> Config { toml::from_str(s).unwrap() };
        let status_with = |global: &str, local: &str| {
            let config = Config::layered(parse(global), parse(local));
            let refs = |l: Option<Vec<crate::config::SecurityEntry>>| {
                l.unwrap_or_default()
                    .into_iter()
                    .map(|e| e.reference)
                    .collect()
            };
            Formatter::new(
                crate::cli::OutputFormat::Text,
                true,
                refs(config.vetted),
                refs(config.compromised),
                true,
            )
            .check_hash_security("actions/checkout", "v3")
        };

        // A local vetted entry overrides a global compromised one, and vice versa.
        assert_eq!(
            status_with(
                "compromised = ['actions/checkout@v3']",
                "vetted = ['actions/checkout@v3']"
            ),
            HashSecurityStatus::Vetted
        );
        assert_eq!(
            status_with(
                "vetted = ['actions/checkout@v3']",
                "compromised = ['actions/checkout@v3']"
            ),
            HashSecurityStatus::Compromised
        );
        // Global entries apply when the project says nothing.
        assert_eq!(
            status_with("compromised = ['actions/checkout@v3']", ""),
            HashSecurityStatus::Compromised
        );
    }

    #[tokio::test]
    async fn test_pipeline_getters() {
        let scanner = Scanner::new(vec![]);
        let osv_client = Arc::new(resolver::OsvClient::new(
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
            Formatter::new(crate::cli::OutputFormat::Text, true, vec![], vec![], true),
            ui,
            false,
        );
        let pipeline = Pipeline::new(scanner, resolver, patcher);

        let _ = pipeline.scanner();
        let _ = pipeline.resolver();
        let _ = pipeline.patcher();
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

        let osv_client = Arc::new(resolver::OsvClient::new(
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
            Formatter::new(crate::cli::OutputFormat::Text, true, vec![], vec![], true),
            ui,
            false,
        );
        let pipeline = Pipeline::new(scanner, resolver, patcher);

        pipeline
            .upgrade(std::slice::from_ref(&f), true)
            .await
            .unwrap();
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn test_pipeline_scan_empty() {
        let dir = tempdir().unwrap();
        let _guard = TestCwdGuard::new(dir.path());

        std::fs::write(".pinner.toml", "yes = true\n").unwrap();

        let scanner = Scanner::new(vec![]);
        let osv_client = Arc::new(resolver::OsvClient::new(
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
            Formatter::new(crate::cli::OutputFormat::Text, true, vec![], vec![], true),
            ui,
            false,
        );
        let pipeline = Pipeline::new(scanner, resolver, patcher);

        let res = pipeline.scan(&[], true).await;
        assert!(res.is_ok());
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn test_pipeline_scan_no_pinner_toml() {
        let dir = tempdir().unwrap();
        let _guard = TestCwdGuard::new(dir.path());

        let scanner = Scanner::new(vec![]);
        let osv_client = Arc::new(resolver::OsvClient::new(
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
            Formatter::new(crate::cli::OutputFormat::Text, true, vec![], vec![], true),
            ui,
            false,
        );
        let pipeline = Pipeline::new(scanner, resolver, patcher);

        let res = pipeline.scan(&[], true).await;
        assert!(res.is_ok());
        assert!(std::path::Path::new(".pinner.toml").exists());
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn test_pipeline_scan_oci_provenance() {
        let dir = tempdir().unwrap();
        let _guard = TestCwdGuard::new(dir.path());

        std::fs::write(".pinner.toml", "yes = true\n").unwrap();
        let f = dir.path().join("f.yml");
        std::fs::write(&f, "jobs:\n  test:\n    steps:\n      - uses: docker://clean-img@sha256:1111111111111111111111111111111111111111111111111111111111111111\n      - uses: docker://compromised-img@sha256:2222222222222222222222222222222222222222222222222222222222222222\n      - uses: docker://fail-img@sha256:3333333333333333333333333333333333333333333333333333333333333333").unwrap();

        let scanner = Scanner::new(vec![]);
        let osv_client = Arc::new(resolver::OsvClient::new(
            None,
            false,
            Duration::from_secs(0),
        ));

        let mut registry = MockRegistryProvider::new();
        registry
            .expect_verify_provenance()
            .returning(|name, _digest| {
                if name == "clean-img" {
                    Ok(true)
                } else if name == "compromised-img" {
                    Ok(false)
                } else {
                    Err(crate::error::PinnerError::Api("Registry error".to_string()))
                }
            });

        let resolver = Resolver::new(
            Arc::new(MockRemoteProvider::new()),
            Arc::new(registry),
            osv_client,
            UpgradeStrategy::Latest,
            1,
        );
        let ui = Arc::new(crate::patcher::ui::TestUi { response: true });
        let patcher = Patcher::new(
            Formatter::new(crate::cli::OutputFormat::Text, true, vec![], vec![], true),
            ui,
            false,
        );
        let pipeline = Pipeline::new(scanner, resolver, patcher);

        let res = pipeline.scan(&[f], true).await;
        assert!(res.is_ok());

        // Signed images are vetted; unsigned images are reported but never blacklisted.
        let toml_content = fs::read_to_string(".pinner.toml").unwrap();
        let config: crate::config::Config = toml::from_str(&toml_content).unwrap();
        let refs = |entries: Option<Vec<crate::config::SecurityEntry>>| -> Vec<String> {
            entries
                .unwrap_or_default()
                .into_iter()
                .map(|e| e.reference)
                .collect()
        };
        let vetted = refs(config.vetted);
        let compromised = refs(config.compromised);
        assert!(vetted.iter().any(|r| r.contains("clean-img")));
        assert!(!vetted.iter().any(|r| r.contains("compromised-img")));
        assert!(compromised.is_empty(), "{:?}", compromised);
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn test_pipeline_scan_already_vetted() {
        let dir = tempdir().unwrap();
        let _guard = TestCwdGuard::new(dir.path());

        std::fs::write(".pinner.toml", r#"
yes = true
vetted = [
    { reference = "docker://clean-img@sha256:1111111111111111111111111111111111111111111111111111111111111111", tag = "v1" }
]
"#).unwrap();

        let f = dir.path().join("f.yml");
        std::fs::write(&f, "jobs:\n  test:\n    steps:\n      - uses: docker://clean-img@sha256:1111111111111111111111111111111111111111111111111111111111111111").unwrap();

        let scanner = Scanner::new(vec![]);
        let osv_client = Arc::new(resolver::OsvClient::new(
            None,
            false,
            Duration::from_secs(0),
        ));

        let mut registry = MockRegistryProvider::new();
        registry
            .expect_verify_provenance()
            .returning(|_, _| Ok(true));

        let resolver = Resolver::new(
            Arc::new(MockRemoteProvider::new()),
            Arc::new(registry),
            osv_client,
            UpgradeStrategy::Latest,
            1,
        );
        let ui = Arc::new(crate::patcher::ui::TestUi { response: true });
        let patcher = Patcher::new(
            Formatter::new(crate::cli::OutputFormat::Text, true, vec![], vec![], true),
            ui,
            false,
        );
        let pipeline = Pipeline::new(scanner, resolver, patcher);

        let res = pipeline.scan(&[f], true).await;
        assert!(res.is_ok());
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn test_verify_and_scan_classify_consistently() {
        let sha = |c: char| c.to_string().repeat(40);
        let mut osv = mockito::Server::new_async().await;
        std::env::set_var("PINNER_OSV_URL", osv.url());
        let mut advisory = |commit: String, body: &'static str| {
            osv.mock("POST", "/")
                .match_body(mockito::Matcher::JsonString(format!(
                    r#"{{"commit":"{}"}}"#,
                    commit
                )))
                .with_status(200)
                .with_body(body)
        };
        let _vuln = advisory(
            sha('1'),
            r#"{"vulns":[{"id":"GHSA-dos","summary":"Denial of service"}]}"#,
        )
        .create_async()
        .await;
        let _mal = advisory(sha('2'), r#"{"vulns":[{"id":"MAL-2025-1"}]}"#)
            .create_async()
            .await;
        let _clean = advisory(sha('3'), r#"{"vulns":[]}"#).create_async().await;

        let dir = tempdir().unwrap();
        let _guard = TestCwdGuard::new(dir.path());
        fs::write(".pinner.toml", "yes = true\n").unwrap();
        let f = dir.path().join("f.yml");
        fs::write(
            &f,
            format!(
                "steps:\n  - uses: vuln/a@{}\n  - uses: mal/b@{}\n  - uses: clean/c@{}\n  - uses: listed/d@{}\n",
                sha('1'),
                sha('2'),
                sha('3'),
                sha('4')
            ),
        )
        .unwrap();

        let pipeline = || {
            let mut remote = MockRemoteProvider::new();
            remote
                .expect_get_latest_release()
                .returning(|_, _| Err(PinnerError::Api("no releases".into())));
            let resolver = Resolver::new(
                Arc::new(remote),
                Arc::new(MockRegistryProvider::new()),
                Arc::new(resolver::OsvClient::new(
                    None,
                    false,
                    Duration::from_secs(0),
                )),
                UpgradeStrategy::Latest,
                4,
            );
            let formatter = Formatter::new(
                crate::cli::OutputFormat::Text,
                true,
                vec![],
                vec![format!("listed/d@{}", sha('4'))],
                true,
            );
            let ui = Arc::new(crate::patcher::ui::TestUi { response: true });
            Pipeline::new(
                Scanner::new(vec![]),
                resolver,
                Patcher::new(formatter, ui, false),
            )
        };

        let result = pipeline()
            .verify(std::slice::from_ref(&f), true, false)
            .await
            .unwrap();
        let names = |v: Vec<String>| {
            let mut v = v;
            v.sort();
            v
        };
        assert_eq!(
            names(
                result
                    .vulnerable
                    .iter()
                    .map(|d| d.action.to_string())
                    .collect()
            ),
            vec!["vuln/a"]
        );
        assert_eq!(result.vulnerable[0].advisories, vec!["GHSA-dos"]);
        assert_eq!(
            names(
                result
                    .compromised
                    .iter()
                    .map(|d| d.action.to_string())
                    .collect()
            ),
            vec!["listed/d", "mal/b"]
        );

        let err = pipeline()
            .scan(std::slice::from_ref(&f), true)
            .await
            .unwrap_err();
        assert!(matches!(err, PinnerError::VerificationFailed(_)), "{err}");
        let config: crate::config::Config =
            toml::from_str(&fs::read_to_string(".pinner.toml").unwrap()).unwrap();
        let refs = |l: Option<Vec<crate::config::SecurityEntry>>| {
            names(
                l.unwrap_or_default()
                    .into_iter()
                    .map(|e| e.reference)
                    .collect(),
            )
        };
        // Only the clean commit is vetted; the OSV-compromised one is blacklisted; the
        // vulnerable one is left for review; the configured one is not re-added.
        assert_eq!(refs(config.vetted), vec![format!("clean/c@{}", sha('3'))]);
        assert_eq!(
            refs(config.compromised),
            vec![format!("mal/b@{}", sha('2'))]
        );

        std::env::remove_var("PINNER_OSV_URL");
    }
}
