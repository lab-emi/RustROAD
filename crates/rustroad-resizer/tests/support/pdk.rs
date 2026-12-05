// SPDX-License-Identifier: Apache-2.0
use std::fs;
use std::path::PathBuf;

pub fn sky130_typical() -> Option<PathBuf> {
    let root = std::env::var_os("RUSTROAD_TEST_PDK_ROOT")
        .map(PathBuf::from)
        .or_else(|| std::env::home_dir().map(|home| home.join("pdks")))?;
    let dirs = |path| {
        fs::read_dir(path)
            .into_iter()
            .flatten()
            .filter_map(|entry| entry.ok().map(|e| e.path()))
    };
    let mut libs: Vec<_> = dirs(root.join("sky130"))
        .flat_map(|image| dirs(image.join("root/ciel/sky130/versions")))
        .map(|v| v.join("sky130A/libs.ref/sky130_fd_sc_hd/lib/sky130_fd_sc_hd__tt_025C_1v80.lib"))
        .filter(|file| file.is_file())
        .collect();
    libs.sort();
    libs.into_iter().next()
}
