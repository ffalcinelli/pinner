use crate::core::UpdateTask;
use crate::error::PinnerError;
use crate::scanner::parser::find_tasks_with;
use ignore::WalkBuilder;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::PathBuf;
use tree_sitter::Parser as TSParser;

thread_local! {
    static PARSER: std::cell::RefCell<TSParser> = std::cell::RefCell::new({
        let mut parser = TSParser::new();
        parser.set_language(&tree_sitter_yaml::LANGUAGE.into()).expect("Failed to load YAML grammar");
        parser
    });
}

/// The `Scanner` is responsible for finding all CI/CD workflow files in a given set of paths.
///
/// It handles recursive directory traversal, filtering for relevant file extensions (.yml, .yaml),
/// and applying ignore patterns. Parsing is performed concurrently using `rayon`.
pub struct Scanner {
    /// A list of patterns to ignore during scanning.
    pub ignore_list: Vec<String>,
}

impl Scanner {
    /// Creates a new `Scanner` with the given ignore list.
    pub fn new(ignore_list: Vec<String>) -> Self {
        Self { ignore_list }
    }

    /// Recursively collects all update tasks from the provided paths.
    ///
    /// This method:
    /// 1. Walks the file system for each path in `paths`.
    /// 2. Filters for YAML files while respecting the `ignore_list`.
    /// 3. Parses each file's AST and identifies dependencies concurrently.
    ///
    /// Returns a tuple containing the list of all tasks found and a map of file contents
    /// for later patching. Paths that could not be read are skipped with a warning;
    /// use [`Self::collect_tasks_reporting`] to learn which.
    pub async fn collect_tasks(
        &self,
        paths: &[PathBuf],
    ) -> Result<(Vec<UpdateTask>, HashMap<PathBuf, String>), PinnerError> {
        let (tasks, contents, _) = self.collect_tasks_reporting(paths).await?;
        Ok((tasks, contents))
    }

    /// Like [`Self::collect_tasks`], also returning a description of every path that
    /// was skipped because it could not be read (an unreadable directory, a broken
    /// symlink, a file that is not valid UTF-8). `verify` fails on these, since
    /// their dependencies were never checked.
    pub async fn collect_tasks_reporting(
        &self,
        paths: &[PathBuf],
    ) -> Result<(Vec<UpdateTask>, HashMap<PathBuf, String>, Vec<String>), PinnerError> {
        let mut skipped = Vec::new();
        let mut all_paths = Vec::new();
        // Canonical paths already queued, so overlapping inputs (e.g. a directory and a
        // file inside it, or `wf` and `./wf`) never yield the same file twice.
        let mut seen = HashSet::new();

        for path in paths {
            if !path.exists() {
                return Err(PinnerError::PathNotFound(path.display().to_string()));
            }

            // Walk the directory and collect paths to YAML files.
            // Sorted traversal keeps tasks, reports and diffs in a stable order.
            //
            // Hidden entries are included: CI configuration lives in `.github/`,
            // `.gitlab-ci.yml`, `.circleci/`, …, which the default hidden-file filter
            // would skip whenever a parent directory is passed (e.g. `-w .`).
            for entry in WalkBuilder::new(path)
                .hidden(false)
                .filter_entry(|e| e.file_name() != ".git")
                .sort_by_file_name(|a, b| a.cmp(b))
                .build()
            {
                // An unreadable directory or broken symlink is skipped, not fatal.
                let entry = match entry {
                    Ok(entry) => entry,
                    Err(e) => {
                        tracing::warn!("Skipping unreadable path: {}", e);
                        skipped.push(e.to_string());
                        continue;
                    }
                };
                let path = entry.path();
                if path.extension().is_some_and(|e| e == "yml" || e == "yaml") {
                    let canonical = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
                    if seen.insert(canonical) {
                        all_paths.push(path.to_path_buf());
                    }
                }
            }
        }

        // `ignore` lists dependencies (`actions/checkout`, `org/*`), never files.
        let ignore = crate::scanner::parser::IgnoreList::new(&self.ignore_list);

        // Perform parsing in a blocking task to avoid stalling the async executor.
        // We use rayon for data-parallelism across all identified files.
        let results = tokio::task::spawn_blocking(move || {
            use rayon::prelude::*;
            // `Err(String)` inside: the file was skipped, with the reason.
            type CollectResult =
                Result<Result<(Vec<UpdateTask>, (PathBuf, String)), String>, PinnerError>;
            let results: Vec<CollectResult> = all_paths
                .into_par_iter()
                .map(|path| {
                    // A single unreadable or non-UTF-8 file is reported and skipped
                    // instead of failing the whole scan.
                    let content = match fs::read_to_string(&path) {
                        Ok(content) => content,
                        Err(e) => {
                            tracing::warn!("Skipping {}: {}", path.display(), e);
                            return Ok(Err(format!("{}: {}", path.display(), e)));
                        }
                    };

                    // Use thread-local parsers to avoid repeated initialization and ensure thread safety.
                    let tree = PARSER
                        .with(|parser| {
                            let mut parser = parser.borrow_mut();
                            parser.reset();
                            parser.parse(&content, None)
                        })
                        .ok_or_else(|| {
                            PinnerError::Parse(format!("Failed to parse {}", path.display()))
                        })?;

                    let tasks =
                        find_tasks_with(&path, tree.root_node(), content.as_bytes(), &ignore)?;
                    Ok(Ok((tasks, (path, content))))
                })
                .collect();
            results
        })
        .await
        .unwrap_or_else(|e| vec![Err(PinnerError::Io(std::io::Error::other(e.to_string())))]);

        let mut final_tasks = Vec::new();
        let mut final_file_contents = HashMap::new();

        for res in results {
            match res? {
                Err(reason) => skipped.push(reason),
                // Only files with dependencies are kept for patching.
                Ok((tasks, _)) if tasks.is_empty() => {}
                Ok((tasks, (path, content))) => {
                    final_tasks.extend(tasks);
                    final_file_contents.insert(path, content);
                }
            }
        }

        Ok((final_tasks, final_file_contents, skipped))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[tokio::test]
    async fn test_scanner_collect_tasks() {
        let dir = tempdir().unwrap();
        let wf = dir.path().join("ci.yml");
        fs::write(&wf, "uses: actions/checkout@v3").unwrap();

        let scanner = Scanner::new(vec![]);
        let (tasks, contents) = scanner
            .collect_tasks(&[dir.path().to_path_buf()])
            .await
            .unwrap();

        assert_eq!(tasks.len(), 1);
        assert_eq!(tasks[0].action.0, "actions/checkout");
        assert!(contents.contains_key(&wf));
    }

    #[tokio::test]
    async fn test_scanner_finds_hidden_ci_dirs_under_explicit_root() {
        let dir = tempdir().unwrap();
        let wf_dir = dir.path().join(".github").join("workflows");
        fs::create_dir_all(&wf_dir).unwrap();
        fs::write(
            wf_dir.join("ci.yml"),
            "steps:\n  - uses: actions/checkout@v3\n",
        )
        .unwrap();
        fs::write(dir.path().join(".gitlab-ci.yml"), "image: alpine:3\n").unwrap();
        // Files inside .git are never scanned.
        fs::create_dir_all(dir.path().join(".git")).unwrap();
        fs::write(dir.path().join(".git").join("x.yml"), "image: busybox:1\n").unwrap();

        let scanner = Scanner::new(vec![]);
        let (tasks, _) = scanner
            .collect_tasks(&[dir.path().to_path_buf()])
            .await
            .unwrap();

        let mut names: Vec<_> = tasks.iter().map(|t| t.action.0.as_str()).collect();
        names.sort();
        assert_eq!(names, vec!["actions/checkout", "alpine"]);
    }

    #[tokio::test]
    async fn test_scanner_ignore() {
        let dir = tempdir().unwrap();
        let wf = dir.path().join("ci.yml");
        fs::write(&wf, "uses: actions/checkout@v3\nuses: ignore/me@v1").unwrap();

        let scanner = Scanner::new(vec!["ignore/me".to_string()]);
        let (tasks, _) = scanner
            .collect_tasks(&[dir.path().to_path_buf()])
            .await
            .unwrap();

        assert_eq!(tasks.len(), 1);
        assert_eq!(tasks[0].action.0, "actions/checkout");
    }

    #[tokio::test]
    async fn test_scanner_overlapping_paths_scanned_once() {
        let dir = tempdir().unwrap();
        let wf = dir.path().join("ci.yml");
        fs::write(&wf, "uses: actions/checkout@v3").unwrap();

        let scanner = Scanner::new(vec![]);
        let dotted = dir.path().join(".");
        let (tasks, contents) = scanner
            .collect_tasks(&[dir.path().to_path_buf(), wf.clone(), dotted])
            .await
            .unwrap();

        assert_eq!(tasks.len(), 1);
        assert_eq!(contents.len(), 1);
        assert!(contents.contains_key(&wf));
    }

    #[tokio::test]
    async fn test_scanner_sorted_order() {
        let dir = tempdir().unwrap();
        for name in ["c.yml", "a.yml", "b.yml"] {
            fs::write(dir.path().join(name), "uses: actions/checkout@v3").unwrap();
        }

        let scanner = Scanner::new(vec![]);
        let (tasks, _) = scanner
            .collect_tasks(&[dir.path().to_path_buf()])
            .await
            .unwrap();

        let names: Vec<_> = tasks
            .iter()
            .map(|t| t.path.file_name().unwrap().to_str().unwrap())
            .collect();
        assert_eq!(names, ["a.yml", "b.yml", "c.yml"]);
    }

    #[tokio::test]
    async fn test_scanner_path_not_found() {
        let scanner = Scanner::new(vec![]);
        let res = scanner
            .collect_tasks(&[PathBuf::from("/non/existent/path/999")])
            .await;
        assert!(res.is_err());
    }

    #[tokio::test]
    async fn test_scanner_recursive_traversal() {
        let dir = tempdir().unwrap();
        let subdir = dir.path().join("subdir");
        fs::create_dir(&subdir).unwrap();
        let wf1 = dir.path().join("wf1.yml");
        let wf2 = subdir.join("wf2.yaml");
        fs::write(&wf1, "uses: a/b@v1").unwrap();
        fs::write(&wf2, "uses: c/d@v2").unwrap();

        let scanner = Scanner::new(vec![]);
        let (tasks, contents) = scanner
            .collect_tasks(&[dir.path().to_path_buf()])
            .await
            .unwrap();

        assert_eq!(tasks.len(), 2);
        assert!(contents.contains_key(&wf1));
        assert!(contents.contains_key(&wf2));
    }

    #[tokio::test]
    async fn test_scanner_complex_ignore() {
        let dir = tempdir().unwrap();
        let wf1 = dir.path().join("keep.yml");
        let wf2 = dir.path().join("ignore.yml");
        fs::write(&wf1, "uses: a/b@v1").unwrap();
        fs::write(&wf2, "uses: c/d@v2").unwrap();

        // Ignore patterns name dependencies; they never exclude files or
        // directories (`actions/*` used to hide `.github/actions/*`).
        let scanner = Scanner::new(vec!["ignore.yml".to_string(), "c/*".to_string()]);
        let (tasks, contents) = scanner
            .collect_tasks(&[dir.path().to_path_buf()])
            .await
            .unwrap();
        assert_eq!(tasks.len(), 1);
        assert_eq!(tasks[0].action.0, "a/b");
        assert!(contents.contains_key(&wf1));
    }

    #[tokio::test]
    async fn test_scanner_ignore_does_not_hide_composite_actions() {
        let dir = tempdir().unwrap();
        let action_dir = dir.path().join(".github").join("actions").join("setup");
        fs::create_dir_all(&action_dir).unwrap();
        fs::write(
            action_dir.join("action.yml"),
            "runs:\n  steps:\n    - uses: org/tool@v1\n",
        )
        .unwrap();

        let scanner = Scanner::new(vec!["actions/*".to_string()]);
        let (tasks, _) = scanner
            .collect_tasks(&[dir.path().join(".github")])
            .await
            .unwrap();
        assert_eq!(tasks.len(), 1);
        assert_eq!(tasks[0].action.0, "org/tool");
    }

    #[tokio::test]
    async fn test_scanner_skips_unreadable_files() {
        let dir = tempdir().unwrap();
        fs::write(dir.path().join("good.yml"), "uses: a/b@v1").unwrap();
        // Not valid UTF-8: reported and skipped instead of failing the scan.
        fs::write(dir.path().join("bad.yml"), [0xff, 0xfe, 0x00]).unwrap();

        let scanner = Scanner::new(vec![]);
        let (tasks, _) = scanner
            .collect_tasks(&[dir.path().to_path_buf()])
            .await
            .unwrap();
        assert_eq!(tasks.len(), 1);
    }
}
