#!/usr/bin/env bash
# Source from the repository root with the Linux release target.
case "${1:-}" in
  linux-x64-gnu)
    CONTAINER_PLATFORM=linux/amd64
    BUILD_IMAGE=quay.io/pypa/manylinux_2_28_x86_64:2026.03.01-1@sha256:d5f19b5957cf25df7ac15465924cafe2358754a187e510af386bf9596598a372
    ;;
  linux-arm64-gnu)
    CONTAINER_PLATFORM=linux/arm64
    BUILD_IMAGE=quay.io/pypa/manylinux_2_28_aarch64:2026.03.01-1@sha256:34368babc008d6405b4b74c77868d6a5d15b6010cb953574d1f2bb9184392a9b
    ;;
  *)
    echo "Unsupported Linux release target: ${1:-}" >&2
    return 1
    ;;
esac
RUNTIME_IMAGE=almalinux:8.10@sha256:2d0f2eb2a83cc09dbc2eb92fade4dbe8f709628149e81aa00aec70630406603b

build_linux_release_image() {
  docker build --platform "$CONTAINER_PLATFORM" \
    --file rust/scripts/release-builder.Dockerfile \
    --build-arg BUILD_IMAGE="$BUILD_IMAGE" \
    --build-arg RUST_VERSION="$1" \
    --tag zvec-grep-release-builder .
}
