# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Security
- 🔒 **`--check-osv` finds hijacked and vulnerable actions**: Pinner asked OSV only about commits, but OSV lists GitHub Actions advisories by repository and version. Even the malicious `tj-actions/changed-files` commit of CVE-2025-30066 was reported as clean. `verify --check-osv` and `scan` now also look up the repository's advisories and match them against the version of the pinned commit, taken from its release tag or version comment. `verify` can therefore newly fail for actions with known advisories. If an advisory may apply but the version cannot be determined, the reference is reported as *unchecked* and fails; use an exact comment (`# v1.2.3`) or add the hash to `vetted`. The `owner/repo` names of your actions are now sent to OSV.

### Changed
- 🧾 **"Compromised" means malicious code**: Advisories are classified by CWE-506 or a `MAL-` ID. An ordinary injection bug whose description mentions a "malicious" file name is now *vulnerable*, and `scan` no longer adds it to `compromised`.
- 🛠️ **Dependency Bumps**: Upgraded `tree-sitter` to `0.27.3`, `toml` to `1.2.3`, `toml_edit` to `0.25.21`, `similar` to `3.3.0`, and refreshed transitive dependencies, which removes the unmaintained `pin-utils`. The minimum Rust version stays at 1.90.

### Added
- 🦊 **GitLab components**: `include: component:` references are verified, pinned to a commit SHA (`…/lint@<sha> # 1.10.0`) and upgraded. `~latest`, `1` and `1.2` resolve to the highest matching release. Components on a host other than the configured `--gitlab-url` are reported but not resolved. Files under `.gitlab/` are recognized as GitLab CI.

### Fixed
- 🦊 **GitLab includes that `verify` skipped silently**: `project:` without `ref`, `remote:` (also in the short form `include: 'https://…'`) without an `integrity` hash, and `component:` without a commit SHA are now reported as unpinned, so `verify` can newly fail. `pin` warns about the first two, which need a key added by hand.
- 🔏 **Images signed with cosign 3 are no longer reported as unsigned**: Cosign 3 stores signatures as OCI referrers instead of a `.sig` tag, so such images failed `verify --check-osv --strict`. All locations are now checked. The documentation no longer calls this "signature verification": pinner checks that a signature exists, not who made it.
- 🧾 **SBOM package URLs**: Images use valid `pkg:oci` URLs (digest as version, tag and registry as qualifiers), action subdirectories are subpaths, and GitLab, Codeberg and self-hosted repositories use `pkg:git` instead of `pkg:github`. Orbs, Azure tasks and remote files no longer get an invented URL. Repeated dependencies are listed once.
- 🎯 **Virtual machines and Dockerfiles are not container images**: `runs: { image: Dockerfile }` in Docker actions, CircleCI `machine: { image: … }` and AppVeyor `image: Visual Studio 2022` were reported as unpinned images that could never be pinned, so `verify` always failed.

## [0.0.22] - 2026-11-29

### Security
- 🔒 **OCI credentials stay with their registry**: `--oci-username`/`--oci-password` used to be sent to every registry named in the scanned files, so a pull request adding `image: evil.example/x:1` could collect them. They now go only to the new `--oci-registry` host (`PINNER_OCI_REGISTRY`, `oci_registry`; default Docker Hub). Token realms must use `https`.
- 🔒 **Repository config cannot redirect your tokens**: `github_url`, `gitlab_url`, `bitbucket_url`, `forgejo_url`, `circleci_url` and `oci_registry` are ignored, with a warning, when they come from the repository's own `.pinner.toml`/`.pinner.yaml`. Set them on the command line, through `PINNER_*_URL`, or in the global config.
- 🔒 **No script injection in the GitHub Action**: Action inputs are passed through the environment and a bash argument array instead of being pasted into the script.
- 🔒 **Pinning the action pins the binary**: The action installs the release matching the `Cargo.toml` of the pinned revision (override with the new `version` input) instead of the newest release.
- 🔒 **Verified downloads**: Releases publish SHA-256 checksums, and `install.sh`/`install.ps1` refuse an archive that does not match. `install.sh` runs inside a function, so a truncated `curl | sh` download executes nothing, and `install.ps1` no longer closes the calling shell on errors. Use `PINNER_SKIP_CHECKSUM=1` for releases published before checksums.
- 🔒 **Scanned values cannot rewrite API URLs**: Dependency names and refs containing `..`, `?`, `#`, `%`, `\` or whitespace are rejected before a request is made, so a ref such as `v1/../../other/repo/commits/main` cannot query another repository with your token. Paginated next links are followed only on the API's own host.

### Changed
- 🧾 **Vetting applies to hashes only**: A bare name in `vetted` (e.g. `actions/checkout`) vetted every hash of that dependency and skipped its OSV re-check. It is now ignored with a warning; use `name@hash`. A bare name in `compromised` still flags every hash. `alpine:3.20@sha256:…` entries now match tagged image references.
- 🚦 **Distinct exit codes**: `1` when dependencies fail verification, `2` when pinner could not run (configuration, path, network or I/O errors).
- ❓ **Checks that did not run fail `verify`**: With `--check-osv`, an OSV lookup that fails (and, with `--strict`, an image signature lookup) is reported as *unchecked* and fails verification, instead of leaving the dependency marked as pinned.
- 🔵 **Orbs**: An orb counts as pinned only at a full `X.Y.Z` version. `pin` resolves `@5`, `@5.1` and `@volatile` to the newest matching published version and keeps the constraint as a comment (`circleci/node@5.10.1 # 5`); `dev:` orbs are reported as unpinned. Offline, floating orbs are skipped with a warning. Pinning reads up to the newest 1000 published versions (previously 100), so old majors of busy orbs still resolve.
- 🟦 **Azure Pipelines tasks are reported, not rewritten**: Azure does not accept a commit SHA for `task:`. Previously every task was pinned to the SHA of the latest `azure-pipelines-tasks` release, which broke the pipeline. `template:` references are no longer scanned.
- 🧾 **Strict configuration**: Unknown keys in `.pinner.toml`/`.pinner.yaml` or `PINNER_*` variables are rejected, so a typo cannot silently disable a setting. New `--no-dry-run`, `--no-offline`, `verify --no-check-osv` and `verify --no-strict` flags override `true` values from the configuration.
- 🧰 **`init` and `install-hook` honor `--yes` and `--dry-run`**: `init --yes` starts with an empty vetted list.
- 🗂️ **More default paths**: `.gitea/workflows`, `azure-pipelines.yml` and `buildspec.yml` are processed when no `--workflows` are given.
- ⏱️ **Timeouts and retries**: Every request has a 30 s timeout (10 s to connect) and a `pinner/<version>` User-Agent. A rate-limited request makes at most three attempts (it could make twelve), and CircleCI rate limits stop the run like other providers.

### Fixed
- 🙈 **`-w .` scanned no CI files**: The walker skipped hidden entries whenever a parent directory was passed, so `.github/`, `.gitlab-ci.yml` and `.circleci/` were never checked and `verify` could pass with nothing verified. A YAML file that cannot be read now makes `verify` fail (it is listed as unchecked) instead of being silently left out.
- 🧩 **YAML that verify used to misread**: Flow-style entries (`- { uses: a/b@v1 }`) and quoted keys were invisible to `verify`. Mappings, block scalars, anchors and `!reference` tags were read as dependency strings. GitLab `image: { name: … }` was never pinned, and `needs: [{ project, ref }]` was rewritten as if it were an include. Pinning a flow-style entry now keeps its closing braces, and images sharing one flow-style line keep their tags inline (`postgres:14@sha256:…`).
- 🎯 **Fewer false dependencies**: `with: { image: … }` step inputs are not treated as dependencies. In files of unknown provider, generic keys (`ref`, `task`, `template`) are ignored.
- 🔁 **Forgejo pinning works**: It called an endpoint that does not exist (`/commits/{ref}`) and now uses `git/commits/{ref}`. The latest release uses `releases/latest`, and GitLab skips upcoming releases.
- 📄 **Tag lists are paginated**: Only the first page (10–30 tags) was read, so `upgrade --upgrade-strategy major|minor` could pick the wrong tag. GitHub, GitLab, Forgejo and Bitbucket now follow pagination (up to 10 pages). With `--no-cache`, tag lists are fetched fresh for every lookup.
- 🧪 **No more pre-release upgrades**: `major`/`minor` upgrades no longer move a stable version to a pre-release such as `1.3.0-rc.1`.
- 🚨 **Errors are no longer hidden**: Rate-limit, authentication and server errors from default-branch, tag-list and release lookups used to be turned into `main` or an empty list. Only a `404` falls back now.
- 🧭 **Routing**: Any action whose name merely contained `forgejo` was sent to Codeberg. Hosts now match as a prefix (`codeberg.org/…`), and the host is stripped before the API call. The hosts of the configured `--forgejo-url`, `--gitlab-url` and `--bitbucket-url` are recognized too, so `uses: https://git.example.com/org/act@v1` reaches a self-hosted instance. Bitbucket Data Center tag lists parse `displayId`, and branch lookups require an exact name (`main` no longer matches `maintenance`).
- ♾️ **`--concurrency 0` hung forever**: It is now rejected.
- 🛑 **No silent writes or skips**: With `--quiet` or a non-text `--format`, `pin`/`upgrade` wrote files without asking; they now require `--yes`. Without a terminal, a prompt used to answer "no" for every file and exit successfully; it now fails with a hint to pass `--yes`.
- 🧷 **Safer patching**: A file changed on disk while pinner was resolving is skipped instead of overwritten. A failed write no longer aborts the run, so the JSON summary is still printed. Quoted values stay quoted, and a `# 1` inside a `run: |` script is no longer mistaken for a version comment.
- 🪝 **`install-hook`** writes to the hooks directory git actually uses (`core.hooksPath`, worktrees, submodules), never replaces a hook it did not install without `--yes`, honors `--dry-run`, and runs `pinner verify` without `--quiet`, so a blocked commit says why.
- 🧹 **`--ignore` no longer hides files**: Patterns were also applied to the file walk, so `--ignore 'actions/*'` skipped every composite action in `.github/actions/`. They now only filter dependencies. A single unreadable or non-UTF-8 YAML file is skipped with a warning instead of failing the scan.
- 📝 **`scan` keeps your `.pinner.toml`**: It used to re-serialize the file, dropping comments and unknown keys. It now edits the arrays in place, honors `--dry-run` and `--quiet`, leaves `.pinner.yaml` projects alone, and exits with status `1` when compromised dependencies are found.
- 🔀 **`pr-create`** runs git in the repository containing the workflows, restores a detached HEAD, refuses to reset an existing branch, and prints the URL of the new Pull/Merge Request.
- ⬆️ **`upgrade -i`** lists orb upgrades, digest refreshes and `commit`-strategy upgrades, and no longer lists dependencies that would not change.
- ⚙️ **`PINNER_IGNORE=a,b` broke startup**: Comma-separated lists are now accepted in `ignore`/`workflows`.

## [0.0.21] - 2026-11-12

### Security
- 🔒 **`rustix` 1.1.6**: Upgraded from `1.1.4` to `1.1.6` to address unsoundness advisory [RUSTSEC-2026-0486](https://rustsec.org/advisories/RUSTSEC-2026-0486).

### Changed
- 🧹 **Clean up obsolete security advisories**: Removed `RUSTSEC-2023-0071` from `deny.toml` and `.cargo/audit.toml` since `rsa` is no longer a dependency.
- 🛠️ **Dependency Bumps**: Upgraded `tree-sitter` to `0.27.2` and updated CI dependencies.

## [0.0.20] - 2026-10-21

### Security
- 🔒 **`pr-create` commits only what pinner changed**: It used to stage every path in `git status`, so unrelated local edits and untracked files (such as `.env`) could be committed and force-pushed. It now refuses to run when tracked files have uncommitted changes, stages only tracked files, and pushes with `--force-with-lease`. Credentials embedded in the remote URL are no longer shown in error messages.
- 🔒 **`rustls` 0.23.46**: Addresses RUSTSEC-2026-0346 through RUSTSEC-2026-0349.

### Changed
- ✋ **`set` validates its input**: The hash must be a full 40-character commit SHA or a `sha256:` image digest; anything else used to be written into the workflow as-is. Naming an action that does not occur in the scanned files is now an error instead of a silent success.
- 🦀 **Minimum supported Rust version is 1.90**: The declared 1.80 was out of date, since current dependencies need 1.90. CI now checks the build on the minimum version.
- 💡 **Clearer errors**: Error hints now name every place a token can be set (flag, environment variable, `.pinner.toml`). The "no CI configuration found" hint appears only when you did not name the paths yourself. A failed interactive prompt suggests `--yes`, and git failures are reported as fatal git errors.
- 📦 **Releases publish to crates.io automatically**: The release workflow publishes with crates.io trusted publishing (OIDC), so no long-lived registry token is stored.
- 🛠️ **Dependency Bumps**: Upgraded `tokio` to `1.53.3`, `tree-sitter` to `0.27.1`, `serde_json` to `1.0.154`, and updated CI actions and toolchains.

### Fixed
- 🩹 **Overlapping paths no longer corrupt files**: Passing a directory and a file inside it (`-w wf -w wf/ci.yml`), or two spellings of one directory, scanned the file twice and wrote mangled references such as `@<sha> # v3 # <sha> # v3`. Each file is now scanned once, and the patcher skips any update overlapping one it already applied.
- 🔢 **Stable output order**: Files are scanned and patched in path order, so diffs, prompts and `verify` reports are identical from run to run.
- ⏱️ **Rate limits**: GitHub secondary rate limits (a `403` that only says so in its body) are reported as rate limits instead of authentication failures. Permission `403`s are no longer retried. When the limit resets more than 15 seconds away, pinner reports the reset time at once instead of retrying in vain. A blank token (e.g. an unset CI secret) counts as no token.
- 🔀 **`pr-create` honours your configuration**: It reads tokens from `--github-token`/`--gitlab-token` and `.pinner.toml` as well as the environment. It uses `--gitlab-url` the same way as the rest of pinner (`/api/v4` is appended), so self-hosted GitLab works. GitHub Enterprise and self-hosted GitLab remotes are recognized from the configured API URL.
- 🧭 **Provider detection no longer matches inside unrelated names**: The CI provider was picked by searching the whole path for substrings such as `k8s` or `tekton`, so a file in a directory like `/tmp/.tmpAk8sZq/` was treated as a Kubernetes manifest and its `uses:` references were silently skipped. Patterns now match whole path components, or whole words within a component (`k8s-manifests/` and `buildspec-prod.yml` still match).

## [0.0.19] - 2026-10-10

### Fixed
- 📦 **Installer no longer hits GitHub API rate limits**: `install.sh` and `install.ps1` resolved the latest release through the unauthenticated GitHub REST API. On shared CI runners this often returned HTTP 403, so the GitHub Action failed with "Could not determine latest release version". The installers now follow the `releases/latest` redirect on github.com, and accept `PINNER_VERSION` to install a specific release.
- 📌 **The action installs with its own pinned script**: The GitHub Action downloaded `install.sh` from `main` even when the action itself was pinned to a commit. It now runs the `install.sh` that ships with the pinned action.

## [0.0.18] - 2026-10-09

### Added
- 💡 **Contextual Hints for Missing Paths**: Intercepts `PinnerError::PathNotFound` to provide actionable guidance when workflow directories are missing or default paths fail.

### Fixed
- 🔐 **Unsigned images are no longer "compromised"**: `verify --check-osv` reported every image without a cosign signature as a supply-chain attack, and `scan --yes` wrote them to the `compromised` list. They now get a new **unsigned** status: a warning by default, and a failure only with `--strict`. `scan` lists them separately and never writes them to either list.
- ⚙️ **Invalid configuration is an error**: An invalid `.pinner.toml`/`.pinner.yaml` or `PINNER_*` variable was silently replaced by defaults, which dropped the `vetted`/`compromised` lists so `verify` passed. Pinner now stops with an error naming the file. Invalid global files are skipped with a warning.
- ⚖️ **Local overrides now work**: A global `compromised` entry beat a local `vetted` override, contrary to the documented precedence.
- 🐳 **Registries using token challenges**: Anonymous pulls from GHCR, Quay, GCR and other registries failed with HTTP 401, so those images were silently skipped. Pinner now follows the standard `WWW-Authenticate: Bearer` challenge.
- 🧩 **Multi-platform digests**: Manifest requests accept OCI index and Docker manifest-list types first, so tags resolve to the digest that covers all platforms. Requests use `HEAD` (free under Docker Hub pull limits) with a `GET` fallback, and `docker.io/...` names resolve against the correct registry host.
- ⬆️ **Image upgrades**: `upgrade` never refreshed pinned images, because it re-resolved the digest instead of the tag from the version comment. Untagged images (`image: alpine`) are now pinned as `latest` instead of being flagged by `verify` while `pin` skipped them.
- 🏷️ **`name:tag@digest` references**: These are now parsed correctly and keep their inline tag when updated.
- 💬 **Comment handling**: Free-form comments such as `# mainly for X` or `# 3 retries` were mistaken for version comments and truncated, and a preceding `# v1 note` line lost its note. CRLF line endings are now preserved on patched lines.
- 🧪 **Templated values**: Values such as `${{ matrix.image }}` and `$CI_REGISTRY_IMAGE` are skipped instead of being reported as unpinned.
- 🗄️ **Cache isolation**: Disk cache entries are scoped by provider URL, so a GitHub Enterprise repository is never served a SHA cached from github.com.
- 📄 **Report escaping**: JUnit output is XML-escaped, GitHub annotations escape their values, and Markdown table cells escape `|`.
- 🛡️ **Scan safety**: A failed OSV or registry lookup is reported as a warning. Previously it counted as clean, so `scan --yes` vetted the reference.
- CircleCI `volatile` orbs are now reported as unpinned.
- 🔁 **`verify` and `scan` agree**: `verify --check-osv` reported any OSV advisory as a supply-chain attack, while `scan` separated malicious releases from ordinary CVEs, and `scan` ignored the configured `compromised` list (offering blacklisted commits for vetting). Both now share one OSV classifier, which also recognizes OSV `MAL-` advisories. `verify` has a new **vulnerable** status, and the JSON output has a `vulnerable` list. Advisory IDs appear in every report format. Vulnerable commits still fail `verify`, as before; vet them to accept them.
- 🌐 The OSV client now sends a user-agent and retries transient failures.

### Changed
- 💾 **Atomic writes**: Patched files are written to a temporary file and renamed into place, which preserves permissions and symlinks.
- ⚡ **Concurrent security checks**: `verify --check-osv` and `scan` run OSV/provenance lookups and upgrade-candidate resolution concurrently, deduplicated by reference.
- 🧱 **Internals**: Shared SHA/digest helpers in `core`. `verify` output moved to a new `patcher::report` module. Upgrade-candidate selection is deduplicated. Configuration is loaded once and passed to the new `run_with_config`.
- 🌍 **`PINNER_NO_GLOBAL_CONFIG`**: New variable that skips global configuration files. It replaces a test-only check based on the executable path.
- `vetted`/`compromised` entries accept `reference` as an alias of `ref`.
- 🛠️ **Dependency Bumps**: Upgraded `tokio` to `1.53.2`, `clap` to `4.6.7`, `thiserror` to `2.0.21`, `xxhash-rust` to `0.8.19`, and updated CI actions and toolchains.

## [0.0.17] - 2026-09-24

### Added
- 🏷️ **Tag Override for Set Command**: Added `--tag` (`-t`) option to `pinner set` to specify a custom tag comment (e.g., `--tag v4.0.0`) while setting commit SHA-1 hashes, preserving existing comments if omitted.
- ☸️ **Kubernetes & Composite Actions Support**: Added automatic scanning and pinning for Kubernetes manifests and composite GitHub Actions (`action.yml`, `action.yaml`).

### Performance
- ⚡ **Dry-Run Memory Optimization**: Avoided unnecessary file content cloning during dry-run executions when files are unmodified.

### Changed
- 🤖 **Consolidated AI Context**: Merged `GEMINI.md` and `JULES.md` into a single canonical `AGENTS.md` context document.
- 🎨 **Top-Level Error Diagnostics**: Formatted top-level CLI error outputs using alternate display formatting and stripped redundant wrapping from `PathNotFound` errors for cleaner diagnostics.
- 🛠️ **Dependency Bumps**: Upgraded `reqwest` to `0.13.5`, `dirs` to `7.0.0`, `toml` to `1.1.6`, `clap_complete` to `4.6.11`, and updated CI actions.

### Fixed
- 🛡️ **Hook Installation Security**: Resolved TOCTOU race vulnerability during git pre-commit hook file creation in `install-hook`.

## [0.0.16] - 2026-09-09

### Changed
- 🛠️ **Dependency Bumps**: Upgraded `tree-sitter` to `0.27.0`.
- 📖 **Documentation**: Added comparison guide between `pinner verify` GitHub Action and GitHub's built-in immutable action settings.

### Fixed
- 🚀 **Release Automation Safety**: Enforced pre-flight remote tracking verification, race-condition guards during test execution, and atomic pushes (`--atomic`) in `scripts/release.sh` to prevent branch desynchronization and orphan release tags.

## [0.0.15] - 2026-09-09

### Added
- ⌨️ **CLI Command Aliases**: Added ergonomic shorthand aliases for frequently used subcommands: `up` (`upgrade`), `check` (`verify`), `sbom` (`export-sbom`), and `pr` (`pr-create`).
- 💡 **Actionable Verification Hints**: Added styled, actionable hints when `verify` fails, guiding users toward running `pinner pin` or checking options with `pinner verify --help`.

### Performance
- ⚡ **Patcher Allocation & Clone Elimination**: Avoided expensive string cloning and heap allocations during patch calculation by transferring ownership of file contents and using `HashMap::remove`.
- ⚡ **Pipeline Scan Optimization**: Eliminated redundant struct clones in intermediate scan target collections and streamlined deduplication using `DependencyName`.
- ⚡ **Zero-Allocation Formatting**: Replaced intermediate heap allocations (`push_str(&format!(...))`) with direct in-place buffer writing (`write!` and `writeln!`) across pipeline reporting, config generation, rate-limit parsing, and `format_security_list`.

### Changed
- 🎨 **CLI Help Text & UX Polish**: Added comprehensive `about` and `long_about` descriptions to the root CLI command, standardized argument help text punctuation, and styled warning prefixes across the pipeline.
- 🛠️ **Dependency Bumps**: Upgraded `base64` to `0.23.1`, `similar` to `3.2.0`, `tree-sitter` to `0.26.13`, `moka` to `0.12.16`, `ignore` to `0.4.33`, `globset` to `0.4.20`, `toml` to `1.1.5`, and `futures` to `0.3.34`. Upgraded CI toolchain and `taiki-e/install-action` to `2.87.6`.

### Fixed
- 🛡️ **Secure Configuration File Permissions**: Prevented TOCTOU vulnerabilities and exposure of sensitive credentials (e.g., API tokens or OCI passwords) by enforcing strict `0o600` permissions on Unix platforms directly upon `.pinner.toml` creation in `init` and `scan`.
- 🛡️ **Vulnerability Resolution**: Updated dependencies to address vulnerability advisories in `h2` and resolved yanked `chacha20` crate.

## [0.0.14] - 2026-08-12

### Added
- 🎨 **Top-Level Error Formatting**: Applied styled color palettes to top-level unhandled CLI errors for clearer diagnostic feedback.

### Performance
- ⚡ **Concurrent Vulnerability Scanning**: Parallelized network requests during OSV vulnerability scans (`scan` subcommand) for faster workflow auditing.
- ⚡ **Allocation Optimizations**: Optimized string and buffer allocations during diff formatting rendering and dependency filtering.

### Changed
- 🧪 **Expanded Test Suite**: Added comprehensive unit and integration tests covering core pipeline operations (`pin`, `upgrade`, `scan`), patcher mutations (`apply_changes`), rate-limiting middleware (`RateLimitMiddleware`), configuration merging (`merge_all`), serialization (`JsonOutput`), and utility functions.
- 🧹 **Internal Refactoring**: Modularized `ProviderRegistry::new`, `init_project_internal`, `merge_with_cli`, and `CachedProvider` disk cache operations into smaller helper functions.
- 🛠️ **Dependency Bumps**: Upgraded `tokio`, `tree-sitter`, `clap`, `thiserror`, `serde`, `serde_json`, `regex`, `serial_test`, `anyhow`, and updated CI action dependencies.

### Fixed
- 🛡️ **Git Command Security**: Resolved command injection risks in git operations and `git push` by introducing `--` argument separators and sanitizing shell calls.
- 🐛 **Configuration File Parsing**: Fixed unhandled parsing errors when loading `.pinner.toml`.
- 🐛 **Docker Image Parsing**: Fixed a potential panic in Docker/OCI image path parsing.

## [0.0.13] - 2026-07-08

### Added
- 🚀 **Auto-Mitigation & PR Creation**: Added a new `pr-create` subcommand to automatically run pinning on workflows, create a git branch, commit changes, push to the remote repository, and open a Pull Request (GitHub) or Merge Request (GitLab) via REST API.
- 💬 **Preceding Comments Support**: Added surgical updating of version-only preceding line comments (e.g. `# v1` -> `# v2`) above workflow dependencies.
- 📊 **SBOM Exporting**: Added an SBOM exporter (`export_sbom`) to output dependencies in CycloneDX format.
- 📡 **Enterprise & Test API Overrides**: Added `PINNER_GITHUB_URL` and `PINNER_GITLAB_URL` environment variable overrides to allow target host configuration (including Mockito testing).
- 🏷️ **Dynamic Release Version Badge**: Replaced the static release tag in documentation and landing pages with an asynchronous lookup to the GitHub Releases API (with instant local fallback).

### Changed
- 🧪 **Pipeline Test Coverage Boost**: Added robust unit and integration testing blocks for Git PR creation flow, project initialization (`init`), and SBOM generation, boosting total line coverage to `87.15%` (logical ~100% coverage ceiling).

### Fixed
- 🛡️ **Vulnerability Resolution**: Upgraded `crossbeam-epoch` to `0.9.20` to resolve pointer dereferencing vulnerability `RUSTSEC-2026-0204`.

## [0.0.12] - 2026-06-27

### Added
- 💾 **Cache Controls Override**: Added `--no-cache` global flag (env `PINNER_NO_CACHE`) to completely bypass persistent cache and `--cache-ttl` global option (env `PINNER_CACHE_TTL`) to customize cache validation duration.
- 🚫 **Mutual Parameter Validation**: Validated that `--no-cache` and `--cache-ttl` cannot be used together.

### Changed
- 🛠️ **Dependency Bumps**:
  - Upgraded `toml_edit` to `0.25.12+spec-1.1.0`.
  - Upgraded `actions/checkout` from `v6.0.3` to `v7.0.0` in CI/CD workflows.
  - Upgraded `taiki-e/install-action` from `2.82.0` to `2.82.2`.
- 📖 **Documentation Improvements**: Refactored landing pages using reusable custom Web Components, extracted shared styles, aligned content with version 0.0.12, and optimized SEO metadata.

### Fixed
- 🛡️ **Vulnerability Resolution**: Upgraded `quinn-proto` to `0.11.15` to resolve security vulnerability `RUSTSEC-2026-0185`.

## [0.0.11] - 2026-06-20

### Added
- 🛡️ **Vulnerability and Strictness Checks in Verification**: Added `--check-osv` and `--strict` options to the `verify` command to query the OSV database for known vulnerabilities/compromised hashes and fail verification if dependencies are not explicitly vetted.
- 📁 **Global Configuration Support**: Automatically load and merge user configurations from global paths (e.g., config and home directories).
- 🔑 **CircleCI Token Configuration**: Added support for the `CIRCLECI_TOKEN` environment variable to configure the GraphQL API token.

### Changed
- 🛠️ **CLI Scoping and Refinements**:
  - Relocated `--upgrade-strategy` from a global option to a subcommand-specific argument for the `upgrade` and `scan` commands.
  - Added mutual exclusion check between `--quiet` and `--verbose`.
  - Added mutual dependency validation for `--oci-username` and `--oci-password`.
  - Deprecated and removed the global `--json` flag (use `--format json` instead).
  - Aligned environment variables for OCI registry to use `PINNER_OCI_USERNAME` and `PINNER_OCI_PASSWORD`.
- 📦 **Compact Configuration Format**: Serialized the `.pinner.toml` config's `vetted` and `compromised` security lists as compact inline arrays instead of verbose tables.

### Fixed
- 🐳 **Docker Port Registry Parsing**: Fixed a parsing issue where Docker image tags containing registry hosts with custom ports (e.g. `localhost:5000/my-image:v1.0.0`) were parsed incorrectly.
- 🧪 **Offline Mode Safeguards**: Added validation checks to prevent running online-only operations like OSV checks and scans in offline mode.

## [0.0.10] - 2026-06-19

### Added
- 💾 **Persistent Disk Caching**: Added persistent disk caching via `cacache` to drastically reduce API requests across runs.
- 🛡️ **OCI Provenance Verification**: Implemented OCI image provenance verification (Sigstore/Cosign structural integration).
- 🔑 **OCI Credential Lookup**: Added automatic OCI credential lookup using `docker-credential-helpers`.
- ☁️ **AWS ECR & Azure Marketplace**: Added AWS ECR and Azure Marketplace resolvers, and optimized CircleCI support.
- 🌀 **CircleCI Orb Upgrades**: Added support for upgrading CircleCI orbs via GraphQL API.
- 🐚 **Auto-Shell Detection**: Implemented automatic shell detection for the `generate-completion` command.
- 🚀 **Release Automation**: Added a reliable `scripts/release.sh` utility to automate version bumping, verification, and tagging.
- 🛡️ **Tag Safety Verification**: Added CI step to prevent releasing tags that do not match the version specified in `Cargo.toml`.

### Changed
- 📱 Improved mobile responsiveness of the documentation landing site.
- 📖 Aligned documentation and README with actual CLI subcommands.
- ⚙️ Enhanced GitLab, Forgejo, and CircleCI provider configurations.
- 🧹 Cleaned up dependencies and updated `deny.toml` rules.

### Fixed
- 🔗 Fixed broken license badge and updated badge style.
- 🐛 Fixed bugs in repository/tag resolution and version tag comparisons.
- 🧪 Fixed unused variable warnings in tests.

## [0.0.6] - 2026-06-16

### Added
- Git pre-commit hook installation via `pinner install-hook`.

### Changed
- ⚡ **Performance**: 30x speedup in YAML parsing by caching `TSParser` in thread-local storage.
- ⚡ **Performance**: Optimized concurrent execution by wrapping Rayon calls in `tokio::task::spawn_blocking`.
- Improved error handling for `ReqwestGithubProvider` and better retry policies.
- Enhanced GitLab project resolution and added exhaustive unit tests.

### Fixed
- Fixed a panic during reqwest client initialization on some platforms.
- Fixed git hook installation when `.git/hooks` directory is missing.

## [0.0.5] - 2026-06-13

### Changed
- Modernized landing page and documentation to reflect multi-forge support.
- Grouped CLI options into configuration structs to address architectural concerns.
- Synchronized installation commands across all platforms for better reliability.

## [0.0.4] - 2026-06-13

### Added
- New `verify` subcommand to ensure all actions in workflows are correctly pinned (ideal for CI).
- New `generate-completion` subcommand to generate shell autocompletion scripts.
- Support for `.pinner.toml` configuration file for repo-wide settings (ignore lists, concurrency, custom URLs).
- Support for GitHub Enterprise via `--github-url` flag or `GITHUB_URL` environment variable.
- New `--json` output flag for machine-readable results.
- Advanced `upgrade` strategies: `latest`, `major`, `minor`, and `commit`.
- Support for pinning Docker-based actions (`docker://...`).

### Changed
- Migrated from Regex-based parsing to `tree-sitter-yaml` for surgical precision and better comment/formatting preservation.
- Improved progress reporting with multi-threaded execution.
- Enhanced CLI with more descriptive help and global flags.
- Refactored core logic to support multiple git forges (GitHub, GitLab, Bitbucket, Forgejo).
- Deduplicated HTTP client and improved error handling across all repository providers.
- Increased overall test coverage to >90%.

## [0.0.3] - 2026-06-10

### Fixed
- CI: Refactored release workflow to prevent race conditions in parallel jobs by using a dedicated `create-release` job.

## [0.0.2] - 2026-06-09

### Fixed
- CI: Removed unsupported FreeBSD targets from release matrix.
- CI: Fixed `upload-rust-binary-action` version and archive naming.

## [0.0.1] - 2026-06-09

### Added
- Initial release of `pinner`.
- Core pinning logic using Regex-based parsing to preserve YAML comments and formatting.
- `pin` subcommand to convert mutable tags to immutable commit SHAs.
- `upgrade` subcommand to update actions to their latest release or commit.
- `set` subcommand to forcibly update a specific action across all workflows.
- Comprehensive test suite with offline mocking and HTTP interception.
- GitHub API integration with rate limit handling via `GITHUB_TOKEN`.
- Support for multiple workflow paths and dry-run mode.
