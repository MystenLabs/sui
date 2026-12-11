#!/bin/bash
# Copyright (c) Mysten Labs, Inc.
# SPDX-License-Identifier: Apache-2.0
#
# Run a local cluster (four validators, two fullnodes and two stress clients,
# after sui-operations' Antithesis compose file) deterministically under
# DERP (https://github.com/mlogan/derp): build the binaries with rooms for the
# rewriter, make the genesis, and run run.yaml under the supervisor.
#
#   scripts/derp/run.sh [--split REV | --split-merge-base | --split-release]
#                       [derp run options...]
#
# --split REV makes a split cluster: the hosts in SPLIT_HOSTS (default
# "validator1 validator3 fullnode1") run sui-node built at REV, and the rest
# run this checkout's build. REV is checked out in a worktree that run.sh
# makes under ~/.cache/sui-derp-split and built into target/derp-split.
# REV's `sui` makes the genesis at REV's max protocol version. The run is
# refused unless this checkout has the same protocol-config snapshot for it,
# and, for a REV on no release branch, unless REV's sui-framework-snapshot
# manifest has that version, because main changes its unreleased version in
# place. Stress always runs this checkout's
# build, so its Move packages must link against REV's framework.
#
# --split-merge-base uses this branch's merge base with origin/main as REV. It
# skips the manifest check: the two sides differ only by this branch's commits,
# so a refused snapshot or a fork means the branch changes that version.
# --split-release uses the head of the newest origin/releases/sui-v*-release.
# Both fetch the refs they need first.
#
# DERP comes from Homebrew: run.sh installs the latest release of
# mlogan/derp/derp on first use, and `brew upgrade mlogan/derp/derp` updates
# it. DERP_DIR names a DERP checkout to build and use instead. SCRATCH is the run's
# directory (default scripts/derp/scratch: host directories, stdout.N and
# stderr.N per process), SUI_CARGO_FLAGS extra flags for the builds (such as
# --no-default-features, for the system allocator and a seeded heap).
# TIDEHUNTER=1 builds the nodes on tidehunter instead of RocksDB, into target
# directories of their own; in split mode REV must support the
# typed-store/tidehunter feature too.
#
# Concurrent runs from one checkout are not supported: they share bin/ and
# cluster/.
set -euo pipefail

# An exported CDPATH would make cd print the directory into these.
unset CDPATH
# git sets these for bisect, hooks and aliases, and they override `git -C`.
# shellcheck disable=SC2046
unset $(git rev-parse --local-env-vars)
here=$(cd "$(dirname "$0")" && pwd -P)
# Through a symlink, $here is another directory, whose bin/ would be deleted below.
[[ -f $here/run.yaml && -f $here/genesis.py ]] || { echo "run scripts/derp/run.sh by its own path" >&2; exit 1; }
sui_dir=$(cd "$here/../.." && pwd)
scratch=${SCRATCH:-$here/scratch}
venv=$here/.venv
validators="validator1 validator2 validator3 validator4"
hosts="$validators fullnode1 observer-fullnode1"
split_hosts=${SPLIT_HOSTS:-validator1 validator3 fullnode1}
split_hosts=${split_hosts//[[:space:]]/ }
usage="usage: run.sh [--split REV | --split-merge-base | --split-release] [derp run options...]"

split_rev=
check_released=1
set_split() {
    [[ -z $split_rev && -n $1 ]] || { echo "$usage" >&2; exit 1; }
    split_rev=$1
}
fetch() {
    git -C "$sui_dir" fetch -q origin "$@" \
        || echo "could not fetch from origin; using the local refs" >&2
}
while [[ $# -gt 0 ]]; do
    case $1 in
        --split)
            [[ $# -ge 2 ]] || { echo "$usage" >&2; exit 1; }
            set_split "$2"
            shift 2
            ;;
        --split-merge-base)
            fetch main
            base=$(git -C "$sui_dir" merge-base HEAD origin/main) \
                || { echo "no merge base with origin/main" >&2; exit 1; }
            set_split "$base"
            check_released=0
            shift
            ;;
        --split-release)
            fetch '+refs/heads/releases/*:refs/remotes/origin/releases/*'
            release=$(git -C "$sui_dir" for-each-ref --sort=-version:refname --count=1 \
                --format='%(refname)' 'refs/remotes/origin/releases/sui-v*-release')
            [[ -n $release ]] || { echo "no origin/releases/sui-v*-release branch" >&2; exit 1; }
            set_split "$release"
            shift
            ;;
        *) break ;;
    esac
done
for arg in "$@"; do
    case $arg in
        -h | --help) echo "$usage"; exit 0 ;;
        --split*) echo "$usage" >&2; exit 1 ;;
        --scratch* | --manifest*) echo "run.sh sets --scratch (use SCRATCH) and --manifest" >&2; exit 1 ;;
    esac
done
command -v cargo >/dev/null || { echo "cargo is not on PATH" >&2; exit 1; }
# The guests do not see these, so the genesis would not match the nodes' config.
unset SUI_PROTOCOL_CONFIG_CHAIN_OVERRIDE SUI_PROTOCOL_CONFIG_OVERRIDE_ENABLE

if [[ -n $split_rev ]]; then
    split_validator=0
    for h in $split_hosts; do
        [[ " $hosts " == *" $h "* ]] || { echo "SPLIT_HOSTS: unknown host $h" >&2; exit 1; }
        if [[ " $validators " == *" $h "* ]]; then split_validator=1; fi
    done
    # With every validator on this checkout, the network upgrades past what REV supports.
    [[ $split_validator == 1 ]] || { echo "SPLIT_HOSTS must include a validator" >&2; exit 1; }

    split_sha=$(git -C "$sui_dir" rev-parse --verify "$split_rev^{commit}")
    genesis_version=$(git -C "$sui_dir" show "$split_sha:crates/sui-protocol-config/src/lib.rs" \
        | sed -n 's/^const MAX_PROTOCOL_VERSION: u64 = \([0-9][0-9]*\);$/\1/p')
    [[ $genesis_version =~ ^[0-9]+$ ]] || { echo "no MAX_PROTOCOL_VERSION found at $split_sha" >&2; exit 1; }
    # A release branch's version is fixed, but one that a patch release added is
    # not in its manifest. Main changes its unreleased version in place.
    if [[ -n $(git -C "$sui_dir" branch -r --contains "$split_sha" --list 'origin/releases/*') ]]; then
        check_released=0
    fi
    if [[ $check_released == 1 ]]; then
        released=$(git -C "$sui_dir" show "$split_sha:crates/sui-framework-snapshot/manifest.json" \
            | "${PYTHON:-/usr/bin/python3}" -c 'import json, sys; print(max(map(int, json.load(sys.stdin))))')
        if (( genesis_version > released )); then
            echo "protocol version $genesis_version is not in $split_sha's framework manifest (latest: $released)" >&2
            exit 1
        fi
    fi
    snap=crates/sui-protocol-config/src/snapshots/sui_protocol_config__test__version_$genesis_version.snap
    git -C "$sui_dir" cat-file -e "$split_sha:$snap" 2>/dev/null \
        || { echo "$split_sha has no $snap" >&2; exit 1; }
    [[ -f $sui_dir/$snap ]] \
        || { echo "this checkout does not support protocol version $genesis_version of $split_sha; rebase it" >&2; exit 1; }
    if ! cmp -s <(git -C "$sui_dir" show "$split_sha:$snap") "$sui_dir/$snap"; then
        echo "protocol version $genesis_version is configured differently at $split_sha and here ($snap)." >&2
        echo "Unless this branch changes that version, rebase onto origin/main or choose a newer REV." >&2
        exit 1
    fi

    # Outside this checkout, so that its .cargo/config.toml does not apply to REV's build.
    split_src=$HOME/.cache/sui-derp-split/$(printf %s "$sui_dir" | shasum | cut -c1-12)/src
    if [[ ! -e $split_src/.git ]]; then
        mkdir -p "$(dirname "$split_src")"
        # -f replaces a registration left behind when the directory was deleted.
        git -C "$sui_dir" worktree add -f --detach "$split_src" "$split_sha"
    else
        # A build may have rewritten Cargo.lock; any other change would be built as REV.
        if [[ -n $(git -C "$split_src" status --porcelain --untracked-files=no -- . ':!Cargo.lock') ]]; then
            echo "$split_src has local changes; commit or discard them" >&2
            exit 1
        fi
        # Checking out only when needed keeps REV's binaries from relinking on every run.
        if ! git -C "$split_src" diff --quiet HEAD -- Cargo.lock; then
            git -C "$split_src" checkout HEAD -- Cargo.lock
        fi
        if [[ $(git -C "$split_src" rev-parse HEAD) != "$split_sha" ]]; then
            git -C "$split_src" checkout --detach "$split_sha"
        fi
    fi
fi

if [[ -n ${DERP_DIR:-} ]]; then
    derp=$(cd "$DERP_DIR" && pwd)
    (cd "$derp" && CARGO_TARGET_DIR=$derp/target cargo build --release --workspace)
    derp_bin=$derp/target/release/derp
else
    command -v brew >/dev/null || { echo "install Homebrew, or set DERP_DIR to a DERP checkout" >&2; exit 1; }
    if ! brew list --formula mlogan/derp/derp >/dev/null 2>&1; then
        cargo=$(command -v cargo)
        brew tap mlogan/derp https://github.com/mlogan/derp
        brew install mlogan/derp/derp
        hash -r
        # Where the formula has no bottle, Homebrew builds derp with its own rust.
        if [[ $(command -v cargo) != "$cargo" ]]; then
            echo "Homebrew's cargo now hides $cargo; run: brew uninstall --ignore-dependencies rust" >&2
            exit 1
        fi
    fi
    derp_bin=$(brew --prefix)/bin/derp
fi
echo "using $("$derp_bin" --version) at $derp_bin"

flags=${SUI_CARGO_FLAGS:-}
suffix=
if [[ ${TIDEHUNTER:-} == 1 ]]; then
    export USE_TIDEHUNTER=1
    suffix=-tidehunter
    flags="$flags --features typed-store/tidehunter"
fi

# build SRC TARGET BIN... builds sui-node and BIN...
build() {
    local src=$1 target=$2
    shift 2
    local bins=()
    for b in "$@"; do bins+=(--bin "$b"); done
    if [[ -n ${SUI_CARGO_FLAGS:-} ]]; then
        # Other workspace members turn sui-node's default features back on.
        # shellcheck disable=SC2086
        (cd "$src" && CARGO_TARGET_DIR=$target "$derp_bin" cargo build --release $flags -p sui-node --bin sui-node)
    else
        bins+=(--bin sui-node)
    fi
    # shellcheck disable=SC2086
    (cd "$src" && CARGO_TARGET_DIR=$target "$derp_bin" cargo build --release $flags "${bins[@]}")
}

# The builds go to target directories of their own: `derp cargo` links
# through `derp cc`, and sharing target/ would rebuild it both ways.
target=$sui_dir/target/derp$suffix
rm -rf "$here/bin"
mkdir -p "$here/bin"
build "$sui_dir" "$target" stress sui
genesis_args=("$target/release/sui" "$here/cluster.tmp")
if [[ -n $split_rev ]]; then
    split_target=$sui_dir/target/derp-split$suffix
    build "$split_src" "$split_target" sui
    # `sui genesis` writes its build's config defaults, so each half makes its own configs.
    genesis_args=("$split_target/release/sui" "$here/cluster.tmp" "$target/release/sui")
    for h in $validators; do
        if [[ " $split_hosts " != *" $h "* ]]; then genesis_args+=("$h"); fi
    done
fi
ln -s "$target/release/stress" "$here/bin/stress"
for h in $hosts; do
    mkdir -p "$here/bin/$h"
    ln -s "$target/release/sui-node" "$here/bin/$h/sui-node"
done
if [[ -n $split_rev ]]; then
    for h in $split_hosts; do
        ln -sf "$split_target/release/sui-node" "$here/bin/$h/sui-node"
    done
    echo "split cluster: $split_hosts run $split_sha; the rest run $(git -C "$sui_dir" describe --always --abbrev=40 --dirty --exclude="*")"
fi

# genesis.yaml fixes every key, so the genesis is the same on every run with the same `sui`.
if ! "$venv/bin/python" -c 'import yaml, cryptography' 2>/dev/null; then
    rm -rf "$venv"
    "${PYTHON:-/usr/bin/python3}" -m venv "$venv"
    "$venv/bin/pip" install --quiet pyyaml cryptography
fi
rm -rf "$here/cluster" "$here/cluster.tmp"
"$venv/bin/python" "$here/genesis.py" "${genesis_args[@]}"
mv "$here/cluster.tmp" "$here/cluster"

echo "process output: $scratch/stdout.N and stderr.N; run.failure in the report names a failed process"
exec "$derp_bin" run -v --manifest "$here/run.yaml" --capture --capture-stderr \
    --scratch "$scratch" "$@"
