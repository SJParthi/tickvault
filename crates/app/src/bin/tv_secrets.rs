//! `tv_secrets`: the parameters the app reads from the AWS parameter store.
//!
//! ```text
//! cargo run -p tickvault-app --bin tv_secrets -- seed --env prod             asks for each value, writes it
//! cargo run -p tickvault-app --bin tv_secrets -- seed --env prod --dry-run   asks, writes nothing
//! cargo run -p tickvault-app --bin tv_secrets -- seed --env prod --from-env  takes the TV_* variables
//! cargo run -p tickvault-app --bin tv_secrets -- provision                   creates the missing QuestDB login
//! cargo run -p tickvault-app --bin tv_secrets -- verify                      only reads: which are missing
//! ```
//!
//! Without `--env` the environment is `ENVIRONMENT`, else `dev`. It replaces
//! three shell scripts (2026-12-24, rust-only lock). It writes to the REAL
//! parameter store of the account you are logged in to. A value is never
//! printed, only its path.
//!
//! It never writes the access token (its own minter does) nor anything under
//! `groww/`. Exit 0 when all is well, 1 when a parameter could not be written,
//! read or found, 2 on a wrong command line. Honest limit: Ctrl-C at a hidden
//! prompt leaves the terminal without echo; `reset` brings it back.
#![cfg_attr(not(test), deny(unsafe_code))]
#![cfg_attr(not(test), deny(clippy::unwrap_used))]
#![cfg_attr(not(test), deny(clippy::expect_used))]
#![deny(clippy::print_stdout, clippy::print_stderr, clippy::dbg_macro)]
#![deny(unused_must_use)]

use std::io::{BufRead as _, Write as _};

use aws_sdk_ssm::error::ProvideErrorMetadata as _;
use aws_sdk_ssm::types::ParameterType;
use secrecy::{ExposeSecret as _, SecretString};

const USAGE: &str = "usage: tv_secrets <seed|provision|verify> \
                     [--env dev|sandbox|staging|prod] [--dry-run] [--from-env]";

/// One parameter: its name below `/tickvault/<env>/`, the variable
/// `--from-env` reads, whether it is stored encrypted, and what to type.
struct Param {
    name: &'static str,
    var: &'static str,
    encrypted: bool,
    what: &'static str,
}

const fn secret(name: &'static str, var: &'static str, what: &'static str) -> Param {
    Param {
        name,
        var,
        encrypted: true,
        what,
    }
}

const fn plain(name: &'static str, var: &'static str, what: &'static str) -> Param {
    Param {
        name,
        var,
        encrypted: false,
        what,
    }
}

const PG_USER: &str = "questdb/pg-user";
const PG_PASS: &str = "questdb/pg-password";

/// The app does not start fully without these.
static REQUIRED: [Param; 9] = [
    secret("dhan/client-id", "TV_DHAN_CLIENT_ID", "Dhan client ID"),
    secret("dhan/client-secret", "TV_DHAN_CLIENT_SECRET", "Dhan PIN"),
    secret(
        "dhan/totp-secret",
        "TV_DHAN_TOTP_SECRET",
        "Dhan TOTP secret (base32)",
    ),
    secret(PG_USER, "TV_QUESTDB_PG_USER", "QuestDB user (admin)"),
    secret(PG_PASS, "TV_QUESTDB_PG_PASSWORD", "QuestDB password"),
    secret(
        "telegram/bot-token",
        "TV_TELEGRAM_BOT_TOKEN",
        "Telegram bot token",
    ),
    secret(
        "telegram/chat-id",
        "TV_TELEGRAM_CHAT_ID",
        "Telegram chat ID",
    ),
    secret("api/bearer-token", "TV_API_BEARER_TOKEN", "API token"),
    plain(
        "network/static-ip",
        "TV_NETWORK_STATIC_IP",
        "the box's fixed IP",
    ),
];

/// Asked for in the sandbox only.
static SANDBOX_ONLY: [Param; 2] = [
    secret(
        "dhan/sandbox-client-id",
        "TV_DHAN_SANDBOX_CLIENT_ID",
        "Dhan sandbox client ID",
    ),
    secret(
        "dhan/sandbox-token",
        "TV_DHAN_SANDBOX_TOKEN",
        "Dhan sandbox token",
    ),
];

/// May be left empty in every environment.
static PHONE: Param = plain(
    "sns/phone-number",
    "TV_SNS_PHONE_NUMBER",
    "phone for SMS alarms (+91...)",
);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    Seed,
    Provision,
    Verify,
}

#[derive(Debug, PartialEq, Eq)]
struct Command {
    mode: Mode,
    environment: String,
    dry_run: bool,
    from_env: bool,
}

/// Reads the command line. Anything unknown is refused, so a mistyped
/// `prod` never quietly writes `dev`.
fn parse(args: &[String], default_environment: Option<String>) -> Result<Command, String> {
    let mut args = args.iter().map(String::as_str);
    let mode = match args.next() {
        Some("seed") => Mode::Seed,
        Some("provision") => Mode::Provision,
        Some("verify") => Mode::Verify,
        _ => return Err(USAGE.to_owned()),
    };
    let mut environment = default_environment
        .filter(|e| !e.trim().is_empty())
        .unwrap_or_else(|| "dev".to_owned());
    let (mut dry_run, mut from_env) = (false, false);
    while let Some(arg) = args.next() {
        match arg {
            "--env" => environment = args.next().unwrap_or_default().to_owned(),
            "--dry-run" if mode == Mode::Seed => dry_run = true,
            "--from-env" if mode == Mode::Seed => from_env = true,
            other => return Err(format!("not understood: {other}\n{USAGE}")),
        }
    }
    if !["dev", "sandbox", "staging", "prod"].contains(&environment.as_str()) {
        return Err(format!("not an environment: {environment:?}\n{USAGE}"));
    }
    Ok(Command {
        mode,
        environment,
        dry_run,
        from_env,
    })
}

fn path_of(environment: &str, name: &str) -> String {
    format!("/tickvault/{environment}/{name}")
}

/// The parameter store, so the three modes can be tested without AWS.
trait Store {
    /// Whether the parameter is there and can be read.
    async fn exists(&self, path: &str) -> Result<bool, String>;
    async fn put(
        &self,
        path: &str,
        value: &SecretString,
        encrypted: bool,
        overwrite: bool,
    ) -> Result<(), String>;
}

struct Aws(aws_sdk_ssm::Client);

impl Store for Aws {
    async fn exists(&self, path: &str) -> Result<bool, String> {
        let asked = self.0.get_parameter().name(path).with_decryption(true);
        match asked.send().await {
            Ok(_) => Ok(true),
            Err(err)
                if err
                    .as_service_error()
                    .is_some_and(|e| e.is_parameter_not_found()) =>
            {
                Ok(false)
            }
            Err(err) => Err(aws_reason(err.code())),
        }
    }

    async fn put(
        &self,
        path: &str,
        value: &SecretString,
        encrypted: bool,
        overwrite: bool,
    ) -> Result<(), String> {
        self.0
            .put_parameter()
            .name(path)
            .value(value.expose_secret())
            .r#type(if encrypted {
                ParameterType::SecureString
            } else {
                ParameterType::String
            })
            .overwrite(overwrite)
            .send()
            .await
            .map(drop)
            .map_err(|err| aws_reason(err.code()))
    }
}

/// Only AWS's error code: its message can quote the value it was given.
fn aws_reason(code: Option<&str>) -> String {
    code.map_or_else(
        || "AWS did not answer; are you logged in?".to_owned(),
        str::to_owned,
    )
}

/// Asks for and writes every parameter. Returns how many required ones were
/// not written.
async fn seed(
    store: &impl Store,
    command: &Command,
    mut value_of: impl FnMut(&Param, &str) -> Result<String, String>,
    out: &mut impl std::io::Write,
) -> std::io::Result<usize> {
    let mut failures = 0;
    let sandbox: &[Param] = if command.environment == "sandbox" {
        &SANDBOX_ONLY
    } else {
        &[]
    };
    let all = REQUIRED
        .iter()
        .map(|p| (p, true))
        .chain(sandbox.iter().map(|p| (p, false)))
        .chain(std::iter::once((&PHONE, false)));
    for (param, required) in all {
        let path = path_of(&command.environment, param.name);
        let value = match value_of(param, &path) {
            Ok(value) => value,
            Err(why) => {
                writeln!(out, "FAILED {path}: {why}")?;
                failures += usize::from(required);
                continue;
            }
        };
        if value.is_empty() {
            // Typed nothing: skip. From a variable, a required one must be there.
            writeln!(out, "skipped {path}: {} is empty", param.var)?;
            failures += usize::from(required && command.from_env);
            continue;
        }
        if command.dry_run {
            writeln!(out, "would write {path}")?;
            continue;
        }
        let value = SecretString::from(value);
        match store.put(&path, &value, param.encrypted, true).await {
            Ok(()) => writeln!(out, "wrote {path}")?,
            Err(why) => {
                writeln!(out, "FAILED {path}: {why}")?;
                failures += usize::from(required);
            }
        }
    }
    Ok(failures)
}

/// Creates the QuestDB login where it is missing; never replaces one.
/// Returns how many are still not there.
async fn provision(
    store: &impl Store,
    environment: &str,
    password: SecretString,
    out: &mut impl std::io::Write,
) -> std::io::Result<usize> {
    let mut failures = 0;
    let login = [
        (PG_USER, SecretString::from("admin".to_owned())),
        (PG_PASS, password),
    ];
    for (name, value) in login {
        let path = path_of(environment, name);
        let done = match store.exists(&path).await {
            Ok(true) => Ok("exists"),
            Ok(false) => store
                .put(&path, &value, true, false)
                .await
                .map(|()| "created"),
            Err(why) => Err(why),
        };
        match done {
            Ok(word) => writeln!(out, "{word} {path}")?,
            Err(why) => {
                failures += 1;
                writeln!(out, "FAILED {path}: {why}")?;
            }
        }
    }
    Ok(failures)
}

/// Reads every required parameter. Returns how many are missing or unreadable.
async fn verify(
    store: &impl Store,
    environment: &str,
    out: &mut impl std::io::Write,
) -> std::io::Result<usize> {
    let mut failures = 0;
    for param in &REQUIRED {
        let path = path_of(environment, param.name);
        match store.exists(&path).await {
            Ok(true) => writeln!(out, "ok {path}")?,
            Ok(false) => {
                failures += 1;
                writeln!(out, "MISSING {path} ({})", param.what)?;
            }
            Err(why) => {
                failures += 1;
                writeln!(out, "UNREADABLE {path}: {why}")?;
            }
        }
    }
    Ok(failures)
}

/// 32 letters and digits from `random`, safe in a shell, YAML or a URL.
fn random_password(random: &mut impl std::io::Read) -> std::io::Result<String> {
    const LETTERS: &[u8; 62] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789";
    let mut password = String::with_capacity(32);
    let mut byte = [0u8; 1];
    while password.len() < 32 {
        random.read_exact(&mut byte)?;
        // 248 is 4 x 62: higher bytes would favour the first letters.
        if byte[0] < 248 {
            password.push(char::from(LETTERS[usize::from(byte[0]) % LETTERS.len()]));
        }
    }
    Ok(password)
}

/// One typed line; not shown while typing when `hidden`.
fn read_line(hidden: bool) -> std::io::Result<String> {
    use rustix::termios::{LocalModes, OptionalActions, tcgetattr, tcsetattr};
    let stdin = std::io::stdin();
    // `None` when the input is a pipe: nothing is shown then anyway.
    let shown = if hidden { tcgetattr(&stdin).ok() } else { None };
    if let Some(shown) = &shown {
        let mut quiet = shown.clone();
        quiet.local_modes.remove(LocalModes::ECHO);
        tcsetattr(&stdin, OptionalActions::Flush, &quiet)?;
    }
    let mut line = String::new();
    let read = stdin.lock().read_line(&mut line);
    if let Some(shown) = &shown {
        tcsetattr(&stdin, OptionalActions::Now, shown)?;
    }
    read?;
    Ok(line.trim().to_owned())
}

fn ask(param: &Param, path: &str) -> Result<String, String> {
    let prompt = || -> std::io::Result<String> {
        let mut out = std::io::stdout();
        write!(out, "{path} ({}): ", param.what)?;
        out.flush()?;
        let line = read_line(param.encrypted)?;
        if param.encrypted {
            writeln!(out)?;
        }
        Ok(line)
    };
    prompt().map_err(|err| format!("could not read the answer: {err}"))
}

async fn run(command: &Command) -> std::io::Result<usize> {
    let store = Aws(tickvault_core::auth::secret_manager::create_ssm_client_public().await);
    let mut out = std::io::stdout();
    match command.mode {
        Mode::Seed if command.from_env => {
            let from_env = |param: &Param, _: &str| {
                Ok(std::env::var(param.var)
                    .unwrap_or_default()
                    .trim()
                    .to_owned())
            };
            seed(&store, command, from_env, &mut out).await
        }
        Mode::Seed => seed(&store, command, ask, &mut out).await,
        Mode::Provision => {
            let mut random = std::fs::File::open("/dev/urandom")?;
            let fresh = random_password(&mut random)?;
            provision(&store, &command.environment, fresh.into(), &mut out).await
        }
        Mode::Verify => verify(&store, &command.environment, &mut out).await,
    }
}

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let (code, line) = match parse(&args, std::env::var("ENVIRONMENT").ok()) {
        Err(why) => (2, why),
        Ok(command) => match run(&command).await {
            Ok(0) => (0, format!("done for {}", command.environment)),
            Ok(n) => (1, format!("{n} parameter(s) still need you")),
            Err(err) => (1, format!("stopped: {err}")),
        },
    };
    // A closed output must not hide the result: the exit code carries it.
    drop(writeln!(std::io::stderr(), "{line}"));
    std::process::exit(code);
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::Mutex;

    use super::*;

    /// `path -> (value, encrypted)`, refusing the paths in `refuse`.
    #[derive(Default)]
    struct Fake {
        held: Mutex<BTreeMap<String, (String, bool)>>,
        refuse: Vec<String>,
    }

    impl Store for Fake {
        async fn exists(&self, path: &str) -> Result<bool, String> {
            if self.refuse.iter().any(|p| p == path) {
                return Err("AccessDeniedException".to_owned());
            }
            Ok(self.held.lock().unwrap().contains_key(path))
        }

        async fn put(
            &self,
            path: &str,
            value: &SecretString,
            encrypted: bool,
            overwrite: bool,
        ) -> Result<(), String> {
            let mut held = self.held.lock().unwrap();
            if self.refuse.iter().any(|p| p == path) || (!overwrite && held.contains_key(path)) {
                return Err("refused".to_owned());
            }
            held.insert(
                path.to_owned(),
                (value.expose_secret().to_owned(), encrypted),
            );
            Ok(())
        }
    }

    fn command(environment: &str, dry_run: bool, from_env: bool) -> Command {
        Command {
            mode: Mode::Seed,
            environment: environment.to_owned(),
            dry_run,
            from_env,
        }
    }

    fn args(line: &str) -> Vec<String> {
        line.split_whitespace().map(str::to_owned).collect()
    }

    #[test]
    fn test_parse_takes_the_three_modes_and_refuses_the_rest() {
        assert_eq!(
            parse(&args("seed --env prod --dry-run --from-env"), None),
            Ok(command("prod", true, true))
        );
        assert_eq!(
            parse(&args("seed"), Some(" ".to_owned())),
            Ok(command("dev", false, false))
        );
        let verify = parse(&args("verify"), Some("staging".to_owned())).unwrap();
        assert_eq!(
            (verify.mode, verify.environment.as_str()),
            (Mode::Verify, "staging")
        );
        for wrong in [
            "",
            "prod",
            "seed prod",
            "seed --env",
            "seed --env production",
            "verify --dry-run",
            "provision --from-env",
        ] {
            assert!(parse(&args(wrong), None).is_err(), "{wrong}");
        }
    }

    #[tokio::test]
    async fn test_seed_writes_every_parameter_and_never_prints_a_value() {
        let store = Fake::default();
        let mut out = Vec::new();
        let missed = seed(
            &store,
            &command("sandbox", false, false),
            |p, _| Ok(format!("hush-{}", p.var)),
            &mut out,
        )
        .await
        .unwrap();
        assert_eq!(missed, 0);
        let held = store.held.lock().unwrap();
        assert_eq!(held.len(), 12);
        assert_eq!(
            held["/tickvault/sandbox/dhan/client-id"],
            ("hush-TV_DHAN_CLIENT_ID".to_owned(), true)
        );
        assert!(!held["/tickvault/sandbox/network/static-ip"].1);
        assert!(held.keys().all(|p| !p.contains("groww")));
        assert!(held.keys().all(|p| !p.ends_with("access-token")));
        assert!(!String::from_utf8(out).unwrap().contains("hush-"));
    }

    #[tokio::test]
    async fn test_seed_dry_run_empty_answers_and_refusals() {
        let store = Fake::default();
        let mut out = Vec::new();
        let dry = command("prod", true, false);
        let missed = seed(&store, &dry, |_, _| Ok("x".to_owned()), &mut out).await;
        assert_eq!(missed.unwrap(), 0);
        assert!(store.held.lock().unwrap().is_empty(), "a dry run writes");

        // Typed nothing: skipped. From variables: nine required ones missing.
        for (from_env, expected) in [(false, 0), (true, 9)] {
            let empty = command("prod", false, from_env);
            let missed = seed(&store, &empty, |_, _| Ok(String::new()), &mut out).await;
            assert_eq!(missed.unwrap(), expected);
        }
        assert!(store.held.lock().unwrap().is_empty());

        // A refused required one counts, a refused optional one does not.
        let store = Fake {
            refuse: vec![
                "/tickvault/prod/dhan/client-id".to_owned(),
                "/tickvault/prod/sns/phone-number".to_owned(),
            ],
            ..Fake::default()
        };
        let live = command("prod", false, false);
        let missed = seed(&store, &live, |_, _| Ok("x".to_owned()), &mut out).await;
        assert_eq!(missed.unwrap(), 1);
        assert_eq!(store.held.lock().unwrap().len(), 8);
    }

    #[tokio::test]
    async fn test_provision_creates_once_and_never_replaces() {
        let store = Fake::default();
        let mut out = Vec::new();
        for password in ["first", "second"] {
            let missed = provision(&store, "dev", password.to_owned().into(), &mut out).await;
            assert_eq!(missed.unwrap(), 0);
        }
        {
            let held = store.held.lock().unwrap();
            assert_eq!(held.len(), 2);
            assert_eq!(held["/tickvault/dev/questdb/pg-password"].0, "first");
            assert_eq!(held["/tickvault/dev/questdb/pg-user"].0, "admin");
        }
        assert!(!String::from_utf8(out).unwrap().contains("first"));

        // One that cannot be read is not taken for missing.
        let store = Fake {
            refuse: vec!["/tickvault/dev/questdb/pg-password".to_owned()],
            ..Fake::default()
        };
        let missed = provision(&store, "dev", "x".to_owned().into(), &mut Vec::new()).await;
        assert_eq!(missed.unwrap(), 1);
    }

    #[tokio::test]
    async fn test_verify_counts_what_is_missing_or_unreadable() {
        let store = Fake::default();
        let all = command("prod", false, false);
        seed(&store, &all, |_, _| Ok("x".to_owned()), &mut Vec::new())
            .await
            .unwrap();
        assert_eq!(
            verify(&store, "prod", &mut Vec::new()).await.unwrap(),
            0,
            "all there"
        );
        store
            .held
            .lock()
            .unwrap()
            .remove("/tickvault/prod/dhan/totp-secret");
        let store = Fake {
            held: Mutex::new(store.held.into_inner().unwrap()),
            refuse: vec!["/tickvault/prod/api/bearer-token".to_owned()],
        };
        let mut out = Vec::new();
        assert_eq!(verify(&store, "prod", &mut out).await.unwrap(), 2);
        let out = String::from_utf8(out).unwrap();
        assert!(out.contains("MISSING /tickvault/prod/dhan/totp-secret"));
        assert!(out.contains("UNREADABLE /tickvault/prod/api/bearer-token"));
    }

    #[test]
    fn test_random_password_is_32_letters_and_digits_and_skips_biased_bytes() {
        let mut bytes: Vec<u8> = vec![255, 248];
        bytes.extend(0..40u8);
        let password = random_password(&mut bytes.as_slice()).unwrap();
        assert_eq!(password, "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdef");
        assert!(random_password(&mut [1u8; 31].as_slice()).is_err());
    }

    #[test]
    fn test_aws_reason_is_the_code_only() {
        assert_eq!(
            aws_reason(Some("AccessDeniedException")),
            "AccessDeniedException"
        );
        assert!(aws_reason(None).contains("logged in"));
    }
}
