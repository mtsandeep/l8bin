#!/usr/bin/env bash
set -euo pipefail

REPO="mtsandeep/l8bin"
L8B_IN="${L8B_IN:-https://l8b.in}"
CHANGELOG_URL="${CHANGELOG_URL:-https://github.com/${REPO}/releases}"
VPS_SETUP_URL="${VPS_SETUP_URL:-https://gist.github.com/mtsandeep/fbcfe30351d78b8ff9ec9d3c75354ec6}"

# Digest-pinned third-party images (multi-arch lists). Bump tag AND digest together.
DEBIAN_IMAGE="${DEBIAN_IMAGE:-debian:trixie-slim@sha256:a72b4433de1cf7d6bae0c4cee74d0547f58601a643b3375f070c51600d63b6b2}"
CADDY_IMAGE="${CADDY_IMAGE:-caddy:2.11.2-alpine@sha256:834468128c7696cec0ceea6172f7d692daf645ae51983ca76e39da54a97c570d}"

# -- Colors ------------------------------------------------------------------
RED='\033[0;31m'
GREEN='\033[0;32m'
YELLOW='\033[1;33m'
CYAN='\033[0;36m'
PURPLE='\033[0;35m'
BOLD='\033[1m'
DIM='\033[2m'
NC='\033[0m'

info()  { echo -e "${GREEN}==> ${NC}$1"; }
warn()  { echo -e "${YELLOW}==> ${NC}$1"; }
error() { echo -e "${RED}Error:${NC} $1" >&2; }
die()   { error "$1"; exit 1; }

_tty_read() {
  if [ ! -t 0 ] && [ -t 1 ]; then
    read -r "$@" < /dev/tty
  else
    read -r "$@"
  fi
}

prompt() {
  local msg="$1" var="$2" default="${3:-}"
  # Non-interactive override: L8B_INPUT_<VAR>=value answers this prompt.
  local preset
  preset=$(eval 'printf "%s" "${L8B_INPUT_'"${var}"':-}"')
  if [ -n "$preset" ]; then
    eval "$var=\"$preset\""
    info "$msg: $preset (from L8B_INPUT_${var})"
    return
  fi
  if [ "${_L8B_HEADLESS:-0}" = 1 ]; then
    eval "$var=\"$default\""
    info "$msg: ${default:-(none)} (default, non-interactive)"
    return
  fi
  if [ -n "$default" ]; then
    echo -ne "${CYAN}${msg}${NC} [${default}]: "
  else
    echo -ne "${CYAN}${msg}${NC}: "
  fi
  local value
  _tty_read value
  eval "$var=\"${value:-$default}\""
}

prompt_yes() {
  local msg="$1" default="${2:-n}"
  if [ "${L8B_NO_RESTART:-0}" = "1" ] && [[ "$msg" == Restart* ]]; then
    info "$msg: no (L8B_NO_RESTART=1)"
    return 1
  fi
  if [ "${L8B_YES:-0}" = "1" ]; then
    info "$msg: yes (L8B_YES=1)"
    return 0
  fi
  if [ "${_L8B_HEADLESS:-0}" = 1 ]; then
    info "$msg: $default (default, non-interactive)"
    [ "$default" = y ] && return 0
    return 1
  fi
  local yn
  echo -ne "${CYAN}${msg}${NC} [${default}]: "
  _tty_read yn
  yn="${yn:-$default}"
  [[ "$yn" =~ ^[Yy]$ ]]
}

# -- Platform detection -----------------------------------------------------
detect_platform() {
  case "$(uname -s)" in
    Linux)            echo "linux" ;;
    Darwin)           echo "macos" ;;
    MINGW*|MSYS*|CYGWIN*) echo "windows" ;;
    *)                die "Unsupported OS: $(uname -s)" ;;
  esac
}

detect_arch() {
  case "$(uname -m)" in
    x86_64|amd64) echo "x86_64" ;;
    aarch64|arm64) echo "aarch64" ;;
    *) die "Unsupported architecture: $(uname -m)" ;;
  esac
}

is_windows() { [ "$(detect_platform)" = "windows" ]; }
is_linux()   { [ "$(detect_platform)" = "linux" ]; }

# -- Helpers -----------------------------------------------------------------
require_cmd() {
  command -v "$1" &>/dev/null || die "'$1' is required but not installed"
}

# Install Docker via the official get.docker.com script (repo + compose plugin).
install_docker() {
  info "Installing Docker via get.docker.com (can take a few minutes)..."
  if ! curl -fsSL https://get.docker.com | sh; then
    error "Docker installation failed."
    return 1
  fi
  systemctl enable --now docker 2>/dev/null || true
}

ensure_docker() {
  # Run-once: install flows redirect to update flows which re-invoke these.
  [ "${_L8B_DOCKER:-0}" = 1 ] && return 0
  if command -v docker &>/dev/null; then
    info "Docker found: $(docker --version)"
    _L8B_DOCKER=1
    ensure_docker_access
    return
  fi

  echo ""
  warn "Docker is required but not installed."
  if is_linux && [ "$(id -u)" -eq 0 ]; then
    echo ""
    echo "  Install it now with the official script, or set it up yourself."
    echo "  For a full VPS bootstrap (ssh keys, firewall, fail2ban + Docker):"
    echo "    ${VPS_SETUP_URL}"
    echo ""
    if prompt_yes "Install Docker now?" y && install_docker && command -v docker &>/dev/null; then
      info "Docker installed: $(docker --version)"
      _L8B_DOCKER=1
      if [ -n "${SUDO_USER:-}" ] && [ "${SUDO_USER}" != "root" ]; then
        # get.docker.com adds nobody to the docker group.
        if ! id -nG "$SUDO_USER" 2>/dev/null | grep -qw docker; then
          usermod -aG docker "$SUDO_USER" \
            && info "Added '$SUDO_USER' to the docker group — re-login to use docker without sudo."
        fi
        if ! prompt_yes "Continue as root? (y: /opt/litebin, n: re-run as '$SUDO_USER' in ~/litebin)" y; then
          info "Log out & back in as '$SUDO_USER' (activates the docker group), then re-run:"
          echo "    curl -fsSL ${L8B_IN} | bash -s ${L8B_CMD}"
          exit 0
        fi
      fi
      ensure_docker_access
      return
    fi
  elif is_linux; then
    echo ""
    echo "  Keep this user install (~/litebin) — install Docker first:"
    echo "    curl -fsSL https://get.docker.com | sudo sh"
    echo "    sudo usermod -aG docker $(id -un)   # get.docker.com adds nobody"
    echo "  Log out & back in, then re-run this installer as your user."
    echo ""
    echo "  Or run it all as root (installs to /opt/litebin; updates need root):"
    echo "    curl -fsSL ${L8B_IN} | sudo bash -s master"
  fi

  echo ""
  error "Install Docker, then re-run this installer:"
  if is_linux; then
    echo "    Quick:  curl -fsSL https://get.docker.com | sh"
  fi
  echo "    Docs:   https://docs.docker.com/engine/install/"
  if is_linux; then
    echo ""
    echo "  Full VPS bootstrap (security + Docker): ${VPS_SETUP_URL}"
  fi
  exit 1
}

ensure_docker_compose() {
  [ "${_L8B_COMPOSE:-0}" = 1 ] && return 0
  if docker compose version &>/dev/null 2>&1; then
    _L8B_COMPOSE=1
    info "Docker Compose available: $(docker compose version --short 2>/dev/null || echo 'ok')"
  else
    die "Docker Compose is not available. Install Docker Compose plugin: https://docs.docker.com/compose/install/"
  fi
}

# Daemon preflight — 'docker --version' passes without socket access.
ensure_docker_access() {
  docker ps &>/dev/null && return 0
  echo ""
  if ! is_linux; then
    die "Docker is installed but the daemon is unreachable — is Docker running?"
  fi
  if [ ! -S /var/run/docker.sock ]; then
    sleep 2 && docker ps &>/dev/null && return 0 # daemon warmup
    die "Docker daemon is not running (no /var/run/docker.sock). Start it: sudo systemctl start docker"
  fi
  if [ "$(id -u)" -eq 0 ]; then
    die "Docker daemon refused a root connection — check: systemctl status docker"
  fi
  error "User '$(id -un)' can't reach the Docker daemon."
  echo "  Fix (group changes need a NEW login session):"
  echo "    sudo usermod -aG docker $(id -un)"
  echo "  Re-login (or: newgrp docker), then re-run."
  exit 1
}

# True when systemd already has our CPUWeight/MemoryLow properties on a unit.
_unit_has_props() {
  local unit="$1" expected="$2"
  command -v systemctl >/dev/null 2>&1 || return 1
  local got
  got=$(systemctl show -p CPUWeight -p MemoryLow --value "$unit" 2>/dev/null | tr '\n' ' ' | sed 's/ *$//') || return 1
  [ "$got" = "$expected" ]
}

_daemons_already_hardened() {
  _unit_has_props docker.service "2000 157286400" || return 1
  if systemctl list-unit-files containerd.service >/dev/null 2>&1; then
    _unit_has_props containerd.service "2000 104857600" || return 1
  fi
  local ssh_w=""
  ssh_w=$(systemctl show -p CPUWeight --value ssh.service 2>/dev/null || true)
  [ "$ssh_w" = "1000" ] || ssh_w=$(systemctl show -p CPUWeight --value sshd.service 2>/dev/null || true)
  [ "$ssh_w" = "1000" ]
}

# Daemon resource protection — docs/architecture/resource-protection.md.
harden_daemons() {
  [ "${_L8B_HARDENED:-0}" = 1 ] && return 0
  _L8B_HARDENED=1
  is_linux || return 0
  if [ "$(id -u)" -ne 0 ]; then
    _daemons_already_hardened && return 0
    warn "Daemon resource protection needs root — skipped. Apply later with:"
    echo "    sudo systemctl set-property docker.service CPUWeight=2000 MemoryLow=150M"
    echo "    sudo systemctl set-property containerd.service CPUWeight=2000 MemoryLow=100M"
    echo "    sudo systemctl set-property ssh.service CPUWeight=1000"
    return 0
  fi
  if ! systemctl set-property --no-ask-password docker.service CPUWeight=2000 MemoryLow=150M >/dev/null 2>&1; then
    warn "could not apply docker.service resource protection"
  fi
  systemctl set-property --no-ask-password containerd.service CPUWeight=2000 MemoryLow=100M >/dev/null 2>&1 || true
  systemctl set-property --no-ask-password ssh.service CPUWeight=1000 >/dev/null 2>&1 \
    || systemctl set-property --no-ask-password sshd.service CPUWeight=1000 >/dev/null 2>&1 || true
}

# Best-effort public IP detection (empty string if all probes fail).
detect_public_ip() {
  local ip
  ip=$(curl -sf --connect-timeout 3 --max-time 5 https://api.ipify.org 2>/dev/null \
    || curl -sf --connect-timeout 3 --max-time 5 https://checkip.amazonaws.com 2>/dev/null \
    || curl -sf --connect-timeout 3 --max-time 5 https://ipv4.icanhazip.com 2>/dev/null \
    || echo "")
  echo "$ip" | tr -d '[:space:]'
}

get_latest_release() {
  if [ -n "${L8B_RELEASE_DIR:-}" ]; then
    echo "local"
    return
  fi
  # Version pin: L8B_VERSION=v0.x.x selects that release instead of "latest" (any mode).
  if [ -n "${L8B_VERSION:-}" ]; then
    local tag
    tag=$(normalize_release_tag "$L8B_VERSION")
    [ -z "$tag" ] && die "L8B_VERSION is set but empty"
    verify_release_exists "$tag"
    echo "$tag"
    return
  fi
  local response
  response=$(curl -sf "https://api.github.com/repos/${REPO}/releases/latest" 2>&1) || true
  if [ -z "$response" ]; then
    die "Could not fetch latest release from GitHub. Check that https://github.com/${REPO}/releases exists and has at least one release."
  fi
  local tag
  if command -v jq &>/dev/null; then
    tag=$(echo "$response" | jq -r '.tag_name')
  else
    # Fallback: grep the tag_name from JSON
    tag=$(echo "$response" | grep -o '"tag_name": *"[^"]*"' | head -1 | cut -d'"' -f4)
  fi
  if [ -z "$tag" ] || [ "$tag" = "null" ]; then
    die "No releases found at https://github.com/${REPO}/releases. At least one release must be published before running the installer."
  fi
  echo "$tag"
}

normalize_release_tag() {
  local tag="${1//[[:space:]]/}"
  [ -z "$tag" ] && return 0
  echo "v${tag#[vV]}"
}

# Semver-ish compare: 0 equal, 1 a newer, 2 b newer (pre-release < release).
version_cmp() {
  local a="${1#v}" b="${2#v}"
  local acore="${a%%-*}" bcore="${b%%-*}"
  local apre="${a#*-}" bpre="${b#*-}"
  local IFS='.'
  read -r -a A <<< "$acore"
  read -r -a B <<< "$bcore"
  unset IFS
  local i d
  for i in 0 1 2 3; do
    d=$(( ${A[i]:-0} - ${B[i]:-0} ))
    if [ "$d" -ne 0 ]; then
      [ "$d" -gt 0 ] && echo 1 || echo 2
      return
    fi
  done
  [ "$apre" = "$a" ] && [ "$bpre" = "$b" ] && { echo 0; return; }
  [ "$apre" = "$a" ] && { echo 1; return; }
  [ "$bpre" = "$b" ] && { echo 2; return; }
  echo 0
}

verify_release_exists() {
  local tag="$1"
  [ -n "${L8B_RELEASE_DIR:-}" ] && return 0
  local response
  if ! response=$(curl -sf "https://api.github.com/repos/${REPO}/releases/tags/${tag}" 2>/dev/null) \
    || ! grep -q '"tag_name"' <<<"$response"; then
    die "Release ${tag} not found. Check available releases at ${CHANGELOG_URL}"
  fi
}

# Download a release asset, verify its SHA-256, then replace the destination.
download_and_verify() {
  local url="$1" dest="$2" name="$3"

  if [ -n "${L8B_RELEASE_DIR:-}" ]; then
    local src="${L8B_RELEASE_DIR}/$(basename "$url")"
    [ -f "$src" ] || die "Local release file not found: $src"
    info "Using local ${name}..."
    cp "$src" "$dest"
    return
  fi

  local tmp="${dest}.download.$$"

  info "Downloading ${name}..."
  if ! curl -sfL "$url" -o "$tmp"; then
    rm -f "$tmp"
    die "Download failed: ${url}"
  fi

  local checksum_cmd=""
  if command -v sha256sum &>/dev/null; then
    checksum_cmd="sha256sum"
  elif command -v shasum &>/dev/null; then
    checksum_cmd="shasum -a 256"
  else
    rm -f "$tmp"
    die "Neither sha256sum nor shasum is available — cannot verify ${name}. Install coreutils (or perl) and re-run."
  fi

  local checksums expected
  checksums=$(curl -sfL "${url%/*}/checksums.txt" || true)
  # checksums.txt lines are "<hash>  <platform>/<file>" (sometimes bare "<file>").
  expected=$(echo "$checksums" | grep "[/[:space:]*]$(basename "$url")\$" | cut -d' ' -f1 || true)
  if [ -z "$expected" ]; then
    rm -f "$tmp"
    die "No checksum for $(basename "$url") in ${url%/*}/ — refusing to install ${name} unverified."
  fi

  local actual
  actual=$($checksum_cmd "$tmp" | cut -d' ' -f1)
  if [ "$expected" != "$actual" ]; then
    rm -f "$tmp"
    die "Checksum mismatch for ${name}! Expected: ${expected}, Got: ${actual}"
  fi
  info "Checksum verified."

  mv -f "$tmp" "$dest"
}

base64_encode() {
  base64 -w0 2>/dev/null || base64 | tr -d '\r\n'
}

base64_decode() {
  base64 -d 2>/dev/null || base64 --decode
}

unpack_cert_bundle() {
  local dir="$1"
  awk -v dir="$dir" '
    /-----BEGIN CERTIFICATE-----/ { count++; if (count==1) file="ca.pem"; else file="agent.pem" }
    /-----BEGIN.*PRIVATE KEY-----/ { file="agent-key.pem" }
    file { print > dir"/"file }
  '
}

# Unpack a base64+gzip cert bundle from stdin into $1 and sanity-check it.
apply_cert_bundle() {
  local certs_dir="$1"
  base64_decode | gunzip | unpack_cert_bundle "$certs_dir"
  chmod 600 "${certs_dir}/agent-key.pem"
  [ -f "${certs_dir}/ca.pem" ] || die "ca.pem not found in cert bundle"
  [ -f "${certs_dir}/agent.pem" ] || die "agent.pem not found in cert bundle"
  [ -f "${certs_dir}/agent-key.pem" ] || die "agent-key.pem not found in cert bundle"
}

# Print a cert bundle plus the agent-side command that consumes it.
print_cert_bundle() {
  echo -e "    ${CYAN}${1}${NC}"
  echo ""
  echo -e "  Run this on your agent server:"
  echo ""
  echo -e "    ${DIM}${2}${NC}"
  echo ""
}

# Configure OS firewall for a role: master | agent [agent_port]
configure_ufw() {
  local role="${1:-}"
  local agent_port="${2:-5083}"
  if ! command -v ufw &>/dev/null; then
    if [ "$role" = "agent" ]; then
      warn "UFW not found. Open 80/tcp + 443/tcp+udp + ${agent_port}/tcp on your"
      warn "firewall, and allow RFC 1918 → 80/443 (Docker hairpin)."
    else
      warn "UFW not found. Open 80/tcp + 443/tcp+udp on your firewall, and"
      warn "allow RFC 1918 → 80/443 (same-host app traffic; Docker hairpin)."
    fi
    return
  fi

  info "Opening required ports..."
  # Docker hairpin: containers reach caddy via the host's 80/443 — allow all RFC 1918.
  for cidr in 10.0.0.0/8 172.16.0.0/12 192.168.0.0/16; do
    ufw allow from "$cidr" to any port 80,443 proto tcp >/dev/null
    ufw allow from "$cidr" to any port 443 proto udp >/dev/null
  done
  case "$role" in
    master)
      ufw allow 80/tcp
      ufw allow 443/tcp
      ufw allow 443/udp
      info "Ports 80, 443 opened."
      ;;
    agent)
      ufw allow 80/tcp
      ufw allow 443/tcp
      ufw allow 443/udp
      ufw allow "${agent_port}/tcp"
      info "Ports 80, 443, ${agent_port} opened."
      ;;
    *)
      warn "Unknown firewall role '${role}'; skipping UFW rules."
      ;;
  esac
}

# -- Path helpers -----------------------------------------------------------
# Home dir of the user who invoked sudo, if any (empty + rc 1 otherwise).
sudo_user_home() {
  [ -n "${SUDO_USER:-}" ] && [ "${SUDO_USER}" != "root" ] || return 1
  if command -v getent &>/dev/null; then
    getent passwd "$SUDO_USER" | cut -d: -f6
  elif [ -d "/home/${SUDO_USER}" ]; then
    echo "/home/${SUDO_USER}"
  else
    return 1
  fi
}

# Find a LiteBin install dir (/opt/litebin, ~/litebin, sudo user's ~/litebin).
# $1 = marker inside the dir ("" = the dir itself); echoes dir or rc 1.
find_l8b_dir() {
  local marker="${1:-}" dir sudo_home
  if [ -n "${L8B_DIR:-}" ]; then
    if [ -z "$marker" ] && [ -d "$L8B_DIR" ] || [ -n "$marker" ] && [ -e "${L8B_DIR}/${marker}" ]; then
      echo "$L8B_DIR"
      return 0
    fi
  fi
  for dir in "/opt/litebin" "${HOME}/litebin"; do
    if [ -z "$marker" ] && [ -d "$dir" ] || [ -n "$marker" ] && [ -e "${dir}/${marker}" ]; then
      echo "$dir"
      return 0
    fi
  done
  # sudo without /opt: check the invoking user's home (e.g. install was non-root)
  if sudo_home=$(sudo_user_home); then
    dir="${sudo_home}/litebin"
    if [ -z "$marker" ] && [ -d "$dir" ] || [ -n "$marker" ] && [ -e "${dir}/${marker}" ]; then
      echo "$dir"
      return 0
    fi
  fi
  return 1
}

find_install_dir() {
  local not_found_msg="${1:-LiteBin installation not found. Run the setup first.}"
  local dir
  if ! dir=$(find_l8b_dir ""); then
    error "$not_found_msg"
    error "Looked in /opt/litebin and ${HOME}/litebin."
    die "Run the installer as the same user that installed LiteBin (avoid sudo if you installed as a normal user)."
  fi
  echo "$dir"
}

# Die clearly when the install dir isn't writable by the current user.
# $1=dir $2=action phrase $3=rerun subcommand.
require_writable() {
  local dir="$1" action="${2:-the update}" rerun="${3:-update}"
  if [ -w "$dir" ]; then
    return 0
  fi
  error "LiteBin is installed at ${dir} (owned by root)."
  error "Current user '$(id -un)' can't write to it — ${action} needs root."
  echo    "" >&2
  die "Re-run as root:  curl -fsSL ${L8B_IN} | sudo bash -s ${rerun}"
}

find_certs_dir() {
  local install_dir="$1"
  # Root installs keep certs under /etc; user installs keep them next to the install dir.
  if [ "$install_dir" = "/opt/litebin" ]; then
    echo "/etc/litebin/certs"
  else
    echo "${install_dir}/certs"
  fi
}

# Resolve master install dir (docker-compose.yml present). Empty if none.
detect_master_dir() {
  find_l8b_dir "docker-compose.yml" || true
}

is_agent_installed() {
  docker ps -a --format '{{.Names}}' 2>/dev/null | grep -q "^litebin-agent$" \
    || [ -d "${HOME}/litebin/agent" ] \
    || [ -d "/opt/litebin/agent" ]
}

is_agent_running() {
  docker ps --format '{{.Names}}' 2>/dev/null | grep -q "^litebin-agent$"
}

# Parent install dir for an agent (contains agent/ and usually .version).
detect_agent_dir() {
  find_l8b_dir "agent" || true
}

read_install_version() {
  local dir="$1"
  if [ -n "$dir" ] && [ -f "${dir}/.version" ]; then
    tr -d '[:space:]' < "${dir}/.version"
  fi
}

# Cert management is master-only. Die with a clear message on agent-only hosts.
require_master_for_certs() {
  local master_dir
  master_dir=$(detect_master_dir)
  if [ -n "$master_dir" ]; then
    echo "$master_dir"
    return
  fi
  if is_agent_installed; then
    die "Certificate management must be run on the master server (this host looks like an agent).
  On the master: curl -fsSL ${L8B_IN} | bash -s certs"
  fi
  die "LiteBin master not found. Run master setup first, then: curl -fsSL ${L8B_IN} | bash -s certs"
}

# Stop and remove a container if it exists (idempotent).
remove_container() {
  docker stop "$1" 2>/dev/null || true
  docker rm "$1" 2>/dev/null || true
}

# Host port the agent publishes; last colon-field of the first mapping survives
# IPv6 lines ("[::]:5099"). 5083 default on first run.
agent_published_port() {
  local port
  port=$(docker port litebin-agent 2>/dev/null | head -1 | awk -F: '{print $NF}' || true)
  echo "${port:-5083}"
}

ensure_agent_network() {
  if ! docker network ls --format '{{.Name}}' | grep -q "^litebin-network$"; then
    docker network create litebin-network >/dev/null
  fi
}

run_agent_container() {
  local install_dir="$1" certs_dir="$2" agent_port="$3"
  ensure_agent_network
  docker run -d \
    --name litebin-agent \
    --restart unless-stopped \
    --oom-score-adj -300 \
    --cpu-shares 26214 \
    --memory-reservation 28m \
    --log-driver json-file \
    --log-opt max-size=10m \
    --log-opt max-file=3 \
    --network litebin-network \
    --env-file "${install_dir}/agent/.env" \
    -v /var/run/docker.sock:/var/run/docker.sock \
    -v "${certs_dir}":/certs:ro \
    -v litebin-agent-data:/etc/litebin/data \
    -v "${install_dir}/projects:/app/projects" \
    -p "${agent_port}:8443" \
    litebin-agent
}

run_agent_caddy() {
  local install_dir="${1:-}"
  ensure_agent_network
  local -a mounts=(
    -v litebin-agent-caddy-data:/data
    -v litebin-agent-caddy-config:/config
    -v litebin-agent-caddy-root:/root/.local/share/caddy
  )
  [ -n "$install_dir" ] && [ -f "${install_dir}/agent/Caddyfile" ] && mounts+=(-v "${install_dir}/agent/Caddyfile:/etc/caddy/Caddyfile:ro")
  remove_container litebin-agent-caddy
  docker run -d \
    --name litebin-agent-caddy \
    --restart unless-stopped \
    --oom-score-adj -300 \
    --cpu-shares 26214 \
    --memory-reservation 30m \
    --log-driver json-file \
    --log-opt max-size=25m \
    --log-opt max-file=3 \
    --network litebin-network \
    -p 80:80 \
    -p 443:443 \
    -p 443:443/udp \
    "${mounts[@]}" \
    "${CADDY_IMAGE}"
}

# Bootstrap Caddyfile — read only at container boot; the orchestrator replaces
# the live config via its admin API on startup.
generate_caddyfile() {
  cat > "$1" <<'CADDYFILE'
{
	admin 0.0.0.0:2019
}

# All dashboard-host traffic (API + SPA) goes to the orchestrator, which routes
# API paths itself and proxies the rest to the dashboard.
{$DASHBOARD_SUBDOMAIN}.{$DOMAIN} {
	reverse_proxy litebin-orchestrator:5080
}
CADDYFILE
}

# Refresh the bootstrap Caddyfile if the template changed. Never restarts
# caddy here — that would drop orchestrator-pushed routes until the next sync.
refresh_caddyfile_if_changed() {
  local install_dir="$1" tmp
  tmp=$(mktemp)
  generate_caddyfile "$tmp"
  if ! diff -q "$tmp" "${install_dir}/Caddyfile" >/dev/null 2>&1; then
    echo ""
    warn "Caddyfile updated for this version:"
    diff -u --label "installed" --label "new" "${install_dir}/Caddyfile" "$tmp" || true
    cp "$tmp" "${install_dir}/Caddyfile"
    info "Caddyfile refreshed — caddy picks it up on its next restart"
  fi
  rm -f "$tmp"
}

# Diff an installed file vs a fresh one, offer to apply (no-op if identical).
# $1=tmp $2=installed $3=label $4/$5=skip fn (warn/info) + message.
offer_generated_file() {
  local tmp="$1" installed="$2" label="$3" skip_fn="${4:-warn}" skip_msg="${5:-Skipped.}"
  diff -q "$tmp" "$installed" >/dev/null 2>&1 && return 0
  echo ""
  warn "${label} needs to be updated in this version:"
  echo ""
  echo -e "  ${DIM}+ added, - removed:${NC}"
  diff -u --label "installed" --label "new" "$installed" "$tmp" || true
  echo ""
  echo -e "  Review the changelog for details: ${DIM}${CHANGELOG_URL}${NC}"
  echo ""
  if prompt_yes "Apply these changes?"; then
    cp "$tmp" "$installed"
    info "${label} updated"
  else
    "$skip_fn" "$skip_msg"
  fi
}

# Run compose up in the install dir; die loudly if it fails.
compose_up() {
  local install_dir="$1"
  shift
  local out
  if ! out=$(cd "$install_dir" && docker compose up -d --build "$@" 2>&1); then
    echo "$out" | tail -20 >&2
    if echo "$out" | grep -qi "permission denied.*docker.sock"; then
      die "No Docker socket access for user '$(id -un)'. Fix: sudo usermod -aG docker $(id -un), re-login (or: newgrp docker), then: cd ${install_dir} && docker compose up -d --build"
    fi
    die "docker compose up failed (output above). Check 'df -h' — a full disk fails the build. Then re-run: cd ${install_dir} && docker compose up -d --build"
  fi
  echo "$out" | grep -E 'Container|Started|Stopped|Recreated|Creating|Removing|Warning|Error' || true
}

# (Re)generate the orchestrator Dockerfile.
write_orchestrator_dockerfile() {
  local install_dir="$1"
  cat > "${install_dir}/orchestrator/Dockerfile" <<ORCH_DOCKERFILE
FROM ${DEBIAN_IMAGE}
RUN apt-get update && apt-get install -y ca-certificates && rm -rf /var/lib/apt/lists/*
ENV _RJEM_MALLOC_CONF=dirty_decay_ms:1000,muzzy_decay_ms:0,narenas:2
COPY litebin-orchestrator /app/litebin-orchestrator
RUN chmod +x /app/litebin-orchestrator
WORKDIR /app
RUN mkdir -p /app/data
CMD ["/app/litebin-orchestrator"]
ORCH_DOCKERFILE
}

write_agent_dockerfile() {
  local install_dir="$1"
  cat > "${install_dir}/agent/Dockerfile" <<AGENT_DOCKERFILE
FROM ${DEBIAN_IMAGE}
RUN apt-get update && apt-get install -y ca-certificates && rm -rf /var/lib/apt/lists/*
ENV _RJEM_MALLOC_CONF=dirty_decay_ms:1000,muzzy_decay_ms:0,narenas:2
COPY litebin-agent /usr/local/bin/litebin-agent
RUN chmod +x /usr/local/bin/litebin-agent
WORKDIR /etc/litebin
RUN mkdir -p /etc/litebin/data
EXPOSE 8443
CMD ["/usr/local/bin/litebin-agent"]
AGENT_DOCKERFILE
}

# Parse a Docker UTC ISO-8601 timestamp to epoch (BusyBox `date -D`, GNU `date -d` fallback).
iso_to_epoch() {
  local clean="${1%%.*}"
  clean="${clean%Z}"
  date -u -D "%Y-%m-%dT%H:%M:%S" -d "$clean" +%s 2>/dev/null \
    || date -u -d "$1" +%s 2>/dev/null \
    || echo 0
}

# True if the container was created at/after the given epoch.
container_created_since() {
  local name="$1" epoch="$2" created
  created=$(docker inspect -f '{{.Created}}' "$name" 2>/dev/null) || return 1
  [ -n "$created" ] || return 1
  [ "$(iso_to_epoch "$created")" -ge "$epoch" ]
}

# True if running AND created at/after epoch — a stale, never-recreated container doesn't count.
container_running_since() {
  local name="$1" epoch="$2"
  [ "$(docker inspect -f '{{.State.Running}}' "$name" 2>/dev/null)" = "true" ] || return 1
  container_created_since "$name" "$epoch"
}

# True when the installed binary is newer than the running container (update downloaded, not applied).
update_pending() {
  local bin="$1" name="$2" bin_ts created
  bin_ts=$(stat -c %Y "$bin" 2>/dev/null) || return 1
  created=$(docker inspect -f '{{.Created}}' "$name" 2>/dev/null) || return 1
  [ -n "$created" ] || return 1
  [ "$bin_ts" -gt "$(iso_to_epoch "$created")" ]
}

# Restart and confirm the installed version is actually running.
apply_pending_update() {
  local install_dir="$1" name="$2" restart_epoch
  restart_epoch=$(date +%s)
  compose_up "$install_dir" --force-recreate
  sleep 3
  if container_running_since "$name" "$restart_epoch"; then
    info "Applied — ${name} is now running the installed version."
  else
    die "Restart failed — update still not applied. Check: docker compose logs ${name}"
  fi
}

generate_compose() {
  local dest="$1"
  local certs_dir="${2:-}"

  local orch_volumes="      - /var/run/docker.sock:/var/run/docker.sock
      - orchestrator-data:/app/data
      - ./projects:/app/projects
      - ./exports:/app/data/exports
      - ./imports:/app/data/imports"
  [ -n "$certs_dir" ] && orch_volumes="${orch_volumes}
      - ${certs_dir}:/certs:ro"

  local caddy_volumes="      - ./Caddyfile:/etc/caddy/Caddyfile:ro
      - caddy-data:/data
      - caddy-config:/config
      - caddy-root:/root/.local/share/caddy"
  [ -n "$certs_dir" ] && caddy_volumes="${caddy_volumes}
      - ${certs_dir}:/certs:ro"

  # Cap Caddy's Go heap on hosts with under 2GB RAM.
  local caddy_mem_env=""
  local total_mem_kb
  total_mem_kb=$(awk '/^MemTotal:/{print $2}' /proc/meminfo 2>/dev/null || echo 0)
  if [ "${total_mem_kb:-0}" -gt 0 ] && [ "$total_mem_kb" -lt 2097152 ]; then
    caddy_mem_env="    environment:
      - GOMEMLIMIT=35MiB
"
  fi

  cat > "$dest" <<COMPOSE_EOF
services:
  orchestrator:
    build: ./orchestrator
    container_name: litebin-orchestrator
    restart: unless-stopped
    logging:
      driver: json-file
      options:
        max-size: "10m"
        max-file: "3"
    volumes:
${orch_volumes}
    env_file:
      - .env
    depends_on:
      - caddy
    networks:
      - litebin-network

  dashboard:
    build: ./dashboard
    container_name: litebin-dashboard
    restart: unless-stopped
    logging:
      driver: json-file
      options:
        max-size: "5m"
        max-file: "2"
    networks:
      - litebin-network

  caddy:
    image: ${CADDY_IMAGE}
    container_name: litebin-caddy
    restart: unless-stopped
    logging:
      driver: json-file
      options:
        max-size: "25m"
        max-file: "3"
${caddy_mem_env}    env_file:
      - .env
    ports:
      - "80:80"
      - "443:443"
      - "443:443/udp"
    extra_hosts:
      - "host.docker.internal:host-gateway"
    volumes:
${caddy_volumes}
    networks:
      - litebin-network

networks:
  litebin-network:
    name: litebin-network
    driver: bridge

volumes:
  orchestrator-data:
  caddy-data:
  caddy-config:
  caddy-root:
COMPOSE_EOF
}

# docs/architecture/resource-protection.md
generate_compose_override() {
  local dest="$1"
  cat > "$dest" <<'COMPOSE_OVERRIDE_EOF'
services:
  orchestrator:
    oom_score_adj: -300
    cpu_shares: 26214
    mem_reservation: 28m

  dashboard:
    oom_score_adj: -300
    cpu_shares: 26214
    mem_reservation: 8m

  caddy:
    oom_score_adj: -300
    cpu_shares: 26214
    mem_reservation: 30m
COMPOSE_OVERRIDE_EOF
}

# Install dashboard release package (dist/ + nginx.conf + Dockerfile) into install_dir/dashboard.
install_dashboard_package() {
  local install_dir="$1"
  local release_url="${2:-}"
  mkdir -p "${install_dir}/dashboard"

  if [ -n "${L8B_RELEASE_DIR:-}" ] && [ -d "${L8B_RELEASE_DIR}/l8b-dashboard-dist" ]; then
    info "Using local dashboard..."
    rm -rf "${install_dir}/dashboard/dist"
    cp -a "${L8B_RELEASE_DIR}/l8b-dashboard-dist/." "${install_dir}/dashboard/"
  else
    [ -n "$release_url" ] || die "Dashboard release tag is required"
    local tmp_tar="/tmp/l8b-dashboard.tar.gz"
    download_and_verify \
      "https://github.com/${REPO}/releases/download/${release_url}/l8b-dashboard.tar.gz" \
      "$tmp_tar" \
      "dashboard"
    # Past root-run updates leave root-owned files here — heal ownership, then clear dist/.
    if ! rm -rf "${install_dir}/dashboard/dist" 2>/dev/null; then
      warn "dashboard/dist is owned by another user (a past update ran as root) — restoring ownership..."
      if ! docker run --rm -v "${install_dir}:/l8b" --entrypoint chown docker:cli -R "$(id -u):$(id -g)" /l8b; then
        die "Cannot fix ownership of ${install_dir}. Run: sudo chown -R $(id -un):$(id -gn) ${install_dir} — then re-run the update."
      fi
      rm -rf "${install_dir}/dashboard/dist"
    fi
    rm -f "${install_dir}/dashboard/nginx.conf" "${install_dir}/dashboard/Dockerfile"
    tar -xzf "$tmp_tar" -C "${install_dir}/dashboard/"
    rm -f "$tmp_tar"
  fi
}

# -- CLI Install -------------------------------------------------------------
install_cli() {
  local platform arch binary install_name

  platform=$(detect_platform)
  arch=$(detect_arch)

  case "$platform" in
    linux)   binary="l8b-${arch}-linux";    install_name="l8b" ;;
    macos)   binary="l8b-${arch}-macos";    install_name="l8b" ;;
    windows) binary="l8b-${arch}-windows.exe"; install_name="l8b.exe" ;;
  esac

  local release_url
  release_url=$(get_latest_release)
  [ -z "$release_url" ] || [ "$release_url" = "null" ] && die "Failed to detect latest release"

  local install_dir="$HOME/.local/bin"
  mkdir -p "$install_dir"
  local install_path="${install_dir}/${install_name}"

  download_and_verify \
    "https://github.com/${REPO}/releases/download/${release_url}/${binary}" \
    "$install_path" \
    "l8b ${release_url} (${platform}/${arch})"

  chmod +x "$install_path"

  echo ""
  info "Installed l8b ${release_url} to ${install_path}"
  echo ""
  if is_windows; then
    echo "  Add to your PATH:  setx PATH \"%PATH%;${install_dir}\""
  else
    echo "  Add to your PATH:  export PATH=\"${install_dir}:\$PATH\""
  fi
  echo ""
  echo -e "  Then run: ${BOLD}l8b --help${NC}"
}

# -- Master flags -------------------------------------------------------------
# --domain <domain> | --auto-domain | --create-admin; any of them makes the install non-interactive.
_L8B_HEADLESS=0
_L8B_DOMAIN_FLAG=""
_L8B_AUTO_DOMAIN=0
_L8B_CREATE_ADMIN=0
_L8B_ADMIN_SKIPPED=0
ADMIN_STATUS="" ADMIN_USERNAME="" ADMIN_PASSWORD="" ADMIN_USERS=""
SETUP_STATUS="" SETUP_CODE="" SETUP_ERROR=""

parse_master_flags() {
  while [ $# -gt 0 ]; do
    case "$1" in
      --domain)
        [ -n "${2:-}" ] && [[ "$2" != -* ]] || die "--domain needs a value, e.g. --domain example.com"
        _L8B_DOMAIN_FLAG="$2"
        shift 2
        ;;
      --auto-domain)         _L8B_AUTO_DOMAIN=1; shift ;;
      --create-admin)        _L8B_CREATE_ADMIN=1; shift ;;
      *) die "Unknown master option: $1 (see --help)" ;;
    esac
  done
  [ "$_L8B_AUTO_DOMAIN" = 1 ] && [ -n "$_L8B_DOMAIN_FLAG" ] && die "Pass either --domain or --auto-domain, not both."
  if [ -n "$_L8B_DOMAIN_FLAG" ] || [ "$_L8B_AUTO_DOMAIN" = 1 ] || [ "$_L8B_CREATE_ADMIN" = 1 ]; then
    _L8B_HEADLESS=1
  fi
}

# Printed for the tryout domain (sslip.io uses dashed IPs: 1-2-3-4.sslip.io).
tryout_notice() {
  echo ""
  echo -e "  ${YELLOW}Tryout mode:${NC} DOMAIN=${DOMAIN}"
  echo "  Full LiteBin features work. Let's Encrypt may fail on shared sslip DNS."
  echo "  Change to a real domain later in Dashboard → Settings, or pass --domain <domain>."
  echo ""
}

# Runs create-admin in the container; loads its key=value stdout into ADMIN_*.
load_admin_credentials() {
  local install_dir="$1"
  local out line
  ADMIN_STATUS="" ADMIN_USERNAME="" ADMIN_PASSWORD="" ADMIN_USERS=""

  info "Creating admin account..."
  if ! out=$(cd "$install_dir" && docker compose exec -T orchestrator /app/litebin-orchestrator create-admin 2>&1); then
    error "LiteBin is running, but the admin account was not created:"
    echo "$out" | tail -4 >&2
    return 1
  fi
  while IFS= read -r line; do
    case "$line" in
      status=*)   ADMIN_STATUS="${line#status=}" ;;
      username=*) ADMIN_USERNAME="${line#username=}" ;;
      password=*) ADMIN_PASSWORD="${line#password=}" ;;
      users=*)    ADMIN_USERS="${line#users=}" ;;
    esac
  done <<< "$out"
  case "$ADMIN_STATUS" in
    created) [ -n "$ADMIN_USERNAME" ] && [ -n "$ADMIN_PASSWORD" ] && return 0 ;;
    exists)  return 0 ;;
  esac
  error "LiteBin is running, but create-admin returned an unexpected response:"
  echo "$out" | tail -4 >&2
  return 1
}

# Asks setup-code in the container, retrying while the orchestrator settles after its start.
# Fills SETUP_STATUS (issued | exists | error), SETUP_CODE and SETUP_ERROR.
load_setup_code() {
  local install_dir="$1" out rc line attempt
  SETUP_STATUS="error" SETUP_CODE="" SETUP_ERROR=""
  for attempt in 1 2 3 4 5 6 7 8; do
    rc=0
    out=$(cd "$install_dir" && docker compose exec -T orchestrator /app/litebin-orchestrator setup-code 2>&1) || rc=$?
    SETUP_STATUS="error" SETUP_CODE=""
    while IFS= read -r line; do
      case "$line" in
        status=*)     SETUP_STATUS="${line#status=}" ;;
        setup_code=*) SETUP_CODE="${line#setup_code=}" ;;
      esac
    done <<< "$out"
    if [ "$rc" -eq 0 ]; then
      [ "$SETUP_STATUS" = exists ] && return 0
      [ "$SETUP_STATUS" = issued ] && [ -n "$SETUP_CODE" ] && return 0
    fi
    # Anything that is not key=value is the server's reason: keep its last lines for the error.
    SETUP_ERROR="$(printf '%s\n' "$out" | grep -v -E '^[a-z_]+=' | sed 's/^[[:space:]]*//' | grep -v '^$' | tail -2 | tr '\n' ' ' || true)"
    SETUP_ERROR="${SETUP_ERROR% }"
    SETUP_STATUS="error"
    [ "$attempt" -lt 8 ] && sleep 3
  done
  return 1
}

# A horizontal rule in the closing summary: rule <character> <colour>.
rule() {
  echo -e "$2  $(printf '%*s' 60 '' | tr ' ' "$1")${NC}"
}

# The green block that holds the one thing to do next, two blank lines clear of the rest.
print_next_step() {
  echo ""
  rule '=' "$GREEN"
  echo -e "${GREEN}${BOLD}  Next step: $1${NC}"
  rule '=' "$GREEN"
  echo ""
}

print_admin_credentials() {
  echo -e "  ${GREEN}${BOLD}Admin account created${NC} — save these now; they are shown once."
  echo ""
  echo "    Username:  ${ADMIN_USERNAME}"
  echo "    Password:  ${ADMIN_PASSWORD}"
}

# -- Master Install ----------------------------------------------------------
install_master() {
  parse_master_flags "$@"

  # A generated password goes to a person at a terminal, never into captured
  # output (agents, CI, logs). stdin is the curl pipe, so stdout is the test.
  if [ "$_L8B_CREATE_ADMIN" = 1 ] && [ ! -t 1 ]; then
    _L8B_CREATE_ADMIN=0
    _L8B_ADMIN_SKIPPED=1
  fi

  local platform arch

  platform=$(detect_platform)
  arch=$(detect_arch)

  # Determine install paths based on platform
  local install_dir certs_dir
  if is_windows; then
    install_dir="${HOME}/litebin"
    certs_dir="${install_dir}/certs"
  elif [ "$(id -u)" -eq 0 ]; then
    install_dir="/opt/litebin"
    certs_dir="/etc/litebin/certs"
  else
    warn "Not running as root. Installing to ${HOME}/litebin"
    warn "Open inbound firewall ports manually: 80/tcp, 443/tcp, 443/udp."
    install_dir="${HOME}/litebin"
    certs_dir="${install_dir}/certs"
  fi

  ensure_docker
  ensure_docker_compose
  harden_daemons

  # Check for existing installation → redirect to update
  if [ -f "${install_dir}/docker-compose.yml" ]; then
    if docker compose -f "${install_dir}/docker-compose.yml" ps --format '{{.Names}}' 2>/dev/null | grep -q "litebin"; then
      # Flags are for bootstrapping a fresh server; don't drop an unattended run into the update flow.
      if [ "$_L8B_HEADLESS" = 1 ]; then
        echo ""
        warn "LiteBin is already installed at ${install_dir} — nothing to do."
        echo ""
        info "To update instead:  curl -fsSL ${L8B_IN} | bash -s update"
        exit 0
      fi
      update_master
      exit $?
    fi
  fi

  # Check for agent installation on this server
  if docker ps --format '{{.Names}}' 2>/dev/null | grep -q "^litebin-agent$"; then
    echo ""
    warn "LiteBin agent is already running on this server."
    echo -e "  Agent and master typically run on separate servers."
    echo ""
    if ! prompt_yes "Continue with master setup anyway?"; then
      info "Cancelled."
      exit 0
    fi
  fi

  # Get release
  local release_url
  release_url=$(get_latest_release)
  [ -z "$release_url" ] || [ "$release_url" = "null" ] && die "Failed to detect latest release"

  # Create directories
  mkdir -p "${install_dir}/orchestrator"
  mkdir -p "${install_dir}/dashboard"
  mkdir -p "${install_dir}/projects"
  mkdir -p "${install_dir}/exports" "${install_dir}/imports"
  mkdir -p "$certs_dir"

  # Download orchestrator binary (always Linux — runs inside Docker container)
  download_and_verify \
    "https://github.com/${REPO}/releases/download/${release_url}/litebin-orchestrator-${arch}-linux" \
    "${install_dir}/orchestrator/litebin-orchestrator" \
    "orchestrator (${arch})"
  chmod +x "${install_dir}/orchestrator/litebin-orchestrator"

  # Download dashboard
  install_dashboard_package "$install_dir" "$release_url"

  # Generate orchestrator Dockerfile
  write_orchestrator_dockerfile "${install_dir}"

  # -- Interactive prompts ------------------------------------------------
  echo ""
  echo -e "${BOLD}LiteBin Master Setup${NC}"
  echo ""

  # Auto-detect public IP early (needed for tryout sslip domain and DNS hints)
  PUBLIC_IP=$(detect_public_ip)
  [ -z "$PUBLIC_IP" ] && warn "Could not detect public IP automatically — update it via Dashboard > Settings after setup"

  local tryout=0
  local domain_default="localhost"
  if [ "$_L8B_HEADLESS" = 1 ]; then
    # --domain > --auto-domain > L8B_INPUT_DOMAIN preset > sslip tryout (Linux) / localhost.
    if [ -n "$_L8B_DOMAIN_FLAG" ]; then
      DOMAIN="$_L8B_DOMAIN_FLAG"
      info "Domain: ${DOMAIN} (--domain)"
    elif [ "$_L8B_AUTO_DOMAIN" = 1 ]; then
      [ -n "$PUBLIC_IP" ] || die "Could not detect a public IP for the tryout domain. Set up a domain and pass it: --domain <domain>"
      DOMAIN="${PUBLIC_IP//./-}.sslip.io"
    elif [ -n "${L8B_INPUT_DOMAIN:-}" ]; then
      DOMAIN="$L8B_INPUT_DOMAIN"
      info "Domain: ${DOMAIN} (L8B_INPUT_DOMAIN)"
    elif ! is_linux; then
      DOMAIN="$domain_default"
      info "Domain: ${DOMAIN} (default)"
    elif [ -z "$PUBLIC_IP" ]; then
      die "Could not detect a public IP for the sslip tryout domain. Set up a domain and pass it: --domain <domain>"
    else
      DOMAIN="${PUBLIC_IP//./-}.sslip.io"
    fi
    case "$DOMAIN" in
      *.sslip.io|*.nip.io) tryout=1; tryout_notice ;;
    esac
  elif is_linux; then
    domain_default=""
    echo "  Do you have a domain or subdomain ready for LiteBin?"
    echo "    Yes — use your own domain (recommended for production)"
    echo "    No  — tryout with ${PUBLIC_IP:-YOUR_IP}.sslip.io (full features; TLS may fail)"
    echo ""
    local domain_ready
    echo -ne "${CYAN}Domain ready? [y/N]: ${NC}"
    _tty_read domain_ready
    case "${domain_ready}" in
      [yY]|[yY][eE][sS])
        prompt "Domain name (e.g. example.com or apps.example.com)" DOMAIN "$domain_default"
        [ -z "$DOMAIN" ] && die "Domain is required"
        ;;
      *)
        if [ -z "$PUBLIC_IP" ]; then
          die "Cannot set up tryout without a public IP. Set one manually or provide a domain."
        fi
        # sslip.io uses dashed IPs for hostnames (1-2-3-4.sslip.io)
        local sslip_host
        sslip_host=$(echo "$PUBLIC_IP" | tr '.' '-')
        DOMAIN="${sslip_host}.sslip.io"
        tryout=1
        tryout_notice
        ;;
    esac
  else
    prompt "Domain name (e.g. example.com)" DOMAIN "$domain_default"
    [ -z "$DOMAIN" ] && die "Domain is required"
  fi

  local dash_default="l8bin"

  prompt "Dashboard subdomain" DASHBOARD_SUBDOMAIN "$dash_default"
  prompt "Poke subdomain" POKE_SUBDOMAIN "poke"

  local routing_mode="master_proxy"
  if [ "$tryout" -eq 0 ] && [ "$DOMAIN" != "localhost" ]; then
    if [ "$_L8B_HEADLESS" = 1 ]; then
      routing_mode="${L8B_INPUT_ROUTING_MODE:-$routing_mode}"
      case "$routing_mode" in
        master_proxy|cloudflare_dns) ;;
        *) die "L8B_INPUT_ROUTING_MODE must be master_proxy or cloudflare_dns (got: $routing_mode)" ;;
      esac
      info "Routing mode: ${routing_mode}"
    else
      echo ""
      echo "  Routing mode:"
      echo "    1) master_proxy  (default — all traffic through this server)"
      echo "    2) cloudflare_dns (each app gets its own DNS record via Cloudflare)"
      echo ""
      local mode_choice
      echo -ne "${CYAN}Choose routing mode [1]: ${NC}"
      _tty_read mode_choice
      case "${mode_choice:-1}" in
        2) routing_mode="cloudflare_dns" ;;
        *) routing_mode="master_proxy" ;;
      esac
    fi
  elif [ "$tryout" -eq 1 ]; then
    echo "  Routing mode: master_proxy (required for tryout / sslip)"
  fi

  local cf_api_token="" cf_zone_id=""
  if [ "$routing_mode" = "cloudflare_dns" ]; then
    prompt "Cloudflare API token" cf_api_token ""
    prompt "Cloudflare Zone ID" cf_zone_id ""
    [ -z "$cf_api_token" ] && die "Cloudflare API token is required for cloudflare_dns mode"
    [ -z "$cf_zone_id" ] && die "Cloudflare Zone ID is required for cloudflare_dns mode"
  fi

  # -- Generate .env -----------------------------------------------------
  cat > "${install_dir}/.env" <<EOF
# LiteBin Master Configuration
# Generated by install.sh on $(date -u +%Y-%m-%dT%H:%M:%SZ)

# Domain
DOMAIN=${DOMAIN}
DASHBOARD_SUBDOMAIN=${DASHBOARD_SUBDOMAIN}
POKE_SUBDOMAIN=${POKE_SUBDOMAIN}

# Caddy
CADDY_ADMIN_URL=http://caddy:2019

# Database
DATABASE_URL=sqlite:./data/litebin.db

# Docker
DOCKER_NETWORK=litebin-network

# Server
HOST=[::]
PORT=5080

# Sleep / Janitor
DEFAULT_AUTO_STOP_MINS=15
JANITOR_INTERVAL_SECS=300
FLUSH_INTERVAL_SECS=60

# Routing
ROUTING_MODE=${routing_mode}
EOF

  if [ "$routing_mode" = "cloudflare_dns" ]; then
    cat >> "${install_dir}/.env" <<EOF

# Cloudflare DNS
CLOUDFLARE_API_TOKEN=${cf_api_token}
CLOUDFLARE_ZONE_ID=${cf_zone_id}
EOF
  fi

  chmod 600 "${install_dir}/.env" 2>/dev/null || true

  # -- Generate Caddyfile ------------------------------------------------
  generate_caddyfile "${install_dir}/Caddyfile"

  # -- Generate docker-compose.yml --------------------------------------
  generate_compose "${install_dir}/docker-compose.yml"
  generate_compose_override "${install_dir}/docker-compose.override.yml"

  # -- Configure firewall (Linux only) ----------------------------------
  if is_linux && [ "$(id -u)" -eq 0 ]; then
    configure_ufw master
  fi

  # -- Start ------------------------------------------------------------
  echo ""
  info "Starting LiteBin..."
  local start_epoch
  start_epoch=$(date +%s)
  compose_up "$install_dir" --force-recreate
  sleep 3
  if ! container_running_since litebin-orchestrator "$start_epoch"; then
    die "Orchestrator did not start. Check: cd ${install_dir} && docker compose logs orchestrator"
  fi
  echo ""

  # -- Done -------------------------------------------------------------
  local dashboard_url
  if [ "$DOMAIN" = "localhost" ]; then
    dashboard_url="https://l8bin.localhost"
  else
    dashboard_url="https://${DASHBOARD_SUBDOMAIN}.${DOMAIN}"
  fi

  # Save installed version
  echo "$release_url" > "${install_dir}/.version"

  echo ""
  rule '-' "$DIM"
  echo -e "${GREEN}${BOLD}  LiteBin is running!${NC}"
  rule '-' "$DIM"
  echo -e "    Dashboard:  ${CYAN}${dashboard_url}${NC}"
  echo -e "    API:        ${CYAN}${dashboard_url}${NC} (proxied via Caddy)"

  if [ "$DOMAIN" != "localhost" ]; then
    local ip_display="${PUBLIC_IP:-<your server IP>}"
    echo ""
    if echo "$DOMAIN" | grep -Eq '\.(sslip\.io|nip\.io)$'; then
      echo -e "    ${YELLOW}Tryout DNS:${NC} no manual DNS needed for ${DOMAIN}."
      echo "    TLS (Let's Encrypt) may fail on shared sslip/nip hosts — HTTP may still work."
      echo "    When ready for production, set a real domain in Dashboard → Settings."
    else
      echo "    DNS setup required:"
      if [ "$routing_mode" = "cloudflare_dns" ]; then
        echo -e "    You chose ${BOLD}cloudflare_dns${NC} mode."
        echo "    DNS records for dashboard and poke have been added automatically."
        echo "    Please verify in your Cloudflare dashboard that these A records exist:"
        echo -e "      ${YELLOW}A${NC}  ${DASHBOARD_SUBDOMAIN}.${DOMAIN}  →  ${ip_display}"
        echo -e "      ${YELLOW}A${NC}  ${POKE_SUBDOMAIN}.${DOMAIN}  →  ${ip_display}"
        echo "    All app subdomains are managed automatically via the Cloudflare API."
      else
        echo -e "    You chose ${BOLD}master_proxy${NC} mode. Create this DNS record (DNS-only, grey cloud):"
        echo -e "      ${YELLOW}*${NC}  .${DOMAIN}  →  ${ip_display}"
        echo "    This wildcard record routes all subdomains (*.${DOMAIN}) to this server."
        echo "    Specific records (e.g. mail.${DOMAIN}) override the wildcard and can point elsewhere."
      fi
    fi
  fi
  rule '-' "$DIM"

  # -- Admin account ------------------------------------------------------
  if [ "$_L8B_CREATE_ADMIN" = 1 ]; then
    load_admin_credentials "$install_dir" || warn "Admin account not created here — create it from the link below."
  elif [ "$_L8B_HEADLESS" != 1 ] && [ -t 1 ]; then
    echo ""
    echo "  Admin account:"
    echo "    1) Create it here (username 'admin', generated password shown once)"
    echo "    2) Create it yourself in the browser (one-time link)"
    local admin_choice=""
    echo -ne "${CYAN}  Choose [1]: ${NC}"
    # A closed input creates nothing: the server is already running.
    _tty_read admin_choice || admin_choice=2
    if [ "${admin_choice:-1}" != "2" ]; then
      load_admin_credentials "$install_dir" || warn "Admin account not created here — create it from the link below."
    fi
  fi

  # -- Next step ---------------------------------------------------------
  echo ""
  case "$ADMIN_STATUS" in
    created)
      print_admin_credentials
      echo ""
      print_next_step "log in at the dashboard with the admin account above"
      ;;
    exists)
      print_next_step "an admin account already exists — log in at the dashboard with it"
      ;;
    *)
      load_setup_code "$install_dir" \
        || die "LiteBin is running, but the installer could not get a setup code${SETUP_ERROR:+ ($SETUP_ERROR)}. Check: cd ${install_dir} && docker compose logs orchestrator"
      if [ "$SETUP_STATUS" = exists ]; then
        print_next_step "an admin account already exists — log in at the dashboard with it"
      else
        echo ""
        rule '=' "$GREEN"
        echo -e "${GREEN}${BOLD}  Next step: create your admin account — open this one-time link${NC}"
        echo ""
        echo -e "    ${CYAN}${dashboard_url}/?setup_code=${SETUP_CODE}${NC}"
        if [ "$_L8B_ADMIN_SKIPPED" = 1 ]; then
          echo ""
          echo -e "    ${DIM}(--create-admin was skipped: it prints a password, so it only runs on a terminal)${NC}"
        fi
        rule '=' "$GREEN"
        echo ""
      fi
      ;;
  esac

  echo ""
  echo "  Then deploy apps with any of these:"
  echo "       GitHub Actions:  add a workflow that uses l8b-action"
  echo "       CLI:             curl -fsSL ${L8B_IN} | bash -s cli  then  l8b ship"
  echo "       Dashboard:       add from the web UI (only prebuilt images)"
  echo ""
  echo "  Docs:  https://l8bin.com/docs"
  echo ""

  echo -e "  Manage LiteBin:  ${DIM}cd ${install_dir} && docker compose logs -f --tail 100 orchestrator${NC}"
}

# -- Agent Server Setup ------------------------------------------------------
show_cert_bundle() {
  local install_dir certs_dir
  install_dir=$(require_master_for_certs)
  certs_dir=$(find_certs_dir "$install_dir")

  [ -f "${certs_dir}/ca.pem" ] || die "No certificates found. Run: curl -fsSL ${L8B_IN} | bash -s certs"
  [ -f "${certs_dir}/agent.pem" ] || die "Agent certificate not found. Run: curl -fsSL ${L8B_IN} | bash -s certs"
  [ -f "${certs_dir}/agent-key.pem" ] || die "Agent key not found. Run: curl -fsSL ${L8B_IN} | bash -s certs"

  local cert_bundle
  cert_bundle=$(cat "${certs_dir}/ca.pem" "${certs_dir}/agent.pem" "${certs_dir}/agent-key.pem" | gzip -9 | base64_encode)

  echo ""
  echo -e "  ${GREEN}${BOLD}Agent cert bundle:${NC}"
  echo ""
  print_cert_bundle "$cert_bundle" "curl -fsSL ${L8B_IN} | bash -s agent --update-certs"
}

manage_certs() {
  local install_dir certs_dir
  install_dir=$(require_master_for_certs)
  certs_dir=$(find_certs_dir "$install_dir")

  echo ""
  echo -e "  ${BOLD}Multi-server Certificate Management${NC}"
  echo ""

  if [ -f "${certs_dir}/ca.pem" ]; then
    echo "    1) Regenerate certificates (invalidates all existing agents)"
    echo "    2) Show existing agent cert bundle"
    echo ""
    local choice
    echo -ne "  ${CYAN}Choose [1-2]:${NC} "
    _tty_read choice
    case "$choice" in
      2) show_cert_bundle ;;
      *) regenerate_certs ;;
    esac
  else
    echo "    1) Generate certificates (first time setup)"
    echo ""
    local choice
    echo -ne "  ${CYAN}Choose [1]:${NC} "
    _tty_read choice
    regenerate_certs
  fi
}

# Issue an ECDSA P-256 leaf cert. $1=ca_dir $2=out_dir $3=prefix $4=CN $5=O $6=SAN dns.
issue_cert() {
  local ca_dir="$1" out_dir="$2" prefix="$3" cn="$4" org="$5" san="$6"
  openssl ecparam -genkey -name prime256v1 -noout -out "${out_dir}/${prefix}-key.pem" 2>/dev/null \
    || die "Failed to generate ${prefix} key"
  chmod 600 "${out_dir}/${prefix}-key.pem" 2>/dev/null || true
  openssl req -new \
    -key "${out_dir}/${prefix}-key.pem" \
    -out "${out_dir}/${prefix}.csr" \
    -subj "/CN=${cn}/O=${org}" 2>/dev/null \
    || die "Failed to generate ${prefix} CSR"
  printf "subjectAltName=DNS:%s" "$san" > "${out_dir}/${prefix}-san.ext"
  openssl x509 -req -days 3650 \
    -in "${out_dir}/${prefix}.csr" \
    -CA "${ca_dir}/ca.pem" \
    -CAkey "${ca_dir}/ca-key.pem" \
    -CAcreateserial \
    -out "${out_dir}/${prefix}.pem" \
    -extfile "${out_dir}/${prefix}-san.ext" 2>/dev/null \
    || die "Failed to sign ${prefix} certificate"
}

regenerate_certs() {
  local install_dir certs_dir

  # Only supported on the master (Linux)
  local platform
  platform=$(detect_platform)
  [ "$platform" != "linux" ] && die "Certificate management must be run on the master server (Linux)."

  install_dir=$(require_master_for_certs)
  certs_dir=$(find_certs_dir "$install_dir")
  require_writable "$install_dir" "certificate management" "certs"

  # Check if certs already exist
  local was_regen=false
  if [ -f "${certs_dir}/ca.pem" ]; then
    was_regen=true
    echo ""
    echo -e "  ${YELLOW}Warning: Existing mTLS certificates found.${NC}"
    echo -e "  ${YELLOW}All connected agents will lose access until their certs are updated.${NC}"
    echo ""
    if ! prompt_yes "Continue and regenerate certificates?"; then
      info "Cancelled."
      exit 0
    fi
  fi

  # Get domain from .env
  local domain
  domain=$(grep '^DOMAIN=' "${install_dir}/.env" | cut -d= -f2)
  [ -z "$domain" ] && die "Domain not found in .env"

  info "Generating mTLS certificates (ECDSA P-256)..."

  mkdir -p "$certs_dir"
  local certs_tmp
  certs_tmp=$(mktemp -d)

  # Generate CA (ECDSA P-256)
  openssl ecparam -genkey -name prime256v1 -noout -out "${certs_tmp}/ca-key.pem" 2>/dev/null \
    || die "Failed to generate CA key (is openssl installed?)"
  chmod 600 "${certs_tmp}/ca-key.pem" 2>/dev/null || true
  openssl req -new -x509 -days 3650 \
    -key "${certs_tmp}/ca-key.pem" \
    -out "${certs_tmp}/ca.pem" \
    -subj "/CN=LiteBin Root CA/O=LiteBin" 2>/dev/null \
    || die "Failed to generate CA certificate"

  # Generate master cert (ECDSA P-256)
  issue_cert "$certs_tmp" "$certs_tmp" server "$domain" "LiteBin Master" "$domain"

  # Copy master certs
  cp "${certs_tmp}/ca.pem" "${certs_dir}/ca.pem"
  cp "${certs_tmp}/server.pem" "${certs_dir}/server.pem"
  cp "${certs_tmp}/server-key.pem" "${certs_dir}/server-key.pem"
  chmod 600 "${certs_dir}/server-key.pem" 2>/dev/null || true

  # Generate node/agent cert (ECDSA P-256)
  issue_cert "$certs_tmp" "$certs_tmp" node agent "LiteBin Agent" agent

  # Copy agent certs (so show_cert_bundle can re-read them later)
  cp "${certs_tmp}/node.pem" "${certs_dir}/agent.pem"
  cp "${certs_tmp}/node-key.pem" "${certs_dir}/agent-key.pem"
  chmod 600 "${certs_dir}/agent-key.pem" 2>/dev/null || true

  local cert_bundle
  cert_bundle=$(cat "${certs_tmp}/ca.pem" "${certs_tmp}/node.pem" "${certs_tmp}/node-key.pem" | gzip -9 | base64_encode)

  rm -rf "${certs_tmp}"
  info "Certificates generated."

  # Add mTLS config to .env
  if ! grep -q "MASTER_CA_CERT_PATH" "${install_dir}/.env" 2>/dev/null; then
    cat >> "${install_dir}/.env" <<EOF

# Multi-server mTLS
MASTER_CA_CERT_PATH=/certs/ca.pem
MASTER_CLIENT_CERT_PATH=/certs/server.pem
MASTER_CLIENT_KEY_PATH=/certs/server-key.pem
HEARTBEAT_INTERVAL_SECS=30
EOF
    info "Added mTLS config to .env"
  fi

  # Add certs mount if missing (matches any projects bind under orchestrator).
  local certs_mount_added=false
  if ! grep -q "/certs:ro" "${install_dir}/docker-compose.yml" 2>/dev/null; then
    if grep -qE '[[:space:]]+- .*:/app/projects' "${install_dir}/docker-compose.yml"; then
      sed -i '/[[:space:]]\+- .*:\/app\/projects/a\      - '"${certs_dir}"':/certs:ro' "${install_dir}/docker-compose.yml"
      info "Added certs mount to docker-compose.yml"
      certs_mount_added=true
    else
      warn "Could not auto-add certs mount. Add this under orchestrator volumes:"
      warn "  - ${certs_dir}:/certs:ro"
    fi
  fi

  # Restart orchestrator to pick up new certs / volume mounts
  if docker ps --format '{{.Names}}' 2>/dev/null | grep -q "litebin-orchestrator"; then
    info "Restarting orchestrator to load certificates..."
    if [ "$certs_mount_added" = true ]; then
      compose_up "$install_dir" --force-recreate orchestrator
    else
      compose_up "$install_dir"
    fi
  fi

  echo ""
  echo -e "  ${GREEN}${BOLD}Agent certificates ready!${NC}"
  echo ""
  echo -e "  When prompted, paste this cert bundle:"
  echo ""
  echo -e "    ${CYAN}${cert_bundle}${NC}"
  echo ""
  if [ "$was_regen" = true ]; then
    echo "  New agent:"
    echo -e "    ${DIM}curl -fsSL ${L8B_IN} | bash -s agent${NC}"
    echo ""
    echo "  Existing agents (update certs on each):"
    echo -e "    ${DIM}curl -fsSL ${L8B_IN} | bash -s agent --update-certs${NC}"
  else
    echo "  Run this on your agent server:"
    echo -e "    ${DIM}curl -fsSL ${L8B_IN} | bash -s agent${NC}"
  fi
  echo ""
  echo -e "  Visit Dashboard to add/connect agent: Dashboard -> Agents -> Add Agent to connect."
  echo -e "  Manage:  ${DIM}cd ${install_dir} && docker compose logs -f --tail 100 orchestrator${NC}"
}

# -- Agent Install -----------------------------------------------------------
install_agent() {
  local platform arch

  platform=$(detect_platform)
  [ "$platform" != "linux" ] && die "Agent setup requires Linux (agent servers run on Linux)"
  arch=$(detect_arch)

  # -- --update-certs mode --------------------------------------------
  if [ "${1:-}" = "--update-certs" ]; then
    local install_dir certs_dir
    install_dir=$(find_install_dir "LiteBin agent not found. Run 'curl -fsSL ${L8B_IN} | bash -s agent' first.")
    certs_dir=$(find_certs_dir "$install_dir")

    echo ""
    echo -e "  ${BOLD}Update agent certificates${NC}"
    echo ""
    echo -e "  Paste the base64 cert bundle from the master."
    echo -e "  ${DIM}To generate or get the cert, run on the master: curl -fsSL ${L8B_IN} | bash -s certs${NC}"
    echo ""
    local cert_bundle
    echo -ne "${CYAN}Cert bundle:${NC} "
    _tty_read cert_bundle
    [ -z "$cert_bundle" ] && die "Cert bundle is required"

    info "Updating certificates..."
    echo "$cert_bundle" | apply_cert_bundle "$certs_dir"

    # Restart agent container
    if docker ps --format '{{.Names}}' 2>/dev/null | grep -q "^litebin-agent"; then
      local agent_port
      agent_port=$(agent_published_port)

      info "Restarting agent with new certificates..."
      remove_container litebin-agent

      (cd "$install_dir/agent" && docker build -t litebin-agent . >/dev/null 2>&1)
      run_agent_container "$install_dir" "$certs_dir" "$agent_port" >/dev/null
    else
      warn "No running agent container found. Run 'install.sh agent' to start one."
    fi

    info "Certificates updated successfully."
    exit 0
  fi

  # -- Full agent setup --------------------------------------------------

  # Root check
  local install_dir certs_dir
  if [ "$(id -u)" -eq 0 ]; then
    install_dir="/opt/litebin"
    certs_dir="/etc/litebin/certs"
  else
    warn "Not running as root. Installing to ${HOME}/litebin"
    install_dir="${HOME}/litebin"
    certs_dir="${install_dir}/certs"
  fi

  ensure_docker
  harden_daemons

  # Check for existing agent installation → redirect to update
  if docker ps --format '{{.Names}}' 2>/dev/null | grep -q "^litebin-agent$"; then
    update_agent
    exit $?
  fi

  # Check for master installation on this server
  local master_dir=""
  master_dir=$(detect_master_dir)
  if [ -n "$master_dir" ]; then
    echo ""
    warn "LiteBin master is already installed at ${master_dir}."
    echo -e "  Agent and master typically run on separate servers."
    echo ""
    if ! prompt_yes "Continue with agent setup anyway?"; then
      info "Cancelled."
      exit 0
    fi
  fi

  # Get release
  local release_url
  release_url=$(get_latest_release)
  [ -z "$release_url" ] || [ "$release_url" = "null" ] && die "Failed to detect latest release"

  # Create directories
  mkdir -p "${install_dir}/agent"
  mkdir -p "$certs_dir"

  # Create agent Caddyfile (admin on 0.0.0.0 so agent can reach it from another container)
  cat > "${install_dir}/agent/Caddyfile" <<'AGENT_CADDYFILE'
{
    admin 0.0.0.0:2019
}

:80 {
    respond 502
}
AGENT_CADDYFILE

  # Download agent binary
  download_and_verify \
    "https://github.com/${REPO}/releases/download/${release_url}/litebin-agent-${arch}-linux" \
    "${install_dir}/agent/litebin-agent" \
    "agent (${arch})"
  chmod +x "${install_dir}/agent/litebin-agent"

  # Generate agent Dockerfile
  write_agent_dockerfile "${install_dir}"

  # -- Interactive prompts -----------------------------------------------
  echo ""
  echo -e "${BOLD}LiteBin Agent Setup${NC}"
  echo ""
  echo -e "  ${DIM}Port the master uses to reach this agent (published on the host).${NC}"
  prompt "Agent API port" AGENT_PORT "5083"

  # Firewall after port is known (root opens UFW; non-root gets manual instructions)
  if [ "$(id -u)" -eq 0 ]; then
    configure_ufw agent "$AGENT_PORT"
  else
    warn "Open inbound firewall port manually: ${AGENT_PORT}/tcp."
    warn "If the master uses cloudflare_dns routing, also open 80/tcp and 443/tcp+udp."
  fi

  # Certs
  echo ""
  echo -e "  Paste the base64 cert bundle from the master."
  echo -e "  ${DIM}To generate or get the cert, run on the master: curl -fsSL ${L8B_IN} | bash -s certs${NC}"
  echo ""
  local cert_bundle
  echo -ne "${CYAN}Cert bundle:${NC} "
  _tty_read cert_bundle
  [ -z "$cert_bundle" ] && die "Cert bundle is required"

  info "Decoding certificates..."
  echo "$cert_bundle" | apply_cert_bundle "$certs_dir"

  # -- Generate .env ---------------------------------------------------
  cat > "${install_dir}/agent/.env" <<EOF
# LiteBin Agent Configuration
# Generated by install.sh on $(date -u +%Y-%m-%dT%H:%M:%SZ)

# Server
AGENT_PORT=8443

# Certs (container paths)
AGENT_CERT_PATH=/certs/agent.pem
AGENT_KEY_PATH=/certs/agent-key.pem
AGENT_CA_CERT_PATH=/certs/ca.pem

# Docker
DOCKER_NETWORK=litebin-network

# Caddy sidecar
AGENT_CADDY_ADMIN_URL=http://litebin-agent-caddy:2019
AGENT_CADDY_CONTAINER_NAME=litebin-agent-caddy
EOF
  chmod 600 "${install_dir}/agent/.env" 2>/dev/null || true

  # -- Build and start --------------------------------------------------
  info "Building agent image..."
  (cd "${install_dir}/agent" && docker build -t litebin-agent .)

  # Stop existing containers if present (agent caddy is replaced by run_agent_caddy below)
  remove_container litebin-agent

  # Start Caddy sidecar for agent local proxying
  info "Starting agent Caddy sidecar..."
  run_agent_caddy "$install_dir"

  info "Starting agent..."
  run_agent_container "$install_dir" "$certs_dir" "$AGENT_PORT"

  # -- Done -------------------------------------------------------------
  # Save installed version
  echo "$release_url" > "${install_dir}/.version"

  echo ""
  echo -e "${GREEN}${BOLD}  Agent is running!${NC}"
  echo ""
  echo "  Agent port: ${AGENT_PORT}"
  echo ""
  echo "  Next steps:"
  echo "    1. Open the master dashboard"
  echo "    2. Go to Agents -> Add Agent"
  echo "    3. Enter this server's public IP and port ${AGENT_PORT}"
  echo "    4. Click 'Connect' to register the agent"
  echo ""
  echo -e "  View logs: ${DIM}docker logs -f litebin-agent${NC}"
}

# -- Master Update -----------------------------------------------------------
# Header for update flows: installed vs latest/pinned version + changelog.
show_update_header() {
  local title="$1" current="$2" latest="$3" pending="${4:-}"
  echo ""
  echo -e "${BOLD}${title}${NC}"
  echo ""
  echo -e "  Installed version: ${CYAN}${current}${pending}${NC}"
  if [ -n "${L8B_VERSION:-}" ]; then
    echo -e "  Pinned version:    ${CYAN}${latest}${NC} ${DIM}(L8B_VERSION)${NC}"
  else
    echo -e "  Latest version:    ${CYAN}${latest}${NC}"
  fi
  echo ""
  echo -e "  Changelog: ${DIM}${CHANGELOG_URL}${NC}"
  echo ""
}

# Ask which version to update to; sets TARGET_RELEASE or exits on cancel.
# Top level only — it prompts via _tty_read, which breaks inside a subshell.
select_target_release() {
  local current_version="$1" latest_release="$2" noun="${3:-}"
  if [ "${L8B_YES:-0}" = "1" ]; then
    if [ "$(version_cmp "$current_version" "$latest_release")" -eq 2 ] || [ -n "${L8B_VERSION:-}" ]; then
      TARGET_RELEASE="$latest_release"
      info "Auto-selecting ${TARGET_RELEASE} (L8B_YES=1)"
      return 0
    fi
    info "Already at ${current_version} (latest stable: ${latest_release})."
    exit 0
  fi
  local target_release option_label option_target default_choice=1
  if [ "$(version_cmp "$current_version" "$latest_release")" -eq 2 ]; then
    option_label="Update to ${latest_release}${L8B_VERSION:+ (pinned)}"
    option_target="$latest_release"
  else
    # Never offer an older stable; default to cancel so Enter never reinstalls.
    if [ "$current_version" != "$latest_release" ]; then
      warn "Installed pre-release ${current_version} is newer than latest stable ${latest_release}."
    fi
    option_label="Reinstall ${current_version}"
    option_target="$current_version"
    default_choice=3
  fi
  echo "  Options:"
  echo -e "    1) ${CYAN}${option_label}${NC}"
  echo -e "    2) Enter a specific version"
  echo -e "    3) Cancel"
  echo ""
  local choice
  echo -ne "  ${CYAN}Choose [${default_choice}]:${NC} "
  _tty_read choice
  case "${choice:-$default_choice}" in
    2)
      prompt "Enter version (e.g. v0.1.2, v0.2.0-beta.1)" target_release ""
      target_release=$(normalize_release_tag "$target_release")
      [ -z "$target_release" ] && die "Version is required"
      # Verify release exists on GitHub
      verify_release_exists "$target_release"
      ;;
    3)
      info "Cancelled."
      exit 0
      ;;
    *)
      target_release="$option_target"
      ;;
  esac

  # Confirm updates only — a reinstall picked from the menu is already explicit.
  if [ "$current_version" != "$target_release" ] && ! prompt_yes "Update${noun:+ $noun} from ${current_version} to ${target_release}?"; then
    info "Cancelled."
    exit 0
  fi
  TARGET_RELEASE="$target_release"
}

update_master() {
  local platform arch

  platform=$(detect_platform)
  arch=$(detect_arch)

  # Find install directory
  local install_dir
  install_dir=$(find_install_dir "LiteBin not found. Run 'curl -fsSL ${L8B_IN} | bash -s master' to install.")
  require_writable "$install_dir" "the update" "update"

  ensure_docker
  ensure_docker_compose
  harden_daemons

  # Get current version ("v0.0.0" when .version is missing — version_cmp can't parse "unknown")
  local current_version="v0.0.0"
  if [ -f "${install_dir}/.version" ]; then
    current_version=$(cat "${install_dir}/.version")
  fi

  # Get latest release
  local latest_release
  latest_release=$(get_latest_release)

  # A previously declined restart leaves newer bits on disk than the container runs
  local pending_restart=""
  update_pending "${install_dir}/orchestrator/litebin-orchestrator" litebin-orchestrator && pending_restart=" (pending restart)"

  show_update_header "LiteBin Update" "$current_version" "$latest_release" "$pending_restart"

  if [ -n "$pending_restart" ]; then
    warn "A downloaded update is not running yet."
    if prompt_yes "Restart now to apply it?"; then
      apply_pending_update "$install_dir" litebin-orchestrator
    else
      info "Apply later with: cd ${install_dir} && docker compose up -d --build"
    fi
    exit 0
  fi

  local target_release
  select_target_release "$current_version" "$latest_release" ""
  target_release="$TARGET_RELEASE"

  # Early check: compose changes, reviewable before anything downloads.
  local tmp_compose
  tmp_compose=$(mktemp)

  local certs_dir=""
  if grep -q "MASTER_CA_CERT_PATH" "${install_dir}/.env" 2>/dev/null; then
    certs_dir=$(find_certs_dir "$install_dir")
  fi
  generate_compose "$tmp_compose" "$certs_dir"

  offer_generated_file "$tmp_compose" "${install_dir}/docker-compose.yml" "docker-compose.yml" \
    warn "Skipped — continuing with the current docker-compose.yml. Features needing the change above may not work until it is applied (re-run the update to retry)."
  rm -f "$tmp_compose"

  # Export/import bundle folders (host-visible for scp) — created regardless so binds never dangle.
  mkdir -p "${install_dir}/exports" "${install_dir}/imports"

  tmp_compose=$(mktemp)
  generate_compose_override "$tmp_compose"
  offer_generated_file "$tmp_compose" "${install_dir}/docker-compose.override.yml" "docker-compose.override.yml" \
    info "Skipped — resource protections unchanged until this file is updated."
  rm -f "$tmp_compose"

  refresh_caddyfile_if_changed "$install_dir"

  # Backup database before restart
  info "Backing up database..."
  local backup_ok=false
  if docker ps --format '{{.Names}}' 2>/dev/null | grep -q "litebin-orchestrator"; then
    local backup_path="${install_dir}/backups/litebin.db.$(date +%Y%m%d%H%M%S)"
    mkdir -p "${install_dir}/backups"
    if docker cp litebin-orchestrator:/app/data/litebin.db "$backup_path" 2>/dev/null; then
      info "Database backed up to ${backup_path}"
      backup_ok=true
    fi
  fi
  if [ "$backup_ok" = false ]; then
    warn "Could not backup database (orchestrator not running or no data yet)"
  fi

  # Download new orchestrator binary
  download_and_verify \
    "https://github.com/${REPO}/releases/download/${target_release}/litebin-orchestrator-${arch}-linux" \
    "${install_dir}/orchestrator/litebin-orchestrator" \
    "orchestrator ${target_release} (${arch})"
  chmod +x "${install_dir}/orchestrator/litebin-orchestrator"

  write_orchestrator_dockerfile "${install_dir}"

  # Download new dashboard
  install_dashboard_package "$install_dir" "$target_release"

  # Confirm restart
  echo ""
  if ! prompt_yes "Restart LiteBin now?"; then
    # Staged, not applied.
    echo "$target_release" > "${install_dir}/.version"
    info "Update staged — the running version is unchanged until you restart:"
    echo -e "  ${DIM}cd ${install_dir} && docker compose up -d --build${NC}"
    exit 0
  fi

  # Restart
  info "Restarting LiteBin..."
  local restart_epoch
  restart_epoch=$(date +%s)
  compose_up "$install_dir" --force-recreate

  # Verify
  echo ""
  info "Waiting for services to start..."
  sleep 3

  if container_running_since litebin-orchestrator "$restart_epoch"; then
    echo "$target_release" > "${install_dir}/.version"
    echo ""
    echo -e "${GREEN}${BOLD}  LiteBin ${target_release} is running!${NC}"
    echo ""
    echo -e "  Manage:  ${DIM}cd ${install_dir} && docker compose logs -f --tail 100 orchestrator${NC}"
  else
    die "Orchestrator was not recreated — the update did not apply. Re-run: cd ${install_dir} && docker compose up -d --build (logs: docker compose logs orchestrator)"
  fi
}

# -- Auto-detect Update ------------------------------------------------------
update_litebin() {
  local is_master=false is_agent=false
  local master_dir=""

  # Detect master
  master_dir=$(detect_master_dir)
  [ -n "$master_dir" ] && is_master=true

  # Detect agent
  if docker ps --format '{{.Names}}' 2>/dev/null | grep -q "^litebin-agent$"; then
    is_agent=true
  fi

  # Nothing found
  if [ "$is_master" = false ] && [ "$is_agent" = false ]; then
    die "No LiteBin installation found. Run 'curl -fsSL ${L8B_IN} | bash -s master' or 'bash -s agent' first."
  fi

  # Both found
  if [ "$is_master" = true ] && [ "$is_agent" = true ]; then
    echo ""
    echo -e "  ${YELLOW}Both master and agent detected on this server.${NC}"
    echo ""
    echo "    1) Update master"
    echo "    2) Update agent"
    echo ""
    local choice
    echo -ne "  ${CYAN}Choose [1-2]:${NC} "
    _tty_read choice
    case "$choice" in
      2) update_agent ;;
      *) update_master ;;
    esac
    return
  fi

  # Only one found
  if [ "$is_master" = true ]; then
    update_master
  else
    update_agent
  fi
}

# -- Agent Update -------------------------------------------------------------

# Rebuild the agent image and restart agent + caddy; verify and persist .version.
apply_agent_update() {
  local install_dir="$1" target_release="$2"
  local agent_port
  agent_port=$(agent_published_port)

  info "Rebuilding agent image..."
  local build_out
  if ! build_out=$(cd "${install_dir}/agent" && docker build -t litebin-agent . 2>&1); then
    echo "$build_out" | tail -20 >&2
    die "agent image build failed (output above). Check 'df -h' — a full disk fails the build."
  fi
  echo "$build_out" | grep -E 'Successfully|Warning|Error|naming to' || true

  local certs_dir
  certs_dir=$(find_certs_dir "$install_dir")

  # Restart Caddy sidecar FIRST so the agent can push config to it on startup
  info "Restarting agent Caddy sidecar..."
  run_agent_caddy "$install_dir"

  local restart_epoch
  restart_epoch=$(date +%s)
  info "Restarting agent..."
  remove_container litebin-agent
  run_agent_container "$install_dir" "$certs_dir" "$agent_port"

  # Verify
  echo ""
  info "Waiting for agent to start..."
  sleep 3

  if container_running_since litebin-agent "$restart_epoch"; then
    echo "$target_release" > "${install_dir}/.version"
    echo ""
    echo -e "${GREEN}${BOLD}  Agent ${target_release} is running!${NC}"
    echo ""
    echo -e "  View logs: ${DIM}docker logs -f litebin-agent${NC}"
  else
    die "Agent did not start — the update did not apply. Check: docker logs -f litebin-agent"
  fi
}

update_agent() {
  local arch
  arch=$(detect_arch)

  local install_dir
  install_dir=$(find_install_dir)
  require_writable "$install_dir" "the agent update" "update"
  [ -d "${install_dir}/agent" ] || die "Agent installation not found at ${install_dir}/agent"

  ensure_docker
  harden_daemons

  # Get current version ("v0.0.0" when .version is missing — version_cmp can't parse "unknown")
  local current_version="v0.0.0"
  if [ -f "${install_dir}/.version" ]; then
    current_version=$(cat "${install_dir}/.version")
  fi

  # Get latest release
  local latest_release
  latest_release=$(get_latest_release)

  local pending_restart=""
  update_pending "${install_dir}/agent/litebin-agent" litebin-agent && pending_restart=" (pending restart)"

  show_update_header "LiteBin Agent Update" "$current_version" "$latest_release" "$pending_restart"

  # A staged update must apply even when the installed version matches latest.
  if [ -n "$pending_restart" ]; then
    warn "A downloaded update is not running yet."
    if prompt_yes "Restart agent now?"; then
      apply_agent_update "$install_dir" "$current_version"
    else
      info "Apply it by re-running this update when ready:"
      echo -e "  ${DIM}curl -fsSL ${L8B_IN} | bash -s update${NC}"
    fi
    exit 0
  fi

  local target_release
  select_target_release "$current_version" "$latest_release" "agent"
  target_release="$TARGET_RELEASE"

  # Download new agent binary
  download_and_verify \
    "https://github.com/${REPO}/releases/download/${target_release}/litebin-agent-${arch}-linux" \
    "${install_dir}/agent/litebin-agent" \
    "agent ${target_release} (${arch})"
  chmod +x "${install_dir}/agent/litebin-agent"

  write_agent_dockerfile "${install_dir}"

  # Confirm restart
  echo ""
  if ! prompt_yes "Restart agent now?"; then
    # Staged, not applied.
    echo "$target_release" > "${install_dir}/.version"
    info "Update staged — the running version is unchanged until you restart."
    info "Apply it by re-running this update when ready:"
    echo -e "  ${DIM}curl -fsSL ${L8B_IN} | bash -s update${NC}"
    exit 0
  fi

  apply_agent_update "$install_dir" "$target_release"
}

# -- Interactive Menu --------------------------------------------------------
# Usage text (shown for --help and when run non-interactively without a mode).
print_usage() {
  local latest
  latest=$(get_latest_release 2>/dev/null) || true
  echo -e "${BOLD}LiteBin Installer${NC}"
  [ -n "$latest" ] && echo -e "Latest LiteBin Version: ${latest}" || true
  echo ""
  echo "Usage:  curl -fsSL ${L8B_IN} | bash -s <mode>"
  echo ""
  echo "Modes:"
  echo "  master    Set up the master server (orchestrator + dashboard + Caddy)"
  echo "  agent     Set up an agent server (Linux only)"
  echo "  cli       Install the l8b CLI tool"
  echo "  update    Update LiteBin (auto-detects master or agent)"
  echo "  certs     Manage mTLS certs (interactive, or use --show-bundle / --regenerate)"
  echo "  set-domain <domain|sslip>  Change the platform domain on-server (sslip auto-detects the IP)"
  echo ""
  echo "Master flags (any of them makes the install non-interactive):"
  echo "  --domain <domain>        Use your own domain"
  echo "  --auto-domain            Tryout domain on this server's IP (<ip>.sslip.io; TLS may fail)"
  echo "  --create-admin           Create the 'admin' account with a generated password, printed at the end."
  echo "                           Only runs when the output is a terminal; otherwise it is skipped and a"
  echo "                           one-time setup link is printed instead."
  echo ""
  echo "Examples:"
  echo "  curl -fsSL ${L8B_IN} | bash -s master"
  echo "  curl -fsSL ${L8B_IN} | sudo bash -s master --auto-domain"
  echo "  curl -fsSL ${L8B_IN} | sudo bash -s master --domain example.com"
  echo "  curl -fsSL ${L8B_IN} | sudo bash -s master --domain example.com --create-admin"
  echo "  curl -fsSL ${L8B_IN} | bash -s agent"
  echo "  curl -fsSL ${L8B_IN} | bash -s cli"
  echo "  curl -fsSL ${L8B_IN} | bash -s update"
  echo "  curl -fsSL ${L8B_IN} | L8B_VERSION=v0.4.2 bash -s master   # pinned version"
}

show_menu() {
  # If no terminal at all (piped in CI/script), print usage and exit
  if ! [ -t 0 ] && ! [ -t 1 ]; then
    print_usage
    exit 1
  fi

  local master_dir agent_dir master_ver agent_ver
  master_dir=$(detect_master_dir)
  agent_dir=$(detect_agent_dir)
  master_ver=$(read_install_version "$master_dir")
  agent_ver=$(read_install_version "$agent_dir")

  echo ""
  echo -e "  ${PURPLE}██╗      █████╗ ██████╗ ██╗███╗   ██╗${NC}"
  echo -e "  ${PURPLE}██║     ██╔══██╗██╔══██╗██║████╗  ██║${NC}"
  echo -e "  ${PURPLE}██║     ╚█████╔╝██████╔╝██║██╔██╗ ██║${NC}"
  echo -e "  ${PURPLE}██║     ██╔══██╗██╔══██╗██║██║╚██╗██║${NC}"
  echo -e "  ${PURPLE}███████╗╚█████╔╝██████╔╝██║██║ ╚████║${NC}"
  echo -e "  ${PURPLE}╚══════╝ ╚════╝ ╚═════╝ ╚═╝╚═╝  ╚═══╝${NC}"
  echo ""
  local latest
  latest=$(get_latest_release 2>/dev/null) || true
  echo -e "  ${BOLD}LiteBin Installer${NC}"
  [ -n "$latest" ] && echo -e "  ${DIM}Latest LiteBin Version: ${latest}${NC}" || true
  echo ""
  echo "  This host:"
  if [ -n "$master_dir" ]; then
    if [ -n "$master_ver" ]; then
      echo -e "    Master:  ${GREEN}installed${NC}  ${CYAN}${master_ver}${NC}  ${DIM}(${master_dir})${NC}"
    else
      echo -e "    Master:  ${GREEN}installed${NC}  ${DIM}(${master_dir})${NC}"
    fi
  else
    echo -e "    Master:  ${DIM}not installed${NC}"
  fi
  if is_agent_installed; then
    if [ -n "$agent_ver" ]; then
      echo -e "    Agent:   ${GREEN}installed${NC}  ${CYAN}${agent_ver}${NC}"
    else
      echo -e "    Agent:   ${GREEN}installed${NC}"
    fi
  else
    echo -e "    Agent:   ${DIM}not installed${NC}"
  fi
  echo ""
  echo "  What would you like to do?"
  echo ""
  echo "    1) Master Server (orchestrator + dashboard + Caddy)"
  echo "    2) Agent (worker daemon)"
  echo "    3) CLI only (l8b deploy tool)"
  echo "    4) Multi-server certs (generate / regenerate / show bundle)"
  echo "    5) Update LiteBin"
  echo ""
  local choice
  echo -ne "  ${CYAN}Enter your choice [1-5]:${NC} "
  _tty_read choice
  echo ""

  case "$choice" in
    1) install_master ;;
    2) install_agent ;;
    3) install_cli ;;
    4) manage_certs ;;
    5) update_litebin ;;
    *) die "Invalid choice. Enter 1, 2, 3, 4, or 5." ;;
  esac
}

# -- Certs CLI helper --------------------------------------------------------
certs_cmd() {
  require_master_for_certs >/dev/null
  case "${1:-}" in
    --show-bundle) show_cert_bundle ;;
    --regenerate)  regenerate_certs ;;
    "")            manage_certs ;;
    *)             die "Unknown certs option: $1. Use --show-bundle or --regenerate." ;;
  esac
}

# -- Domain recovery ----------------------------------------------------------
# Change the platform domain via the orchestrator's set-domain, then restart it (boot sync rebuilds routing).
set_domain_cmd() {
  local domain="${1:-}"
  [ -n "$domain" ] || die "Usage: curl -fsSL ${L8B_IN} | sudo bash -s set-domain <domain|sslip>"

  if [ "$domain" = "sslip" ]; then
    local ip
    ip=$(detect_public_ip)
    [ -n "$ip" ] || die "Could not detect the public IP — pass the domain explicitly: set-domain <ip-dashed>.sslip.io"
    domain="${ip//./-}.sslip.io"
  fi

  local master_dir
  master_dir=$(detect_master_dir)
  [ -n "$master_dir" ] || die "No master installation found (looked for docker-compose.yml in /opt/litebin and ~/litebin)."

  if ! docker ps --format '{{.Names}}' 2>/dev/null | grep -q "^litebin-orchestrator$"; then
    die "Orchestrator container is not running. Start it first:  cd ${master_dir} && docker compose up -d"
  fi

  echo "Setting platform domain to ${CYAN}${domain}${NC} ..."
  (cd "$master_dir" && docker compose exec -T orchestrator /app/litebin-orchestrator set-domain "$domain") \
    || die "set-domain failed inside the orchestrator container"

  echo "Restarting orchestrator ..."
  (cd "$master_dir" && docker compose restart orchestrator)

  echo ""
  echo -e "${GREEN}Done.${NC} The dashboard follows the new domain once the restart completes (~10s)."
}

# -- Main --------------------------------------------------------------------
L8B_CMD="${1:-master}"
case "${1:-}" in
  master)  install_master "${@:2}" ;;
  agent)   install_agent "${2:-}" ;;
  cli)     install_cli ;;
  certs)   certs_cmd "${2:-}" ;;
  update)  update_litebin ;;
  set-domain) set_domain_cmd "${2:-}" ;;
  -h|--help|"help")
    print_usage
    ;;
  "")       show_menu ;;
  *)        die "Unknown mode: $1. Run with --help for usage." ;;
esac
