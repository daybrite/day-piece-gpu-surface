// Copyright © The Daybrite Project
// SPDX-License-Identifier: MPL-2.0

fn main() {
    #[cfg(feature = "galaxy")]
    day_build::generate_locales().expect("generate Galaxy localization accessors");
}
