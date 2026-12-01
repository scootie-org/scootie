#!/usr/bin/env bash
# Print the CI version string, once per build run. No build side effects.
# Usage: [SCOOTIE_VERSION=v1.2.3] tools/build-version.sh [nightly|testing] [branch]
set -euo pipefail
export LC_ALL=C

channel=${1:-nightly}
branch=${2:-master}
case $channel in
nightly | testing) ;;
*) echo "unknown build channel: $channel (expected nightly or testing)" >&2; exit 2 ;;
esac

version=${SCOOTIE_VERSION:-}
if [[ -z $version && ${GITHUB_REF:-} == refs/tags/v* ]]; then
    version=${GITHUB_REF#refs/tags/}
fi
if [[ -z $version ]]; then
    timestamp=$(date -u '+%Y%m%dT%H%M%S')
    if [[ $channel == nightly && -n $branch && $branch != dev && $branch != master ]]; then
        # Standard nightly builds come from `dev` (or local `master`); any
        # other branch gets a custom-nightly tag outside the standard channels.
        slug=$(printf '%s' "$branch" | tr '/' '-' | tr -cd '[:alnum:]._-')
        [[ -n $slug ]] || { echo "branch has no usable version characters" >&2; exit 2; }
        version="custom-nightly-${timestamp}-${slug}"
    else
        version="${channel}-${timestamp}"
    fi
fi

# This token also crosses an SSH shell boundary and enters artifact filenames.
# Reject whitespace/metacharacters instead of trying to quote arbitrary input.
if [[ ! $version =~ ^[a-zA-Z0-9][a-zA-Z0-9._+-]*$ ]]; then
    echo "invalid build version: use only letters, digits, '.', '_', '+', '-'" >&2
    exit 2
fi
printf '%s\n' "$version"
