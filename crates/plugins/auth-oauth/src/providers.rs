//! The five identity providers, and the pure functions that turn their
//! profile JSON into an [`OAuthIdentity`].
//!
//! Everything in this module is deliberately free of I/O: endpoints and scopes
//! are constants, and mapping a profile is a function from JSON to an identity.
//! That is what lets the whole shape of every provider be tested against
//! recorded fixtures without a network.
//!
//! ## There is no token verification anywhere in this crate
//!
//! Not for any provider, and least of all for Ever Gauzy. A provider's access
//! token is treated as an **opaque bearer**: the only thing done with it is to
//! present it back to the provider and read what the provider says. No
//! signature is checked, no JWT is decoded, and no signing key of any kind is
//! configurable — see [`ProviderKind::Gauzy`] for why that matters more there
//! than anywhere else.

use serde_json::Value;

use ever_async_core::Result;

use crate::{reject, OAuthIdentity};

/// The claim Slack's `openid.connect.userInfo` carries the **workspace** id in.
///
/// This is the single most important field in the whole crate: it is how a
/// login maps to a tenant. A person signing in with Slack from team `T0123`
/// belongs to whichever tenant installed `T0123`, so the dashboard needs no
/// tenant picker in the common case. Resolving it is the *server's* job, via a
/// [`ever_async_core::WorkspaceBinding`] lookup in storage — this crate only
/// reports what the identity provider asserted.
pub const SLACK_TEAM_ID_CLAIM: &str = "https://slack.com/team_id";

/// Slack's non-standard claim for the user id, used if `sub` is ever absent.
const SLACK_USER_ID_CLAIM: &str = "https://slack.com/user_id";

/// The field Ever Gauzy reports a user's **tenant** in.
///
/// Gauzy's own root isolation boundary is its `Tenant`, and every Gauzy user
/// belongs to exactly one — so this is Gauzy's answer to
/// [`SLACK_TEAM_ID_CLAIM`], and it lands in [`OAuthIdentity::workspace`] for
/// the same reason: a [`ever_async_core::WorkspaceBinding`] on
/// `("gauzy", <tenantId>)` is what maps a Gauzy tenant onto an Ever Async
/// tenant with no picker in the way. Resolving it is the server's job; this
/// crate only reports what Gauzy asserted.
pub const GAUZY_TENANT_ID_FIELD: &str = "tenantId";

/// Ever's own hosted Gauzy API — the default when the `gauzy` section names no
/// `base_url`.
///
/// Unlike the other four providers, Gauzy is software anyone can deploy:
/// `api.gauzy.co` is merely *Ever's* instance, and a self-hosted one answers
/// the same paths under a different origin.
pub const GAUZY_DEFAULT_BASE_URL: &str = "https://api.gauzy.co";

/// One supported identity provider.
///
/// Each is configured and enabled independently: a deployment may offer only
/// "Sign in with Slack", or all five, or none at all.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum ProviderKind {
    /// Slack, over OpenID Connect. Yields a workspace id (the team).
    Slack,
    /// Discord OAuth2.
    Discord,
    /// GitHub OAuth apps.
    GitHub,
    /// Google, over OpenID Connect.
    Google,
    /// **Ever Gauzy**, over its own OAuth 2.0 authorization-code server at
    /// `/api/integration/ever-gauzy/oauth/*`. Yields a workspace id (the Gauzy
    /// tenant), so someone signed in at `app.gauzy.co` lands in the Ever Async
    /// tenant their Gauzy tenant is bound to.
    ///
    /// 🛑 **Gauzy signs its access tokens HS256 with a single global secret.**
    /// Verifying one locally would mean holding that secret — and anything
    /// holding it can *mint* tokens for any user in any Gauzy tenant. So this
    /// crate never verifies, never decodes, and never accepts a signing key in
    /// config: the token is opaque, and identity is resolved by asking Gauzy.
    /// A revoked token then stops working immediately rather than staying
    /// valid until it expires.
    Gauzy,
}

impl ProviderKind {
    /// Every provider this crate speaks, in a stable order.
    pub const ALL: [ProviderKind; 5] = [
        ProviderKind::Slack,
        ProviderKind::Discord,
        ProviderKind::GitHub,
        ProviderKind::Google,
        ProviderKind::Gauzy,
    ];

    /// Parse a registry id (`"slack"`, `"github"`, …), case-insensitively.
    /// Returns `None` for anything unknown rather than guessing.
    pub fn from_id(id: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|kind| id.eq_ignore_ascii_case(kind.id()))
    }

    /// Stable lowercase id, as written in config and in the callback path.
    pub const fn id(self) -> &'static str {
        match self {
            Self::Slack => "slack",
            Self::Discord => "discord",
            Self::GitHub => "github",
            Self::Google => "google",
            Self::Gauzy => "gauzy",
        }
    }

    /// Human label for a "Sign in with …" button.
    pub const fn display_name(self) -> &'static str {
        match self {
            Self::Slack => "Slack",
            Self::Discord => "Discord",
            Self::GitHub => "GitHub",
            Self::Google => "Google",
            Self::Gauzy => "Ever Gauzy",
        }
    }

    /// Where the browser is sent to start the flow.
    pub const fn authorize_endpoint(self) -> &'static str {
        match self {
            Self::Slack => "https://slack.com/openid/connect/authorize",
            Self::Discord => "https://discord.com/oauth2/authorize",
            Self::GitHub => "https://github.com/login/oauth/authorize",
            Self::Google => "https://accounts.google.com/o/oauth2/v2/auth",
            Self::Gauzy => "https://api.gauzy.co/api/integration/ever-gauzy/oauth/authorize",
        }
    }

    /// Where the authorization code is redeemed for an access token.
    pub const fn token_endpoint(self) -> &'static str {
        match self {
            Self::Slack => "https://slack.com/api/openid.connect.token",
            Self::Discord => "https://discord.com/api/oauth2/token",
            Self::GitHub => "https://github.com/login/oauth/access_token",
            Self::Google => "https://oauth2.googleapis.com/token",
            Self::Gauzy => "https://api.gauzy.co/api/integration/ever-gauzy/oauth/token",
        }
    }

    /// Where the profile is read once the token is in hand.
    ///
    /// For Gauzy this is the *documented* endpoint, which is not necessarily
    /// the one that answers with a profile — see
    /// [`ProviderKind::profile_fallback_endpoint`].
    pub const fn userinfo_endpoint(self) -> &'static str {
        match self {
            Self::Slack => "https://slack.com/api/openid.connect.userInfo",
            Self::Discord => "https://discord.com/api/users/@me",
            Self::GitHub => "https://api.github.com/user",
            Self::Google => "https://openidconnect.googleapis.com/v1/userinfo",
            Self::Gauzy => "https://api.gauzy.co/api/auth/authenticated",
        }
    }

    /// A profile endpoint to fall back to when [`Self::userinfo_endpoint`]
    /// does not answer with a profile document. Only Gauzy needs it.
    ///
    /// Gauzy's documented `GET /api/auth/authenticated` is a *token check*: it
    /// answers a bare `true` or `false` with HTTP 200 and carries no identity
    /// at all. It is still called first — it is the cheapest and most explicit
    /// "this token is not valid" signal there is, and a Gauzy that starts
    /// answering it with a user object would then be used with no code change
    /// — but the id, email and `tenantId` come from `GET /api/user/me`.
    pub const fn profile_fallback_endpoint(self) -> Option<&'static str> {
        match self {
            Self::Gauzy => Some("https://api.gauzy.co/api/user/me"),
            _ => None,
        }
    }

    /// A second profile call, when the provider does not put a *verified*
    /// email in the main one. Only GitHub needs it.
    pub const fn emails_endpoint(self) -> Option<&'static str> {
        match self {
            Self::GitHub => Some("https://api.github.com/user/emails"),
            _ => None,
        }
    }

    /// The origin every endpoint above is written against, for a provider that
    /// is software a customer can deploy rather than one hosted service.
    ///
    /// Only Gauzy. Slack, Discord, GitHub and Google each have exactly one
    /// deployment on the internet, so their URLs are fixed and a `base_url` in
    /// their config section would be meaningless. A deployment that names one
    /// for Gauzy gets every Gauzy endpoint rebased onto it by
    /// [`Self::endpoint_on`].
    pub const fn default_base_url(self) -> Option<&'static str> {
        match self {
            Self::Gauzy => Some(GAUZY_DEFAULT_BASE_URL),
            _ => None,
        }
    }

    /// Rebase one of this provider's table endpoints onto a configured
    /// `base_url`, leaving it alone for a provider that has no such concept.
    ///
    /// `base_url` is expected without a trailing slash (the config reader
    /// trims one); the table entries all begin with a `/` path.
    pub fn endpoint_on(self, endpoint: &str, base_url: Option<&str>) -> String {
        match (self.default_base_url(), base_url) {
            (Some(default), Some(configured)) => match endpoint.strip_prefix(default) {
                Some(path) => format!("{configured}{path}"),
                // Unreachable while every entry is written against the default,
                // and a silent wrong-host request would be far worse than an
                // unrebased one — so keep the table value rather than guess.
                None => endpoint.to_string(),
            },
            _ => endpoint.to_string(),
        }
    }

    /// Scopes requested at authorize time — the minimum that yields a stable
    /// subject and a verified email, and nothing more.
    ///
    /// This is an *identity* flow. None of these scopes let Ever Async read or
    /// post messages; the bot token that does comes from the separate
    /// installation flow ("Add to Slack"), which this crate deliberately does
    /// not implement.
    pub const fn scope(self) -> &'static str {
        match self {
            // Slack wants its OIDC scopes comma-separated, not space-separated.
            Self::Slack => "openid,email,profile",
            Self::Discord => "identify email",
            Self::GitHub => "read:user user:email",
            Self::Google => "openid email profile",
            // The two scopes Gauzy's own client registry documents. Gauzy does
            // not currently narrow a token by scope, so this is a statement of
            // intent shown on its consent screen rather than an enforced
            // ceiling — which is one more reason the token is read once and
            // dropped instead of being kept for standing access.
            Self::Gauzy => "profile email",
        }
    }

    /// Whether the provider understands PKCE (`code_challenge` + `S256`).
    ///
    /// Google and Discord document support; **GitHub's OAuth apps, Slack's
    /// OpenID Connect and Ever Gauzy do not**, and some authorization servers
    /// reject requests carrying parameters they do not know, so the default
    /// here is per provider rather than "always on". A deployment can override
    /// it with `pkce = true|false` in the provider's config section if an
    /// upstream changes its mind before this constant does.
    ///
    /// Gauzy's own code is explicit that this is deferred: its client registry
    /// refuses to register a public client at all ("Public (PKCE) client
    /// support is pending"), and its `/token` handler reads no `code_verifier`.
    /// Sending a challenge today would be at best ignored.
    ///
    /// PKCE is not what makes the flow safe here — this is a confidential
    /// client with a secret, and the single-use `state` is what defeats replay.
    /// PKCE is defence in depth for a leaked authorization code.
    pub const fn supports_pkce(self) -> bool {
        match self {
            Self::Google | Self::Discord => true,
            Self::Slack | Self::GitHub | Self::Gauzy => false,
        }
    }

    /// `Accept` header for this provider's profile calls.
    pub const fn accept_header(self) -> &'static str {
        match self {
            Self::GitHub => "application/vnd.github+json",
            _ => "application/json",
        }
    }
}

impl std::fmt::Display for ProviderKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.id())
    }
}

/// Pull the access token out of a token-endpoint response.
///
/// Providers disagree about how they report failure — Slack answers `200` with
/// `{"ok": false}`, GitHub answers `200` with `{"error": "bad_verification_code"}`
/// — so the presence of a usable `access_token` is the only signal trusted here.
///
/// The response body is never logged: it carries the token itself.
pub(crate) fn extract_access_token(kind: ProviderKind, body: &Value) -> Result<String> {
    // Slack's envelope. `ok: false` always comes with an `error` code.
    if body.get("ok").and_then(Value::as_bool) == Some(false) {
        return Err(reject_with_code(
            kind,
            "token endpoint reported ok=false",
            body,
        ));
    }
    if body.get("error").is_some() {
        return Err(reject_with_code(
            kind,
            "token endpoint returned an error",
            body,
        ));
    }

    match string_field(body, "access_token") {
        Some(token) => Ok(token),
        None => Err(reject(kind.id(), "token response carried no access_token")),
    }
}

/// Reject, appending the provider's own error *code* to the trace event.
///
/// The code (`invalid_grant`, `bad_verification_code`, …) is a diagnostic, not
/// a secret, and it is the difference between a five-minute fix and an hour of
/// guessing. It goes to `tracing` only — the caller still gets one generic
/// message, exactly like every other credential failure.
fn reject_with_code(kind: ProviderKind, reason: &str, body: &Value) -> ever_async_core::AsyncError {
    match string_field(body, "error") {
        Some(code) => reject(kind.id(), &format!("{reason} (code: {code})")),
        None => reject(kind.id(), reason),
    }
}

/// What the body of [`ProviderKind::userinfo_endpoint`] turned out to be.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ProfileProbe {
    /// A profile document — hand it to [`map_profile`].
    Profile,
    /// Not a profile, but not a refusal either: try
    /// [`ProviderKind::profile_fallback_endpoint`].
    TryFallback,
    /// The provider said, in as many words, that this token is not
    /// authenticated. Nothing to fall back to.
    Denied,
}

/// Classify what came back from the first profile call.
///
/// Every provider but Gauzy answers its userinfo endpoint with a profile, so
/// this is [`ProfileProbe::Profile`] for them and the fallback machinery costs
/// nothing. Gauzy's documented endpoint is a **token check** that answers a
/// bare boolean with HTTP 200 — including for a token it rejects, because the
/// route is `@Public()` and therefore never 401s. Reading that `false` here is
/// what turns a dud token into one refusal instead of a pointless second call.
pub(crate) fn probe_profile(kind: ProviderKind, body: &Value) -> ProfileProbe {
    match kind {
        ProviderKind::Gauzy => match body {
            // `{"id": …, "email": …, "tenantId": …}` — the real thing.
            Value::Object(_) => ProfileProbe::Profile,
            // `false` is Gauzy's answer for a token it does not accept.
            Value::Bool(false) => ProfileProbe::Denied,
            // `true`, and anything else that is not a document, means the
            // token is live but this endpoint has no identity to give.
            _ => ProfileProbe::TryFallback,
        },
        _ => ProfileProbe::Profile,
    }
}

/// Turn a provider's profile JSON into an [`OAuthIdentity`].
///
/// `emails` is the body of [`ProviderKind::emails_endpoint`] when the provider
/// has one, and `None` otherwise.
///
/// ## The rule about email verification
///
/// An identity is only as good as the email it asserts, because the email is
/// what an operator's domain allowlist and any later account linking key off.
/// So:
///
/// - Slack, Discord and Google all publish a verification flag next to the
///   address. It must be **affirmatively true** — a missing flag counts as
///   unverified, never as "probably fine".
/// - GitHub publishes no flag on `/user` at all (that address is the public
///   profile one and may be anything), so the address is taken from
///   `/user/emails` and must be both `primary` **and** `verified`.
/// - Gauzy publishes `emailVerifiedAt` (a timestamp) and derives
///   `isEmailVerified` from it; either will do, and neither being set counts as
///   unverified. **Gauzy itself does not block an unverified account from
///   signing in** — registration sends a confirmation mail and lets the person
///   in regardless — so this check is Ever Async's, not a restatement of one
///   Gauzy already made.
///
/// Anything else is rejected. Trusting an unverified address would let someone
/// claim an address they do not control — and on a deployment with a domain
/// allowlist, that is the whole authorization decision.
pub(crate) fn map_profile(
    kind: ProviderKind,
    profile: &Value,
    emails: Option<&Value>,
) -> Result<OAuthIdentity> {
    let id = kind.id();
    match kind {
        ProviderKind::Slack => {
            let subject = string_field(profile, "sub")
                .or_else(|| string_field(profile, SLACK_USER_ID_CLAIM))
                .ok_or_else(|| reject(id, "userinfo carried no subject"))?;
            let email = require_verified_email(kind, profile, "email", "email_verified")?;
            let workspace = string_field(profile, SLACK_TEAM_ID_CLAIM);
            if workspace.is_none() {
                // Not fatal — the server can still fall back to a tenant
                // picker — but it is why the login cannot resolve a tenant on
                // its own, so say so out loud.
                tracing::warn!(
                    provider = id,
                    "slack userinfo carried no team_id claim; this login cannot resolve a \
                     workspace binding on its own"
                );
            }
            Ok(OAuthIdentity {
                display_name: display_name(profile, &["name", "given_name"], &email),
                provider: id.to_string(),
                subject,
                email,
                workspace,
            })
        }
        ProviderKind::Discord => {
            let subject =
                id_field(profile, "id").ok_or_else(|| reject(id, "profile carried no user id"))?;
            let email = require_verified_email(kind, profile, "email", "verified")?;
            Ok(OAuthIdentity {
                display_name: display_name(profile, &["global_name", "username"], &email),
                provider: id.to_string(),
                subject,
                email,
                // A Discord guild is bound by the bot-install flow, not by a
                // personal login: the profile says nothing about which guilds
                // this user is in, and asking would need another scope.
                workspace: None,
            })
        }
        ProviderKind::GitHub => {
            let subject =
                id_field(profile, "id").ok_or_else(|| reject(id, "profile carried no user id"))?;
            let email = github_primary_verified_email(emails).ok_or_else(|| {
                reject(
                    id,
                    "no primary verified email on the account (an unverified address is \
                     not an identity)",
                )
            })?;
            Ok(OAuthIdentity {
                display_name: display_name(profile, &["name", "login"], &email),
                provider: id.to_string(),
                subject,
                email,
                workspace: None,
            })
        }
        ProviderKind::Google => {
            let subject = string_field(profile, "sub")
                .ok_or_else(|| reject(id, "userinfo carried no sub"))?;
            let email = require_verified_email(kind, profile, "email", "email_verified")?;
            Ok(OAuthIdentity {
                display_name: display_name(profile, &["name", "given_name"], &email),
                provider: id.to_string(),
                subject,
                email,
                workspace: None,
            })
        }
        ProviderKind::Gauzy => {
            // Everything below comes from a document Gauzy *sent us* in answer
            // to the token, not from anything read out of the token itself.
            // There is deliberately no decode step here, not even an
            // unverified one for a hint: Ever Teams' middleware contains a
            // comment claiming a `jwtDecode` result means "signature OK",
            // which is simply false, and the cheapest way not to reproduce
            // that mistake is to have no decode to misread.
            let subject =
                id_field(profile, "id").ok_or_else(|| reject(id, "profile carried no user id"))?;
            let email = require_gauzy_verified_email(kind, profile)?;
            let workspace = string_field(profile, GAUZY_TENANT_ID_FIELD)
                .or_else(|| profile.get("tenant").and_then(|t| string_field(t, "id")));
            if workspace.is_none() {
                // Not fatal — the server falls through to its other tenant
                // rules — but it is why this login cannot land in the Gauzy
                // tenant's Ever Async tenant on its own, so say so out loud.
                tracing::warn!(
                    provider = id,
                    "gauzy profile carried no tenantId; this login cannot resolve a workspace \
                     binding on its own"
                );
            }
            Ok(OAuthIdentity {
                display_name: display_name(profile, &["name", "firstName", "username"], &email),
                provider: id.to_string(),
                subject,
                email,
                workspace,
            })
        }
    }
}

/// Read `email_key`, insisting that `verified_key` is affirmatively true.
fn require_verified_email(
    kind: ProviderKind,
    profile: &Value,
    email_key: &str,
    verified_key: &str,
) -> Result<String> {
    let Some(email) = string_field(profile, email_key) else {
        return Err(reject(kind.id(), "profile carried no email address"));
    };
    if !flag(profile.get(verified_key)) {
        // Never echo the address itself: it is the caller's input in every
        // sense that matters, and trace output is not a private channel.
        return Err(reject(
            kind.id(),
            "profile email is not marked verified by the provider",
        ));
    }
    Ok(email)
}

/// Gauzy's `email`, insisting Gauzy has confirmed the address.
///
/// Gauzy stamps `emailVerifiedAt` when someone follows the confirmation link,
/// and a database subscriber derives the boolean `isEmailVerified` from it.
/// Either is accepted; **absent, null or empty is unverified**, exactly as for
/// every other provider here.
fn require_gauzy_verified_email(kind: ProviderKind, profile: &Value) -> Result<String> {
    let Some(email) = string_field(profile, "email") else {
        return Err(reject(kind.id(), "profile carried no email address"));
    };
    let verified =
        flag(profile.get("isEmailVerified")) || timestamp(profile.get(GAUZY_VERIFIED_AT_FIELD));
    if !verified {
        // Never echo the address: trace output is not a private channel.
        return Err(reject(
            kind.id(),
            "gauzy has not confirmed this account's email address",
        ));
    }
    Ok(email)
}

/// The field Gauzy stamps when an address is confirmed.
const GAUZY_VERIFIED_AT_FIELD: &str = "emailVerifiedAt";

/// Is this a timestamp that was actually set? `null`, an empty string and a
/// missing key are all "not yet", which is what makes them unverified.
fn timestamp(value: Option<&Value>) -> bool {
    match value {
        Some(Value::String(text)) => !text.trim().is_empty(),
        Some(Value::Number(_)) => true,
        _ => false,
    }
}

/// GitHub's `/user/emails` entry that is both primary and verified.
///
/// Strictly both. A verified-but-secondary address would make the identity
/// depend on which of several addresses happened to sort first, and a primary
/// address that GitHub has not verified is just a string the user typed.
fn github_primary_verified_email(emails: Option<&Value>) -> Option<String> {
    let list = emails?.as_array()?;
    list.iter()
        .find(|entry| flag(entry.get("primary")) && flag(entry.get("verified")))
        .and_then(|entry| string_field(entry, "email"))
}

/// First non-empty string among `keys`, falling back to `fallback`.
fn display_name(profile: &Value, keys: &[&str], fallback: &str) -> String {
    keys.iter()
        .find_map(|key| string_field(profile, key))
        .unwrap_or_else(|| fallback.to_string())
}

/// A non-empty string field, trimmed.
fn string_field(value: &Value, key: &str) -> Option<String> {
    let text = value.get(key)?.as_str()?.trim();
    (!text.is_empty()).then(|| text.to_string())
}

/// An id field that may arrive as a JSON string *or* a number — GitHub and
/// Discord both use numeric ids, and Discord sends its snowflake as a string.
fn id_field(value: &Value, key: &str) -> Option<String> {
    match value.get(key)? {
        Value::String(text) => {
            let text = text.trim();
            (!text.is_empty()).then(|| text.to_string())
        }
        Value::Number(number) => Some(number.to_string()),
        _ => None,
    }
}

/// A boolean that some providers send as the *string* `"true"`.
///
/// Anything else — absent, null, `false`, `"false"`, a number — is false. The
/// default has to be "not verified", because this decides whether an address is
/// trusted as an identity.
fn flag(value: Option<&Value>) -> bool {
    match value {
        Some(Value::Bool(flag)) => *flag,
        Some(Value::String(text)) => text.eq_ignore_ascii_case("true"),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ever_async_core::AsyncError;
    use serde_json::json;

    fn assert_generic_unauthorized(error: AsyncError) {
        match error {
            AsyncError::Unauthorized(detail) => assert_eq!(detail, crate::GENERIC_FAILURE),
            other => panic!("expected Unauthorized, got {other:?}"),
        }
    }

    // ── Endpoint tables ───────────────────────────────────────────────

    #[test]
    fn ids_round_trip_case_insensitively() {
        for kind in ProviderKind::ALL {
            assert_eq!(ProviderKind::from_id(kind.id()), Some(kind));
            assert_eq!(
                ProviderKind::from_id(&kind.id().to_ascii_uppercase()),
                Some(kind)
            );
            assert_eq!(kind.to_string(), kind.id());
        }
        assert_eq!(ProviderKind::from_id("gitlab"), None);
        assert_eq!(ProviderKind::from_id(""), None);
    }

    #[test]
    fn every_endpoint_is_https_and_distinct() {
        let mut seen = std::collections::HashSet::new();
        for kind in ProviderKind::ALL {
            for url in [
                kind.authorize_endpoint(),
                kind.token_endpoint(),
                kind.userinfo_endpoint(),
            ] {
                assert!(url.starts_with("https://"), "{kind} uses {url}");
            }
            assert!(seen.insert(kind.authorize_endpoint()));
            assert!(seen.insert(kind.token_endpoint()));
        }
        // Only GitHub needs the second profile call.
        assert_eq!(
            ProviderKind::GitHub.emails_endpoint(),
            Some("https://api.github.com/user/emails")
        );
        for kind in [
            ProviderKind::Slack,
            ProviderKind::Discord,
            ProviderKind::Google,
            ProviderKind::Gauzy,
        ] {
            assert_eq!(kind.emails_endpoint(), None);
        }
    }

    #[test]
    fn scopes_are_the_documented_identity_scopes() {
        assert_eq!(ProviderKind::Slack.scope(), "openid,email,profile");
        assert_eq!(ProviderKind::Discord.scope(), "identify email");
        assert_eq!(ProviderKind::GitHub.scope(), "read:user user:email");
        assert_eq!(ProviderKind::Google.scope(), "openid email profile");
        assert_eq!(ProviderKind::Gauzy.scope(), "profile email");
    }

    // ── Ever Gauzy's endpoint table ───────────────────────────────────

    #[test]
    fn gauzy_endpoints_are_the_paths_gauzys_own_controllers_serve() {
        let gauzy = ProviderKind::Gauzy;
        assert_eq!(gauzy.id(), "gauzy");
        assert_eq!(gauzy.display_name(), "Ever Gauzy");
        assert_eq!(
            gauzy.authorize_endpoint(),
            "https://api.gauzy.co/api/integration/ever-gauzy/oauth/authorize"
        );
        assert_eq!(
            gauzy.token_endpoint(),
            "https://api.gauzy.co/api/integration/ever-gauzy/oauth/token"
        );
        // Documented first, then the one that actually carries the identity.
        assert_eq!(
            gauzy.userinfo_endpoint(),
            "https://api.gauzy.co/api/auth/authenticated"
        );
        assert_eq!(
            gauzy.profile_fallback_endpoint(),
            Some("https://api.gauzy.co/api/user/me")
        );

        // Gauzy's own registry refuses to register a public client at all, and
        // its `/token` handler reads no `code_verifier`.
        assert!(!gauzy.supports_pkce());
    }

    /// Gauzy is the only provider anyone can deploy a second copy of, so it is
    /// the only one with a `base_url` — and every one of its endpoints has to
    /// move when that is set, or half the flow would talk to the wrong host.
    #[test]
    fn only_gauzy_rebases_onto_a_configured_base_url() {
        let gauzy = ProviderKind::Gauzy;
        assert_eq!(gauzy.default_base_url(), Some(GAUZY_DEFAULT_BASE_URL));

        let base = Some("https://gauzy.internal.example");
        for endpoint in [
            gauzy.authorize_endpoint(),
            gauzy.token_endpoint(),
            gauzy.userinfo_endpoint(),
            gauzy.profile_fallback_endpoint().expect("fallback"),
        ] {
            let moved = gauzy.endpoint_on(endpoint, base);
            assert!(
                moved.starts_with("https://gauzy.internal.example/api/"),
                "{endpoint} did not move: {moved}"
            );
            assert!(
                !moved.contains("api.gauzy.co"),
                "left the default in: {moved}"
            );
            // The path is preserved exactly, only the origin changes.
            assert_eq!(
                moved.trim_start_matches("https://gauzy.internal.example"),
                endpoint.trim_start_matches(GAUZY_DEFAULT_BASE_URL)
            );
        }

        // No base configured: the table value stands.
        assert_eq!(
            gauzy.endpoint_on(gauzy.token_endpoint(), None),
            gauzy.token_endpoint()
        );

        // The other four have exactly one deployment, so a base is ignored.
        for kind in [
            ProviderKind::Slack,
            ProviderKind::Discord,
            ProviderKind::GitHub,
            ProviderKind::Google,
        ] {
            assert_eq!(kind.default_base_url(), None);
            assert_eq!(kind.profile_fallback_endpoint(), None);
            assert_eq!(
                kind.endpoint_on(kind.token_endpoint(), base),
                kind.token_endpoint()
            );
        }
    }

    // ── Token responses ───────────────────────────────────────────────

    #[test]
    fn a_good_token_response_yields_the_token() {
        let body = json!({"ok": true, "access_token": "xoxp-fixture", "token_type": "bearer"});
        assert_eq!(
            extract_access_token(ProviderKind::Slack, &body).expect("token"),
            "xoxp-fixture"
        );
    }

    #[test]
    fn slack_ok_false_and_github_error_bodies_are_rejected() {
        // Both arrive with HTTP 200, which is exactly why the status code is
        // not what this decision rests on.
        let slack = json!({"ok": false, "error": "invalid_code"});
        assert_generic_unauthorized(extract_access_token(ProviderKind::Slack, &slack).unwrap_err());

        let github = json!({"error": "bad_verification_code", "error_description": "…"});
        assert_generic_unauthorized(
            extract_access_token(ProviderKind::GitHub, &github).unwrap_err(),
        );

        let empty = json!({"token_type": "bearer"});
        assert_generic_unauthorized(
            extract_access_token(ProviderKind::Google, &empty).unwrap_err(),
        );
    }

    // ── Profile fixtures ──────────────────────────────────────────────

    /// Shaped after a real `openid.connect.userInfo` response.
    fn slack_profile() -> Value {
        json!({
            "ok": true,
            "sub": "U0R7JM",
            "https://slack.com/user_id": "U0R7JM",
            "https://slack.com/team_id": "T0123456789",
            "https://slack.com/team_name": "Acme Corp",
            "email": "alice@acme.example",
            "email_verified": true,
            "name": "Alice Adams",
            "given_name": "Alice",
            "locale": "en-US"
        })
    }

    fn discord_profile() -> Value {
        json!({
            "id": "80351110224678912",
            "username": "aliceadams",
            "global_name": "Alice",
            "discriminator": "0",
            "email": "alice@acme.example",
            "verified": true
        })
    }

    fn github_profile() -> Value {
        json!({
            "login": "aliceadams",
            "id": 1234567,
            "node_id": "MDQ6VXNlcjEyMzQ1Njc=",
            "name": "Alice Adams",
            // The public profile address: unverified, and not what we use.
            "email": "public-alias@users.noreply.example"
        })
    }

    fn github_emails() -> Value {
        json!([
            {"email": "verified-not-primary@acme.example", "primary": false, "verified": true},
            {"email": "alice@acme.example", "primary": true, "verified": true},
            {"email": "unverified@acme.example", "primary": false, "verified": false}
        ])
    }

    fn google_profile() -> Value {
        json!({
            "sub": "110248495921238986420",
            "name": "Alice Adams",
            "given_name": "Alice",
            "email": "alice@acme.example",
            "email_verified": true
        })
    }

    /// Shaped after a real `GET /api/user/me` response, trimmed to the fields
    /// this crate reads. `tenantId` is the one that matters: it is what binds
    /// a Gauzy tenant to an Ever Async tenant.
    fn gauzy_profile() -> Value {
        json!({
            "id": "4f9a1f2e-8c3b-4a52-9d1e-0b7c6a5d4e3f",
            "tenantId": "9c8b7a65-4321-4def-8abc-1234567890ab",
            "tenant": { "id": "9c8b7a65-4321-4def-8abc-1234567890ab", "name": "Acme Corp" },
            "firstName": "Alice",
            "lastName": "Adams",
            "name": "Alice Adams",
            "email": "alice@acme.example",
            "emailVerifiedAt": "2026-03-04T09:15:00.000Z",
            "isEmailVerified": true,
            "imageUrl": "https://api.gauzy.co/avatars/alice.png",
            "isActive": true
        })
    }

    #[test]
    fn slack_maps_including_the_workspace_id() {
        let identity =
            map_profile(ProviderKind::Slack, &slack_profile(), None).expect("slack identity");
        assert_eq!(identity.provider, "slack");
        assert_eq!(identity.subject, "U0R7JM");
        assert_eq!(identity.email, "alice@acme.example");
        assert_eq!(identity.display_name, "Alice Adams");
        // The whole point: this is what binds the login to a tenant.
        assert_eq!(identity.workspace.as_deref(), Some("T0123456789"));
        assert_eq!(identity.user_id(), "slack:U0R7JM");
    }

    #[test]
    fn slack_falls_back_to_the_user_id_claim_and_tolerates_a_missing_team() {
        let mut profile = slack_profile();
        let object = profile.as_object_mut().expect("object");
        object.remove("sub");
        object.remove(SLACK_TEAM_ID_CLAIM);

        let identity = map_profile(ProviderKind::Slack, &profile, None).expect("identity");
        assert_eq!(identity.subject, "U0R7JM");
        assert_eq!(identity.workspace, None);
    }

    #[test]
    fn discord_maps_and_prefers_the_global_name() {
        let identity =
            map_profile(ProviderKind::Discord, &discord_profile(), None).expect("identity");
        assert_eq!(identity.provider, "discord");
        assert_eq!(identity.subject, "80351110224678912");
        assert_eq!(identity.email, "alice@acme.example");
        assert_eq!(identity.display_name, "Alice");
        assert_eq!(identity.workspace, None);
    }

    #[test]
    fn github_takes_the_primary_verified_email_not_the_profile_one() {
        let emails = github_emails();
        let identity =
            map_profile(ProviderKind::GitHub, &github_profile(), Some(&emails)).expect("identity");
        assert_eq!(identity.provider, "github");
        // A numeric id becomes a stable string.
        assert_eq!(identity.subject, "1234567");
        assert_eq!(identity.email, "alice@acme.example");
        assert_ne!(
            identity.email, "public-alias@users.noreply.example",
            "used the unverified public-profile email"
        );
        assert_eq!(identity.display_name, "Alice Adams");
    }

    #[test]
    fn google_maps_and_accepts_a_stringly_typed_verified_flag() {
        let identity =
            map_profile(ProviderKind::Google, &google_profile(), None).expect("identity");
        assert_eq!(identity.subject, "110248495921238986420");
        assert_eq!(identity.email, "alice@acme.example");

        // Some Google responses have historically sent "true" as a string.
        let mut profile = google_profile();
        profile["email_verified"] = json!("true");
        assert!(map_profile(ProviderKind::Google, &profile, None).is_ok());
    }

    // ── Ever Gauzy ────────────────────────────────────────────────────

    /// The whole reason this provider exists: Gauzy's `tenantId` arrives as
    /// the identity's `workspace`, which is what
    /// `crates/server/src/oauth.rs` looks up as a `WorkspaceBinding` to land
    /// the login in the right Ever Async tenant with no picker.
    #[test]
    fn gauzy_maps_including_the_tenant_id() {
        let identity =
            map_profile(ProviderKind::Gauzy, &gauzy_profile(), None).expect("gauzy identity");
        assert_eq!(identity.provider, "gauzy");
        assert_eq!(identity.subject, "4f9a1f2e-8c3b-4a52-9d1e-0b7c6a5d4e3f");
        assert_eq!(identity.email, "alice@acme.example");
        assert_eq!(identity.display_name, "Alice Adams");
        assert_eq!(
            identity.workspace.as_deref(),
            Some("9c8b7a65-4321-4def-8abc-1234567890ab")
        );
        assert_eq!(
            identity.user_id(),
            "gauzy:4f9a1f2e-8c3b-4a52-9d1e-0b7c6a5d4e3f"
        );
    }

    #[test]
    fn gauzy_reads_the_tenant_from_the_nested_object_and_survives_without_one() {
        // Older shapes embed the tenant rather than flattening its id.
        let mut profile = gauzy_profile();
        profile
            .as_object_mut()
            .expect("object")
            .remove(GAUZY_TENANT_ID_FIELD);
        let identity = map_profile(ProviderKind::Gauzy, &profile, None).expect("identity");
        assert_eq!(
            identity.workspace.as_deref(),
            Some("9c8b7a65-4321-4def-8abc-1234567890ab")
        );

        // No tenant at all is not fatal — the server falls through to its
        // other rules — but the login then resolves no binding on its own.
        let object = profile.as_object_mut().expect("object");
        object.remove("tenant");
        let identity = map_profile(ProviderKind::Gauzy, &profile, None).expect("identity");
        assert_eq!(identity.workspace, None);

        // The display name degrades through the fields Gauzy actually has.
        let object = profile.as_object_mut().expect("object");
        object.remove("name");
        let identity = map_profile(ProviderKind::Gauzy, &profile, None).expect("identity");
        assert_eq!(identity.display_name, "Alice");
    }

    /// Gauzy lets an unconfirmed account sign in — it mails a confirmation
    /// link and does not block the login — so this check is Ever Async's own.
    /// An unverified address would otherwise walk straight through a
    /// deployment's `allowed_domains` and match an invitation by email.
    #[test]
    fn an_unverified_gauzy_email_is_rejected() {
        for (verified_at, flag) in [
            (json!(null), json!(false)),
            (json!(""), json!(false)),
            (json!(null), json!(null)),
        ] {
            let mut profile = gauzy_profile();
            profile["emailVerifiedAt"] = verified_at;
            profile["isEmailVerified"] = flag;
            assert_generic_unauthorized(
                map_profile(ProviderKind::Gauzy, &profile, None).unwrap_err(),
            );
        }

        // Both fields absent is unverified, not "probably fine".
        let mut profile = gauzy_profile();
        let object = profile.as_object_mut().expect("object");
        object.remove("emailVerifiedAt");
        object.remove("isEmailVerified");
        assert_generic_unauthorized(map_profile(ProviderKind::Gauzy, &profile, None).unwrap_err());

        // Either field on its own is enough, since Gauzy derives one from the
        // other and older responses may carry only the timestamp.
        let mut profile = gauzy_profile();
        profile
            .as_object_mut()
            .expect("object")
            .remove("isEmailVerified");
        assert!(map_profile(ProviderKind::Gauzy, &profile, None).is_ok());

        let mut profile = gauzy_profile();
        profile["emailVerifiedAt"] = json!(null);
        assert!(map_profile(ProviderKind::Gauzy, &profile, None).is_ok());
    }

    #[test]
    fn a_gauzy_profile_without_an_id_or_an_email_is_rejected() {
        for key in ["id", "email"] {
            let mut profile = gauzy_profile();
            profile.as_object_mut().expect("object").remove(key);
            assert_generic_unauthorized(
                map_profile(ProviderKind::Gauzy, &profile, None).unwrap_err(),
            );
        }
    }

    /// `GET /api/auth/authenticated` is a `@Public()` route that answers a
    /// bare boolean with HTTP 200 — including for a token it rejects — so the
    /// body, not the status, is what has to be read.
    #[test]
    fn the_gauzy_profile_probe_reads_a_bare_boolean() {
        assert_eq!(
            probe_profile(ProviderKind::Gauzy, &json!(true)),
            ProfileProbe::TryFallback
        );
        assert_eq!(
            probe_profile(ProviderKind::Gauzy, &json!(false)),
            ProfileProbe::Denied
        );
        assert_eq!(
            probe_profile(ProviderKind::Gauzy, &gauzy_profile()),
            ProfileProbe::Profile
        );
        // Anything else is "live token, wrong endpoint", not a refusal.
        for odd in [json!(null), json!("ok"), json!([])] {
            assert_eq!(
                probe_profile(ProviderKind::Gauzy, &odd),
                ProfileProbe::TryFallback
            );
        }

        // No other provider has a second endpoint, so nothing else probes.
        for kind in [
            ProviderKind::Slack,
            ProviderKind::Discord,
            ProviderKind::GitHub,
            ProviderKind::Google,
        ] {
            assert_eq!(probe_profile(kind, &json!(false)), ProfileProbe::Profile);
        }
    }

    /// Gauzy's token endpoint answers a failure with a NestJS error body and a
    /// non-2xx status. Either way there is no `access_token`, and the caller
    /// learns nothing beyond "invalid credentials".
    #[test]
    fn a_failed_gauzy_token_exchange_is_a_bare_unauthorized() {
        let bodies = [
            json!({"statusCode": 401, "message": "Invalid client credentials"}),
            json!({"statusCode": 400, "message": "Invalid redirect_uri"}),
            json!({"statusCode": 401, "message": "Authorization code already used"}),
            json!({"token_type": "Bearer", "expires_in": 86400}),
        ];
        for body in bodies {
            let error = extract_access_token(ProviderKind::Gauzy, &body).unwrap_err();
            let text = error.to_string();
            assert!(!text.contains("Invalid"), "leaked the reason: {text}");
            assert!(!text.contains("redirect_uri"), "leaked the reason: {text}");
            assert_generic_unauthorized(error);
        }

        // And the success shape Gauzy documents.
        let good = json!({
            "access_token": "gauzy-fixture-token",
            "token_type": "Bearer",
            "expires_in": 86400,
            "scope": "profile email"
        });
        assert_eq!(
            extract_access_token(ProviderKind::Gauzy, &good).expect("token"),
            "gauzy-fixture-token"
        );
    }

    // ── Verification is mandatory ─────────────────────────────────────

    #[test]
    fn an_unverified_google_email_is_rejected() {
        for value in [json!(false), json!("false"), json!(null), json!(0)] {
            let mut profile = google_profile();
            profile["email_verified"] = value.clone();
            assert_generic_unauthorized(
                map_profile(ProviderKind::Google, &profile, None).unwrap_err(),
            );
        }

        // An absent flag is unverified, not "probably fine".
        let mut profile = google_profile();
        profile
            .as_object_mut()
            .expect("object")
            .remove("email_verified");
        assert_generic_unauthorized(map_profile(ProviderKind::Google, &profile, None).unwrap_err());
    }

    #[test]
    fn an_unverified_github_email_is_rejected() {
        // Primary but not verified.
        let emails = json!([{"email": "alice@acme.example", "primary": true, "verified": false}]);
        assert_generic_unauthorized(
            map_profile(ProviderKind::GitHub, &github_profile(), Some(&emails)).unwrap_err(),
        );

        // Verified but not primary: not an identity either, because which one
        // wins would otherwise depend on array order.
        let emails = json!([{"email": "other@acme.example", "primary": false, "verified": true}]);
        assert_generic_unauthorized(
            map_profile(ProviderKind::GitHub, &github_profile(), Some(&emails)).unwrap_err(),
        );

        // No second call made at all.
        assert_generic_unauthorized(
            map_profile(ProviderKind::GitHub, &github_profile(), None).unwrap_err(),
        );
    }

    #[test]
    fn unverified_slack_and_discord_emails_are_rejected_too() {
        let mut slack = slack_profile();
        slack["email_verified"] = json!(false);
        assert_generic_unauthorized(map_profile(ProviderKind::Slack, &slack, None).unwrap_err());

        let mut discord = discord_profile();
        discord["verified"] = json!(false);
        assert_generic_unauthorized(
            map_profile(ProviderKind::Discord, &discord, None).unwrap_err(),
        );
    }

    #[test]
    fn a_profile_without_an_email_or_a_subject_is_rejected() {
        for key in ["email", "sub"] {
            let mut profile = google_profile();
            profile.as_object_mut().expect("object").remove(key);
            assert_generic_unauthorized(
                map_profile(ProviderKind::Google, &profile, None).unwrap_err(),
            );
        }

        // Blank strings count as absent.
        let mut profile = google_profile();
        profile["email"] = json!("   ");
        assert_generic_unauthorized(map_profile(ProviderKind::Google, &profile, None).unwrap_err());
    }

    #[test]
    fn a_display_name_falls_back_to_the_email() {
        let mut profile = google_profile();
        let object = profile.as_object_mut().expect("object");
        object.remove("name");
        object.remove("given_name");
        let identity = map_profile(ProviderKind::Google, &profile, None).expect("identity");
        assert_eq!(identity.display_name, "alice@acme.example");
    }

    #[test]
    fn a_rejection_never_echoes_the_profile() {
        let mut profile = google_profile();
        profile["email_verified"] = json!(false);
        let error = map_profile(ProviderKind::Google, &profile, None).unwrap_err();
        let text = error.to_string();
        assert!(!text.contains("alice@acme.example"), "leaked: {text}");
        assert!(!text.contains("110248495921238986420"), "leaked: {text}");

        // A Gauzy refusal names neither the person nor their tenant — the
        // tenant id is the one field here that identifies a whole customer.
        let mut profile = gauzy_profile();
        profile["emailVerifiedAt"] = json!(null);
        profile["isEmailVerified"] = json!(false);
        let error = map_profile(ProviderKind::Gauzy, &profile, None).unwrap_err();
        let text = error.to_string();
        assert!(!text.contains("alice@acme.example"), "leaked: {text}");
        assert!(
            !text.contains("9c8b7a65-4321-4def-8abc-1234567890ab"),
            "leaked the tenant id: {text}"
        );
    }
}
