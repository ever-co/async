//! Static bearer-token authentication — the pragmatic auth provider.
//!
//! The operator lists tokens in one environment variable and every caller —
//! a person with `curl`, a CI job, a monitoring probe — presents one as
//! `Authorization: Bearer <token>`. There is no user database, no session
//! store and no login form; that is the point. It exists so a deployment
//! reachable from the internet can be locked down in a single config change,
//! and so machine callers have a credential that never expires under them.
//!
//! ```toml
//! [auth]
//! mode = "authenticated"
//! provider = "token"
//!
//! [auth.providers.token]
//! tokens_env = "EVERASYNC_API_TOKENS"   # names the variable; never the value
//! ```
//!
//! ```text
//! EVERASYNC_API_TOKENS="ci:operator:evasync_aB3…,alice:board:evasync_Zq7…:T0123|T0456"
//! ```
//!
//! Entries are separated by commas or whitespace. Each entry is
//! `user_id:role:secret`, where `role` is `viewer`, `operator` or `board`,
//! plus an optional fourth field: a `|`-separated list of workspace ids the
//! token may act on. An absent list means *all* workspaces — the wildcard
//! convention [`Principal`] documents. Because `:` separates the fields, a
//! secret may not contain one; [`generate_token`] never emits one.
//!
//! Like every Ever Async plugin this crate depends only on `ever-async-core`.

use std::str::FromStr;

use ever_async_core::{
    async_trait, section_secret, AsyncError, AuthProvider, Credential, PluginInfo, PluginKind,
    PluginSection, Principal, Result, Role,
};
use rand::rngs::OsRng;
use rand::{RngCore, TryRngCore};
use subtle::{ConditionallySelectable, ConstantTimeEq};

/// Registry id of this provider, as written in `[auth] provider = "…"`.
pub const PROVIDER_ID: &str = "token";

/// Prefix every generated token carries, so one is recognizable in a paste
/// buffer or a secret scanner.
pub const TOKEN_PREFIX: &str = "evasync_";

/// Random bytes drawn per generated token; each byte becomes one character.
const TOKEN_ENTROPY_BYTES: usize = 32;

/// Alphabet for generated tokens: URL-safe, shell-safe, and free of `:` so a
/// token can never be confused with an entry separator.
const TOKEN_ALPHABET: &[u8; 62] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789";

/// The one message every credential failure produces.
///
/// Unknown token, wrong token, unsupported credential shape — all of them
/// return exactly this, so a caller cannot tell them apart and enumerate
/// valid ids. The discriminator goes to a `tracing` event instead.
const GENERIC_FAILURE: &str = "invalid credential";

/// A configured token secret, held as raw bytes.
///
/// Deliberately implements neither `Debug` nor `Display`, so it cannot be
/// dropped into a log line or an error by accident.
///
/// These secrets are not hashed at rest. That is a deliberate choice, not an
/// oversight: they arrive in this process's own environment at boot and the
/// operator already holds the plaintext there, so hashing the in-memory copy
/// protects nothing an attacker who can read this process's memory could not
/// read from `/proc/self/environ` anyway. What *does* matter is that the
/// comparison leaks nothing through timing — hence [`ConstantTimeEq`] below.
/// (The sibling `auth-local` provider stores user passwords, which the
/// operator does *not* already hold, and hashes them with Argon2.)
struct TokenSecret(Vec<u8>);

impl TokenSecret {
    /// Constant-time equality against a presented secret. Returns a
    /// [`subtle::Choice`] rather than a `bool` so callers cannot branch on it
    /// by accident.
    fn ct_eq(&self, presented: &[u8]) -> subtle::Choice {
        self.0.as_slice().ct_eq(presented)
    }
}

/// One configured token: the secret and the principal it authenticates as.
struct TokenEntry {
    principal: Principal,
    secret: TokenSecret,
}

/// [`AuthProvider`] backed by a static list of bearer tokens.
///
/// Verifies credentials only; it issues none, so [`AuthProvider::login`]
/// keeps the trait default and the dashboard renders no login form.
pub struct TokenAuthProvider {
    tokens: Vec<TokenEntry>,
}

// Manual impl: the token list must never be printable, not even its user ids
// paired with a position an attacker could correlate against.
impl std::fmt::Debug for TokenAuthProvider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TokenAuthProvider")
            .field("tokens", &format_args!("<{} redacted>", self.tokens.len()))
            .finish()
    }
}

impl TokenAuthProvider {
    /// Build a provider from its `[auth.providers.token]` section.
    ///
    /// Reads `tokens_env`, which names the environment variable holding the
    /// list. Fails with [`AsyncError::Config`] when the variable is unset or
    /// the list is empty or malformed — loudly, at boot, rather than handing
    /// out an accidentally-empty allowlist that rejects everyone.
    pub fn from_config(section: &PluginSection) -> Result<Self> {
        let raw = section_secret(section, "tokens")?;
        Self::from_token_list(&raw)
    }

    /// Parse a token list directly, for callers that already hold the string.
    ///
    /// Entries are comma- or whitespace-separated `user_id:role:secret`, with
    /// an optional `:workspace|workspace` suffix. Blank entries are skipped;
    /// at least one real entry is required.
    pub fn from_token_list(raw: &str) -> Result<Self> {
        let mut tokens = Vec::new();
        for (index, entry) in raw
            .split(|c: char| c == ',' || c.is_whitespace())
            .map(str::trim)
            .filter(|entry| !entry.is_empty())
            .enumerate()
        {
            tokens.push(parse_entry(entry, index + 1)?);
        }

        if tokens.is_empty() {
            return Err(AsyncError::Config(
                "no API tokens configured — the list named by `tokens_env` is empty, so every \
                 request would be rejected; add at least one `user_id:role:secret` entry"
                    .to_string(),
            ));
        }

        Ok(Self { tokens })
    }

    /// How many tokens are configured. Never reveals the secrets themselves;
    /// used by status output to prove the provider is not empty.
    pub fn token_count(&self) -> usize {
        self.tokens.len()
    }

    /// Compare a presented secret against every configured token.
    ///
    /// Deliberately visits all entries with no early exit: returning as soon
    /// as one matched would let a caller measure how far down the list its
    /// guess got, which leaks both the list size and prefix information.
    fn lookup(&self, presented: &[u8]) -> Option<&Principal> {
        let miss = u64::MAX;
        let mut found = miss;
        for (index, entry) in self.tokens.iter().enumerate() {
            let hit = entry.secret.ct_eq(presented);
            found = u64::conditional_select(&found, &(index as u64), hit);
        }
        if found == miss {
            return None;
        }
        // `found` is an index this loop produced, so the lookup succeeds; the
        // fallible form keeps the function panic-free regardless.
        self.tokens
            .get(found as usize)
            .map(|entry| &entry.principal)
    }
}

/// Parse one `user_id:role:secret[:workspaces]` entry.
///
/// `position` is 1-based and appears in every error so an operator can find
/// the broken entry by counting — without this crate ever echoing what it
/// read, since a malformed entry is very often a bare secret whose prefix the
/// operator forgot, and these strings reach logs.
fn parse_entry(entry: &str, position: usize) -> Result<TokenEntry> {
    let mut fields = entry.splitn(4, ':');

    let user_id = fields.next().unwrap_or_default().trim();
    if user_id.is_empty() {
        return Err(malformed(position, "empty user id"));
    }

    let role = fields
        .next()
        .ok_or_else(|| malformed(position, "missing the role and secret fields"))?
        .trim();
    let role = Role::from_str(role)
        .map_err(|_| malformed(position, "unknown role — use viewer, operator or board"))?;

    let secret = fields
        .next()
        .ok_or_else(|| malformed(position, "missing the secret field"))?
        .trim();
    if secret.is_empty() {
        return Err(malformed(position, "empty secret"));
    }

    let workspaces = fields
        .next()
        .map(|list| {
            list.split('|')
                .map(str::trim)
                .filter(|workspace| !workspace.is_empty())
                .map(str::to_string)
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();

    Ok(TokenEntry {
        // `..Principal::new` rather than a full literal: a static token names
        // no tenant, so it authenticates into the implicit single tenant the
        // constructor supplies. A SaaS deployment issues sessions through an
        // SSO provider instead, which is where a real tenant comes from.
        principal: Principal {
            workspaces,
            ..Principal::new(user_id, vec![role])
        },
        secret: TokenSecret(secret.as_bytes().to_vec()),
    })
}

/// Build the config error for a bad entry. Never includes entry content.
fn malformed(position: usize, why: &str) -> AsyncError {
    AsyncError::Config(format!(
        "API token entry #{position} is malformed ({why}) — expected \
         `user_id:role:secret` with an optional `:workspace|workspace` suffix \
         (entry contents are not shown, because they may be a secret)"
    ))
}

/// Mint a fresh token for an operator to hand out.
///
/// Draws [`TOKEN_ENTROPY_BYTES`] bytes from the OS CSPRNG and renders them
/// over a 62-character alphabet behind the [`TOKEN_PREFIX`], giving roughly
/// 190 bits — the modulo folding below is very slightly biased, which costs a
/// fraction of a bit per character and is irrelevant at this width.
pub fn generate_token() -> String {
    let mut raw = [0u8; TOKEN_ENTROPY_BYTES];
    if OsRng.try_fill_bytes(&mut raw).is_err() {
        // The OS entropy source is unavailable, which on any supported
        // platform means the system is already broken. Fall back to the
        // thread RNG — itself a ChaCha CSPRNG seeded from the OS when the
        // thread started — rather than panicking inside a helper the CLI
        // calls for a one-line command.
        rand::rng().fill_bytes(&mut raw);
    }

    let mut token = String::with_capacity(TOKEN_PREFIX.len() + TOKEN_ENTROPY_BYTES);
    token.push_str(TOKEN_PREFIX);
    for byte in raw {
        let index = usize::from(byte % 62);
        token.push(char::from(TOKEN_ALPHABET[index]));
    }
    token
}

#[async_trait]
impl AuthProvider for TokenAuthProvider {
    fn info(&self) -> PluginInfo {
        PluginInfo::new(
            PROVIDER_ID,
            "API tokens",
            env!("CARGO_PKG_VERSION"),
            PluginKind::Auth,
        )
    }

    /// Accepts `Authorization: Bearer <token>` and nothing else.
    ///
    /// Every failure — wrong shape, unknown token — returns the same
    /// [`AsyncError::Unauthorized`] message. Which one it was is recorded in
    /// a trace event, where the operator can see it and the caller cannot.
    async fn authenticate(&self, credential: &Credential) -> Result<Principal> {
        let Credential::Bearer(token) = credential else {
            tracing::debug!(
                kind = credential.kind(),
                "token auth: credential shape not supported by this provider"
            );
            return Err(AsyncError::Unauthorized(GENERIC_FAILURE.to_string()));
        };

        match self.lookup(token.as_bytes()) {
            Some(principal) => {
                tracing::debug!(user_id = %principal.user_id, "token auth: accepted");
                Ok(principal.clone())
            }
            None => {
                tracing::debug!(
                    kind = credential.kind(),
                    "token auth: presented token matched no configured token"
                );
                Err(AsyncError::Unauthorized(GENERIC_FAILURE.to_string()))
            }
        }
    }

    /// Always `false`: tokens are minted out-of-band by the operator, so the
    /// server serves no login form for this provider.
    fn supports_login(&self) -> bool {
        false
    }

    /// Configuration is validated in [`TokenAuthProvider::from_config`], so a
    /// live provider always holds at least one token and is healthy.
    async fn health(&self) -> Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn provider(list: &str) -> TokenAuthProvider {
        TokenAuthProvider::from_token_list(list).expect("token list should parse")
    }

    fn config_message(err: AsyncError) -> String {
        match err {
            AsyncError::Config(message) => message,
            other => panic!("expected Config, got {other:?}"),
        }
    }

    #[test]
    fn parses_a_minimal_entry() {
        let p = provider("alice:viewer:s3cret");
        assert_eq!(p.token_count(), 1);
        let principal = p.lookup(b"s3cret").expect("should match");
        assert_eq!(principal.user_id, "alice");
        assert_eq!(principal.roles, vec![Role::Viewer]);
        assert!(principal.workspaces.is_empty());
    }

    #[test]
    fn parses_every_role_and_separator() {
        let p = provider("a:viewer:t1, b:operator:t2\n c:board:t3\t");
        assert_eq!(p.token_count(), 3);
        assert_eq!(
            p.lookup(b"t1").map(|x| x.highest_role()),
            Some(Role::Viewer)
        );
        assert_eq!(
            p.lookup(b"t2").map(|x| x.highest_role()),
            Some(Role::Operator)
        );
        assert_eq!(p.lookup(b"t3").map(|x| x.highest_role()), Some(Role::Board));
    }

    #[test]
    fn empty_entries_are_skipped() {
        let p = provider(",,  alice:board:t1 ,,\n\n, bob:viewer:t2,");
        assert_eq!(p.token_count(), 2);
    }

    #[test]
    fn maps_the_workspace_list_onto_the_principal() {
        let p = provider("u1:board:t1:T1|T2, u2:operator:t2");
        let scoped = p.lookup(b"t1").expect("should match");
        assert_eq!(scoped.workspaces, vec!["T1".to_string(), "T2".to_string()]);
        assert!(scoped.can_access_workspace("T1"));
        assert!(!scoped.can_access_workspace("T3"));

        // No 4th field is the wildcard: every workspace.
        let wildcard = p.lookup(b"t2").expect("should match");
        assert!(wildcard.workspaces.is_empty());
        assert!(wildcard.can_access_workspace("T9"));
    }

    #[test]
    fn blank_workspace_fields_are_ignored() {
        let p = provider("u1:board:t1:|T1||");
        let principal = p.lookup(b"t1").expect("should match");
        assert_eq!(principal.workspaces, vec!["T1".to_string()]);
    }

    #[test]
    fn an_empty_list_is_a_config_error() {
        for list in ["", "   ", ",,,", " ,\n, "] {
            let err = TokenAuthProvider::from_token_list(list).unwrap_err();
            let message = config_message(err);
            assert!(message.contains("no API tokens configured"), "{message}");
        }
    }

    #[test]
    fn a_malformed_entry_names_its_index_and_never_echoes_the_secret() {
        // A bare token with no `user_id:role:` prefix — the single most
        // likely mistake, and the one where the whole entry IS the secret.
        let err = TokenAuthProvider::from_token_list("evasync_TOPSECRETVALUE").unwrap_err();
        let message = config_message(err);
        assert!(message.contains("#1"), "{message}");
        assert!(
            !message.contains("TOPSECRETVALUE"),
            "leaked the secret: {message}"
        );

        // A second-position failure reports position 2, not 1.
        let err =
            TokenAuthProvider::from_token_list("ok:viewer:t1, alice:SUPERSECRET").unwrap_err();
        let message = config_message(err);
        assert!(message.contains("#2"), "{message}");
        assert!(
            !message.contains("SUPERSECRET"),
            "leaked the secret: {message}"
        );
    }

    #[test]
    fn an_unknown_role_is_a_config_error_that_shows_the_valid_roles() {
        let err = TokenAuthProvider::from_token_list("alice:admin:s3cret").unwrap_err();
        let message = config_message(err);
        assert!(message.contains("#1"), "{message}");
        assert!(message.contains("viewer, operator or board"), "{message}");
        assert!(!message.contains("s3cret"), "leaked the secret: {message}");
        // The rejected role value is a secret in disguise when the operator
        // wrote `user:token` instead of `user:role:token`.
        assert!(!message.contains("admin"), "echoed the entry: {message}");
    }

    #[test]
    fn an_empty_user_id_or_secret_is_a_config_error() {
        for list in [":board:t1", "alice:board:", "alice:board"] {
            let err = TokenAuthProvider::from_token_list(list).unwrap_err();
            let message = config_message(err);
            assert!(message.contains("#1"), "{message}");
        }
    }

    #[tokio::test]
    async fn a_correct_token_authenticates_to_the_right_principal() {
        let p = provider("ci:operator:t-ci, alice:board:t-alice:T1");

        let ci = p
            .authenticate(&Credential::Bearer("t-ci".into()))
            .await
            .expect("configured token should authenticate");
        assert_eq!(ci.user_id, "ci");
        assert!(ci.has_at_least(Role::Operator));
        assert!(!ci.has_at_least(Role::Board));

        let alice = p
            .authenticate(&Credential::Bearer("t-alice".into()))
            .await
            .expect("configured token should authenticate");
        assert_eq!(alice.user_id, "alice");
        assert!(alice.has_at_least(Role::Board));
        assert_eq!(alice.workspaces, vec!["T1".to_string()]);
    }

    #[tokio::test]
    async fn a_wrong_token_is_unauthorized_and_says_nothing_useful() {
        let p = provider("alice:board:t-alice");
        for guess in ["t-alic", "t-alicee", "", "T-ALICE", "alice"] {
            let err = p
                .authenticate(&Credential::Bearer(guess.into()))
                .await
                .unwrap_err();
            match err {
                AsyncError::Unauthorized(detail) => {
                    assert_eq!(detail, GENERIC_FAILURE);
                    assert!(!detail.contains("t-alice"), "leaked: {detail}");
                    assert!(!detail.contains("alice"), "leaked the user id: {detail}");
                }
                other => panic!("expected Unauthorized, got {other:?}"),
            }
        }
    }

    #[tokio::test]
    async fn basic_and_cookie_credentials_are_unauthorized() {
        let p = provider("alice:board:t-alice");
        let rejected = [
            Credential::Basic {
                user: "alice".into(),
                password: "t-alice".into(),
            },
            Credential::Cookie("t-alice".into()),
        ];
        for credential in rejected {
            let err = p.authenticate(&credential).await.unwrap_err();
            match err {
                // Identical to the wrong-token failure: a caller cannot tell
                // "unsupported shape" from "unknown token".
                AsyncError::Unauthorized(detail) => assert_eq!(detail, GENERIC_FAILURE),
                other => panic!("expected Unauthorized, got {other:?}"),
            }
        }
    }

    #[tokio::test]
    async fn issues_no_sessions_and_serves_no_login_form() {
        let p = provider("alice:board:t-alice");
        assert!(!p.supports_login());
        match p.login("alice", "t-alice").await.unwrap_err() {
            AsyncError::Unauthorized(_) => {}
            other => panic!("expected Unauthorized, got {other:?}"),
        }
        assert!(p.health().await.is_ok());
    }

    #[test]
    fn info_identifies_the_plugin() {
        let info = provider("alice:board:t1").info();
        assert_eq!(info.id, PROVIDER_ID);
        assert_eq!(info.name, "API tokens");
        assert_eq!(info.kind, PluginKind::Auth);
        assert!(!info.version.is_empty());
    }

    #[test]
    fn from_config_reads_the_named_environment_variable() {
        // A test-local variable name, so parallel tests cannot collide.
        const VAR: &str = "EVERASYNC_TEST_TOKENS_FROM_CONFIG";
        std::env::set_var(VAR, "alice:board:env-token");
        let section: PluginSection =
            ever_async_core::toml::from_str(&format!("tokens_env = \"{VAR}\"\n"))
                .expect("section should parse");
        let p = TokenAuthProvider::from_config(&section).expect("should build");
        assert_eq!(p.token_count(), 1);
        assert!(p.lookup(b"env-token").is_some());

        // A section without `tokens_env` is a loud config failure.
        let empty: PluginSection =
            ever_async_core::toml::from_str("").expect("section should parse");
        let message = config_message(TokenAuthProvider::from_config(&empty).unwrap_err());
        assert!(message.contains("tokens_env"), "{message}");
        std::env::remove_var(VAR);
    }

    #[test]
    fn generated_tokens_are_prefixed_long_and_unpredictable() {
        let token = generate_token();
        assert!(token.starts_with(TOKEN_PREFIX), "{token}");

        let body = &token[TOKEN_PREFIX.len()..];
        assert_eq!(body.len(), TOKEN_ENTROPY_BYTES);
        assert!(
            body.bytes().all(|b| TOKEN_ALPHABET.contains(&b)),
            "unexpected character in {body}"
        );
        // No `:` can appear, so a generated token never breaks entry parsing.
        assert!(!token.contains(':'));

        // 64 draws must all differ, and must not be a constant string.
        let mut seen = std::collections::HashSet::new();
        for _ in 0..64 {
            assert!(seen.insert(generate_token()), "generated a duplicate token");
        }
        // Sanity check on spread: 64 tokens should not all share a first byte.
        let distinct_first: std::collections::HashSet<u8> = seen
            .iter()
            .filter_map(|t| t.as_bytes().get(TOKEN_PREFIX.len()).copied())
            .collect();
        assert!(distinct_first.len() > 4, "suspiciously low entropy");
    }

    #[test]
    fn a_generated_token_round_trips_through_an_entry() {
        let secret = generate_token();
        let p = provider(&format!("ci:operator:{secret}"));
        assert!(p.lookup(secret.as_bytes()).is_some());
        assert!(p.lookup(b"evasync_wrong").is_none());
    }

    #[test]
    fn the_provider_never_debug_prints_a_secret() {
        let p = provider("alice:board:t-alice-secret");
        let shown = format!("{p:?}");
        assert!(!shown.contains("t-alice-secret"), "leaked: {shown}");
        assert!(shown.contains("redacted"), "{shown}");
    }
}
