//! Authentication — optional, and off by default.
//!
//! Ever Async is designed to be self-hosted. A team running it on a private
//! network behind a VPN does not want a login wall, so the default is
//! [`AuthMode::LocalTrusted`]: every request is pre-authenticated as a local
//! board principal, exactly as `ever-co/ever-os` does. A deployment reachable
//! from the internet sets `mode = "authenticated"` and every route except the
//! public allowlist then requires a credential.
//!
//! The vocabulary here deliberately mirrors ever-os (`AuthMode`, `Principal`,
//! `Role`, `requires_authentication()`) so the two products read as one
//! family, and [`crate::plugin::AuthProvider`] implements the trait ever-os
//! specifies in `docs/spec/15-auth-and-deployment.md` but never built.

use serde::{Deserialize, Serialize};

use crate::error::{AsyncError, Result};

/// Whether authentication is enforced at all.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum AuthMode {
    /// No credential required; every caller is the local board principal.
    /// The default, because the common self-hosted case is a private network.
    #[default]
    LocalTrusted,
    /// Every route outside the public allowlist requires a valid credential.
    Authenticated,
}

impl AuthMode {
    pub const fn requires_authentication(self) -> bool {
        matches!(self, Self::Authenticated)
    }

    pub const fn wire_str(self) -> &'static str {
        match self {
            Self::LocalTrusted => "local_trusted",
            Self::Authenticated => "authenticated",
        }
    }
}

impl std::str::FromStr for AuthMode {
    type Err = AsyncError;

    fn from_str(s: &str) -> Result<Self> {
        match s {
            "local_trusted" => Ok(Self::LocalTrusted),
            // `strict` is what ever-os's server-side enum calls the same
            // state; accept it so operators can move between the products
            // without relearning the word.
            "authenticated" | "strict" => Ok(Self::Authenticated),
            other => Err(AsyncError::Config(format!(
                "unknown auth mode `{other}` — use `local_trusted` or `authenticated`"
            ))),
        }
    }
}

/// Coarse permission tier. Ordinal on purpose: `Viewer < Operator < Board`,
/// so a check is `has_at_least`, not a scope-set intersection.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize, Default,
)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    /// Read-only: may look at status, policies, digests and the charter.
    #[default]
    Viewer,
    /// May change per-conversation policy and edit the charter.
    Operator,
    /// Full access, including triggering deliveries.
    Board,
}

impl Role {
    pub const fn wire_str(self) -> &'static str {
        match self {
            Self::Viewer => "viewer",
            Self::Operator => "operator",
            Self::Board => "board",
        }
    }
}

impl std::str::FromStr for Role {
    type Err = AsyncError;

    fn from_str(s: &str) -> Result<Self> {
        match s {
            "viewer" => Ok(Self::Viewer),
            "operator" => Ok(Self::Operator),
            "board" => Ok(Self::Board),
            other => Err(AsyncError::Config(format!(
                "unknown role `{other}` — use viewer, operator or board"
            ))),
        }
    }
}

/// A verified caller.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Principal {
    pub user_id: String,
    pub roles: Vec<Role>,
    /// Which chat workspaces this principal may act on. **Empty means all** —
    /// the same wildcard convention ever-os uses for a board principal.
    #[serde(default)]
    pub workspaces: Vec<String>,
}

impl Principal {
    pub fn new(user_id: impl Into<String>, roles: Vec<Role>) -> Self {
        Self {
            user_id: user_id.into(),
            roles,
            workspaces: Vec::new(),
        }
    }

    /// The implicit principal when `mode = "local_trusted"`.
    pub fn local_trusted() -> Self {
        Self::new("local", vec![Role::Board])
    }

    pub fn highest_role(&self) -> Role {
        self.roles.iter().copied().max().unwrap_or(Role::Viewer)
    }

    pub fn has_at_least(&self, required: Role) -> bool {
        self.highest_role() >= required
    }

    pub fn can_access_workspace(&self, workspace: &str) -> bool {
        self.workspaces.is_empty() || self.workspaces.iter().any(|w| w == workspace)
    }

    /// Gate an action, producing the error the HTTP layer turns into a 403.
    pub fn require(&self, required: Role, action: &str) -> Result<()> {
        if self.has_at_least(required) {
            Ok(())
        } else {
            Err(AsyncError::Forbidden {
                action: action.to_string(),
                resource: required.wire_str().to_string(),
            })
        }
    }
}

/// What a caller presented. Providers decide which shapes they understand.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Credential {
    /// `Authorization: Bearer <token>` — API keys and session tokens.
    Bearer(String),
    /// `Authorization: Basic <base64>`, already decoded.
    Basic { user: String, password: String },
    /// A session cookie value.
    Cookie(String),
}

impl Credential {
    /// Parse an `Authorization` header value. Returns `None` for a scheme we
    /// do not understand, which the middleware treats as "no credential".
    pub fn from_authorization(header: &str) -> Option<Self> {
        let (scheme, rest) = header.split_once(' ')?;
        let rest = rest.trim();
        if scheme.eq_ignore_ascii_case("bearer") {
            return Some(Self::Bearer(rest.to_string()));
        }
        if scheme.eq_ignore_ascii_case("basic") {
            let decoded = base64_decode(rest)?;
            let text = String::from_utf8(decoded).ok()?;
            let (user, password) = text.split_once(':')?;
            return Some(Self::Basic {
                user: user.to_string(),
                password: password.to_string(),
            });
        }
        None
    }

    /// Never render the secret — used in trace logs only.
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Bearer(_) => "bearer",
            Self::Basic { .. } => "basic",
            Self::Cookie(_) => "cookie",
        }
    }
}

impl std::fmt::Display for Credential {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // A credential must never be printable; only its shape is.
        write!(f, "<{} credential redacted>", self.kind())
    }
}

/// Minimal standard-alphabet base64 decoder, so the core needs no new
/// dependency just to read a Basic header.
fn base64_decode(input: &str) -> Option<Vec<u8>> {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut lookup = [255u8; 256];
    for (i, c) in TABLE.iter().enumerate() {
        lookup[*c as usize] = i as u8;
    }
    let bytes: Vec<u8> = input
        .bytes()
        .filter(|b| *b != b'=' && !b.is_ascii_whitespace())
        .collect();
    let mut out = Vec::with_capacity(bytes.len() * 3 / 4);
    let mut acc: u32 = 0;
    let mut bits: u32 = 0;
    for b in bytes {
        let v = lookup[b as usize];
        if v == 255 {
            return None;
        }
        acc = (acc << 6) | u32::from(v);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push(((acc >> bits) & 0xFF) as u8);
        }
    }
    Some(out)
}

/// A session handed back by a successful login.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IssuedSession {
    /// The opaque token the client presents as a bearer credential.
    pub token: String,
    pub principal: Principal,
    /// Unix seconds when the token stops being valid, when it expires at all.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<i64>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::str::FromStr;

    #[test]
    fn default_mode_is_off() {
        assert_eq!(AuthMode::default(), AuthMode::LocalTrusted);
        assert!(!AuthMode::default().requires_authentication());
    }

    #[test]
    fn strict_is_accepted_as_an_alias_for_authenticated() {
        assert_eq!(
            AuthMode::from_str("strict").unwrap(),
            AuthMode::Authenticated
        );
        assert_eq!(
            AuthMode::from_str("authenticated").unwrap(),
            AuthMode::Authenticated
        );
        assert!(AuthMode::from_str("nonsense").is_err());
    }

    #[test]
    fn roles_are_ordinal() {
        assert!(Role::Board > Role::Operator);
        assert!(Role::Operator > Role::Viewer);
        let p = Principal::new("u", vec![Role::Operator]);
        assert!(p.has_at_least(Role::Viewer));
        assert!(p.has_at_least(Role::Operator));
        assert!(!p.has_at_least(Role::Board));
    }

    #[test]
    fn require_reports_the_action_and_needed_role() {
        let p = Principal::new("u", vec![Role::Viewer]);
        match p.require(Role::Operator, "charter.write").unwrap_err() {
            AsyncError::Forbidden { action, resource } => {
                assert_eq!(action, "charter.write");
                assert_eq!(resource, "operator");
            }
            other => panic!("expected Forbidden, got {other:?}"),
        }
    }

    #[test]
    fn empty_workspace_list_is_a_wildcard() {
        let board = Principal::local_trusted();
        assert!(board.can_access_workspace("T123"));
        let scoped = Principal {
            user_id: "u".into(),
            roles: vec![Role::Operator],
            workspaces: vec!["T1".into()],
        };
        assert!(scoped.can_access_workspace("T1"));
        assert!(!scoped.can_access_workspace("T2"));
    }

    #[test]
    fn parses_bearer_and_basic_headers() {
        assert_eq!(
            Credential::from_authorization("Bearer abc123"),
            Some(Credential::Bearer("abc123".into()))
        );
        // "alice:s3cret"
        assert_eq!(
            Credential::from_authorization("Basic YWxpY2U6czNjcmV0"),
            Some(Credential::Basic {
                user: "alice".into(),
                password: "s3cret".into()
            })
        );
        assert_eq!(Credential::from_authorization("Digest xyz"), None);
        assert_eq!(Credential::from_authorization("garbage"), None);
    }

    #[test]
    fn credentials_never_render_their_secret() {
        let c = Credential::Bearer("super-secret-token".into());
        let shown = format!("{c}");
        assert!(!shown.contains("super-secret-token"), "leaked: {shown}");
        assert!(shown.contains("bearer"));
    }
}
