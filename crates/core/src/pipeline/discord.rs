//! Discord has one callback per application. Verify its raw signature first,
//! then select the current saved guild connection or the original private nudge.
use super::*;
use crate::{ChannelInstance, MessageButton, StoredNudgeAction, TenantConnection, ACTION_DISMISS};

fn refused() -> AsyncError {
    AsyncError::Verification("Discord interaction is outside the current connection scope".into())
}

fn application(record: &TenantConnection) -> Result<&str> {
    record
        .settings
        .get("application_id")
        .and_then(|v| v.as_str())
        .filter(|v| !v.is_empty())
        .ok_or_else(refused)
}

fn action_ids(value: &str) -> Result<(&str, &str)> {
    let (connection, action) = value.split_once(':').ok_or_else(refused)?;
    for id in [connection, action] {
        if uuid::Uuid::parse_str(id)
            .ok()
            .is_none_or(|uuid| uuid.to_string() != id)
        {
            return Err(refused());
        }
    }
    Ok((connection, action))
}

impl Pipeline {
    pub(super) async fn route_discord_callback(
        &self,
        source: ChannelInstance,
        req: IngressRequest,
        outcome: IngressOutcome,
    ) -> Result<(ChannelInstance, IngressOutcome)> {
        // `source.plugin.ingest` has already verified this exact raw body.
        let body: serde_json::Value = serde_json::from_slice(&req.body).map_err(|_| refused())?;
        let expected = application(&source.record)?;
        if body.get("application_id").and_then(|v| v.as_str()) != Some(expected) {
            return Err(refused());
        }
        if matches!(
            outcome,
            IngressOutcome::Challenge(_) | IngressOutcome::Ignored
        ) {
            return Ok((source, outcome));
        }
        let runtime = self.connections.as_ref().ok_or_else(refused)?;
        let target_id = match &outcome {
            IngressOutcome::Interaction(interaction) => {
                action_ids(&interaction.value)?.0.to_owned()
            }
            IngressOutcome::Command(command) => {
                let binding = self
                    .storage
                    .workspace_binding("discord", &command.workspace)
                    .await?
                    .ok_or_else(refused)?;
                let candidates: Vec<_> = self
                    .storage
                    .list_connections(&binding.tenant)
                    .await?
                    .into_iter()
                    .filter(|r| {
                        r.enabled
                            && r.provider == "discord"
                            && r.workspace.as_deref() == Some(command.workspace.as_str())
                            && application(r).ok() == Some(expected)
                    })
                    .collect();
                if candidates.len() != 1 {
                    return Err(refused());
                }
                candidates[0].id.clone()
            }
            _ => return Err(refused()),
        };
        let target = runtime.channel(&target_id).await?;
        if target.record.provider != "discord" || application(&target.record)? != expected {
            return Err(refused());
        }
        // Reverify with the target's current public key, even when the callback
        // anchor belongs to a different tenant or has since been disabled.
        let mut outcome = target.plugin.ingest(req).await?;
        if let IngressOutcome::Interaction(interaction) = &mut outcome {
            let stored = self.discord_action(&target.record, interaction).await?;
            interaction.workspace = stored.workspace;
            interaction.conversation = stored.conversation;
        }
        Ok((target, outcome))
    }

    pub(super) async fn discord_action(
        &self,
        connection: &TenantConnection,
        interaction: &Interaction,
    ) -> Result<StoredNudgeAction> {
        if !matches!(
            interaction.action_id.as_str(),
            ACTION_POST_REWRITE | ACTION_DISMISS
        ) || interaction.user.is_bot
        {
            return Err(refused());
        }
        let (connection_id, id) = action_ids(&interaction.value)?;
        if connection_id != connection.id {
            return Err(refused());
        }
        let stored = self
            .storage
            .get_nudge_action(&connection.tenant, id)
            .await?
            .ok_or_else(refused)?;
        if stored.id != id
            || stored.tenant != connection.tenant
            || stored.connection_id != connection.id
            || stored.connection_revision != connection.revision
            || stored.application_id != application(connection)?
            || connection.workspace.as_deref() != Some(stored.workspace.as_str())
            || stored.author_id != interaction.user.id
            || stored.expires_at <= Utc::now().timestamp()
            || (!interaction.workspace.is_empty()
                && (interaction.workspace != stored.workspace
                    || interaction.conversation != stored.conversation))
        {
            return Err(refused());
        }
        Ok(stored)
    }

    pub(super) async fn managed_nudge_buttons(
        &self,
        pending: &PendingNudge,
        rewrite: &str,
    ) -> Result<Vec<MessageButton>> {
        let mut buttons = nudge_buttons(&pending.message_id, rewrite);
        if pending.channel != "discord" || pending.connection_id.is_none() {
            return Ok(buttons);
        }
        let connection = self
            .connections
            .as_ref()
            .ok_or_else(refused)?
            .scoped_channel(
                &pending.tenant,
                pending.connection_id.as_deref().unwrap(),
                &pending.channel,
                &pending.workspace,
            )
            .await?
            .record;
        let id = uuid::Uuid::new_v4().to_string();
        let stored = StoredNudgeAction {
            id: id.clone(),
            tenant: pending.tenant.clone(),
            connection_id: connection.id.clone(),
            connection_revision: connection.revision,
            application_id: application(&connection)?.into(),
            workspace: pending.workspace.clone(),
            conversation: pending.conversation.clone(),
            message_id: pending.message_id.clone(),
            author_id: pending.author_id.clone(),
            rewrite: rewrite.into(),
            expires_at: Utc::now().timestamp() + 24 * 60 * 60,
        };
        self.storage
            .save_nudge_action(&pending.tenant, &stored)
            .await?;
        for button in &mut buttons {
            button.value = format!("{}:{id}", connection.id);
        }
        Ok(buttons)
    }
}
