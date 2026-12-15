use colored::Colorize;
use hyprnux_droplet_core::repo::config::{
    check_local_dir, check_local_dir_source, RepoConfig, CONFIG_FILE,
};
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

/// The refusal of `repo add`, `repo remove` and `repo sync`: the engine no
/// longer fetches droplets from git repositories.
pub const GIT_SOURCE_REMOVED: &str =
    "Git repositories are no longer supported: droplets come from \
     the package and the signed catalogue.";

/// `repo list`: the local droplet folders of `repos.yaml`. Repositories an
/// older file still lists are not read, so the JSON list is always empty.
pub fn cmd_list(json: bool) -> anyhow::Result<()> {
    let config = RepoConfig::load()?;

    if json {
        println!("{}", serde_json::to_string_pretty(&serde_json::json!([]))?);
    } else {
        println!(
            "{}",
            format!("Local droplet folders ({})", config.local_dirs.len()).bold()
        );
        for dir in &config.local_dirs {
            println!("  {}", dir.display());
        }
    }

    Ok(())
}

pub fn cmd_add(_name: &str, _url: &str, _channel: &str, _dry_run: bool) -> anyhow::Result<()> {
    anyhow::bail!(GIT_SOURCE_REMOVED)
}

pub fn cmd_remove(_name: &str, _dry_run: bool) -> anyhow::Result<()> {
    anyhow::bail!(GIT_SOURCE_REMOVED)
}

pub fn cmd_sync(_dry_run: bool) -> anyhow::Result<()> {
    anyhow::bail!(GIT_SOURCE_REMOVED)
}

/// `repo local add`: adds `dir` to `local_dirs`; `--apply`
/// sets `local_apply`; `--allow-user-owned` accepts the folder's owner.
/// Never unsets anything; run again, it changes nothing.
pub fn cmd_local_add(
    dir: &Path,
    apply: bool,
    allow_user_owned: bool,
    dry_run: bool,
) -> anyhow::Result<()> {
    let changed = local_add_at(
        Path::new(CONFIG_FILE),
        dir,
        apply,
        allow_user_owned,
        dry_run,
    )?;
    print_change(changed, dry_run);
    if apply {
        eprintln!(
            "{} install applies the droplets of {} as root: whoever can write in it gets root",
            "!".yellow(),
            dir.display()
        );
    }
    Ok(())
}

/// `repo local remove`: takes `dir` out of `local_dirs`, and from
/// `local_owners` each uid no folder left is owned by; with the last folder
/// gone, `local_apply` goes too.
pub fn cmd_local_remove(dir: &Path, dry_run: bool) -> anyhow::Result<()> {
    let changed = local_remove_at(Path::new(CONFIG_FILE), dir, dry_run)?;
    print_change(changed, dry_run);
    Ok(())
}

fn print_change(changed: bool, dry_run: bool) {
    match (changed, dry_run) {
        (false, _) => println!("{CONFIG_FILE} already set: nothing changed"),
        (true, true) => println!(
            "{}",
            format!("[DRY RUN] Would update {CONFIG_FILE}").yellow()
        ),
        (true, false) => println!("{}", format!("✓ Updated {CONFIG_FILE}").green()),
    }
}

fn config_str(config: &Path) -> anyhow::Result<&str> {
    config
        .to_str()
        .ok_or_else(|| anyhow::anyhow!("{} is not valid UTF-8", config.display()))
}

/// [`cmd_local_add`] on the config at `config`. `dir` must be an existing
/// folder (not a link). Returns whether the file changed (or would).
pub(crate) fn local_add_at(
    config: &Path,
    dir: &Path,
    apply: bool,
    allow_user_owned: bool,
    dry_run: bool,
) -> anyhow::Result<bool> {
    check_local_dir(dir)?;
    let path = config_str(config)?;
    let mut loaded = RepoConfig::load_from(path)?;
    check_local_dir_source(dir)?;
    let meta = fs::symlink_metadata(dir).map_err(|e| anyhow::anyhow!("{}: {e}", dir.display()))?;
    if !meta.is_dir() {
        anyhow::bail!("{} is not a folder (a link is not followed)", dir.display());
    }
    let owner = if allow_user_owned {
        Some(meta.uid())
    } else {
        if meta.uid() != 0 {
            eprintln!(
                "{} {} is owned by uid {}: refused when root reads it, unless \
                 --allow-user-owned",
                "!".yellow(),
                dir.display(),
                meta.uid()
            );
        }
        None
    };
    let changed = loaded.add_local_dir(dir, apply, owner);
    if changed && !dry_run {
        loaded.save_to(path)?;
    }
    Ok(changed)
}

/// [`cmd_local_remove`] on the config at `config`.
pub(crate) fn local_remove_at(config: &Path, dir: &Path, dry_run: bool) -> anyhow::Result<bool> {
    let path = config_str(config)?;
    let mut loaded = RepoConfig::load_from(path)?;
    let changed = loaded.remove_local_dir(dir, |d| fs::symlink_metadata(d).ok().map(|m| m.uid()));
    if changed && !dry_run {
        loaded.save_to(path)?;
    }
    Ok(changed)
}

#[cfg(test)]
mod tests {
    use super::*;

    // `repo local add` run twice writes once, the file stays
    // the same; the dry run writes nothing; `remove` run twice changes
    // once and drops the keys with the last folder.
    #[test]
    fn test_local_add_and_remove_are_idempotent() {
        let scratch = crate::test_dirs::scratch("cli-repo-local-");
        let config = scratch.join("etc/repos.yaml");
        let dir = scratch.join("droplets");
        fs::create_dir(&dir).unwrap();
        let me = fs::metadata(&dir).unwrap().uid();

        assert!(local_add_at(&config, &dir, true, true, true).unwrap());
        assert!(!config.exists());
        assert!(local_add_at(&config, &dir, true, true, false).unwrap());
        let first = fs::read(&config).unwrap();
        assert!(!local_add_at(&config, &dir, true, true, false).unwrap());
        assert_eq!(fs::read(&config).unwrap(), first);
        assert_eq!(fs::metadata(&config).unwrap().mode() & 0o777, 0o644);
        let loaded = RepoConfig::load_from(config.to_str().unwrap()).unwrap();
        assert!(loaded.local_apply);
        assert_eq!(loaded.local_dirs, vec![dir.clone()]);
        assert_eq!(loaded.local_owners, if me == 0 { vec![] } else { vec![me] });

        assert!(local_remove_at(&config, &dir, false).unwrap());
        assert!(!local_remove_at(&config, &dir, false).unwrap());
        let loaded = RepoConfig::load_from(config.to_str().unwrap()).unwrap();
        assert!(loaded.local_dirs.is_empty() && !loaded.local_apply);
        assert!(loaded.local_owners.is_empty());

        // A relative folder or a link is refused, nothing written.
        assert!(local_add_at(&config, Path::new("droplets"), false, false, false).is_err());
        std::os::unix::fs::symlink(&dir, scratch.join("link")).unwrap();
        assert!(local_add_at(&config, &scratch.join("link"), false, false, false).is_err());
    }

    // `repo add`, `repo remove` and `repo sync` are refused, whatever they are
    // given, with the one text and an error that makes the exit code not 0;
    // nothing is read or written, the dry run included.
    #[test]
    fn test_git_commands_are_refused() {
        let refused = [
            cmd_add("official", "https://example.invalid/d.git", "stable", false),
            cmd_add("official", "https://example.invalid/d.git", "stable", true),
            cmd_remove("official", false),
            cmd_remove("official", true),
            cmd_sync(false),
            cmd_sync(true),
        ];
        for result in refused {
            let error = result.unwrap_err();
            assert_eq!(error.to_string(), GIT_SOURCE_REMOVED);
            assert!(!error.to_string().contains("terminal"));
        }
    }
}
