//! OAuth 2.0 / OpenID Connect single sign-on — Slack, Discord, GitHub, Google
//! and Ever Gauzy.
//!
//! This is the auth provider a **SaaS** deployment runs: people sign in with an
//! account they already have, and each login arrives carrying a verified email
//! and — for Slack and Ever Gauzy — the id of the workspace they came from,
//! which is how a login resolves to a tenant with no picker in the way.
//!
//! Like every auth provider here it is **optional and off by default**. A
//! company self-hosting on a private network configures nothing, stays in
//! [`ever_async_core::AuthMode::LocalTrusted`], and never meets any of this.
//!
//! ## Configuration
//!
//! ```toml
//! [auth]
//! mode = "authenticated"
//! provider = "oauth"
//!
//! [auth.providers.oauth]
//! base_url = "https://async.ever.co"        # used to build the callback URLs
//! allowed_domains = ["ever.co"]             # see the warning below
//! session_ttl_secs = 604800                 # optional, 7 days, clamped 300..=2592000
//! # enabled = ["slack", "google"]           # optional; default is "all configured"
//!
//! [auth.providers.oauth.slack]
//! client_id = "1234.5678"
//! client_secret_env = "EVERASYNC_SLACK_CLIENT_SECRET"
//!
//! [auth.providers.oauth.google]
//! client_id = "…apps.googleusercontent.com"
//! client_secret_env = "EVERASYNC_GOOGLE_CLIENT_SECRET"
//!
//! [auth.providers.oauth.gauzy]
//! base_url = "https://api.gauzy.co"        # optional, this is the default
//! client_id = "gauzy_…"                    # issued by POST /api/oauth/clients
//! client_secret_env = "EVERASYNC_GAUZY_CLIENT_SECRET"
//! ```
//!
//! Each identity provider is configured and enabled on its own: a section turns
//! one on, `enabled = false` inside a section turns it back off without losing
//! the credentials, and the top-level `enabled` list — when present — restricts
//! the set further. Client **secrets** are never written in the file; the
//! `client_secret_env` key names the environment variable holding one, exactly
//! like every other plugin.
//!
//! `base_url` is accepted **only** by `gauzy`, because Gauzy is the only one of
//! the five that is software a customer can deploy themselves; the other four
//! each have exactly one deployment on the internet and their endpoints are
//! constants. A `base_url` on any other section is a startup error rather than
//! a key that quietly does nothing.
//!
//! ## 🛑 Ever Gauzy: the token is opaque, and no signing key is configurable
//!
//! Gauzy signs its access tokens **HS256 with a single global secret**. Any
//! holder of that secret can *mint* a token for any user in any Gauzy tenant,
//! so Ever Async must never hold one — which rules out verifying a Gauzy token
//! locally, however convenient that would be.
//!
//! So this crate does not. A Gauzy access token is used exactly once, as a
//! bearer against Gauzy's own API, and whatever Gauzy answers *is* the
//! identity. There is no signature check, no JWT decode (not even an
//! unverified one for a "hint"), and **no config key anywhere that names a
//! signing key** — one carrying that shape is refused at startup with an
//! explanation rather than ignored. Two things fall out of it for free:
//! a revoked Gauzy token stops working here immediately instead of remaining
//! valid until it expires, and a Gauzy security incident cannot become an
//! Ever Async one.
//!
//! The identity Gauzy returns carries its **`tenantId`** in
//! [`OAuthIdentity::workspace`], which is what binds a Gauzy tenant to an
//! Ever Async tenant — the same no-picker path a Slack team id takes.
//!
//! ## ⚠ `allowed_domains`, and why an empty list is a real decision
//!
//! With no allowlist, "Sign in with Google" means **anyone on earth with a
//! Google account can complete the flow**. There is no misconfiguration
//! involved — that is what a public identity provider is.
//!
//! Whether that is correct depends entirely on whether tenancy is doing its
//! job:
//!
//! - **SaaS: an empty list is the intended setting.** A stranger who signs up
//!   lands in their own empty tenant and can reach nothing but their own rows,
//!   because isolation is enforced in the storage layer. Open registration is
//!   the product.
//! - **Single-tenant self-hosted: an empty list is almost certainly a mistake.**
//!   If every successful login is mapped into the one existing tenant, an open
//!   allowlist hands a stranger the charter and the channel policies. Set
//!   `allowed_domains = ["your-company.example"]`.
//!
//! This crate does not guess which shape it is in. It applies the allowlist if
//! there is one, allows every domain if there is not, and logs a warning at
//! startup when the list is empty so the choice is at least visible. Matching
//! is on the full domain after the `@`, case-insensitively; subdomains are not
//! implied (`ever.co` does not admit `mail.ever.co`).
//!
//! ## What speaks the protocol, and what stays here
//!
//! The authorization-code transport is the [`oauth2`] crate's: composing the
//! authorize URL, minting and echoing the CSRF `state`, the PKCE `S256`
//! challenge, and the code→token exchange with its form encoding and client
//! authentication. Nothing about *that* is worth hand-rolling, and a crate that
//! many deployments read is a better place for it than this file.
//!
//! What stays here is everything the RFC does not describe: the endpoint and
//! scope table, whether a given provider tolerates PKCE at all, reading a token
//! response from a provider that reports failure with HTTP 200
//! ([`recover_token`]), the profile fetch, and mapping a profile to an
//! [`OAuthIdentity`]. Those are per-provider facts, not protocol.
//!
//! 🛑 **`openidconnect` is deliberately not used**, even for the two providers
//! that are OpenID Connect. Its client is built around *verifying an ID token*
//! — it wants an issuer, a JWKS and a signing algorithm — and this crate's one
//! non-negotiable rule is that it never verifies or decodes a provider's token
//! (see the Ever Gauzy section above). Identity here comes from calling the
//! provider's userinfo endpoint with an opaque bearer, which is a plain HTTP
//! GET. Adopting it would mean either introducing the token-verification path
//! this crate exists to refuse, or carrying a dependency for two of five
//! providers and using none of what makes it that crate.
//!
//! ## Where the tenant comes from — and where it must not
//!
//! [`OAuthProvider::exchange`] returns an [`OAuthIdentity`] and stops. It does
//! **not** decide a tenant, because a tenant is not something an identity
//! provider knows: the server resolves one by looking up the
//! [`ever_async_core::WorkspaceBinding`] for `identity.workspace` in storage,
//! or by creating a fresh tenant on first signup, then builds the
//! [`Principal`] and calls [`OAuthProvider::mint_session`].
//!
//! A tenant id must never be read from a request parameter, header or body on
//! the way through — a caller who can name their tenant can name someone
//! else's, which is an authorization bug rather than a feature.
//!
//! ## What is deliberately not leaked
//!
//! Every failure in the whole flow — unknown state, replayed state, expired
//! state, refused code, unreachable identity provider, unverified email,
//! disallowed domain, unknown session token — returns one
//! [`AsyncError::Unauthorized`] carrying the same generic message. Which one it
//! really was goes to `tracing` and nowhere else. Authorization codes, access
//! tokens, client secrets, session tokens and PKCE verifiers are never logged,
//! never formatted into an error, and never rendered by `Debug`.
//!
//! ## Sessions are per-process
//!
//! The session and pending-state stores are in-memory maps, like `auth-local`'s:
//! a restart logs everyone out and a second replica does not see the first
//! one's sessions. That is fine while Ever Async runs a single writer; when it
//! stops being, both move into [`ever_async_core::Storage`] and the surface
//! here does not have to change.

use std::collections::HashMap;
use std::time::Duration;

use chrono::Utc;
use dashmap::DashMap;
use ever_async_core::{
    async_trait, section_bool, section_int, section_secret, section_str, AsyncError, AuthProvider,
    Credential, IssuedSession, PluginInfo, PluginKind, PluginSection, Principal, Result,
};
use oauth2::basic::{BasicClient, BasicErrorResponse};
use oauth2::{
    AuthType, AuthUrl, AuthorizationCode, ClientId, ClientSecret, CsrfToken, EndpointNotSet,
    EndpointSet, PkceCodeChallenge, PkceCodeVerifier, RedirectUrl, RequestTokenError, Scope,
    TokenResponse, TokenUrl,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;

mod crypto;
mod providers;

/// An [`oauth2`] client with both endpoints of the authorization-code flow set.
///
/// The five type parameters are that crate's compile-time record of which
/// endpoints a client has: only the authorization and token endpoints are ever
/// configured here, because this is an identity flow — nothing introspects,
/// revokes, or runs a device grant.
type ConfiguredClient =
    BasicClient<EndpointSet, EndpointNotSet, EndpointNotSet, EndpointNotSet, EndpointSet>;

pub use providers::{
    ProviderKind, GAUZY_DEFAULT_BASE_URL, GAUZY_TENANT_ID_FIELD, SLACK_TEAM_ID_CLAIM,
};

/// Registry id of this provider, as written in `[auth] provider = "…"`.
pub const PROVIDER_ID: &str = "oauth";

/// Prefix on every session token this crate mints, so one is recognisable in a
/// bug report without revealing anything. Shared with `auth-local`, because a
/// session token means the same thing whichever provider issued it.
pub const TOKEN_PREFIX: &str = "evasess_";

/// How long an unused `state` stays valid: 10 minutes, which is long enough for
/// a human to finish a consent screen and short enough that an abandoned login
/// is not a lingering hole.
pub const STATE_TTL_SECS: i64 = 600;

/// Path segment the callback URLs are built under.
const CALLBACK_PATH: &str = "/api/v1/auth/oauth";

/// Entropy in a `state` value, before hex encoding.
const STATE_BYTES: usize = 32;
/// Entropy in a session token, before hex encoding.
const TOKEN_BYTES: usize = 32;
/// Entropy in a PKCE `code_verifier`, before base64url encoding.
const PKCE_VERIFIER_BYTES: usize = 32;

/// Session lifetime when the section does not set `session_ttl_secs`: 7 days.
const DEFAULT_SESSION_TTL_SECS: i64 = 604_800;
/// Floor for `session_ttl_secs` (5 minutes).
const MIN_SESSION_TTL_SECS: i64 = 300;
/// Ceiling for `session_ttl_secs` (30 days).
const MAX_SESSION_TTL_SECS: i64 = 2_592_000;

/// Ceiling on logins in flight at once.
///
/// Starting a login is unauthenticated by definition, so without a bound anyone
/// could grow this map until the process dies. Expired entries are swept first,
/// so reaching the cap means 10 000 real logins started inside 10 minutes.
const MAX_PENDING_STATES: usize = 10_000;

/// Every network call this crate makes is bounded by these.
const HTTP_TIMEOUT: Duration = Duration::from_secs(10);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

/// The one sentence any failure in this crate produces. Nothing about *why*.
pub(crate) const GENERIC_FAILURE: &str = "invalid credentials";

/// Config keys that would mean holding a provider's **token-signing** key.
///
/// There is no such setting, and there must never be one. A key of this shape
/// is refused at startup with an explanation rather than quietly ignored: an
/// operator who wrote it believed Ever Async would verify tokens locally, and
/// they need to be told it does not — before they paste the most dangerous
/// secret Ever Gauzy has into a config file and consider the job done.
///
/// Matching also covers the `_env` suffix every other secret here uses, so
/// `jwt_secret_env` is caught alongside `jwt_secret`.
const REFUSED_SIGNING_KEYS: [&str; 3] = ["jwt_secret", "signing_key", "token_secret"];

/// Record why a credential was refused, and return the answer everyone gets.
///
/// The reason reaches the operator's logs; the caller gets [`GENERIC_FAILURE`]
/// and can therefore not tell a replayed state from an unverified email from a
/// provider outage.
pub(crate) fn reject(provider: &str, reason: &str) -> AsyncError {
    tracing::debug!(provider, reason, "oauth: rejected");
    AsyncError::Unauthorized(GENERIC_FAILURE.to_string())
}

/// A verified person, as the identity provider describes them.
///
/// This is the *output* of the login flow and the *input* to whatever the
/// server does about tenants. It carries no tokens: the access token is used to
/// read the profile and then dropped, because this is an identity flow and
/// nothing here needs standing access to the platform.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OAuthIdentity {
    /// Registry id of the identity provider: `"slack"`, `"discord"`,
    /// `"github"`, `"google"`.
    pub provider: String,
    /// The provider's stable id for this person. Stable across email and
    /// display-name changes, which is why accounts key off it.
    pub subject: String,
    /// A **verified** email address. An unverified one never gets this far.
    pub email: String,
    /// Best available human name, falling back to the email.
    pub display_name: String,
    /// The workspace this login came from — a Slack team id, or an Ever Gauzy
    /// `tenantId`.
    ///
    /// This is what lets a login resolve to a tenant: look it up as a
    /// [`ever_async_core::WorkspaceBinding`] keyed by
    /// `(provider, workspace)`. `None` for providers that have no such
    /// concept, and for a response that carried no workspace of its own.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<String>,
}

impl OAuthIdentity {
    /// A stable user id for [`Principal::user_id`]: `"<provider>:<subject>"`.
    ///
    /// Namespaced by provider on purpose — GitHub user `1234567` and a Discord
    /// snowflake could otherwise collide, and two different people signing in
    /// through two different providers must never become one account by
    /// accident. Linking identities is a deliberate act, not a coincidence of
    /// numbering.
    pub fn user_id(&self) -> String {
        format!("{}:{}", self.provider, self.subject)
    }
}

/// Credentials for one identity provider.
///
/// Implements neither `Debug` nor `Display`: it holds a client secret.
struct ProviderCredentials {
    client_id: String,
    client_secret: String,
    /// Whether to send PKCE parameters — defaults to
    /// [`ProviderKind::supports_pkce`], overridable per deployment.
    pkce: bool,
    /// Origin this provider's endpoints hang off, for a provider that can be
    /// deployed more than once. `None` uses
    /// [`ProviderKind::default_base_url`], and is the only possibility for the
    /// four providers that have no such concept.
    base_url: Option<String>,
    /// Origin **every** one of this provider's endpoints is rewritten onto,
    /// paths untouched. See [`OAuthConfig::with_endpoint_origin`].
    endpoint_origin: Option<String>,
}

impl ProviderCredentials {
    /// The URL this deployment actually calls for one of `kind`'s table
    /// endpoints.
    ///
    /// An explicit endpoint origin wins; with none, `base_url` still means
    /// exactly what it always did — a rebase only Gauzy has a concept for.
    fn endpoint(&self, kind: ProviderKind, endpoint: &str) -> String {
        match self.endpoint_origin.as_deref() {
            Some(origin) => rebase_origin(origin, endpoint),
            None => kind.endpoint_on(endpoint, self.base_url.as_deref()),
        }
    }
}

/// Everything [`OAuthProvider`] needs, separated from the running state so it
/// can be built either from a TOML section or programmatically.
///
/// The programmatic path matters for SaaS: per-tenant client credentials arrive
/// at runtime from storage when someone installs the app, long after the
/// process read its config file.
#[derive(Default)]
pub struct OAuthConfig {
    base_url: String,
    allowed_domains: Vec<String>,
    session_ttl_secs: Option<i64>,
    providers: HashMap<ProviderKind, ProviderCredentials>,
}

// Manual impl: a derived one would print client secrets.
impl std::fmt::Debug for OAuthConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut enabled: Vec<&str> = self.providers.keys().map(|kind| kind.id()).collect();
        enabled.sort_unstable();
        f.debug_struct("OAuthConfig")
            .field("base_url", &self.base_url)
            .field("allowed_domains", &self.allowed_domains)
            .field("session_ttl_secs", &self.session_ttl_secs)
            .field("providers", &enabled)
            .finish()
    }
}

impl OAuthConfig {
    /// Start a configuration for a deployment served at `base_url`.
    ///
    /// `base_url` is the public origin of the API host
    /// (`https://async.ever.co`); callback URLs are built from it by
    /// [`OAuthProvider::callback_url`]. A trailing slash is trimmed.
    pub fn new(base_url: impl Into<String>) -> Self {
        Self {
            base_url: base_url.into().trim_end_matches('/').to_string(),
            ..Self::default()
        }
    }

    /// Enable one identity provider with its client credentials.
    ///
    /// The secret is whatever the provider's developer console issued. It is
    /// stored in memory and never logged, formatted or serialized.
    pub fn with_provider(
        mut self,
        kind: ProviderKind,
        client_id: impl Into<String>,
        client_secret: impl Into<String>,
    ) -> Self {
        self.providers.insert(
            kind,
            ProviderCredentials {
                client_id: client_id.into(),
                client_secret: client_secret.into(),
                pkce: kind.supports_pkce(),
                base_url: None,
                endpoint_origin: None,
            },
        );
        self
    }

    /// Override whether PKCE parameters are sent to `kind`. No effect if that
    /// provider is not configured.
    pub fn with_pkce(mut self, kind: ProviderKind, pkce: bool) -> Self {
        if let Some(credentials) = self.providers.get_mut(&kind) {
            credentials.pkce = pkce;
        }
        self
    }

    /// Point `kind` at a specific deployment of itself — a self-hosted Ever
    /// Gauzy rather than `api.gauzy.co`.
    ///
    /// Only meaningful for a provider with a
    /// [`ProviderKind::default_base_url`]; ignored for the four that are single
    /// hosted services, and for a provider that is not configured. A trailing
    /// slash is trimmed so the joined endpoint never grows a double one.
    pub fn with_base_url(mut self, kind: ProviderKind, base_url: impl Into<String>) -> Self {
        if kind.default_base_url().is_none() {
            return self;
        }
        if let Some(credentials) = self.providers.get_mut(&kind) {
            credentials.base_url = Some(base_url.into().trim_end_matches('/').to_string());
        }
        self
    }

    /// Serve **every** one of `kind`'s endpoints from `origin`, keeping each
    /// path exactly as [`ProviderKind`]'s table has it.
    ///
    /// The escape hatch for a provider that is not where the constants say it
    /// is. Two callers need it:
    ///
    /// - A self-hoster whose identity provider answers the same paths on
    ///   another origin — an enterprise instance, or an outbound egress proxy
    ///   that terminates the provider's hostname. [`Self::with_base_url`] is
    ///   the narrower, config-visible version of this and covers only Gauzy,
    ///   because Gauzy is the only one of the five whose *whole product* is
    ///   deployable; this one makes no such claim and simply moves the origin.
    /// - An integration test standing up a stub identity provider on
    ///   `127.0.0.1`. That is the only way the callback half of the flow —
    ///   code exchange, profile fetch, tenant resolution, session mint — is
    ///   ever executed without a real OAuth application, which is why this is
    ///   ordinary public API rather than `#[cfg(test)]`: an integration test
    ///   is a separate crate and cannot see a `cfg(test)` item.
    ///
    /// Ignored for a provider that is not configured. A trailing slash is
    /// trimmed so no endpoint grows a double one.
    ///
    /// 🛑 The whole flow — including presenting the client secret at the token
    /// endpoint — then happens against `origin`. It is a deployment decision
    /// and must never be derived from anything a request carried.
    /// [`OAuthProvider::from_config`] deliberately reads no key that sets it:
    /// a `base_url` on any section but `gauzy` stays a startup error, because
    /// an operator writing one into TOML has misunderstood something, whereas
    /// a caller assembling an [`OAuthConfig`] in code has said what they mean.
    pub fn with_endpoint_origin(mut self, kind: ProviderKind, origin: impl Into<String>) -> Self {
        if let Some(credentials) = self.providers.get_mut(&kind) {
            credentials.endpoint_origin = Some(origin.into().trim_end_matches('/').to_string());
        }
        self
    }

    /// Restrict logins to these email domains. An empty list means **no
    /// restriction** — read the module docs before choosing that.
    pub fn with_allowed_domains<I, S>(mut self, domains: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        self.allowed_domains = domains
            .into_iter()
            .map(|domain| normalize_domain(domain.as_ref()))
            .filter(|domain| !domain.is_empty())
            .collect();
        self
    }

    /// Lifetime of a minted session, clamped to `300..=2_592_000` seconds.
    pub fn with_session_ttl_secs(mut self, seconds: i64) -> Self {
        self.session_ttl_secs = Some(seconds);
        self
    }

    /// Reject a configuration that could not possibly work, loudly, at boot.
    fn validate(&self) -> Result<()> {
        if !(self.base_url.starts_with("https://") || self.base_url.starts_with("http://")) {
            return Err(AsyncError::Config(format!(
                "`base_url` must be an absolute http(s) URL, got `{}`",
                self.base_url
            )));
        }
        if self.providers.is_empty() {
            return Err(AsyncError::Config(
                "the oauth auth provider has no identity providers enabled — add at least one \
                 `[auth.providers.oauth.<slack|discord|github|google|gauzy>]` section, or every \
                 login would be refused"
                    .to_string(),
            ));
        }
        for (kind, credentials) in &self.providers {
            if credentials.client_id.trim().is_empty() {
                return Err(AsyncError::Config(format!(
                    "`[auth.providers.oauth.{kind}]` has an empty `client_id`"
                )));
            }
            if credentials.client_secret.is_empty() {
                return Err(AsyncError::Config(format!(
                    "`[auth.providers.oauth.{kind}]` resolved an empty client secret — the \
                     environment variable named by `client_secret_env` is set but blank"
                )));
            }
            // A `base_url` that is not an absolute origin would send the whole
            // flow — including the client secret — somewhere unintended.
            if let Some(base_url) = &credentials.base_url {
                if !(base_url.starts_with("https://") || base_url.starts_with("http://")) {
                    return Err(AsyncError::Config(format!(
                        "`[auth.providers.oauth.{kind}] base_url` must be an absolute http(s) \
                         URL, got `{base_url}`"
                    )));
                }
            }
            // Same reasoning, and the same danger: this one moves the token
            // endpoint too, which is where the client secret is presented.
            if let Some(origin) = &credentials.endpoint_origin {
                if !(origin.starts_with("https://") || origin.starts_with("http://")) {
                    return Err(AsyncError::Config(format!(
                        "the endpoint origin for `{kind}` must be an absolute http(s) origin, \
                         got `{origin}`"
                    )));
                }
            }
        }
        Ok(())
    }
}

/// A login that has been started but not yet completed.
///
/// `Debug` is implemented by hand below so the PKCE verifier — which is a
/// secret for as long as the login is open — cannot reach a log line.
struct PendingState {
    provider: ProviderKind,
    /// The callback the browser was told to come back to. Re-checked at
    /// exchange time so a code cannot be redeemed against a different one.
    redirect_uri: String,
    /// PKCE verifier, when this provider uses PKCE. Never logged.
    verifier: Option<String>,
    expires_at: i64,
}

impl std::fmt::Debug for PendingState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PendingState")
            .field("provider", &self.provider)
            .field("redirect_uri", &self.redirect_uri)
            .field("pkce", &self.verifier.is_some())
            .field("expires_at", &self.expires_at)
            .finish()
    }
}

/// A live session minted after a successful exchange.
struct Session {
    /// Kept alongside the map key so the accept/reject comparison can be
    /// constant-time rather than a plain hash-map hit.
    token: String,
    principal: Principal,
    expires_at: i64,
}

/// [`AuthProvider`] implementing browser SSO against up to four platforms.
///
/// Build it from an `[auth.providers.oauth]` section with
/// [`OAuthProvider::from_config`], or programmatically with
/// [`OAuthProvider::new`].
pub struct OAuthProvider {
    config: OAuthConfig,
    session_ttl_secs: i64,
    http: reqwest::Client,
    states: DashMap<String, PendingState>,
    sessions: DashMap<String, Session>,
}

// Manual impl: a derived one would print client secrets, live session tokens
// and PKCE verifiers.
impl std::fmt::Debug for OAuthProvider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OAuthProvider")
            .field("config", &self.config)
            .field("session_ttl_secs", &self.session_ttl_secs)
            .field("pending_logins", &self.states.len())
            .field("sessions", &self.sessions.len())
            .finish()
    }
}

impl OAuthProvider {
    /// Build from a validated [`OAuthConfig`].
    pub fn new(config: OAuthConfig) -> Result<Self> {
        config.validate()?;

        let session_ttl_secs = match config.session_ttl_secs {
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

        let http = reqwest::Client::builder()
            .timeout(HTTP_TIMEOUT)
            .connect_timeout(CONNECT_TIMEOUT)
            // GitHub rejects API calls that arrive without a User-Agent.
            .user_agent(concat!("ever-async/", env!("CARGO_PKG_VERSION")))
            .build()
            .map_err(|e| AsyncError::Http(format!("build http client: {e}")))?;

        let mut enabled: Vec<&str> = config.providers.keys().map(|kind| kind.id()).collect();
        enabled.sort_unstable();
        if config.allowed_domains.is_empty() {
            // Correct for SaaS, near-certainly wrong for a single-tenant
            // self-host. Either way the operator should have decided it, so
            // make the decision visible in the startup log.
            tracing::warn!(
                providers = ?enabled,
                "oauth sign-in is enabled with no `allowed_domains`: anyone with an account at \
                 one of these providers can complete a login. Intended for SaaS, where a new \
                 signup lands in its own empty tenant; set `allowed_domains` for a \
                 single-tenant deployment."
            );
        } else {
            tracing::info!(
                providers = ?enabled,
                domains = config.allowed_domains.len(),
                "oauth auth provider configured"
            );
        }

        Ok(Self {
            config,
            session_ttl_secs,
            http,
            states: DashMap::new(),
            sessions: DashMap::new(),
        })
    }

    /// Build from an `[auth.providers.oauth]` section.
    ///
    /// Reads `base_url` (required), the optional `allowed_domains`,
    /// `session_ttl_secs` and `enabled` list, then one sub-section per identity
    /// provider. Client secrets come from the environment via
    /// `client_secret_env`, never from the file.
    ///
    /// Fails with [`AsyncError::Config`] for anything an operator can fix:
    /// a missing `base_url`, an unknown provider name, an `enabled` entry with
    /// no matching section, a missing `client_id`, an unset secret variable, or
    /// no enabled provider at all.
    pub fn from_config(section: &PluginSection) -> Result<Self> {
        let base_url = section_str(section, "base_url").ok_or_else(|| {
            AsyncError::Config(
                "`[auth.providers.oauth]` needs `base_url` — the public origin of this \
                 deployment, used to build each provider's callback URL"
                    .to_string(),
            )
        })?;

        let mut config = OAuthConfig::new(base_url);
        if let Some(domains) = string_array(section, "allowed_domains")? {
            config = config.with_allowed_domains(domains);
        }
        if let Some(seconds) = section_int(section, "session_ttl_secs") {
            config = config.with_session_ttl_secs(seconds);
        }

        // An explicit `enabled` list, when present, restricts the providers
        // that sections would otherwise switch on.
        let allowlist = match string_array(section, "enabled")? {
            None => None,
            Some(names) => {
                let mut kinds = Vec::with_capacity(names.len());
                for name in names {
                    let kind = ProviderKind::from_id(&name).ok_or_else(|| {
                        AsyncError::Config(format!(
                            "`[auth.providers.oauth] enabled` names unknown provider `{name}` — \
                             use slack, discord, github, google or gauzy"
                        ))
                    })?;
                    kinds.push(kind);
                }
                Some(kinds)
            }
        };

        // Catch a typo'd section (`[auth.providers.oauth.gogle]`) instead of
        // silently serving one fewer login button than the operator expects.
        for (key, value) in section {
            if value.as_table().is_some() && ProviderKind::from_id(key).is_none() {
                return Err(AsyncError::Config(format!(
                    "`[auth.providers.oauth.{key}]` is not a known identity provider — use \
                     slack, discord, github, google or gauzy"
                )));
            }
        }

        for kind in ProviderKind::ALL {
            let Some(table) = section.get(kind.id()).and_then(|value| value.as_table()) else {
                if allowlist.as_ref().is_some_and(|list| list.contains(&kind)) {
                    return Err(AsyncError::Config(format!(
                        "`[auth.providers.oauth] enabled` lists `{kind}` but there is no \
                         `[auth.providers.oauth.{kind}]` section with its client credentials"
                    )));
                }
                continue;
            };

            if section_bool(table, "enabled") == Some(false) {
                tracing::info!(provider = kind.id(), "oauth provider disabled by config");
                continue;
            }
            if allowlist.as_ref().is_some_and(|list| !list.contains(&kind)) {
                tracing::info!(
                    provider = kind.id(),
                    "oauth provider configured but not in the `enabled` list"
                );
                continue;
            }

            // Before reading anything: refuse a section that tries to hand
            // this crate a token-signing key. See `REFUSED_SIGNING_KEYS`.
            reject_signing_keys(kind, table)?;

            let client_id = section_str(table, "client_id").ok_or_else(|| {
                AsyncError::Config(format!("`[auth.providers.oauth.{kind}]` needs `client_id`"))
            })?;
            let client_secret = section_secret(table, "client_secret")
                .map_err(|e| AsyncError::Config(format!("`[auth.providers.oauth.{kind}]`: {e}")))?;

            config = config.with_provider(kind, client_id, client_secret);
            if let Some(pkce) = section_bool(table, "pkce") {
                config = config.with_pkce(kind, pkce);
            }
            match (section_str(table, "base_url"), kind.default_base_url()) {
                (Some(base_url), Some(_)) => config = config.with_base_url(kind, base_url),
                // A `base_url` on a single-service provider is a
                // misunderstanding, and silently ignoring it would leave an
                // operator convinced they had pointed the flow somewhere.
                (Some(_), None) => {
                    return Err(AsyncError::Config(format!(
                        "`[auth.providers.oauth.{kind}]` sets `base_url`, but {kind} is one \
                         hosted service with fixed endpoints — only `gauzy` can be deployed \
                         more than once and accepts a `base_url`"
                    )));
                }
                (None, _) => {}
            }
        }

        Self::new(config)
    }

    /// Providers a login button should be rendered for, in a stable order.
    pub fn enabled_providers(&self) -> Vec<ProviderKind> {
        ProviderKind::ALL
            .into_iter()
            .filter(|kind| self.config.providers.contains_key(kind))
            .collect()
    }

    /// The callback URL for `provider`, built from the configured `base_url`.
    ///
    /// This is the value to register in the provider's developer console, and
    /// the one to pass to [`OAuthProvider::authorize_url`] and
    /// [`OAuthProvider::exchange`]. Returns [`AsyncError::NotFound`] for a
    /// provider that is not enabled.
    pub fn callback_url(&self, provider: &str) -> Result<String> {
        let kind = self.enabled_kind(provider)?;
        Ok(format!(
            "{}{CALLBACK_PATH}/{}/callback",
            self.config.base_url,
            kind.id()
        ))
    }

    /// Begin a login: returns the URL to send the browser to, and the `state`
    /// that must come back with the code.
    ///
    /// The state is 32 bytes of CSPRNG output, single-use, and valid for
    /// [`STATE_TTL_SECS`]. Where the provider supports it, a PKCE `S256`
    /// challenge is included and the verifier is held against the state.
    ///
    /// The caller stores the returned state wherever it will recognise it on
    /// the way back (a `__Host-` cookie, say) and compares it with the `state`
    /// query parameter before calling [`OAuthProvider::exchange`] — though
    /// `exchange` re-validates it regardless, since that check is what makes
    /// the callback unforgeable.
    pub fn authorize_url(&self, provider: &str, redirect_uri: &str) -> Result<(String, String)> {
        let kind = self.enabled_kind(provider)?;
        let credentials = self.credentials(kind)?;

        self.sweep_expired_states();
        if self.states.len() >= MAX_PENDING_STATES {
            tracing::warn!(
                pending = self.states.len(),
                "oauth: too many logins in flight; refusing to start another"
            );
            return Err(AsyncError::Http(
                "too many logins in flight; try again shortly".to_string(),
            ));
        }

        let state = crypto::random_hex(STATE_BYTES);
        // The verifier is drawn from this crate's own CSPRNG rather than
        // [`PkceCodeChallenge::new_random_sha256`], deliberately: that helper
        // reaches for `rand`'s thread RNG, which **panics** when the OS entropy
        // source is unavailable, and an auth provider that aborts the process on
        // an entropy hiccup is a denial of service (see [`crypto`]). Deriving
        // the `S256` challenge — the part that is actual cryptography — is the
        // crate's, and 32 bytes of base64url is exactly the 43 characters
        // RFC 7636 §4.1 wants, so its length assertion cannot fire.
        let verifier = credentials
            .pkce
            .then(|| crypto::random_urlsafe(PKCE_VERIFIER_BYTES));
        let uses_pkce = verifier.is_some();

        let endpoint = credentials.endpoint(kind, kind.authorize_endpoint());
        let client = self.oauth_client(kind, credentials, redirect_uri)?;
        let mut request = client
            .authorize_url(|| CsrfToken::new(state))
            // One `Scope` carrying the provider's whole scope string: Slack
            // wants its OIDC scopes comma-separated, which is not something a
            // space-joined scope list can express.
            .add_scope(Scope::new(kind.scope().to_string()));
        if let Some(verifier) = verifier.as_deref() {
            request = request.set_pkce_challenge(PkceCodeChallenge::from_code_verifier_sha256(
                &PkceCodeVerifier::new(verifier.to_string()),
            ));
        }

        let (composed, csrf) = request.url();
        let url = render_authorize_url(&endpoint, &composed);
        // The state the crate echoes back is the one the closure minted; taking
        // it from here rather than from the local keeps the round trip honest.
        let state = csrf.secret().clone();

        self.states.insert(
            state.clone(),
            PendingState {
                provider: kind,
                redirect_uri: redirect_uri.to_string(),
                verifier,
                expires_at: Utc::now().timestamp() + STATE_TTL_SECS,
            },
        );
        tracing::debug!(
            provider = kind.id(),
            pkce = uses_pkce,
            "oauth: login started"
        );

        Ok((url, state))
    }

    /// Finish a login: validate and consume the state, redeem the code, read
    /// the profile, and return the verified identity.
    ///
    /// The state is checked **before** any network call, so a replayed or
    /// invented callback costs nothing and reaches no upstream. It must exist,
    /// be unexpired, belong to this provider, and carry the same
    /// `redirect_uri`; it is consumed either way, so a code can be presented
    /// exactly once.
    ///
    /// Every failure — including an identity provider being unreachable — is
    /// the same [`AsyncError::Unauthorized`]: a caller must not be able to tell
    /// a bad code from a broken upstream, because that difference is a probe.
    pub async fn exchange(
        &self,
        provider: &str,
        code: &str,
        state: &str,
        redirect_uri: &str,
    ) -> Result<OAuthIdentity> {
        let kind = self.enabled_kind(provider)?;
        let pending = self.consume_state(kind, state, redirect_uri)?;
        let credentials = self.credentials(kind)?;

        let access_token = self
            .request_token(kind, credentials, redirect_uri, code, &pending)
            .await?;

        // The access token is now used the only way this crate ever uses one:
        // presented back to the provider that issued it. Nothing decodes it,
        // nothing verifies it, and it is dropped when this function returns.
        let profile = self.fetch_profile(kind, credentials, &access_token).await?;
        let emails = match kind.emails_endpoint() {
            Some(url) => {
                let url = credentials.endpoint(kind, url);
                Some(self.fetch_json(kind, &url, &access_token).await?)
            }
            None => None,
        };

        let identity = providers::map_profile(kind, &profile, emails.as_ref())?;
        self.enforce_domain_allowlist(&identity)?;

        tracing::info!(
            provider = kind.id(),
            subject = %identity.subject,
            workspace = ?identity.workspace,
            "oauth: identity verified"
        );
        Ok(identity)
    }

    /// Is this email inside the configured domain allowlist?
    ///
    /// `true` for every address when no allowlist is configured — see the
    /// module docs for why that is a decision and not an oversight.
    pub fn is_email_allowed(&self, email: &str) -> bool {
        if self.config.allowed_domains.is_empty() {
            return true;
        }
        match email.rsplit_once('@') {
            Some((local, domain)) if !local.is_empty() && !domain.is_empty() => {
                // Both sides are normalized, so this is a whole-domain match:
                // `ever.co` admits neither `mail.ever.co` nor `notever.co`.
                self.config
                    .allowed_domains
                    .contains(&normalize_domain(domain))
            }
            // Not an address at all: refuse rather than guess.
            _ => false,
        }
    }

    /// Mint a session for a principal the caller has already decided on.
    ///
    /// This is the seam between "who are you" and "what may you touch". The
    /// server calls it after [`OAuthProvider::exchange`], having resolved the
    /// tenant from the identity's workspace binding (or created one for a new
    /// signup) and chosen the roles. **The tenant on that `Principal` is the
    /// one every later scoped query derives from**, so it must come from
    /// storage — never from anything the browser sent.
    ///
    /// Infallible by construction: the token is CSPRNG output with a documented
    /// fallback, so there is no failure to report.
    pub fn mint_session(&self, principal: Principal) -> IssuedSession {
        let token = format!("{TOKEN_PREFIX}{}", crypto::random_hex(TOKEN_BYTES));
        let expires_at = Utc::now().timestamp() + self.session_ttl_secs;

        self.sweep_expired_sessions();
        self.sessions.insert(
            token.clone(),
            Session {
                token: token.clone(),
                principal: principal.clone(),
                expires_at,
            },
        );

        tracing::info!(
            user_id = %principal.user_id,
            tenant = %principal.tenant,
            expires_at,
            "oauth: session issued"
        );
        IssuedSession {
            token,
            principal,
            expires_at: Some(expires_at),
        }
    }

    /// Drop a session — the logout path. `true` if one was actually removed.
    pub fn revoke_session(&self, token: &str) -> bool {
        let removed = self.sessions.remove(token).is_some();
        tracing::debug!(removed, "oauth: session revoke requested");
        removed
    }

    /// How many sessions are live. For status output; reveals no token.
    pub fn session_count(&self) -> usize {
        self.sessions.len()
    }

    /// How many logins are part-way through. For status output.
    pub fn pending_login_count(&self) -> usize {
        self.states.len()
    }

    // ── internals ─────────────────────────────────────────────────────

    /// Resolve a provider id, insisting it is one this deployment enabled.
    fn enabled_kind(&self, provider: &str) -> Result<ProviderKind> {
        ProviderKind::from_id(provider)
            .filter(|kind| self.config.providers.contains_key(kind))
            .ok_or_else(|| {
                AsyncError::NotFound(format!("oauth provider `{provider}` is not enabled"))
            })
    }

    fn credentials(&self, kind: ProviderKind) -> Result<&ProviderCredentials> {
        self.config
            .providers
            .get(&kind)
            .ok_or_else(|| AsyncError::NotFound(format!("oauth provider `{kind}` is not enabled")))
    }

    /// Validate and consume a pending state. Single-use: the entry is removed
    /// before any of the checks, so a replay finds nothing even if the first
    /// attempt failed later on.
    fn consume_state(
        &self,
        kind: ProviderKind,
        state: &str,
        redirect_uri: &str,
    ) -> Result<PendingState> {
        let Some((_, pending)) = self.states.remove(state) else {
            return Err(reject(
                kind.id(),
                "callback state is unknown, already used, or expired",
            ));
        };
        if pending.expires_at <= Utc::now().timestamp() {
            return Err(reject(kind.id(), "callback state has expired"));
        }
        if pending.provider != kind {
            return Err(reject(
                kind.id(),
                "callback state was issued for a different provider",
            ));
        }
        // Constant-time, because this comparison decides whether a code may be
        // redeemed against a caller-supplied callback.
        if !crypto::ct_eq(&pending.redirect_uri, redirect_uri) {
            return Err(reject(
                kind.id(),
                "callback redirect_uri does not match the one the login started with",
            ));
        }
        Ok(pending)
    }

    /// Refuse an identity whose email is outside the allowlist.
    fn enforce_domain_allowlist(&self, identity: &OAuthIdentity) -> Result<()> {
        if self.is_email_allowed(&identity.email) {
            return Ok(());
        }
        Err(reject(
            &identity.provider,
            "email domain is not in `allowed_domains`",
        ))
    }

    /// Read the profile document, following the provider's fallback when its
    /// documented profile endpoint does not answer with one.
    ///
    /// Only Ever Gauzy has a fallback: `GET /api/auth/authenticated` is a
    /// public route that answers a bare `true`/`false` with HTTP 200 — never a
    /// 401 — so a `false` there is the provider affirmatively refusing the
    /// token and is the end of it, while a `true` means "live token, wrong
    /// endpoint" and the identity comes from `GET /api/user/me`.
    async fn fetch_profile(
        &self,
        kind: ProviderKind,
        credentials: &ProviderCredentials,
        access_token: &str,
    ) -> Result<Value> {
        let url = credentials.endpoint(kind, kind.userinfo_endpoint());
        let first = self.fetch_json(kind, &url, access_token).await?;

        match providers::probe_profile(kind, &first) {
            providers::ProfileProbe::Profile => Ok(first),
            providers::ProfileProbe::Denied => Err(reject(
                kind.id(),
                "the provider reported that this access token is not authenticated",
            )),
            providers::ProfileProbe::TryFallback => match kind.profile_fallback_endpoint() {
                Some(fallback) => {
                    let url = credentials.endpoint(kind, fallback);
                    self.fetch_json(kind, &url, access_token).await
                }
                None => Err(reject(
                    kind.id(),
                    "profile response was not a profile document",
                )),
            },
        }
    }

    /// An [`oauth2`] client for one provider, aimed at this deployment's
    /// endpoints.
    ///
    /// Built per call rather than held: it borrows nothing, costs a few string
    /// clones, and keeping the client secret out of a long-lived struct is one
    /// less place it can be reached from.
    ///
    /// Both endpoints come from [`ProviderCredentials::endpoint`], so a
    /// [`OAuthConfig::with_base_url`] rebase or a
    /// [`OAuthConfig::with_endpoint_origin`] move carries into the crate
    /// unchanged — and the client is complete either way round, rather than
    /// correct only for the one call about to be made.
    fn oauth_client(
        &self,
        kind: ProviderKind,
        credentials: &ProviderCredentials,
        redirect_uri: &str,
    ) -> Result<ConfiguredClient> {
        let auth_endpoint = credentials.endpoint(kind, kind.authorize_endpoint());
        let token_endpoint = credentials.endpoint(kind, kind.token_endpoint());
        // Every deployment here is a *confidential* client with a secret, and
        // the secret goes in the form body rather than an `Authorization: Basic`
        // header. That is what these five providers have always been sent, and
        // RFC 6749 §2.3.1 lets a server support either — so switching would be
        // a wire change with nothing to gain and a Slack/Gauzy outage to lose.
        let client = BasicClient::new(ClientId::new(credentials.client_id.clone()))
            .set_client_secret(ClientSecret::new(credentials.client_secret.clone()))
            .set_auth_type(AuthType::RequestBody)
            .set_auth_uri(AuthUrl::new(auth_endpoint).map_err(|e| {
                // The URL itself is not echoed: for a self-hosted provider it is
                // an operator's internal hostname. Never the secret, either.
                AsyncError::Config(format!(
                    "the authorization endpoint configured for `{kind}` is not a usable URL: {e}"
                ))
            })?)
            .set_token_uri(TokenUrl::new(token_endpoint).map_err(|e| {
                AsyncError::Config(format!(
                    "the token endpoint configured for `{kind}` is not a usable URL: {e}"
                ))
            })?)
            .set_redirect_uri(RedirectUrl::new(redirect_uri.to_string()).map_err(|e| {
                AsyncError::Config(format!(
                    "the callback URL built for `{kind}` is not a usable URL: {e}"
                ))
            })?);
        Ok(client)
    }

    /// Redeem the authorization code. The request body carries the client
    /// secret and the response carries the access token, so neither is ever
    /// logged — only the provider's own error code is.
    ///
    /// The request is composed and sent by [`oauth2`]: `grant_type`, `code`,
    /// `redirect_uri`, the client credentials and — where the provider takes one
    /// — `code_verifier`, form-encoded, with `Accept: application/json`.
    /// Reading the *answer* stays here, because three of these five providers
    /// report failure in ways RFC 6749 does not describe; see
    /// [`recover_token`].
    async fn request_token(
        &self,
        kind: ProviderKind,
        credentials: &ProviderCredentials,
        redirect_uri: &str,
        code: &str,
        pending: &PendingState,
    ) -> Result<String> {
        let client = self.oauth_client(kind, credentials, redirect_uri)?;
        let mut request = client.exchange_code(AuthorizationCode::new(code.to_string()));
        if let Some(verifier) = pending.verifier.as_deref() {
            request = request.set_pkce_verifier(PkceCodeVerifier::new(verifier.to_string()));
        }

        match request.request_async(&self.http).await {
            Ok(response) => Ok(response.access_token().secret().clone()),
            Err(error) => recover_token(kind, error),
        }
    }

    /// Read a profile document with the access token.
    async fn fetch_json(&self, kind: ProviderKind, url: &str, access_token: &str) -> Result<Value> {
        let response = self
            .http
            .get(url)
            .bearer_auth(access_token)
            .header(reqwest::header::ACCEPT, kind.accept_header())
            .send()
            .await
            .map_err(|e| {
                tracing::warn!(provider = kind.id(), error = %e, "oauth: profile request failed");
                unauthorized()
            })?;

        let status = response.status();
        if !status.is_success() {
            return Err(reject(
                kind.id(),
                &format!("profile request returned {status}"),
            ));
        }
        response.json::<Value>().await.map_err(|e| {
            tracing::warn!(provider = kind.id(), error = %e, "oauth: profile was not json");
            unauthorized()
        })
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
            return Err(reject(PROVIDER_ID, "unknown session token"));
        };
        if expires_at <= Utc::now().timestamp() {
            // Lazy eviction: a dead session is dropped the moment anyone tries
            // to use it, so the store does not accumulate corpses.
            self.sessions.remove(presented);
            return Err(reject(PROVIDER_ID, "expired session token"));
        }
        // The map probe above is an ordinary hash lookup. A 256-bit random
        // token leaves nothing to guess, but the equality the decision rests on
        // is still constant-time so it cannot be turned into an oracle.
        if !crypto::ct_eq(presented, &stored) {
            return Err(reject(PROVIDER_ID, "session token mismatch"));
        }
        Ok(principal)
    }

    fn sweep_expired_states(&self) {
        let now = Utc::now().timestamp();
        self.states.retain(|_, pending| pending.expires_at > now);
    }

    fn sweep_expired_sessions(&self) {
        let now = Utc::now().timestamp();
        self.sessions.retain(|_, session| session.expires_at > now);
    }
}

#[async_trait]
impl AuthProvider for OAuthProvider {
    fn info(&self) -> PluginInfo {
        PluginInfo::new(
            PROVIDER_ID,
            "OAuth SSO",
            env!("CARGO_PKG_VERSION"),
            PluginKind::Auth,
        )
    }

    /// Verifies session tokens this crate minted, presented as a bearer token
    /// or a cookie. `Basic` is refused: there is no password in this flow.
    async fn authenticate(&self, credential: &Credential) -> Result<Principal> {
        match credential {
            Credential::Bearer(token) | Credential::Cookie(token) => {
                self.principal_for_token(token)
            }
            Credential::Basic { .. } => Err(reject(
                PROVIDER_ID,
                "basic credentials are not used by the oauth provider",
            )),
        }
    }

    /// Always `false`: signing in is a redirect to an identity provider, not a
    /// form this server can render. The dashboard shows one button per
    /// [`OAuthProvider::enabled_providers`] entry instead.
    fn supports_login(&self) -> bool {
        false
    }

    /// Nothing to reach out to until someone actually signs in — the identity
    /// providers have no health endpoint worth probing on a timer — so this
    /// only reports the shape of the stores.
    async fn health(&self) -> Result<()> {
        tracing::debug!(
            providers = self.config.providers.len(),
            sessions = self.sessions.len(),
            pending_logins = self.states.len(),
            "oauth auth provider healthy"
        );
        Ok(())
    }
}

/// The single answer every credential failure gets, when there is no extra
/// reason worth recording beyond what has already been logged.
fn unauthorized() -> AsyncError {
    AsyncError::Unauthorized(GENERIC_FAILURE.to_string())
}

/// Read a token endpoint's answer once [`oauth2`] has declined to.
///
/// RFC 6749 says a refused exchange arrives as a 4xx carrying `{"error": …}`.
/// Three of these five providers disagree: **Slack** answers HTTP 200 with
/// `{"ok": false, "error": …}`, **GitHub** answers HTTP 200 with
/// `{"error": …}`, and **Ever Gauzy** answers a NestJS envelope
/// (`{"statusCode": 401, "message": …}`) that carries no `error` field at all.
/// A strict RFC parser cannot classify any of them, so it reports a parse
/// failure — and hands back the raw bytes, which is exactly what
/// [`providers::extract_access_token`] has always read.
///
/// So the transport is the crate's and the per-provider dialect stays here.
/// Two things fall out of routing the parse failure back through the provider
/// table rather than treating it as fatal: the provider's own error *code*
/// still reaches the operator's log, and a token response that is otherwise
/// good but omits a field RFC 6749 requires (`token_type`) is still accepted,
/// exactly as it was before — the presence of a usable `access_token` remains
/// the only signal trusted here.
///
/// Whatever the reason, the caller gets the same [`GENERIC_FAILURE`].
fn recover_token<RE>(
    kind: ProviderKind,
    error: RequestTokenError<RE, BasicErrorResponse>,
) -> Result<String>
where
    RE: std::error::Error + 'static,
{
    match error {
        RequestTokenError::Parse(_, body) => {
            let body: Value = serde_json::from_slice(&body).map_err(|_| {
                // The body is not logged: on a good response it *is* the token.
                reject(kind.id(), "token response was not json")
            })?;
            providers::extract_access_token(kind, &body)
        }
        // A well-formed RFC 6749 refusal. The code (`invalid_grant`,
        // `unauthorized_client`, …) is a diagnostic, not a secret.
        RequestTokenError::ServerResponse(response) => Err(reject(
            kind.id(),
            &format!(
                "token endpoint returned an error (code: {})",
                response.error()
            ),
        )),
        // The identity provider was unreachable, or answered something that is
        // not an OAuth response at all. Indistinguishable to the caller from a
        // bad code, on purpose: that difference is a probe.
        RequestTokenError::Request(e) => {
            tracing::warn!(provider = kind.id(), error = %e, "oauth: token endpoint failed");
            Err(unauthorized())
        }
        RequestTokenError::Other(reason) => Err(reject(
            kind.id(),
            &format!("token exchange failed: {reason}"),
        )),
    }
}

/// Render the authorize URL [`oauth2`] composed, with this crate's encoder.
///
/// `oauth2` builds the query with `application/x-www-form-urlencoded`
/// *serialization*, which writes a space as `+`. Every one of these five
/// authorization servers reads `+` as a space — it is the encoding RFC 6749
/// §3.1 names — but the bytes this crate has always put on the wire
/// percent-encode it as `%20`, and a login URL is the most visible thing here.
/// So the crate decides *which* parameters carry *which* values, and
/// [`encode_form`] renders them, byte for byte as before.
///
/// `endpoint` rather than the composed URL's own origin, because that one has
/// been through a `Url` parse-and-reserialize and this one is the exact string
/// [`ProviderKind`]'s table (or [`OAuthConfig::with_endpoint_origin`]) produced.
fn render_authorize_url(endpoint: &str, composed: &oauth2::url::Url) -> String {
    let pairs: Vec<(String, String)> = composed
        .query_pairs()
        .map(|(key, value)| (key.into_owned(), value.into_owned()))
        .collect();
    let borrowed: Vec<(&str, &str)> = pairs
        .iter()
        .map(|(key, value)| (key.as_str(), value.as_str()))
        .collect();
    // An endpoint that already carried a query had those pairs parsed into
    // `composed` too, so dropping them here loses nothing and doubling them
    // would produce a URL with two `?`.
    let base = match endpoint.split_once('?') {
        Some((base, _)) => base,
        None => endpoint,
    };
    format!("{base}?{}", encode_form(&borrowed))
}

/// `application/x-www-form-urlencoded` rendering, also used to build the query
/// string of an authorize URL.
fn encode_form(params: &[(&str, &str)]) -> String {
    params
        .iter()
        .map(|(key, value)| {
            format!(
                "{}={}",
                urlencoding::encode(key),
                urlencoding::encode(value)
            )
        })
        .collect::<Vec<_>>()
        .join("&")
}

/// `endpoint` with its scheme and authority replaced by `origin`.
///
/// The path — and anything after it — is preserved byte for byte: a provider's
/// paths are the provider's, and only *where* it is served moves. Anything that
/// is not an absolute URL is returned untouched rather than turned into a
/// plausible-looking wrong one.
fn rebase_origin(origin: &str, endpoint: &str) -> String {
    let Some((_scheme, authority_and_path)) = endpoint.split_once("://") else {
        return endpoint.to_string();
    };
    match authority_and_path.find('/') {
        Some(at) => format!("{origin}{}", &authority_and_path[at..]),
        // An endpoint that is a bare origin keeps being one.
        None => origin.to_string(),
    }
}

/// Lower-case a domain and drop a leading `@`, so `"@Ever.co"` and `"ever.co"`
/// configure the same thing.
fn normalize_domain(domain: &str) -> String {
    domain
        .trim()
        .trim_start_matches('@')
        .trim()
        .to_ascii_lowercase()
}

/// Refuse a provider section that names a token-signing key.
///
/// Loud rather than ignored, because the operator who wrote it believes this
/// crate verifies tokens locally, and everything downstream of that belief is
/// wrong. See [`REFUSED_SIGNING_KEYS`].
fn reject_signing_keys(kind: ProviderKind, table: &PluginSection) -> Result<()> {
    for key in table.keys() {
        let lowered = key.to_ascii_lowercase();
        let stem = lowered.strip_suffix("_env").unwrap_or(&lowered);
        if REFUSED_SIGNING_KEYS.contains(&stem) {
            return Err(AsyncError::Config(format!(
                "`[auth.providers.oauth.{kind}]` sets `{key}`, and there is no such setting. \
                 Ever Async never holds a provider's token-signing secret — one global secret \
                 signs every token in every Ever Gauzy tenant, so holding it would let this \
                 deployment mint a token for any user anywhere. An access token is treated as \
                 opaque and identity is resolved by calling the provider with it. Remove the key."
            )));
        }
    }
    Ok(())
}

/// Read a TOML array of strings. `Ok(None)` when the key is absent;
/// [`AsyncError::Config`] when it is present but not an array of strings.
fn string_array(section: &PluginSection, key: &str) -> Result<Option<Vec<String>>> {
    let Some(value) = section.get(key) else {
        return Ok(None);
    };
    let array = value.as_array().ok_or_else(|| {
        AsyncError::Config(format!(
            "`[auth.providers.oauth] {key}` must be an array of strings"
        ))
    })?;

    let mut out = Vec::with_capacity(array.len());
    for entry in array {
        let text = entry.as_str().ok_or_else(|| {
            AsyncError::Config(format!(
                "`[auth.providers.oauth] {key}` must contain only strings"
            ))
        })?;
        out.push(text.to_string());
    }
    Ok(Some(out))
}

#[cfg(test)]
mod tests {
    use super::*;
    use ever_async_core::{toml, Role};

    const BASE: &str = "https://async.ever.co";
    const REDIRECT: &str = "https://async.ever.co/api/v1/auth/oauth/google/callback";

    /// A provider with all four identity providers enabled and no allowlist.
    fn provider() -> OAuthProvider {
        let mut config = OAuthConfig::new(BASE);
        for kind in ProviderKind::ALL {
            config = config.with_provider(kind, format!("{kind}-client-id"), "test-secret");
        }
        OAuthProvider::new(config).expect("provider should build")
    }

    fn config_message(error: AsyncError) -> String {
        match error {
            AsyncError::Config(message) => message,
            other => panic!("expected Config, got {other:?}"),
        }
    }

    fn assert_generic_unauthorized(error: AsyncError) {
        match error {
            AsyncError::Unauthorized(detail) => assert_eq!(detail, GENERIC_FAILURE),
            other => panic!("expected Unauthorized, got {other:?}"),
        }
    }

    /// Split an authorize URL into its endpoint and decoded query pairs.
    fn query_pairs(url: &str) -> (String, HashMap<String, String>) {
        let (endpoint, query) = url
            .split_once('?')
            .expect("authorize url should have a query");
        let pairs = query
            .split('&')
            .map(|pair| {
                let (key, value) = pair.split_once('=').expect("k=v");
                let decoded = urlencoding::decode(value).expect("valid percent-encoding");
                (key.to_string(), decoded.into_owned())
            })
            .collect();
        (endpoint.to_string(), pairs)
    }

    // ── authorize_url ─────────────────────────────────────────────────

    #[test]
    fn authorize_url_carries_the_right_endpoint_scopes_and_state() {
        let p = provider();
        for kind in ProviderKind::ALL {
            let (url, state) = p
                .authorize_url(kind.id(), REDIRECT)
                .expect("authorize url should build");
            let (endpoint, params) = query_pairs(&url);

            assert_eq!(endpoint, kind.authorize_endpoint());
            assert_eq!(params["client_id"], format!("{kind}-client-id"));
            assert_eq!(params["redirect_uri"], REDIRECT);
            assert_eq!(params["response_type"], "code");
            assert_eq!(params["scope"], kind.scope());
            assert_eq!(params["state"], state);

            // 32 bytes, hex: unguessable and URL-clean.
            assert_eq!(state.len(), STATE_BYTES * 2);
            assert!(state.chars().all(|c| c.is_ascii_hexdigit()));

            // The secret never appears in a URL the browser will see.
            assert!(!url.contains("test-secret"), "leaked the client secret");
            assert!(
                !url.contains("client_secret"),
                "sent the secret to the browser"
            );
        }
    }

    #[test]
    fn pkce_is_sent_exactly_to_the_providers_that_support_it() {
        let p = provider();
        for kind in ProviderKind::ALL {
            let (url, state) = p.authorize_url(kind.id(), REDIRECT).expect("authorize url");
            let (_, params) = query_pairs(&url);

            if kind.supports_pkce() {
                let challenge = params
                    .get("code_challenge")
                    .unwrap_or_else(|| panic!("{kind} should send a PKCE challenge"));
                assert_eq!(params["code_challenge_method"], "S256");
                assert_eq!(challenge.len(), 43, "not an S256 challenge: {challenge}");

                // The verifier stays on the server; only its hash goes out.
                let pending = p.states.get(&state).expect("pending state");
                let verifier = pending.verifier.as_deref().expect("verifier stored");
                assert_eq!(&crypto::pkce_challenge(verifier), challenge);
                assert!(!url.contains(verifier), "leaked the PKCE verifier");
            } else {
                assert!(
                    !params.contains_key("code_challenge"),
                    "{kind} does not support PKCE but got a challenge"
                );
                assert!(p
                    .states
                    .get(&state)
                    .expect("pending state")
                    .verifier
                    .is_none());
            }
        }
    }

    #[test]
    fn pkce_can_be_forced_on_or_off_per_provider() {
        let config = OAuthConfig::new(BASE)
            .with_provider(ProviderKind::GitHub, "id", "secret")
            .with_pkce(ProviderKind::GitHub, true);
        let p = OAuthProvider::new(config).expect("provider");
        let (url, _) = p.authorize_url("github", REDIRECT).expect("authorize url");
        assert!(url.contains("code_challenge_method=S256"));

        let config = OAuthConfig::new(BASE)
            .with_provider(ProviderKind::Google, "id", "secret")
            .with_pkce(ProviderKind::Google, false);
        let p = OAuthProvider::new(config).expect("provider");
        let (url, _) = p.authorize_url("google", REDIRECT).expect("authorize url");
        assert!(!url.contains("code_challenge"));
    }

    /// The exact URL a browser is sent to for "Sign in with Ever Gauzy" —
    /// against Ever's own Gauzy and against a self-hosted one.
    #[test]
    fn the_gauzy_authorize_url_is_gauzys_own_oauth_endpoint() {
        let p = provider();
        let (url, state) = p.authorize_url("gauzy", REDIRECT).expect("authorize url");
        let (endpoint, params) = query_pairs(&url);

        assert_eq!(
            endpoint,
            "https://api.gauzy.co/api/integration/ever-gauzy/oauth/authorize"
        );
        assert_eq!(params["client_id"], "gauzy-client-id");
        assert_eq!(params["redirect_uri"], REDIRECT);
        assert_eq!(params["response_type"], "code");
        assert_eq!(params["scope"], "profile email");
        assert_eq!(params["state"], state);
        // Gauzy has no PKCE yet, and an authorization server can reject a
        // request carrying parameters it does not know.
        assert!(!params.contains_key("code_challenge"));
        assert!(!params.contains_key("code_challenge_method"));
        assert!(
            !url.contains("client_secret"),
            "leaked the secret to a browser"
        );

        // A self-hosted Gauzy moves the whole flow, not just some of it.
        let config = OAuthConfig::new(BASE)
            .with_provider(ProviderKind::Gauzy, "id", "secret")
            .with_base_url(ProviderKind::Gauzy, "https://gauzy.internal.example/");
        let p = OAuthProvider::new(config).expect("provider");
        let (url, _) = p.authorize_url("gauzy", REDIRECT).expect("authorize url");
        assert!(
            url.starts_with(
                "https://gauzy.internal.example/api/integration/ever-gauzy/oauth/authorize?"
            ),
            "{url}"
        );
        // The trailing slash on base_url did not become a double slash.
        assert!(!url.contains("example//"), "{url}");
    }

    /// The seam that lets the callback half of the flow be driven against a
    /// stub identity provider (`crates/server/tests/oauth_e2e.rs`) and lets a
    /// self-hoster point a provider at another origin: every endpoint moves,
    /// every path survives, and nothing about it is readable from TOML.
    #[test]
    fn an_endpoint_origin_moves_every_endpoint_and_keeps_every_path() {
        const ORIGIN: &str = "http://127.0.0.1:54321";

        let config = OAuthConfig::new(BASE)
            .with_provider(ProviderKind::Slack, "id", "secret")
            .with_provider(ProviderKind::GitHub, "id", "secret")
            // A trailing slash must not become a double one.
            .with_endpoint_origin(ProviderKind::Slack, format!("{ORIGIN}/"))
            .with_endpoint_origin(ProviderKind::GitHub, ORIGIN);
        let p = OAuthProvider::new(config).expect("provider");

        for kind in [ProviderKind::Slack, ProviderKind::GitHub] {
            let credentials = p.credentials(kind).expect("configured");
            let table = [
                kind.authorize_endpoint(),
                kind.token_endpoint(),
                kind.userinfo_endpoint(),
            ];
            for endpoint in table.into_iter().chain(kind.emails_endpoint()) {
                let moved = credentials.endpoint(kind, endpoint);
                let path = endpoint
                    .split_once("://")
                    .and_then(|(_, rest)| rest.find('/').map(|at| &rest[at..]))
                    .expect("every table endpoint has a path");
                assert_eq!(moved, format!("{ORIGIN}{path}"), "{endpoint}");
                // The trailing slash Slack's origin was given did not survive
                // as a double one where the path joins on.
                assert!(!moved.contains("54321//"), "double slash: {moved}");
            }
        }

        // GitHub's two origins collapse onto the one stub, which is the point:
        // `github.com` and `api.github.com` are the same host in a test.
        let github = p.credentials(ProviderKind::GitHub).expect("configured");
        assert_eq!(
            github.endpoint(
                ProviderKind::GitHub,
                ProviderKind::GitHub.authorize_endpoint()
            ),
            format!("{ORIGIN}/login/oauth/authorize")
        );
        assert_eq!(
            github.endpoint(
                ProviderKind::GitHub,
                ProviderKind::GitHub.userinfo_endpoint()
            ),
            format!("{ORIGIN}/user")
        );

        // The authorize URL the browser is sent to moves with everything else.
        let (url, _) = p.authorize_url("slack", REDIRECT).expect("authorize url");
        assert!(
            url.starts_with(&format!("{ORIGIN}/openid/connect/authorize?")),
            "{url}"
        );

        // A provider with no origin set is untouched, and so is an unconfigured
        // one — setting an origin for it must not enable it.
        let config = OAuthConfig::new(BASE)
            .with_provider(ProviderKind::Google, "id", "secret")
            .with_endpoint_origin(ProviderKind::Discord, ORIGIN);
        let p = OAuthProvider::new(config).expect("provider");
        assert_eq!(p.enabled_providers(), vec![ProviderKind::Google]);
        let (url, _) = p.authorize_url("google", REDIRECT).expect("authorize url");
        assert!(
            url.starts_with(ProviderKind::Google.authorize_endpoint()),
            "{url}"
        );
    }

    /// An origin that is not an origin would send the client secret somewhere
    /// unintended, so it fails at boot exactly like a bad `base_url`.
    #[test]
    fn an_endpoint_origin_that_is_not_an_origin_fails_at_boot() {
        let message = config_message(
            OAuthProvider::new(
                OAuthConfig::new(BASE)
                    .with_provider(ProviderKind::Slack, "id", "secret")
                    .with_endpoint_origin(ProviderKind::Slack, "127.0.0.1:54321"),
            )
            .unwrap_err(),
        );
        assert!(message.contains("endpoint origin"), "{message}");
        assert!(message.contains("slack"), "{message}");
    }

    /// There is no TOML key for it: a `base_url` on a non-Gauzy section stays
    /// the startup error it has always been, so this seam cannot be reached by
    /// editing a config file.
    #[test]
    fn no_config_key_sets_an_endpoint_origin() {
        const VAR: &str = "EVERASYNC_TEST_OAUTH_SECRET_G1";
        std::env::set_var(VAR, "secret");

        for key in ["endpoint_origin", "origin"] {
            let p = OAuthProvider::from_config(&section(&format!(
                "base_url = \"https://async.ever.co\"\n[slack]\nclient_id = \"s\"\nclient_secret_env = \"{VAR}\"\n{key} = \"http://127.0.0.1:1\"\n"
            )))
            .expect("an unknown scalar key is not a section, so it is ignored");
            let (url, _) = p.authorize_url("slack", REDIRECT).expect("authorize url");
            assert!(
                url.starts_with(ProviderKind::Slack.authorize_endpoint()),
                "`{key}` moved the flow off slack.com: {url}"
            );
        }

        std::env::remove_var(VAR);
    }

    #[test]
    fn every_state_is_different() {
        let p = provider();
        let mut seen = std::collections::HashSet::new();
        for _ in 0..64 {
            let (_, state) = p.authorize_url("slack", REDIRECT).expect("authorize url");
            assert!(seen.insert(state), "reused a state value");
        }
        assert_eq!(p.pending_login_count(), 64);
    }

    #[test]
    fn a_provider_that_is_not_enabled_is_not_found() {
        let config = OAuthConfig::new(BASE).with_provider(ProviderKind::Slack, "id", "secret");
        let p = OAuthProvider::new(config).expect("provider");

        assert_eq!(p.enabled_providers(), vec![ProviderKind::Slack]);
        for absent in ["google", "github", "discord", "gitlab", ""] {
            match p.authorize_url(absent, REDIRECT).unwrap_err() {
                AsyncError::NotFound(_) => {}
                other => panic!("expected NotFound for `{absent}`, got {other:?}"),
            }
        }
    }

    // ── state lifecycle ───────────────────────────────────────────────

    #[test]
    fn a_state_is_single_use() {
        let p = provider();
        let (_, state) = p.authorize_url("google", REDIRECT).expect("authorize url");

        p.consume_state(ProviderKind::Google, &state, REDIRECT)
            .expect("first use should succeed");
        // A replayed callback finds nothing.
        assert_generic_unauthorized(
            p.consume_state(ProviderKind::Google, &state, REDIRECT)
                .unwrap_err(),
        );
        assert_eq!(p.pending_login_count(), 0);
    }

    #[test]
    fn an_unknown_state_is_refused() {
        let p = provider();
        for invented in ["", "not-a-state", &"0".repeat(64)] {
            assert_generic_unauthorized(
                p.consume_state(ProviderKind::Google, invented, REDIRECT)
                    .unwrap_err(),
            );
        }
    }

    #[test]
    fn a_state_expires() {
        let p = provider();
        let (_, state) = p.authorize_url("google", REDIRECT).expect("authorize url");

        // Age it past the TTL rather than waiting ten minutes. The guard is
        // dropped before `consume_state` touches the same shard.
        {
            let mut pending = p.states.get_mut(&state).expect("pending state");
            pending.expires_at = Utc::now().timestamp() - 1;
        }
        assert_generic_unauthorized(
            p.consume_state(ProviderKind::Google, &state, REDIRECT)
                .unwrap_err(),
        );

        // And an expired entry is swept when the next login starts.
        let (_, other) = p.authorize_url("google", REDIRECT).expect("authorize url");
        {
            let mut pending = p.states.get_mut(&other).expect("pending state");
            pending.expires_at = Utc::now().timestamp() - 1;
        }
        p.authorize_url("google", REDIRECT).expect("authorize url");
        assert!(
            !p.states.contains_key(&other),
            "expired state was not swept"
        );
    }

    #[test]
    fn a_state_is_bound_to_its_provider_and_redirect_uri() {
        let p = provider();

        let (_, state) = p.authorize_url("google", REDIRECT).expect("authorize url");
        assert_generic_unauthorized(
            p.consume_state(ProviderKind::GitHub, &state, REDIRECT)
                .unwrap_err(),
        );

        let (_, state) = p.authorize_url("google", REDIRECT).expect("authorize url");
        assert_generic_unauthorized(
            p.consume_state(
                ProviderKind::Google,
                &state,
                "https://evil.example/callback",
            )
            .unwrap_err(),
        );
    }

    // ── domain allowlist ──────────────────────────────────────────────

    #[test]
    fn with_no_allowlist_every_domain_is_accepted() {
        let p = provider();
        for email in ["alice@acme.example", "someone@gmail.com", "x@sub.ever.co"] {
            assert!(p.is_email_allowed(email), "{email} should be allowed");
        }
    }

    #[test]
    fn an_allowlist_accepts_only_its_domains() {
        let config = OAuthConfig::new(BASE)
            .with_provider(ProviderKind::Google, "id", "secret")
            // Mixed case and a stray `@` are normalized away.
            .with_allowed_domains(["Ever.co", "@acme.example"]);
        let p = OAuthProvider::new(config).expect("provider");

        for allowed in [
            "alice@ever.co",
            "ALICE@EVER.CO",
            "bob@acme.example",
            "weird+tag@ever.co",
        ] {
            assert!(p.is_email_allowed(allowed), "{allowed} should be allowed");
        }
        for refused in [
            "alice@gmail.com",
            // A subdomain is not the domain.
            "alice@mail.ever.co",
            // Nor is a suffix match.
            "alice@notever.co",
            "alice@ever.co.evil.example",
            // Nor is a string that is not an address.
            "alice",
            "@ever.co",
            "alice@",
            "",
        ] {
            assert!(!p.is_email_allowed(refused), "{refused} should be refused");
        }
    }

    #[test]
    fn a_disallowed_domain_is_refused_generically() {
        let config = OAuthConfig::new(BASE)
            .with_provider(ProviderKind::Google, "id", "secret")
            .with_allowed_domains(["ever.co"]);
        let p = OAuthProvider::new(config).expect("provider");

        let identity = OAuthIdentity {
            provider: "google".to_string(),
            subject: "1".to_string(),
            email: "stranger@gmail.com".to_string(),
            display_name: "Stranger".to_string(),
            workspace: None,
        };
        let error = p.enforce_domain_allowlist(&identity).unwrap_err();
        assert!(!error.to_string().contains("gmail.com"), "leaked: {error}");
        assert_generic_unauthorized(error);

        let allowed = OAuthIdentity {
            email: "alice@ever.co".to_string(),
            ..identity
        };
        assert!(p.enforce_domain_allowlist(&allowed).is_ok());
    }

    // ── sessions ──────────────────────────────────────────────────────

    #[tokio::test]
    async fn a_minted_session_authenticates_as_bearer_and_cookie() {
        let p = provider();
        let principal = Principal::in_tenant("google:123", "acme", vec![Role::Operator]);
        let session = p.mint_session(principal.clone());

        assert!(session.token.starts_with(TOKEN_PREFIX));
        assert_eq!(session.token.len(), TOKEN_PREFIX.len() + TOKEN_BYTES * 2);
        assert_eq!(session.principal, principal);
        // The tenant the caller decided on is the one the session carries.
        assert_eq!(session.principal.tenant, "acme");

        let expires_at = session.expires_at.expect("expiry");
        let expected = Utc::now().timestamp() + DEFAULT_SESSION_TTL_SECS;
        assert!(
            (expected - 5..=expected).contains(&expires_at),
            "expiry {expires_at} is not ~{expected}"
        );

        for credential in [
            Credential::Bearer(session.token.clone()),
            Credential::Cookie(session.token.clone()),
        ] {
            let verified = p.authenticate(&credential).await.expect("should verify");
            assert_eq!(verified, principal);
        }
    }

    #[tokio::test]
    async fn an_unknown_or_basic_credential_is_refused() {
        let p = provider();
        p.mint_session(Principal::new("google:123", vec![Role::Viewer]));

        let refused = [
            Credential::Bearer(format!("{TOKEN_PREFIX}deadbeef")),
            Credential::Bearer(String::new()),
            Credential::Cookie("nonsense".to_string()),
            Credential::Basic {
                user: "alice".to_string(),
                password: "hunter2".to_string(),
            },
        ];
        for credential in refused {
            assert_generic_unauthorized(p.authenticate(&credential).await.unwrap_err());
        }
    }

    #[tokio::test]
    async fn an_expired_session_is_refused_and_evicted() {
        let p = provider();
        let session = p.mint_session(Principal::new("google:123", vec![Role::Viewer]));
        {
            let mut stored = p.sessions.get_mut(&session.token).expect("session stored");
            stored.expires_at = Utc::now().timestamp() - 1;
        }

        assert_generic_unauthorized(
            p.authenticate(&Credential::Bearer(session.token.clone()))
                .await
                .unwrap_err(),
        );
        assert!(
            !p.sessions.contains_key(&session.token),
            "expired session was not evicted"
        );
    }

    #[tokio::test]
    async fn a_revoked_session_stops_working() {
        let p = provider();
        let session = p.mint_session(Principal::new("google:123", vec![Role::Board]));
        assert_eq!(p.session_count(), 1);

        assert!(p.revoke_session(&session.token));
        assert!(!p.revoke_session(&session.token), "revoke is idempotent");
        assert_eq!(p.session_count(), 0);
        assert_generic_unauthorized(
            p.authenticate(&Credential::Bearer(session.token))
                .await
                .unwrap_err(),
        );
    }

    #[test]
    fn session_ttl_is_clamped() {
        let build = |seconds: i64| {
            OAuthProvider::new(
                OAuthConfig::new(BASE)
                    .with_provider(ProviderKind::Google, "id", "secret")
                    .with_session_ttl_secs(seconds),
            )
            .expect("provider")
            .session_ttl_secs
        };
        assert_eq!(build(10), MIN_SESSION_TTL_SECS);
        assert_eq!(build(999_999_999), MAX_SESSION_TTL_SECS);
        assert_eq!(build(3_600), 3_600);
    }

    // ── configuration ─────────────────────────────────────────────────

    fn section(raw: &str) -> PluginSection {
        toml::from_str(raw).expect("section should parse")
    }

    #[test]
    fn from_config_reads_sections_and_env_secrets() {
        const SLACK: &str = "EVERASYNC_TEST_OAUTH_SLACK_SECRET_A1";
        const GOOGLE: &str = "EVERASYNC_TEST_OAUTH_GOOGLE_SECRET_A1";
        std::env::set_var(SLACK, "slack-secret");
        std::env::set_var(GOOGLE, "google-secret");

        let p = OAuthProvider::from_config(&section(&format!(
            r#"
            base_url = "https://async.ever.co/"
            allowed_domains = ["Ever.co"]
            session_ttl_secs = 3600

            [slack]
            client_id = "1234.5678"
            client_secret_env = "{SLACK}"

            [google]
            client_id = "google-client"
            client_secret_env = "{GOOGLE}"
            "#
        )))
        .expect("provider should build");

        assert_eq!(
            p.enabled_providers(),
            vec![ProviderKind::Slack, ProviderKind::Google]
        );
        assert_eq!(p.session_ttl_secs, 3600);
        assert!(p.is_email_allowed("alice@ever.co"));
        assert!(!p.is_email_allowed("alice@gmail.com"));
        // The trailing slash on base_url does not become a double slash.
        assert_eq!(
            p.callback_url("slack").expect("callback"),
            "https://async.ever.co/api/v1/auth/oauth/slack/callback"
        );
        assert!(p.callback_url("github").is_err());

        std::env::remove_var(SLACK);
        std::env::remove_var(GOOGLE);
    }

    #[test]
    fn a_section_can_be_disabled_or_left_out_of_the_enabled_list() {
        const A: &str = "EVERASYNC_TEST_OAUTH_SECRET_B1";
        const B: &str = "EVERASYNC_TEST_OAUTH_SECRET_B2";
        const C: &str = "EVERASYNC_TEST_OAUTH_SECRET_B3";
        for var in [A, B, C] {
            std::env::set_var(var, "secret");
        }

        let p = OAuthProvider::from_config(&section(&format!(
            r#"
            base_url = "https://async.ever.co"
            enabled = ["slack", "github"]

            [slack]
            client_id = "s"
            client_secret_env = "{A}"

            [github]
            client_id = "g"
            client_secret_env = "{B}"
            enabled = false

            [google]
            client_id = "goog"
            client_secret_env = "{C}"
            "#
        )))
        .expect("provider should build");

        // github is switched off in its own section; google is configured but
        // outside the `enabled` list.
        assert_eq!(p.enabled_providers(), vec![ProviderKind::Slack]);

        for var in [A, B, C] {
            std::env::remove_var(var);
        }
    }

    #[test]
    fn a_configuration_that_could_not_work_fails_at_boot() {
        const VAR: &str = "EVERASYNC_TEST_OAUTH_SECRET_C1";
        std::env::set_var(VAR, "secret");

        // No base_url.
        let message = config_message(
            OAuthProvider::from_config(&section(&format!(
                "[slack]\nclient_id = \"s\"\nclient_secret_env = \"{VAR}\"\n"
            )))
            .unwrap_err(),
        );
        assert!(message.contains("base_url"), "{message}");

        // A base_url that is not a URL.
        let message = config_message(
            OAuthProvider::from_config(&section(&format!(
                "base_url = \"async.ever.co\"\n[slack]\nclient_id = \"s\"\nclient_secret_env = \"{VAR}\"\n"
            )))
            .unwrap_err(),
        );
        assert!(message.contains("base_url"), "{message}");

        // No provider at all: every login would be refused, so say so now.
        let message = config_message(
            OAuthProvider::from_config(&section("base_url = \"https://async.ever.co\"\n"))
                .unwrap_err(),
        );
        assert!(
            message.contains("no identity providers enabled"),
            "{message}"
        );

        // A typo'd section is a typo, not a silently missing button.
        let message = config_message(
            OAuthProvider::from_config(&section(&format!(
                "base_url = \"https://async.ever.co\"\n[gogle]\nclient_id = \"g\"\nclient_secret_env = \"{VAR}\"\n"
            )))
            .unwrap_err(),
        );
        assert!(message.contains("gogle"), "{message}");

        // `enabled` naming something unknown, or something with no section.
        for (raw, needle) in [
            ("enabled = [\"gitlab\"]", "gitlab"),
            ("enabled = [\"google\"]", "google"),
        ] {
            let message = config_message(
                OAuthProvider::from_config(&section(&format!(
                    "base_url = \"https://async.ever.co\"\n{raw}\n[slack]\nclient_id = \"s\"\nclient_secret_env = \"{VAR}\"\n"
                )))
                .unwrap_err(),
            );
            assert!(message.contains(needle), "{message}");
        }

        // A section with no client_id, and one whose secret variable is unset.
        let message = config_message(
            OAuthProvider::from_config(&section(&format!(
                "base_url = \"https://async.ever.co\"\n[slack]\nclient_secret_env = \"{VAR}\"\n"
            )))
            .unwrap_err(),
        );
        assert!(message.contains("client_id"), "{message}");

        let message = config_message(
            OAuthProvider::from_config(&section(
                "base_url = \"https://async.ever.co\"\n[slack]\nclient_id = \"s\"\nclient_secret_env = \"EVERASYNC_TEST_OAUTH_DEFINITELY_UNSET\"\n",
            ))
            .unwrap_err(),
        );
        assert!(
            message.contains("EVERASYNC_TEST_OAUTH_DEFINITELY_UNSET"),
            "{message}"
        );

        // A malformed allowed_domains.
        let message = config_message(
            OAuthProvider::from_config(&section(&format!(
                "base_url = \"https://async.ever.co\"\nallowed_domains = \"ever.co\"\n[slack]\nclient_id = \"s\"\nclient_secret_env = \"{VAR}\"\n"
            )))
            .unwrap_err(),
        );
        assert!(message.contains("allowed_domains"), "{message}");

        std::env::remove_var(VAR);
    }

    #[test]
    fn an_empty_client_secret_variable_is_a_config_error() {
        const VAR: &str = "EVERASYNC_TEST_OAUTH_SECRET_D1";
        std::env::set_var(VAR, "");
        let message = config_message(
            OAuthProvider::from_config(&section(&format!(
                "base_url = \"https://async.ever.co\"\n[slack]\nclient_id = \"s\"\nclient_secret_env = \"{VAR}\"\n"
            )))
            .unwrap_err(),
        );
        assert!(message.contains("client secret"), "{message}");
        std::env::remove_var(VAR);
    }

    // ── Ever Gauzy configuration ──────────────────────────────────────

    #[test]
    fn from_config_reads_a_gauzy_section_with_its_base_url() {
        const VAR: &str = "EVERASYNC_TEST_OAUTH_GAUZY_SECRET_E1";
        std::env::set_var(VAR, "gauzy-secret");

        let p = OAuthProvider::from_config(&section(&format!(
            r#"
            base_url = "https://app-async.ever.co"

            [gauzy]
            base_url = "https://gauzy.internal.example"
            client_id = "gauzy_abc123"
            client_secret_env = "{VAR}"
            "#
        )))
        .expect("provider should build");

        assert_eq!(p.enabled_providers(), vec![ProviderKind::Gauzy]);
        // This is the URI that has to be registered in Gauzy's `oauth_clients`.
        assert_eq!(
            p.callback_url("gauzy").expect("callback"),
            "https://app-async.ever.co/api/v1/auth/oauth/gauzy/callback"
        );
        let (url, _) = p.authorize_url("gauzy", REDIRECT).expect("authorize url");
        assert!(
            url.starts_with("https://gauzy.internal.example/api/"),
            "{url}"
        );

        // With no `base_url` of its own, the section means Ever's own Gauzy.
        let p = OAuthProvider::from_config(&section(&format!(
            "base_url = \"https://app-async.ever.co\"\n[gauzy]\nclient_id = \"g\"\nclient_secret_env = \"{VAR}\"\n"
        )))
        .expect("provider should build");
        let (url, _) = p.authorize_url("gauzy", REDIRECT).expect("authorize url");
        assert!(url.starts_with(GAUZY_DEFAULT_BASE_URL), "{url}");

        std::env::remove_var(VAR);
    }

    #[test]
    fn a_base_url_on_a_single_service_provider_is_a_config_error() {
        const VAR: &str = "EVERASYNC_TEST_OAUTH_SECRET_E2";
        std::env::set_var(VAR, "secret");

        let message = config_message(
            OAuthProvider::from_config(&section(&format!(
                "base_url = \"https://app-async.ever.co\"\n[google]\nbase_url = \"https://evil.example\"\nclient_id = \"g\"\nclient_secret_env = \"{VAR}\"\n"
            )))
            .unwrap_err(),
        );
        assert!(message.contains("base_url"), "{message}");
        assert!(message.contains("gauzy"), "{message}");

        // And a Gauzy base_url that is not an origin never reaches the wire.
        let message = config_message(
            OAuthProvider::from_config(&section(&format!(
                "base_url = \"https://app-async.ever.co\"\n[gauzy]\nbase_url = \"gauzy.internal.example\"\nclient_id = \"g\"\nclient_secret_env = \"{VAR}\"\n"
            )))
            .unwrap_err(),
        );
        assert!(message.contains("base_url"), "{message}");

        std::env::remove_var(VAR);
    }

    // ── The rule this provider exists to keep ─────────────────────────

    /// 🛑 There is **no** setting that hands this crate a token-signing key,
    /// and a section that tries is refused rather than quietly ignored.
    ///
    /// Ignoring it would be the dangerous outcome: the operator who wrote it
    /// believes Ever Async verifies Gauzy tokens locally, and would have
    /// pasted the one secret that can mint a token for any user in any Gauzy
    /// tenant into a config file for nothing.
    #[test]
    fn a_section_naming_a_signing_key_is_refused_at_startup() {
        const VAR: &str = "EVERASYNC_TEST_OAUTH_SECRET_F1";
        std::env::set_var(VAR, "secret");

        for key in [
            "jwt_secret",
            "jwt_secret_env",
            "JWT_SECRET",
            "signing_key",
            "signing_key_env",
            "token_secret_env",
        ] {
            let message = config_message(
                OAuthProvider::from_config(&section(&format!(
                    "base_url = \"https://app-async.ever.co\"\n[gauzy]\nclient_id = \"g\"\nclient_secret_env = \"{VAR}\"\n{key} = \"anything\"\n"
                )))
                .unwrap_err(),
            );
            assert!(message.contains(key), "did not name the key: {message}");
            assert!(
                message.contains("never holds"),
                "did not say why: {message}"
            );
        }

        // The one secret that *is* read is the OAuth client secret, and it
        // still comes from the environment rather than the file.
        assert!(OAuthProvider::from_config(&section(&format!(
            "base_url = \"https://app-async.ever.co\"\n[gauzy]\nclient_id = \"g\"\nclient_secret_env = \"{VAR}\"\n"
        )))
        .is_ok());

        std::env::remove_var(VAR);
    }

    /// The crate's own source, up to its test module, with whole-line comments
    /// dropped.
    ///
    /// Both exclusions are load-bearing. The test module is cut because a test
    /// that scans for a forbidden word cannot also be the only place that word
    /// appears. Comments are cut because the *documentation* must be free to
    /// name what the code does not do — the module docs say "HS256" precisely
    /// because verifying an HS256 signature is the thing being refused. Only
    /// whole-line comments are dropped: a trailing `//` cannot be cut without
    /// also cutting the one inside every `https://` literal, so nothing here
    /// puts these words in a trailing comment.
    fn crate_code_lines() -> Vec<String> {
        const SOURCES: [&str; 4] = [
            include_str!("lib.rs"),
            include_str!("providers.rs"),
            include_str!("crypto.rs"),
            include_str!("../Cargo.toml"),
        ];
        SOURCES
            .iter()
            .flat_map(|source| {
                let code = match source.find("#[cfg(test)]") {
                    Some(at) => &source[..at],
                    None => source,
                };
                code.lines()
            })
            .filter(|line| {
                let trimmed = line.trim_start();
                !(trimmed.starts_with("//")
                    || trimmed.starts_with('#')
                    || trimmed.starts_with('*')
                    || trimmed.is_empty())
            })
            .map(|line| line.to_ascii_lowercase())
            .collect()
    }

    /// 🛑 Nothing in this crate verifies or decodes a provider's token.
    ///
    /// A Gauzy access token is opaque here: presented back to Gauzy, and
    /// whatever Gauzy answers is the identity. This asserts that mechanically,
    /// because the failure mode is someone adding "just a quick decode to read
    /// `tenantId`" — which is how Ever Teams ended up with a comment claiming
    /// a decode proves a signature.
    #[test]
    fn the_crate_contains_no_token_verification_path() {
        let code = crate_code_lines();
        assert!(code.len() > 200, "the scan found almost no code to check");

        // Vocabulary that can only belong to an implementation that verifies
        // or decodes a token. `sha2` is a dependency but is not on this list:
        // it hashes our own random PKCE verifier, which is nobody's signature.
        for needle in [
            "jsonwebtoken",
            "jwt-simple",
            "josekit",
            "hs256",
            "rs256",
            "decodingkey",
            "decoding_key",
            "verify_signature",
            "jwtdecode",
            "from_secret",
            "hmac",
            "jwks",
        ] {
            let found = code.iter().find(|line| line.contains(needle));
            assert!(
                found.is_none(),
                "`{needle}` appears in this crate's code: {}",
                found.map(String::as_str).unwrap_or_default()
            );
        }

        // The one key name that does appear in code appears *only* in the list
        // of keys the config reader refuses — never as one it reads.
        for line in code.iter().filter(|line| line.contains("jwt_secret")) {
            assert!(
                line.contains("refused_signing_keys"),
                "`jwt_secret` outside the refusal list: {line}"
            );
        }
    }

    // ── plugin surface + secrecy ──────────────────────────────────────

    #[tokio::test]
    async fn info_and_login_support_describe_the_plugin() {
        let p = provider();
        let info = p.info();
        assert_eq!(info.id, PROVIDER_ID);
        assert_eq!(info.name, "OAuth SSO");
        assert_eq!(info.kind, PluginKind::Auth);
        assert!(!info.version.is_empty());

        // The flow is a redirect, so there is no password form to render.
        assert!(!p.supports_login());
        match p.login("alice", "hunter2").await.unwrap_err() {
            AsyncError::Unauthorized(_) => {}
            other => panic!("expected Unauthorized, got {other:?}"),
        }
        assert!(p.health().await.is_ok());
    }

    #[test]
    fn debug_output_never_contains_a_secret_or_a_token() {
        let p = provider();
        let session = p.mint_session(Principal::new("google:123", vec![Role::Viewer]));
        let (_, state) = p.authorize_url("google", REDIRECT).expect("authorize url");
        let verifier = p
            .states
            .get(&state)
            .expect("pending state")
            .verifier
            .clone()
            .expect("google uses pkce");

        let shown = format!("{p:?}");
        assert!(
            !shown.contains("test-secret"),
            "leaked a client secret: {shown}"
        );
        assert!(
            !shown.contains(&session.token),
            "leaked a session token: {shown}"
        );
        assert!(!shown.contains(&state), "leaked a live state: {shown}");
        assert!(
            !shown.contains(&verifier),
            "leaked a pkce verifier: {shown}"
        );
        // It should still be useful.
        assert!(shown.contains("https://async.ever.co"), "{shown}");
    }

    #[test]
    fn form_encoding_escapes_everything_that_matters() {
        let encoded = encode_form(&[
            ("redirect_uri", "https://a.example/cb?x=1&y=2"),
            ("scope", "openid email profile"),
        ]);
        assert_eq!(
            encoded,
            "redirect_uri=https%3A%2F%2Fa.example%2Fcb%3Fx%3D1%26y%3D2\
             &scope=openid%20email%20profile"
        );
    }
}
