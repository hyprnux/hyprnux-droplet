use clap::Subcommand;

pub mod actions;
pub mod catalog;
pub mod compat;
pub mod dry_run;
pub mod info;
pub mod inventory;
pub mod op;
pub mod repo;
pub mod sources;

use hyprnux_droplet_core::core::types::DropletName;
use sources::ReadOptions;

#[derive(Subcommand)]
pub enum Commands {
    #[command(about = "Repository management")]
    Repo {
        #[command(subcommand)]
        action: RepoCommands,
    },
    #[command(about = "Show hardware and active droplets")]
    Status,
    #[command(about = "Show this computer's hardware and its droplets (for Settings)")]
    Inventory {
        #[command(flatten)]
        read: ReadOptions,
        /// Root only: write the value of --json as inventory.json in the
        /// run folder, for the Settings pages (the boot unit)
        #[arg(long, hide = true, conflicts_with_all = ["droplets_dir", "sysroot"])]
        write: bool,
    },
    #[command(about = "List available droplets")]
    List {
        #[arg(long, help = "Show only droplets matching current hardware")]
        matching: bool,
        #[command(flatten)]
        read: ReadOptions,
    },
    #[command(about = "Show what will be installed")]
    Plan {
        #[arg(long, help = "Show detailed resolution tree")]
        verbose: bool,
        #[command(flatten)]
        read: ReadOptions,
    },
    #[command(about = "Apply resolved droplets (--dry-run: show them, no root needed)")]
    Install {
        /// Apply this one droplet only, once the droplets it requires are
        /// applied (the first-boot script); the name is checked by
        /// clap, before the root check and the run lock
        #[arg(long, value_name = "NAME")]
        only: Option<DropletName>,
        // Apply only the upgrades of the droplets already applied, never an
        // install, a repair or a downgrade (the boot unit that keeps a
        // machine past its first boot up to date)
        #[arg(long, conflicts_with = "only")]
        upgrade_only: bool,
        /// Read flags, honoured with --dry-run only
        #[command(flatten)]
        read: ReadOptions,
    },
    #[command(about = "Force-enable a specific droplet")]
    Enable { name: String },
    #[command(about = "Disable a droplet")]
    Disable { name: String },
    #[command(about = "Show orphan packages that can be removed")]
    Cleanup,
    #[command(about = "Reinstall droplets")]
    Upgrade,
    #[command(about = "Revert last operation")]
    Undo,
    #[command(about = "Check configuration integrity")]
    Validate {
        #[command(flatten)]
        read: ReadOptions,
    },
    #[command(
        about = "Check droplet compatibility after package upgrades",
        hide = true
    )]
    CheckCompat {
        #[arg(long)]
        quiet: bool,
    },
    #[command(
        about = "Run one change for the Settings app and keep its operation file",
        hide = true
    )]
    Op {
        #[command(subcommand)]
        action: OpCommands,
    },
    #[command(
        about = "Replay the journal an interrupted run left, if any (boot unit)",
        hide = true
    )]
    Resume,
    #[command(
        about = "Build and check a publication of the droplet catalogue (publishing tool)",
        hide = true
    )]
    Catalog {
        #[command(subcommand)]
        action: CatalogCommands,
    },
}

/// `catalog`: `build` and `check` are the publisher's side: they only read
/// what they are given and write into the folder named, never the machine, so
/// they need no root, and refuse it: they follow links without owner checks,
/// so they are for the user who publishes. The machine's side is `fetch`,
/// which runs as an unprivileged user and fills the fetch folder; `admit`,
/// which takes that folder into the store as root; `auto` and `source`, which
/// write `catalog.toml` as root; `refresh`, which runs the fetch unit and then
/// the admission unit as root and shows the status; and `status`, which only
/// reads.
#[derive(Subcommand)]
pub enum CatalogCommands {
    #[command(about = "Write the unsigned index and the objects of a new series")]
    Build(catalog::BuildArgs),
    #[command(about = "Check a publication folder the way a machine will")]
    Check(catalog::CheckArgs),
    #[command(about = "Take what the fetch left into the store of the catalogue (root)")]
    Admit,
    #[command(about = "Fetch the catalogue into the fetch folder, with no privilege")]
    Fetch(catalog::FetchArgs),
    #[command(about = "Turn the automatic search for the catalogue on or off (root)")]
    Auto {
        #[arg(value_enum)]
        state: catalog::AutoState,
    },
    #[command(about = "Choose the source of the catalogue (root)")]
    Source(catalog::SourceArgs),
    #[command(about = "Fetch and admit the catalogue now, then show the result (root)")]
    Refresh,
    #[command(about = "Show the catalogue: its configuration, series and last check")]
    Status,
}

/// `op`: one change for the Settings app. The one that holds the run lock
/// writes the operation file (`docs/SETTINGS-CONTRACT.md`) from the first moment
/// to the last. The names are plain text on purpose: a name that is not a
/// droplet name still gets its file, closed `refused`, instead of a usage
/// error nobody would read, unless the file of a live operation is in place.
#[derive(Subcommand)]
pub enum OpCommands {
    #[command(about = "Install a droplet and the droplets it requires")]
    Install { name: String },
    #[command(about = "Remove a droplet nothing else requires")]
    Remove { name: String },
    #[command(about = "Undo the last install")]
    Undo,
    #[command(about = "Fetch and admit the droplet catalogue now")]
    Sync,
    #[command(about = "Close an operation file still running for a gone process (ExecStopPost)")]
    Finish,
}

#[derive(Subcommand)]
pub enum RepoCommands {
    #[command(about = "List the local droplet folders")]
    List,
    #[command(
        about = "Refused: git repositories are no longer supported",
        hide = true
    )]
    Add {
        name: String,
        url: String,
        #[arg(long, default_value = "stable")]
        channel: String,
    },
    #[command(
        about = "Refused: git repositories are no longer supported",
        hide = true
    )]
    Remove { name: String },
    #[command(
        about = "Refused: git repositories are no longer supported",
        hide = true
    )]
    Sync,
    #[command(about = "Local droplet folders in repos.yaml (development machine)")]
    Local {
        #[command(subcommand)]
        action: LocalCommands,
    },
}

/// `repo local`: writes the local-folder keys of repos.yaml. Running the same
/// line again changes nothing.
#[derive(Subcommand)]
pub enum LocalCommands {
    #[command(about = "Add a local droplet folder to local_dirs")]
    Add {
        /// Absolute folder holding droplets, without '.' or '..'
        dir: std::path::PathBuf,
        /// Let install apply its droplets; a local droplet wins its name
        #[arg(long)]
        apply: bool,
        /// Accept the folder's owner (not root) when root reads it
        #[arg(long)]
        allow_user_owned: bool,
    },
    #[command(about = "Remove a local droplet folder; the last one unsets apply")]
    Remove { dir: std::path::PathBuf },
}

/// `install --dry-run` only reads: it needs no root. Every other mutation
/// command does, dry run or not. `inventory` only reads too: a person runs it
/// as themselves, except `inventory --write`, which writes the run folder and
/// needs root. `op` and `resume` change the machine and need root. So do the
/// verbs of `catalog` that write the machine: `admit`, `auto`, `source` and
/// `refresh`, which starts the two units.
/// `catalog fetch` never asks for root: it runs as the user of its unit. The match
/// names every command, with no catch-all, so that a command added later
/// cannot slip through without a root check: it does not compile until it is
/// placed here.
pub fn requires_root(command: &Commands, dry_run: bool) -> bool {
    match command {
        Commands::Install { .. } => !dry_run,
        Commands::Inventory { write, .. } => *write,
        Commands::Status
        | Commands::List { .. }
        | Commands::Plan { .. }
        | Commands::Validate { .. }
        | Commands::CheckCompat { .. } => false,
        Commands::Catalog { action } => match action {
            CatalogCommands::Admit
            | CatalogCommands::Auto { .. }
            | CatalogCommands::Source(_)
            | CatalogCommands::Refresh => true,
            CatalogCommands::Build(_)
            | CatalogCommands::Check(_)
            | CatalogCommands::Fetch(_)
            | CatalogCommands::Status => false,
        },
        Commands::Repo { .. }
        | Commands::Enable { .. }
        | Commands::Disable { .. }
        | Commands::Cleanup
        | Commands::Upgrade
        | Commands::Undo
        | Commands::Op { .. }
        | Commands::Resume => true,
    }
}

/// Whether the command, once it has run, leaves the state or the droplet
/// sources changed, so that `inventory.json` is written again: the commands
/// that write the state (`install`, `disable`, `upgrade`, `undo`, `resume`),
/// and `repo local add|remove`, which move what the inventory reads. A dry
/// run changes nothing. `op` is not here: it writes the file itself, before
/// it closes its own, so that a page that sees the operation end finds the
/// new inventory. `enable` only prints a note, and `check-compat` writes the
/// file on its own, since the hook runs it. The match names every command,
/// with no catch-all, so that a command added later is placed here.
pub fn changes_state(command: &Commands, dry_run: bool) -> bool {
    match command {
        Commands::Install { .. }
        | Commands::Disable { .. }
        | Commands::Upgrade
        | Commands::Undo
        | Commands::Resume => !dry_run,
        Commands::Repo { action } => match action {
            RepoCommands::Local { action } => match action {
                LocalCommands::Add { .. } | LocalCommands::Remove { .. } => !dry_run,
            },
            RepoCommands::List
            | RepoCommands::Add { .. }
            | RepoCommands::Remove { .. }
            | RepoCommands::Sync => false,
        },
        Commands::Status
        | Commands::Inventory { .. }
        | Commands::List { .. }
        | Commands::Plan { .. }
        | Commands::Enable { .. }
        | Commands::Cleanup
        | Commands::Validate { .. }
        | Commands::CheckCompat { .. }
        | Commands::Op { .. }
        | Commands::Catalog { .. } => false,
    }
}

/// Exit code of `install` when a droplet's DKMS package builds for no kernel
/// series installed. The first-boot script reads it as "not
/// applicable" (`EXIT_KERNEL_SERIES_NOT_COVERED` in firstboot.sh); every
/// other failure exits 1, a droplet the failure left `partial` included:
/// a new run has something to finish.
pub const EXIT_KERNEL_SERIES_NOT_COVERED: i32 = 20;

/// The failure that exits with [`EXIT_KERNEL_SERIES_NOT_COVERED`].
#[derive(Debug)]
pub struct KernelSeriesNotCovered(pub String);

impl std::fmt::Display for KernelSeriesNotCovered {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for KernelSeriesNotCovered {}

/// Exit code of `catalog admit` when another admission holds the lock of the
/// store: nothing was changed, and the unit may try again later.
pub const EXIT_CATALOG_BUSY: i32 = 21;

/// The failure that exits with [`EXIT_CATALOG_BUSY`].
#[derive(Debug)]
pub struct CatalogBusy;

impl std::fmt::Display for CatalogBusy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("busy: another catalogue admission is running")
    }
}

impl std::error::Error for CatalogBusy {}

/// The failure of a run that stopped on a signal noted while pacman ran. The
/// exit code stays 1; `op` reads the type to write the result `interrupted`.
#[derive(Debug)]
pub struct RunInterrupted(pub String);

impl std::fmt::Display for RunInterrupted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for RunInterrupted {}

/// The exit code a failure asks for, when it is not the default 1.
pub fn special_exit_code(error: &anyhow::Error) -> Option<i32> {
    if error.downcast_ref::<CatalogBusy>().is_some() {
        return Some(EXIT_CATALOG_BUSY);
    }
    error
        .downcast_ref::<KernelSeriesNotCovered>()
        .map(|_| EXIT_KERNEL_SERIES_NOT_COVERED)
}

/// A real `install` reads this machine only: `--droplets-dir` and
/// `--sysroot` are for `--dry-run`.
fn refuse_read_flags(read: &ReadOptions) -> anyhow::Result<()> {
    if read.is_set() {
        anyhow::bail!("--droplets-dir and --sysroot only work with install --dry-run");
    }
    Ok(())
}

/// Runs the command. The inventory file is written again here, once, after
/// every command that changes the state ([`changes_state`]), whether it
/// succeeded or failed, once its own state write is done and its run lock
/// released. That step only warns on standard error: the result, and so the
/// exit code, is the command's own.
pub fn execute(command: Commands, dry_run: bool, json: bool) -> anyhow::Result<()> {
    let refresh = changes_state(&command, dry_run);
    let result = dispatch(command, dry_run, json);
    if refresh {
        inventory::refresh(inventory::Refresh::AfterChange);
    }
    result
}

fn dispatch(command: Commands, dry_run: bool, json: bool) -> anyhow::Result<()> {
    match command {
        Commands::Repo { action } => match action {
            RepoCommands::List => repo::cmd_list(json),
            RepoCommands::Add { name, url, channel } => {
                repo::cmd_add(&name, &url, &channel, dry_run)
            }
            RepoCommands::Remove { name } => repo::cmd_remove(&name, dry_run),
            RepoCommands::Sync => repo::cmd_sync(dry_run),
            RepoCommands::Local { action } => match action {
                LocalCommands::Add {
                    dir,
                    apply,
                    allow_user_owned,
                } => repo::cmd_local_add(&dir, apply, allow_user_owned, dry_run),
                LocalCommands::Remove { dir } => repo::cmd_local_remove(&dir, dry_run),
            },
        },
        Commands::Status => info::cmd_status(json),
        Commands::Inventory { write: true, .. } if dry_run => {
            anyhow::bail!("inventory --write changes the machine: it takes no --dry-run")
        }
        Commands::Inventory { read, write } => inventory::cmd_inventory(json, &read, write),
        Commands::List { matching, read } => info::cmd_list(matching, json, &read),
        Commands::Plan { verbose, read } => info::cmd_plan(verbose, json, &read),
        Commands::Install {
            only,
            upgrade_only,
            read,
        } => {
            if dry_run {
                dry_run::cmd_install_dry_run(json, &read, only.as_ref(), upgrade_only)
            } else {
                refuse_read_flags(&read)?;
                actions::cmd_install(only.as_ref(), upgrade_only)
            }
        }
        Commands::Enable { name } => actions::cmd_enable(&name, dry_run),
        Commands::Disable { name } => actions::cmd_disable(&name, dry_run),
        Commands::Cleanup => actions::cmd_cleanup(dry_run),
        Commands::Upgrade => actions::cmd_upgrade(dry_run),
        Commands::Undo => actions::cmd_undo(dry_run),
        Commands::Validate { read } => info::cmd_validate(json, &read),
        Commands::CheckCompat { quiet } => actions::cmd_check_compat(quiet, dry_run),
        Commands::Op { .. } | Commands::Resume if dry_run => {
            anyhow::bail!("op and resume change the machine: they take no --dry-run")
        }
        Commands::Op { action } => op::cmd_op(action),
        Commands::Resume => op::cmd_resume(),
        Commands::Catalog { .. } if dry_run => {
            anyhow::bail!("catalog takes no --dry-run")
        }
        Commands::Catalog { action } => catalog::cmd_catalog(action, json),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hyprnux_droplet_core::catalog::config::DeveloperMode;
    use std::path::PathBuf;

    // `install --dry-run` needs no root; a real `install` does.
    #[test]
    fn test_install_dry_run_needs_no_root() {
        let install = Commands::Install {
            only: None,
            upgrade_only: false,
            read: ReadOptions::default(),
        };
        assert!(!requires_root(&install, true));
        assert!(requires_root(&install, false));
        // Other mutation commands still need root, dry run or not.
        for command in [
            Commands::Enable {
                name: "x".to_string(),
            },
            Commands::Disable {
                name: "x".to_string(),
            },
            Commands::Cleanup,
            Commands::Upgrade,
            Commands::Undo,
            Commands::Repo {
                action: RepoCommands::Sync,
            },
        ] {
            assert!(requires_root(&command, true));
            assert!(requires_root(&command, false));
        }
        assert!(!requires_root(&Commands::Status, false));
        // `inventory` only reads: no root, with or without --dry-run.
        let inventory = Commands::Inventory {
            read: ReadOptions::default(),
            write: false,
        };
        assert!(!requires_root(&inventory, false));
        assert!(!requires_root(&inventory, true));
        // `install --only` is an install, same rule.
        let only = Commands::Install {
            only: Some(DropletName::new("x".to_string()).unwrap()),
            upgrade_only: false,
            read: ReadOptions::default(),
        };
        assert!(!requires_root(&only, true));
        assert!(requires_root(&only, false));
        // So is `install --upgrade-only`.
        let upgrades = Commands::Install {
            only: None,
            upgrade_only: true,
            read: ReadOptions::default(),
        };
        assert!(!requires_root(&upgrades, true));
        assert!(requires_root(&upgrades, false));
    }

    /// A number for each command, from a match with no catch-all: a command
    /// added to the enum stops this file from compiling until it is here.
    fn number(command: &Commands) -> usize {
        match command {
            Commands::Repo { .. } => 0,
            Commands::Status => 1,
            Commands::Inventory { .. } => 2,
            Commands::List { .. } => 3,
            Commands::Plan { .. } => 4,
            Commands::Install { .. } => 5,
            Commands::Enable { .. } => 6,
            Commands::Disable { .. } => 7,
            Commands::Cleanup => 8,
            Commands::Upgrade => 9,
            Commands::Undo => 10,
            Commands::Validate { .. } => 11,
            Commands::CheckCompat { .. } => 12,
            Commands::Op { .. } => 13,
            Commands::Resume => 14,
            Commands::Catalog { .. } => 15,
        }
    }

    // Of the `catalog` verbs, only `admit` writes the machine: it needs root,
    // dry run or not, and the two publishing verbs still need none.
    #[test]
    fn test_catalog_admit_needs_root_and_the_publishing_verbs_do_not() {
        let admit = Commands::Catalog {
            action: CatalogCommands::Admit,
        };
        assert!(requires_root(&admit, false));
        assert!(requires_root(&admit, true));
        let parsed = parse(&["catalog", "admit"]);
        assert!(matches!(
            parsed,
            Ok(Commands::Catalog {
                action: CatalogCommands::Admit
            })
        ));
        let check = parse(&["catalog", "check", "--dir", "/d"]).ok().unwrap();
        assert!(!requires_root(&check, false));
        // The verb takes no argument and is not in the help.
        assert!(parse(&["catalog", "admit", "--dir", "/d"]).is_err());
        assert!(parse(&["catalog", "admit", "extra"]).is_err());
    }

    // `auto` and `source` write `catalog.toml`, and `refresh` starts the two
    // units: they need root, dry run or not. `--developer` takes the name of a
    // local anchor. `fetch` runs as the user of its unit and `status` only
    // reads: they never ask for root (`fetch` even refuses to run as root, which
    // its own command checks, not this function).
    #[test]
    fn test_catalog_config_verbs_need_root_and_fetch_and_status_do_not() {
        for line in [
            &["catalog", "auto", "on"][..],
            &["catalog", "auto", "off"],
            &["catalog", "source", "https://example.test/c/"],
            &[
                "catalog",
                "source",
                "https://example.test/c/",
                "--developer",
                "dev-1",
            ],
            &["catalog", "refresh"],
        ] {
            let command = parse(line).ok().unwrap();
            assert!(requires_root(&command, false), "{line:?}");
            assert!(requires_root(&command, true), "{line:?}");
        }
        for line in [
            &["catalog", "fetch"][..],
            &["catalog", "fetch", "--force"],
            &["catalog", "status"],
            &["catalog", "check", "--dir", "/d"],
        ] {
            let command = parse(line).ok().unwrap();
            assert!(!requires_root(&command, false), "{line:?}");
            assert!(!requires_root(&command, true), "{line:?}");
        }
    }

    // The verbs of the machine's side parse to what they say; the URL is
    // checked by clap, before the root check, and a bad value is a usage
    // error that changes nothing.
    #[test]
    fn test_catalog_machine_verbs_parse_and_refuse_a_bad_url() {
        match parse(&["catalog", "auto", "off"]) {
            Ok(Commands::Catalog {
                action: CatalogCommands::Auto { state },
            }) => assert_eq!(state, catalog::AutoState::Off),
            _ => panic!("auto not parsed"),
        }
        match parse(&[
            "catalog",
            "source",
            "https://example.test/c/",
            "--developer",
            "dev-1",
        ]) {
            Ok(Commands::Catalog {
                action: CatalogCommands::Source(args),
            }) => {
                assert_eq!(args.url.as_str(), "https://example.test/c/");
                let signer = args.developer.as_ref().and_then(DeveloperMode::signer);
                assert_eq!(signer.map(ToString::to_string), Some("dev-1".to_string()));
            }
            _ => panic!("source not parsed"),
        }
        match parse(&["catalog", "source", "https://example.test/c/"]) {
            Ok(Commands::Catalog {
                action: CatalogCommands::Source(args),
            }) => assert_eq!(args.developer, None),
            _ => panic!("source not parsed"),
        }
        match parse(&["catalog", "fetch", "--force"]) {
            Ok(Commands::Catalog {
                action: CatalogCommands::Fetch(args),
            }) => assert!(args.force),
            _ => panic!("fetch not parsed"),
        }
        assert!(matches!(
            parse(&["catalog", "fetch"]),
            Ok(Commands::Catalog {
                action: CatalogCommands::Fetch(catalog::FetchArgs { force: false })
            })
        ));
        assert!(matches!(
            parse(&["catalog", "status"]),
            Ok(Commands::Catalog {
                action: CatalogCommands::Status
            })
        ));
        assert!(matches!(
            parse(&["catalog", "refresh"]),
            Ok(Commands::Catalog {
                action: CatalogCommands::Refresh
            })
        ));
        assert!(parse(&["catalog", "refresh", "extra"]).is_err());
        assert!(parse(&["catalog", "refresh", "--force"]).is_err());
        for bad in [
            &["catalog", "auto"][..],
            &["catalog", "auto", "maybe"],
            &["catalog", "auto", "ON"],
            &["catalog", "source"],
            &["catalog", "source", "http://example.test/c/"],
            &["catalog", "source", "https://user@example.test/c/"],
            &["catalog", "source", "https://example.test/c"],
            &["catalog", "source", "https://example.test/c/?q=1"],
            &["catalog", "source", "https://example.test/c/", "extra"],
            &["catalog", "fetch", "extra"],
            &["catalog", "status", "extra"],
        ] {
            assert!(parse(bad).is_err(), "{bad:?} accepted");
        }
        // `--developer` takes the name of a local anchor, and only that.
        let url = "https://example.test/c/";
        assert!(parse(&["catalog", "source", url, "--developer"]).is_err());
        for bad in ["", "Dev", "a b", "-dev", "local:dev", "dev\n"] {
            let line = ["catalog", "source", url, "--developer", bad];
            assert!(parse(&line).is_err(), "{bad:?} accepted");
        }
        assert!(parse(&["catalog", "source", url, "--developer", "dev"]).is_ok());
    }

    // A second admission exits with its own code, and only that failure does.
    #[test]
    fn test_a_busy_admission_has_its_own_exit_code() {
        assert_eq!(EXIT_CATALOG_BUSY, 21);
        assert_ne!(EXIT_CATALOG_BUSY, EXIT_KERNEL_SERIES_NOT_COVERED);
        let busy = anyhow::Error::new(CatalogBusy);
        assert_eq!(special_exit_code(&busy), Some(EXIT_CATALOG_BUSY));
        let other = anyhow::anyhow!("the store could not be read");
        assert_eq!(special_exit_code(&other), None);
        let not_covered = anyhow::Error::new(KernelSeriesNotCovered("x".to_string()));
        assert_eq!(
            special_exit_code(&not_covered),
            Some(EXIT_KERNEL_SERIES_NOT_COVERED)
        );
    }

    // Every command answers the root question, each as its own rule says:
    // one value of every variant, with what it needs for a real run and for
    // `--dry-run`. `op`, whatever it does, needs root, and so does `resume`.
    #[test]
    fn test_requires_root_covers_every_command() {
        let name = || "x".to_string();
        let read = ReadOptions::default;
        // (command, root for a real run, root with --dry-run)
        let cases = vec![
            (
                Commands::Repo {
                    action: RepoCommands::List,
                },
                true,
                true,
            ),
            (Commands::Status, false, false),
            (
                Commands::Inventory {
                    read: read(),
                    write: false,
                },
                false,
                false,
            ),
            (
                Commands::List {
                    matching: false,
                    read: read(),
                },
                false,
                false,
            ),
            (
                Commands::Plan {
                    verbose: false,
                    read: read(),
                },
                false,
                false,
            ),
            (
                Commands::Install {
                    only: None,
                    upgrade_only: false,
                    read: read(),
                },
                true,
                false,
            ),
            (Commands::Enable { name: name() }, true, true),
            (Commands::Disable { name: name() }, true, true),
            (Commands::Cleanup, true, true),
            (Commands::Upgrade, true, true),
            (Commands::Undo, true, true),
            (Commands::Validate { read: read() }, false, false),
            (Commands::CheckCompat { quiet: false }, false, false),
            (
                Commands::Op {
                    action: OpCommands::Finish,
                },
                true,
                true,
            ),
            (Commands::Resume, true, true),
            (
                Commands::Catalog {
                    action: CatalogCommands::Check(catalog::CheckArgs {
                        dir: PathBuf::from("/d"),
                        anchors: None,
                        series: None,
                    }),
                },
                false,
                false,
            ),
        ];
        let mut numbers: Vec<usize> = cases.iter().map(|(c, _, _)| number(c)).collect();
        numbers.sort_unstable();
        assert_eq!(numbers, (0..cases.len()).collect::<Vec<_>>());
        for (command, real, dry) in &cases {
            let at = number(command);
            assert_eq!(requires_root(command, false), *real, "command {at}, real");
            assert_eq!(requires_root(command, true), *dry, "command {at}, dry run");
        }
        for action in [
            OpCommands::Install { name: name() },
            OpCommands::Remove { name: name() },
            OpCommands::Undo,
            OpCommands::Finish,
        ] {
            let command = Commands::Op { action };
            assert!(requires_root(&command, false));
            assert!(requires_root(&command, true));
        }
    }

    #[derive(clap::Parser)]
    struct Wrap {
        #[command(subcommand)]
        command: Commands,
    }

    /// The command line `args` after the program name, parsed.
    fn parse(args: &[&str]) -> Result<Commands, clap::Error> {
        use clap::Parser;
        let all = std::iter::once("hyprnux-droplet").chain(args.iter().copied());
        Wrap::try_parse_from(all).map(|wrap| wrap.command)
    }

    // `install --upgrade-only` is a flag of `install` that takes no value and
    // cannot be given with `--only`: the one asks for the upgrades of what is
    // applied, the other for one droplet, whatever its action.
    #[test]
    fn test_install_upgrade_only_flag_conflicts_with_only() {
        assert!(matches!(
            parse(&["install", "--upgrade-only"]),
            Ok(Commands::Install {
                only: None,
                upgrade_only: true,
                ..
            })
        ));
        assert!(matches!(
            parse(&["install"]),
            Ok(Commands::Install {
                upgrade_only: false,
                ..
            })
        ));
        assert!(parse(&["install", "--upgrade-only", "--only", "camera-ipu6"]).is_err());
        assert!(parse(&["install", "--only", "camera-ipu6", "--upgrade-only"]).is_err());
        assert!(parse(&["install", "--upgrade-only", "extra"]).is_err());
    }

    // The command lines of the Settings helper's unit: `op` takes a verb and
    // a plain name, `resume` nothing. A name that is not a droplet name
    // parses (the file then says `refused`); everything else is a usage
    // error, which exits with 2.
    #[test]
    fn test_op_and_resume_command_lines() {
        assert!(matches!(
            parse(&["op", "install", "camera-ipu6"]),
            Ok(Commands::Op {
                action: OpCommands::Install { name }
            }) if name == "camera-ipu6"
        ));
        assert!(matches!(
            parse(&["op", "remove", "camera-ipu6"]),
            Ok(Commands::Op {
                action: OpCommands::Remove { name }
            }) if name == "camera-ipu6"
        ));
        assert!(matches!(
            parse(&["op", "undo"]),
            Ok(Commands::Op {
                action: OpCommands::Undo
            })
        ));
        assert!(matches!(
            parse(&["op", "finish"]),
            Ok(Commands::Op {
                action: OpCommands::Finish
            })
        ));
        assert!(matches!(
            parse(&["op", "sync"]),
            Ok(Commands::Op {
                action: OpCommands::Sync
            })
        ));
        assert!(matches!(parse(&["resume"]), Ok(Commands::Resume)));
        assert!(matches!(
            parse(&["op", "install", "../X y"]),
            Ok(Commands::Op {
                action: OpCommands::Install { name }
            }) if name == "../X y"
        ));
        for bad in [
            &["op"][..],
            &["op", "install"],
            &["op", "remove"],
            &["op", "sync", "x"],
            &["op", "bogus"],
            &["op", "undo", "x"],
            &["op", "finish", "x"],
            &["op", "install", "a", "b"],
            &["resume", "x"],
        ] {
            match parse(bad) {
                Err(error) => assert_eq!(error.exit_code(), 2, "{bad:?}"),
                Ok(_) => panic!("{bad:?} accepted"),
            }
        }
    }

    // `op` and `resume` are not in the help: they are for the unit and the
    // helper, not for a person.
    #[test]
    fn test_op_and_resume_are_hidden() {
        use clap::CommandFactory;
        let command = Wrap::command();
        for name in ["op", "resume"] {
            let sub = command.find_subcommand(name).unwrap();
            assert!(sub.is_hide_set(), "{name}");
        }
    }

    // `inventory --write` writes the run folder: it needs root, dry run or
    // not, while the read form still needs none. It is hidden, takes no read
    // option and refuses `--dry-run` before it reads anything.
    #[test]
    fn test_inventory_write_needs_root_is_hidden_and_takes_no_read_option() {
        use clap::CommandFactory;
        let write = parse(&["inventory", "--write"]).ok().unwrap();
        assert!(matches!(write, Commands::Inventory { write: true, .. }));
        assert!(requires_root(&write, false));
        assert!(requires_root(&write, true));
        let read = parse(&["inventory"]).ok().unwrap();
        assert!(matches!(read, Commands::Inventory { write: false, .. }));
        assert!(!requires_root(&read, false));
        assert!(!requires_root(&read, true));

        let command = Wrap::command();
        let inventory = command.find_subcommand("inventory").unwrap();
        assert!(!inventory.is_hide_set());
        let flag = inventory
            .get_arguments()
            .find(|arg| arg.get_id().as_str() == "write")
            .unwrap();
        assert!(flag.is_hide_set());

        for bad in [
            &["inventory", "--write", "--sysroot", "/r"][..],
            &["inventory", "--sysroot", "/r", "--write"],
            &["inventory", "--write", "--droplets-dir", "/d"],
            &["inventory", "--write", "extra"],
        ] {
            assert!(parse(bad).is_err(), "{bad:?} accepted");
        }
        let error = execute(write, true, false).unwrap_err().to_string();
        assert!(error.contains("--dry-run"), "{error}");
    }

    // The commands that write the state ask for the inventory file to be
    // written again, and only for a real run; the read commands do not, and
    // `op` and `check-compat` write it themselves.
    #[test]
    fn test_changes_state_names_the_commands_that_write_the_state() {
        let name = || "x".to_string();
        let dir = || PathBuf::from("/d");
        let changing = [
            Commands::Install {
                only: None,
                upgrade_only: false,
                read: ReadOptions::default(),
            },
            Commands::Disable { name: name() },
            Commands::Upgrade,
            Commands::Undo,
            Commands::Resume,
            Commands::Repo {
                action: RepoCommands::Local {
                    action: LocalCommands::Add {
                        dir: dir(),
                        apply: false,
                        allow_user_owned: false,
                    },
                },
            },
            Commands::Repo {
                action: RepoCommands::Local {
                    action: LocalCommands::Remove { dir: dir() },
                },
            },
        ];
        for command in &changing {
            assert!(changes_state(command, false), "{}", number(command));
            assert!(!changes_state(command, true), "{}", number(command));
        }
        let quiet = [
            Commands::Status,
            Commands::Inventory {
                read: ReadOptions::default(),
                write: false,
            },
            Commands::Inventory {
                read: ReadOptions::default(),
                write: true,
            },
            Commands::List {
                matching: false,
                read: ReadOptions::default(),
            },
            Commands::Plan {
                verbose: false,
                read: ReadOptions::default(),
            },
            Commands::Enable { name: name() },
            Commands::Cleanup,
            Commands::Validate {
                read: ReadOptions::default(),
            },
            Commands::CheckCompat { quiet: true },
            Commands::Op {
                action: OpCommands::Undo,
            },
            Commands::Op {
                action: OpCommands::Install { name: name() },
            },
            Commands::Repo {
                action: RepoCommands::List,
            },
            Commands::Repo {
                action: RepoCommands::Sync,
            },
            Commands::Catalog {
                action: CatalogCommands::Status,
            },
        ];
        for command in &quiet {
            assert!(!changes_state(command, false), "{}", number(command));
            assert!(!changes_state(command, true), "{}", number(command));
        }
    }

    // `execute` writes the inventory file once, after the command has run,
    // whatever its result, and nothing else in this file writes it.
    #[test]
    fn test_execute_refreshes_the_inventory_after_the_command() {
        let source = include_str!("mod.rs");
        let code = source.split("\n#[cfg(test)]\nmod tests {").next().unwrap();
        let start = code.find("pub fn execute(").unwrap();
        let body = &code[start..start + code[start..].find("\n}\n").unwrap()];
        let ran = body.find("dispatch(").unwrap();
        let refreshed = body.find("inventory::refresh(").unwrap();
        assert!(ran < refreshed, "{body}");
        assert!(body.contains("changes_state(&command, dry_run)"));
        assert!(body.trim_end().ends_with("result"));
        assert_eq!(code.matches("inventory::refresh(").count(), 1);
    }

    // `--dry-run` never turns `op` or `resume` into a real run by being
    // ignored: both refuse it before they touch anything.
    #[test]
    fn test_op_and_resume_refuse_dry_run() {
        for command in [
            Commands::Resume,
            Commands::Op {
                action: OpCommands::Undo,
            },
            Commands::Op {
                action: OpCommands::Finish,
            },
        ] {
            let error = execute(command, true, false).unwrap_err().to_string();
            assert!(error.contains("--dry-run"), "{error}");
        }
    }

    // A real `install` never reads another tree than this machine.
    #[test]
    fn test_real_install_refuses_read_flags() {
        assert!(refuse_read_flags(&ReadOptions::default()).is_ok());
        for read in [
            ReadOptions {
                droplets_dir: Some(PathBuf::from("/d")),
                sysroot: None,
            },
            ReadOptions {
                droplets_dir: None,
                sysroot: Some(PathBuf::from("/r")),
            },
        ] {
            let error = refuse_read_flags(&read).unwrap_err().to_string();
            assert!(error.contains("--dry-run"), "{error}");
        }
    }

    // The command lines of the publishing tool. `build` needs its output
    // folder and either the droplets or a refresh; `check` its folder; a
    // promotion is `NAME@VERSION=EDITION`, and community is not one.
    #[test]
    fn test_catalog_command_lines() {
        let build = parse(&[
            "catalog",
            "build",
            "--droplets",
            "/d",
            "--previous",
            "/p",
            "--out",
            "/o",
            "--promote",
            "camera@2=pro",
            "--promote",
            "camera@2=enterprise",
        ]);
        match build {
            Ok(Commands::Catalog {
                action: CatalogCommands::Build(args),
            }) => {
                assert_eq!(args.droplets, Some(PathBuf::from("/d")));
                assert_eq!(args.previous, Some(PathBuf::from("/p")));
                assert_eq!(args.out, PathBuf::from("/o"));
                assert_eq!(args.promote.len(), 2);
                assert!(!args.refresh);
            }
            _ => panic!("build not parsed"),
        }
        let refresh = parse(&[
            "catalog",
            "build",
            "--refresh",
            "--previous",
            "/p",
            "--out",
            "/o",
        ]);
        assert!(matches!(
            refresh,
            Ok(Commands::Catalog {
                action: CatalogCommands::Build(catalog::BuildArgs { refresh: true, .. })
            })
        ));
        let check = parse(&[
            "catalog",
            "check",
            "--dir",
            "/d",
            "--anchors",
            "/a",
            "--series",
            "1790000000",
        ]);
        match check {
            Ok(Commands::Catalog {
                action: CatalogCommands::Check(args),
            }) => {
                assert_eq!(args.dir, PathBuf::from("/d"));
                assert_eq!(args.anchors, Some(PathBuf::from("/a")));
                assert_eq!(args.series, Some(1_790_000_000));
            }
            _ => panic!("check not parsed"),
        }
        for bad in [
            &["catalog"][..],
            &["catalog", "build", "--out", "/o"],
            &["catalog", "build", "--droplets", "/d"],
            &["catalog", "build", "--refresh", "--out", "/o"],
            &[
                "catalog",
                "build",
                "--refresh",
                "--previous",
                "/p",
                "--droplets",
                "/d",
                "--out",
                "/o",
            ],
            &[
                "catalog",
                "build",
                "--refresh",
                "--previous",
                "/p",
                "--out",
                "/o",
                "--promote",
                "a@1=pro",
            ],
            &[
                "catalog",
                "build",
                "--droplets",
                "/d",
                "--out",
                "/o",
                "--promote",
                "a@1=community",
            ],
            &[
                "catalog",
                "build",
                "--droplets",
                "/d",
                "--out",
                "/o",
                "--promote",
                "a=pro",
            ],
            &[
                "catalog",
                "build",
                "--droplets",
                "/d",
                "--out",
                "/o",
                "--promote",
                "A@1=pro",
            ],
            &["catalog", "check"],
            &["catalog", "check", "--dir", "/d", "--series", "x"],
            &["catalog", "sign"],
        ] {
            match parse(bad) {
                Err(error) => assert_eq!(error.exit_code(), 2, "{bad:?}"),
                Ok(_) => panic!("{bad:?} accepted"),
            }
        }
    }

    // `catalog` is for the publishing tool, not for a person.
    #[test]
    fn test_catalog_is_hidden() {
        use clap::CommandFactory;
        let command = Wrap::command();
        assert!(command.find_subcommand("catalog").unwrap().is_hide_set());
    }

    // `--dry-run` never turns `catalog` into a real run by being ignored:
    // it is refused before anything is read.
    #[test]
    fn test_catalog_refuses_dry_run() {
        for args in [
            &["catalog", "check", "--dir", "/nowhere"][..],
            &[
                "catalog",
                "build",
                "--droplets",
                "/nowhere",
                "--out",
                "/nowhere/out",
            ],
        ] {
            let command = parse(args).unwrap_or_else(|_| panic!("{args:?} not parsed"));
            let error = execute(command, true, false).unwrap_err().to_string();
            assert!(error.contains("--dry-run"), "{error}");
        }
    }
}
