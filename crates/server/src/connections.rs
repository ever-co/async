//! Authenticated tenant connection management. Credentials never enter response DTOs.
use crate::{auth::Caller, AppState};
use axum::{
    extract::{Path, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    Json,
};
use ever_async_core::{
    chrono::Utc, AuthMode, ConnectionCipher, ConnectionSecrets, ConnectionVerifier,
    ResolvedConnection, Role, Storage, TenantConnection, WorkspaceBinding,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{collections::BTreeMap, sync::Arc};

pub struct ConnectionManager {
    storage: Arc<dyn Storage>,
    cipher: ConnectionCipher,
    verifier: Arc<dyn ConnectionVerifier>,
}
impl ConnectionManager {
    pub fn new(
        storage: Arc<dyn Storage>,
        cipher: ConnectionCipher,
        verifier: Arc<dyn ConnectionVerifier>,
    ) -> Self {
        Self {
            storage,
            cipher,
            verifier,
        }
    }
    fn view(&self, record: TenantConnection) -> Result<ConnectionView, ManagementError> {
        let secrets = self.cipher.decrypt(&record).map_err(|_| unavailable())?;
        let secret_fields: Vec<String> = secrets
            .values()
            .iter()
            .filter(|(_, v)| !v.is_empty())
            .map(|(k, _)| k.clone())
            .collect();
        let ingress_path = matches!(record.provider.as_str(), "slack" | "discord")
            .then(|| format!("/ingress/connections/{}", record.id));
        Ok(ConnectionView {
            id: record.id,
            provider: record.provider,
            label: record.label,
            enabled: record.enabled,
            settings: record.settings,
            workspace: record.workspace,
            revision: record.revision,
            credentials_configured: !secret_fields.is_empty(),
            secret_fields,
            ingress_path,
        })
    }
    async fn sources(&self, record: &TenantConnection) -> Result<(), ManagementError> {
        if record.provider != "gauzy" {
            return Ok(());
        }
        let Some(value) = record.settings.get("source_connection_ids") else {
            return Ok(());
        };
        let Some(ids) = value.as_array() else {
            return Err(invalid());
        };
        if ids.len() > 100 {
            return Err(invalid());
        }
        for id in ids {
            let Some(id) = id.as_str() else {
                return Err(invalid());
            };
            let source = self
                .storage
                .get_connection(&record.tenant, id)
                .await
                .map_err(|_| unavailable())?
                .ok_or_else(invalid)?;
            if !matches!(source.provider.as_str(), "slack" | "discord") {
                return Err(invalid());
            }
        }
        Ok(())
    }
    async fn persist(
        &self,
        mut record: TenantConnection,
        secrets: ConnectionSecrets,
        expected: Option<u64>,
        verify: bool,
    ) -> Result<ConnectionView, ManagementError> {
        validate_settings(&record.provider, &record.settings)?;
        self.sources(&record).await?;
        record.encrypted_secrets = self
            .cipher
            .encrypt(&record.tenant, &record.id, &record.provider, &secrets)
            .map_err(|_| unavailable())?;
        let binding = if verify {
            let verified = self
                .verifier
                .verify(&ResolvedConnection {
                    record: record.clone(),
                    secrets,
                })
                .await
                .map_err(|_| verification_failed())?;
            validate_settings(&record.provider, &verified.settings)?;
            record.settings = verified.settings;
            record.workspace = verified.workspace;
            record.workspace.as_ref().map(|workspace| WorkspaceBinding {
                channel: record.provider.clone(),
                workspace: workspace.clone(),
                tenant: record.tenant.clone(),
                label: record.label.clone(),
                installed_at: Utc::now(),
            })
        } else {
            None
        };
        if !self
            .storage
            .save_connection(&record.tenant, &record, expected, binding.as_ref())
            .await
            .map_err(|_| unavailable())?
        {
            return Err(problem(
                StatusCode::CONFLICT,
                "Connection changed or workspace already belongs to another tenant",
            ));
        }
        // Storage is authoritative. Runtime reload errors must never make a saved revision look unsaved.
        if self.verifier.refresh().await.is_err() {
            tracing::warn!("connection runtime refresh failed after save");
        }
        self.view(record)
    }
}

#[derive(Serialize)]
pub struct ConnectionView {
    id: String,
    provider: String,
    label: String,
    enabled: bool,
    settings: Value,
    workspace: Option<String>,
    revision: u64,
    credentials_configured: bool,
    secret_fields: Vec<String>,
    ingress_path: Option<String>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CreateConnection {
    provider: String,
    label: String,
    #[serde(default = "enabled")]
    enabled: bool,
    #[serde(default = "empty_settings")]
    settings: Value,
    #[serde(default)]
    secrets: BTreeMap<String, String>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct UpdateConnection {
    revision: u64,
    label: Option<String>,
    enabled: Option<bool>,
    settings: Option<Value>,
    secrets: Option<BTreeMap<String, String>>,
}
fn enabled() -> bool {
    true
}
fn empty_settings() -> Value {
    json!({})
}

fn manager(state: &AppState) -> Result<&ConnectionManager, ManagementError> {
    state.connections.as_deref().ok_or_else(unavailable)
}
async fn authorize(
    state: &AppState,
    caller: &Caller,
    required: Role,
) -> Result<(), ManagementError> {
    if crate::auth::effective_mode(state) == AuthMode::LocalTrusted {
        return if caller.0.has_at_least(required) {
            Ok(())
        } else {
            Err(problem(
                StatusCode::FORBIDDEN,
                "Tenant membership is required",
            ))
        };
    }
    let memberships = state
        .pipeline
        .storage()
        .list_tenants_for_user(&caller.0.user_id)
        .await
        .map_err(|_| unavailable())?;
    if memberships
        .iter()
        .any(|m| m.tenant == caller.tenant() && m.roles.iter().any(|role| *role >= required))
    {
        Ok(())
    } else {
        Err(problem(
            StatusCode::FORBIDDEN,
            "Tenant membership with the required role is needed",
        ))
    }
}
pub(crate) async fn list(State(state): State<AppState>, caller: Caller) -> Response {
    let result = async {
        authorize(&state, &caller, Role::Viewer).await?;
        let manager = manager(&state)?;
        let records = manager
            .storage
            .list_connections(caller.tenant())
            .await
            .map_err(|_| unavailable())?;
        let views: Result<Vec<_>, _> = records
            .into_iter()
            .map(|record| manager.view(record))
            .collect();
        Ok::<_, ManagementError>(Json(json!({"connections":views?})).into_response())
    }
    .await;
    result.unwrap_or_else(IntoResponse::into_response)
}
pub(crate) async fn create(
    State(state): State<AppState>,
    caller: Caller,
    body: Result<Json<CreateConnection>, axum::extract::rejection::JsonRejection>,
) -> Response {
    let result = async {
        authorize(&state, &caller, Role::Board).await?;
        let Json(input) = body.map_err(|_| invalid())?;
        let manager = manager(&state)?;
        let label = validate_label(&input.label)?;
        validate_secrets(&input.provider, &input.secrets)?;
        let id = uuid::Uuid::new_v4().to_string();
        let secrets = ConnectionSecrets::new(input.secrets);
        let record = TenantConnection {
            id: id.clone(),
            tenant: caller.tenant().to_string(),
            provider: input.provider.clone(),
            label,
            enabled: input.enabled,
            settings: input.settings,
            workspace: None,
            revision: 1,
            encrypted_secrets: manager
                .cipher
                .encrypt(caller.tenant(), &id, &input.provider, &secrets)
                .map_err(|_| unavailable())?,
        };
        let view = manager.persist(record, secrets, None, true).await?;
        Ok::<_, ManagementError>((StatusCode::CREATED, Json(view)).into_response())
    }
    .await;
    result.unwrap_or_else(IntoResponse::into_response)
}
pub(crate) async fn update(
    State(state): State<AppState>,
    caller: Caller,
    Path(id): Path<String>,
    body: Result<Json<UpdateConnection>, axum::extract::rejection::JsonRejection>,
) -> Response {
    let result = async {
        authorize(&state, &caller, Role::Board).await?;
        let Json(input) = body.map_err(|_| invalid())?;
        let manager = manager(&state)?;
        let mut record = manager
            .storage
            .get_connection(caller.tenant(), &id)
            .await
            .map_err(|_| unavailable())?
            .ok_or_else(not_found)?;
        if input.revision != record.revision {
            return Err(problem(
                StatusCode::CONFLICT,
                "Connection changed; reload before saving",
            ));
        }
        let disable_only =
            input.enabled == Some(false) && input.settings.is_none() && input.secrets.is_none();
        let mut secrets = manager.cipher.decrypt(&record).map_err(|_| unavailable())?;
        if let Some(values) = input.secrets {
            validate_secrets(&record.provider, &values)?;
            secrets.merge(values);
        }
        if let Some(label) = input.label {
            record.label = validate_label(&label)?;
        }
        if let Some(settings) = input.settings {
            record.settings = settings;
        }
        if let Some(enabled) = input.enabled {
            record.enabled = enabled;
        }
        record.revision = record.revision.checked_add(1).ok_or_else(invalid)?;
        let view = manager
            .persist(record, secrets, Some(input.revision), !disable_only)
            .await?;
        Ok::<_, ManagementError>(Json(view).into_response())
    }
    .await;
    result.unwrap_or_else(IntoResponse::into_response)
}
pub(crate) async fn test(
    State(state): State<AppState>,
    caller: Caller,
    Path(id): Path<String>,
) -> Response {
    let result = async {
        authorize(&state, &caller, Role::Board).await?;
        let manager = manager(&state)?;
        let record = manager
            .storage
            .get_connection(caller.tenant(), &id)
            .await
            .map_err(|_| unavailable())?
            .ok_or_else(not_found)?;
        manager.sources(&record).await?;
        let secrets = manager.cipher.decrypt(&record).map_err(|_| unavailable())?;
        let expected_workspace = record.workspace.clone();
        let verified = manager
            .verifier
            .verify(&ResolvedConnection { record, secrets })
            .await
            .map_err(|_| verification_failed())?;
        if verified.workspace != expected_workspace {
            return Err(verification_failed());
        }
        Ok::<_, ManagementError>(
            Json(json!({"ok":true,"workspace":verified.workspace,"message":"Connection verified"}))
                .into_response(),
        )
    }
    .await;
    result.unwrap_or_else(IntoResponse::into_response)
}
fn validate_label(label: &str) -> Result<String, ManagementError> {
    let label = label.trim();
    if label.is_empty() || label.chars().count() > 120 {
        Err(invalid())
    } else {
        Ok(label.to_string())
    }
}
fn validate_secrets(
    provider: &str,
    secrets: &BTreeMap<String, String>,
) -> Result<(), ManagementError> {
    let keys: &[&str] = match provider {
        "slack" => &["bot_token", "signing_secret"],
        "discord" => &["bot_token"],
        "gauzy" => &["api_key", "api_secret"],
        _ => return Err(invalid()),
    };
    if secrets
        .iter()
        .any(|(k, v)| !keys.contains(&k.as_str()) || v.is_empty() || v.len() > 8192)
    {
        Err(invalid())
    } else {
        Ok(())
    }
}
fn validate_settings(provider: &str, settings: &Value) -> Result<(), ManagementError> {
    let keys: &[&str] = match provider {
        "slack" => &["expected_workspace", "application_id", "bot_user_id"],
        "discord" => &[
            "guild_id",
            "public_key",
            "application_id",
            "gateway_message_content_enabled",
        ],
        "gauzy" => &[
            "base_url",
            "app_base_url",
            "integration_id",
            "tenant_id",
            "organization_id",
            "source_connection_ids",
        ],
        _ => return Err(invalid()),
    };
    let Some(values) = settings.as_object() else {
        return Err(invalid());
    };
    if values.keys().any(|key| !keys.contains(&key.as_str())) || settings.to_string().len() > 16384
    {
        Err(invalid())
    } else {
        Ok(())
    }
}
struct ManagementError {
    status: StatusCode,
    message: &'static str,
}
impl IntoResponse for ManagementError {
    fn into_response(self) -> Response {
        (self.status, Json(json!({"error":self.message}))).into_response()
    }
}
fn problem(status: StatusCode, message: &'static str) -> ManagementError {
    ManagementError { status, message }
}
fn invalid() -> ManagementError {
    problem(StatusCode::BAD_REQUEST, "Invalid connection configuration")
}
fn not_found() -> ManagementError {
    problem(StatusCode::NOT_FOUND, "Connection not found")
}
fn unavailable() -> ManagementError {
    problem(
        StatusCode::SERVICE_UNAVAILABLE,
        "Connection management is unavailable",
    )
}
fn verification_failed() -> ManagementError {
    problem(StatusCode::BAD_GATEWAY, "Connection could not be verified")
}
