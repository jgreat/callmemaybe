#!/usr/bin/env bash
# Install the pinned lint binaries used by scripts/lint.sh into /usr/local/bin.
set -euo pipefail

HADOLINT_VERSION=2.15.1
ACTIONLINT_VERSION=1.7.12
CARGO_DENY_VERSION=0.22.3

case "$(uname -m)" in
  x86_64)        hl_arch=x86_64; al_arch=amd64; cd_arch=x86_64 ;;
  aarch64|arm64) hl_arch=arm64;  al_arch=arm64; cd_arch=aarch64 ;;
  *) echo "unsupported architecture: $(uname -m)" >&2; exit 1 ;;
esac

tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT

curl -fsSL -o "$tmp/hadolint" \
  "https://github.com/hadolint/hadolint/releases/download/v${HADOLINT_VERSION}/hadolint-linux-${hl_arch}"
sudo install -m 0755 "$tmp/hadolint" /usr/local/bin/hadolint

curl -fsSL \
  "https://github.com/rhysd/actionlint/releases/download/v${ACTIONLINT_VERSION}/actionlint_${ACTIONLINT_VERSION}_linux_${al_arch}.tar.gz" \
  | tar -xz -C "$tmp" actionlint
sudo install -m 0755 "$tmp/actionlint" /usr/local/bin/actionlint

cd_name="cargo-deny-${CARGO_DENY_VERSION}-${cd_arch}-unknown-linux-musl"
curl -fsSL \
  "https://github.com/EmbarkStudios/cargo-deny/releases/download/${CARGO_DENY_VERSION}/${cd_name}.tar.gz" \
  | tar -xz -C "$tmp" "${cd_name}/cargo-deny"
sudo install -m 0755 "$tmp/${cd_name}/cargo-deny" /usr/local/bin/cargo-deny

hadolint --version
actionlint --version | head -1
cargo-deny --version
