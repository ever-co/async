//! `POST /ingress/{channel}[/{*rest}]` — raw webhook intake.
//!
//! The handler only reshapes the HTTP request into an
//! [`IngressRequest`]; signature verification and payload parsing are the
//! channel plugin's job, reached through
//! [`Pipeline::handle_ingress`](ever_async_core::Pipeline::handle_ingress).

use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use bytes::Bytes;
use std::collections::HashMap;

use ever_async_core::{IngressReply, IngressRequest};

use crate::{error_response, AppState};

/// `POST /ingress/{channel}` — platforms that post to the bare route.
pub(crate) async fn bare(
    State(state): State<AppState>,
    Path(channel): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    dispatch(state, channel, String::new(), headers, body).await
}

/// `POST /ingress/{channel}/{*rest}` — suffixed routes ("/events", ...).
pub(crate) async fn with_path(
    State(state): State<AppState>,
    Path((channel, rest)): Path<(String, String)>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    dispatch(state, channel, format!("/{rest}"), headers, body).await
}

async fn dispatch(
    state: AppState,
    channel: String,
    path: String,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let req = IngressRequest {
        path,
        headers: header_map(&headers),
        body,
    };
    match state.pipeline.clone().handle_ingress(&channel, req).await {
        Ok(IngressReply::Ok) => StatusCode::OK.into_response(),
        // String responses carry `text/plain; charset=utf-8` — exactly what
        // Slack's URL-verification echo and slash-command replies expect.
        Ok(IngressReply::Body(text)) => text.into_response(),
        Ok(IngressReply::Json(value)) => axum::Json(value).into_response(),
        Err(e) => error_response(e),
    }
}

pub(crate) async fn connection_bare(
    State(state): State<AppState>,
    Path(id): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    dispatch_connection(state, id, String::new(), headers, body).await
}

pub(crate) async fn connection_with_path(
    State(state): State<AppState>,
    Path((id, rest)): Path<(String, String)>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    dispatch_connection(state, id, format!("/{rest}"), headers, body).await
}

async fn dispatch_connection(
    state: AppState,
    id: String,
    path: String,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let req = IngressRequest {
        path,
        headers: header_map(&headers),
        body,
    };
    match state
        .pipeline
        .clone()
        .handle_connection_ingress(&id, req)
        .await
    {
        Ok(IngressReply::Ok) => StatusCode::OK.into_response(),
        Ok(IngressReply::Body(text)) => text.into_response(),
        Ok(IngressReply::Json(value)) => axum::Json(value).into_response(),
        Err(e) => error_response(e),
    }
}

/// Lower-cased header name → value. Non-UTF-8 values are skipped: every
/// header a plugin verifies (signatures, timestamps) is ASCII.
fn header_map(headers: &HeaderMap) -> HashMap<String, String> {
    headers
        .iter()
        .filter_map(|(name, value)| {
            let value = value.to_str().ok()?;
            Some((name.as_str().to_ascii_lowercase(), value.to_string()))
        })
        .collect()
}
