#!/usr/bin/env bash
# Prepare the download for an installation without a source checkout.
set -euo pipefail
tag=${1:?expected vMAJOR.MINOR.PATCH}
dest=${2:?expected output directory}
[[ $tag =~ ^v(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)$ ]] || exit 1
version=${tag#v}
test "$(sed -n 's/^version = "\(.*\)"$/\1/p' rust/Cargo.toml)" = "$version"
test "$(node -p 'require("./frontend/package.json").version')" = "$version"

mkdir -p "$dest"
# Strip the local build section. Keep the same mounts, limits and health checks.
awk -v version="$version" '
  /^    build:$/ { build=1; next }
  /^    image:/ { build=0; count++; print "    image: ghcr.io/ilodezis/vitals:" version; next }
  !build { print }
  END { if (build || count != 1) exit 1 }
' docker-compose.yml > "$dest/compose.yaml"
cp .env.example "$dest/env.example"
awk -v heading="## $tag" '
  /^## / { show=($0 == heading); next }
  show { print }
' CHANGELOG.md > "$dest/notes.md"
grep -q '[^[:space:]]' "$dest/notes.md"
