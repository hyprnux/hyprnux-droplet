//! Where the read-only commands (`list`, `plan`, `validate`,
//! `install --dry-run`) look for droplets and hardware. They share the
//! discovery of the core library, and the one query of pacman, the read-only
//! listing of pending system updates (`ask_updates`), which only the real
//! root is asked.

use std::path::{Component, Path, PathBuf};

use colored::Colorize;
use hyprnux_droplet_core::catalog::overlay::lay_over_system;
use hyprnux_droplet_core::catalog::reader::CatalogRead;
use hyprnux_droplet_core::core::discovery::{self, Discovery, Severity, SourceSpec, Trust};
use hyprnux_droplet_core::core::edition::Edition;
use hyprnux_droplet_core::core::hardware::Hardware;
use hyprnux_droplet_core::core::system::{SystemFacts, SystemUpdates};
use hyprnux_droplet_core::engine::packages::Pacman;
use hyprnux_droplet_core::engine::state::{AppliedDroplet, State};
use hyprnux_droplet_core::repo::config::{RepoConfig, CONFIG_FILE};

#[derive(Debug, Clone, Default, clap::Args)]
pub struct ReadOptions {
    /// Read droplets from this folder only (no system source, no git cache)
    #[arg(long, value_name = "DIR")]
    pub droplets_dir: Option<PathBuf>,

    /// Read hardware, system droplets and repository config under this root
    #[arg(long, value_name = "DIR", value_parser = absolute_root)]
    pub sysroot: Option<PathBuf>,
}

/// The value of `--sysroot`, refused unless it is an absolute path: an empty
/// or a relative one would put every read under the current folder.
fn absolute_root(text: &str) -> Result<PathBuf, String> {
    let root = PathBuf::from(text);
    if root.is_absolute() {
        return Ok(root);
    }
    Err(format!(
        "{text} must be absolute to be read under --sysroot"
    ))
}

impl ReadOptions {
    fn root(&self) -> &Path {
        self.sysroot.as_deref().unwrap_or(Path::new("/"))
    }

    pub fn hardware(&self) -> anyhow::Result<Hardware> {
        Ok(match &self.sysroot {
            Some(root) => Hardware::detect_from(root)?,
            None => Hardware::detect()?,
        })
    }

    /// Bootable kernels and installed packages, under the same root as the
    /// hardware. Read only.
    pub fn system_facts(&self) -> SystemFacts {
        SystemFacts::read(self.root())
    }

    /// True when a read flag is given: only read-only commands honour them.
    pub fn is_set(&self) -> bool {
        self.droplets_dir.is_some() || self.sysroot.is_some()
    }

    /// What pacman says about pending system updates, for a read command.
    /// With a read flag nothing is asked and the answer is `Unknown`: under
    /// `--sysroot` the pacman of this machine does not speak for the tree,
    /// and the droplets of `--droplets-dir` are a preview the real install
    /// never reads. Silent, whatever the answer.
    pub fn updates(&self) -> SystemUpdates {
        if self.is_set() {
            SystemUpdates::Unknown
        } else {
            ask_updates()
        }
    }

    /// The applied droplets, read under the same root as the hardware, with
    /// the same owners as the system source. A missing state file means
    /// nothing is applied; a link, a file writable by others or too large
    /// is refused.
    pub fn state(&self) -> anyhow::Result<State> {
        Ok(State::load_under(self.root(), &self.trust().owners)?)
    }

    /// The edition for a read command: `HYPRNUX_EDITION`, else the
    /// os-release file under the same root, with the same owners as the
    /// system source; never a default.
    pub fn edition(&self) -> anyhow::Result<Edition> {
        Ok(Edition::for_reading(self.root(), &self.trust())?)
    }

    /// The repository config. `local_apply` and `local_owners`
    /// are kept only from a file the system source's owners trust, checked
    /// from the root down (root alone without `--sysroot`); otherwise they
    /// are dropped with a warning on stderr.
    fn repo_config(&self) -> anyhow::Result<RepoConfig> {
        let (path, top) = match &self.sysroot {
            Some(root) => (rebase(root, Path::new(CONFIG_FILE))?, root.clone()),
            None => (PathBuf::from(CONFIG_FILE), PathBuf::from("/")),
        };
        let (mut config, warning) = RepoConfig::load_trusted(&path, &top, &self.trust())?;
        if let Some(warning) = warning {
            eprintln!("{} {}", "!".yellow(), warning);
        }
        if let Some(root) = &self.sysroot {
            config.cache_dir = rebase(root, &config.cache_dir)?;
        }
        Ok(config)
    }

    /// Root owns the system source and the git caches. Under `--sysroot`, a
    /// tree built by the user running the command is accepted too: these
    /// commands only read.
    fn trust(&self) -> Trust {
        if self.sysroot.is_some() {
            Trust::root_and_euid()
        } else {
            Trust::root_only()
        }
    }

    /// Whether every folder from `/` to each source is checked too: when
    /// root reads.
    fn chained() -> bool {
        discovery::running_as_root()
    }

    /// Sources in priority order: the system folder, the `local_dirs` of
    /// the repository config, then the git caches. `all_repos`
    /// also reads disabled repositories (`validate`). The returned notes
    /// are warnings about repositories not cloned. A `--droplets-dir`
    /// folder is the only source. A local folder is owned by root or the
    /// user running the command (root alone when root reads), and is read
    /// at its own path, even under `--sysroot`. When root reads, every
    /// source is checked from `/`. With `local_apply`
    /// the local folders come first and are planned like the system one;
    /// an owner of `local_owners` is trusted for them too.
    pub fn sources(&self, all_repos: bool) -> anyhow::Result<(Vec<SourceSpec>, Vec<String>)> {
        let chain = |spec: SourceSpec| {
            if Self::chained() {
                spec.chained()
            } else {
                spec
            }
        };
        if let Some(dir) = &self.droplets_dir {
            let spec = SourceSpec::dir(dir.clone(), Trust::root_and_euid());
            return Ok((vec![chain(spec)], Vec::new()));
        }

        // The same sources as the GUI: one builder in the core.
        let config = self.repo_config()?;
        Ok(discovery::read_sources(
            &config,
            self.root(),
            self.trust(),
            all_repos,
            Self::chained(),
        ))
    }

    pub fn discover(&self, all_repos: bool) -> anyhow::Result<(Discovery, Vec<String>)> {
        let (specs, notes) = self.sources(all_repos)?;
        Ok((discovery::discover(&specs), notes))
    }

    /// [`ReadOptions::discover`] for the droplets a real install would plan
    /// from, with the catalogue of the machine laid over what the sources
    /// found, and what the store said when it was read.
    ///
    /// With a read flag, or without an edition (a command that could not read
    /// one), nothing is laid over and nothing is read from the store: the
    /// store belongs to this machine, not to the tree a flag points at, and
    /// the catalogue only offers the droplets of an edition. Anything wrong
    /// with the catalogue itself leaves the droplets of the package, as
    /// [`lay_over_system`] says.
    pub fn discover_with_catalog(
        &self,
        edition: Option<Edition>,
        applied: &[AppliedDroplet],
    ) -> anyhow::Result<(Discovery, Option<CatalogRead>)> {
        let (found, _) = self.discover(false)?;
        match edition {
            Some(edition) if !self.is_set() => {
                let laid = lay_over_system(found, edition, applied);
                Ok((laid.discovery, Some(laid.read)))
            }
            _ => Ok((found, None)),
        }
    }
}

/// Asks the pacman of this machine whether system updates are pending, with
/// its read-only listing (no root, no network). Silent: the caller decides
/// whether an answer that is not known is worth a line.
pub(super) fn ask_updates() -> SystemUpdates {
    Pacman::system().pending()
}

/// Says in one line on standard error that pacman could not say whether
/// system updates are pending, when `updates` is `Unknown`, and nothing
/// otherwise. Never a refusal: the plan goes on as it would without the
/// check. The text is neutral because the install and its dry run say it
/// alike.
pub(super) fn say_if_unknown(updates: SystemUpdates) {
    if updates == SystemUpdates::Unknown {
        eprintln!(
            "{} pacman could not say whether system updates are pending: the check is skipped",
            "!".yellow()
        );
    }
}

/// `path` (absolute, without `..`) moved under `root`.
pub fn rebase(root: &Path, path: &Path) -> anyhow::Result<PathBuf> {
    if !path.is_absolute() {
        anyhow::bail!(
            "{} must be absolute to be read under --sysroot",
            path.display()
        );
    }
    let mut out = root.to_path_buf();
    for component in path.components() {
        match component {
            Component::RootDir => {}
            Component::Normal(part) => out.push(part),
            _ => anyhow::bail!(
                "{} must not contain '.' or '..' to be read under --sysroot",
                path.display()
            ),
        }
    }
    Ok(out)
}

/// Prints every discovery issue on standard error: never silent.
pub fn print_issues(discovery: &Discovery) {
    for issue in &discovery.issues {
        match issue.severity() {
            Severity::Error => eprintln!("{} {}", "✗".red(), issue),
            Severity::Warning => eprintln!("{} {}", "!".yellow(), issue),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hyprnux_droplet_core::core::discovery::DropletSource;

    fn fixture(name: &str) -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../tests/fixtures")
            .join(name)
    }

    // A read flag asks pacman nothing: the answer is `Unknown` with a
    // sysroot, with a droplets folder and with both. The source says the
    // flag is looked at before pacman is asked.
    #[test]
    fn test_updates_are_not_asked_under_a_read_flag() {
        let root = Some(PathBuf::from("/nonexistent-root"));
        let dir = Some(fixture("droplets-ipu6"));
        let cases = [(None, root.clone()), (dir.clone(), None), (dir, root)];
        for (droplets_dir, sysroot) in cases {
            let opts = ReadOptions {
                droplets_dir,
                sysroot,
            };
            assert_eq!(opts.updates(), SystemUpdates::Unknown);
        }
        let source = include_str!("sources.rs");
        let code = source.split("\n#[cfg(test)]\nmod tests {").next().unwrap();
        let body = &code[code.find("pub fn updates(").unwrap()..];
        assert!(body.find("is_set()").unwrap() < body.find("ask_updates()").unwrap());
    }

    #[test]
    fn test_droplets_dir_is_the_only_source() {
        let opts = ReadOptions {
            droplets_dir: Some(fixture("droplets-ipu6")),
            sysroot: None,
        };
        let (specs, notes) = opts.sources(true).unwrap();
        assert_eq!(
            specs,
            vec![SourceSpec::dir(
                fixture("droplets-ipu6"),
                Trust::root_and_euid()
            )]
        );
        assert!(notes.is_empty());
    }

    #[test]
    fn test_sysroot_moves_every_read_under_it() {
        let root = fixture("sysfs-ipu6");
        let opts = ReadOptions {
            droplets_dir: None,
            sysroot: Some(root.clone()),
        };

        let (specs, notes) = opts.sources(false).unwrap();
        assert_eq!(specs.len(), 1);
        assert_eq!(specs[0].source, DropletSource::System);
        assert_eq!(specs[0].root, root.join("usr/share/hyprnux/droplets"));
        assert!(specs[0].trust.owners.contains(&0));
        assert!(!specs[0].chain);
        assert!(notes.is_empty());

        // No repos.yaml under the root: the default repository, looked for
        // under the root, is not cloned there.
        let (_, notes) = opts.sources(true).unwrap();
        assert_eq!(notes, vec!["Repository 'official' not cloned".to_string()]);

        let hw = opts.hardware().unwrap();
        assert_eq!(hw.acpi_devices.len(), 4);
        assert!(hw.dmi.product_name.is_empty());
    }

    // `install --dry-run` reads the state file under --sysroot.
    #[test]
    fn test_state_is_read_under_sysroot() {
        use hyprnux_droplet_core::core::types::DropletName;

        let applied = ReadOptions {
            droplets_dir: None,
            sysroot: Some(fixture("state-applied")),
        };
        let state = applied.state().unwrap();
        let camera = DropletName::new("intel-ipu6-camera".to_string()).unwrap();
        assert!(state.is_applied(&camera));
        assert!(applied.is_set());

        // No state file: nothing applied.
        let bare = ReadOptions {
            droplets_dir: None,
            sysroot: Some(fixture("sysfs-ipu6")),
        };
        assert!(bare.state().unwrap().applied_droplets.is_empty());
        assert!(!ReadOptions::default().is_set());
    }

    // An unreadable state file is an error, never « nothing applied ».
    #[test]
    fn test_invalid_state_is_an_error() {
        let broken = ReadOptions {
            droplets_dir: None,
            sysroot: Some(fixture("state-invalid")),
        };
        assert!(broken.state().is_err());
    }

    // A state file whose package name is a pacman option never
    // loads, so no command that loads it reaches pacman.
    #[test]
    fn test_state_with_option_as_package_refused() {
        let bad = ReadOptions {
            droplets_dir: None,
            sysroot: Some(fixture("state-bad-package")),
        };
        let error = format!("{:#}", bad.state().unwrap_err());
        assert!(error.contains("--cascade"), "{error}");
    }

    // State: a state file that is a link is refused, never followed.
    #[test]
    fn test_state_link_refused() {
        use std::os::unix::fs::{symlink, PermissionsExt};

        let root = crate::test_dirs::scratch("cli-state-link-");
        let dir = root.join("etc/hyprnux/droplets");
        std::fs::create_dir_all(&dir).unwrap();
        for part in ["", "etc", "etc/hyprnux", "etc/hyprnux/droplets"] {
            let path = root.join(part);
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let real = fixture("state-applied/etc/hyprnux/droplets/state.yaml");
        symlink(&real, dir.join("state.yaml")).unwrap();
        let linked = ReadOptions {
            droplets_dir: None,
            sysroot: Some(root.to_path_buf()),
        };
        let error = format!("{:#}", linked.state().unwrap_err());
        assert!(error.contains("is a link"), "{error}");
    }

    /// A sysroot in a scratch folder whose repos.yaml lists `local` in
    /// `local_dirs` and no repository; every folder 0755.
    fn sysroot_with_local(local: &Path) -> crate::test_dirs::Scratch {
        use std::os::unix::fs::PermissionsExt;

        let root = crate::test_dirs::scratch("cli-local-dirs-");
        let dir = root.join("etc/hyprnux/droplets");
        std::fs::create_dir_all(&dir).unwrap();
        for part in ["", "etc", "etc/hyprnux", "etc/hyprnux/droplets"] {
            let path = root.join(part);
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let yaml = format!("repos: []\nlocal_dirs:\n  - {}\n", local.display());
        std::fs::write(dir.join("repos.yaml"), yaml).unwrap();
        root
    }

    // A `local_dirs` folder comes after the system source, read
    // at its own path (not moved under --sysroot), labelled `local`.
    #[test]
    fn test_local_dirs_read_after_system() {
        let local = fixture("droplets-ipu6").canonicalize().unwrap();
        let root = sysroot_with_local(&local);
        let opts = ReadOptions {
            droplets_dir: None,
            sysroot: Some(root.to_path_buf()),
        };
        let (specs, notes) = opts.sources(true).unwrap();
        assert_eq!(specs.len(), 2);
        assert_eq!(specs[0].source, DropletSource::System);
        assert_eq!(specs[1], SourceSpec::dir(local, Trust::root_and_euid()));
        assert!(notes.is_empty());

        let (found, _) = opts.discover(false).unwrap();
        assert!(found.issues.is_empty(), "{:?}", found.issues);
        let labels: Vec<_> = found
            .droplets
            .iter()
            .map(|d| (d.droplet.name.to_string(), d.source.label()))
            .collect();
        assert_eq!(
            labels,
            vec![("intel-ipu6-camera".to_string(), "local".to_string())]
        );
    }

    // `--droplets-dir` stays the only source, local_dirs unread.
    #[test]
    fn test_droplets_dir_ignores_local_dirs() {
        let root = sysroot_with_local(&fixture("droplets-ipu6").canonicalize().unwrap());
        let opts = ReadOptions {
            droplets_dir: Some(fixture("nvidia")),
            sysroot: Some(root.to_path_buf()),
        };
        let (specs, _) = opts.sources(false).unwrap();
        assert_eq!(specs.len(), 1);
        assert_eq!(specs[0].root, fixture("nvidia"));
    }

    // The same name in the system source and a local folder: the
    // system copy wins, the local one is ignored with a warning.
    #[test]
    fn test_system_wins_over_local_dirs() {
        use hyprnux_droplet_core::core::discovery::{IssueKind, Severity};
        use std::os::unix::fs::PermissionsExt;

        let local = fixture("droplets-ipu6").canonicalize().unwrap();
        let root = sysroot_with_local(&local);
        let system = root.join("usr/share/hyprnux/droplets/intel-ipu6-camera");
        std::fs::create_dir_all(&system).unwrap();
        for part in [
            "usr",
            "usr/share",
            "usr/share/hyprnux",
            "usr/share/hyprnux/droplets",
            "usr/share/hyprnux/droplets/intel-ipu6-camera",
        ] {
            let path = root.join(part);
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let yaml = local.join("intel-ipu6-camera/droplet.yaml");
        std::fs::write(system.join("droplet.yaml"), std::fs::read(&yaml).unwrap()).unwrap();
        let opts = ReadOptions {
            droplets_dir: None,
            sysroot: Some(root.to_path_buf()),
        };
        let (found, _) = opts.discover(false).unwrap();
        assert_eq!(found.droplets.len(), 1);
        assert_eq!(found.droplets[0].source, DropletSource::System);
        assert_eq!(found.issues.len(), 1);
        assert_eq!(found.issues[0].severity(), Severity::Warning);
        assert!(matches!(
            &found.issues[0].kind,
            IssueKind::Shadowed { winner, .. } if winner == "system"
        ));
    }

    // With `local_apply` in a trusted repos.yaml, the local
    // folder comes first, applied, with the accepted owner; the file
    // writable by its group, the keys are dropped and the default order
    // comes back.
    #[test]
    fn test_local_apply_puts_local_dirs_first() {
        use std::os::unix::fs::PermissionsExt;

        let local = fixture("droplets-ipu6").canonicalize().unwrap();
        let root = sysroot_with_local(&local);
        let yaml = root.join("etc/hyprnux/droplets/repos.yaml");
        let text = format!(
            "repos: []\nlocal_dirs:\n  - {}\nlocal_apply: true\nlocal_owners: [4242]\n",
            local.display()
        );
        std::fs::write(&yaml, text).unwrap();
        std::fs::set_permissions(&yaml, std::fs::Permissions::from_mode(0o644)).unwrap();
        std::fs::set_permissions(&*root, std::fs::Permissions::from_mode(0o755)).unwrap();
        let opts = ReadOptions {
            droplets_dir: None,
            sysroot: Some(root.to_path_buf()),
        };
        let (specs, _) = opts.sources(false).unwrap();
        assert_eq!(specs.len(), 2);
        assert_eq!(specs[0].source, DropletSource::Dir);
        assert!(specs[0].applies);
        assert!(specs[0].trust.owners.contains(&4242));
        assert_eq!(specs[1].source, DropletSource::System);

        std::fs::set_permissions(&yaml, std::fs::Permissions::from_mode(0o664)).unwrap();
        let (specs, _) = opts.sources(false).unwrap();
        assert_eq!(specs[0].source, DropletSource::System);
        assert_eq!(specs[1], SourceSpec::dir(local, Trust::root_and_euid()));
    }

    #[test]
    fn test_without_sysroot_only_root_is_trusted() {
        let opts = ReadOptions::default();
        assert_eq!(opts.trust(), Trust::root_only());
        assert_eq!(opts.root(), Path::new("/"));
    }

    // `--sysroot` is refused where it is parsed when it is empty or relative.
    #[test]
    fn test_sysroot_must_be_absolute() {
        assert_eq!(absolute_root("/r").unwrap(), PathBuf::from("/r"));
        assert_eq!(absolute_root("/").unwrap(), PathBuf::from("/"));
        for bad in ["", "r", "./r", "../r"] {
            let error = absolute_root(bad).unwrap_err();
            assert!(error.contains("must be absolute"), "{bad:?}: {error}");
        }
    }

    #[test]
    fn test_rebase() {
        let root = Path::new("/sysroot");
        assert_eq!(
            rebase(root, Path::new("/var/lib/hyprnux/droplets")).unwrap(),
            Path::new("/sysroot/var/lib/hyprnux/droplets")
        );
        assert!(rebase(root, Path::new("/var/../../etc")).is_err());
        assert!(rebase(root, Path::new("var/lib")).is_err());
    }
}
