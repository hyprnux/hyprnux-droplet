//! git for the droplet repositories (Q18): started by its fixed path with
//! a cleared environment, no hooks, https only, and `--` before every
//! value read from `repos.yaml`. Each entry is checked again before git
//! starts, so a refused one never reaches it.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use super::config::Repository;
use crate::core::types::RepoName;
use crate::error::DropletError;

/// The only git the engine starts.
pub const GIT: &str = "/usr/bin/git";

/// git's whole environment: no system or user config, no prompt, no
/// `HOME`.
const GIT_ENV: [(&str, &str); 5] = [
    ("GIT_CONFIG_GLOBAL", "/dev/null"),
    ("GIT_CONFIG_NOSYSTEM", "1"),
    ("GIT_TERMINAL_PROMPT", "0"),
    ("LC_ALL", "C"),
    ("PATH", "/usr/bin"),
];

/// Options before every git command: https as the only transport, no
/// hooks.
const GIT_OPTIONS: [&str; 6] = [
    "-c",
    "protocol.allow=never",
    "-c",
    "protocol.https.allow=always",
    "-c",
    "core.hooksPath=/dev/null",
];

/// git by its path.
struct Git {
    program: PathBuf,
}

impl Git {
    fn system() -> Self {
        Self {
            program: PathBuf::from(GIT),
        }
    }

    /// Tests only: a fake git.
    #[cfg(test)]
    fn with_program(program: &Path) -> Self {
        Self {
            program: program.to_path_buf(),
        }
    }

    /// Runs git in `cwd` with `args` after the fixed options, input
    /// `/dev/null`, and returns its output.
    fn run(&self, args: &[&str], cwd: &Path) -> Result<String, DropletError> {
        let output = Command::new(&self.program)
            .env_clear()
            .envs(GIT_ENV)
            .current_dir(cwd)
            .args(GIT_OPTIONS)
            .args(args)
            .stdin(Stdio::null())
            .output()
            .map_err(|e| {
                DropletError::Io(std::io::Error::other(format!(
                    "{} not started: {e}",
                    self.program.display()
                )))
            })?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(DropletError::Io(std::io::Error::other(format!(
                "Git command failed: {}",
                stderr
            ))));
        }

        Ok(String::from_utf8_lossy(&output.stdout).to_string())
    }
}

pub fn clone_repo(repo: &Repository, cache_dir: &Path) -> Result<PathBuf, DropletError> {
    clone_with(&Git::system(), repo, cache_dir)
}

fn clone_with(git: &Git, repo: &Repository, cache_dir: &Path) -> Result<PathBuf, DropletError> {
    repo.check()?;
    let repo_path = cache_dir.join(repo.name.as_str());

    if repo_path.exists() {
        return Err(DropletError::Io(std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            format!("Repository {} already exists", repo.name),
        )));
    }

    std::fs::create_dir_all(cache_dir)?;

    git.run(
        &["clone", "--", repo.url.as_str(), repo.name.as_str()],
        cache_dir,
    )
    .map_err(|e| DropletError::GitClone {
        url: repo.url.to_string(),
        source: Box::new(e),
    })?;

    if let Some(tag) = &repo.tag {
        git.run(&["checkout", &format!("tags/{}", tag), "--"], &repo_path)?;
    } else if let Some(branch) = &repo.branch {
        git.run(&["checkout", branch, "--"], &repo_path)?;
    }

    Ok(repo_path)
}

pub fn sync_repo(repo: &Repository, cache_dir: &Path) -> Result<(), DropletError> {
    sync_with(&Git::system(), repo, cache_dir)
}

fn sync_with(git: &Git, repo: &Repository, cache_dir: &Path) -> Result<(), DropletError> {
    repo.check()?;
    let repo_path = cache_dir.join(repo.name.as_str());

    if !repo_path.exists() {
        return Err(DropletError::Io(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            format!("Repository {} not cloned yet", repo.name),
        )));
    }

    let sync_failed = |e| DropletError::GitSync {
        name: repo.name.to_string(),
        source: Box::new(e),
    };

    git.run(&["fetch", "--all"], &repo_path)
        .map_err(sync_failed)?;

    if let Some(tag) = &repo.tag {
        git.run(&["checkout", &format!("tags/{}", tag), "--"], &repo_path)
            .map_err(sync_failed)?;
    } else if let Some(branch) = &repo.branch {
        git.run(
            &["reset", "--hard", &format!("origin/{}", branch), "--"],
            &repo_path,
        )
        .map_err(sync_failed)?;
    }

    Ok(())
}

pub fn get_repo_path(repo_name: &RepoName, cache_dir: &Path) -> PathBuf {
    cache_dir.join(repo_name.as_str())
}

pub fn is_repo_cloned(repo_name: &RepoName, cache_dir: &Path) -> bool {
    let repo_path = get_repo_path(repo_name, cache_dir);
    repo_path.exists() && repo_path.join(".git").exists()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::types::RepoUrl;
    use crate::engine::signals::serial;
    use crate::repo::config::RepoConfig;
    use crate::test_dirs::scratch;
    use std::fs::{self, Permissions};
    use std::os::unix::fs::PermissionsExt;
    use tempfile::TempDir;

    #[test]
    fn test_get_repo_path() {
        let cache_dir = Path::new("/var/lib/hyprnux/droplets");
        let repo_name = RepoName::new("official".to_string()).unwrap();

        let path = get_repo_path(&repo_name, cache_dir);
        assert_eq!(path, Path::new("/var/lib/hyprnux/droplets/official"));
    }

    #[test]
    fn test_is_repo_cloned_false() {
        let temp_dir = TempDir::new().unwrap();
        let repo_name = RepoName::new("nonexistent".to_string()).unwrap();

        assert!(!is_repo_cloned(&repo_name, temp_dir.path()));
    }

    /// A fake git in its own folder. Each call logs its arguments,
    /// folder, input and environment; `clone` makes `<last arg>/.git`.
    struct Fake {
        dir: TempDir,
    }

    impl Fake {
        fn new(prefix: &str) -> Self {
            let dir = scratch(prefix);
            fs::create_dir(dir.path().join("bin")).unwrap();
            let script = format!(
                "#!/bin/sh\n\
                 {{\n\
                 printf 'call\\n'\n\
                 for a in \"$@\"; do printf 'arg %s\\n' \"$a\"; done\n\
                 printf 'cwd %s\\n' \"$(readlink /proc/$$/cwd)\"\n\
                 printf 'stdin %s\\n' \"$(readlink /proc/$$/fd/0)\"\n\
                 tr '\\0' '\\n' < /proc/$$/environ | while read -r l; do printf 'env %s\\n' \"$l\"; done\n\
                 }} >> '{top}/log'\n\
                 for last in \"$@\"; do :; done\n\
                 case \" $* \" in *' clone '*) mkdir -p \"$last/.git\" ;; esac\n\
                 exit 0\n",
                top = dir.path().display(),
            );
            let program = dir.path().join("bin/git");
            fs::write(&program, script).unwrap();
            fs::set_permissions(&program, Permissions::from_mode(0o755)).unwrap();
            Self { dir }
        }

        fn git(&self) -> Git {
            Git::with_program(&self.dir.path().join("bin/git"))
        }

        fn cache(&self) -> PathBuf {
            self.dir.path().join("cache")
        }

        /// Each call's lines with `key`, the key taken off.
        fn calls(&self, key: &str) -> Vec<Vec<String>> {
            let log = fs::read_to_string(self.dir.path().join("log")).unwrap_or_default();
            log.split("call\n")
                .skip(1)
                .map(|call| {
                    call.lines()
                        .filter_map(|l| l.strip_prefix(&format!("{key} ")))
                        .map(str::to_string)
                        .collect()
                })
                .collect()
        }

        /// Writes `repos.yaml` with one entry and loads it.
        fn load(&self, entry: &str) -> Result<RepoConfig, DropletError> {
            let path = self.dir.path().join("repos.yaml");
            fs::write(&path, format!("repos:\n- {entry}\n")).unwrap();
            RepoConfig::load_from(path.to_str().unwrap())
        }
    }

    fn args(list: &[&str]) -> Vec<String> {
        GIT_OPTIONS
            .iter()
            .chain(list)
            .map(|s| s.to_string())
            .collect()
    }

    fn repo(branch: Option<&str>, tag: Option<&str>) -> Repository {
        Repository::new(
            RepoName::new("official".to_string()).unwrap(),
            "https://example.invalid/droplets.git",
            branch.map(str::to_string),
            tag.map(str::to_string),
        )
        .unwrap()
    }

    // T68: an entry with an option as URL, branch or name is refused at
    // load and before git, which never starts; the values git does get
    // come after `--` (or after a fixed prefix).
    #[test]
    fn test_t68_option_like_entries_refused_git_args_after_dashes() {
        let _serial = serial();
        let fake = Fake::new("git-t68-");
        let url = "url: https://example.invalid/d.git";
        let err = fake.load("{name: x, url: '--upload-pack=x'}").unwrap_err();
        assert!(
            err.to_string().contains("must start with https://"),
            "{err}"
        );
        let err = fake
            .load(&format!("{{name: x, {url}, branch: -b}}"))
            .unwrap_err();
        assert_eq!(err.to_string(), "branch '-b' starts with '-': refused");
        let err = fake
            .load(&format!("{{name: x, {url}, tag: '-t'}}"))
            .unwrap_err();
        assert_eq!(err.to_string(), "tag '-t' starts with '-': refused");
        let err = fake.load(&format!("{{name: ../x, {url}}}")).unwrap_err();
        assert!(
            err.to_string().contains("invalid repository name '../x'"),
            "{err}"
        );
        for name in ["-x", "café", "a/b", ""] {
            assert!(RepoName::new(name.to_string()).is_err(), "{name}");
        }

        // An entry built by hand is checked again before git starts.
        let mut raw = repo(Some("main"), None);
        raw.branch = Some("-b".to_string());
        assert!(clone_with(&fake.git(), &raw, &fake.cache()).is_err());
        raw.branch = None;
        raw.tag = Some("--x".to_string());
        assert!(sync_with(&fake.git(), &raw, &fake.cache()).is_err());
        assert!(fake.calls("arg").is_empty());

        let path = clone_with(&fake.git(), &repo(Some("main"), None), &fake.cache()).unwrap();
        sync_with(&fake.git(), &repo(Some("main"), None), &fake.cache()).unwrap();
        sync_with(&fake.git(), &repo(None, Some("v1")), &fake.cache()).unwrap();
        assert_eq!(
            fake.calls("arg"),
            [
                args(&[
                    "clone",
                    "--",
                    "https://example.invalid/droplets.git",
                    "official"
                ]),
                args(&["checkout", "main", "--"]),
                args(&["fetch", "--all"]),
                args(&["reset", "--hard", "origin/main", "--"]),
                args(&["fetch", "--all"]),
                args(&["checkout", "tags/v1", "--"]),
            ]
        );
        let cwd = fake.calls("cwd");
        assert_eq!(cwd[0], [fake.cache().display().to_string()]);
        assert!(cwd[1..].iter().all(|c| c == &[path.display().to_string()]));
    }

    // T84: only https:// URLs, at `repo add` and at load; git gets the
    // fixed options, a cleared environment without HOME, input /dev/null.
    #[test]
    fn test_t84_https_only_fixed_options_cleared_environment() {
        let _serial = serial();
        let fake = Fake::new("git-t84-");
        let name = RepoName::new("x".to_string()).unwrap();
        for url in [
            "http://example.invalid/d.git",
            "ssh://example.invalid/d.git",
            "git://example.invalid/d.git",
            "file:///srv/d.git",
            "ext::sh -c x",
            "HTTPS://example.invalid/d.git",
            "https://",
            "https://example.invalid/a b",
        ] {
            assert!(
                Repository::new(name.clone(), url, None, None).is_err(),
                "{url}"
            );
            assert!(RepoUrl::new(url.to_string()).is_err(), "{url}");
            let err = fake
                .load(&format!("{{name: x, url: '{url}'}}"))
                .unwrap_err();
            assert!(err.to_string().contains("refused"), "{url}: {err}");
        }
        let loaded = fake
            .load("{name: x, url: 'https://example.invalid/d.git', branch: main}")
            .unwrap();
        assert_eq!(
            loaded.repos[0].url.as_str(),
            "https://example.invalid/d.git"
        );

        clone_with(&fake.git(), &repo(Some("main"), None), &fake.cache()).unwrap();
        sync_with(&fake.git(), &repo(Some("main"), None), &fake.cache()).unwrap();
        let calls = fake.calls("arg");
        assert_eq!(calls.len(), 4);
        for call in &calls {
            assert_eq!(call[..6], args(&[])[..], "{call:?}");
        }
        for mut env in fake.calls("env") {
            env.sort();
            assert_eq!(
                env,
                [
                    "GIT_CONFIG_GLOBAL=/dev/null",
                    "GIT_CONFIG_NOSYSTEM=1",
                    "GIT_TERMINAL_PROMPT=0",
                    "LC_ALL=C",
                    "PATH=/usr/bin"
                ]
            );
        }
        assert!(fake.calls("stdin").iter().all(|c| c == &["/dev/null"]));
    }

    // Q18: the only program the repository code starts is git by its fixed
    // path; the constructor that takes another path is for tests only.
    #[test]
    fn test_git_by_fixed_path_only() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/repo");
        let mut started = 0;
        for entry in fs::read_dir(&dir).unwrap() {
            let source = fs::read_to_string(entry.unwrap().path()).unwrap();
            let code = source.split("\n#[cfg(test)]\nmod tests {").next().unwrap();
            for (at, _) in code.match_indices("Command::new(") {
                let program = code[at..].split(')').next().unwrap();
                assert_eq!(program, "Command::new(&self.program");
                started += 1;
            }
            if code.contains("fn with_program(") {
                let test_only = code.find("fn with_program(").unwrap();
                assert!(code[..test_only].trim_end().ends_with("#[cfg(test)]"));
            }
        }
        assert_eq!(started, 1);
        let code = fs::read_to_string(dir.join("git.rs")).unwrap();
        assert!(code.contains("pub const GIT: &str = \"/usr/bin/git\";"));
        assert!(code.contains("program: PathBuf::from(GIT),"));
    }
}
