#!/usr/bin/env bash
# One-command install for Sonn Client.
#
#   curl -fsSL https://raw.githubusercontent.com/sonn-audio/sonn-client/main/install.sh | sudo bash
#
# Downloads the release build for this machine's architecture, installs it to /usr/local/bin, and
# hands over to `sonn-client install` for the systemd part. Everything after this -- which server,
# which sound card, which room -- is configured from the audioserver, not here.
set -euo pipefail

REPO="${SONN_CLIENT_REPO:-sonn-audio/sonn-client}"
VERSION="${SONN_CLIENT_VERSION:-latest}"
BIN_DIR="${SONN_CLIENT_BIN_DIR:-/usr/local/bin}"
BIN_NAME="sonn-client"

die() {
  echo "error: $*" >&2
  exit 1
}

need() {
  command -v "$1" >/dev/null 2>&1 || die "$1 is required but not installed"
}

[ "$(id -u)" -eq 0 ] || die "run as root (sudo bash) -- the service and /usr/local/bin need it"
need curl
need tar

case "$(uname -s)" in
  Linux) ;;
  *) die "only Linux is supported" ;;
esac

# Pi 5/4/3 on a 64-bit OS report aarch64; a 32-bit Pi OS reports armv7l, and Pi 1 / Zero armv6l.
case "$(uname -m)" in
  x86_64 | amd64) TARGET="x86_64-unknown-linux-gnu" ;;
  aarch64 | arm64) TARGET="aarch64-unknown-linux-gnu" ;;
  armv7l | armv7) TARGET="armv7-unknown-linux-gnueabihf" ;;
  armv6l | arm) TARGET="arm-unknown-linux-gnueabihf" ;;
  *) die "unsupported architecture: $(uname -m)" ;;
esac

# GitHub answers 5xx and times out now and then, and when it is in trouble it accepts the connection
# and then never answers. curl --retry tries again on the former; the connect timeout and the per-call
# limits the callers pass bound the latter, so the script always ends, with a message, instead of
# hanging in a stalled transfer forever.
fetch() {
  curl -fsSL --connect-timeout 10 --retry 2 --retry-delay 2 "$@"
}

# The release page redirect carries the tag and is not rate-limited; the API is, at 60 unauthenticated
# calls an hour per address, which a houseful of speakers behind one NAT reaches. Try the page first
# and fall back to the API. Neither failing is caught by set -e: an empty answer is handled below.
latest_tag() {
  local tag
  tag="$(fetch --max-time 10 -o /dev/null -w '%{url_effective}' "https://github.com/${REPO}/releases/latest" 2>/dev/null |
    sed -n 's#.*/releases/tag/\([^/?]*\).*#\1#p')" || true
  if [ -z "$tag" ]; then
    tag="$(fetch --max-time 10 "https://api.github.com/repos/${REPO}/releases/latest" 2>/dev/null |
      sed -n 's/.*"tag_name": *"\([^"]*\)".*/\1/p' | head -n1)" || true
  fi
  printf '%s' "$tag"
}

if [ "$VERSION" = "latest" ]; then
  echo "Resolving latest release of ${REPO}..."
  VERSION="$(latest_tag)"
  [ -n "$VERSION" ] || die "could not resolve the latest release of ${REPO}: GitHub did not answer (check https://www.githubstatus.com). Retry later, or pick a release from https://github.com/${REPO}/releases and run again with SONN_CLIENT_VERSION=vX.Y.Z"
fi
VERSION="${VERSION#v}"

ASSET="${BIN_NAME}-${VERSION}-${TARGET}.tar.gz"
URL="https://github.com/${REPO}/releases/download/v${VERSION}/${ASSET}"

TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT

echo "Downloading ${ASSET}..."
# No fixed limit on the download, the binary is a few MB and links differ; a transfer that stays under
# 1 KB/s for 30 seconds is a stalled one and gets retried.
fetch --speed-limit 1024 --speed-time 30 "$URL" -o "${TMP}/${ASSET}" || die "download failed: ${URL}"
tar -xzf "${TMP}/${ASSET}" -C "$TMP"
[ -f "${TMP}/${BIN_NAME}" ] || die "archive did not contain ${BIN_NAME}"

# Installed to a temporary name first and moved into place: an atomic rename means a running service
# is never handed a half-written binary.
install -m 0755 "${TMP}/${BIN_NAME}" "${BIN_DIR}/.${BIN_NAME}.new"
mv -f "${BIN_DIR}/.${BIN_NAME}.new" "${BIN_DIR}/${BIN_NAME}"
echo "Installed ${BIN_DIR}/${BIN_NAME} (${VERSION})"

# The binary links against ALSA's library, and a minimal image (DietPi, a container, a server
# install) does not carry it: the client then cannot even start to say so. Checked before the first
# run, and installed where there is a package manager this script knows.
has_alsa() {
  if command -v ldconfig >/dev/null 2>&1 && ldconfig -p 2>/dev/null | grep -q 'libasound\.so\.2'; then
    return 0
  fi
  local lib
  for lib in /usr/lib/libasound.so.2 /usr/lib/*/libasound.so.2 /lib/*/libasound.so.2; do
    [ -e "$lib" ] && return 0
  done
  return 1
}

if ! has_alsa; then
  echo "Installing the ALSA library (libasound2)..."
  if command -v apt-get >/dev/null 2>&1; then
    export DEBIAN_FRONTEND=noninteractive
    apt-get update -qq || true
    # Newer Debian and Ubuntu name the package libasound2t64; older ones libasound2.
    apt-get install -y -qq libasound2t64 >/dev/null 2>&1 || apt-get install -y -qq libasound2 >/dev/null ||
      die "could not install libasound2; install it and run this again"
  elif command -v dnf >/dev/null 2>&1; then
    dnf install -y -q alsa-lib || die "could not install alsa-lib; install it and run this again"
  elif command -v pacman >/dev/null 2>&1; then
    pacman -S --noconfirm --needed alsa-lib >/dev/null || die "could not install alsa-lib; install it and run this again"
  elif command -v apk >/dev/null 2>&1; then
    die "this is a musl system (Alpine); the release builds need glibc and will not run here"
  else
    die "the ALSA library (libasound.so.2) is missing; install it with your package manager and run this again"
  fi
  has_alsa || die "the ALSA library (libasound.so.2) is still missing after installing it"
fi

"${BIN_DIR}/${BIN_NAME}" install

cat <<'EOF'

Done. Sound cards on this device:
EOF
"${BIN_DIR}/${BIN_NAME}" devices || true

cat <<'EOF'

The device is now looking for your audioserver over mDNS. Open the server's admin UI, find this
client under its devices, pick a sound card and assign it to a zone. Nothing else needs to be
installed or configured here.

Logs:    journalctl -u sonn-client -f
Restart: systemctl restart sonn-client
EOF
