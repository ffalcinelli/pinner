#!/bin/sh

# pinner installation script
# Supported OS: Linux, macOS
# Supported Arch: x86_64, aarch64
#
# Environment variables:
#   PINNER_VERSION        Release tag to install (e.g. v0.0.22). Defaults to the latest release.
#   PINNER_SKIP_CHECKSUM  Set to 1 to install a release that publishes no checksum file
#                         (releases before checksums were introduced). Not recommended.

# Everything runs inside main(), so a download cut short by `curl | sh` never
# executes a partial script.
main() {
    set -e

    REPO="ffalcinelli/pinner"
    GITHUB_URL="https://github.com/$REPO"

    # Detect OS
    OS_NAME=$(uname -s | tr '[:upper:]' '[:lower:]')
    case "$OS_NAME" in
        linux*)  OS="linux" ;;
        darwin*) OS="macos" ;;
        *)
            echo "Error: Unsupported OS '$OS_NAME'" >&2
            exit 1
            ;;
    esac

    # Detect Architecture
    ARCH_NAME=$(uname -m)
    case "$ARCH_NAME" in
        x86_64|amd64) ARCH="amd64" ;;
        aarch64|arm64) ARCH="arm64" ;;
        *)
            echo "Error: Unsupported architecture '$ARCH_NAME'" >&2
            exit 1
            ;;
    esac

    ASSET_NAME="pinner-$OS-$ARCH"
    ARCHIVE="$ASSET_NAME.tar.gz"

    # Determine install directory
    if [ -d "$HOME/.cargo/bin" ]; then
        INSTALL_DIR="$HOME/.cargo/bin"
    else
        INSTALL_DIR="$HOME/.local/bin"
        mkdir -p "$INSTALL_DIR"
    fi

    echo "Installing pinner to $INSTALL_DIR..."

    # Resolve the release tag: honor PINNER_VERSION, otherwise follow the
    # github.com "latest" redirect (avoids the rate-limited REST API).
    if [ -n "$PINNER_VERSION" ]; then
        RELEASE="$PINNER_VERSION"
    else
        RELEASE=$(curl -fsSLo /dev/null -w '%{url_effective}' "$GITHUB_URL/releases/latest" | sed -n 's|.*/releases/tag/||p')
    fi

    if [ -z "$RELEASE" ]; then
        echo "Error: Could not determine latest release version." >&2
        exit 1
    fi

    BASE_URL="$GITHUB_URL/releases/download/$RELEASE"

    TEMP_DIR=$(mktemp -d)
    trap 'rm -rf "$TEMP_DIR"' EXIT

    echo "Downloading $BASE_URL/$ARCHIVE..."
    curl -LsSf "$BASE_URL/$ARCHIVE" -o "$TEMP_DIR/$ARCHIVE"

    # Verify the archive against the release's published SHA-256 checksum.
    if curl -LsSf "$BASE_URL/$ASSET_NAME.sha256" -o "$TEMP_DIR/$ASSET_NAME.sha256"; then
        verify_checksum "$TEMP_DIR" "$ARCHIVE" "$ASSET_NAME.sha256"
        echo "Checksum verified."
    elif [ "$PINNER_SKIP_CHECKSUM" = "1" ]; then
        echo "Warning: release $RELEASE publishes no checksum; skipping verification (PINNER_SKIP_CHECKSUM=1)." >&2
    else
        echo "Error: could not download the checksum for $ARCHIVE from release $RELEASE." >&2
        echo "Set PINNER_SKIP_CHECKSUM=1 to install an older release without checksums." >&2
        exit 1
    fi

    tar -xzf "$TEMP_DIR/$ARCHIVE" -C "$TEMP_DIR"

    mv "$TEMP_DIR/pinner" "$INSTALL_DIR/pinner"
    chmod +x "$INSTALL_DIR/pinner"

    echo "pinner $RELEASE installed successfully to $INSTALL_DIR"

    # Check if INSTALL_DIR is in PATH
    case ":$PATH:" in
        *":$INSTALL_DIR:"*) ;;
        *)
            echo ""
            echo "Warning: $INSTALL_DIR is not in your PATH."
            case "$SHELL" in
                */zsh)  PROFILE="$HOME/.zshrc" ;;
                */bash) PROFILE="$HOME/.bashrc" ;;
                *)      PROFILE="$HOME/.profile" ;;
            esac
            echo "You can add it by running:"
            echo "  echo 'export PATH=\"\$PATH:$INSTALL_DIR\"' >> $PROFILE"
            echo "  source $PROFILE"
            ;;
    esac
}

# verify_checksum DIR FILE SUMS_FILE: checks FILE against its line in SUMS_FILE.
verify_checksum() {
    expected=$(awk -v f="$2" '{ name = $2; sub(/^\*/, "", name); if (name == f) print $1 }' "$1/$3")
    if [ -z "$expected" ]; then
        echo "Error: $3 contains no checksum for $2." >&2
        exit 1
    fi
    if command -v sha256sum > /dev/null 2>&1; then
        actual=$(sha256sum "$1/$2" | awk '{ print $1 }')
    elif command -v shasum > /dev/null 2>&1; then
        actual=$(shasum -a 256 "$1/$2" | awk '{ print $1 }')
    else
        echo "Error: neither sha256sum nor shasum is available to verify the download." >&2
        exit 1
    fi
    if [ "$expected" != "$actual" ]; then
        echo "Error: checksum mismatch for $2 (expected $expected, got $actual)." >&2
        exit 1
    fi
}

main "$@"
