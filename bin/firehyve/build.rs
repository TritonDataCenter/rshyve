// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Stamp the build into the binary.
//!
//! The build driver supplies the revision. This script runs no git,
//! because the illumos build host holds no clone. See the shared file
//! below for the failure that rule prevents.

include!("../../crates/vmm-machine/src/build_rev.rs");

/// Where the shared rule lives, relative to this package.
const BUILD_REV_SRC: &str = "../../crates/vmm-machine/src/build_rev.rs";

fn main() {
    println!("cargo:rerun-if-changed={BUILD_REV_SRC}");

    emit_build_info();
}
