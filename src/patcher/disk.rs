use crate::core::UpdateResult;
use crate::error::PinnerError;
use crate::patcher::formatter::Formatter;
use crate::patcher::mutator::apply_update_at;
use crate::patcher::ui::UserInterface;
use colored::Colorize;
use std::collections::HashMap;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// The `Patcher` coordinates the application of updates to the file system.
///
/// It handles patch calculation, user confirmation (via `UserInterface`), and
/// writing the modified content back to disk.
pub struct Patcher {
    /// Formatter for diffs and results.
    pub formatter: Formatter,
    /// Interface for interacting with the user.
    pub ui: Arc<dyn UserInterface>,
    /// If true, no changes will be written to disk.
    pub dry_run: bool,
}

/// Represents a set of changes to be applied to a single file.
pub struct FilePatch {
    /// Path to the file.
    pub path: PathBuf,
    /// Content of the file as scanned, before any changes. Used for dry-run diffs
    /// and to detect files modified on disk since the scan.
    pub original_content: Option<String>,
    /// Content of the file after all changes are applied.
    pub new_content: String,
    /// A list of individual string replacements (old, new).
    pub changes: Vec<(String, String)>,
    /// The update results that were applied.
    pub results: Vec<UpdateResult>,
}

impl Patcher {
    /// Creates a new `Patcher`.
    pub fn new(formatter: Formatter, ui: Arc<dyn UserInterface>, dry_run: bool) -> Self {
        Self {
            formatter,
            ui,
            dry_run,
        }
    }

    /// Calculates patches for each file based on update results.
    ///
    /// This is a pure computation without I/O or UI side effects.
    /// Crucially, it sorts updates by their start offset in reverse order.
    /// This ensures that applying an update (which might change the string length)
    /// does not invalidate the byte offsets of subsequent updates in the same file.
    /// Updates overlapping one already applied (e.g. duplicates) are skipped, and the
    /// patches are returned sorted by path.
    // PERF: By taking ownership of `file_contents`, we can `remove` strings instead of cloning them,
    // avoiding massive heap allocations for large file contents.
    pub fn calculate_patches(
        &self,
        results: Vec<UpdateResult>,
        mut file_contents: HashMap<PathBuf, String>,
    ) -> Result<Vec<FilePatch>, PinnerError> {
        // Group results by file path.
        let mut file_results: HashMap<PathBuf, Vec<UpdateResult>> = HashMap::new();
        for res in results {
            file_results
                .entry(res.task.path.clone())
                .or_default()
                .push(res);
        }

        let mut patches = Vec::new();

        for (path, mut updates) in file_results {
            let mut content = file_contents.remove(&path).ok_or_else(|| {
                PinnerError::Io(std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    format!("Content for file {} not found", path.display()),
                ))
            })?;

            let original_content = Some(content.clone());

            let mut changes = Vec::new();
            let mut applied_results = Vec::new();

            // Sort in reverse order of start byte to keep offsets valid during mutation.
            updates.sort_by_key(|a| std::cmp::Reverse(a.task.start));

            // Start of the range the last update replaced (which may include a version
            // comment on the line above); an update reaching past it overlaps it.
            let mut applied_start = usize::MAX;
            for res in updates {
                if res.task.end > applied_start {
                    tracing::warn!(
                        "Skipping overlapping update for {} at {}:{}",
                        res.action,
                        path.display(),
                        res.task.line
                    );
                    continue;
                }
                if let Some((start, old, new)) = apply_update_at(&mut content, &res)? {
                    applied_start = start;
                    changes.push((old, new));
                    applied_results.push(res);
                }
            }

            if !changes.is_empty() {
                patches.push(FilePatch {
                    path,
                    original_content,
                    new_content: content,
                    changes,
                    results: applied_results,
                });
            }
        }

        // Present files in a stable order regardless of map iteration order.
        patches.sort_by(|a, b| a.path.cmp(&b.path));
        Ok(patches)
    }

    /// Applies calculated patches to the file system.
    ///
    /// Depending on configuration, it may:
    /// - Print diffs to the console.
    /// - Prompt the user for confirmation.
    /// - Write changes to disk (unless `dry_run` is true).
    pub async fn apply_patches(&self, patches: Vec<FilePatch>) -> Result<(), PinnerError> {
        let mut all_results = Vec::new();
        let interactive =
            !self.formatter.quiet && self.formatter.format == crate::cli::OutputFormat::Text;

        // Quiet mode and machine-readable formats cannot show the diff or a prompt,
        // so they only write when confirmation was given up front.
        if !interactive && !self.dry_run && !patches.is_empty() && !self.ui.auto_confirm() {
            return Err(PinnerError::Prompt(
                "changes cannot be confirmed interactively with --quiet or a non-text --format"
                    .to_string(),
            ));
        }

        // Write failures are collected so the remaining files are still processed and
        // the summary of what was written is still printed.
        let mut write_errors: Vec<String> = Vec::new();

        for patch in patches {
            if interactive {
                println!(
                    "\n{} {}",
                    "File:".bold(),
                    patch.path.display().to_string().cyan()
                );
            }

            if self.dry_run {
                if interactive {
                    print!(
                        "{}",
                        self.formatter.format_diff(
                            patch.original_content.as_deref().unwrap_or_default(),
                            &patch.new_content,
                            &patch.results
                        )
                    );
                }
                // In dry-run, we still want to report the "would-be" results.
                all_results.extend(patch.results);
                continue;
            }

            if interactive {
                for (i, (old, new)) in patch.changes.iter().enumerate() {
                    let res = &patch.results[i];
                    let status = self
                        .formatter
                        .check_hash_security(&res.action.to_string(), &res.new_sha.to_string());
                    print!("{}", self.formatter.format_inline_diff(old, new, status));
                }
                if !self.ui.confirm_patch(&patch.path)? {
                    self.ui.report_skipped(&patch.path);
                    continue;
                }
            }

            match write_patch(&patch) {
                Ok(true) => {
                    if interactive {
                        self.ui.report_success(&patch.path);
                    }
                    all_results.extend(patch.results);
                }
                Ok(false) => {
                    tracing::warn!(
                        "Skipping {}: it changed on disk while pinner was running; run pinner again",
                        patch.path.display()
                    );
                    if interactive {
                        self.ui.report_skipped(&patch.path);
                    }
                }
                Err(e) => write_errors.push(format!("{}: {}", patch.path.display(), e)),
            }
        }

        self.formatter.print_results(&all_results)?;

        if write_errors.is_empty() {
            Ok(())
        } else {
            Err(PinnerError::Io(std::io::Error::other(format!(
                "failed to write {} file(s): {}",
                write_errors.len(),
                write_errors.join("; ")
            ))))
        }
    }

    /// High-level entry point to calculate and apply changes in one go.
    pub async fn apply_changes(
        &self,
        results: Vec<UpdateResult>,
        file_contents: HashMap<PathBuf, String>,
    ) -> Result<(), PinnerError> {
        let patches = self.calculate_patches(results, file_contents)?;
        self.apply_patches(patches).await
    }
}

/// Writes a patch unless the file changed on disk since it was scanned (e.g. it was
/// edited, or a `git checkout` ran, while pinner was resolving). Returns `Ok(false)`
/// when the file was left alone for that reason.
fn write_patch(patch: &FilePatch) -> Result<bool, PinnerError> {
    if let Some(original) = &patch.original_content {
        if fs::read_to_string(&patch.path)? != *original {
            return Ok(false);
        }
    }
    write_atomic(&patch.path, &patch.new_content)?;
    Ok(true)
}

/// Replaces the contents of `path` atomically.
///
/// The new content is written to a temporary file in the same directory and then
/// renamed over the original, so an interrupted run never leaves a half-written
/// workflow behind. The original permissions are kept, and symlinks are followed so
/// the link itself is not replaced by a regular file.
pub fn write_atomic(path: &Path, content: &str) -> Result<(), PinnerError> {
    let target = if fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_symlink()) {
        fs::canonicalize(path)?
    } else {
        path.to_path_buf()
    };
    let dir = match target.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };

    let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
    tmp.write_all(content.as_bytes())?;
    if let Ok(meta) = fs::metadata(&target) {
        tmp.as_file().set_permissions(meta.permissions())?;
    }
    tmp.as_file().sync_all()?;
    tmp.persist(&target).map_err(|e| PinnerError::Io(e.error))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::OutputFormat;
    use crate::core::{CiProvider, DependencyRef, UpdateTask};
    use crate::patcher::ui::TestUi;

    #[test]
    fn test_calculate_patches() {
        let formatter = Formatter::new(OutputFormat::Text, false, vec![], vec![], true);
        let ui = Arc::new(TestUi { response: true });
        let patcher = Patcher::new(formatter, ui, false);

        let path = PathBuf::from("ci.yml");
        let content = "uses: actions/checkout@v3".to_string();
        let mut file_contents = HashMap::new();
        file_contents.insert(path.clone(), content.clone());

        let task = UpdateTask {
            path: path.clone(),
            start: 6,
            end: 25,
            line: 1,
            column: 7,
            action: "actions/checkout".into(),
            current_tag: Some("v3".to_string()),
            comment: None,
            preceding_comments: None,
            image_tag: None,
            key: "uses".to_string(),
            provider: CiProvider::GitHub,
        };

        let result = UpdateResult {
            task,
            action: "actions/checkout".into(),
            path: path.clone(),
            old_tag: Some("v3".to_string()),
            new_sha: DependencyRef::GitSha("hashv3".to_string()),
            new_tag: Some("v3".to_string()),
        };

        let patches = patcher
            .calculate_patches(vec![result], file_contents)
            .unwrap();
        assert_eq!(patches.len(), 1);
        assert_eq!(patches[0].path, path);
        assert!(patches[0]
            .new_content
            .contains("actions/checkout@hashv3 # v3"));
    }

    fn checkout_update(path: &Path) -> UpdateResult {
        UpdateResult {
            task: UpdateTask {
                path: path.to_path_buf(),
                start: 6,
                end: 25,
                line: 1,
                column: 7,
                action: "actions/checkout".into(),
                current_tag: Some("v3".to_string()),
                comment: None,
                preceding_comments: None,
                image_tag: None,
                key: "uses".to_string(),
                provider: CiProvider::GitHub,
            },
            action: "actions/checkout".into(),
            path: path.to_path_buf(),
            old_tag: Some("v3".to_string()),
            new_sha: DependencyRef::GitSha("hashv3".to_string()),
            new_tag: Some("v3".to_string()),
        }
    }

    #[tokio::test]
    async fn test_apply_patches_unattended_requires_yes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ci.yml");
        let content = "uses: actions/checkout@v3".to_string();
        fs::write(&path, &content).unwrap();

        for (format, quiet) in [(OutputFormat::Json, false), (OutputFormat::Text, true)] {
            let formatter = Formatter::new(format.clone(), quiet, vec![], vec![], true);
            // `response: false` means no up-front confirmation (no --yes).
            let patcher = Patcher::new(formatter, Arc::new(TestUi { response: false }), false);
            let contents = HashMap::from([(path.clone(), content.clone())]);
            let err = patcher
                .apply_changes(vec![checkout_update(&path)], contents)
                .await
                .unwrap_err();
            assert!(matches!(err, PinnerError::Prompt(_)), "{err}");
            assert_eq!(fs::read_to_string(&path).unwrap(), content);
        }

        // With --yes the same run writes the file.
        let formatter = Formatter::new(OutputFormat::Json, false, vec![], vec![], true);
        let patcher = Patcher::new(formatter, Arc::new(TestUi { response: true }), false);
        let contents = HashMap::from([(path.clone(), content.clone())]);
        patcher
            .apply_changes(vec![checkout_update(&path)], contents)
            .await
            .unwrap();
        assert!(fs::read_to_string(&path).unwrap().contains("@hashv3 # v3"));
    }

    #[tokio::test]
    async fn test_apply_patches_skips_files_changed_since_scan() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ci.yml");
        let scanned = "uses: actions/checkout@v3".to_string();
        // The file is edited after the scan but before the write.
        let edited = "uses: actions/checkout@v3 # edited meanwhile\n".to_string();
        fs::write(&path, &edited).unwrap();

        let formatter = Formatter::new(OutputFormat::Json, false, vec![], vec![], true);
        let patcher = Patcher::new(formatter, Arc::new(TestUi { response: true }), false);
        let contents = HashMap::from([(path.clone(), scanned)]);
        patcher
            .apply_changes(vec![checkout_update(&path)], contents)
            .await
            .unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), edited);
    }

    #[test]
    fn test_calculate_patches_multiple_updates() {
        let formatter = Formatter::new(OutputFormat::Text, false, vec![], vec![], true);
        let ui = Arc::new(TestUi { response: true });
        let patcher = Patcher::new(formatter, ui, false);

        let path = PathBuf::from("ci.yml");
        // Two dependencies on two lines
        let content = "uses: a/b@v1\nuses: c/d@v2".to_string();
        let mut file_contents = HashMap::new();
        file_contents.insert(path.clone(), content.clone());

        let res1 = UpdateResult {
            task: UpdateTask {
                path: path.clone(),
                start: 6,
                end: 12,
                action: "a/b".into(),
                current_tag: Some("v1".to_string()),
                key: "uses".to_string(),
                ..Default::default()
            },
            action: "a/b".into(),
            path: path.clone(),
            old_tag: Some("v1".to_string()),
            new_sha: DependencyRef::GitSha("sha1".to_string()),
            new_tag: Some("v1".to_string()),
        };

        let res2 = UpdateResult {
            task: UpdateTask {
                path: path.clone(),
                start: 19,
                end: 25,
                action: "c/d".into(),
                current_tag: Some("v2".to_string()),
                key: "uses".to_string(),
                ..Default::default()
            },
            action: "c/d".into(),
            path: path.clone(),
            old_tag: Some("v2".to_string()),
            new_sha: DependencyRef::GitSha("sha2".to_string()),
            new_tag: Some("v2".to_string()),
        };

        let patches = patcher
            .calculate_patches(vec![res1, res2], file_contents)
            .unwrap();
        assert_eq!(patches.len(), 1);
        assert!(patches[0].new_content.contains("a/b@sha1 # v1"));
        assert!(patches[0].new_content.contains("c/d@sha2 # v2"));
    }

    #[test]
    fn test_calculate_patches_skips_overlapping_updates() {
        let formatter = Formatter::new(OutputFormat::Text, false, vec![], vec![], true);
        let ui = Arc::new(TestUi { response: true });
        let patcher = Patcher::new(formatter, ui, false);

        let path = PathBuf::from("ci.yml");
        let mut file_contents = HashMap::new();
        file_contents.insert(path.clone(), "uses: a/b@v1\n".to_string());

        let res = UpdateResult {
            task: UpdateTask {
                path: path.clone(),
                start: 6,
                end: 12,
                action: "a/b".into(),
                current_tag: Some("v1".to_string()),
                key: "uses".to_string(),
                ..Default::default()
            },
            action: "a/b".into(),
            path: path.clone(),
            old_tag: Some("v1".to_string()),
            new_sha: DependencyRef::GitSha("sha1".to_string()),
            new_tag: Some("v1".to_string()),
        };

        let patches = patcher
            .calculate_patches(vec![res.clone(), res], file_contents)
            .unwrap();
        assert_eq!(patches.len(), 1);
        assert_eq!(patches[0].new_content, "uses: a/b@sha1 # v1\n");
        assert_eq!(patches[0].changes.len(), 1);
    }

    #[test]
    fn test_calculate_patches_sorted_by_path() {
        let formatter = Formatter::new(OutputFormat::Text, false, vec![], vec![], true);
        let ui = Arc::new(TestUi { response: true });
        let patcher = Patcher::new(formatter, ui, false);

        let mut file_contents = HashMap::new();
        let mut results = Vec::new();
        for name in ["c.yml", "a.yml", "b.yml"] {
            let path = PathBuf::from(name);
            file_contents.insert(path.clone(), "uses: a/b@v1".to_string());
            results.push(UpdateResult {
                task: UpdateTask {
                    path: path.clone(),
                    start: 6,
                    end: 12,
                    action: "a/b".into(),
                    current_tag: Some("v1".to_string()),
                    key: "uses".to_string(),
                    ..Default::default()
                },
                action: "a/b".into(),
                path,
                old_tag: Some("v1".to_string()),
                new_sha: DependencyRef::GitSha("sha1".to_string()),
                new_tag: Some("v1".to_string()),
            });
        }

        let patches = patcher.calculate_patches(results, file_contents).unwrap();
        let paths: Vec<_> = patches.iter().map(|p| p.path.to_str().unwrap()).collect();
        assert_eq!(paths, ["a.yml", "b.yml", "c.yml"]);
    }

    #[test]
    fn test_calculate_patches_file_not_found() {
        let formatter = Formatter::new(OutputFormat::Text, false, vec![], vec![], true);
        let ui = Arc::new(TestUi { response: true });
        let patcher = Patcher::new(formatter, ui, false);

        let path = PathBuf::from("notfound.yml");
        let file_contents = HashMap::new();

        let res = UpdateResult {
            task: UpdateTask {
                path: path.clone(),
                ..Default::default()
            },
            action: "a".into(),
            path: path.clone(),
            old_tag: None,
            new_sha: DependencyRef::GitSha("sha".to_string()),
            new_tag: None,
        };

        let err = patcher.calculate_patches(vec![res], file_contents);
        assert!(err.is_err());
    }

    #[tokio::test]
    async fn test_apply_patches_dry_run_text() {
        let formatter = Formatter::new(OutputFormat::Text, false, vec![], vec![], true);
        let ui = Arc::new(TestUi { response: true });
        let patcher = Patcher::new(formatter, ui, true);

        let patch = FilePatch {
            path: PathBuf::from("dummy.yml"),
            original_content: Some("uses: a/b@v1".to_string()),
            new_content: "uses: a/b@sha1 # v1".to_string(),
            changes: vec![(
                "uses: a/b@v1".to_string(),
                "uses: a/b@sha1 # v1".to_string(),
            )],
            results: vec![UpdateResult {
                task: UpdateTask {
                    path: PathBuf::from("dummy.yml"),
                    key: "uses".to_string(),
                    ..Default::default()
                },
                action: "a/b".into(),
                path: PathBuf::from("dummy.yml"),
                old_tag: Some("v1".to_string()),
                new_sha: DependencyRef::GitSha("sha1".to_string()),
                new_tag: Some("v1".to_string()),
            }],
        };

        let res = patcher.apply_patches(vec![patch]).await;
        assert!(res.is_ok());
    }

    #[tokio::test]
    async fn test_apply_patches_dry_run_non_text() {
        let formatter = Formatter::new(OutputFormat::Json, false, vec![], vec![], true);
        let ui = Arc::new(TestUi { response: true });
        let patcher = Patcher::new(formatter, ui, true);

        let patch = FilePatch {
            path: PathBuf::from("dummy.yml"),
            original_content: Some("uses: a/b@v1".to_string()),
            new_content: "uses: a/b@sha1 # v1".to_string(),
            changes: vec![(
                "uses: a/b@v1".to_string(),
                "uses: a/b@sha1 # v1".to_string(),
            )],
            results: vec![UpdateResult {
                task: UpdateTask {
                    path: PathBuf::from("dummy.yml"),
                    key: "uses".to_string(),
                    ..Default::default()
                },
                action: "a/b".into(),
                path: PathBuf::from("dummy.yml"),
                old_tag: Some("v1".to_string()),
                new_sha: DependencyRef::GitSha("sha1".to_string()),
                new_tag: Some("v1".to_string()),
            }],
        };

        let res = patcher.apply_patches(vec![patch]).await;
        assert!(res.is_ok());
    }

    #[tokio::test]
    async fn test_apply_patches_user_skipped() {
        let formatter = Formatter::new(OutputFormat::Text, false, vec![], vec![], true);
        let ui = Arc::new(TestUi { response: false });
        let patcher = Patcher::new(formatter, ui, false);

        let patch = FilePatch {
            path: PathBuf::from("dummy.yml"),
            original_content: Some("uses: a/b@v1".to_string()),
            new_content: "uses: a/b@sha1 # v1".to_string(),
            changes: vec![(
                "uses: a/b@v1".to_string(),
                "uses: a/b@sha1 # v1".to_string(),
            )],
            results: vec![UpdateResult {
                task: UpdateTask {
                    path: PathBuf::from("dummy.yml"),
                    key: "uses".to_string(),
                    ..Default::default()
                },
                action: "a/b".into(),
                path: PathBuf::from("dummy.yml"),
                old_tag: Some("v1".to_string()),
                new_sha: DependencyRef::GitSha("sha1".to_string()),
                new_tag: Some("v1".to_string()),
            }],
        };

        let res = patcher.apply_patches(vec![patch]).await;
        assert!(res.is_ok());
    }

    #[tokio::test]
    async fn test_apply_changes_success() {
        let formatter = Formatter::new(OutputFormat::Text, false, vec![], vec![], true);
        let ui = Arc::new(TestUi { response: true });
        let patcher = Patcher::new(formatter, ui, true);

        let path = PathBuf::from("dummy.yml");
        let content = "uses: a/b@v1".to_string();
        let mut file_contents = HashMap::new();
        file_contents.insert(path.clone(), content.clone());

        let result = UpdateResult {
            task: UpdateTask {
                path: path.clone(),
                start: 6,
                end: 12,
                action: "a/b".into(),
                current_tag: Some("v1".to_string()),
                key: "uses".to_string(),
                ..Default::default()
            },
            action: "a/b".into(),
            path: path.clone(),
            old_tag: Some("v1".to_string()),
            new_sha: DependencyRef::GitSha("sha1".to_string()),
            new_tag: Some("v1".to_string()),
        };

        let res = patcher.apply_changes(vec![result], file_contents).await;
        assert!(res.is_ok());
    }

    #[tokio::test]
    async fn test_apply_changes_file_not_found() {
        let formatter = Formatter::new(OutputFormat::Text, false, vec![], vec![], true);
        let ui = Arc::new(TestUi { response: true });
        let patcher = Patcher::new(formatter, ui, true);

        let path = PathBuf::from("notfound.yml");
        let file_contents = HashMap::new();

        let result = UpdateResult {
            task: UpdateTask {
                path: path.clone(),
                ..Default::default()
            },
            action: "a".into(),
            path: path.clone(),
            old_tag: None,
            new_sha: DependencyRef::GitSha("sha".to_string()),
            new_tag: None,
        };

        let res = patcher.apply_changes(vec![result], file_contents).await;
        assert!(res.is_err());
    }

    #[test]
    fn test_write_atomic_replaces_content() {
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("ci.yml");
        fs::write(&f, "old").unwrap();

        write_atomic(&f, "new").unwrap();
        assert_eq!(fs::read_to_string(&f).unwrap(), "new");
        // No temporary files are left behind.
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn test_write_atomic_keeps_permissions_and_symlinks() {
        use std::os::unix::fs::{symlink, PermissionsExt};

        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real.yml");
        fs::write(&real, "old").unwrap();
        fs::set_permissions(&real, fs::Permissions::from_mode(0o640)).unwrap();
        let link = dir.path().join("link.yml");
        symlink(&real, &link).unwrap();

        write_atomic(&link, "new").unwrap();

        assert!(fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink());
        assert_eq!(fs::read_to_string(&real).unwrap(), "new");
        assert_eq!(
            fs::metadata(&real).unwrap().permissions().mode() & 0o777,
            0o640
        );
    }
}
