#!/usr/bin/env bash
# Prints, as `key=value` lines for $GITHUB_OUTPUT, what a release tag publishes:
#   version  the tag without its `v`
#   image    ghcr.io/<owner>/<repository>, in lower case
#   tags     the image names to push, comma-separated
#   created  now, RFC 3339
# Fails when the tag is not the version in Cargo.toml.
#
# Reads GITHUB_REF_NAME (the tag) and GITHUB_REPOSITORY. Run it by hand to see what a tag
# would publish:  GITHUB_REF_NAME=v0.2.0 GITHUB_REPOSITORY=rtlbd/msgproxy .github/release-tags.sh
set -euo pipefail

tag="${GITHUB_REF_NAME:?the tag}"
repository="${GITHUB_REPOSITORY:?owner/repository}"

if ! [[ "$tag" =~ ^v[0-9]+\.[0-9]+\.[0-9]+(-[0-9A-Za-z.-]+)?$ ]]; then
  echo "::error::${tag} is not a release tag: use vX.Y.Z, or vX.Y.Z-rc.1 for a pre-release" >&2
  exit 1
fi
version="${tag#v}"

cargo_toml="$(dirname "$0")/../Cargo.toml"
crate="$(sed -n 's/^version = "\(.*\)"$/\1/p' "$cargo_toml" | head -n 1)"
if [ "$version" != "$crate" ]; then
  echo "::error::tag ${tag} is not the version in Cargo.toml (${crate}): set the version, commit, and tag that commit" >&2
  exit 1
fi

image="ghcr.io/${repository,,}"
tags="${image}:${version}"
# A release moves `latest` and its minor line; a pre-release is only itself.
if [[ "$version" != *-* ]]; then
  tags="${tags},${image}:${version%.*},${image}:latest"
fi

echo "version=${version}"
echo "image=${image}"
echo "tags=${tags}"
echo "created=$(date -u +%Y-%m-%dT%H:%M:%SZ)"
