use clap::Parser;
use colored::Colorize;

mod cli;
#[cfg(test)]
mod test_dirs;

#[derive(Parser)]
#[command(
    name = "hyprnux-droplet",
    about = "Hardware optimization droplets for Hyprnux"
)]
#[command(version, author)]
struct Cli {
    #[command(subcommand)]
    command: cli::Commands,

    #[arg(
        long,
        global = true,
        help = "Show what would be done without making changes"
    )]
    dry_run: bool,

    #[arg(long, global = true, help = "Output in JSON format")]
    json: bool,
}

fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();

    if cli::requires_root(&cli.command, cli.dry_run) && !is_root() {
        eprintln!("{}", "Error: This command requires root privileges".red());
        std::process::exit(1);
    }

    let result = cli::execute(cli.command, cli.dry_run, cli.json);
    if let Err(error) = &result {
        // The failure that asks for its own exit code: printed as
        // the default exit prints it.
        if let Some(code) = cli::special_exit_code(error) {
            eprintln!("Error: {error:?}");
            std::process::exit(code);
        }
    }
    result
}

fn is_root() -> bool {
    unsafe { libc::geteuid() == 0 }
}

#[cfg(test)]
mod tests {
    use super::*;

    // `install --only` takes a validated droplet name:
    // clap refuses a bad one before the root check and the run lock.
    #[test]
    fn test_install_only_validates_the_droplet_name() {
        for bad in ["Camera-IPU6", "", "a b", "-x", "../x"] {
            assert!(
                Cli::try_parse_from(["hyprnux-droplet", "install", "--only", bad]).is_err(),
                "{bad:?} accepted"
            );
        }
        let cli =
            Cli::try_parse_from(["hyprnux-droplet", "install", "--only", "camera-ipu6"]).unwrap();
        assert!(matches!(
            cli.command,
            cli::Commands::Install { only: Some(_), .. }
        ));
    }
}
