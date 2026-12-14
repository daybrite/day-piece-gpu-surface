// Copyright © The Daybrite Project
// SPDX-License-Identifier: MPL-2.0

pub use day_piece_gpu_surface_wgpu::galaxy_page as root;

day::resources!();
day::day_start!(options: res::window_options(), root);
