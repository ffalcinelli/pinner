# Pinner 🧪

[![Crates.io Version](https://img.shields.io/crates/v/pinner?style=flat)](https://crates.io/crates/pinner)
[![CI Status](https://img.shields.io/github/actions/workflow/status/ffalcinelli/pinner/ci.yml?branch=main&style=flat&label=ci)](https://github.com/ffalcinelli/pinner/actions/workflows/ci.yml)
[![Codecov](https://img.shields.io/codecov/c/gh/ffalcinelli/pinner?style=flat)](https://codecov.io/gh/ffalcinelli/pinner)
[![Docs.rs](https://img.shields.io/docsrs/pinner?style=flat)](https://docs.rs/pinner)
[![License](https://img.shields.io/badge/license-MIT-green?style=flat)](https://github.com/ffalcinelli/pinner/blob/main/LICENSE)
[![Rust Version](https://img.shields.io/badge/rust-1.90%2B-blue?style=flat)](https://www.rust-lang.org)

A high-performance Rust CLI utility to **hash-pin your CI/CD dependencies**. Secure your supply chain by converting volatile, mutable tags (like `@v2`) into immutable, cryptographic commit SHAs (like `@df4cb1c...`).

[**🚀 Get Started Guide**](https://ffalcinelli.github.io/pinner/getting-started.html)

## Why Pin? 🔒

Using mutable tags like `@v2` or `@main` in GitHub Actions or other CI/CD providers introduces a security risk. If an attacker gains access to a dependency's repository, they can move the tag to a malicious commit, leading to a supply chain attack on your infrastructure. 

Hash-pinning ensures that you run the **exact** code you've audited, every single time. Pinner automates this process while keeping your workflows readable by appending the original tag as a comment.

## Features ✨

- **Domain-Driven Pipeline**: Built on a strict Scanner -> Resolver -> Patcher architecture, ensuring high testability, concurrency, and safe mutations.
- **Surgical Replacement**: Uses `tree-sitter` for precise YAML parsing, preserving comments, indentation, and formatting perfectly.
- **Multi-Forge & Composite Action Support**: Works with GitHub Actions (workflows and local composite actions in `.github/actions/` or `action.yml`/`action.yaml`), GitLab, Bitbucket, CircleCI, Azure DevOps, AWS CodeBuild, Tekton, Kubernetes, and Forgejo/Gitea.
- **Tag Preservation**: Automatically appends the original tag as a comment (e.g., `@<hash> # v2`).
- **Container Pinning**: Automatically pins Docker images to their immutable digests across `image:` declarations and GitHub Actions `container:` definitions (e.g., `image: alpine@sha256:...`, `container: node@sha256:...`). Tags resolve to the multi-platform index digest, so pinned images keep working on arm64 and amd64 runners. Public images on Docker Hub, GHCR, Quay, GCR and other OCI registries resolve anonymously, and `name:tag@digest` references keep their inline tag. An untagged `image: alpine` is pinned as `latest`.
- **Preceding/Header Comments Support**: Parses block/header comments, extracting version tags and surgically updating version-only comments above dependencies (e.g. `# v1` -> `# v2`).
- **Tekton & Kubernetes Support**: Parses and pins OCI bundles in Tekton files and container images in standard Kubernetes manifests.
- **Auto-Mitigation (PR Creation)**: Automates running pinning, branching, committing, pushing, and creating Pull/Merge Requests on GitHub/GitLab.
- **Flexible Upgrades**: Multiple strategies to keep your actions up to date (Major, Minor, Latest).
- **CI Ready**: Includes a `verify` mode to ensure all actions remain pinned in your PRs, supporting GitHub Actions annotations, Markdown summaries, and JUnit XML test reports.
- **Security Scanning**: A `scan` subcommand to query the OpenSSF OSV database for known vulnerabilities and supply-chain compromises.
- **Visual Security Feedback**: Appends colorful indicators (`[✓ vetted]`, `[✗ compromised]`, or `[? not checked]`) during dry-runs and diff outputs.

## Installation 🛠️

### One-line installation (Recommended)

**macOS/Linux:**
```bash
curl -LsSf https://raw.githubusercontent.com/ffalcinelli/pinner/main/install.sh | sh
```

**Windows:**
```powershell
powershell -ExecutionPolicy ByPass -c "irm https://raw.githubusercontent.com/ffalcinelli/pinner/main/install.ps1 | iex"
```

Both installers download the release archive and verify it against the SHA-256 checksum published with the release, and stop if it does not match. Set `PINNER_VERSION` (e.g. `PINNER_VERSION=v0.0.22`) to install a specific release. Releases older than the checksum files can only be installed with `PINNER_SKIP_CHECKSUM=1`.

### From source

```bash
cargo install pinner
```

## Usage 🚀

### 1. Pin all actions
Scans workflows and converts all tags to pinned hashes.
```bash
pinner pin
```
*Input:* `- uses: actions/checkout@v3`  
*Output:* `- uses: actions/checkout@8f4b7f84864484a7bf31766abe9204da3cbe65b3 # v3`

### 2. Upgrade to latest
Update pinned actions to their latest versions based on a strategy.

> [!CAUTION]
> **Automatic upgrades can undermine your security.** The primary goal of hash-pinning is to ensure you run only code you have vetted. While `verify` should be run in every CI pipeline to enforce this, `upgrade` should be used as an intentional step in your development process, followed by a review of the new version to maintain the integrity of your supply chain. Automated, unvetted upgrades re-introduce the very supply chain risks that hash-pinning is designed to prevent.

```bash
# Default: Upgrade to latest available release
pinner upgrade
```

```bash
# Upgrade only within the current major version (e.g., v2.1.0 -> v2.4.5)
pinner upgrade --upgrade-strategy major
```

Strategies: `latest` (latest release, the default), `major` (newest tag within the current major version), `minor` (newest tag within the current minor version) and `commit` (head of the default branch). `major` and `minor` never move a stable version to a pre-release. `pinner upgrade -i` lets you pick which upgrades to apply.

### 3. Verify pinning
Ensure that all actions and container images in your workflows are pinned to immutable hashes. Perfect for CI pipelines. Supports OSV vulnerability auditing, strict policy vetting, and different output reporting formats.
```bash
# Verify pinning
pinner verify

# Fail verify on compromised OSV hashes, strict vetting policy, and output workflow annotations
pinner verify --check-osv --strict --format github

# Generate Markdown verification table (ideal for GitHub Actions step summaries or PR comments)
pinner verify --format markdown

# Generate standard JUnit XML reports of scanned dependencies
pinner verify --format junit
```

Each dependency is reported as **unpinned**, **compromised** (listed in `compromised`, or an OSV advisory describes a malicious or hijacked release), **vulnerable** (OSV reports ordinary vulnerabilities), **unsigned** (an image without a cosign signature), **not vetted** (`--strict` only), or pinned. Unpinned, compromised, vulnerable and not-vetted dependencies fail verification, and the OSV advisory IDs are shown in every output format. For GitHub actions, OSV advisories name the affected *versions* of a repository, so pinner works out the version of the pinned commit: from the exact release tag on it, or else from the version comment (`# v4.1.3`). If an advisory may apply but the version is not known precisely enough (for example an untagged commit commented `# v4`), the reference is **unchecked** and verification fails. To accept a vulnerable, compromised or undecidable commit after review, add it to `vetted`; vetted references are not re-checked. `--check-osv` sends commit hashes and the `owner/repo` names of the actions you use to OSV. Unsigned images are a warning because most public images are not signed; they fail only with `--strict`. Signatures are found wherever cosign stores them (the `.sig` tag, or OCI referrers as used by cosign 3), but pinner only checks that one exists: use `cosign verify` to validate who signed the image. Signature and OSV checks run only with `--check-osv` (or `check_osv = true`). If an OSV lookup cannot be completed (for example, the network is down), the reference is reported as **unchecked** and verification fails, because a check that did not run must not look like a passing one. With `--strict`, the same applies to image signature lookups. Values that the CI system templates at run time, such as `${{ matrix.image }}`, are skipped.

`verify` exits with status `1` when dependencies fail verification, and `2` when pinner itself could not run (invalid configuration, a missing path, network or I/O errors). CI can tell the two apart.

### 4. Install Git Hook
Automatically install a pre-commit hook that runs `pinner verify` before every commit. The hook is installed where git runs hooks from (`git rev-parse --git-path hooks`), so `core.hooksPath` setups (husky, pre-commit), worktrees and submodules work. An existing hook that pinner did not install is never replaced unless you pass `--yes`; `--dry-run` shows the hook without writing it.
```bash
pinner install-hook
```

### 5. Manual Set
Forcibly update a specific action to a provided hash across all workflows (preserves existing tag comments by default). The hash must be a full 40-character commit SHA or, for images, a `sha256:` digest. The command fails if the action does not occur in the scanned files.
```bash
# Set hash while preserving the existing tag comment
pinner set actions/checkout 8f4b7f84864484a7bf31766abe9204da3cbe65b3

# Or explicitly override the tag comment with --tag (-t)
pinner set actions/checkout 8f4b7f84864484a7bf31766abe9204da3cbe65b3 --tag v4.2.2
```

### 6. Initialize Configuration
Create a `.pinner.toml` with default settings. You are asked whether to pre-populate the vetted list; with `--yes` it starts empty, and `--dry-run` prints the file instead of writing it.
```bash
pinner init
```

### 7. Export SBOM
Generate a CycloneDX Software Bill of Materials for your CI dependencies. Each distinct dependency is listed once, with a [package URL](https://github.com/package-url/purl-spec) where one is defined for its kind: `pkg:github`, `pkg:bitbucket`, `pkg:oci` for images, and `pkg:git/<host>/…` for GitLab, Codeberg and self-hosted repositories. CircleCI orbs, Azure tasks and GitLab remote files have none.
```bash
pinner export-sbom
```

### 8. Automated Pull/Merge Request
Automatically run pinning, create a new local git branch, commit changes, push to origin, and open a Pull Request (GitHub) or Merge Request (GitLab) using your API tokens.

Tracked files must have no uncommitted changes, so the commit contains only what pinner changed; untracked files are never committed. Git runs in the repository that contains the workflow paths, the branch must not exist yet (an existing branch is never reset), and the original checkout, including a detached HEAD, is restored afterwards. The URL of the new Pull/Merge Request is printed. The token comes from `--github-token`/`--gitlab-token`, `GITHUB_TOKEN`/`GITLAB_TOKEN` or `.pinner.toml`. For GitHub Enterprise or self-hosted GitLab, set `--github-url`/`--gitlab-url` to your instance.
```bash
pinner pr-create --branch pinner/pin-dependencies --message "security: pin dependencies to secure commit hashes"
```

### 9. Security Scan
Audits your dependencies for vulnerabilities. It queries the OpenSSF OSV database for both current hashes and proposed upgrade candidates, and checks that OCI container images carry a cosign signature. It presents an interactive report and updates your vetted whitelist or compromised blacklist. It classifies references exactly like `verify --check-osv`: entries in your `compromised` list are reported as compromised, OSV advisories for malicious or hijacked releases (including `MAL-` IDs) are compromised, and other advisories are vulnerable. Only clean references are offered for vetting, and only compromised ones are offered for blacklisting; vulnerable ones are left for you to review. Unsigned images are listed in their own section and are never added to either list. A reference whose OSV or registry lookup fails is reported as a warning and is not vetted. `.pinner.toml` is edited in place, so your comments and settings are kept; a project configured with `.pinner.yaml` gets the entries printed instead. `--dry-run` prints the entries without writing anything. `scan` exits with status `1` when compromised dependencies are found.
```bash
# Scan workflows and interactively update your .pinner.toml config
pinner scan

# Scan workflows and automatically populate .pinner.toml config (great for automation)
pinner scan --yes
```

### 10. Shell Completions
Generate tab-completion scripts for your shell. Automatically detects your current shell if no argument is provided.
```bash
# Auto-detect current shell
pinner generate-completion > ~/.zshrc.d/_pinner

# Or specify explicitly
pinner generate-completion bash > /etc/bash_completion.d/pinner
```

## CLI Reference 📖

Global options (accepted before or after the subcommand):

| Option | Environment | Description |
| :--- | :--- | :--- |
| `-w, --workflows <PATH>` | | Files or directories to process (repeatable). Defaults to the standard CI paths below. |
| `-y, --yes` | | Apply changes without prompting. Required to write files with `--quiet` or a non-text `--format`. |
| `-d, --dry-run` / `--no-dry-run` | | Show the diff without writing / override `dry_run = true` from the config. |
| `-q, --quiet` / `-v, --verbose` | | Suppress output / print debug logs. |
| `--format <text\|json\|markdown\|github\|junit>` | | Output format. |
| `--offline` / `--no-offline` | `PINNER_OFFLINE` | Use only cached results / override `offline = true`. |
| `--no-cache`, `--cache-ttl <SECS>` | `PINNER_NO_CACHE`, `PINNER_CACHE_TTL` | Disable the disk cache / set its TTL (default 3600). |
| `--concurrency <N>` | `PINNER_CONCURRENCY` | Concurrent API requests (default 10, at least 1). |
| `--ignore <LIST>` | `PINNER_IGNORE` | Comma-separated dependencies to skip (`actions/checkout`, `org/*`). Files are never excluded. |
| `--github-token`, `--gitlab-token`, `--bitbucket-token`, `--forgejo-token`, `--circleci-token` | `GITHUB_TOKEN`, `GITLAB_TOKEN`, … | API tokens. |
| `--github-url`, `--gitlab-url`, `--bitbucket-url`, `--forgejo-url`, `--circleci-url` | `PINNER_GITHUB_URL`, … | API base URLs (Enterprise / self-hosted). |
| `--oci-username`, `--oci-password`, `--oci-registry` | `PINNER_OCI_USERNAME`, `PINNER_OCI_PASSWORD`, `PINNER_OCI_REGISTRY` | Registry credentials and the only host they are sent to. |

Subcommands and their options:

| Command (alias) | Options |
| :--- | :--- |
| `pin` | |
| `upgrade` (`up`) | `-i, --interactive`, `--upgrade-strategy <latest\|major\|minor\|commit>` (`PINNER_UPGRADE_STRATEGY`) |
| `verify` (`check`) | `--check-osv` / `--no-check-osv` (`PINNER_CHECK_OSV`), `--strict` / `--no-strict` (`PINNER_STRICT`) |
| `set <ACTION> <HASH>` | `-t, --tag <TAG>` |
| `scan` | `--upgrade-strategy <…>` |
| `export-sbom` (`sbom`) | |
| `pr-create` (`pr`) | `-m, --message <MSG>`, `-b, --branch <NAME>` |
| `init`, `install-hook`, `generate-completion [SHELL]` | |

When no `--workflows` are given, pinner processes whichever of these exist: `.github/workflows`, `.github/actions`, `action.yml`/`action.yaml`, `.gitlab-ci.yml`, `bitbucket-pipelines.yml`/`.yaml`, `.circleci/config.yml`, `.forgejo/workflows`, `.gitea/workflows`, `azure-pipelines.yml`/`.yaml`, `buildspec.yml`/`.yaml`, `.travis.yml` and `appveyor.yml`. Hidden directories are always scanned, so `-w .` covers the whole repository (except `.git`).

Other environment variables: `PINNER_NO_GLOBAL_CONFIG=1` skips the global configuration, and `PINNER_OSV_URL` points OSV queries at another endpoint (e.g. a mirror).

## Configuration ⚙️

Pinner can be configured via a `.pinner.toml` file in your repository root.

```toml
# List of actions to ignore during pinning/upgrading
ignore = ["my-org/private-action"]

# Number of concurrent API requests (default: 10)
concurrency = 5

# Vetted (trusted) dependency hashes/references (Whitelist)
# Each entry is a reviewed hash: `name@hash` or a bare hash. A bare name
# (e.g. "actions/checkout") vets nothing and is ignored with a warning.
# Supports plain strings or structured maps with tag versions and timestamps of insertion.
vetted = [
    # Plain string format (backwards compatible)
    "actions/checkout@692973e3d937129bcbf40652eb9f2f61becf3332",

    # Structured format generated automatically during "scan"
    { ref = "actions/checkout@df4cb1c069e1874edd31b4311f1884172cec0e10", tag = "v6.0.3", timestamp = "2026-06-18T15:28:25Z" }
]

# Compromised dependency hashes/references (Blacklist)
# A bare name here flags every hash of that dependency.
compromised = [
    "actions/checkout@badhash1234567890badhash1234567890bad",
    { ref = "actions/checkout@evilhash1234567890evilhash1234567890bad", tag = "v3.1.0", timestamp = "2026-06-18T15:28:25Z" }
]

# Disable visual security feedback (default: false)
no_security_feedback = false
```

Every flag above has a configuration key with the same name in snake case (`dry_run`, `check_osv`, `oci_registry`, `upgrade_strategy`, …), and each key can also be set through `PINNER_<KEY>`. Unknown keys are rejected, so a typo such as `stict = true` stops pinner instead of silently disabling the setting. Command-line flags take precedence over the configuration; use the `--no-*` flags to turn off a boolean the configuration enables.

Structured entries accept either `ref` or `reference` as the key. Image entries may include the tag, as in `alpine:3.20@sha256:…`. Settings can also be given as `PINNER_`-prefixed environment variables (e.g. `PINNER_CONCURRENCY=5`). If `.pinner.toml`, `.pinner.yaml`/`.pinner.yml` or a `PINNER_` variable is invalid, Pinner stops with an error that names the problem. It does not fall back to defaults, which would silently drop your `vetted` and `compromised` lists.

## Global Configuration & Overrides 🌍

Pinner automatically loads security configurations from global user locations, allowing you to share whitelists/blacklists across projects:
1. `~/.cache/pinner/config.toml` (Global cache file)
2. `~/.config/pinner/config.toml` (User configuration file)
3. `~/.pinner.toml` (Home directory configuration file)

**Precedence (Local Overrides)**:
The local project-level `.pinner.toml` works as a strict override. If a dependency is marked `vetted` locally, it will override any global `compromised` status, and if marked `compromised` locally, it overrides any global `vetted` status. Non-conflicting items are combined automatically. If one file lists the same reference as both vetted and compromised, it is treated as compromised.

An invalid global file is skipped with a warning. Set `PINNER_NO_GLOBAL_CONFIG=1` to ignore global configuration entirely, for example for reproducible CI runs.

### Custom API URLs (Enterprise instances)

Provider API URLs (`github_url`, `gitlab_url`, `bitbucket_url`, `forgejo_url`, `circleci_url`) and `oci_registry` are **not** read from the repository's own `.pinner.toml`/`.pinner.yaml`. A repository you check out must not be able to redirect pinner's API requests, and the tokens sent with them, to a host of its choosing. Such keys are ignored with a warning. Set them on the command line, through the environment, or in your global configuration instead:

```bash
pinner --github-url https://github.mycompany.com/api/v3 pin
PINNER_GITLAB_URL=https://gitlab.mycompany.com pinner pin   # /api/v4 is appended
```

```toml
# ~/.config/pinner/config.toml
github_url = "https://github.mycompany.com/api/v3"
gitlab_url = "https://gitlab.mycompany.com"
```


## Supported Platforms 🌐

Pinner supports multiple CI/CD and git hosting platforms:

| Forge / Platform | Syntax Examples | Env Var for Token |
|-------|---------|-------------------|
| GitHub | `actions/checkout@v4` | `GITHUB_TOKEN` |
| GitLab | `include:` with `project`, `component` or `remote` | `GITLAB_TOKEN` |
| Bitbucket | `pipe: atlassian/aws-s3-deploy:1.0.0` | `BITBUCKET_TOKEN` |
| Forgejo/Gitea | `uses: https://codeberg.org/owner/action@v1` | `FORGEJO_TOKEN` |
| **Tekton Pipelines** | `bundle: gcr.io/tekton-catalog/git-clone:0.1` | (Public bundles only) |
| **Kubernetes** | `image: nginx:1.21.0` | `PINNER_OCI_PASSWORD` |
| **Azure Pipelines** | `task: NodeTool@0` (reported, not pinned) | — |
| **AWS ECR** | `image: <acc>.dkr.ecr.<reg>.amazonaws.com/repo:v1` | `PINNER_OCI_PASSWORD` |
| **CircleCI** | `image: cimg/node:16`, `orbs: node: circleci/node@5` | `CIRCLECI_TOKEN` |

GitLab `project:` includes without a `ref`, and `remote:` includes without an `integrity: sha256-…` hash, are reported by `verify` but must be fixed by hand, because pinning them means adding a key. Files included with `local:` are not followed: pass them with `-w` (e.g. `-w .gitlab-ci.yml -w .gitlab/`). For self-hosted instances, set `--gitlab-url`, which is also what `$CI_SERVER_FQDN` stands for.

Short `uses: owner/repo@v1` references in Forgejo/Gitea workflows are resolved on GitHub: Forgejo and Gitea runners fetch them from GitHub or a faithful mirror, so the commit SHAs match. References with an explicit host, such as `https://codeberg.org/owner/repo@v1`, are resolved on that host; the hosts of `--forgejo-url`, `--gitlab-url` and `--bitbucket-url` are recognized as well.

Azure Pipelines resolves `task:` references by name and version from its task catalog and does not accept a commit SHA. `verify` reports them as unpinned, while `pin` and `upgrade` leave them unchanged with a warning. Azure `template:` references are pinned through `resources.repositories`, not in place, so they are not scanned.

### AWS ECR Authentication
To pin private AWS ECR images, provide the authentication token generated by the AWS CLI:
```bash
PINNER_OCI_REGISTRY=<acc>.dkr.ecr.us-east-1.amazonaws.com \
PINNER_OCI_USERNAME=AWS PINNER_OCI_PASSWORD=$(aws ecr get-login-password --region us-east-1) pinner pin
```

Explicit OCI credentials (`--oci-username`/`--oci-password`) are sent only to the registry named by `--oci-registry` (`PINNER_OCI_REGISTRY`, `oci_registry`), which defaults to Docker Hub. An image reference added to a workflow therefore cannot collect them for another host. Token realms announced by a registry must use `https`. Other registries use the credentials from your Docker credential helper, if any.

### CircleCI Support
Pinner explicitly supports pinning **CircleCI Docker Images** (e.g., `cimg/*`) to their immutable digests. CircleCI Orbs are not hash-pinned: a published orb version is immutable, so an orb counts as pinned at a full `X.Y.Z` version. `pin` resolves a floating reference (`circleci/node@5`, `@5.1` or `@volatile`) to the newest matching published version. `dev:` orbs are mutable and have no published version, so `verify` reports them as unpinned.

## CI/CD Integration 🤖

### GitHub Native Action Pinning vs. Pinner Verify

GitHub provides a repository/organization setting under **Actions permissions**:
`Require actions to be pinned to a full-length commit SHA`.

While this built-in setting provides a baseline syntax guard for GitHub Actions, **Pinner provides critical security and auditing capabilities that GitHub's setting does not cover**:

| Security Capability | GitHub Built-in Setting | Pinner `verify` |
| :--- | :---: | :---: |
| **Action SHA Syntax Enforcement** (`uses:`) | ✅ Yes | ✅ Yes |
| **Container & Docker Image Pinning** (`image:`, `container:`, `services:`) | ❌ No | ✅ Yes (`docker://`, `image:`, `container:`) |
| **OpenSSF OSV Vulnerability & Malware Detection** | ❌ No | ✅ Yes (`--check-osv`) |
| **Strict Vetting Whitelist Policy** (`.pinner.toml`) | ❌ No | ✅ Yes (`--strict`) |
| **Shift-Left Local Pre-Commit Hook** (`install-hook`) | ❌ No (CI failure only) | ✅ Yes (blocks before commit) |
| **PR Annotations, Summaries & Test Reports** | ❌ No (workflow fails to start) | ✅ Yes (`--format github` / `markdown` / `junit`) |
| **Cross-Platform Support** (GitLab, Bitbucket, Tekton, etc.) | ❌ GitHub only | ✅ Unified across all platforms |
| **Self-Service Execution** (No Org/Repo Admin Required) | ❌ Admin required | ✅ As code in repository |

#### How to use them together:
- **Defense in Depth**: Keep GitHub's native setting enabled as an outer guardrail. Use Pinner in CI (`check-osv: 'true'`) to inspect container image digests and continuously audit your pinned SHAs against the OpenSSF OSV vulnerability database.
- **Shift Left**: Use `pinner install-hook` locally. When developers work on workflows, Pinner catches unpinned dependencies on their machine *before* they push, avoiding annoying GitHub workflow rejection errors on PRs.

### GitHub Actions Workflow

Add this to your workflow to verify dependency pinning, audit vulnerabilities, and generate PR annotations:

```yaml
jobs:
  verify-pinning:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@3d3c42e5aac5ba805825da76410c181273ba90b1 # v7.0.1
      - name: Verify Pinning & Audit OSV
        uses: ffalcinelli/pinner/action@dcf9d8da304fd781e46bfe2c56580d5b170d2a04 # v0.0.22
        with:
          command: 'verify'
          check-osv: 'true'
          strict: 'false'
```

The action installs the pinner release that matches the action revision you pinned, so pinning the action also pins the binary. Use the `version` input to install a different release. Inputs are passed to pinner as plain arguments, never as shell code.

> [!TIP]
> **Pinnerception Warning 🌀**
> Remember to pin the pinner! Trusting a security tool to verify your pinned dependencies using a mutable tag is like hiring a security guard who leaves the keys under the doormat. If we didn't pin the pinner, who would pin the pinner's pinners? (Warning: may cause mild existential dread or recursive loops in your CI logs).

Alternatively, you can install and run the CLI directly in any custom pipeline:

```yaml
jobs:
  verify-pinning:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@3d3c42e5aac5ba805825da76410c181273ba90b1 # v7.0.1
      - name: Install Pinner
        run: curl -LsSf https://raw.githubusercontent.com/ffalcinelli/pinner/main/install.sh | sh
      - name: Verify Pinning & Audit OSV
        run: pinner verify --check-osv --format github
```

## Name Origin ⚗️

The name **Pinner** is inspired by the **Pinner reaction** in organic chemistry. Discovered by Adolf Pinner, this reaction involves the acid-catalyzed conversion of a reactive nitrile into a highly stable Pinner salt.

Just as the Pinner reaction transforms a volatile compound into a stable, fixed salt, this CLI transforms "floating" tags into secure, immutable, and fixed commit SHAs.

## License 📄

MIT License. See [LICENSE](LICENSE) for details.
