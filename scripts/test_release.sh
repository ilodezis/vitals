#!/usr/bin/env bash
set -euo pipefail
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
tag=v$(node -p 'require("./frontend/package.json").version')
bash scripts/package-release.sh "$tag" "$tmp"
cmp .env.example "$tmp/env.example"
grep -Fxq "    image: ghcr.io/ilodezis/vitals:${tag#v}" "$tmp/compose.yaml"
if grep -Eq '^[[:space:]]*(build|context|args):|:local$' "$tmp/compose.yaml"; then exit 1; fi
grep -Fq './data/db:/data/db' "$tmp/compose.yaml"
grep -Fq '127.0.0.1:8000:8000' "$tmp/compose.yaml"
for bad in 1.0.0 v01.0.0 v1.0.0-rc.1 v9999.0.0; do
  if bash scripts/package-release.sh "$bad" "$tmp"; then exit 1; fi
done
if command -v docker >/dev/null; then
  cp "$tmp/env.example" "$tmp/.env"
  docker compose -f "$tmp/compose.yaml" config -q
fi
