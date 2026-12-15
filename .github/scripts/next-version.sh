#!/usr/bin/env bash
# Reads tag names on stdin; prints the next auto version: highest vX.Y.Z (0.x only) with patch+1, or v0.1.0.
set -euo pipefail
latest=$(grep -E '^v0\.[0-9]+\.[0-9]+$' | sort -V | tail -n1 || true)
if [[ -z "$latest" ]]; then echo v0.1.0; exit 0; fi
IFS=. read -r major minor patch <<<"${latest#v}"
echo "v$major.$minor.$((patch + 1))"
