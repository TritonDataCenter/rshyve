#!/usr/bin/env bash
#
# Print the build stamp of this tree as shell exports.
#
#   eval "$(tools/build-stamp.sh)"
#   cargo build --locked --release -p rshyve
#
# Run it again before each build: the values are those of the tree at
# that moment. A tree that is not a repository of its own gets both
# variables unset, and the binary then reports `unstamped`.

set -euo pipefail

# CDPATH makes `cd` print the directory it found, ahead of `pwd`.
SRC_DIR="$(CDPATH='' cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd -P)"

# shellcheck source=tools/build-rev.sh
. "$SRC_DIR/tools/build-rev.sh"

build_stamp_exports "$SRC_DIR" "$(build_rev "$SRC_DIR")"
