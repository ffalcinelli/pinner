//! Benchmarks of the offline pipeline stages: scanning (walk + parse) and patching.

use criterion::{criterion_group, criterion_main, Criterion};
use pinner::core::{DependencyRef, UpdateResult};
use pinner::patcher::{Formatter, Patcher};
use pinner::scanner::Scanner;
use std::fs;
use std::hint::black_box;
use std::path::Path;
use std::sync::Arc;
use tempfile::tempdir;

const FILES: usize = 50;
const USES_PER_FILE: usize = 20;

/// Writes `FILES` workflows with `USES_PER_FILE` steps each, mixing plain,
/// commented and flow-style references.
fn create_workflows(dir: &Path) {
    for i in 0..FILES {
        let mut content = String::from("jobs:\n  build:\n    steps:\n");
        for j in 0..USES_PER_FILE {
            match j % 3 {
                0 => content.push_str(&format!("      - uses: org/action-{j}@v{j}\n")),
                1 => content.push_str(&format!(
                    "      # step {j}\n      - uses: org/action-{j}@v{j} # note\n"
                )),
                _ => content.push_str(&format!("      - {{ uses: org/action-{j}@v{j} }}\n")),
            }
        }
        fs::write(dir.join(format!("wf_{i}.yml")), content).unwrap();
    }
}

fn bench_scan(c: &mut Criterion) {
    let dir = tempdir().unwrap();
    create_workflows(dir.path());
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let scanner = Scanner::new(vec!["org/action-1*".to_string()]);
    let paths = vec![dir.path().to_path_buf()];

    c.bench_function("scan 50 files", |b| {
        b.iter(|| {
            runtime
                .block_on(scanner.collect_tasks(black_box(&paths)))
                .unwrap()
        })
    });
}

fn bench_parse_single_file(c: &mut Criterion) {
    let dir = tempdir().unwrap();
    create_workflows(dir.path());
    let content = fs::read_to_string(dir.path().join("wf_0.yml")).unwrap();
    let path = Path::new(".github/workflows/wf_0.yml");
    let mut parser = tree_sitter::Parser::new();
    parser
        .set_language(&tree_sitter_yaml::LANGUAGE.into())
        .unwrap();

    c.bench_function("parse + find_tasks", |b| {
        b.iter(|| {
            let tree = parser.parse(black_box(&content), None).unwrap();
            pinner::scanner::find_tasks(path, tree.root_node(), content.as_bytes(), &[]).unwrap()
        })
    });
}

fn bench_calculate_patches(c: &mut Criterion) {
    let dir = tempdir().unwrap();
    create_workflows(dir.path());
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let (tasks, contents) = runtime
        .block_on(Scanner::new(vec![]).collect_tasks(&[dir.path().to_path_buf()]))
        .unwrap();
    let results: Vec<UpdateResult> = tasks
        .into_iter()
        .map(|task| UpdateResult {
            action: task.action.clone(),
            path: task.path.clone(),
            old_tag: task.current_tag.clone(),
            new_tag: task.current_tag.clone(),
            new_sha: DependencyRef::from("a".repeat(40)),
            task,
        })
        .collect();
    let formatter = Formatter::new(pinner::cli::OutputFormat::Text, true, vec![], vec![], false);
    let patcher = Patcher::new(
        formatter,
        Arc::new(pinner::patcher::ConsoleUi::new(true)),
        true,
    );

    c.bench_function("calculate_patches 1000 updates", |b| {
        b.iter(|| {
            patcher
                .calculate_patches(black_box(results.clone()), contents.clone())
                .unwrap()
        })
    });
}

criterion_group!(
    benches,
    bench_scan,
    bench_parse_single_file,
    bench_calculate_patches
);
criterion_main!(benches);
