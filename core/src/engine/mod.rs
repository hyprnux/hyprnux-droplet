//! The execution engine: patches, files, packages and state.
//!
//! It never runs a program a droplet ships. There is no script runner, and
//! `scripts:` is refused on load in every source:
//!
//! ```compile_fail,E0432
//! use hyprnux_droplet_core::engine::scripts;
//! ```

pub mod atomic_write;
pub mod disable;
pub mod files;
pub mod install;
pub mod journal;
pub mod lock;
pub mod operation;
pub mod packages;
pub mod patcher;
pub mod plan;
pub mod replace;
pub mod signals;
pub mod state;

#[cfg(test)]
mod tests {
    use std::path::Path;

    /// The only programs the engine starts: the package manager's path,
    /// which is `PACMAN` outside the tests (checked below), and the shutdown
    /// inhibitor of `op`, by its fixed path (`SYSTEMD_INHIBIT`).
    const PROGRAMS: [&str; 2] = ["&self.program", "SYSTEMD_INHIBIT"];

    /// Each engine source file and its code before its test module.
    fn engine_code() -> Vec<(String, String)> {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/engine");
        let mut out = Vec::new();
        for entry in std::fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            if path.extension().is_some_and(|e| e == "rs") {
                let source = std::fs::read_to_string(&path).unwrap();
                let code = source
                    .split("\n#[cfg(test)]\nmod tests {")
                    .next()
                    .unwrap()
                    .to_string();
                out.push((path.display().to_string(), code));
            }
        }
        assert!(out.len() >= 5, "{out:?}");
        out
    }

    // No engine code starts a program a droplet ships. Every
    // process it starts is a fixed program named in the source.
    #[test]
    fn test_engine_starts_only_fixed_programs() {
        let mut started = 0;
        for (file, code) in engine_code() {
            assert!(!code.contains("execute_script"), "{file}");
            for (at, _) in code.match_indices("Command::new(") {
                let program = code[at + "Command::new(".len()..]
                    .split(')')
                    .next()
                    .unwrap();
                assert!(PROGRAMS.contains(&program), "{file}: {program}");
                started += 1;
            }
        }
        assert!(started > 0);
    }

    // Pacman is started by its fixed path
    // only. Outside the tests the program is set from `PACMAN` alone; the
    // constructor that takes another path exists in tests only, and the one
    // read-only query, the listing of pending updates, is named once, in
    // `packages.rs`: no other code of the crate or of the CLI starts a
    // query of pacman.
    #[test]
    fn test_pacman_by_fixed_path_only() {
        let code: String = engine_code()
            .into_iter()
            .filter(|(file, _)| file.ends_with("/packages.rs"))
            .map(|(_, code)| code)
            .collect();
        assert!(code.contains("pub const PACMAN: &str = \"/usr/bin/pacman\";"));
        assert!(code.contains("pub const PENDING_ARGS: [&str; 1] = [\"-Qu\"];"));
        assert_eq!(code.matches("\"-Q").count(), 1);
        let set: Vec<&str> = code
            .match_indices("program: ")
            .map(|(at, _)| code[at..].lines().next().unwrap())
            .filter(|line| !line.contains("-> Self"))
            .collect();
        assert_eq!(
            set,
            [
                "program: PathBuf,",
                "program: PathBuf::from(PACMAN),",
                "program: program.to_path_buf(),"
            ]
        );
        let test_only = code.find("pub(crate) fn with_program(").unwrap();
        assert!(code[..test_only].trim_end().ends_with("#[cfg(test)]"));
        assert_eq!(code.matches("with_program").count(), 1);
        for (file, code) in engine_code() {
            assert!(
                file.ends_with("/packages.rs") || !code.contains("\"-Q"),
                "{file}"
            );
            assert!(file.ends_with("/packages.rs") || !code.contains("with_program"));
        }
        for code in cli_code() {
            assert!(!code.contains("\"-Q") && !code.contains("with_program"));
        }
    }

    // Every start of pacman takes one of the three fixed option lists that
    // change the system: the install, the reinstall (the same without
    // `--needed`, so that the hooks of an installed package run again) and
    // the removal. Each ends with `--`, and none holds an option that
    // widens what pacman may do. The fourth start is the read-only query of
    // pending updates: one fixed option, and the only start whose standard
    // output is captured.
    #[test]
    fn test_pacman_takes_only_the_fixed_option_lists() {
        use super::packages::{INSTALL_ARGS, PENDING_ARGS, REINSTALL_ARGS, REMOVE_ARGS};
        let code: String = engine_code()
            .into_iter()
            .filter(|(file, _)| file.ends_with("/packages.rs"))
            .map(|(_, code)| code)
            .collect();
        let call = "self.run(&";
        let used: Vec<&str> = code
            .match_indices(call)
            .map(|(at, _)| code[at + call.len()..].split(',').next().unwrap())
            .collect();
        assert_eq!(
            used.join(" "),
            "INSTALL_ARGS REMOVE_ARGS REINSTALL_ARGS REMOVE_ARGS"
        );
        assert_eq!(PENDING_ARGS, ["-Qu"]);
        let query = "self.command(&PENDING_ARGS, &[])";
        assert_eq!(code.matches(query).count(), 1);
        assert_eq!(code.matches("Stdio::piped()").count(), 1);
        assert!(INSTALL_ARGS.contains(&"--needed"));
        assert!(!REINSTALL_ARGS.contains(&"--needed"));
        assert!(!REMOVE_ARGS.contains(&"--needed"));
        for list in [&INSTALL_ARGS[..], &REINSTALL_ARGS[..], &REMOVE_ARGS[..]] {
            assert_eq!(list.last(), Some(&"--"));
            assert!(list.contains(&"--noconfirm"));
            for forbidden in ["-y", "-u", "-s", "-c", "-dd", "--overwrite", "-Sy", "-Syu"] {
                assert!(!list.contains(&forbidden), "{list:?}");
            }
        }
    }

    // The inhibitor `op` holds is started by its fixed absolute path, and so
    // is the program it runs; nothing builds either path from the
    // environment, and the engine names no other program.
    #[test]
    fn test_inhibitor_programs_are_fixed_paths() {
        use super::operation::{CAT, SYSTEMD_INHIBIT};
        assert_eq!(SYSTEMD_INHIBIT, "/usr/bin/systemd-inhibit");
        assert_eq!(CAT, "/usr/bin/cat");
        let code: String = engine_code()
            .into_iter()
            .filter(|(file, _)| file.ends_with("/operation.rs"))
            .map(|(_, code)| code)
            .collect();
        assert!(code.contains("pub const SYSTEMD_INHIBIT: &str = \"/usr/bin/systemd-inhibit\";"));
        assert!(code.contains("pub const CAT: &str = \"/usr/bin/cat\";"));
        assert_eq!(code.matches("Command::new(").count(), 1);
        assert!(code.contains("Command::new(SYSTEMD_INHIBIT)"));
        assert!(!code.contains("env::var"));
    }

    /// Every source file under `dir`, recursively, with its code before its
    /// test module.
    fn tree_code(dir: &Path, out: &mut Vec<(String, String)>) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                tree_code(&path, out);
            } else if path.extension().is_some_and(|e| e == "rs") {
                let source = std::fs::read_to_string(&path).unwrap();
                let code = source
                    .split("\n#[cfg(test)]\nmod tests {")
                    .next()
                    .unwrap()
                    .to_string();
                out.push((path.display().to_string(), code));
            }
        }
    }

    // The transfer program of the catalogue fetch is started from one place,
    // `catalog/curl.rs`, by its fixed path: no other file of the crate names
    // the program or its path, so that none can start it with another
    // argument list or another environment.
    #[test]
    fn test_curl_is_started_in_catalog_curl_only() {
        let mut files = Vec::new();
        tree_code(
            &Path::new(env!("CARGO_MANIFEST_DIR")).join("src"),
            &mut files,
        );
        assert!(files.len() > 20, "{}", files.len());
        let mut found = 0;
        for (file, code) in files {
            if file.ends_with("/catalog/curl.rs") {
                assert!(code.contains("pub const CURL: &str = \"/usr/bin/curl\";"));
                assert_eq!(code.matches("Command::new(").count(), 1, "{file}");
                found += 1;
                continue;
            }
            for forbidden in ["/usr/bin/curl", "CURL", "\"curl\""] {
                assert!(!code.contains(forbidden), "{file}: {forbidden}");
            }
        }
        assert_eq!(found, 1);
    }

    // The control program of the service manager is started from one place,
    // `catalog/units.rs`, by its fixed path, and only for the two units of
    // the catalogue: no other file of the crate or of the CLI names the
    // program, its path or the constant, so that none can start it with
    // another argument list, another unit or another environment.
    #[test]
    fn test_systemctl_is_started_in_catalog_units_only() {
        let mut files = Vec::new();
        tree_code(
            &Path::new(env!("CARGO_MANIFEST_DIR")).join("src"),
            &mut files,
        );
        assert!(files.len() > 20, "{}", files.len());
        let forbidden = ["/usr/bin/systemctl", "SYSTEMCTL", "\"systemctl\""];
        let mut found = 0;
        for (file, code) in files {
            if file.ends_with("/catalog/units.rs") {
                assert!(code.contains("pub const SYSTEMCTL: &str = \"/usr/bin/systemctl\";"));
                assert_eq!(code.matches("Command::new(").count(), 1, "{file}");
                assert_eq!(code.matches(".service\"").count(), 2, "{file}");
                found += 1;
                continue;
            }
            for word in forbidden {
                assert!(!code.contains(word), "{file}: {word}");
            }
        }
        assert_eq!(found, 1);
        for code in cli_code() {
            for word in forbidden {
                assert!(!code.contains(word), "cli: {word}");
            }
        }
    }

    /// The source of `name` in `code`, from the start of `fn name(` to the
    /// closing brace at the start of a line.
    fn function<'a>(code: &'a str, name: &str) -> &'a str {
        let start = code.find(&format!("fn {name}(")).unwrap();
        let rest = &code[start..];
        &rest[..rest.find("\n}\n").unwrap()]
    }

    // The repair by reinstall alone writes nothing: its code applies no
    // patch or file, records no droplet, takes nothing out and starts no
    // journal; and the install reaches it from `apply_one`.
    #[test]
    fn test_reinstall_repair_writes_nothing() {
        let code = engine_code();
        let source = |file: &str| {
            code.iter()
                .find(|(path, _)| path.ends_with(file))
                .map(|(_, text)| text.as_str())
                .unwrap()
        };
        let repair = function(source("/journal.rs"), "reinstall_repair");
        for forbidden in [
            "apply_patch",
            "apply_file",
            "add_droplet",
            "save_with",
            "record_run",
            "Run::begin",
            "take_out_old",
            "writer.replace",
        ] {
            assert!(!repair.contains(forbidden), "{forbidden}");
        }
        assert!(repair.contains("packages.reinstall("));
        assert!(function(source("/install.rs"), "apply_one").contains("reinstall_repair"));
    }

    /// The CLI's source files, test modules left out.
    fn cli_code() -> Vec<String> {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../cli/src/cli");
        std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| std::fs::read_to_string(e.unwrap().path()).unwrap())
            .map(|source| {
                source
                    .split("\n#[cfg(test)]\nmod tests {")
                    .next()
                    .unwrap()
                    .to_string()
            })
            .collect()
    }
}
