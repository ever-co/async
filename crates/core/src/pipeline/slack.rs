//! Slack application callbacks may serve several installed workspaces. Both
//! the callback anchor and selected current installation verify the raw body.
use super::*;
use crate::{ChannelInstance, TenantConnection};

fn refused() -> AsyncError {
    AsyncError::Verification("Slack callback is outside the current installation scope".into())
}

fn signed_fields(req: &IngressRequest) -> Result<serde_json::Value> {
    if let Ok(json) = serde_json::from_slice(&req.body) {
        return Ok(json);
    }
    let fields: std::collections::HashMap<_, _> = url::form_urlencoded::parse(&req.body)
        .into_owned()
        .collect();
    if let Some(payload) = fields.get("payload") {
        return serde_json::from_str(payload).map_err(|_| refused());
    }
    serde_json::to_value(fields).map_err(|_| refused())
}
fn check_application(record: &TenantConnection, fields: &serde_json::Value) -> Result<()> {
    if let Some(expected) = record
        .settings
        .get("application_id")
        .and_then(|v| v.as_str())
    {
        if fields.get("api_app_id").and_then(|v| v.as_str()) != Some(expected) {
            return Err(refused());
        }
    }
    Ok(())
}

impl Pipeline {
    pub(super) async fn route_slack_callback(
        &self,
        source: ChannelInstance,
        req: IngressRequest,
        outcome: IngressOutcome,
    ) -> Result<(ChannelInstance, IngressOutcome)> {
        if matches!(outcome, IngressOutcome::Challenge(_)) {
            return Ok((source, outcome));
        }
        let fields = signed_fields(&req)?;
        check_application(&source.record, &fields)?;
        let workspace = match &outcome {
            IngressOutcome::Events(events) => events.first().map(|e| e.workspace.as_str()),
            IngressOutcome::Command(command) => Some(command.workspace.as_str()),
            IngressOutcome::Interaction(interaction) => Some(interaction.workspace.as_str()),
            IngressOutcome::Joined(join) => Some(join.workspace.as_str()),
            _ => fields
                .get("team_id")
                .and_then(|v| v.as_str())
                .or_else(|| fields.pointer("/team/id").and_then(|v| v.as_str())),
        };
        let Some(workspace) = workspace.filter(|w| !w.is_empty()) else {
            return if matches!(outcome, IngressOutcome::Ignored) {
                Ok((source, outcome))
            } else {
                Err(refused())
            };
        };
        let runtime = self.connections.as_ref().ok_or_else(refused)?;
        let mut selected = None;
        let binding = self
            .storage
            .workspace_binding("slack", workspace)
            .await?
            .ok_or_else(refused)?;
        for record in self
            .storage
            .list_connections(&binding.tenant)
            .await?
            .into_iter()
            .filter(|r| {
                r.enabled && r.provider == "slack" && r.workspace.as_deref() == Some(workspace)
            })
        {
            let target = runtime.channel(&record.id).await?;
            if check_application(&target.record, &fields).is_err() {
                continue;
            }
            let Ok(target_outcome) = target.plugin.ingest(req.clone()).await else {
                continue;
            };
            validate_outcome_scope(&target_outcome, "slack", workspace)?;
            if selected.is_some() {
                return Err(refused());
            }
            selected = Some((target, target_outcome));
        }
        selected.ok_or_else(refused)
    }
}
