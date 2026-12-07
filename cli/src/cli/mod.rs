use clap::Subcommand;

pub mod actions;
pub mod dry_run;
pub mod info;
pub mod inventory;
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
    #[command(about = "Sync repositories and reinstall droplets")]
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
}

#[derive(Subcommand)]
pub enum RepoCommands {
    #[command(about = "List configured repositories")]
    List,
    #[command(about = "Add a repository")]
    Add {
        name: String,
        url: String,
        #[arg(long, default_value = "stable")]
        channel: String,
    },
    #[command(about = "Remove a repository")]
    Remove { name: String },
    #[command(about = "Sync all repositories")]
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
/// command does, dry run or not. `inventory` only reads too: Settings runs it
/// as the user.
pub fn requires_root(command: &Commands, dry_run: bool) -> bool {
    if matches!(command, Commands::Install { .. }) {
        return !dry_run;
    }
    matches!(
        command,
        Commands::Repo { .. }
            | Commands::Enable { .. }
            | Commands::Disable { .. }
            | Commands::Cleanup
            | Commands::Upgrade
            | Commands::Undo
    )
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

/// The exit code a failure asks for, when it is not the default 1.
pub fn special_exit_code(error: &anyhow::Error) -> Option<i32> {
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

pub fn execute(command: Commands, dry_run: bool, json: bool) -> anyhow::Result<()> {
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
        Commands::Inventory { read } => inventory::cmd_inventory(json, &read),
        Commands::List { matching, read } => info::cmd_list(matching, json, &read),
        Commands::Plan { verbose, read } => info::cmd_plan(verbose, json, &read),
        Commands::Install { only, read } => {
            if dry_run {
                dry_run::cmd_install_dry_run(json, &read, only.as_ref())
            } else {
                refuse_read_flags(&read)?;
                actions::cmd_install(only.as_ref())
            }
        }
        Commands::Enable { name } => actions::cmd_enable(&name, dry_run),
        Commands::Disable { name } => actions::cmd_disable(&name, dry_run),
        Commands::Cleanup => actions::cmd_cleanup(dry_run),
        Commands::Upgrade => actions::cmd_upgrade(dry_run),
        Commands::Undo => actions::cmd_undo(dry_run),
        Commands::Validate { read } => info::cmd_validate(json, &read),
        Commands::CheckCompat { quiet } => actions::cmd_check_compat(quiet),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    // `install --dry-run` needs no root; a real `install` does.
    #[test]
    fn test_install_dry_run_needs_no_root() {
        let install = Commands::Install {
            only: None,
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
        };
        assert!(!requires_root(&inventory, false));
        assert!(!requires_root(&inventory, true));
        // `install --only` is an install, same rule.
        let only = Commands::Install {
            only: Some(DropletName::new("x".to_string()).unwrap()),
            read: ReadOptions::default(),
        };
        assert!(!requires_root(&only, true));
        assert!(requires_root(&only, false));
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
}
