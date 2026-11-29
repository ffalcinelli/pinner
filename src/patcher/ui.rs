use colored::Colorize;
use dialoguer::Confirm;
use std::io::IsTerminal;
use std::path::Path;

/// Trait for user interactions during the patching process.
///
/// This abstraction allows for different interaction styles (e.g., interactive console,
/// non-interactive CI, or automated testing).
pub trait UserInterface: Send + Sync {
    /// Asks the user for confirmation before applying a patch to a file.
    ///
    /// Returns an error when no answer can be obtained (e.g. no terminal is
    /// attached), so a non-interactive run never silently skips every file.
    fn confirm_patch(&self, path: &Path) -> Result<bool, crate::error::PinnerError>;
    /// Returns true if patches may be applied without asking (`--yes`). Quiet
    /// mode and machine-readable formats cannot show a prompt, so they write
    /// changes only when this is true.
    fn auto_confirm(&self) -> bool;
    /// Reports success after updating a file.
    fn report_success(&self, path: &Path);
    /// Reports that a file was skipped (user declined confirmation).
    fn report_skipped(&self, path: &Path);
    /// Asks the user to pick items from a list (all preselected) and returns the
    /// indexes chosen. Errors when no answer can be obtained.
    fn select_items(
        &self,
        prompt: &str,
        items: &[String],
    ) -> Result<Vec<usize>, crate::error::PinnerError>;
    /// Interactively prompts the user to select which upgrades to apply.
    fn prompt_upgrade(
        &self,
        results: Vec<crate::core::UpdateResult>,
    ) -> Result<Vec<crate::core::UpdateResult>, crate::error::PinnerError>;
}

/// A [`UserInterface`] implementation for the console using `dialoguer`.
pub struct ConsoleUi {
    /// If true, automatically confirms all patches without prompting.
    pub yes: bool,
}

impl ConsoleUi {
    /// Creates a new `ConsoleUi`.
    pub fn new(yes: bool) -> Self {
        Self { yes }
    }
}

impl UserInterface for ConsoleUi {
    fn confirm_patch(&self, path: &Path) -> Result<bool, crate::error::PinnerError> {
        if self.yes {
            return Ok(true);
        }
        if !std::io::stdin().is_terminal() {
            return Err(crate::error::PinnerError::Prompt(format!(
                "cannot ask whether to apply changes to {} without a terminal",
                path.display()
            )));
        }

        Confirm::new()
            .with_prompt(format!(
                "{} {}?",
                "Apply changes to".bold(),
                path.display().to_string().cyan()
            ))
            .default(false)
            .interact()
            .map_err(|e| crate::error::PinnerError::Prompt(e.to_string()))
    }

    fn auto_confirm(&self) -> bool {
        self.yes
    }

    fn select_items(
        &self,
        prompt: &str,
        items: &[String],
    ) -> Result<Vec<usize>, crate::error::PinnerError> {
        if self.yes {
            return Ok((0..items.len()).collect());
        }
        if !std::io::stdin().is_terminal() {
            return Err(crate::error::PinnerError::Prompt(format!(
                "cannot ask \"{}\" without a terminal",
                prompt
            )));
        }
        dialoguer::MultiSelect::new()
            .with_prompt(prompt)
            .items(items)
            .defaults(&vec![true; items.len()])
            .interact()
            .map_err(|e| crate::error::PinnerError::Prompt(e.to_string()))
    }

    fn report_success(&self, _path: &Path) {
        println!("{}", "✔ Updated successfully".green());
    }

    fn report_skipped(&self, _path: &Path) {
        println!("{}", "✘ Skipped".yellow());
    }

    fn prompt_upgrade(
        &self,
        mut results: Vec<crate::core::UpdateResult>,
    ) -> Result<Vec<crate::core::UpdateResult>, crate::error::PinnerError> {
        if results.is_empty() {
            println!("{}", "✔ No upgrades found.".green().bold());
            return Ok(results);
        }

        // Keep only results that change the reference written in the file. Comparing
        // tags would hide orb upgrades (no tag), digest refreshes of the same tag and
        // `commit`-strategy upgrades, and would list pinned no-ops.
        results.retain(|r| r.task.current_tag.as_deref() != Some(r.new_sha.to_string().as_str()));

        if results.is_empty() {
            println!(
                "{}",
                "✔ All dependencies are already up to date.".green().bold()
            );
            return Ok(results);
        }

        let mut items = Vec::new();
        for r in &results {
            let old = r
                .task
                .logical_tag()
                .or_else(|| r.old_tag.clone())
                .unwrap_or_else(|| "latest".to_string());
            let new_sha = r.new_sha.to_string();
            let new = r.new_tag.as_deref().unwrap_or(&new_sha);
            items.push(format!(
                "{}@{} -> {} ({})",
                r.action.to_string().yellow(),
                old.magenta(),
                new.green(),
                r.path.display().to_string().cyan()
            ));
        }

        let chosen = dialoguer::MultiSelect::new()
            .with_prompt("Select dependencies to upgrade (Space to toggle, Enter to confirm)")
            .items(&items)
            .defaults(&vec![true; items.len()])
            .interact()
            .map_err(|e| crate::error::PinnerError::Prompt(e.to_string()))?;

        let mut final_results = Vec::new();
        for idx in chosen {
            final_results.push(results[idx].clone());
        }

        Ok(final_results)
    }
}

/// A [`UserInterface`] implementation for testing that always returns a fixed value.
#[cfg(test)]
pub struct TestUi {
    pub response: bool,
}

#[cfg(test)]
impl UserInterface for TestUi {
    fn confirm_patch(&self, _path: &Path) -> Result<bool, crate::error::PinnerError> {
        Ok(self.response)
    }

    fn auto_confirm(&self) -> bool {
        self.response
    }

    fn select_items(
        &self,
        _prompt: &str,
        items: &[String],
    ) -> Result<Vec<usize>, crate::error::PinnerError> {
        Ok(if self.response {
            (0..items.len()).collect()
        } else {
            Vec::new()
        })
    }

    fn report_success(&self, _path: &Path) {}
    fn report_skipped(&self, _path: &Path) {}
    fn prompt_upgrade(
        &self,
        results: Vec<crate::core::UpdateResult>,
    ) -> Result<Vec<crate::core::UpdateResult>, crate::error::PinnerError> {
        Ok(results)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::{DependencyName, DependencyRef, UpdateResult, UpdateTask};
    use std::path::PathBuf;

    #[test]
    fn test_console_ui_confirm_patch_yes() {
        let ui = ConsoleUi::new(true);
        assert!(ui.confirm_patch(Path::new("dummy.yaml")).unwrap());
        assert!(ui.auto_confirm());
        assert!(!ConsoleUi::new(false).auto_confirm());
    }

    #[test]
    fn test_console_ui_report_success() {
        let ui = ConsoleUi::new(true);
        ui.report_success(Path::new("dummy.yaml"));
    }

    #[test]
    fn test_console_ui_report_skipped() {
        let ui = ConsoleUi::new(true);
        ui.report_skipped(Path::new("dummy.yaml"));
    }

    #[test]
    fn test_console_ui_prompt_upgrade_empty() {
        let ui = ConsoleUi::new(true);
        let results = vec![];
        let res = ui.prompt_upgrade(results).unwrap();
        assert!(res.is_empty());
    }

    #[test]
    fn test_console_ui_prompt_upgrade_no_updates() {
        let ui = ConsoleUi::new(true);
        // Already pinned to the resolved commit: nothing to upgrade.
        let results = vec![UpdateResult {
            task: UpdateTask {
                current_tag: Some("hash1".to_string()),
                ..Default::default()
            },
            action: DependencyName::from("actions/checkout"),
            path: PathBuf::from("dummy.yaml"),
            old_tag: Some("hash1".to_string()),
            new_sha: DependencyRef::GitSha("hash1".to_string()),
            new_tag: Some("v3".to_string()),
        }];
        let res = ui.prompt_upgrade(results).unwrap();
        assert!(res.is_empty());
    }
}
