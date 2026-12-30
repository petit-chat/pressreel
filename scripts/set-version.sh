#!/bin/sh
# Sets pressreel's version: the first `version =` line of Cargo.toml (the
# [package] one), then Cargo.lock's line for pressreel.
#
#   set-version.sh 0.2.0
set -eu
awk -v v="$1" '!done && /^version = "/ { $0 = "version = \"" v "\""; done = 1 } { print }' \
    Cargo.toml > Cargo.toml.new
mv Cargo.toml.new Cargo.toml
cargo update --workspace --quiet
