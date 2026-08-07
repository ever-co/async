//! The four identity providers, and the pure functions that turn their
//! profile JSON into an [`OAuthIdentity`].
//!
//! Everything in this module is deliberately free of I/O: endpoints and scopes
//! are constants, and mapping a profile is a function from JSON to an identity.
//! That is what lets the whole shape of every provider be tested against
//! recorded fixtures without a network.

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

/// One supported identity provider.
///
/// Each is configured and enabled independently: a deployment may offer only
/// "Sign in with Slack", or all four, or none at all.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum ProviderKind {
    /// Slack, over OpenID Connect. The only one that yields a workspace id.
    Slack,
    /// Discord OAuth2.
    Discord,
    /// GitHub OAuth apps.
    GitHub,
    /// Google, over OpenID Connect.
    Google,
}

impl ProviderKind {
    /// Every provider this crate speaks, in a stable order.
    pub const ALL: [ProviderKind; 4] = [
        ProviderKind::Slack,
        ProviderKind::Discord,
        ProviderKind::GitHub,
        ProviderKind::Google,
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
        }
    }

    /// Human label for a "Sign in with …" button.
    pub const fn display_name(self) -> &'static str {
        match self {
            Self::Slack => "Slack",
            Self::Discord => "Discord",
            Self::GitHub => "GitHub",
            Self::Google => "Google",
        }
    }

    /// Where the browser is sent to start the flow.
    pub const fn authorize_endpoint(self) -> &'static str {
        match self {
            Self::Slack => "https://slack.com/openid/connect/authorize",
            Self::Discord => "https://discord.com/oauth2/authorize",
            Self::GitHub => "https://github.com/login/oauth/authorize",
            Self::Google => "https://accounts.google.com/o/oauth2/v2/auth",
        }
    }

    /// Where the authorization code is redeemed for an access token.
    pub const fn token_endpoint(self) -> &'static str {
        match self {
            Self::Slack => "https://slack.com/api/openid.connect.token",
            Self::Discord => "https://discord.com/api/oauth2/token",
            Self::GitHub => "https://github.com/login/oauth/access_token",
            Self::Google => "https://oauth2.googleapis.com/token",
        }
    }

    /// Where the profile is read once the token is in hand.
    pub const fn userinfo_endpoint(self) -> &'static str {
        match self {
            Self::Slack => "https://slack.com/api/openid.connect.userInfo",
            Self::Discord => "https://discord.com/api/users/@me",
            Self::GitHub => "https://api.github.com/user",
            Self::Google => "https://openidconnect.googleapis.com/v1/userinfo",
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
        }
    }

    /// Whether the provider understands PKCE (`code_challenge` + `S256`).
    ///
    /// Google and Discord document support; **GitHub's OAuth apps and Slack's
    /// OpenID Connect do not**, and some authorization servers reject requests
    /// carrying parameters they do not know, so the default here is per
    /// provider rather than "always on". A deployment can override it with
    /// `pkce = true|false` in the provider's config section if an upstream
    /// changes its mind before this constant does.
    ///
    /// PKCE is not what makes the flow safe here — this is a confidential
    /// client with a secret, and the single-use `state` is what defeats replay.
    /// PKCE is defence in depth for a leaked authorization code.
    pub const fn supports_pkce(self) -> bool {
        match self {
            Self::Google | Self::Discord => true,
            Self::Slack | Self::GitHub => false,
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
    }
}
