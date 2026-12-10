//! The one place that starts the transfer program.
//!
//! The fetch asks a server for a handful of small files, and nothing the
//! server says decides what is asked next except through values this crate
//! checked: the URL is the validated source with a relative part built from a
//! series number or a digest, never from a byte the server sent. The program
//! is therefore started in the narrowest way there is:
//!
//! - by its fixed path, [`CURL`], with an environment cleared down to
//!   `PATH=/usr/bin` and `LC_ALL=C`, so that no `HOME`, no `.curlrc` and no
//!   proxy variable of the caller reaches it;
//! - with a fixed argument list ([`argv`]): `-q` first, https only, no
//!   redirect, an error for an error status, no globbing, quiet but for
//!   errors, the status printed after the body, a size bound as a second
//!   barrier, and bounded times;
//! - with no proxy unless the configuration names one, and then only through
//!   a configuration read on its standard input: an argument list is public
//!   to every user of the machine, a pipe is not;
//! - with its standard output read here, capped, and the program killed at
//!   the first byte over the cap, because a size bound that the server may
//!   leave unknown (a chunked answer) is no bound.
//!
//! What came back is the bytes, or one of a closed list of failures built
//! from the exit code and the three digits of the status alone: no text of
//! the program or of the server is kept. The status is what the program
//! prints after the body (`--write-out`), so a redirect, which the program
//! does not follow and does not call an error, is a failure here.
//! Nothing else in the crate starts this program (a test reads the sources to
//! check it), and the only way to change the program in a build that ships is
//! none: the constructor that takes another path exists in tests only.

use std::io::{Read, Write};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};

use hyprnux_settings_attest::Digest;

use super::config::{CatalogConfig, ProxyUrl};

/// The only transfer program the crate starts.
pub const CURL: &str = "/usr/bin/curl";

/// The whole environment of the program.
const CURL_ENV: [(&str, &str); 2] = [("PATH", "/usr/bin"), ("LC_ALL", "C")];

/// How long a connection may take to open, in seconds.
pub const CONNECT_TIMEOUT_SECONDS: u32 = 20;
/// How long one transfer may take as a whole, in seconds.
pub const MAX_TIME_SECONDS: u32 = 60;

/// The exit code of the program for an error status of the server (`--fail`).
pub const EXIT_HTTP_ERROR: i32 = 22;
/// The exit code of the program for an answer longer than `--max-filesize`.
pub const EXIT_TOO_LARGE: i32 = 63;

/// The arguments before the size bound. `-q` has to come first or the
/// program reads a configuration file of the user it runs as.
const HEAD: [&str; 11] = [
    "-q",
    "--proto",
    "=https",
    "--max-redirs",
    "0",
    "--fail",
    "--globoff",
    "--silent",
    "--show-error",
    "--write-out",
    "%{http_code}",
];

/// The bytes the program adds after the body: the status, three digits.
const STATUS_BYTES: usize = 3;

/// The argument list for `url`: the fixed head, the size bound, the bounded
/// times, then either `--noproxy *` or `-K -` (a configuration on the
/// standard input, which carries the proxy), then the URL. `url` is built by
/// the caller from validated parts, and it starts with `https://`, so it
/// can never be read as an option.
pub fn argv(url: &str, max_bytes: u64, proxied: bool) -> Vec<String> {
    let mut args: Vec<String> = HEAD.iter().map(|arg| (*arg).to_string()).collect();
    args.push("--max-filesize".to_string());
    args.push(max_bytes.to_string());
    args.push("--connect-timeout".to_string());
    args.push(CONNECT_TIMEOUT_SECONDS.to_string());
    args.push("--max-time".to_string());
    args.push(MAX_TIME_SECONDS.to_string());
    if proxied {
        args.push("-K".to_string());
        args.push("-".to_string());
    } else {
        args.push("--noproxy".to_string());
        args.push("*".to_string());
    }
    args.push(url.to_string());
    args
}

/// The configuration the program reads on its standard input to use `proxy`.
/// The URL holds no quote and no backslash (see [`ProxyUrl`]).
fn proxy_config(proxy: &ProxyUrl) -> String {
    format!("proxy = \"{proxy}\"\n")
}

/// Which file of a publication is asked for. Every part is built from a
/// number or a digest this crate checked, never from the server's words.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Part<'a> {
    /// `latest`: the series the server calls current.
    Latest,
    /// `index/<series>.json`.
    Index(u64),
    /// `index/<series>.json.sig`.
    Signature(u64),
    /// `objects/<sha256>`: a manifest or a file.
    Object(&'a Digest),
}

impl Part<'_> {
    /// The path of the part under the source.
    pub fn relative(&self) -> String {
        match self {
            Self::Latest => "latest".to_string(),
            Self::Index(serial) => format!("index/{serial}.json"),
            Self::Signature(serial) => format!("index/{serial}.json.sig"),
            Self::Object(digest) => format!("objects/{digest}"),
        }
    }
}

/// Why a transfer gave no bytes. The closed list the fetch turns into its
/// result word.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Failure {
    /// The server answered with an error status (exit code 22), or with a
    /// status that is not a success, a redirect for one, that the program
    /// does not call an error.
    HttpError,
    /// The answer was longer than the bound.
    TooLarge,
    /// No usable answer: the name did not resolve, the connection was
    /// refused or timed out, the handshake failed, a redirect was refused,
    /// the program was stopped, or any other code.
    Unreachable,
    /// The program could not be started at all.
    NotStarted,
}

impl Failure {
    /// The failure for an exit code that was not success: 22 is an error
    /// status, 63 a file over the bound, and every other code is no answer,
    /// whatever the program meant by it: the resolve (6), connect (7),
    /// timeout (28) and TLS (35, 51, 58, 60) codes among them. A program
    /// ended by a signal has no code.
    pub const fn from_exit(code: Option<i32>) -> Self {
        match code {
            Some(EXIT_HTTP_ERROR) => Self::HttpError,
            Some(EXIT_TOO_LARGE) => Self::TooLarge,
            _ => Self::Unreachable,
        }
    }
}

/// The transfer program, by its path.
pub struct Curl {
    program: PathBuf,
}

impl Curl {
    /// The program of the running system.
    pub fn system() -> Self {
        Self {
            program: PathBuf::from(CURL),
        }
    }

    /// Tests only: a fake program.
    #[cfg(test)]
    pub(crate) fn with_program(program: &std::path::Path) -> Self {
        Self {
            program: program.to_path_buf(),
        }
    }

    /// The bytes of `part` under the source of `config`, at most
    /// `max_bytes` of them. The proxy of `config`, if any, goes in on the
    /// standard input; with none, the program is told to use none whatever
    /// its environment would say.
    pub fn get(
        &self,
        config: &CatalogConfig,
        part: &Part<'_>,
        max_bytes: u64,
    ) -> Result<Vec<u8>, Failure> {
        let url = config.source.join(&part.relative());
        let proxy = config.proxy.as_ref();
        let stdin = if proxy.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        };
        let mut command = Command::new(&self.program);
        command
            .env_clear()
            .envs(CURL_ENV)
            .current_dir("/")
            .args(argv(&url, max_bytes, proxy.is_some()))
            .stdin(stdin)
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        let mut child = command.spawn().map_err(|_| Failure::NotStarted)?;
        if let Some(proxy) = proxy {
            // A program that stops reading early leaves a broken pipe: its
            // exit code says what happened, so the write is not checked. The
            // handle is closed at the end of this block, so that the program
            // sees the end of its configuration.
            if let Some(mut input) = child.stdin.take() {
                let _ = input.write_all(proxy_config(proxy).as_bytes());
            }
        }
        let Some(out) = child.stdout.take() else {
            stop(&mut child);
            return Err(Failure::Unreachable);
        };
        // The status the program prints after the body is no part of the
        // bound, so the bound is that many bytes wider.
        let cap = max_bytes.saturating_add(STATUS_BYTES as u64);
        let limit = cap.saturating_add(1);
        let mut body = Vec::new();
        if out.take(limit).read_to_end(&mut body).is_err() {
            stop(&mut child);
            return Err(Failure::Unreachable);
        }
        if body.len() as u64 > cap {
            stop(&mut child);
            return Err(Failure::TooLarge);
        }
        match child.wait() {
            Ok(status) if status.success() => split_status(body),
            Ok(status) => Err(Failure::from_exit(status.code())),
            Err(_) => Err(Failure::Unreachable),
        }
    }
}

/// The body, taken from what the program wrote when it succeeded: the body
/// and then the three digits of the status. A status that is a success (2xx)
/// gives the body. Any other, a redirect among them, is an error status; a
/// report that is missing or is not three digits is no usable answer.
fn split_status(mut written: Vec<u8>) -> Result<Vec<u8>, Failure> {
    let Some(at) = written.len().checked_sub(STATUS_BYTES) else {
        return Err(Failure::Unreachable);
    };
    let status = written.split_off(at);
    match status.as_slice() {
        [b'2', b'0'..=b'9', b'0'..=b'9'] => Ok(written),
        [b'1' | b'3'..=b'5', b'0'..=b'9', b'0'..=b'9'] => Err(Failure::HttpError),
        _ => Err(Failure::Unreachable),
    }
}

/// Stops a transfer that is not read to its end, and waits for it so that no
/// process is left behind. Both can only fail when it is gone already.
fn stop(child: &mut Child) {
    let _ = child.kill();
    let _ = child.wait();
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::config::SourceUrl;
    use crate::engine::signals::serial;
    use crate::test_dirs::scratch;
    use std::fs::{self, Permissions};
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;
    use tempfile::TempDir;

    const SOURCE: &str = "https://example.test/catalog/v1/";

    /// A fake program in its own folder. Each call logs its arguments, its
    /// whole environment and its standard input, then runs `body`.
    struct Fake {
        dir: TempDir,
    }

    impl Fake {
        fn new(body: &str) -> Self {
            let dir = scratch("catalog-curl-");
            let script = format!(
                "#!/bin/sh\n\
                 {{\n\
                 for a in \"$@\"; do printf 'arg %s\\n' \"$a\"; done\n\
                 tr '\\0' '\\n' < /proc/$$/environ | while read -r l; do printf 'env %s\\n' \"$l\"; done\n\
                 while IFS= read -r l; do printf 'stdin %s\\n' \"$l\"; done\n\
                 }} > '{top}/log'\n\
                 {body}\n",
                top = dir.path().display(),
            );
            let program = dir.path().join("curl");
            fs::write(&program, script).unwrap();
            fs::set_permissions(&program, Permissions::from_mode(0o755)).unwrap();
            Self { dir }
        }

        fn curl(&self) -> Curl {
            Curl::with_program(&self.dir.path().join("curl"))
        }

        /// The lines of the log with `key`, the key taken off.
        fn lines(&self, key: &str) -> Vec<String> {
            let log = fs::read_to_string(self.dir.path().join("log")).unwrap_or_default();
            log.lines()
                .filter_map(|line| line.strip_prefix(&format!("{key} ")))
                .map(str::to_string)
                .collect()
        }
    }

    fn config() -> CatalogConfig {
        CatalogConfig {
            source: SourceUrl::parse(SOURCE).unwrap(),
            ..CatalogConfig::default()
        }
    }

    fn proxied() -> CatalogConfig {
        CatalogConfig {
            proxy: Some(ProxyUrl::parse("http://proxy.example.test:3128/").unwrap()),
            ..config()
        }
    }

    // The argument list is exact: `-q` first, https only, no redirect, the
    // bounds, no proxy, the URL last. The environment is the two variables.
    #[test]
    fn test_argv_and_environment_are_exact() {
        let _serial = serial();
        let fake = Fake::new("printf 'hello200'");
        let body = fake.curl().get(&config(), &Part::Latest, 32).unwrap();
        assert_eq!(body, b"hello");
        assert_eq!(
            fake.lines("arg"),
            [
                "-q",
                "--proto",
                "=https",
                "--max-redirs",
                "0",
                "--fail",
                "--globoff",
                "--silent",
                "--show-error",
                "--write-out",
                "%{http_code}",
                "--max-filesize",
                "32",
                "--connect-timeout",
                "20",
                "--max-time",
                "60",
                "--noproxy",
                "*",
                "https://example.test/catalog/v1/latest",
            ]
        );
        let mut env = fake.lines("env");
        env.sort();
        assert_eq!(env, ["LC_ALL=C", "PATH=/usr/bin"]);
        assert!(fake.lines("stdin").is_empty());
        assert_eq!(
            argv("https://example.test/catalog/v1/latest", 32, false),
            fake.lines("arg")
        );
    }

    // A proxy goes in a configuration on the standard input, never in the
    // argument list; the list then has no `--noproxy`.
    #[test]
    fn test_a_proxy_is_read_on_the_standard_input_never_in_the_arguments() {
        let _serial = serial();
        let fake = Fake::new("printf 'x200'");
        fake.curl()
            .get(&proxied(), &Part::Index(1_790_000_000), 64)
            .unwrap();
        let args = fake.lines("arg");
        assert_eq!(args[args.len() - 3..args.len() - 1], ["-K", "-"]);
        assert_eq!(
            args.last().map(String::as_str),
            Some("https://example.test/catalog/v1/index/1790000000.json")
        );
        assert!(!args.iter().any(|arg| arg == "--noproxy" || arg == "*"));
        assert!(args.iter().all(|arg| !arg.contains("proxy.example.test")));
        assert_eq!(
            fake.lines("stdin"),
            ["proxy = \"http://proxy.example.test:3128/\""]
        );
        let mut env = fake.lines("env");
        env.sort();
        assert_eq!(env, ["LC_ALL=C", "PATH=/usr/bin"]);
        assert_eq!(argv("https://x/", 1, true)[17..], ["-K", "-", "https://x/"]);
    }

    // The URL is the source and a relative part built from a number or a
    // digest.
    #[test]
    fn test_the_url_is_the_source_and_a_validated_part() {
        let _serial = serial();
        let digest = Digest::of(b"object");
        for (part, tail) in [
            (Part::Latest, "latest".to_string()),
            (
                Part::Index(1_790_000_000),
                "index/1790000000.json".to_string(),
            ),
            (
                Part::Signature(1_790_000_000),
                "index/1790000000.json.sig".to_string(),
            ),
            (Part::Object(&digest), format!("objects/{digest}")),
        ] {
            assert_eq!(part.relative(), tail);
            let fake = Fake::new("printf 'x200'");
            fake.curl().get(&config(), &part, 8).unwrap();
            let args = fake.lines("arg");
            assert_eq!(
                args.last().unwrap(),
                &format!("https://example.test/catalog/v1/{tail}")
            );
        }
    }

    // The engine reads the answer itself: exactly the cap is fine, one byte
    // more is `TooLarge`, and an answer with no end is cut at the first byte
    // over (the test would never return otherwise).
    #[test]
    fn test_the_cap_kills_the_program_at_the_first_byte_over() {
        let _serial = serial();
        let exact = Fake::new("head -c 100 /dev/zero; printf 200");
        let body = exact.curl().get(&config(), &Part::Latest, 100).unwrap();
        assert_eq!(body.len(), 100);
        let over = Fake::new("head -c 101 /dev/zero; printf 200");
        assert_eq!(
            over.curl().get(&config(), &Part::Latest, 100),
            Err(Failure::TooLarge)
        );
        let endless = Fake::new("exec /usr/bin/yes");
        assert_eq!(
            endless.curl().get(&config(), &Part::Latest, 1000),
            Err(Failure::TooLarge)
        );
    }

    // Each exit code is one word of the closed list: 22 and 63 have their
    // own, every other code is `Unreachable`, a signal too.
    #[test]
    fn test_each_exit_code_maps_to_its_word() {
        let _serial = serial();
        let cases = [
            (22, Failure::HttpError),
            (63, Failure::TooLarge),
            (6, Failure::Unreachable),
            (7, Failure::Unreachable),
            (28, Failure::Unreachable),
            (35, Failure::Unreachable),
            (51, Failure::Unreachable),
            (58, Failure::Unreachable),
            (60, Failure::Unreachable),
            (47, Failure::Unreachable),
            (56, Failure::Unreachable),
            (1, Failure::Unreachable),
            (2, Failure::Unreachable),
            (23, Failure::Unreachable),
            (64, Failure::Unreachable),
        ];
        for (code, word) in cases {
            let fake = Fake::new(&format!("printf 'partial'; exit {code}"));
            let got = fake.curl().get(&config(), &Part::Latest, 100);
            assert_eq!(got, Err(word), "exit {code}");
            assert_eq!(Failure::from_exit(Some(code)), word, "exit {code}");
        }
        assert_eq!(Failure::from_exit(None), Failure::Unreachable);
        let killed = Fake::new("kill -9 $$");
        assert_eq!(
            killed.curl().get(&config(), &Part::Latest, 100),
            Err(Failure::Unreachable)
        );
    }

    // The program does not call a redirect an error, so the status it prints
    // after the body decides: only 2xx gives the body, any other status is an
    // error status, and a report that is not three digits is no answer.
    #[test]
    fn test_a_status_that_is_not_a_success_is_a_failure() {
        let _serial = serial();
        let get = |body: &str| Fake::new(body).curl().get(&config(), &Part::Latest, 100);
        assert_eq!(get("printf 'ok200'"), Ok(b"ok".to_vec()));
        assert_eq!(get("printf 204"), Ok(Vec::new()));
        for status in ["301", "302", "307", "308", "404", "503"] {
            let got = get(&format!("printf 'moved{status}'"));
            assert_eq!(got, Err(Failure::HttpError), "{status}");
        }
        assert_eq!(get("printf 'moved'"), Err(Failure::Unreachable));
        assert_eq!(get("printf 'ok20'"), Err(Failure::Unreachable));
        assert_eq!(get("printf '2'"), Err(Failure::Unreachable));
        assert_eq!(get("printf 000"), Err(Failure::Unreachable));
        assert_eq!(get(":"), Err(Failure::Unreachable));
    }

    // A program that is not there is its own failure, not a network one.
    #[test]
    fn test_a_missing_program_is_not_started() {
        let curl = Curl::with_program(Path::new("/nonexistent/curl"));
        assert_eq!(
            curl.get(&config(), &Part::Latest, 10),
            Err(Failure::NotStarted)
        );
    }

    // The program is started by its fixed path from one place; the
    // constructor that takes another path is for tests only; nothing here
    // reads the environment.
    #[test]
    fn test_curl_by_fixed_path_only() {
        let source = include_str!("curl.rs");
        let code = source.split("\n#[cfg(test)]\nmod tests {").next().unwrap();
        assert!(code.contains("pub const CURL: &str = \"/usr/bin/curl\";"));
        assert!(code.contains("program: PathBuf::from(CURL),"));
        assert_eq!(code.matches("Command::new(").count(), 1);
        assert!(code.contains("Command::new(&self.program)"));
        assert!(code.contains(".env_clear()"));
        assert!(code.contains("const CURL_ENV: [(&str, &str); 2] = "));
        assert!(!code.contains("env::var"));
        let test_only = code.find("pub(crate) fn with_program(").unwrap();
        assert!(code[..test_only].trim_end().ends_with("#[cfg(test)]"));
        assert_eq!(code.matches("with_program").count(), 1);
    }
}
