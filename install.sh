#!/bin/sh
# Muistio installer for Linux and macOS.
#
#   curl -fsSL https://raw.githubusercontent.com/muistio-dev/muistio/main/install.sh | sh
#
# Downloads the release binary for this machine, checks its SHA-256, and puts
# it in ~/.local/bin (or $MUISTIO_BIN_DIR). No Rust, no compiler, no sudo.
# MUISTIO_VERSION=v0.1.0 picks a release; the default is the latest.
set -eu

repo="muistio-dev/muistio"
bin_dir="${MUISTIO_BIN_DIR:-$HOME/.local/bin}"

say() { printf '%s\n' "$*"; }
die() { printf 'muistio install: %s\n' "$*" >&2; exit 1; }
have() { command -v "$1" >/dev/null 2>&1; }

have curl || die "curl is needed (sudo apt install curl)"
have tar || die "tar is needed"

case "$(uname -s)" in
  Linux) os="unknown-linux-gnu" ;;
  Darwin) os="apple-darwin" ;;
  *) die "this script covers Linux and macOS; on Windows run in PowerShell: irm https://raw.githubusercontent.com/$repo/main/install.ps1 | iex" ;;
esac
case "$(uname -m)" in
  x86_64 | amd64) arch="x86_64" ;;
  aarch64 | arm64) arch="aarch64" ;;
  *) die "no release binary for $(uname -m); build from source: cargo install --git https://github.com/$repo --locked" ;;
esac
target="$arch-$os"

version="${MUISTIO_VERSION:-}"
if [ -z "$version" ]; then
  # The redirect of /releases/latest names the tag; no API call, no rate limit.
  url=$(curl -fsSLI -o /dev/null -w '%{url_effective}' "https://github.com/$repo/releases/latest") \
    || die "could not reach GitHub"
  version="${url##*/}"
  case "$version" in
    v[0-9]*) ;;
    *) die "no release found; build from source: cargo install --git https://github.com/$repo --locked" ;;
  esac
fi

name="muistio-$version-$target"
base="https://github.com/$repo/releases/download/$version"
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT INT TERM

say "Downloading $name"
curl -fsSL -o "$tmp/$name.tar.gz" "$base/$name.tar.gz" || die "download failed: $base/$name.tar.gz"
curl -fsSL -o "$tmp/$name.tar.gz.sha256" "$base/$name.tar.gz.sha256" || die "checksum download failed"

want=$(cut -d' ' -f1 < "$tmp/$name.tar.gz.sha256")
if have sha256sum; then
  got=$(sha256sum "$tmp/$name.tar.gz" | cut -d' ' -f1)
elif have shasum; then
  got=$(shasum -a 256 "$tmp/$name.tar.gz" | cut -d' ' -f1)
else
  die "sha256sum or shasum is needed to check the download"
fi
[ -n "$want" ] && [ "$want" = "$got" ] || die "checksum mismatch: the download is not what the release published"

tar -xzf "$tmp/$name.tar.gz" -C "$tmp"
mkdir -p "$bin_dir"
# Write beside the target and rename, so a running muistio is never half replaced.
cp "$tmp/$name/muistio" "$bin_dir/.muistio.new"
chmod 755 "$bin_dir/.muistio.new"
mv -f "$bin_dir/.muistio.new" "$bin_dir/muistio"

say "Installed $("$bin_dir/muistio" --version) to $bin_dir/muistio"

case ":$PATH:" in
  *":$bin_dir:"*) run="muistio" ;;
  *)
    run="$bin_dir/muistio"
    say ""
    say "$bin_dir is not on your PATH. Add it (then open a new terminal):"
    say "  echo 'export PATH=\"$bin_dir:\$PATH\"' >> ~/.profile"
    ;;
esac

say ""
say "Next, connect it to your agent:"
say "  $run install     # Claude Code; --agent codex|gemini|cursor for the others"
say "  $run doctor      # check the setup"
