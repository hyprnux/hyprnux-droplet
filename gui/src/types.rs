use hyprnux_droplet_core::core::discovery::Discovery;
use hyprnux_droplet_core::core::droplet::Droplet;
use hyprnux_droplet_core::core::hardware::Hardware;
use hyprnux_droplet_core::engine::state::State;
use hyprnux_droplet_core::repo::config::RepoConfig;

#[derive(Debug, Clone)]
pub struct AppData {
    pub hardware: Hardware,
    pub state: State,
    pub config: RepoConfig,
    pub available_droplets: Vec<DropletInfo>,
    pub resolved_droplets: Vec<Droplet>,
    /// What `hyprnux-droplet list` prints on stderr: a droplet ignored
    /// because another source provides it, a folder refused, the
    /// repository config's local keys dropped.
    pub notices: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct DropletInfo {
    pub droplet: Droplet,
    /// The source as `hyprnux-droplet list` shows it: `local, applied`,
    /// `local`, `system` or a repository name.
    pub source: String,
    /// Recorded as applied in the state file.
    pub is_active: bool,
    /// Every selector matches this machine, as the resolver and
    /// `list --matching` check it.
    pub is_matching: bool,
    /// Populated by conflict detection; not yet surfaced in the GUI (the
    /// install plan / conflicts view is not wired up on this pass).
    #[allow(dead_code)]
    pub conflicts: Vec<String>,
}

impl DropletInfo {
    /// One row per droplet `hyprnux-droplet list` shows, in its order and
    /// with its source label: the copy that won its name only.
    pub fn rows(discovery: &Discovery, state: &State, hardware: &Hardware) -> Vec<Self> {
        discovery
            .droplets
            .iter()
            .map(|found| Self {
                droplet: found.droplet.clone(),
                source: found.list_label(),
                is_active: state.is_applied(&found.droplet.name),
                is_matching: found.droplet.selectors.iter().all(|s| s.matches(hardware)),
                conflicts: Vec::new(),
            })
            .collect()
    }
}

impl AppData {
    pub fn active_droplets_count(&self) -> usize {
        self.state.applied_droplets.len()
    }

    pub fn matching_droplets_count(&self) -> usize {
        self.available_droplets
            .iter()
            .filter(|d| d.is_matching)
            .count()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hyprnux_droplet_core::core::discovery::{self, DropletSource, SourceSpec, Trust};
    use std::path::{Path, PathBuf};

    fn droplet_dir(part: &str) -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("..").join(part)
    }

    /// The system source read from `root` (a folder of droplets).
    fn system_at(root: PathBuf) -> SourceSpec {
        SourceSpec {
            source: DropletSource::System,
            root,
            trust: Trust::root_and_euid(),
            chain: false,
            applies: true,
        }
    }

    fn state_with_ipu6_applied() -> State {
        State::load_under(
            &droplet_dir("tests/fixtures/state-applied"),
            &Trust::root_and_euid().owners,
        )
        .unwrap()
    }

    // A local folder with `local_apply` shows `local, applied`,
    // the system droplets `system`, the applied state `is_active`; the
    // same rows as `hyprnux-droplet list`.
    #[test]
    fn rows_carry_the_list_labels_and_the_state() {
        let local = SourceSpec::dir(
            droplet_dir("tests/fixtures/droplets-ipu6"),
            Trust::root_and_euid(),
        )
        .applied();
        let found = discovery::discover(&[local, system_at(droplet_dir("droplets"))]);
        assert!(found.issues.is_empty(), "{:?}", found.issues);
        let hardware = Hardware::detect_from(&droplet_dir("tests/fixtures/sysfs-ipu6")).unwrap();

        let rows = DropletInfo::rows(&found, &state_with_ipu6_applied(), &hardware);
        let local_row = rows
            .iter()
            .find(|r| r.droplet.name.as_str() == "intel-ipu6-camera")
            .unwrap();
        assert_eq!(local_row.source, "local, applied");
        assert!(local_row.is_active);
        let system: Vec<_> = rows.iter().filter(|r| r.source == "system").collect();
        assert!(system.len() >= 5, "{}", system.len());
        assert!(system.iter().all(|r| !r.is_active));
        assert!(system
            .iter()
            .any(|r| r.droplet.name.as_str() == "camera-ov08x40-cvs"));
        assert_eq!(rows.len(), system.len() + 1);
    }

    // A name the local folder provides hides the system copy,
    // which is a notice, never a second row.
    #[test]
    fn local_copy_hides_the_system_one() {
        let local = SourceSpec::dir(droplet_dir("droplets"), Trust::root_and_euid()).applied();
        let found = discovery::discover(&[local, system_at(droplet_dir("droplets"))]);
        let hardware = Hardware::detect_from(&droplet_dir("tests/fixtures/sysfs-ipu6")).unwrap();

        let rows = DropletInfo::rows(&found, &State::new(), &hardware);
        assert!(!rows.is_empty());
        assert!(rows.iter().all(|r| r.source == "local, applied"));
        assert_eq!(found.issues.len(), rows.len(), "{:?}", found.issues);
        assert!(found
            .issues
            .iter()
            .all(|i| i.to_string().contains("the local source provides it")));
    }

    // Without `local_apply` a local folder is only `local`.
    #[test]
    fn local_without_apply_is_only_local() {
        let local = SourceSpec::dir(
            droplet_dir("tests/fixtures/droplets-ipu6"),
            Trust::root_and_euid(),
        );
        let found = discovery::discover(&[local]);
        let hardware = Hardware::detect_from(&droplet_dir("tests/fixtures/sysfs-ipu6")).unwrap();
        let rows = DropletInfo::rows(&found, &State::new(), &hardware);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].source, "local");
        assert!(!rows[0].is_active);
    }
}
