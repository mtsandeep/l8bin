#!/usr/bin/env bash
# demo-flags — a plain `docker run` container exercising the typical flags,
# to verify the reconstructed compose.yaml carries exactly the user-set ones:
#   carried:  -p, -e (new AND image-var override), --label (new AND image-label
#             override), -v, --restart
#   stripped: the image's own ENV (PATH, NJS_VERSION, ...), its `maintainer`
#             label, its default ENTRYPOINT/CMD (none overridden here), and
#             docker's injected HOSTNAME
set -euo pipefail

docker volume create demo-flags-data >/dev/null
docker run -d --name demo-flags \
  -p 8107:80 \
  -e DEMO_FLAG=hello \
  -e NGINX_VERSION=9.9.9-overridden \
  --label demo.flags=ran \
  --label maintainer=demo \
  -v demo-flags-data:/usr/share/nginx/html \
  --restart unless-stopped \
  nginx:alpine
# A tiny custom page so the imported subdomain is recognizable.
docker exec demo-flags sh -c \
  'echo "<h1>demo-flags works</h1><p>docker run with typical user flags</p>" > /usr/share/nginx/html/index.html'
echo "demo-flags running on http://localhost:8107"
