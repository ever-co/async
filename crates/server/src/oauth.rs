//! OAuth SSO and tenant switching — the HTTP half of `auth-oauth`.
//!
//! [`ever_async_auth_oauth::OAuthProvider`] verifies people and mints sessions;
//! it deliberately stops short of deciding *which tenant* a login lands in,
//! because an identity provider does not know that. This module is where that
//! decision is made — [`sign_in_principal`] — and where the three routes the
//! dashboard already calls are served:
//!
//! | route | who may call it |
//! |---|---|
//! | `GET /api/v1/auth/oauth/{provider}/start` | anyone (a login cannot require a login) |
//! | `GET /api/v1/auth/oauth/{provider}/callback` | anyone (the identity provider redirects a browser here) |
//! | `POST /api/v1/auth/switch-tenant` | an authenticated caller, for a tenant they already belong to |
//!
//! Two rules run through all of it:
//!
//! - **A tenant is never read from the request.** It comes from a workspace
//!   binding, from a membership row, or from a tenant this code just created —
//!   all of them storage, all of them keyed off an identity the provider
//!   verified. `switch-tenant` is the single place a tenant id travels inbound,
//!   and it is checked against the caller's own memberships before anything
//!   else happens. That check is the entire security boundary of the endpoint.
//! - **A failed sign-in says nothing.** Every refusal — replayed state,
//!   unverified email, disallowed domain, refused code, unreachable provider —
//!   redirects back to the dashboard with the same bare `error` code. Which one
//!   it really was is already in the log, at `debug`, inside the crate.
//!
//! Nothing here logs, formats or stores an authorization code, an access token
//! or a session token.

use axum::extract::{Path, Query, State};
use axum::http::{header, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::Deserialize;

use ever_async_auth_oauth::{OAuthIdentity, OAuthProvider};
use ever_async_core::{
    chrono::Utc, validate_slug, AsyncError, Membership, Principal, Result, Role, Storage, Tenant,
};

use crate::auth::{forbidden, Caller};
use crate::AppState;

/// Where a finished sign-in sends the browser: the dashboard's own root.
const DASHBOARD_ROOT: &str = "/";

/// The whole vocabulary a failed sign-in has. Bare codes, no detail, and the
/// same one for every credential failure — telling a replayed state apart from
/// an unverified email is exactly the probe this refuses to answer.
const ERROR_ACCESS_DENIED: &str = "access_denied";
const ERROR_INVALID_REQUEST: &str = "invalid_request";
const ERROR_UNAUTHORIZED: &str = "unauthorized";
const ERROR_SERVER_ERROR: &str = "server_error";

/// Longest slug stem derived from an email domain, leaving room for the `-2`,
/// `-3`, … a collision appends within the 40 characters a slug may hold.
const SLUG_BASE_MAX: usize = 32;

/// Slug stem for an address whose domain yields nothing usable.
const FALLBACK_SLUG: &str = "tenant";

/// How many slugs to try before giving up on provisioning. Reached only when 32
/// tenants already exist for one email domain, which is a real answer ("pick a
/// slug yourself") rather than something to retry forever.
const MAX_SLUG_ATTEMPTS: usize = 32;

/// Roles a first-time login from a **bound** chat workspace joins with.
///
/// Read-only on purpose: Slack asserting that someone is in team `T0123` is a
/// statement about that Slack, not a decision that they may retune the tenant's
/// policies. An operator promotes from there.
const WORKSPACE_JOIN_ROLES: [Role; 1] = [Role::Viewer];

// ─── Routes ──────────────────────────────────────────────────────────────

/// `GET /api/v1/auth/oauth/{provider}/start` — **public**.
///
/// Builds the identity provider's authorize URL and redirects the browser to
/// it. Nothing is stored here: the crate holds the single-use `state` (and the
/// PKCE verifier, where the provider supports one) against the callback URL,
/// and re-validates both on the way back. There is therefore no cookie to lose
/// and nothing to clean up when someone abandons a login half-way.
pub(crate) async fn start(State(state): State<AppState>, Path(provider): Path<String>) -> Response {
    let Some(oauth) = state.oauth.as_ref() else {
        return not_found();
    };
    // A provider id that is not configured has no button, so it has no route:
    // 404, not a 500, and not a redirect that pretends the login is underway.
    let Ok(redirect_uri) = oauth.callback_url(&provider) else {
        return not_found();
    };

    match oauth.authorize_url(&provider, &redirect_uri) {
        Ok((url, _state)) => redirect(&url),
        Err(AsyncError::NotFound(_)) => not_found(),
        Err(e) => {
            // Only reachable when too many logins are already in flight. The
            // browser is mid-navigation, so send it somewhere it can render.
            tracing::warn!(%provider, error = %e, "oauth: could not start a login");
            dashboard_error(ERROR_SERVER_ERROR)
        }
    }
}

/// The callback's query string. Every field is optional because the identity
/// provider decides what comes back: a refusal carries `error` and no `code`.
#[derive(Debug, Deserialize)]
pub(crate) struct CallbackQuery {
    code: Option<String>,
    state: Option<String>,
    /// The identity provider's own refusal — `access_denied` when someone says
    /// no at the consent screen. Read to distinguish "cancelled" from "broken";
    /// never echoed back to the browser.
    error: Option<String>,
}

/// `GET /api/v1/auth/oauth/{provider}/callback?code&state` — **public**.
///
/// Redeems the code for a verified identity, resolves the tenant from storage,
/// mints a session, and hands the token to the dashboard in the URL
/// **fragment** (see [`handoff`]).
pub(crate) async fn callback(
    State(state): State<AppState>,
    Path(provider): Path<String>,
    Query(query): Query<CallbackQuery>,
) -> Response {
    let Some(oauth) = state.oauth.as_ref() else {
        return not_found();
    };
    // The same URL the login started with — `exchange` refuses a code redeemed
    // against any other one.
    let Ok(redirect_uri) = oauth.callback_url(&provider) else {
        return not_found();
    };

    if query.error.is_some() {
        // Someone declined at the consent screen. Nothing failed.
        tracing::debug!(%provider, "oauth: identity provider returned an error");
        return dashboard_error(ERROR_ACCESS_DENIED);
    }
    let (Some(code), Some(returned_state)) = (query.code.as_deref(), query.state.as_deref()) else {
        tracing::debug!(%provider, "oauth: callback arrived without a code and state");
        return dashboard_error(ERROR_INVALID_REQUEST);
    };

    let identity = match oauth
        .exchange(&provider, code, returned_state, &redirect_uri)
        .await
    {
        Ok(identity) => identity,
        Err(_) => {
            // The crate has already recorded which check refused, at `debug`.
            // Neither the code nor the state is logged here: one is a live
            // credential and the other is what makes it single-use.
            tracing::debug!(%provider, "oauth: callback refused");
            return dashboard_error(ERROR_UNAUTHORIZED);
        }
    };

    let principal = match sign_in_principal(state.pipeline.storage().as_ref(), &identity).await {
        Ok(principal) => principal,
        Err(e) => {
            // Storage is down or out of slugs — an operator's problem, not the
            // caller's, and not a credential failure either.
            tracing::warn!(%provider, error = %e, "oauth: could not resolve a tenant");
            return dashboard_error(ERROR_SERVER_ERROR);
        }
    };

    handoff(&oauth.mint_session(principal).token)
}

/// Body of `POST /api/v1/auth/switch-tenant`.
#[derive(Debug, Deserialize)]
pub(crate) struct SwitchTenantRequest {
    tenant: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CreateTenantRequest {
    slug: String,
    display_name: String,
}

/// An authenticated person may create an independent tenant and becomes its Board.
pub(crate) async fn create_tenant(
    State(state): State<AppState>,
    caller: Caller,
    body: std::result::Result<Json<CreateTenantRequest>, axum::extract::rejection::JsonRejection>,
) -> Response {
    let Some(oauth) = state
        .oauth
        .as_ref()
        .filter(|_| crate::auth::effective_mode(&state).requires_authentication())
    else {
        return (
            axum::http::StatusCode::SERVICE_UNAVAILABLE,
            Json(serde_json::json!({"error":"Tenant creation requires SSO"})),
        )
            .into_response();
    };
    let Ok(Json(input)) = body else {
        return (
            axum::http::StatusCode::BAD_REQUEST,
            Json(serde_json::json!({"error":"Invalid tenant details"})),
        )
            .into_response();
    };
    if validate_slug(&input.slug).is_err()
        || input.slug == ever_async_core::DEFAULT_TENANT
        || input.display_name.trim().is_empty()
        || input.display_name.chars().count() > 120
    {
        return (axum::http::StatusCode::BAD_REQUEST, Json(serde_json::json!({"error":"Use a unique 1-40 character lowercase slug and a name of 1-120 characters"}))).into_response();
    }
    let storage = state.pipeline.storage();
    let tenant = Tenant {
        id: uuid::Uuid::new_v4().to_string(),
        slug: input.slug,
        display_name: input.display_name.trim().to_string(),
        created_at: Utc::now(),
    };
    match storage
        .create_owned_tenant(&tenant, &caller.0.user_id)
        .await
    {
        Ok(_) => {}
        Err(_) => {
            let conflict = storage
                .get_tenant_by_slug(&tenant.slug)
                .await
                .ok()
                .flatten()
                .is_some();
            let status = if conflict {
                axum::http::StatusCode::CONFLICT
            } else {
                axum::http::StatusCode::SERVICE_UNAVAILABLE
            };
            return (status,Json(serde_json::json!({"error":if conflict {"Tenant slug is already taken"} else {"Tenant could not be created"}}))).into_response();
        }
    }
    let Ok(memberships) = storage.list_tenants_for_user(&caller.0.user_id).await else {
        return (axum::http::StatusCode::SERVICE_UNAVAILABLE,Json(serde_json::json!({"error":"Tenant was created; sign in again to refresh memberships"}))).into_response();
    };
    let principal = Principal::in_tenant(caller.0.user_id, tenant.id, vec![Role::Board])
        .with_memberships(memberships);
    (
        axum::http::StatusCode::CREATED,
        Json(oauth.mint_session(principal)),
    )
        .into_response()
}

/// `POST /api/v1/auth/switch-tenant` — **protected**.
///
/// Memberships and roles are refreshed from storage, so newly created tenants
/// become available and an old session cannot restore a role changed since login.
///
/// On success the session is re-issued bound to the new tenant, carrying the
/// roles held *there* rather than the ones held before. The old token keeps
/// working until it expires; it is bound to the old tenant, which is the point
/// — the token *is* the tenant, and there is no server-side "current tenant"
/// pointer for a request to move.
pub(crate) async fn switch_tenant(
    State(state): State<AppState>,
    caller: Caller,
    Json(request): Json<SwitchTenantRequest>,
) -> Response {
    let Some(oauth) = state.oauth.as_ref() else {
        // Unreachable through this crate's router — the route is mounted only
        // when a provider that can mint sessions is configured.
        return not_found();
    };

    let current = &caller.0;
    // ⚠ Never skip this. `roles_in` returning `Some` implies membership, but
    // the intent is stated separately so removing either half is a visibly
    // deliberate act rather than a refactor.
    let refreshed =
        if crate::auth::effective_mode(&state) == ever_async_core::AuthMode::LocalTrusted {
            Ok(vec![Membership::new(
                ever_async_core::DEFAULT_TENANT,
                vec![Role::Board],
            )])
        } else {
            state
                .pipeline
                .storage()
                .list_tenants_for_user(&current.user_id)
                .await
        };
    let Ok(memberships) = refreshed else {
        return forbidden();
    };
    if !memberships.iter().any(|m| m.tenant == request.tenant) {
        tracing::debug!(
            user = %current.user_id,
            "switch-tenant refused: the caller does not belong to the requested tenant"
        );
        return forbidden();
    }
    let Some(roles) = roles_in(&memberships, &request.tenant) else {
        tracing::debug!(user = %current.user_id, "switch-tenant refused: no roles in that tenant");
        return forbidden();
    };

    let switched = Principal {
        workspaces: current.workspaces.clone(),
        ..Principal::in_tenant(current.user_id.clone(), request.tenant, roles)
            .with_memberships(memberships)
    };
    tracing::info!(user = %switched.user_id, tenant = %switched.tenant, "switched tenant");
    Json(oauth.mint_session(switched)).into_response()
}

/// The `sso_providers` array for `GET /api/v1/auth/mode`: one entry per
/// identity provider this deployment enabled, in the crate's stable order.
/// Empty — never absent — when no OAuth provider is registered, because the
/// dashboard renders one button per entry and an absent list is not "no
/// buttons" to a JSON reader that was not written carefully.
pub(crate) fn sso_providers(oauth: Option<&OAuthProvider>) -> Vec<serde_json::Value> {
    let Some(provider) = oauth else {
        return Vec::new();
    };
    provider
        .enabled_providers()
        .into_iter()
        .map(|kind| serde_json::json!({ "id": kind.id(), "name": kind.display_name() }))
        .collect()
}

// ─── Tenant resolution ───────────────────────────────────────────────────

/// Which tenant a verified identity signs in to, and the [`Principal`] that
/// carries it.
///
/// Precedence, most specific first. Every branch derives the tenant from
/// **storage or from what the identity provider itself asserted** — never from
/// a path segment, query parameter, header or body field. That is the whole
/// isolation guarantee: a caller who could name their tenant could name
/// someone else's.
///
/// 1. **The workspace binding.** A Slack login carries the id of the team the
///    person signed in from, and an installation bound that team to a tenant.
///    This is the no-picker path: someone from Acme's Slack lands in Acme.
/// 2. **An existing membership.** Anyone who has been here before — or who an
///    operator invited by email address before they ever signed in — already
///    belongs somewhere. The first membership becomes the active tenant and
///    *all* of them are attached, so the dashboard's switcher has something to
///    switch between and `switch-tenant` has something to check against.
/// 3. **A fresh tenant.** Nobody has seen this person: they get their own,
///    empty, and are the board of it. This is the open-signup path, and it is
///    safe precisely because the tenant is empty — isolation is enforced in the
///    storage layer, so a stranger can reach nothing but rows they create.
async fn sign_in_principal(storage: &dyn Storage, identity: &OAuthIdentity) -> Result<Principal> {
    let user_id = identity.user_id();

    let mut memberships = storage.list_tenants_for_user(&user_id).await?;
    if memberships.is_empty() {
        // Fall back to the address: an invitation can only name an email,
        // because there is no provider subject to type before a first login.
        memberships = storage.list_tenants_for_user(&identity.email).await?;
        // Persist verified invitations against the stable provider subject so
        // later authorization can refresh membership without trusting a session snapshot.
        for membership in &memberships {
            storage.upsert_membership(&user_id, membership).await?;
        }
    }

    // 1 ─ the chat workspace this login came from, when it is bound.
    if let Some(workspace) = identity.workspace.as_deref() {
        if let Some(binding) = storage
            .workspace_binding(&identity.provider, workspace)
            .await?
        {
            let roles = match roles_in(&memberships, &binding.tenant) {
                Some(roles) => roles,
                None => {
                    // First login from a bound workspace: join it, and record
                    // that so the tenant survives into the switcher and an
                    // operator has a row to promote.
                    let joined = Membership {
                        tenant: binding.tenant.clone(),
                        tenant_name: non_empty(&binding.label)
                            .unwrap_or(&binding.tenant)
                            .to_string(),
                        roles: WORKSPACE_JOIN_ROLES.to_vec(),
                    };
                    storage.upsert_membership(&user_id, &joined).await?;
                    let roles = joined.roles.clone();
                    memberships.push(joined);
                    roles
                }
            };
            return Ok(principal(user_id, binding.tenant, roles, memberships));
        }
    }

    // 2 ─ somewhere this person already belongs.
    if let Some(first) = memberships.first() {
        let (tenant, roles) = (first.tenant.clone(), first.roles.clone());
        return Ok(principal(user_id, tenant, roles, memberships));
    }

    // 3 ─ nobody at all: their own empty tenant.
    let provisioned = provision_tenant(storage, identity, &user_id).await?;
    let (tenant, roles) = (provisioned.tenant.clone(), provisioned.roles.clone());
    Ok(principal(user_id, tenant, roles, vec![provisioned]))
}

/// Create the tenant a brand-new sign-in lands in, and the membership that puts
/// them in charge of it.
///
/// The slug comes from the email domain, so `alice@acme.example` gets `acme`
/// rather than an opaque id — and a colliding slug is suffixed rather than
/// shared, because two tenants that happen to share a domain are still two
/// tenants. `create_tenant` is the authority on collisions: two signups racing
/// on the same domain can both see a free slug, and exactly one of them gets
/// it.
async fn provision_tenant(
    storage: &dyn Storage,
    identity: &OAuthIdentity,
    user_id: &str,
) -> Result<Membership> {
    let base = slug_from_email(&identity.email);
    let display_name = email_domain(&identity.email)
        .unwrap_or(base.as_str())
        .to_string();

    for attempt in 0..MAX_SLUG_ATTEMPTS {
        let slug = candidate_slug(&base, attempt);
        // Belt and braces: `slug_from_email` only emits valid slugs, and
        // `create_tenant` validates again. A slug that would be ambiguous in a
        // URL must never reach storage.
        if validate_slug(&slug).is_err() {
            continue;
        }
        if storage.get_tenant_by_slug(&slug).await?.is_some() {
            continue;
        }

        let tenant = Tenant {
            // Id and slug are the same string, exactly as `Tenant::default_tenant`
            // does it. The dedupe above is what makes it unique.
            id: slug.clone(),
            slug,
            display_name: display_name.clone(),
            created_at: Utc::now(),
        };
        let membership = match storage.create_owned_tenant(&tenant, user_id).await {
            Ok(membership) => membership,
            Err(e) => {
                tracing::debug!(slug = %tenant.slug, error = %e, "tenant slug taken; trying the next");
                continue;
            }
        };
        tracing::info!(tenant = %tenant.id, "provisioned a tenant for a new sign-in");
        return Ok(membership);
    }

    Err(AsyncError::Storage(format!(
        "no free tenant slug near `{base}` after {MAX_SLUG_ATTEMPTS} attempts"
    )))
}

/// A slug stem from an email domain: `alice@Acme-Corp.example` → `acme-corp-example`.
///
/// Anything outside `a-z0-9` becomes a single `-`, and leading/trailing dashes
/// are trimmed, so the result satisfies [`validate_slug`] by construction. An
/// address with no usable domain yields [`FALLBACK_SLUG`] rather than an error:
/// the person is already verified, and refusing to name their tenant would be a
/// strange place to fail.
fn slug_from_email(email: &str) -> String {
    let domain = email_domain(email).unwrap_or_default();
    let mut slug = String::with_capacity(domain.len());
    for c in domain.chars() {
        let c = c.to_ascii_lowercase();
        if c.is_ascii_lowercase() || c.is_ascii_digit() {
            slug.push(c);
        } else if !slug.ends_with('-') && !slug.is_empty() {
            slug.push('-');
        }
    }
    slug.truncate(SLUG_BASE_MAX);
    while slug.ends_with('-') {
        slug.pop();
    }
    if slug.is_empty() {
        return FALLBACK_SLUG.to_string();
    }
    slug
}

/// `base`, then `base-2`, `base-3`, … for each successive attempt.
fn candidate_slug(base: &str, attempt: usize) -> String {
    if attempt == 0 {
        return base.to_string();
    }
    format!("{base}-{}", attempt + 1)
}

/// The part after the `@`, when there is a non-empty one.
fn email_domain(email: &str) -> Option<&str> {
    email.rsplit_once('@').and_then(|(_, domain)| {
        let domain = domain.trim();
        (!domain.is_empty()).then_some(domain)
    })
}

fn non_empty(text: &str) -> Option<&str> {
    (!text.is_empty()).then_some(text)
}

/// Roles held in `tenant`, from a membership list.
fn roles_in(memberships: &[Membership], tenant: &str) -> Option<Vec<Role>> {
    memberships
        .iter()
        .find(|membership| membership.tenant == tenant)
        .map(|membership| membership.roles.clone())
}

fn principal(
    user_id: String,
    tenant: String,
    roles: Vec<Role>,
    memberships: Vec<Membership>,
) -> Principal {
    Principal::in_tenant(user_id, tenant, roles).with_memberships(memberships)
}

// ─── Responses ───────────────────────────────────────────────────────────

/// Hand a freshly minted session to the dashboard in the URL **fragment**.
///
/// `takeOAuthHandoff` in `packages/apps/dashboard/src/api.ts` reads
/// `#token=…` first and scrubs the address bar in the same breath, so this
/// matches what the client already implements. It is also the only shape that
/// is safe: a fragment is never sent to a server, so the token stays out of
/// access logs, out of `Referer` headers and out of anything an intermediary
/// records. Putting it in the query string instead is precisely the mistake
/// `docs/integrations/gauzy-sso.md` refuses to copy from the Plane handoff.
fn handoff(token: &str) -> Response {
    redirect(&format!(
        "{DASHBOARD_ROOT}#token={}",
        urlencoding::encode(token)
    ))
}

/// Send the browser back to the dashboard carrying one bare error code.
///
/// The dashboard shows it as "Sign-in did not complete — …". It names no user,
/// no domain and no check: an attacker learns nothing from the difference
/// between a replayed state and an email their allowlist refused.
fn dashboard_error(code: &str) -> Response {
    redirect(&format!("{DASHBOARD_ROOT}#error={code}"))
}

/// A 302, and never a cached one — the `Location` of a completed sign-in
/// carries a session token in its fragment.
fn redirect(location: &str) -> Response {
    match HeaderValue::from_str(location) {
        Ok(value) => (
            StatusCode::FOUND,
            [
                (header::LOCATION, value),
                (header::CACHE_CONTROL, HeaderValue::from_static("no-store")),
            ],
        )
            .into_response(),
        Err(_) => {
            // Unreachable: every location here is either an authorize URL the
            // crate built or a fragment of hex. Refuse rather than emit a
            // half-formed header.
            tracing::warn!("oauth: refusing to redirect to an unrepresentable location");
            (StatusCode::INTERNAL_SERVER_ERROR, "internal error").into_response()
        }
    }
}

/// Same shape as [`crate::error_response`]'s 404, so an unconfigured provider
/// is indistinguishable from a route that was never mounted.
fn not_found() -> Response {
    (StatusCode::NOT_FOUND, "not found").into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use ever_async_core::{MemoryStorage, WorkspaceBinding};

    fn identity(email: &str, workspace: Option<&str>) -> OAuthIdentity {
        OAuthIdentity {
            provider: "slack".to_string(),
            subject: "U0R7JM".to_string(),
            email: email.to_string(),
            display_name: "Alice Adams".to_string(),
            workspace: workspace.map(str::to_string),
        }
    }

    // ── Slugs ─────────────────────────────────────────────────────────

    #[test]
    fn a_slug_comes_from_the_email_domain_and_is_always_valid() {
        for (email, expected) in [
            ("alice@acme.example", "acme-example"),
            ("alice@ACME-Corp.example", "acme-corp-example"),
            ("alice+tag@ever.co", "ever-co"),
            // Nothing usable in the domain, and nothing usable at all.
            ("alice@...", FALLBACK_SLUG),
            ("not-an-address", FALLBACK_SLUG),
            ("alice@", FALLBACK_SLUG),
        ] {
            let slug = slug_from_email(email);
            assert_eq!(slug, expected, "{email}");
            assert!(validate_slug(&slug).is_ok(), "{slug} is not a valid slug");
        }

        // A very long domain is cut to something a URL can hold, and the cut
        // never leaves a trailing dash behind.
        let long = format!("alice@{}.example", "a-b".repeat(30));
        let slug = slug_from_email(&long);
        assert!(slug.len() <= SLUG_BASE_MAX);
        assert!(validate_slug(&slug).is_ok(), "{slug}");
        for attempt in 0..MAX_SLUG_ATTEMPTS {
            let candidate = candidate_slug(&slug, attempt);
            assert!(validate_slug(&candidate).is_ok(), "{candidate}");
        }
    }

    // ── Tenant resolution ─────────────────────────────────────────────

    /// The no-picker path: the Slack team the login came from is bound, so
    /// that binding decides the tenant and nothing else gets a vote.
    #[tokio::test]
    async fn a_bound_workspace_decides_the_tenant() {
        let storage = MemoryStorage::new();
        storage
            .bind_workspace(&WorkspaceBinding {
                channel: "slack".to_string(),
                workspace: "T0123".to_string(),
                tenant: "acme".to_string(),
                label: "Acme Corp".to_string(),
                installed_at: Utc::now(),
            })
            .await
            .expect("bind");

        let principal = sign_in_principal(&storage, &identity("alice@acme.example", Some("T0123")))
            .await
            .expect("sign in");

        assert_eq!(principal.tenant, "acme");
        assert_eq!(principal.user_id, "slack:U0R7JM");
        // Joining a workspace is not the same as being trusted to retune it.
        assert_eq!(principal.roles, vec![Role::Viewer]);
        assert_eq!(principal.memberships.len(), 1);
        assert_eq!(principal.memberships[0].tenant_name, "Acme Corp");

        // The join was recorded, so a second login is the membership path and
        // an operator has a row to promote.
        let held = storage
            .list_tenants_for_user("slack:U0R7JM")
            .await
            .expect("memberships");
        assert_eq!(held.len(), 1);
        assert_eq!(held[0].tenant, "acme");

        // No second tenant was invented along the way.
        assert!(storage
            .get_tenant_by_slug("acme-example")
            .await
            .expect("lookup")
            .is_none());
    }

    /// An unbound workspace is not a tenant claim: the login falls through to
    /// the ordinary paths rather than guessing.
    #[tokio::test]
    async fn an_unbound_workspace_does_not_resolve_a_tenant() {
        let storage = MemoryStorage::new();
        let principal = sign_in_principal(&storage, &identity("alice@acme.example", Some("T9999")))
            .await
            .expect("sign in");
        assert_eq!(principal.tenant, "acme-example", "should have provisioned");
    }

    /// Someone who already belongs somewhere lands there, with every membership
    /// attached so the switcher works.
    #[tokio::test]
    async fn existing_memberships_win_and_all_of_them_travel() {
        let storage = MemoryStorage::new();
        for (tenant, role) in [("acme", Role::Operator), ("globex", Role::Viewer)] {
            storage
                .upsert_membership("slack:U0R7JM", &Membership::new(tenant, vec![role]))
                .await
                .expect("membership");
        }

        let principal = sign_in_principal(&storage, &identity("alice@acme.example", None))
            .await
            .expect("sign in");
        assert_eq!(principal.tenant, "acme");
        assert_eq!(principal.roles, vec![Role::Operator]);
        assert_eq!(principal.memberships.len(), 2);
        assert!(principal.may_act_in("globex"));
        assert_eq!(principal.roles_in("globex"), Some(vec![Role::Viewer]));
    }

    /// An operator can only invite an address — there is no provider subject to
    /// type before a first login — so an invitation keyed by email is honoured.
    #[tokio::test]
    async fn an_invitation_by_email_is_found() {
        let storage = MemoryStorage::new();
        storage
            .upsert_membership(
                "alice@acme.example",
                &Membership::new("acme", vec![Role::Board]),
            )
            .await
            .expect("membership");

        let principal = sign_in_principal(&storage, &identity("alice@acme.example", None))
            .await
            .expect("sign in");
        assert_eq!(principal.tenant, "acme");
        assert_eq!(principal.roles, vec![Role::Board]);
    }

    /// Open signup: a stranger gets their own tenant, is the board of it, and
    /// it is empty — which is what makes handing it out safe.
    #[tokio::test]
    async fn a_stranger_gets_their_own_empty_tenant() {
        let storage = MemoryStorage::new();
        let principal = sign_in_principal(&storage, &identity("stranger@gmail.com", None))
            .await
            .expect("sign in");

        assert_eq!(principal.tenant, "gmail-com");
        assert_eq!(principal.roles, vec![Role::Board]);
        assert_eq!(principal.memberships.len(), 1);

        let tenant = storage
            .get_tenant("gmail-com")
            .await
            .expect("lookup")
            .expect("tenant was created");
        assert_eq!(tenant.slug, "gmail-com");
        assert_eq!(tenant.display_name, "gmail.com");
        assert!(storage
            .get_charter(&principal.tenant)
            .await
            .expect("charter")
            .is_none());
        assert!(storage
            .get_policy(&principal.tenant, "slack", "C1")
            .await
            .expect("policy")
            .is_none());

        // Signing in again finds the membership instead of provisioning twice.
        let again = sign_in_principal(&storage, &identity("stranger@gmail.com", None))
            .await
            .expect("sign in");
        assert_eq!(again.tenant, "gmail-com");
        assert_eq!(again.memberships.len(), 1);
    }

    /// Two strangers on one public domain are two tenants, not one shared one.
    #[tokio::test]
    async fn a_colliding_slug_is_suffixed_never_shared() {
        let storage = MemoryStorage::new();
        let first = sign_in_principal(&storage, &identity("one@gmail.com", None))
            .await
            .expect("sign in");

        let second = OAuthIdentity {
            subject: "U-SECOND".to_string(),
            ..identity("two@gmail.com", None)
        };
        let second = sign_in_principal(&storage, &second).await.expect("sign in");

        assert_eq!(first.tenant, "gmail-com");
        assert_eq!(second.tenant, "gmail-com-2");
        assert_ne!(first.tenant, second.tenant);
        assert!(!second.may_act_in(&first.tenant));
    }
}
