#!/usr/bin/env bash
# Start all import-demo stacks idempotently.
# Existing running containers are left alone; only missing or stopped ones are started.
#
# Usage:
#   bash up.sh                 # all 7 stacks (socket via compose)
#   bash up.sh --socket-run    # also/instead run socket via `docker run`
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
SOCKET_RUN=false

for arg in "$@"; do
  case "$arg" in
    --socket-run) SOCKET_RUN=true ;;
    -h|--help)
      echo "Usage: bash up.sh [--socket-run]"
      exit 0
      ;;
    *)
      echo "Unknown option: $arg" >&2
      exit 1
      ;;
  esac
done

ensure_container() {
  local name="$1"
  shift
  local state
  if state="$(docker inspect -f '{{.State.Running}}' "$name" 2>/dev/null)"; then
    if [[ "$state" == "true" ]]; then
      echo "[skip] $name is already running"
    else
      echo "[start] $name exists but is stopped — starting"
      docker start "$name" >/dev/null
    fi
  else
    echo "[create] $name is missing — creating"
    "$@"
  fi
}

ensure_compose() {
  local project="$1"
  local file="$2"
  echo "[ensure] $project ($file)"
  docker compose -p "$project" -f "$file" up -d --no-recreate
}

# 1. demo-single (standalone docker run, no compose labels)
ensure_container "demo-single" bash "$ROOT/single/run.sh"

# 1b. demo-flags (standalone docker run with typical user flags: env, labels, volume, restart)
ensure_container "demo-flags" bash "$ROOT/single-flags/run.sh"

# 2. demo-multi (3-service compose)
ensure_compose "demo-multi" "$ROOT/multi/compose.yaml"

# 3. demo-socket (compose by default, or standalone docker run with --socket-run)
if [[ "$SOCKET_RUN" == "true" ]]; then
  ensure_container "demo-socket-watch" \
    docker run -d --name demo-socket-watch \
      -v /var/run/docker.sock:/var/run/docker.sock \
      docker:27-cli \
      sh -c 'while true; do echo "[$(date +%T)] containers: $(docker ps -q | wc -l)"; sleep 10; done'
else
  ensure_compose "demo-socket" "$ROOT/socket/compose.yaml"
fi

# 4. demo-rawports (compose with explicit host port)
ensure_compose "demo-rawports" "$ROOT/rawports/compose.yaml"

# 5. demo-complex (5-service compose: multi-network, long/short volumes & binds, env_file, healthchains)
ensure_compose "demo-complex" "$ROOT/complex/compose.yaml"

# 6. demo-caddy (nested Caddy reverse proxy with inner compression, auto_https off)
ensure_compose "demo-caddy" "$ROOT/nested-caddy/compose.yaml"

# 7. demo-traefik (nested Traefik reverse proxy via file provider, no docker.sock)
ensure_compose "demo-traefik" "$ROOT/nested-traefik/compose.yaml"

echo "All demo stacks are up."
