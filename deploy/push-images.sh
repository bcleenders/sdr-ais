#!/usr/bin/env bash
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
REGISTRY="${REGISTRY:-azha.tail36e7a.ts.net:5000}"
TAG="${TAG:-$(git -C "$REPO_ROOT" rev-parse --short HEAD)}"
PLATFORM="${PLATFORM:-linux/arm64}"

log() { printf '\033[1;34m==>\033[0m %s\n' "$*"; }

for kind in guest host; do
  image="${REGISTRY}/sdr-ais-${kind}:${TAG}"
  log "Building and pushing ${image} (${PLATFORM})"
  docker buildx build \
    --platform "$PLATFORM" \
    --file "$REPO_ROOT/deploy/Dockerfile.${kind}" \
    --tag "$image" \
    --push \
    "$REPO_ROOT"
done

log "Pushed:"
printf '  %s/sdr-ais-guest:%s\n' "$REGISTRY" "$TAG"
printf '  %s/sdr-ais-host:%s\n' "$REGISTRY" "$TAG"
