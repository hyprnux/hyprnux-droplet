//! The execution engine: patches, files, packages and state.
//!
//! It never runs a program a droplet ships. There is no script runner, and
//! `scripts:` is refused on load in every source (D9):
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
pub mod packages;
pub mod patcher;
pub mod plan;
pub mod replace;
pub mod signals;
pub mod state;

#[cfg(test)]
mod tests {
    use std::path::Path;

    /// The only program the engine starts: the package manager's path,
    /// which is `PACMAN` outside the tests (checked below).
    const PROGRAMS: [&str; 1] = ["&self.program"];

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

    // D10, D11, Q16, Q24: pacman is started by its fixed path
    // only. Outside the tests the program is set from `PACMAN` alone; the
    // constructor that takes another path exists in tests only, and no
    // code of the crate or of the CLI starts `pacman -Q`.
    #[test]
    fn test_pacman_by_fixed_path_only() {
        let code: String = engine_code()
            .into_iter()
            .filter(|(file, _)| file.ends_with("/packages.rs"))
            .map(|(_, code)| code)
            .collect();
        assert!(code.contains("pub const PACMAN: &str = \"/usr/bin/pacman\";"));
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
            assert!(!code.contains("\"-Q\""), "{file}");
            assert!(file.ends_with("/packages.rs") || !code.contains("with_program"));
        }
        for code in cli_code() {
            assert!(!code.contains("\"-Q\"") && !code.contains("with_program"));
        }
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
