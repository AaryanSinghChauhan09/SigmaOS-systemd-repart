// SPDX-License-Identifier: GPL-3.0-or-later
#![forbid(unsafe_code)]

use systemd_repart::find_backend;

#[test]
fn find_backend_returns_none_for_missing_binary() {
    // Arrange & Act & Assert
    assert!(find_backend("sigmaos-missing-repart-backend-xyz").is_none());
}
