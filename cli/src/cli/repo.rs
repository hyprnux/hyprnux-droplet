use colored::Colorize;
use hyprnux_droplet_core::core::types::RepoName;
use hyprnux_droplet_core::repo::config::{check_local_dir, RepoConfig, Repository, CONFIG_FILE};
use hyprnux_droplet_core::repo::git;
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

pub fn cmd_list(json: bool) -> anyhow::Result<()> {
    let config = RepoConfig::load()?;

    if json {
        let output: Vec<_> = config
            .repos
            .iter()
            .map(|r| {
                serde_json::json!({
                    "name": r.name.as_str(),
                    "url": r.url,
                    "branch": r.branch,
                    "tag": r.tag,
                    "enabled": r.enabled,
                    "cloned": git::is_repo_cloned(&r.name, &config.cache_dir),
                })
            })
            .collect();
        println!("{}", serde_json::to_string_pretty(&output)?);
    } else {
        println!(
            "{}",
            format!("Configured Repositories ({})", config.repos.len()).bold()
        );
        for repo in &config.repos {
            let status = if git::is_repo_cloned(&repo.name, &config.cache_dir) {
                "✓".green()
            } else {
                "✗".red()
            };
            let enabled = if repo.enabled { "enabled" } else { "disabled" };
            println!("  {} {} [{}]", status, repo.name.as_str().cyan(), enabled);
            println!("    URL: {}", repo.url);
            if let Some(branch) = &repo.branch {
                println!("    Branch: {}", branch);
            }
            if let Some(tag) = &repo.tag {
                println!("    Tag: {}", tag);
            }
        }
    }

    Ok(())
}

/// Name, URL (`https://` only) and channel are checked before
/// `repos.yaml` is read.
pub fn cmd_add(name: &str, url: &str, channel: &str, dry_run: bool) -> anyhow::Result<()> {
    let repo_name = RepoName::new(name.to_string())?;
    let repo = Repository::new(repo_name, url, Some(channel.to_string()), None)?;
    let mut config = RepoConfig::load()?;

    if dry_run {
        println!("{}", "[DRY RUN] Would add repository:".yellow());
        println!("  Name: {}", name);
        println!("  URL: {}", url);
        println!("  Channel: {}", channel);
    } else {
        config.add_repo(repo);
        config.save()?;
        println!("{}", format!("✓ Added repository '{}'", name).green());
        println!("Run 'hyprnux-droplet repo sync' to clone the repository");
    }

    Ok(())
}

pub fn cmd_remove(name: &str, dry_run: bool) -> anyhow::Result<()> {
    let mut config = RepoConfig::load()?;
    let repo_name = RepoName::new(name.to_string())?;

    if config.get_repo(&repo_name).is_none() {
        anyhow::bail!("Repository '{}' not found", name);
    }

    if dry_run {
        println!(
            "{}",
            format!("[DRY RUN] Would remove repository '{}'", name).yellow()
        );
    } else {
        config.remove_repo(&repo_name);
        config.save()?;
        println!("{}", format!("✓ Removed repository '{}'", name).green());
        println!("Note: Repository files are not deleted from cache");
    }

    Ok(())
}

pub fn cmd_sync(dry_run: bool) -> anyhow::Result<()> {
    let config = RepoConfig::load()?;
    let enabled = config.enabled_repos();

    if enabled.is_empty() {
        println!("No enabled repositories to sync");
        return Ok(());
    }

    println!(
        "{}",
        format!("Syncing {} repositories...", enabled.len()).bold()
    );

    for repo in enabled {
        print!("  {} {}... ", "→".cyan(), repo.name.as_str());

        if dry_run {
            println!("{}", "[DRY RUN]".yellow());
            continue;
        }

        let is_cloned = git::is_repo_cloned(&repo.name, &config.cache_dir);

        let result = if is_cloned {
            git::sync_repo(repo, &config.cache_dir)
        } else {
            git::clone_repo(repo, &config.cache_dir).map(|_| ())
        };

        match result {
            Ok(_) => println!("{}", "✓".green()),
            Err(e) => println!("{} {}", "✗".red(), e),
        }
    }

    println!("{}", "\n✓ Sync complete".green());

    Ok(())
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
    loaded.check_local_dir_source(dir)?;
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

    // At `repo add`: a URL other than https://, a channel or a name
    // git could read as an option is refused before `repos.yaml` is read.
    #[test]
    fn test_repo_add_refuses_before_reading_the_config() {
        let url = "https://example.invalid/d.git";
        for (name, url, channel, said) in [
            ("x", "http://example.invalid/d.git", "main", "https://"),
            ("x", "ssh://example.invalid/d.git", "main", "https://"),
            ("x", "file:///srv/d.git", "main", "https://"),
            ("x", "ext::sh -c x", "main", "https://"),
            ("x", "--upload-pack=x", "main", "https://"),
            ("x", url, "-b", "branch '-b' starts with '-': refused"),
            ("../x", url, "main", "invalid repository name '../x'"),
        ] {
            let err = cmd_add(name, url, channel, true).unwrap_err();
            assert!(err.to_string().contains(said), "{name} {url}: {err}");
        }
    }
}
