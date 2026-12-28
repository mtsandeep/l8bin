#!/usr/bin/env bash
# demo-single — a plain `docker run` container (NO compose labels).
# Exercises the standalone-container import path: scan groups it as its own
# single-container project (deploy_type Image).
set -euo pipefail

docker run -d --name demo-single -p 8101:80 nginx:alpine
# A tiny custom page so the imported subdomain is recognizable.
docker exec demo-single sh -c \
  'echo "<h1>demo-single works</h1><p>plain docker run, no compose labels</p>" > /usr/share/nginx/html/index.html'
echo "demo-single running on http://localhost:8101"
