//! T45: a relative patch target never reaches the current folder of the
//! process. Its own test binary: the current folder is global to the
//! process. The patcher takes a `PatchTarget`, which only holds the
//! absolute `/etc/hyprnux/hyprland.d/40-droplet-<name>.lua`: a relative
//! key is refused on load and cannot be built.

use std::fs;
use std::path::{Path, PathBuf};

use hyprnux_droplet_core::core::droplet::Droplet;
use hyprnux_droplet_core::core::types::PatchTarget;

/// Every entry under `root`, with its content for files, sorted.
fn listing(root: &Path) -> Vec<(PathBuf, Option<Vec<u8>>)> {
    let mut out = Vec::new();
    for entry in walkdir::WalkDir::new(root).follow_links(false) {
        let entry = entry.unwrap();
        let content = entry
            .file_type()
            .is_file()
            .then(|| fs::read(entry.path()).unwrap());
        out.push((entry.path().to_path_buf(), content));
    }
    out.sort();
    out
}

#[test]
fn test_t45_relative_target_leaves_current_folder_alone() {
    let tmp = tempfile::TempDir::new().unwrap();
    let cwd = tmp.path().join("cwd");
    fs::create_dir_all(cwd.join("etc/hyprnux/hyprland.d")).unwrap();
    fs::write(
        cwd.join("hyprland.conf"),
        "monitor = , preferred, auto, 1\n",
    )
    .unwrap();
    std::env::set_current_dir(&cwd).unwrap();
    let before = listing(&cwd);

    for key in [
        "hyprland.conf",
        "./hyprland.conf",
        "40-droplet-t.lua",
        "hyprland.d/40-droplet-t.lua",
        "etc/hyprnux/hyprland.d/40-droplet-t.lua",
        "./etc/hyprnux/hyprland.d/40-droplet-t.lua",
    ] {
        assert!(PatchTarget::new(key.to_string()).is_err(), "{key}");
        let yaml = format!(
            "name: t\nversion: 1\ndescription: \"test\"\n\
             selectors:\n  - type: pci\n    vendor: \"8086\"\n\
             patches:\n  \"{key}\":\n    mode: append\n    file: patches/x.lua\n"
        );
        assert!(
            Droplet::from_yaml_str(&yaml, Path::new("droplet.yaml")).is_err(),
            "{key} loaded"
        );
    }

    assert_eq!(listing(&cwd), before, "the current folder changed");
}
