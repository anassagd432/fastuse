#!/usr/bin/env bash
# fastuse installer for macOS & Linux
#
#   curl -fsSL https://raw.githubusercontent.com/anassagd432/fastuse/main/install.sh | bash
#   or inside cloned repo: ./install.sh
#
# Note: Prebuilt release tarballs are published for macOS (arm64, x86_64) and verified against
# SHA256SUMS. Linux currently builds from source (`cargo build --release --locked`) until Linux
# prebuilt tarballs ship.
#
# Environment overrides:
#   FASTUSE_REPO     GitHub repo (default: anassagd432/fastuse)
#   FASTUSE_VERSION  Release tag to install (default: latest)
#   FASTUSE_BIN_DIR  Install directory (default: $HOME/.local/bin)
#   FASTUSE_NO_AGY   Set to 1 to skip Antigravity skill/rule setup
set -euo pipefail

REPO="${FASTUSE_REPO:-anassagd432/fastuse}"
VERSION="${FASTUSE_VERSION:-latest}"
PREFIX_BIN="${FASTUSE_BIN_DIR:-$HOME/.local/bin}"
SRC_DIR="$HOME/.fastuse/src"
NO_AGY="${FASTUSE_NO_AGY:-0}"
TMP_DIR=""

cleanup_tmp() {
  if [ -n "${TMP_DIR:-}" ] && [ -d "$TMP_DIR" ]; then
    rm -rf "$TMP_DIR"
  fi
  TMP_DIR=""
}
trap cleanup_tmp EXIT

mkdir -p "$PREFIX_BIN"

sha256_file() {
  local file="$1"
  if command -v shasum >/dev/null 2>&1; then
    shasum -a 256 "$file" | awk '{print $1}'
  elif command -v sha256sum >/dev/null 2>&1; then
    sha256sum "$file" | awk '{print $1}'
  else
    echo "Error: neither shasum nor sha256sum found; cannot verify release checksum." >&2
    exit 1
  fi
}

verify_tarball_safe() {
  local archive="$1"
  local bad_path bad_type
  bad_path="$(tar -tzf "$archive" | awk '
    /^\// { print; exit 1 }
    /(^|\/)\.\.(\/|$)/ { print; exit 1 }
  ')" || {
    echo "Error: refusing to extract unsafe path from $archive: $bad_path" >&2
    exit 1
  }
  bad_type="$(tar -tvzf "$archive" | awk '
    substr($1,1,1) !~ /^[-d]$/ { print; exit 1 }
  ')" || {
    echo "Error: refusing to extract symlink or special entry from $archive: $bad_type" >&2
    exit 1
  }
}

detect_root() {
  local script_path="${BASH_SOURCE[0]-}"
  if [ -n "$script_path" ] && [ -f "$script_path" ]; then
    local dir
    dir="$(cd "$(dirname "$script_path")" && pwd)"
    if [ -f "$dir/Cargo.toml" ] && grep -q 'name = "fastuse"' "$dir/Cargo.toml" 2>/dev/null; then
      echo "$dir"
      return 0
    fi
  fi
  if [ -f "$PWD/Cargo.toml" ] && grep -q 'name = "fastuse"' "$PWD/Cargo.toml" 2>/dev/null; then
    echo "$PWD"
    return 0
  fi
  return 1
}

install_prebuilt_if_available() {
  local os arch asset base_url url sums_url want got
  os="$(uname -s)"
  arch="$(uname -m)"
  if [ "$os" != "Darwin" ]; then
    if [ "$os" = "Linux" ]; then
      echo "==> Linux prebuilt tarballs are not yet shipped; building from source"
    fi
    return 1
  fi
  case "$arch" in
    arm64|aarch64) asset="fastuse-macos-arm64.tar.gz" ;;
    x86_64) asset="fastuse-macos-x86_64.tar.gz" ;;
    *) return 1 ;;
  esac
  if [ "$VERSION" = "latest" ]; then
    base_url="https://github.com/$REPO/releases/latest/download"
  else
    base_url="https://github.com/$REPO/releases/download/$VERSION"
  fi
  url="$base_url/$asset"
  sums_url="$base_url/SHA256SUMS"

  cleanup_tmp
  TMP_DIR="$(mktemp -d)"
  echo "==> checking prebuilt release ($asset, version=$VERSION)"
  if ! curl -fsSL "$url" -o "$TMP_DIR/$asset" 2>/dev/null; then
    cleanup_tmp
    return 1
  fi

  # Once the tarball downloads, SHA256SUMS verification is mandatory.
  if ! curl -fsSL "$sums_url" -o "$TMP_DIR/SHA256SUMS"; then
    echo "Error: failed to download SHA256SUMS from $sums_url; refusing unverified install." >&2
    exit 1
  fi
  want="$(tr -d '\r' < "$TMP_DIR/SHA256SUMS" | awk -v a="$asset" '{sub(/^\*/, "", $2); if ($2 == a) print $1}' | head -n 1)"
  got="$(sha256_file "$TMP_DIR/$asset")"
  if [ -z "$want" ] || [ "${#want}" -ne 64 ] || [ "$want" != "$got" ]; then
    echo "Error: SHA256 mismatch for $asset (expected '${want:-missing}', got '$got'). Refusing to install." >&2
    exit 1
  fi
  echo "==> checksum verified ($asset)"

  verify_tarball_safe "$TMP_DIR/$asset"
  mkdir -p "$TMP_DIR/x"
  tar -xzf "$TMP_DIR/$asset" -C "$TMP_DIR/x"
  if [ ! -f "$TMP_DIR/x/fastuse/fastuse" ]; then
    echo "Error: archive $asset did not contain expected fastuse/fastuse binary." >&2
    exit 1
  fi
  cp -f "$TMP_DIR/x/fastuse/fastuse" "$PREFIX_BIN/fastuse"
  chmod +x "$PREFIX_BIN/fastuse"
  cleanup_tmp
  return 0
}

ROOT=""
if ROOT="$(detect_root)"; then
  echo "==> using local fastuse source at $ROOT"
elif install_prebuilt_if_available; then
  echo "==> installed prebuilt binary to $PREFIX_BIN/fastuse"
else
  echo "==> no prebuilt release for $(uname -s)/$(uname -m); building from source"
  if ! command -v cargo >/dev/null 2>&1; then
    echo "Error: Rust (cargo) is required to build from source on $(uname -s)." >&2
    echo "Install Rust first:  curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y" >&2
    exit 1
  fi
  if [ -d "$SRC_DIR/.git" ]; then
    if [ -n "$(git -C "$SRC_DIR" status --porcelain)" ]; then
      echo "Warning: local edits detected in $SRC_DIR; skipping git reset/update and building existing tree." >&2
    elif [ "$VERSION" = "latest" ]; then
      git -C "$SRC_DIR" fetch --depth 1 origin main
      git -C "$SRC_DIR" checkout -B main origin/main
    else
      git -C "$SRC_DIR" fetch --depth 1 origin tag "$VERSION"
      git -C "$SRC_DIR" checkout --detach "$VERSION"
    fi
  else
    mkdir -p "$(dirname "$SRC_DIR")"
    if [ "$VERSION" = "latest" ]; then
      git clone --depth 1 "https://github.com/$REPO.git" "$SRC_DIR"
    else
      git clone --depth 1 --branch "$VERSION" "https://github.com/$REPO.git" "$SRC_DIR"
    fi
  fi
  ROOT="$SRC_DIR"
fi

if [ -n "$ROOT" ]; then
  echo "==> building fastuse (release, --locked)"
  (cd "$ROOT" && cargo build --release --locked)
  cp -f "$ROOT/target/release/fastuse" "$PREFIX_BIN/fastuse"
  chmod +x "$PREFIX_BIN/fastuse"
fi

# Ensure ~/.local/bin is in PATH for zsh/bash if needed
case ":${PATH}:" in
  *":$PREFIX_BIN:"*) ;;
  *)
    for rc in "$HOME/.zshrc" "$HOME/.bashrc"; do
      if [ -f "$rc" ] && ! grep -q "$PREFIX_BIN" "$rc" 2>/dev/null; then
        printf '\nexport PATH="%s:$PATH"\n' "$PREFIX_BIN" >> "$rc"
      fi
    done
    export PATH="$PREFIX_BIN:$PATH"
    ;;
esac

# `fastuse setup` is the single source of truth for MCP configs, skills, and Antigravity rules.
BIN="$PREFIX_BIN/fastuse"
"$BIN" --version
if [ "$NO_AGY" = "1" ]; then
  "$BIN" setup --no-agy
else
  "$BIN" setup
fi

echo ""
echo "Installed fastuse to: $BIN"
echo "Next steps:"
echo "  1. Open a connected browser (if needed):  fastuse browser-open"
echo "  2. Verify health & local models:          fastuse doctor && fastuse models"
echo "  3. Claude Code MCP add:                   claude mcp add fastuse \"$BIN\""
"$BIN" doctor || true
