//! Local-user auth provider — Argon2id passwords exchanged for opaque
//! session tokens.
//!
//! This mirrors the only authentication path `ever-co/ever-os` actually runs:
//! a small set of locally-configured users, each with an Argon2id password
//! hash, who trade the password for a session token that every later request
//! presents as a bearer credential.
//!
//! Like every plugin here it is **optional**. With no `[auth]` provider
//! configured the server stays in [`ever_async_core::AuthMode::LocalTrusted`]
//! and nobody has to log in — the right default for a self-hosted deployment
//! on a private network.
//!
//! ## Configuration
//!
//! ```toml
//! [auth]
//! mode = "authenticated"
//! provider = "local"
//!
//! [auth.providers.local]
//! users_env = "EVERASYNC_LOCAL_USERS"   # the users live in the environment
//! session_ttl_secs = 604800             # optional, 7 days, clamped 300..=2592000
//! ```
//!
//! `EVERASYNC_LOCAL_USERS` holds `email:role:argon2-phc-hash` entries separated
//! by commas or newlines. Mint the hash with [`hash_password`] (the CLI exposes
//! it) — never write a plaintext password anywhere:
//!
//! ```text
//! alice@example.com:board:$argon2id$v=19$m=19456,t=2,p=1$c2FsdA$aGFzaA
//! bob@example.com:viewer:$argon2id$v=19$m=19456,t=2,p=1$c2FsdA$aGFzaA
//! ```
//!
//! ## Sessions are per-process
//!
//! The session store is an in-memory map. **A restart logs everyone out, and a
//! second replica does not see the first replica's sessions** — a client that
//! logged in against replica A is simply unauthenticated on replica B.
//!
//! That is acceptable because Ever Async runs a single writer today: storage is
//! SQLite and the nudge scheduler is an in-process timer, so `replicas: 1` is
//! already the documented deployment (see `docs/self-hosting.md`, "Scaling
//! later"). When that changes, sessions move into [`ever_async_core::Storage`]
//! alongside everything else — the trait surface here does not have to.
//!
//! ## What is deliberately not leaked
//!
//! Every failure — unknown user, wrong password, unknown token, expired token —
//! returns one [`AsyncError::Unauthorized`] carrying the same generic message.
//! Which of those it really was goes to a `tracing` log and nowhere else, so a
//! caller cannot enumerate accounts or probe session lifetimes. Secrets are
//! never logged or formatted, not even into an error.

use std::collections::HashMap;
use std::str::FromStr;

use argon2::{
    password_hash::{PasswordHash, PasswordHasher, PasswordVerifier, SaltString},
    Argon2,
};
use chrono::Utc;
use dashmap::DashMap;
use ever_async_core::{
    async_trait, section_int, section_secret, AsyncError, AuthProvider, Credential, IssuedSession,
    PluginInfo, PluginKind, PluginSection, Principal, Result, Role,
};
use rand::{rngs::OsRng, TryRngCore};
use subtle::ConstantTimeEq;

/// Registry id of this provider (`provider = "local"`).
pub const PROVIDER_ID: &str = "local";

/// Prefix every issued session token carries, so a token is recognisable in a
/// bug report without revealing anything.
pub const TOKEN_PREFIX: &str = "evasess_";

/// Shortest password [`hash_password`] will accept. Same floor ever-os uses.
pub const MIN_PASSWORD_LEN: usize = 12;

/// Longest password [`hash_password`] will accept. Bounds the work an
/// unauthenticated caller can ask Argon2 to do.
pub const MAX_PASSWORD_LEN: usize = 128;

/// Session lifetime when the section does not set `session_ttl_secs`: 7 days.
const DEFAULT_SESSION_TTL_SECS: i64 = 604_800;
/// Floor for `session_ttl_secs` (5 minutes).
const MIN_SESSION_TTL_SECS: i64 = 300;
/// Ceiling for `session_ttl_secs` (30 days).
const MAX_SESSION_TTL_SECS: i64 = 2_592_000;

/// Entropy in an issued session token, before hex encoding.
const TOKEN_BYTES: usize = 32;
/// Salt length for [`hash_password`] — `Salt::RECOMMENDED_LENGTH`.
const SALT_BYTES: usize = 16;

/// The one sentence any failed credential produces. Nothing about *why*.
const GENERIC_FAILURE: &str = "invalid credentials";

/// A valid Argon2id PHC string, over a password that was generated randomly
/// and thrown away, used only to spend the same CPU on a login for a user that
/// does not exist as on one for a user that does.
///
/// Its parameters are [`Argon2::default`]'s, which is exactly what
/// [`hash_password`] mints, so the decoy verification costs what a real one
/// costs. `dummy_hash_is_a_valid_phc_string` keeps that honest.
const DUMMY_PHC: &str =
    "$argon2id$v=19$m=19456,t=2,p=1$k3pq2FgKvKXwNV4WvKo+Ug$OR/aWk9SNsZjL9mWsgnGcC3//DnVDTelySc7q9IDAW4";

/// One configured user.
#[derive(Clone)]
struct LocalUser {
    /// The email exactly as configured; becomes [`Principal::user_id`].
    user_id: String,
    role: Role,
    /// Argon2id PHC string. Never logged, never formatted into an error.
    phc: String,
}

/// A live session. Held in memory only — see the module docs.
#[derive(Clone)]
struct Session {
    /// The token, kept alongside the map key so the final accept/reject
    /// comparison can be constant-time.
    token: String,
    principal: Principal,
    /// Unix seconds at which the token stops being valid.
    expires_at: i64,
}

/// [`AuthProvider`] backed by locally-configured users and in-process sessions.
///
/// Build it with [`LocalAuthProvider::from_config`] from an
/// `[auth.providers.local]` section. It supports login, so the dashboard
/// renders a username/password form rather than asking for a token.
pub struct LocalAuthProvider {
    /// Lower-cased email → user. Lower-cased so login is case-insensitive.
    users: HashMap<String, LocalUser>,
    sessions: DashMap<String, Session>,
    session_ttl_secs: i64,
}

// Manual impl: a derived one would print password hashes and live tokens.
impl std::fmt::Debug for LocalAuthProvider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LocalAuthProvider")
            .field("users", &self.users.len())
            .field("sessions", &self.sessions.len())
            .field("session_ttl_secs", &self.session_ttl_secs)
            .finish()
    }
}

impl LocalAuthProvider {
    /// Build a provider from its plugin section.
    ///
    /// Reads the users from the environment variable named by `users_env` and
    /// the optional `session_ttl_secs` (clamped to
    /// `300..=2_592_000`). Fails with [`AsyncError::Config`] when the variable
    /// is unset, holds no users, or holds a malformed entry — identified by
    /// index, never by echoing the hash.
    pub fn from_config(section: &PluginSection) -> Result<Self> {
        let raw = section_secret(section, "users")?;
        let users = parse_users(&raw)?;

        let session_ttl_secs = match section_int(section, "session_ttl_secs") {
            None => DEFAULT_SESSION_TTL_SECS,
            Some(requested) => {
                let clamped = requested.clamp(MIN_SESSION_TTL_SECS, MAX_SESSION_TTL_SECS);
                if clamped != requested {
                    tracing::warn!(
                        requested,
                        applied = clamped,
                        "session_ttl_secs out of range, clamped"
                    );
                }
                clamped
            }
        };

        tracing::info!(
            users = users.len(),
            session_ttl_secs,
            "local auth provider configured"
        );
        Ok(Self {
            users,
            sessions: DashMap::new(),
            session_ttl_secs,
        })
    }

    /// Verify a username/password pair, without minting anything.
    ///
    /// Shared by [`AuthProvider::login`] and the `Basic` arm of
    /// [`AuthProvider::authenticate`]. Splitting it out is deliberate: a
    /// `curl -u` script authenticates on *every* request, and if that path
    /// minted a session each time the store would grow without bound for the
    /// whole TTL. Basic auth therefore verifies and returns the principal
    /// without leaving anything behind.
    fn verify_user(&self, user: &str, password: &str) -> Result<Principal> {
        // Independent of whether the account exists, so it reveals nothing:
        // refuse absurd inputs before handing them to Argon2 at all.
        if password.chars().count() > MAX_PASSWORD_LEN {
            tracing::debug!(reason = "password over maximum length", "login rejected");
            return Err(unauthorized());
        }

        let key = user.trim().to_ascii_lowercase();
        let found = self.users.get(&key);

        // Always run one Argon2 verification, even when the user is unknown —
        // against a decoy hash whose password nobody has. Without this, a
        // missing account returns in microseconds while a real one costs tens
        // of milliseconds, and that gap is a free user-enumeration oracle.
        // ever-os does NOT do this; it returns early on a miss. Do not copy it.
        let phc = found.map_or(DUMMY_PHC, |u| u.phc.as_str());
        let verified = verify_password(phc, password);

        match found {
            // Roles are ordinal, so one role per user is the whole story; an
            // empty `workspaces` list is core's wildcard ("all workspaces").
            Some(entry) if verified => Ok(Principal::new(entry.user_id.clone(), vec![entry.role])),
            Some(_) => {
                tracing::debug!(user = %key, reason = "wrong password", "login rejected");
                Err(unauthorized())
            }
            None => {
                tracing::debug!(user = %key, reason = "unknown user", "login rejected");
                Err(unauthorized())
            }
        }
    }

    /// Resolve a presented session token to its principal.
    fn principal_for_token(&self, presented: &str) -> Result<Principal> {
        // Copy out and drop the guard before any mutation: holding a DashMap
        // reference across a `remove` on the same shard deadlocks.
        let found = self.sessions.get(presented).map(|entry| {
            (
                entry.token.clone(),
                entry.principal.clone(),
                entry.expires_at,
            )
        });

        let Some((stored, principal, expires_at)) = found else {
            tracing::debug!(reason = "unknown session token", "authentication rejected");
            return Err(unauthorized());
        };

        if expires_at <= Utc::now().timestamp() {
            // Lazy eviction: an expired token is dropped the moment anyone
            // tries to use it, so the store does not accumulate dead entries.
            self.sessions.remove(presented);
            tracing::debug!(reason = "expired session token", "authentication rejected");
            return Err(unauthorized());
        }

        // Belt and braces. The map probe above is an ordinary hash lookup, not
        // a constant-time one; a 256-bit random token leaves nothing to guess,
        // but the equality the decision actually rests on is still done in
        // constant time so it cannot be turned into an oracle.
        if !ct_eq(presented, &stored) {
            tracing::debug!(reason = "session token mismatch", "authentication rejected");
            return Err(unauthorized());
        }

        Ok(principal)
    }

    /// Drop every session that has already expired. Cheap, and only run on
    /// login, which is rare compared with token checks.
    fn sweep_expired(&self) {
        let now = Utc::now().timestamp();
        self.sessions.retain(|_, session| session.expires_at > now);
    }
}

#[async_trait]
impl AuthProvider for LocalAuthProvider {
    fn info(&self) -> PluginInfo {
        PluginInfo::new(
            PROVIDER_ID,
            "Local users",
            env!("CARGO_PKG_VERSION"),
            PluginKind::Auth,
        )
    }

    /// Bearer and cookie credentials resolve a session; `Basic` verifies a
    /// username and password directly, so `curl -u user:pass` works for
    /// scripts. Every failure is the same [`AsyncError::Unauthorized`].
    async fn authenticate(&self, credential: &Credential) -> Result<Principal> {
        match credential {
            Credential::Bearer(token) | Credential::Cookie(token) => {
                self.principal_for_token(token)
            }
            Credential::Basic { user, password } => self.verify_user(user, password),
        }
    }

    /// Exchange a password for a session token.
    async fn login(&self, user: &str, password: &str) -> Result<IssuedSession> {
        let principal = self.verify_user(user, password)?;

        let token = mint_token().map_err(|e| {
            // The OS CSPRNG failing is a server fault, not a bad password, but
            // the caller learns nothing either way: no session was issued, so
            // the answer is the same generic refusal and the real cause goes
            // to the log.
            tracing::error!(error = %e, "could not generate a session token");
            unauthorized()
        })?;
        let expires_at = Utc::now().timestamp() + self.session_ttl_secs;

        self.sweep_expired();
        self.sessions.insert(
            token.clone(),
            Session {
                token: token.clone(),
                principal: principal.clone(),
                expires_at,
            },
        );

        tracing::info!(user = %principal.user_id, expires_at, "session issued");
        Ok(IssuedSession {
            token,
            principal,
            expires_at: Some(expires_at),
        })
    }

    fn supports_login(&self) -> bool {
        true
    }

    /// Nothing to reach out to — users are in memory — so this only reports
    /// the shape of the store for `everasync doctor`.
    async fn health(&self) -> Result<()> {
        tracing::debug!(
            users = self.users.len(),
            sessions = self.sessions.len(),
            "local auth provider healthy"
        );
        Ok(())
    }
}

/// Hash a password into an Argon2id PHC string, for a `users` entry.
///
/// Uses [`Argon2::default`] (Argon2id, v19, m=19456 KiB, t=2, p=1) with a fresh
/// 16-byte OS-random salt, so two identical passwords never produce the same
/// string. The CLI calls this to mint entries; the plaintext never leaves the
/// operator's terminal.
///
/// Rejects passwords outside [`MIN_PASSWORD_LEN`]`..=`[`MAX_PASSWORD_LEN`] with
/// [`AsyncError::Config`]. The error never contains the password.
pub fn hash_password(password: &str) -> Result<String> {
    let len = password.chars().count();
    if !(MIN_PASSWORD_LEN..=MAX_PASSWORD_LEN).contains(&len) {
        return Err(AsyncError::Config(format!(
            "password must be between {MIN_PASSWORD_LEN} and {MAX_PASSWORD_LEN} characters"
        )));
    }

    let mut salt_bytes = [0u8; SALT_BYTES];
    OsRng
        .try_fill_bytes(&mut salt_bytes)
        .map_err(|e| AsyncError::Config(format!("could not generate a password salt: {e}")))?;
    let salt = SaltString::encode_b64(&salt_bytes)
        .map_err(|e| AsyncError::Config(format!("could not encode a password salt: {e}")))?;

    Argon2::default()
        .hash_password(password.as_bytes(), &salt)
        .map(|hash| hash.to_string())
        .map_err(|e| AsyncError::Config(format!("could not hash the password: {e}")))
}

/// The single answer every credential failure gets.
fn unauthorized() -> AsyncError {
    AsyncError::Unauthorized(GENERIC_FAILURE.to_string())
}

/// Verify a password against a PHC string. `false` for every failure,
/// including a stored hash we cannot parse — which is logged, because it is an
/// operator problem, not a caller problem.
fn verify_password(phc: &str, password: &str) -> bool {
    let parsed = match PasswordHash::new(phc) {
        Ok(parsed) => parsed,
        Err(e) => {
            tracing::error!(error = %e, "stored password hash is not a valid PHC string");
            return false;
        }
    };
    // Argon2's own comparison is constant-time (password-hash compares
    // `Output` values with `subtle`), so there is nothing to add here.
    Argon2::default()
        .verify_password(password.as_bytes(), &parsed)
        .is_ok()
}

/// Constant-time string equality for session tokens.
fn ct_eq(a: &str, b: &str) -> bool {
    // Lengths are public: every token this provider issues is the same size.
    a.len() == b.len() && bool::from(a.as_bytes().ct_eq(b.as_bytes()))
}

/// Mint an opaque session token: [`TOKEN_PREFIX`] plus [`TOKEN_BYTES`] bytes of
/// OS randomness, hex encoded.
fn mint_token() -> std::result::Result<String, String> {
    Ok(format!("{TOKEN_PREFIX}{}", random_hex(TOKEN_BYTES)?))
}

/// `len` bytes from the OS CSPRNG, lower-case hex.
fn random_hex(len: usize) -> std::result::Result<String, String> {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut bytes = vec![0u8; len];
    OsRng
        .try_fill_bytes(&mut bytes)
        .map_err(|e| format!("os rng: {e}"))?;
    let mut out = String::with_capacity(len * 2);
    for byte in bytes {
        out.push(HEX[usize::from(byte >> 4)] as char);
        out.push(HEX[usize::from(byte & 0x0f)] as char);
    }
    Ok(out)
}

/// Config error for a bad `users` entry: identified by index, never by
/// content. The whole point of the env-var indirection is that hashes stay out
/// of logs and error strings.
fn malformed(index: usize, reason: &str) -> AsyncError {
    AsyncError::Config(format!(
        "`users` entry at index {index} is malformed: {reason}"
    ))
}

/// Parse the whole `users` variable into a lower-cased-email → user map.
fn parse_users(raw: &str) -> Result<HashMap<String, LocalUser>> {
    let mut users = HashMap::new();
    for (index, entry) in split_entries(raw).into_iter().enumerate() {
        let (key, user) = parse_entry(index, &entry)?;
        if users.contains_key(&key) {
            return Err(malformed(index, "duplicate user"));
        }
        users.insert(key, user);
    }
    if users.is_empty() {
        return Err(AsyncError::Config(
            "`users` is empty — the local auth provider would accept nobody".to_string(),
        ));
    }
    Ok(users)
}

/// Split the raw variable into entries.
///
/// Entries are separated by commas or newlines — but an Argon2 PHC string
/// carries its parameters as `m=19456,t=2,p=1`, so a naive comma split would
/// cut a hash into pieces. Entries always contain at least two colons and a PHC
/// string contains none, so a comma-separated fragment with no colon in it can
/// only be a continuation of the previous entry's parameter list, and is
/// rejoined with the comma it was split on.
fn split_entries(raw: &str) -> Vec<String> {
    let mut entries: Vec<String> = Vec::new();
    for line in raw.lines() {
        for fragment in line.split(',') {
            let fragment = fragment.trim();
            if fragment.is_empty() {
                continue;
            }
            match entries.last_mut() {
                // Continuation of the previous entry's Argon2 parameters.
                Some(last) if !fragment.contains(':') => {
                    last.push(',');
                    last.push_str(fragment);
                }
                // Leading junk with no colon: keep it, so it is reported as a
                // malformed entry rather than silently dropped.
                _ => entries.push(fragment.to_string()),
            }
        }
    }
    entries
}

/// Parse one `email:role:argon2-phc-hash` entry.
fn parse_entry(index: usize, entry: &str) -> Result<(String, LocalUser)> {
    const SHAPE: &str = "expected `email:role:argon2-phc-hash`";

    // A PHC string (`$argon2id$v=19$m=19456,t=2,p=1$<salt>$<hash>`) contains
    // `$`, `=` and `,` but never a colon, so splitting on the FIRST TWO colons
    // is unambiguous: everything after the second colon is the hash, whole.
    let (email, rest) = entry
        .split_once(':')
        .ok_or_else(|| malformed(index, SHAPE))?;
    let (role, phc) = rest
        .split_once(':')
        .ok_or_else(|| malformed(index, SHAPE))?;

    let email = email.trim();
    if email.is_empty() {
        return Err(malformed(index, "empty email"));
    }

    let role_text = role.trim();
    let role = Role::from_str(role_text).map_err(|_| {
        malformed(
            index,
            &format!("unknown role `{role_text}` — use viewer, operator or board"),
        )
    })?;

    let phc = phc.trim();
    if phc.is_empty() {
        return Err(malformed(index, "empty password hash"));
    }
    // Parse now so a typo is a startup failure rather than a login that can
    // never succeed. `password_hash`'s errors describe the defect without
    // quoting the input, so this stays hash-free.
    let parsed = PasswordHash::new(phc).map_err(|e| {
        malformed(
            index,
            &format!("password hash is not a valid PHC string ({e})"),
        )
    })?;
    // `PasswordHash::new` accepts a bare `$alg$salt` with no digest, and any
    // algorithm at all. Both parse but can never verify, so an entry like that
    // would load a user who is permanently unable to log in. Reject here
    // instead, while there is still an operator watching the startup log.
    if !parsed.algorithm.starts_with("argon2") {
        return Err(malformed(
            index,
            "password hash is not Argon2 — mint entries with `everasync hash-password`",
        ));
    }
    if parsed.salt.is_none() || parsed.hash.is_none() {
        return Err(malformed(
            index,
            "password hash is truncated: it carries no salt or no digest",
        ));
    }

    Ok((
        email.to_ascii_lowercase(),
        LocalUser {
            user_id: email.to_string(),
            role,
            phc: phc.to_string(),
        },
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use ever_async_core::toml;
    use std::sync::OnceLock;

    const PASSWORD: &str = "correct horse battery staple";

    /// Argon2 is deliberately expensive and this test binary is unoptimised,
    /// so hash the fixture exactly once and share it.
    fn alice_phc() -> &'static str {
        static PHC: OnceLock<String> = OnceLock::new();
        PHC.get_or_init(|| hash_password(PASSWORD).expect("fixture hash"))
    }

    /// Build a provider over `users`, with `extra` appended to the section.
    /// Each caller passes a unique env var name: tests share one process.
    fn provider(env_var: &str, users: &str, extra: &str) -> Result<LocalAuthProvider> {
        std::env::set_var(env_var, users);
        let section: PluginSection =
            toml::from_str(&format!("users_env = \"{env_var}\"\n{extra}\n")).expect("section");
        LocalAuthProvider::from_config(&section)
    }

    fn alice(env_var: &str) -> LocalAuthProvider {
        provider(
            env_var,
            &format!("alice@example.com:operator:{}", alice_phc()),
            "",
        )
        .expect("provider")
    }

    #[test]
    fn dummy_hash_is_a_valid_phc_string() {
        // If this ever breaks, the decoy verification silently stops running
        // and the timing side channel it exists to close reopens.
        assert!(PasswordHash::new(DUMMY_PHC).is_ok());
        assert!(!verify_password(DUMMY_PHC, PASSWORD));
    }

    #[test]
    fn hash_and_verify_round_trip() {
        let phc = alice_phc();
        assert!(phc.starts_with("$argon2id$"), "not argon2id: {phc}");
        assert!(verify_password(phc, PASSWORD));
    }

    #[test]
    fn a_wrong_password_does_not_verify() {
        assert!(!verify_password(alice_phc(), "not the password at all"));
        assert!(!verify_password(alice_phc(), ""));
    }

    #[test]
    fn the_same_password_hashes_differently_every_time() {
        let a = hash_password("a sufficiently long password").expect("hash");
        let b = hash_password("a sufficiently long password").expect("hash");
        assert_ne!(a, b, "salt is not random");
    }

    #[test]
    fn short_and_overlong_passwords_are_rejected() {
        let err = hash_password("abc").expect_err("should reject");
        assert!(matches!(err, AsyncError::Config(_)));
        assert!(!err.to_string().contains("abc"), "echoed the password");

        assert!(hash_password(&"x".repeat(MIN_PASSWORD_LEN - 1)).is_err());
        assert!(hash_password(&"x".repeat(MAX_PASSWORD_LEN + 1)).is_err());
        assert!(hash_password(&"x".repeat(MIN_PASSWORD_LEN)).is_ok());
    }

    #[tokio::test]
    async fn login_issues_a_session_that_authenticate_accepts() {
        let p = alice("EVERASYNC_TEST_USERS_LOGIN_9F21");
        let session = p.login("alice@example.com", PASSWORD).await.expect("login");

        assert!(session.token.starts_with(TOKEN_PREFIX));
        assert_eq!(session.token.len(), TOKEN_PREFIX.len() + TOKEN_BYTES * 2);
        assert_eq!(session.principal.user_id, "alice@example.com");
        assert!(session.principal.has_at_least(Role::Operator));
        assert!(!session.principal.has_at_least(Role::Board));
        // A range, not an equality: the clock may tick between the two calls.
        let expires_at = session.expires_at.expect("expiry");
        let expected = Utc::now().timestamp() + DEFAULT_SESSION_TTL_SECS;
        assert!(
            (expected - 5..=expected).contains(&expires_at),
            "expiry {expires_at} is not ~{expected}"
        );

        let bearer = p
            .authenticate(&Credential::Bearer(session.token.clone()))
            .await
            .expect("bearer");
        assert_eq!(bearer, session.principal);

        let cookie = p
            .authenticate(&Credential::Cookie(session.token.clone()))
            .await
            .expect("cookie");
        assert_eq!(cookie, session.principal);
    }

    #[tokio::test]
    async fn basic_credentials_work_for_scripts_without_minting_a_session() {
        let p = alice("EVERASYNC_TEST_USERS_BASIC_4C77");
        let principal = p
            .authenticate(&Credential::Basic {
                user: "ALICE@Example.COM".to_string(), // login is case-insensitive
                password: PASSWORD.to_string(),
            })
            .await
            .expect("basic");
        assert_eq!(principal.user_id, "alice@example.com");
        assert!(p.sessions.is_empty(), "basic auth should leave no session");
    }

    #[tokio::test]
    async fn an_unknown_user_fails_exactly_like_a_wrong_password() {
        let p = alice("EVERASYNC_TEST_USERS_SAME_ERR_1B04");
        let wrong = p
            .login("alice@example.com", "not the password at all")
            .await
            .expect_err("wrong password");
        let unknown = p
            .login("nobody@example.com", PASSWORD)
            .await
            .expect_err("unknown user");

        match (&wrong, &unknown) {
            (AsyncError::Unauthorized(a), AsyncError::Unauthorized(b)) => {
                assert_eq!(a, b, "the two failures are distinguishable");
                assert_eq!(a, GENERIC_FAILURE);
                for leak in ["user", "password", "exist", "expired", "unknown"] {
                    assert!(!a.contains(leak), "detail leaks `{leak}`: {a}");
                }
            }
            other => panic!("expected two Unauthorized errors, got {other:?}"),
        }
        assert_eq!(wrong.to_string(), unknown.to_string());
    }

    #[tokio::test]
    async fn an_unknown_token_is_rejected_with_the_same_error() {
        let p = alice("EVERASYNC_TEST_USERS_BAD_TOKEN_7E30");
        let err = p
            .authenticate(&Credential::Bearer(format!("{TOKEN_PREFIX}deadbeef")))
            .await
            .expect_err("unknown token");
        match err {
            AsyncError::Unauthorized(detail) => assert_eq!(detail, GENERIC_FAILURE),
            other => panic!("expected Unauthorized, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn an_expired_session_is_rejected_and_evicted() {
        let p = alice("EVERASYNC_TEST_USERS_EXPIRY_2A58");
        let session = p.login("alice@example.com", PASSWORD).await.expect("login");

        // Age the session past its expiry instead of waiting out the TTL. The
        // guard is dropped at the end of the block, before `authenticate`.
        {
            let mut entry = p.sessions.get_mut(&session.token).expect("session stored");
            entry.expires_at = Utc::now().timestamp() - 1;
        }

        let err = p
            .authenticate(&Credential::Bearer(session.token.clone()))
            .await
            .expect_err("expired session");
        match err {
            AsyncError::Unauthorized(detail) => assert_eq!(detail, GENERIC_FAILURE),
            other => panic!("expected Unauthorized, got {other:?}"),
        }
        assert!(
            !p.sessions.contains_key(&session.token),
            "expired session was not evicted"
        );
    }

    #[test]
    fn a_malformed_users_entry_is_a_config_error_that_never_echoes_the_hash() {
        // A well-formed PHC string with a role that does not exist.
        let secret = "$argon2id$v=19$m=19456,t=2,p=1$c2VjcmV0c2FsdHM$dGhpc2lzdGhlc2VjcmV0aGFzaA";
        let err = provider(
            "EVERASYNC_TEST_USERS_BAD_ROLE_5D19",
            &format!("alice@example.com:wizard:{secret}"),
            "",
        )
        .expect_err("bad role");
        let text = err.to_string();
        assert!(matches!(err, AsyncError::Config(_)));
        assert!(text.contains("index 0"), "no index in: {text}");
        assert!(
            !text.contains("dGhpc2lzdGhlc2VjcmV0aGFzaA"),
            "leaked: {text}"
        );
        assert!(!text.contains(secret), "leaked: {text}");
    }

    #[test]
    fn an_unusable_hash_is_rejected_without_being_quoted() {
        // Each of these is unusable for a different reason: outright garbage;
        // structurally valid PHC that carries no digest, so it can never
        // verify; and a hash this provider does not speak.
        let cases = [
            ("EVERASYNC_TEST_USERS_BAD_HASH_8B62", "totallybogusnothash"),
            (
                "EVERASYNC_TEST_USERS_BAD_HASH_8B63",
                "$argon2id$totallybogus",
            ),
            (
                "EVERASYNC_TEST_USERS_BAD_HASH_8B64",
                "$scrypt$ln=17,r=8,p=1$c2FsdHNhbHRzYWx0$aGFzaGhhc2hoYXNoaGFzaA",
            ),
        ];
        for (env_var, phc) in cases {
            let err = provider(env_var, &format!("alice@example.com:viewer:{phc}"), "")
                .expect_err("hash should be rejected");
            let text = err.to_string();
            assert!(matches!(err, AsyncError::Config(_)), "{text}");
            assert!(text.contains("index 0"), "no index in: {text}");
            assert!(!text.contains("totallybogus"), "leaked: {text}");
            assert!(!text.contains("aGFzaGhhc2hoYXNoaGFzaA"), "leaked: {text}");
        }
    }

    #[test]
    fn entries_missing_a_field_are_rejected_by_index() {
        let err = provider(
            "EVERASYNC_TEST_USERS_TOO_FEW_3F40",
            &format!(
                "alice@example.com:operator:{}\nbob@example.com:viewer",
                alice_phc()
            ),
            "",
        )
        .expect_err("missing hash");
        assert!(err.to_string().contains("index 1"), "{err}");
    }

    #[test]
    fn commas_inside_an_argon2_parameter_list_do_not_split_an_entry() {
        let phc = alice_phc();
        assert!(
            phc.contains(','),
            "argon2 parameters are comma separated: {phc}"
        );
        let p = provider(
            "EVERASYNC_TEST_USERS_COMMAS_6C11",
            &format!("alice@example.com:board:{phc}, bob@example.com:viewer:{phc}"),
            "",
        )
        .expect("provider");

        assert_eq!(p.users.len(), 2);
        assert_eq!(p.users["alice@example.com"].phc, phc);
        assert_eq!(p.users["alice@example.com"].role, Role::Board);
        assert_eq!(p.users["bob@example.com"].phc, phc);
        assert_eq!(p.users["bob@example.com"].role, Role::Viewer);
    }

    #[test]
    fn newline_separated_entries_parse_too() {
        let phc = alice_phc();
        let p = provider(
            "EVERASYNC_TEST_USERS_LINES_0E93",
            &format!("\n  alice@example.com:board:{phc}  \n\nbob@example.com:viewer:{phc}\n"),
            "",
        )
        .expect("provider");
        assert_eq!(p.users.len(), 2);
    }

    #[test]
    fn a_duplicate_user_is_a_config_error() {
        let phc = alice_phc();
        let err = provider(
            "EVERASYNC_TEST_USERS_DUPE_9A27",
            &format!("alice@example.com:board:{phc},ALICE@example.com:viewer:{phc}"),
            "",
        )
        .expect_err("duplicate");
        assert!(err.to_string().contains("duplicate"), "{err}");
    }

    #[test]
    fn an_empty_user_list_is_a_config_error() {
        let err = provider("EVERASYNC_TEST_USERS_EMPTY_4E88", "   \n  ", "")
            .expect_err("empty user list");
        assert!(matches!(err, AsyncError::Config(_)));
    }

    #[test]
    fn a_missing_users_variable_is_a_config_error() {
        let section: PluginSection = toml::Table::new();
        assert!(matches!(
            LocalAuthProvider::from_config(&section),
            Err(AsyncError::Config(_))
        ));
    }

    #[test]
    fn session_ttl_defaults_and_clamps() {
        let phc = alice_phc();
        let users = format!("alice@example.com:operator:{phc}");

        let default = provider("EVERASYNC_TEST_TTL_DEFAULT_2D71", &users, "").expect("provider");
        assert_eq!(default.session_ttl_secs, DEFAULT_SESSION_TTL_SECS);

        let low = provider(
            "EVERASYNC_TEST_TTL_LOW_2D72",
            &users,
            "session_ttl_secs = 10",
        )
        .expect("provider");
        assert_eq!(low.session_ttl_secs, MIN_SESSION_TTL_SECS);

        let high = provider(
            "EVERASYNC_TEST_TTL_HIGH_2D73",
            &users,
            "session_ttl_secs = 999999999",
        )
        .expect("provider");
        assert_eq!(high.session_ttl_secs, MAX_SESSION_TTL_SECS);

        let ok = provider(
            "EVERASYNC_TEST_TTL_OK_2D74",
            &users,
            "session_ttl_secs = 3600",
        )
        .expect("provider");
        assert_eq!(ok.session_ttl_secs, 3600);
    }

    #[test]
    fn constant_time_equality_matches_ordinary_equality() {
        assert!(ct_eq("evasess_abc", "evasess_abc"));
        assert!(!ct_eq("evasess_abc", "evasess_abd"));
        assert!(!ct_eq("evasess_abc", "evasess_ab"));
        assert!(ct_eq("", ""));
    }

    #[test]
    fn tokens_are_prefixed_random_hex_and_never_repeat() {
        let a = mint_token().expect("token");
        let b = mint_token().expect("token");
        assert_ne!(a, b);
        for token in [&a, &b] {
            assert!(token.starts_with(TOKEN_PREFIX));
            let body = &token[TOKEN_PREFIX.len()..];
            assert_eq!(body.len(), TOKEN_BYTES * 2);
            assert!(body
                .chars()
                .all(|c| c.is_ascii_hexdigit() && !c.is_uppercase()));
        }
    }

    #[test]
    fn provider_debug_never_prints_a_hash_or_a_token() {
        let p = alice("EVERASYNC_TEST_USERS_DEBUG_7B55");
        let shown = format!("{p:?}");
        assert!(!shown.contains("argon2"), "leaked a hash: {shown}");
        assert!(!shown.contains(alice_phc()), "leaked a hash: {shown}");
    }

    #[test]
    fn info_and_login_support_describe_the_plugin() {
        let p = alice("EVERASYNC_TEST_USERS_INFO_1C09");
        let info = p.info();
        assert_eq!(info.id, PROVIDER_ID);
        assert_eq!(info.name, "Local users");
        assert!(matches!(info.kind, PluginKind::Auth));
        assert!(p.supports_login());
    }
}
