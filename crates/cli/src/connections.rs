//! Concrete factories for tenant-owned connections. Deployment policy, never form
//! data, decides where a Gauzy credential is allowed to travel.

use ever_async_core::{
    async_trait,
    serde_json::{json, Value},
    toml, AsyncError, ChannelPlugin, ConnectionFactory, ConnectorPlugin, PluginSection,
    ResolveQuery, ResolvedConnection, Result, VerifiedConnection,
};
use std::{collections::HashSet, sync::Arc};
use url::Url;

pub struct TenantConnectionFactory {
    gauzy_origins: HashSet<String>,
}

impl TenantConnectionFactory {
    pub fn from_environment() -> Result<Self> {
        Self::new(
            &std::env::var("EVERASYNC_GAUZY_ALLOWED_ORIGINS")
                .unwrap_or_else(|_| "https://api.gauzy.co".into()),
        )
    }

    fn new(origins: &str) -> Result<Self> {
        let mut gauzy_origins = HashSet::new();
        for origin in origins.split(',').map(str::trim).filter(|s| !s.is_empty()) {
            let url = clean_url(origin)?;
            if url.path() != "/" {
                return Err(config(
                    "Gauzy allowlist entries must be origins without paths",
                ));
            }
            gauzy_origins.insert(url.origin().ascii_serialization());
        }
        Ok(Self { gauzy_origins })
    }

    fn gauzy_section(
        &self,
        connection: &ResolvedConnection,
        query: Option<&ResolveQuery>,
    ) -> Result<PluginSection> {
        let settings = &connection.record.settings;
        let base = setting(settings, "base_url")?;
        let url = clean_url(base)?;
        if !self
            .gauzy_origins
            .contains(&url.origin().ascii_serialization())
        {
            return Err(config("Gauzy API origin is not allowed by this server"));
        }
        let mut section = PluginSection::new();
        for field in [
            "base_url",
            "app_base_url",
            "integration_id",
            "tenant_id",
            "organization_id",
        ] {
            section.insert(
                field.into(),
                toml::Value::String(setting(settings, field)?.into()),
            );
        }
        let (channel, workspace) = query
            .map(|q| (q.channel.as_str(), q.workspace.as_str()))
            .unwrap_or(("slack", "verification"));
        for (key, value) in [
            ("async_tenant_id", connection.record.tenant.as_str()),
            ("channel", channel),
            ("workspace", workspace),
        ] {
            section.insert(key.into(), toml::Value::String(value.into()));
        }
        Ok(section)
    }
}

#[async_trait]
impl ConnectionFactory for TenantConnectionFactory {
    async fn verify(&self, connection: &ResolvedConnection) -> Result<VerifiedConnection> {
        let settings = &connection.record.settings;
        match connection.record.provider.as_str() {
            #[cfg(feature = "slack")]
            "slack" => {
                let slack = ever_async_channel_slack::SlackChannel::from_credentials(
                    secret(connection, "signing_secret")?,
                    secret(connection, "bot_token")?,
                    None,
                    None,
                )?;
                let identity = slack.connection_identity().await?;
                let workspace = setting(&identity, "team_id")?;
                let user = setting(&identity, "user_id")?;
                // A user token is not an installation credential.
                setting(&identity, "bot_id")?;
                if let Some(expected) = settings
                    .get("expected_workspace")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    if expected != workspace {
                        return Err(config("Slack token belongs to a different workspace"));
                    }
                }
                let mut canonical = json!({"bot_user_id": user, "expected_workspace": workspace});
                // auth.test does not promise app_id. Bind it when the provider
                // returns one; never accept a dashboard-supplied app identity.
                if let Some(application) = identity
                    .get("app_id")
                    .and_then(Value::as_str)
                    .filter(|id| !id.is_empty())
                {
                    canonical["application_id"] = json!(application);
                }
                Ok(VerifiedConnection {
                    settings: canonical,
                    workspace: Some(workspace.into()),
                })
            }
            #[cfg(feature = "discord")]
            "discord" => {
                let guild = setting(settings, "guild_id")?;
                let key = setting(settings, "public_key")?;
                let discord = ever_async_channel_discord::DiscordChannel::from_credentials(
                    key,
                    secret(connection, "bot_token")?,
                    None,
                )?;
                let identity = discord.connection_identity(guild).await?;
                let application = setting(&identity, "id")?;
                if let Some(verified_key) = identity.get("verify_key").and_then(Value::as_str) {
                    if !verified_key.eq_ignore_ascii_case(key) {
                        return Err(config(
                            "Discord public key does not match the bot application",
                        ));
                    }
                }
                let content =
                    ever_async_channel_discord::gateway::message_content_enabled(&identity);
                Ok(VerifiedConnection {
                    settings: json!({"guild_id":guild,"public_key":key,"application_id":application,"gateway_message_content_enabled":content}),
                    workspace: Some(guild.into()),
                })
            }
            #[cfg(feature = "gauzy")]
            "gauzy" => {
                let section = self.gauzy_section(connection, None)?;
                let gauzy =
                    ever_async_connector_gauzy::GauzyConnector::from_integration_credentials(
                        &section,
                        secret(connection, "api_key")?,
                        secret(connection, "api_secret")?,
                    )?;
                gauzy.health().await?;
                let mut canonical = json!({});
                for field in [
                    "base_url",
                    "app_base_url",
                    "integration_id",
                    "tenant_id",
                    "organization_id",
                    "source_connection_ids",
                ] {
                    if let Some(value) = settings.get(field) {
                        canonical[field] = value.clone();
                    }
                }
                Ok(VerifiedConnection {
                    settings: canonical,
                    workspace: None,
                })
            }
            _ => Err(config(
                "connection provider is not available in this server",
            )),
        }
    }

    fn channel(&self, connection: &ResolvedConnection) -> Result<Arc<dyn ChannelPlugin>> {
        match connection.record.provider.as_str() {
            #[cfg(feature = "slack")]
            "slack" => Ok(Arc::new(
                ever_async_channel_slack::SlackChannel::from_credentials(
                    secret(connection, "signing_secret")?,
                    secret(connection, "bot_token")?,
                    None,
                    connection
                        .record
                        .settings
                        .get("bot_user_id")
                        .and_then(Value::as_str),
                )?,
            )),
            #[cfg(feature = "discord")]
            "discord" => Ok(Arc::new(
                ever_async_channel_discord::DiscordChannel::from_credentials(
                    setting(&connection.record.settings, "public_key")?,
                    secret(connection, "bot_token")?,
                    None,
                )?,
            )),
            _ => Err(config("channel provider is not available in this server")),
        }
    }

    fn connector(
        &self,
        connection: &ResolvedConnection,
        query: &ResolveQuery,
    ) -> Result<Arc<dyn ConnectorPlugin>> {
        if query.tenant != connection.record.tenant || query.connection_id.is_none() {
            return Err(AsyncError::Verification("connector tenant mismatch".into()));
        }
        match connection.record.provider.as_str() {
            #[cfg(feature = "gauzy")]
            "gauzy" => Ok(Arc::new(
                ever_async_connector_gauzy::GauzyConnector::from_integration_credentials(
                    &self.gauzy_section(connection, Some(query))?,
                    secret(connection, "api_key")?,
                    secret(connection, "api_secret")?,
                )?,
            )),
            _ => Err(config("connector provider is not available in this server")),
        }
    }

    async fn run_source(
        &self,
        connection: &ResolvedConnection,
        storage: Arc<dyn ever_async_core::Storage>,
        events: tokio::sync::mpsc::Sender<ever_async_core::InboundEvent>,
    ) -> Result<()> {
        match connection.record.provider.as_str() {
            #[cfg(feature = "discord")]
            "discord" => {
                let channel = ever_async_channel_discord::DiscordChannel::from_credentials(
                    setting(&connection.record.settings, "public_key")?,
                    secret(connection, "bot_token")?,
                    None,
                )?;
                channel
                    .run_gateway(
                        setting(&connection.record.settings, "guild_id")?,
                        setting(&connection.record.settings, "application_id")?,
                        storage,
                        events,
                    )
                    .await
            }
            _ => Err(config("background source is unavailable")),
        }
    }
}

fn config(message: &str) -> AsyncError {
    AsyncError::Config(message.into())
}
fn setting<'a>(settings: &'a Value, key: &str) -> Result<&'a str> {
    settings
        .get(key)
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| config(&format!("missing connection setting {key}")))
}
fn secret<'a>(connection: &'a ResolvedConnection, key: &str) -> Result<&'a str> {
    connection
        .secrets
        .get(key)
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| config(&format!("missing connection credential {key}")))
}
fn clean_url(value: &str) -> Result<Url> {
    let url = Url::parse(value).map_err(|_| config("invalid Gauzy URL"))?;
    if !matches!(url.scheme(), "https" | "http")
        || url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err(config(
            "Gauzy URL must be an HTTP(S) address without credentials, query or fragment",
        ));
    }
    Ok(url)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ever_async_core::{ConnectionCipher, ConnectionSecrets, TenantConnection};
    #[test]
    fn origin_policy_rejects_unapproved_hosts_before_creating_credential_requests() {
        let cipher =
            ConnectionCipher::from_base64("BwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwc=").unwrap();
        let secrets = ConnectionSecrets::default();
        let mut connection = ResolvedConnection {
            secrets: secrets.clone(),
            record: TenantConnection {
                id: "one".into(),
                tenant: "acme".into(),
                provider: "gauzy".into(),
                label: "tasks".into(),
                enabled: true,
                workspace: None,
                revision: 1,
                encrypted_secrets: cipher.encrypt("acme", "one", "gauzy", &secrets).unwrap(),
                settings: json!({"base_url":"http://127.0.0.1:1", "app_base_url":"https://app.gauzy.co", "integration_id":"i", "tenant_id":"t", "organization_id":"o"}),
            },
        };
        let factory = TenantConnectionFactory::new("https://api.gauzy.co").unwrap();
        assert!(factory.gauzy_section(&connection, None).is_err());
        for base in [
            "https://api.gauzy.co.evil.example",
            "https://user:secret@api.gauzy.co",
            "https://api.gauzy.co/?redirect=x",
        ] {
            connection.record.settings["base_url"] = json!(base);
            assert!(factory.gauzy_section(&connection, None).is_err());
        }
        connection.record.settings["base_url"] = json!("https://api.gauzy.co");
        assert!(factory.gauzy_section(&connection, None).is_ok());
    }
}
