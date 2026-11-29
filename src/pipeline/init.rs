use crate::error::PinnerError;
use colored::Colorize;
use std::fs;
use std::io::IsTerminal;
use std::path::{Path, PathBuf};

/// How `init` and `install-hook` may act.
#[derive(Debug, Clone, Copy, Default)]
pub struct SetupOptions {
    /// Answer prompts with their safe default (`--yes`): `init` starts with an empty
    /// vetted list, and `install-hook` may replace a hook it did not install.
    pub yes: bool,
    /// Print what would be written instead of writing it (`--dry-run`).
    pub dry_run: bool,
}

/// Marker identifying a hook written by pinner, so it can be updated safely.
const HOOK_MARKER: &str = "# Installed by pinner";

/// Initializes a new `.pinner.toml` configuration file with sensible defaults, using the specified selection for vetted Actions.
pub fn init_project_with_selection(selection: usize) -> Result<(), PinnerError> {
    init_project_internal(Some(selection), false)
}

/// Initializes a new `.pinner.toml` configuration file with sensible defaults.
pub fn init_project() -> Result<(), PinnerError> {
    init_project_with_options(SetupOptions::default())
}

/// Initializes `.pinner.toml`, prompting for the vetted list unless `options.yes`
/// is set (an empty list is used then: vetting should be a reviewed choice).
pub fn init_project_with_options(options: SetupOptions) -> Result<(), PinnerError> {
    let selection = options.yes.then_some(0);
    init_project_internal(selection, options.dry_run)
}

fn print_ci_detection(detected: &[&str]) {
    if !detected.is_empty() {
        println!(
            "{} Detected CI systems: {}",
            "✔".green().bold(),
            detected.join(", ").cyan()
        );
    } else {
        println!(
            "{} No CI systems detected, using defaults.",
            "⚠".yellow().bold()
        );
    }
}

fn generate_base_config() -> Vec<String> {
    vec![
        "# Pinner configuration file".to_string(),
        "# For full documentation, see: https://github.com/ffalcinelli/pinner".to_string(),
        "".to_string(),
        "# Automatically confirm all replacements".to_string(),
        "yes = false".to_string(),
        "".to_string(),
        "# Upgrade strategy: latest, major, minor, commit".to_string(),
        "upgrade_strategy = \"latest\"".to_string(),
        "".to_string(),
        "# Actions or images to ignore".to_string(),
        "ignore = []".to_string(),
        "".to_string(),
        "# Number of concurrent API requests".to_string(),
        "concurrency = 10".to_string(),
        "".to_string(),
    ]
}

fn get_selection(selection_opt: Option<usize>) -> Result<usize, PinnerError> {
    if let Some(s) = selection_opt {
        return Ok(s);
    }
    if !std::io::stdin().is_terminal() {
        return Err(PinnerError::Prompt(
            "cannot ask how to populate the vetted list without a terminal".to_string(),
        ));
    }
    let options = vec![
        "None (start empty)",
        "Default/GitHub (pre-populate with popular GitHub Actions)",
    ];
    dialoguer::Select::new()
        .with_prompt("Select a service to populate the vetted whitelist")
        .items(&options)
        .default(1)
        .interact()
        .map_err(|e| PinnerError::Prompt(e.to_string()))
}

fn generate_vetted_config(selection: usize) -> Vec<String> {
    let mut vetted_lines = Vec::new();
    if selection == 1 {
        vetted_lines.push("vetted = [".to_string());
        vetted_lines.push(
            "    \"actions/checkout@692973e3d937129bcbf40652eb9f2f61becf3332\", # v4.1.7"
                .to_string(),
        );
        vetted_lines.push(
            "    \"actions/setup-node@601291da96165b6a1d4b1fb337131252d6e2735d\", # v4.0.3"
                .to_string(),
        );
        vetted_lines.push(
            "    \"actions/setup-python@82c7e60c44059a00283f090ceb68f6854d17dcef\", # v5.1.0"
                .to_string(),
        );
        vetted_lines.push(
            "    \"actions/setup-go@cd9a547d6d5b9454b6754024774b752817bf0a26\", # v5.0.2"
                .to_string(),
        );
        vetted_lines.push(
            "    \"actions/cache@0c45773b623bea8c8e75f6c82b208c3cf94ea4f9\", # v4.0.2".to_string(),
        );
        vetted_lines.push(
            "    \"actions/upload-artifact@65462800fd760344b1a7b4382951275a0abb4808\", # v4.3.3"
                .to_string(),
        );
        vetted_lines.push(
            "    \"actions/download-artifact@65a9edc5881444af0b9093a5e628f2fe47ea3d2e\", # v4.1.7"
                .to_string(),
        );
        vetted_lines.push("]".to_string());
    } else {
        vetted_lines.push("vetted = [".to_string());
        vetted_lines.push("    # \"actions/checkout@692973e3d937129bcbf40652eb9f2f61becf3332\", # Example vetted action".to_string());
        vetted_lines.push("]".to_string());
    }
    vetted_lines
}

fn generate_security_config() -> Vec<String> {
    vec![
        "".to_string(),
        "# Compromised dependency hashes or references (Blacklist)".to_string(),
        "compromised = [".to_string(),
        "    # \"actions/checkout@badhash1234567890badhash1234567890bad\", # Example compromised action".to_string(),
        "]".to_string(),
        "".to_string(),
        "# Disable visual security feedback".to_string(),
        "no_security_feedback = false".to_string(),
    ]
}

fn detect_ci_systems() -> Vec<&'static str> {
    let mut detected = Vec::new();
    if std::path::Path::new(".github/workflows").exists() {
        detected.push("GitHub Actions");
    }
    if std::path::Path::new(".gitlab-ci.yml").exists() {
        detected.push("GitLab CI");
    }
    if std::path::Path::new("bitbucket-pipelines.yml").exists()
        || std::path::Path::new("bitbucket-pipelines.yaml").exists()
    {
        detected.push("Bitbucket Pipelines");
    }
    if std::path::Path::new(".forgejo/workflows").exists() {
        detected.push("Forgejo/Gitea");
    }
    if std::path::Path::new(".circleci/config.yml").exists() {
        detected.push("CircleCI");
    }
    detected
}

fn init_project_internal(selection_opt: Option<usize>, dry_run: bool) -> Result<(), PinnerError> {
    let mut config_lines = generate_base_config();

    let detected = detect_ci_systems();
    print_ci_detection(&detected);

    let config_path = std::path::PathBuf::from(".pinner.toml");
    if config_path.exists() {
        println!(
            "{} .pinner.toml already exists, skipping creation.",
            "ℹ".blue().bold()
        );
    } else {
        let selection = get_selection(selection_opt)?;

        let vetted_lines = generate_vetted_config(selection);

        config_lines
            .push("# Vetted (trusted) dependency hashes or references (Whitelist)".to_string());
        config_lines.extend(vetted_lines);
        config_lines.extend(generate_security_config());

        if dry_run {
            println!(
                "{} Would create .pinner.toml (dry run):\n\n{}",
                "ℹ".blue().bold(),
                config_lines.join("\n")
            );
            return Ok(());
        }

        let mut options = fs::OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&config_path)?;
        use std::io::Write;
        file.write_all(config_lines.join("\n").as_bytes())?;

        println!("{} Created .pinner.toml", "✔".green().bold());
    }

    Ok(())
}

/// Installs the pre-commit hook with default options.
pub fn install_git_hook() -> Result<(), PinnerError> {
    install_git_hook_with_options(SetupOptions::default())
}

/// Returns the directory git runs hooks from.
///
/// `git rev-parse --git-path hooks` honors `core.hooksPath` (husky, pre-commit) and
/// works in worktrees and submodules, where `.git` is a file. A plain `.git/hooks`
/// is used when git itself is unavailable.
fn hooks_dir() -> Result<PathBuf, PinnerError> {
    let output = std::process::Command::new("git")
        .args(["rev-parse", "--git-path", "hooks"])
        .output();
    if let Ok(out) = output {
        if out.status.success() {
            let path = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if !path.is_empty() {
                return Ok(PathBuf::from(path));
            }
        }
    }
    if Path::new(".git").is_dir() {
        return Ok(PathBuf::from(".git").join("hooks"));
    }
    Err(PinnerError::Config(
        "Not a git repository (no .git directory found)".into(),
    ))
}

/// Installs a pre-commit hook that runs `pinner verify`.
///
/// An existing hook that pinner did not install is never replaced without
/// `options.yes`, and `options.dry_run` only reports what would be written.
pub fn install_git_hook_with_options(options: SetupOptions) -> Result<(), PinnerError> {
    let hooks_dir = hooks_dir()?;
    let hook_path = hooks_dir.join("pre-commit");

    if let Ok(existing) = fs::read_to_string(&hook_path) {
        let ours = existing.contains(HOOK_MARKER) || existing.contains("# Pinner pre-commit hook");
        if !ours && !options.yes {
            return Err(PinnerError::Config(format!(
                "A pre-commit hook already exists at {}. Add `pinner verify` to it, or pass --yes to replace it",
                hook_path.display()
            )));
        }
    }

    // Not --quiet: when verification blocks a commit, the report says why.
    let hook_content = format!(
        "#!/bin/sh\n{}\n# Pinner pre-commit hook: Verify that all actions are pinned to a SHA.\nexec pinner verify\n",
        HOOK_MARKER
    );

    if options.dry_run {
        println!(
            "{} Would install the pre-commit hook at {} (dry run):\n\n{}",
            "ℹ".blue().bold(),
            hook_path.display().to_string().cyan(),
            hook_content
        );
        return Ok(());
    }

    fs::create_dir_all(&hooks_dir)?;
    let mut open = fs::OpenOptions::new();
    open.write(true).create(true).truncate(true);

    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        open.mode(0o755);
    }

    let mut file = open.open(&hook_path)?;
    use std::io::Write;
    file.write_all(hook_content.as_bytes())?;

    // `mode` only applies to new files; make a replaced hook executable too.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&hook_path, fs::Permissions::from_mode(0o755))?;
    }

    println!(
        "{} Git pre-commit hook installed successfully at {}",
        "✔".green().bold(),
        hook_path.display().to_string().cyan()
    );

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    #[serial_test::serial]
    fn test_init_project_with_selection_0() {
        let dir = tempdir().unwrap();
        let _guard = crate::TestCwdGuard::new(dir.path());

        // Create dummy CI paths to hit the detection branches
        fs::create_dir_all(".github/workflows").unwrap();
        fs::create_dir_all(".forgejo/workflows").unwrap();
        fs::write(".gitlab-ci.yml", "").unwrap();
        fs::write("bitbucket-pipelines.yml", "").unwrap();
        fs::create_dir_all(".circleci").unwrap();
        fs::write(".circleci/config.yml", "").unwrap();

        let res = init_project_with_selection(0);
        assert!(res.is_ok());

        // Config path should exist
        let config_path = std::path::PathBuf::from(".pinner.toml");
        assert!(config_path.exists());

        // Running it again should skip creation
        let res_again = init_project_with_selection(0);
        assert!(res_again.is_ok());
    }

    #[test]
    #[serial_test::serial]
    fn test_init_project_with_selection_1() {
        let dir = tempdir().unwrap();
        let _guard = crate::TestCwdGuard::new(dir.path());

        let res = init_project_with_selection(1);
        assert!(res.is_ok());

        let config_path = std::path::PathBuf::from(".pinner.toml");
        assert!(config_path.exists());
    }

    #[test]
    #[serial_test::serial]
    fn test_install_git_hook_no_git() {
        let dir = tempdir().unwrap();
        let _guard = crate::TestCwdGuard::new(dir.path());

        let res = install_git_hook();
        assert!(res.is_err());
    }

    #[test]
    #[serial_test::serial]
    fn test_install_git_hook_success() {
        let dir = tempdir().unwrap();
        let _guard = crate::TestCwdGuard::new(dir.path());

        fs::create_dir_all(".git/hooks").unwrap();
        let res = install_git_hook();
        assert!(res.is_ok());

        let hook_path = std::path::PathBuf::from(".git/hooks/pre-commit");
        assert!(hook_path.exists());
        let content = fs::read_to_string(&hook_path).unwrap();
        assert!(content.contains("pinner verify") && !content.contains("--quiet"));

        // Re-installing over pinner's own hook is fine.
        assert!(install_git_hook().is_ok());
    }

    #[test]
    #[serial_test::serial]
    fn test_install_git_hook_keeps_foreign_hook() {
        let dir = tempdir().unwrap();
        let _guard = crate::TestCwdGuard::new(dir.path());
        fs::create_dir_all(".git/hooks").unwrap();
        fs::write(".git/hooks/pre-commit", "#!/bin/sh\nnpm test\n").unwrap();

        let err = install_git_hook().unwrap_err();
        assert!(err.to_string().contains("--yes"), "{err}");
        assert_eq!(
            fs::read_to_string(".git/hooks/pre-commit").unwrap(),
            "#!/bin/sh\nnpm test\n"
        );

        // Dry run never writes, even with --yes.
        install_git_hook_with_options(SetupOptions {
            yes: true,
            dry_run: true,
        })
        .unwrap();
        assert!(fs::read_to_string(".git/hooks/pre-commit")
            .unwrap()
            .contains("npm test"));

        install_git_hook_with_options(SetupOptions {
            yes: true,
            dry_run: false,
        })
        .unwrap();
        assert!(fs::read_to_string(".git/hooks/pre-commit")
            .unwrap()
            .contains("pinner verify"));
    }

    #[test]
    #[serial_test::serial]
    fn test_install_git_hook_honors_hooks_path() {
        let dir = tempdir().unwrap();
        let _guard = crate::TestCwdGuard::new(dir.path());
        let git = |args: &[&str]| {
            assert!(std::process::Command::new("git")
                .args(args)
                .output()
                .unwrap()
                .status
                .success());
        };
        git(&["init", "-q"]);
        git(&["config", "core.hooksPath", ".husky"]);

        install_git_hook().unwrap();
        assert!(Path::new(".husky/pre-commit").exists());
        assert!(!Path::new(".git/hooks/pre-commit").exists());
    }

    #[test]
    #[serial_test::serial]
    fn test_init_project_yes_and_dry_run() {
        let dir = tempdir().unwrap();
        let _guard = crate::TestCwdGuard::new(dir.path());

        init_project_with_options(SetupOptions {
            yes: true,
            dry_run: true,
        })
        .unwrap();
        assert!(!Path::new(".pinner.toml").exists());

        init_project_with_options(SetupOptions {
            yes: true,
            dry_run: false,
        })
        .unwrap();
        let content = fs::read_to_string(".pinner.toml").unwrap();
        // --yes starts with an empty vetted list.
        assert!(!content.contains("\"actions/setup-node@"));
        toml::from_str::<crate::config::Config>(&content).unwrap();
    }
}
