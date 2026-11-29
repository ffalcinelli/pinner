# Contributing to Pinner 🤝

Thank you for your interest in contributing to Pinner! We welcome all contributions, from bug reports and documentation improvements to new features and performance optimizations.

## Getting Started 🚀

1.  **Fork the repository** on GitHub.
2.  **Clone your fork** locally:
    ```bash
    git clone https://github.com/ffalcinelli/pinner.git
    cd pinner
    ```
3.  **Install dependencies**: Ensure you have Rust and Cargo installed (1.90+, the minimum supported version checked in CI).
4.  **Create a new branch** for your work:
    ```bash
    git checkout -b feature/my-new-feature
    ```

## Development Workflow 👩‍💻

### Building
```bash
cargo build
```

### Testing
We maintain high test coverage. Please ensure all tests pass and add new tests for any changes.
```bash
cargo test --all-targets --all-features --locked
```

The suite is hermetic: HTTP calls go to `mockito` servers, and CLI tests run in temporary directories with `PINNER_NO_GLOBAL_CONFIG=1`, so they never need network access or read your own configuration. Integration tests in `tests/` must be annotated with `#[serial_test::serial]`.

### Linting & Formatting
We follow standard Rust idioms and formatting. These are the same checks CI runs:
```bash
cargo clippy --all-targets --all-features -- -D warnings
cargo fmt -- --check
```

### Git Hooks
This project uses `cargo-husky` to run checks automatically.
- **Pre-commit**: Runs `cargo fmt`.
- **Pre-push**: Runs `cargo clippy` and `cargo audit`.

## Pull Request Guidelines 📝

1.  **Surgical Changes**: Keep your PRs focused on a single task.
2.  **Update Documentation**: If you add a new feature or flag, update the `README.md` and `CHANGELOG.md`.
3.  **Add Tests**: PRs without tests are unlikely to be merged.
4.  **Descriptive Commit Messages**: Follow standard commit message conventions.

## Architecture 🏗️

Pinner is a three-stage pipeline: **scanner** → **resolver** → **patcher**. See [`docs/llm/overview.md`](docs/llm/overview.md) for the full map.

- `src/main.rs`, `src/lib.rs`: CLI entry point and command dispatch (`run_with_config`).
- `src/cli.rs`, `src/config.rs`: `clap` arguments and `.pinner.toml` / global configuration loading.
- `src/core/`: Side-effect-free domain types (`UpdateTask`, `UpdateResult`, `DependencyRef`, …).
- `src/scanner/`: Directory walking (`walker.rs`) and tree-sitter YAML parsing (`parser.rs`).
- `src/resolver/`: Forge providers (GitHub, GitLab, Bitbucket, Forgejo, CircleCI, Azure), the OCI registry client, OSV, caching and routing.
- `src/patcher/`: Surgical byte-offset edits (`mutator.rs`), diffs and reports, atomic writes and prompts.
- `src/pipeline/`: Command orchestration (`pin`, `upgrade`, `verify`, `set`, `scan`, `init`, `install-hook`, `export-sbom`, `pr-create`).

## Questions? ❓

If you have any questions, feel free to open an issue or start a discussion in the repository.

---

Released under the [MIT License](LICENSE).
