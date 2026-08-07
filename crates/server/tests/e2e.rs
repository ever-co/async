//! End-to-end integration tests: a signed Slack webhook enters through the
//! real axum router, runs the real pipeline (classify → enrich → decide →
//! act), and egresses through the real plugins — against fake in-process
//! Slack and GitHub HTTP APIs bound to ephemeral loopback ports.
//!
//! Timing discipline: positive expectations poll the recorded-calls list
//! (100ms interval, 5s budget); negative expectations sleep past the nudge
//! window (delay + 1.5s) and then assert absence. No fixed-sleep positives.

use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::body::Body;
use axum::extract::{MatchedPath, RawQuery, State};
use axum::http::{Request, StatusCode};
use axum::response::Response;
use axum::routing::{get, post};
use axum::{Json, Router};
use hmac::{Hmac, Mac};
use serde_json::{json, Value};
use sha2::Sha256;
use tower::ServiceExt;

use ever_async_channel_slack::SlackChannel;
use ever_async_connector_github::GithubConnector;
use ever_async_core::{
    toml, AuthConfig, ChannelPolicy, Charter, DigestConfig, MemoryStorage, Pipeline,
    PluginRegistry, PluginSection,
};

/// Nudge grace window used by every test (seconds).
const NUDGE_DELAY_SECS: u64 = 1;
/// Sleep for negative assertions: the nudge window plus generous slack.
const NEGATIVE_WINDOW: Duration = Duration::from_millis(NUDGE_DELAY_SECS * 1000 + 1500);
/// Positive-assertion poll: every 100ms, up to 5s.
const POLL_INTERVAL: Duration = Duration::from_millis(100);
const POLL_ATTEMPTS: u32 = 50;

// ─── Recorded-call log shared with the fake APIs ─────────────────────────

/// `(path, parsed JSON body)` pairs pushed by fake-API handlers.
#[derive(Clone, Default)]
struct Recorder {
    calls: Arc<Mutex<Vec<(String, Value)>>>,
}

impl Recorder {
    fn record(&self, path: &str, body: Value) {
        self.calls
            .lock()
            .expect("recorder lock")
            .push((path.to_string(), body));
    }

    fn snapshot(&self) -> Vec<(String, Value)> {
        self.calls.lock().expect("recorder lock").clone()
    }

    fn count(&self, path: &str) -> usize {
        self.snapshot().iter().filter(|(p, _)| p == path).count()
    }

    /// Poll until a call matching `pred` shows up; panic (with the full call
    /// log) if it never does within the 5s budget.
    async fn wait_for(&self, what: &str, pred: impl Fn(&str, &Value) -> bool) -> Value {
        for _ in 0..POLL_ATTEMPTS {
            if let Some((_, body)) = self.snapshot().iter().find(|(p, b)| pred(p, b)) {
                return body.clone();
            }
            tokio::time::sleep(POLL_INTERVAL).await;
        }
        panic!(
            "timed out waiting for {what}; recorded calls: {:#?}",
            self.snapshot()
        );
    }
}

// ─── Fake Slack + GitHub APIs (in-process axum, ephemeral ports) ─────────

/// Every fake Slack Web API method: record the call, answer success. The
/// body covers both plain acks and `conversations.open` (`channel.id`).
async fn slack_ok(
    path: MatchedPath,
    State(rec): State<Recorder>,
    Json(body): Json<Value>,
) -> Json<Value> {
    rec.record(path.as_str(), body);
    Json(json!({ "ok": true, "channel": { "id": "D1" } }))
}

fn fake_slack_router(rec: Recorder) -> Router {
    Router::new()
        .route("/chat.postEphemeral", post(slack_ok))
        .route("/chat.postMessage", post(slack_ok))
        .route("/conversations.open", post(slack_ok))
        .route("/auth.test", post(slack_ok))
        .with_state(rec)
}

/// `GET /search/issues`: record the query, return one open PR in exactly the
/// shape the connector deserializes (`items[].number/title/html_url/state/draft`).
async fn github_search(
    path: MatchedPath,
    RawQuery(query): RawQuery,
    State(rec): State<Recorder>,
) -> Json<Value> {
    rec.record(path.as_str(), json!({ "query": query.unwrap_or_default() }));
    Json(json!({
        "total_count": 1,
        "incomplete_results": false,
        "items": [{
            "number": 42,
            "title": "Fix login retry",
            "html_url": "https://github.com/ever-co/demo/pull/42",
            "state": "open",
            "draft": false
        }]
    }))
}

fn fake_github_router(rec: Recorder) -> Router {
    Router::new()
        .route("/search/issues", get(github_search))
        .with_state(rec)
}

/// Bind 127.0.0.1:0 (this machine has excluded port ranges — never hardcode
/// a port), serve in the background, hand back the reachable base URL.
async fn spawn_fake_api(app: Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind fake API on an ephemeral port");
    let addr = listener.local_addr().expect("fake API local addr");
    tokio::spawn(async move {
        // Runs until the test's runtime shuts down.
        let _ = axum::serve(listener, app).await;
    });
    format!("http://{addr}")
}

// ─── Slack request signing (exactly the v0 scheme Slack uses) ────────────

fn unix_now() -> String {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock after epoch")
        .as_secs()
        .to_string()
}

/// `v0=` + hex(HMAC-SHA256(secret, "v0:{timestamp}:{body}")).
fn sign_slack(secret: &str, timestamp: &str, body: &str) -> String {
    let mut mac =
        Hmac::<Sha256>::new_from_slice(secret.as_bytes()).expect("hmac accepts any key length");
    mac.update(format!("v0:{timestamp}:{body}").as_bytes());
    format!("v0={}", hex::encode(mac.finalize().into_bytes()))
}

fn signed_event_request(secret: &str, body: String) -> Request<Body> {
    let timestamp = unix_now();
    let signature = sign_slack(secret, &timestamp, &body);
    Request::post("/ingress/slack/events")
        .header("content-type", "application/json")
        .header("x-slack-request-timestamp", timestamp)
        .header("x-slack-signature", signature)
        .body(Body::from(body))
        .expect("build signed ingress request")
}

/// Events API `event_callback` envelope around one user message.
fn event_body(channel: &str, user: &str, text: &str, ts: &str, thread_ts: Option<&str>) -> String {
    let mut event = json!({
        "type": "message",
        "channel": channel,
        "user": user,
        "text": text,
        "ts": ts,
    });
    if let Some(root) = thread_ts {
        event["thread_ts"] = json!(root);
    }
    json!({ "type": "event_callback", "team_id": "T1", "event": event }).to_string()
}

// ─── Harness: real registry + storage + pipeline + router ────────────────

struct Harness {
    router: Router,
    slack: Recorder,
    github: Recorder,
    signing_secret: String,
}

impl Harness {
    /// Assemble the full in-process stack. `test_id` must be unique per test:
    /// it names the env vars behind `*_env` config indirection, and tests run
    /// in parallel — colliding names would race.
    async fn build(test_id: &str, with_github: bool) -> Self {
        let slack_rec = Recorder::default();
        let slack_base = spawn_fake_api(fake_slack_router(slack_rec.clone())).await;

        let signing_secret = format!("e2e-signing-secret-{test_id}");
        let secret_var = format!("EVER_ASYNC_E2E_SLACK_SECRET_{test_id}");
        let token_var = format!("EVER_ASYNC_E2E_SLACK_TOKEN_{test_id}");
        std::env::set_var(&secret_var, &signing_secret);
        std::env::set_var(&token_var, "xoxb-e2e-not-a-real-token");
        let slack_section: PluginSection = toml::from_str(&format!(
            "signing_secret_env = \"{secret_var}\"\n\
             bot_token_env = \"{token_var}\"\n\
             api_base = \"{slack_base}\"\n"
        ))
        .expect("slack config section parses");
        let slack =
            SlackChannel::from_config(&slack_section).expect("slack channel builds from config");

        let registry = PluginRegistry::new();
        registry.register_channel(Arc::new(slack));

        let github_rec = Recorder::default();
        if with_github {
            let github_base = spawn_fake_api(fake_github_router(github_rec.clone())).await;
            let gh_token_var = format!("EVER_ASYNC_E2E_GH_TOKEN_{test_id}");
            std::env::set_var(&gh_token_var, "ghp-e2e-not-a-real-token");
            let github_section: PluginSection = toml::from_str(&format!(
                "token_env = \"{gh_token_var}\"\n\
                 api_base = \"{github_base}\"\n\n\
                 [user_map]\n\
                 U1 = \"octo\"\n"
            ))
            .expect("github config section parses");
            let github = GithubConnector::from_config(&github_section)
                .expect("github connector builds from config");
            registry.register_connector(Arc::new(github));
        }

        let policy = ChannelPolicy {
            nudge_delay_secs: NUDGE_DELAY_SECS,
            min_confidence: 0.7,
            ..Default::default()
        };
        let pipeline = Pipeline::new(
            Arc::new(registry),
            Arc::new(MemoryStorage::new()),
            policy,
            Charter::default(),
        );
        Self {
            // Digest delivery is disabled by default and no test triggers a
            // send, so the built-in defaults are the honest test value. Auth is
            // likewise left at its default (`local_trusted`, no provider): a
            // Slack webhook must reach the pipeline with no credential of ours,
            // proven by its HMAC signature alone.
            router: ever_async_server::router(
                pipeline,
                DigestConfig::default(),
                AuthConfig::default(),
            ),
            slack: slack_rec,
            github: github_rec,
            signing_secret,
        }
    }

    /// Drive OUR server in-process: one signed Events API delivery.
    async fn post_signed_event(&self, body: String) -> Response {
        self.router
            .clone()
            .oneshot(signed_event_request(&self.signing_secret, body))
            .await
            .expect("router oneshot")
    }
}

// ─── The four end-to-end tests ───────────────────────────────────────────

/// A textbook low-context message ("help please", no details, no links) must
/// produce — after the grace window — a private ephemeral nudge to exactly
/// the author, in exactly the conversation, marked as only-you-can-see-this.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn nudge_fires_for_low_context_message() {
    let h = Harness::build("NUDGE", false).await;

    let res = h
        .post_signed_event(event_body(
            "C1",
            "U1",
            "Hi team, can I get some help please?",
            "1111.2222",
            None,
        ))
        .await;
    assert_eq!(res.status(), StatusCode::OK);

    let nudge = h
        .slack
        .wait_for("chat.postEphemeral nudge", |path, _| {
            path == "/chat.postEphemeral"
        })
        .await;
    assert_eq!(nudge["user"], "U1");
    assert_eq!(nudge["channel"], "C1");
    let text = nudge["text"].as_str().expect("nudge text is a string");
    assert!(
        text.contains("Only you can see this"),
        "nudge must be marked private, got: {text}"
    );
}

/// A vague "the PR" message from a mapped author: the GitHub connector
/// resolves it against the fake search API, a public context card lands in
/// the message's thread carrying the PR link — and because the context is
/// confident, the private nudge is suppressed entirely.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn context_card_replaces_nudge_for_vague_pr() {
    let h = Harness::build("CARD", true).await;
    let ts = "2222.3333";

    let res = h
        .post_signed_event(event_body(
            "C1",
            "U1",
            "I finished the PR, can someone review it?",
            ts,
            None,
        ))
        .await;
    assert_eq!(res.status(), StatusCode::OK);

    let card = h
        .slack
        .wait_for("chat.postMessage context card", |path, _| {
            path == "/chat.postMessage"
        })
        .await;
    assert_eq!(card["channel"], "C1");
    assert_eq!(
        card["thread_ts"], ts,
        "card must land in the event's thread"
    );
    let text = card["text"].as_str().expect("card text is a string");
    assert!(
        text.contains("https://github.com/ever-co/demo/pull/42"),
        "card must carry the resolved PR url, got: {text}"
    );

    // The context really came from the fake GitHub API, scoped to the login
    // the user_map assigned to U1.
    let github_calls = h.github.snapshot();
    assert!(
        github_calls
            .iter()
            .any(|(path, body)| path == "/search/issues"
                && body["query"]
                    .as_str()
                    .is_some_and(|q| q.contains("author:octo"))),
        "expected a /search/issues call scoped to author:octo, got: {github_calls:#?}"
    );

    // Confident context suppresses the nudge: wait out the whole window and
    // assert no ephemeral was ever sent.
    tokio::time::sleep(NEGATIVE_WINDOW).await;
    assert_eq!(
        h.slack.count("/chat.postEphemeral"),
        0,
        "context card must replace the nudge; calls: {:#?}",
        h.slack.snapshot()
    );
}

/// The author self-corrects inside the grace window (a thread reply under
/// their own message, this time with a link): the pending nudge is canceled
/// and never reaches Slack.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn author_self_correction_cancels_nudge() {
    let h = Harness::build("CANCEL", false).await;

    let res = h
        .post_signed_event(event_body(
            "C1",
            "U1",
            "Hi team, can I get some help please?",
            "3333.1111",
            None,
        ))
        .await;
    assert_eq!(res.status(), StatusCode::OK);

    // ~200ms later — well inside the 1s grace window — the SAME author
    // replies in-thread with the concrete ask.
    tokio::time::sleep(Duration::from_millis(200)).await;
    let res = h
        .post_signed_event(event_body(
            "C1",
            "U1",
            "Specifically: I need help with the login retry PR https://github.com/x/y/pull/1",
            "3333.2222",
            Some("3333.1111"),
        ))
        .await;
    assert_eq!(res.status(), StatusCode::OK);

    tokio::time::sleep(NEGATIVE_WINDOW).await;
    assert_eq!(
        h.slack.count("/chat.postEphemeral"),
        0,
        "self-correction must cancel the nudge; calls: {:#?}",
        h.slack.snapshot()
    );
}

/// Bot-authored traffic is acknowledged (200) but never classified, never
/// enriched, never nudged: the fake Slack API records zero calls.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn bot_messages_are_ignored() {
    let h = Harness::build("BOT", false).await;

    let body = json!({
        "type": "event_callback",
        "team_id": "T1",
        "event": {
            "type": "message",
            "channel": "C1",
            "bot_id": "B99",
            "text": "I finished the PR, can someone review it?",
            "ts": "4444.1111"
        }
    })
    .to_string();
    let res = h.post_signed_event(body).await;
    assert_eq!(res.status(), StatusCode::OK);

    tokio::time::sleep(NEGATIVE_WINDOW).await;
    let calls = h.slack.snapshot();
    assert!(
        calls.is_empty(),
        "bot messages must trigger no egress at all; calls: {calls:#?}"
    );
}
