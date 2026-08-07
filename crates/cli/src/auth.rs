//! `everasync auth` — mint the credentials `[auth]` consumes.
//!
//! Two subcommands, one per bundled provider:
//! - `auth token` mints a bearer token for the `token` provider (machines:
//!   CI jobs, probes, anyone with `curl`).
//! - `auth hash` turns a password into an Argon2id entry for the `local`
//!   provider (people: the dashboard login form).
//!
//! Both print the *entry* on stdout and every word of explanation on stderr,
//! so `everasync auth token --user ci --role operator > entry.txt` captures
//! exactly the line the operator has to paste — and nothing else.
//!
//! Neither command talks to a server or writes a file. A secret exists here
//! for one instant, in one terminal; where it goes next is the operator's
//! decision, which is why the "store this now" note is not optional.

use anyhow::{anyhow, bail, Context};
use clap::Subcommand;
use std::io::{IsTerminal, Stdin, Write};
use std::str::FromStr;
use subtle::ConstantTimeEq;

use ever_async_core::Role;

/// The three role names, as clap should validate them. Kept as a literal list
/// rather than derived from [`Role`] so `--help` prints them in tier order.
const ROLE_VALUES: [&str; 3] = ["viewer", "operator", "board"];

#[derive(Subcommand)]
pub enum AuthCommand {
    /// Mint an API token and print its `EVERASYNC_API_TOKENS` entry.
    Token {
        /// Principal id the token authenticates as ("ci", "alice").
        #[arg(long)]
        user: String,
        /// Permission tier. Ordinal: viewer < operator < board.
        #[arg(long, value_parser = ROLE_VALUES)]
        role: String,
        /// Workspace ids this token may act on — repeat the flag or separate
        /// with commas. Omit it entirely for every workspace.
        #[arg(long, value_delimiter = ',', value_name = "ID")]
        workspace: Vec<String>,
    },
    /// Hash a password and print its `EVERASYNC_USERS` entry.
    ///
    /// Prompts twice without echoing. When stdin is not a terminal the
    /// password is read as one line and not confirmed.
    Hash {
        /// The email the user types into the dashboard login form.
        #[arg(long)]
        user: String,
        /// Permission tier. Ordinal: viewer < operator < board.
        #[arg(long, value_parser = ROLE_VALUES)]
        role: String,
    },
}

pub fn run(command: AuthCommand) -> anyhow::Result<()> {
    match command {
        AuthCommand::Token {
            user,
            role,
            workspace,
        } => token(&user, &role, &workspace),
        AuthCommand::Hash { user, role } => hash(&user, &role),
    }
}

/// Mint a token and print the `user:role:secret[:workspaces]` entry.
fn token(user: &str, role: &str, workspaces: &[String]) -> anyhow::Result<()> {
    require_feature(
        cfg!(feature = "auth-token"),
        "auth-token",
        "everasync auth token",
    )?;

    // `:` separates entry fields and `|` separates workspace ids, so a value
    // containing either would silently produce a different entry than the one
    // that was asked for. Refuse instead.
    let user = field(user, "--user", &[':'])?;
    let role = parse_role(role)?;
    let mut scopes = Vec::with_capacity(workspaces.len());
    for workspace in workspaces {
        scopes.push(field(workspace, "--workspace", &[':', '|'])?);
    }

    let secret = generate_token()?;
    let mut entry = format!("{user}:{}:{secret}", role.wire_str());
    if !scopes.is_empty() {
        entry.push(':');
        entry.push_str(&scopes.join("|"));
    }

    let scope_note = if scopes.is_empty() {
        "every workspace".to_string()
    } else {
        scopes.join(", ")
    };
    eprintln!(
        "Minted an API token for `{user}` with role `{}`, scoped to {scope_note}.",
        role.wire_str()
    );
    eprintln!();
    eprintln!("Add the line below to the list named by `tokens_env` in [auth.providers.token]");
    eprintln!("— EVERASYNC_API_TOKENS in the shipped template. Entries are separated by commas");
    eprintln!("or whitespace, so an existing list grows like:");
    eprintln!();
    eprintln!("  EVERASYNC_API_TOKENS=\"<entries you already have>,<the entry below>\"");
    eprintln!();

    println!("{entry}");

    eprintln!();
    eprintln!("Callers present the secret from that entry as:");
    eprintln!("  Authorization: Bearer <secret>");
    eprintln!();
    eprintln!("! Store this now — it is not recoverable. Ever Async keeps no copy: the secret");
    eprintln!("  exists only in this output and in the environment variable you paste it into.");
    eprintln!("  If you lose it, mint another and drop this entry. If it leaks, whoever holds");
    eprintln!("  it has `{}` access until you do.", role.wire_str());
    Ok(())
}

/// Prompt for a password, hash it, and print the `email:role:phc` entry.
fn hash(user: &str, role: &str) -> anyhow::Result<()> {
    require_feature(
        cfg!(feature = "auth-local"),
        "auth-local",
        "everasync auth hash",
    )?;

    // The provider splits on the first two colons, so an email containing one
    // would move part of itself into the role field.
    let user = field(user, "--user", &[':'])?;
    let role = parse_role(role)?;

    let password = read_password()?;
    eprintln!("Hashing with Argon2id — deliberately slow, this takes a moment…");
    let phc = hash_password(&password)?;

    eprintln!();
    eprintln!("Add the line below to the list named by `users_env` in [auth.providers.local]");
    eprintln!("— EVERASYNC_USERS in the shipped template. Entries are separated by commas or");
    eprintln!("newlines (the hash's own `m=…,t=…,p=…` commas are handled).");
    eprintln!();

    println!("{user}:{}:{phc}", role.wire_str());

    eprintln!();
    eprintln!("The hash is what you store; the password itself was written nowhere, not even");
    eprintln!("to this terminal. A forgotten password therefore means minting a new entry,");
    eprintln!("never recovering the old one.");
    Ok(())
}

/// Mint a token, when the `auth-token` provider is compiled in.
#[cfg(feature = "auth-token")]
fn generate_token() -> anyhow::Result<String> {
    Ok(ever_async_auth_token::generate_token())
}

/// Unreachable: [`token`] refuses before it gets here. Present so the command
/// still *compiles* without the feature, and fails with a sentence about the
/// missing feature rather than not existing at all.
#[cfg(not(feature = "auth-token"))]
fn generate_token() -> anyhow::Result<String> {
    Err(missing_feature("auth-token", "everasync auth token"))
}

/// Hash a password, when the `auth-local` provider is compiled in.
#[cfg(feature = "auth-local")]
fn hash_password(password: &str) -> anyhow::Result<String> {
    // The provider's error never contains the password — see its own tests —
    // so it is safe to surface verbatim.
    ever_async_auth_local::hash_password(password).map_err(|e| anyhow!("{e}"))
}

/// Unreachable counterpart to the above; see [`generate_token`].
#[cfg(not(feature = "auth-local"))]
fn hash_password(_password: &str) -> anyhow::Result<String> {
    Err(missing_feature("auth-local", "everasync auth hash"))
}

/// Stop before doing any work when the backing provider was compiled out.
fn require_feature(present: bool, feature: &str, command: &str) -> anyhow::Result<()> {
    if present {
        Ok(())
    } else {
        Err(missing_feature(feature, command))
    }
}

fn missing_feature(feature: &str, command: &str) -> anyhow::Error {
    anyhow!(
        "`{command}` needs the `{feature}` feature, and this binary was built without it. \
         Rebuild with `cargo build -p ever-async-cli --features {feature}` (it is in the \
         default set, so this only happens after an explicit --no-default-features build)."
    )
}

/// Validate one entry field: non-empty after trimming, and free of the
/// characters that would re-cut the entry into different fields.
fn field(value: &str, flag: &str, forbidden: &[char]) -> anyhow::Result<String> {
    let value = value.trim();
    if value.is_empty() {
        bail!("{flag} must not be empty");
    }
    if let Some(bad) = forbidden.iter().find(|c| value.contains(**c)) {
        bail!("{flag} must not contain `{bad}` — it separates fields in the entry format");
    }
    Ok(value.to_string())
}

/// Parse a role clap has already restricted to [`ROLE_VALUES`].
fn parse_role(role: &str) -> anyhow::Result<Role> {
    Role::from_str(role).map_err(|e| anyhow!("{e}"))
}

/// Read a password from the terminal, twice, without echoing it.
///
/// When stdin is not a terminal — a pipe, a heredoc, a CI step — there is
/// nobody to confirm and no echo to suppress, so exactly one line is read.
fn read_password() -> anyhow::Result<String> {
    let stdin = std::io::stdin();

    if !stdin.is_terminal() {
        let password = read_line(&stdin)?;
        if password.is_empty() {
            bail!("stdin held no password (expected the password on a single line)");
        }
        return Ok(password);
    }

    let echo = EchoOff::engage();
    if !echo.suppressed() {
        eprintln!(
            "warning: this terminal would not let echo be turned off — what you type WILL be \
             visible on screen and may reach your shell's scrollback."
        );
    }
    let first = prompt(&stdin, "Password: ", echo.suppressed())?;
    let second = prompt(&stdin, "Confirm password: ", echo.suppressed())?;
    // Restore the terminal before anything can return early below.
    drop(echo);

    if !ct_eq(&first, &second) {
        bail!("the two passwords do not match — nothing was hashed or printed");
    }
    Ok(first)
}

/// Write a prompt to stderr and read one line from stdin. With echo off the
/// user's own Return never reaches the screen, so the newline is written here.
fn prompt(stdin: &Stdin, label: &str, echo_suppressed: bool) -> anyhow::Result<String> {
    let mut err = std::io::stderr();
    write!(err, "{label}").context("writing the password prompt")?;
    err.flush().context("flushing the password prompt")?;
    let line = read_line(stdin)?;
    if echo_suppressed {
        eprintln!();
    }
    Ok(line)
}

/// One line from stdin, without its line ending. Interior whitespace — a
/// leading or trailing space in a passphrase — is deliberately preserved.
fn read_line(stdin: &Stdin) -> anyhow::Result<String> {
    let mut line = String::new();
    let read = stdin
        .read_line(&mut line)
        .context("reading the password from stdin")?;
    if read == 0 {
        bail!("stdin closed before a password was entered");
    }
    Ok(line.trim_end_matches(['\r', '\n']).to_string())
}

/// Constant-time string equality.
///
/// Both sides are secrets the same person just typed into the same process, so
/// nothing measurable is at stake here — but "a secret is never compared with
/// `==`" is a rule worth keeping unconditional, because the exceptions are how
/// the habit erodes.
fn ct_eq(a: &str, b: &str) -> bool {
    a.len() == b.len() && bool::from(a.as_bytes().ct_eq(b.as_bytes()))
}

/// Terminal echo, suppressed for as long as this value is alive.
///
/// Restoring happens in `Drop`, so an error — or a panic — between the two
/// prompts cannot leave the operator with a terminal that has stopped showing
/// what they type.
struct EchoOff(Option<platform::EchoState>);

impl EchoOff {
    fn engage() -> Self {
        Self(platform::disable_echo())
    }

    /// Whether echo really is off. `false` means the platform refused, and the
    /// caller must say so out loud rather than pretend the input is hidden.
    fn suppressed(&self) -> bool {
        self.0.is_some()
    }
}

impl Drop for EchoOff {
    fn drop(&mut self) {
        if let Some(state) = self.0.take() {
            platform::restore_echo(state);
        }
    }
}

/// Turning terminal echo off is the one thing here that needs the OS.
///
/// Doing it without a dependency keeps `everasync` a single static binary with
/// no C toolchain in its build — the same reason the auth providers use
/// pure-Rust Argon2. Both implementations degrade to "echo stays on, and we
/// say so" rather than failing the command.
#[cfg(windows)]
mod platform {
    use std::ffi::c_void;

    /// `STD_INPUT_HANDLE` — `(DWORD)-10`.
    const STD_INPUT_HANDLE: u32 = 0xFFFF_FFF6;
    /// `ENABLE_ECHO_INPUT`.
    const ECHO: u32 = 0x0004;

    /// The console mode to put back.
    pub type EchoState = u32;

    extern "system" {
        fn GetStdHandle(which: u32) -> *mut c_void;
        fn GetConsoleMode(handle: *mut c_void, mode: *mut u32) -> i32;
        fn SetConsoleMode(handle: *mut c_void, mode: u32) -> i32;
    }

    /// The console input handle, or `None` when stdin is not a console.
    fn console() -> Option<*mut c_void> {
        // SAFETY: `GetStdHandle` takes an integer and returns a handle; it
        // touches none of our memory.
        let handle = unsafe { GetStdHandle(STD_INPUT_HANDLE) };
        // `INVALID_HANDLE_VALUE` is -1, and a process with no console gets null.
        if handle.is_null() || handle as isize == -1 {
            None
        } else {
            Some(handle)
        }
    }

    pub fn disable_echo() -> Option<EchoState> {
        let handle = console()?;
        let mut mode: u32 = 0;
        // SAFETY: `handle` came from `GetStdHandle`, and `mode` is a live local
        // the call writes exactly one u32 into.
        if unsafe { GetConsoleMode(handle, &mut mode) } == 0 {
            return None;
        }
        // SAFETY: same handle; the mode is the one just read, minus one flag.
        if unsafe { SetConsoleMode(handle, mode & !ECHO) } == 0 {
            return None;
        }
        Some(mode)
    }

    pub fn restore_echo(previous: EchoState) {
        if let Some(handle) = console() {
            // SAFETY: same handle, and `previous` is the mode this process read
            // from it moments ago.
            unsafe { SetConsoleMode(handle, previous) };
        }
    }
}

#[cfg(unix)]
mod platform {
    use std::process::{Command, Stdio};

    /// Nothing to carry: `stty echo` restores the flag by name.
    pub type EchoState = ();

    pub fn disable_echo() -> Option<EchoState> {
        stty("-echo").then_some(())
    }

    pub fn restore_echo(_previous: EchoState) {
        stty("echo");
    }

    /// Ask the terminal driver to flip the echo flag on our own stdin.
    fn stty(flag: &str) -> bool {
        Command::new("stty")
            .arg(flag)
            .stdin(Stdio::inherit())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|status| status.success())
            .unwrap_or(false)
    }
}

/// Any other target: echo cannot be suppressed, and the caller says so.
#[cfg(not(any(windows, unix)))]
mod platform {
    pub type EchoState = ();

    pub fn disable_echo() -> Option<EchoState> {
        None
    }

    pub fn restore_echo(_previous: EchoState) {}
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fields_reject_separators_and_emptiness() {
        assert_eq!(field(" alice ", "--user", &[':']).unwrap(), "alice");
        assert!(field("", "--user", &[':']).is_err());
        assert!(field("   ", "--user", &[':']).is_err());

        let err = field("a:b", "--user", &[':']).unwrap_err().to_string();
        assert!(err.contains("--user"), "{err}");
        assert!(err.contains('`'), "{err}");

        // `|` is only forbidden where it means something: workspace lists.
        assert!(field("T1|T2", "--workspace", &[':', '|']).is_err());
        assert!(field("a|b", "--user", &[':']).is_ok());
    }

    #[test]
    fn roles_parse_in_tier_order() {
        let parsed: Vec<Role> = ROLE_VALUES
            .iter()
            .map(|r| parse_role(r).expect("clap-validated role"))
            .collect();
        assert_eq!(parsed, vec![Role::Viewer, Role::Operator, Role::Board]);
        assert!(parsed.windows(2).all(|w| w[0] < w[1]), "not ascending");
        assert!(parse_role("admin").is_err());
    }

    #[test]
    fn constant_time_equality_matches_ordinary_equality() {
        assert!(ct_eq("hunter2 hunter2", "hunter2 hunter2"));
        assert!(!ct_eq("hunter2 hunter2", "hunter2 hunter3"));
        assert!(!ct_eq("short", "shorter"));
        assert!(ct_eq("", ""));
    }

    #[test]
    fn the_missing_feature_error_names_the_feature_and_the_command() {
        let err = missing_feature("auth-local", "everasync auth hash").to_string();
        assert!(err.contains("auth-local"), "{err}");
        assert!(err.contains("everasync auth hash"), "{err}");
        assert!(require_feature(true, "auth-local", "everasync auth hash").is_ok());
        assert!(require_feature(false, "auth-local", "everasync auth hash").is_err());
    }
}
