//! # Pinner CLI
//!
//! The CLI wrapper for the `pinner` library.
use colored::Colorize;

use anyhow::Context;
use clap::{CommandFactory, Parser};
use pinner::{error::PinnerError, resolver::OciRegistryProvider, run_with_config, Cli};
use std::path::{Path, PathBuf};
use tracing_subscriber::{fmt, prelude::*, EnvFilter};

use std::process::ExitCode;

/// Exit status when `verify` finds dependencies that fail verification.
const EXIT_VERIFICATION_FAILED: u8 = 1;
/// Exit status for every other error (bad configuration, network or I/O failures),
/// so CI can tell "the workflows are not pinned" from "pinner could not run".
const EXIT_ERROR: u8 = 2;

#[tokio::main]
async fn main() -> ExitCode {
    let cli = Cli::parse();
    let config = match pinner::config::Config::load() {
        Ok(config) => config,
        Err(e) => {
            eprintln!("{} {}", "error:".red().bold(), e);
            eprintln!(
                "{} Fix the configuration file or PINNER_* environment variable named above.",
                "hint:".blue()
            );
            return ExitCode::from(EXIT_ERROR);
        }
    };
    let cli = config.clone().merge_with_cli(cli);
    let implicit_workflows = cli.workflows.is_empty();
    let quiet = cli.quiet;

    if let Err(e) = run_app(cli, config).await {
        let pinner_error = e.root_cause().downcast_ref::<PinnerError>();

        // Verification failures have already printed their report, except in quiet
        // mode, where a one-line reason still says why a commit or build was blocked.
        if let Some(PinnerError::VerificationFailed(_)) = pinner_error {
            if quiet {
                eprintln!("{} {}", "error:".red().bold(), e);
            }
            return ExitCode::from(EXIT_VERIFICATION_FAILED);
        }
        eprintln!("{} {:#}", "error:".red().bold(), e);
        if let Some(hint) = pinner_error.and_then(|pe| error_hint(pe, implicit_workflows)) {
            eprintln!("{} {}", "hint:".blue(), hint);
        }
        return ExitCode::from(EXIT_ERROR);
    }
    ExitCode::SUCCESS
}

/// Returns the hint to show for `err`. `implicit_workflows` is true when neither `-w`
/// nor `.pinner.toml` named the paths, so a missing path is pinner's own default.
fn error_hint(err: &PinnerError, implicit_workflows: bool) -> Option<&'static str> {
    match err {
        PinnerError::PathNotFound(_) if implicit_workflows => Some(
            "No CI configuration found. Run pinner from the repository root, or pass the files to process with `-w <path>`.",
        ),
        _ => err.hint(),
    }
}

pub async fn run_app(cli: Cli, config: pinner::config::Config) -> anyhow::Result<()> {
    if let pinner::Commands::GenerateCompletion { shell } = cli.command {
        let mut cmd = Cli::command();
        let shell = shell.or_else(detect_shell).context(
            "Could not detect current shell. Please specify it explicitly (e.g., bash, zsh, fish).",
        )?;
        clap_complete::generate(shell, &mut cmd, "pinner", &mut std::io::stdout());
        return Ok(());
    }

    // Initialize tracing (only if not already initialized by tests)
    let filter = if cli.quiet {
        EnvFilter::new("off")
    } else if cli.verbose {
        EnvFilter::new("debug")
    } else {
        EnvFilter::new("info")
    };

    tracing_subscriber::registry()
        .with(fmt::layer().with_writer(std::io::stderr))
        .with(filter)
        .try_init()
        .ok();

    let provider =
        pinner::resolver::UnifiedProvider::new(pinner::resolver::UnifiedProviderConfig {
            github_url: cli.github_url.clone(),
            github_token: cli.github_token.clone(),
            bitbucket_url: cli.bitbucket_url.clone(),
            bitbucket_token: cli.bitbucket_token.clone(),
            gitlab_url: cli.gitlab_url.clone(),
            gitlab_token: cli.gitlab_token.clone(),
            forgejo_url: cli.forgejo_url.clone(),
            forgejo_token: cli.forgejo_token.clone(),
            circleci_url: cli.circleci_url.clone(),
            circleci_token: cli.circleci_token.clone(),
        })?;
    let registry = OciRegistryProvider::new(cli.oci_username.clone(), cli.oci_password.clone())
        .with_credential_registry(cli.oci_registry.clone())
        .with_offline(cli.offline);

    // Determine the workflows directory to process
    let workflows_to_process = get_workflows(&cli.workflows);

    // Execute the requested command
    run_with_config(cli, &config, provider, registry, workflows_to_process).await?;

    Ok(())
}

pub fn get_workflows(cli_workflows: &[PathBuf]) -> Vec<PathBuf> {
    if !cli_workflows.is_empty() {
        return cli_workflows.to_vec();
    }

    let mut defaults: Vec<PathBuf> = pinner::DEFAULT_WORKFLOW_PATHS
        .iter()
        .filter_map(|&p| {
            let path = Path::new(p);
            if path.exists() {
                Some(path.to_path_buf())
            } else {
                None
            }
        })
        .collect();

    if defaults.contains(&PathBuf::from("bitbucket-pipelines.yml")) {
        defaults.retain(|p| p != Path::new("bitbucket-pipelines.yaml"));
    }

    if defaults.contains(&PathBuf::from("action.yml")) {
        defaults.retain(|p| p != Path::new("action.yaml"));
    }

    if defaults.is_empty() {
        vec![PathBuf::from(".github/workflows")]
    } else {
        defaults
    }
}

fn detect_shell() -> Option<clap_complete::Shell> {
    let shell_env = std::env::var("SHELL").ok()?;
    let shell_path = Path::new(&shell_env);
    let shell_name = shell_path.file_name()?.to_str()?;

    if shell_name.contains("bash") {
        Some(clap_complete::Shell::Bash)
    } else if shell_name.contains("zsh") {
        Some(clap_complete::Shell::Zsh)
    } else if shell_name.contains("fish") {
        Some(clap_complete::Shell::Fish)
    } else if shell_name.contains("elvish") {
        Some(clap_complete::Shell::Elvish)
    } else if shell_name.contains("powershell") || shell_name.contains("pwsh") {
        Some(clap_complete::Shell::PowerShell)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::tempdir;

    #[test]
    fn test_detect_shell() {
        let original_shell = std::env::var("SHELL");

        std::env::set_var("SHELL", "/bin/bash");
        assert_eq!(detect_shell(), Some(clap_complete::Shell::Bash));

        std::env::set_var("SHELL", "/usr/bin/zsh");
        assert_eq!(detect_shell(), Some(clap_complete::Shell::Zsh));

        std::env::set_var("SHELL", "/usr/local/bin/fish");
        assert_eq!(detect_shell(), Some(clap_complete::Shell::Fish));

        std::env::set_var("SHELL", "pwsh");
        assert_eq!(detect_shell(), Some(clap_complete::Shell::PowerShell));

        std::env::set_var("SHELL", "/usr/bin/elvish");
        assert_eq!(detect_shell(), Some(clap_complete::Shell::Elvish));

        std::env::set_var("SHELL", "/bin/unknown");
        assert_eq!(detect_shell(), None);

        if let Ok(val) = original_shell {
            std::env::set_var("SHELL", val);
        } else {
            std::env::remove_var("SHELL");
        }
    }

    #[test]
    fn test_error_hint_path_not_found() {
        let err = PinnerError::PathNotFound(".github/workflows".into());
        assert!(error_hint(&err, true)
            .unwrap()
            .contains("No CI configuration found"));
        // A path the user named gets the generic hint, even if it is a default path.
        assert_eq!(error_hint(&err, false), err.hint());
        assert_eq!(
            error_hint(&PinnerError::Config("".into()), true),
            PinnerError::Config("".into()).hint()
        );
    }

    #[test]
    fn test_get_workflows_cli_priority() {
        let cli_paths = vec![PathBuf::from("custom/path")];
        assert_eq!(get_workflows(&cli_paths), cli_paths);
    }

    #[test]
    #[serial_test::serial]
    fn test_get_workflows_discovery() {
        let dir = tempdir().unwrap();
        let _guard = pinner::TestCwdGuard::new(dir.path());

        // Initially should return default .github/workflows if nothing exists
        assert_eq!(get_workflows(&[]), vec![PathBuf::from(".github/workflows")]);

        // Create .gitlab-ci.yml
        fs::write(".gitlab-ci.yml", "").unwrap();
        assert_eq!(get_workflows(&[]), vec![PathBuf::from(".gitlab-ci.yml")]);

        // Create .github/workflows
        fs::create_dir_all(".github/workflows").unwrap();
        let res = get_workflows(&[]);
        assert!(res.contains(&PathBuf::from(".github/workflows")));
        assert!(res.contains(&PathBuf::from(".gitlab-ci.yml")));

        // Create bitbucket-pipelines.yml
        fs::write("bitbucket-pipelines.yml", "").unwrap();
        fs::write("bitbucket-pipelines.yaml", "").unwrap();
        let res = get_workflows(&[]);
        assert!(res.contains(&PathBuf::from("bitbucket-pipelines.yml")));
        // Should NOT contain .yaml if .yml exists
        assert!(!res.contains(&PathBuf::from("bitbucket-pipelines.yaml")));

        // Create action.yml and action.yaml
        fs::write("action.yml", "").unwrap();
        fs::write("action.yaml", "").unwrap();
        let res = get_workflows(&[]);
        assert!(res.contains(&PathBuf::from("action.yml")));
        assert!(!res.contains(&PathBuf::from("action.yaml")));

        // Create .github/actions
        fs::create_dir_all(".github/actions").unwrap();
        let res = get_workflows(&[]);
        assert!(res.contains(&PathBuf::from(".github/actions")));
    }

    #[tokio::test]
    async fn test_run_app_completion() {
        let cli = Cli::try_parse_from(["pinner", "generate-completion", "bash"]).unwrap();
        // This will print to stdout, but should cover the code path
        run_app(cli, Default::default()).await.unwrap();
    }

    #[tokio::test]
    async fn test_run_app_quiet() {
        let cli = Cli::try_parse_from(["pinner", "--quiet", "verify"]).unwrap();
        // This will fail if no workflows found, but that's okay for coverage
        let _ = run_app(cli, Default::default()).await;
    }

    #[tokio::test]
    async fn test_run_app_verbose() {
        let cli = Cli::try_parse_from(["pinner", "--verbose", "verify"]).unwrap();
        let _ = run_app(cli, Default::default()).await;
    }
}
