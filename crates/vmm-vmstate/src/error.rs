// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

/// Why the kernel state could not be read, checked or written.
///
/// The text is the same as the migration error it maps to, so a peer
/// reads the reason it read before this crate existed.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum StateError {
    #[error("vmm-data error: {0}")]
    VmmData(String),
    #[error("state import/export error: {0}")]
    State(String),
}
