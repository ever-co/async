use super::*;
use ever_async_core::toml;
use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

const STATUS_PATH: &str = "/api/integration/ever-async/connector/status";
const TASKS_PATH: &str = "/api/integration/ever-async/connector/tasks";
const STATUS: &str = r#"{"integrationTenantId":"integration-1","tenantId":"tenant-1","organizationId":"org-1","isEnabled":true}"#;
const TASKS: &str = r#"{"items":[{"id":"task-1","title":"Fix login redirect","status":"open","taskNumber":42,"projectId":"project-1"}],"total":1}"#;
const LEGACY_TASKS: &str =
    r#"{"items":[{"id":"legacy-task","title":"Legacy task","status":"open"}],"total":1}"#;

#[derive(Clone, Debug)]
struct Request {
    target: String,
    headers: HashMap<String, String>,
}

struct Reply {
    status: u16,
    body: String,
    location: Option<String>,
}

fn reply(status: u16, body: &str) -> Reply {
    Reply {
        status,
        body: body.into(),
        location: None,
    }
}

// A real HTTP boundary with captured requests. Returning valid legacy data
// on the old endpoint makes accidental fallback observable, not just a 404.
struct Fixture {
    base_url: String,
    requests: Arc<Mutex<Vec<Request>>>,
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Fixture {
    fn new(handler: impl Fn(&Request, usize) -> Reply + Send + 'static) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        listener.set_nonblocking(true).unwrap();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let captured = Arc::clone(&requests);
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = Arc::clone(&stop);
        let thread = std::thread::spawn(move || {
            while !stopped.load(Ordering::SeqCst) {
                let (mut stream, _) = match listener.accept() {
                    Ok(connection) => connection,
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(2));
                        continue;
                    }
                    Err(e) => panic!("fixture accept: {e}"),
                };
                // Windows accepted sockets inherit the listener's nonblocking
                // mode. This fixture reads synchronously after acceptance.
                stream.set_nonblocking(false).unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(2)))
                    .unwrap();
                let mut reader = BufReader::new(&stream);
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                let target = line.split_whitespace().nth(1).unwrap().to_owned();
                let mut headers = HashMap::new();
                loop {
                    line.clear();
                    reader.read_line(&mut line).unwrap();
                    if line == "\r\n" || line.is_empty() {
                        break;
                    }
                    let (name, value) = line.split_once(':').unwrap();
                    headers.insert(name.to_ascii_lowercase(), value.trim().into());
                }
                let request = Request { target, headers };
                let index = {
                    let mut calls = captured.lock().unwrap();
                    let index = calls.len();
                    calls.push(request.clone());
                    index
                };
                let response = if request.target.starts_with("/api/tasks/") {
                    reply(200, LEGACY_TASKS)
                } else {
                    handler(&request, index)
                };
                let location = response
                    .location
                    .map(|url| format!("Location: {url}\r\n"))
                    .unwrap_or_default();
                write!(stream, "HTTP/1.1 {} Fixture\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n{}\r\n{}", response.status, response.body.len(), location, response.body).unwrap();
            }
        });
        Self {
            base_url,
            requests,
            stop,
            thread: Some(thread),
        }
    }

    fn calls(&self) -> Vec<Request> {
        self.requests.lock().unwrap().clone()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Err(error) = self.thread.take().unwrap().join() {
            if !std::thread::panicking() {
                std::panic::resume_unwind(error);
            }
        }
    }
}

fn config(base_url: &str) -> PluginSection {
    std::env::set_var("GAUZY_INTEGRATION_TEST_KEY", "fixture-key-id");
    std::env::set_var("GAUZY_INTEGRATION_TEST_SECRET", "fixture-secret-value");
    std::env::set_var("GAUZY_INTEGRATION_TEST_LEGACY", "fixture-legacy-token");
    let mut section: PluginSection = toml::from_str(
        r#"
        integration_id = "integration-1"
        api_key_env = "GAUZY_INTEGRATION_TEST_KEY"
        api_secret_env = "GAUZY_INTEGRATION_TEST_SECRET"
        token_env = "GAUZY_INTEGRATION_TEST_LEGACY"
        tenant_id = "tenant-1"
        organization_id = "org-1"
        async_tenant_id = "async-tenant-1"
        channel = "slack"
        workspace = "T-workspace-1"
        [user_map]
        U0123ABC = "stale-employee"
    "#,
    )
    .unwrap();
    section.insert("base_url".into(), toml::Value::String(base_url.into()));
    section
}

fn query(tenant: &str, channel: &str, workspace: &str, links_only: bool) -> ResolveQuery {
    let refs = if links_only {
        vec![ExtractedRef::link(
            "https://app.gauzy.co/#/pages/tasks/dashboard?taskId=task-1",
        )]
    } else {
        vec![ExtractedRef::phrase(
            ArtifactKind::Task,
            "my last task",
            None,
        )]
    };
    serde_json::from_value(serde_json::json!({
        "tenant": tenant, "channel": channel, "workspace": workspace,
        "author": {"id":"U0123ABC", "display_name":"Ada", "is_bot":false},
        "text":"finished my last task fixing login redirect", "refs":refs, "conversation":"C1"
    }))
    .unwrap()
}

fn paired_query(links_only: bool) -> ResolveQuery {
    query("async-tenant-1", "slack", "T-workspace-1", links_only)
}

fn assert_integration_requests(calls: &[Request]) {
    for call in calls {
        assert_eq!(
            call.headers.get("x-app-id").map(String::as_str),
            Some("fixture-key-id")
        );
        assert_eq!(
            call.headers.get("x-api-key").map(String::as_str),
            Some("fixture-secret-value")
        );
        assert_eq!(
            call.headers.get("x-integration-id").map(String::as_str),
            Some("integration-1")
        );
        assert!(!call.headers.contains_key("authorization"));
        assert!(!call.target.starts_with("/api/tasks/"));
    }
}

#[test]
fn numeric_task_numbers_are_displayed_instead_of_dropping_the_task() {
    let tasks = parse_tasks(TASKS).unwrap();
    assert_eq!(tasks.len(), 1);
    assert_eq!(tasks[0].display_title(), "42 Fix login redirect");
}

#[test]
fn integration_credentials_do_not_require_a_legacy_token() {
    let mut section = config("http://127.0.0.1:1");
    section.remove("token_env");
    assert!(GauzyConnector::from_config(&section).is_ok());
}

#[test]
fn integration_requires_the_complete_nonempty_pairing() {
    for key in [
        "integration_id",
        "api_key_env",
        "api_secret_env",
        "async_tenant_id",
        "channel",
        "workspace",
    ] {
        let mut section = config("http://127.0.0.1:1");
        section.remove(key);
        assert!(
            GauzyConnector::from_config(&section).is_err(),
            "missing {key}"
        );
        section.insert(key.into(), toml::Value::String(" ".into()));
        assert!(
            GauzyConnector::from_config(&section).is_err(),
            "blank {key}"
        );
    }
}

#[tokio::test]
async fn integration_uses_fresh_server_mappings_and_numeric_task_numbers() {
    let server = Fixture::new(|request, index| {
        if request.target == STATUS_PATH {
            return reply(200, STATUS);
        }
        assert_eq!(
            request.target,
            format!("{TASKS_PATH}?chatUserId=U0123ABC&channel=slack&workspace=T-workspace-1")
        );
        if index == 1 {
            reply(200, TASKS)
        } else {
            reply(200, r#"{"items":[],"total":0}"#)
        }
    });
    let connector = GauzyConnector::from_config(&config(&server.base_url)).unwrap();
    let items = connector.resolve(&paired_query(false)).await.unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].title, "42 Fix login redirect");
    assert!(items[0].confidence <= 0.8);
    // Gauzy removed the mapping; no restart or static-map change in Async.
    assert!(connector
        .resolve(&paired_query(false))
        .await
        .unwrap()
        .is_empty());
    let calls = server.calls();
    assert_eq!(calls.len(), 4);
    assert_eq!(calls[0].target, STATUS_PATH);
    assert_eq!(calls[2].target, STATUS_PATH);
    assert_integration_requests(&calls);
}

#[tokio::test]
async fn integration_links_use_the_scoped_endpoint_and_respect_empty_results() {
    let server = Fixture::new(|request, index| {
        if request.target == STATUS_PATH {
            return reply(200, STATUS);
        }
        assert_eq!(request.target, format!("{TASKS_PATH}?taskId=task-1"));
        if index == 1 {
            reply(
                200,
                r#"{"items":[{"id":"task-1","title":"Linked task","status":"completed","taskNumber":"EVR-7","projectId":"project-1"}],"total":1}"#,
            )
        } else {
            reply(200, r#"{"items":[],"total":0}"#)
        }
    });
    let connector = GauzyConnector::from_config(&config(&server.base_url)).unwrap();
    let items = connector.resolve(&paired_query(true)).await.unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].title, "EVR-7 Linked task");
    assert_eq!(items[0].status, "completed");
    assert_eq!(items[0].confidence, 0.95);
    // A project exclusion or deleted task yields no enrichment, including links.
    assert!(connector
        .resolve(&paired_query(true))
        .await
        .unwrap()
        .is_empty());
    assert_integration_requests(&server.calls());
}

#[tokio::test]
async fn wrong_async_tenant_channel_or_workspace_cannot_make_any_request() {
    let server = Fixture::new(|_, _| reply(200, STATUS));
    let connector = GauzyConnector::from_config(&config(&server.base_url)).unwrap();
    for (tenant, channel, workspace) in [
        ("other", "slack", "T-workspace-1"),
        ("async-tenant-1", "discord", "T-workspace-1"),
        ("async-tenant-1", "slack", "T-other"),
        ("", "", ""),
    ] {
        for links in [false, true] {
            assert!(connector
                .resolve(&query(tenant, channel, workspace, links))
                .await
                .unwrap()
                .is_empty());
        }
    }
    assert!(server.calls().is_empty());
}

#[tokio::test]
async fn default_tenant_does_not_authorize_another_unbound_workspace() {
    let server = Fixture::new(|_, _| reply(200, STATUS));
    let mut section = config(&server.base_url);
    section.insert(
        "async_tenant_id".into(),
        toml::Value::String("default".into()),
    );
    let connector = GauzyConnector::from_config(&section).unwrap();
    assert!(connector
        .resolve(&query("default", "slack", "T-other", true))
        .await
        .unwrap()
        .is_empty());
    assert!(server.calls().is_empty());
}

#[tokio::test]
async fn status_scope_mismatch_or_disabled_state_blocks_task_lookup() {
    for (field, value) in [
        ("integrationTenantId", serde_json::json!("other")),
        ("tenantId", serde_json::json!("other")),
        ("organizationId", serde_json::json!("other")),
        ("isEnabled", serde_json::json!(false)),
    ] {
        let mut status: serde_json::Value = serde_json::from_str(STATUS).unwrap();
        status[field] = value;
        let server = Fixture::new(move |_, _| reply(200, &status.to_string()));
        let connector = GauzyConnector::from_config(&config(&server.base_url)).unwrap();
        assert!(
            connector.resolve(&paired_query(true)).await.is_err(),
            "{field}"
        );
        assert_eq!(server.calls().len(), 1);
        assert_eq!(server.calls()[0].target, STATUS_PATH);
    }
}

#[tokio::test]
async fn unauthorized_or_disabled_credentials_never_fall_back_to_legacy() {
    for status_code in [401, 403] {
        for fail_status in [false, true] {
            let server = Fixture::new(move |request, _| {
                if request.target == STATUS_PATH && !fail_status {
                    reply(200, STATUS)
                } else {
                    reply(status_code, "{}")
                }
            });
            let connector = GauzyConnector::from_config(&config(&server.base_url)).unwrap();
            for links in [false, true] {
                assert!(connector.resolve(&paired_query(links)).await.is_err());
            }
            assert_integration_requests(&server.calls());
        }
    }
}

#[tokio::test]
async fn health_verifies_integration_scope_and_rotation_rejects_old_credentials() {
    let rotated = Arc::new(AtomicBool::new(false));
    let rotation = Arc::clone(&rotated);
    let server = Fixture::new(move |request, _| {
        let (key, secret) = if rotation.load(Ordering::SeqCst) {
            ("rotated-key-id", "rotated-secret")
        } else {
            ("fixture-key-id", "fixture-secret-value")
        };
        if request.headers.get("x-app-id").map(String::as_str) != Some(key)
            || request.headers.get("x-api-key").map(String::as_str) != Some(secret)
        {
            return reply(401, "{}");
        }
        if request.target == STATUS_PATH {
            reply(200, STATUS)
        } else {
            reply(200, TASKS)
        }
    });
    let connector = GauzyConnector::from_config(&config(&server.base_url)).unwrap();
    connector.health().await.unwrap();
    rotated.store(true, Ordering::SeqCst);
    assert!(connector.health().await.is_err());
    assert!(connector.resolve(&paired_query(false)).await.is_err());
    assert_integration_requests(&server.calls());

    // Updating the environment and rebuilding the connector (a process
    // restart in deployment) accepts the replacement credential pair.
    std::env::set_var("GAUZY_INTEGRATION_ROTATED_KEY", "rotated-key-id");
    std::env::set_var("GAUZY_INTEGRATION_ROTATED_SECRET", "rotated-secret");
    let mut section = config(&server.base_url);
    section.insert(
        "api_key_env".into(),
        toml::Value::String("GAUZY_INTEGRATION_ROTATED_KEY".into()),
    );
    section.insert(
        "api_secret_env".into(),
        toml::Value::String("GAUZY_INTEGRATION_ROTATED_SECRET".into()),
    );
    let replacement = GauzyConnector::from_config(&section).unwrap();
    replacement.health().await.unwrap();
    let items = replacement.resolve(&paired_query(false)).await.unwrap();
    assert_eq!(items[0].title, "42 Fix login redirect");
}

#[tokio::test]
async fn redirects_never_forward_integration_credentials() {
    let destination = Fixture::new(|_, _| reply(200, STATUS));
    let location = format!("{}{STATUS_PATH}", destination.base_url);
    let server = Fixture::new(move |_, _| Reply {
        status: 302,
        body: String::new(),
        location: Some(location.clone()),
    });
    let connector = GauzyConnector::from_config(&config(&server.base_url)).unwrap();
    assert!(connector.health().await.is_err());
    assert!(destination.calls().is_empty());
}

#[test]
fn debug_output_redacts_all_credential_values() {
    let connector = GauzyConnector::from_config(&config("http://127.0.0.1:1")).unwrap();
    let debug = format!("{connector:?}");
    for secret in [
        "fixture-key-id",
        "fixture-secret-value",
        "fixture-legacy-token",
    ] {
        assert!(!debug.contains(secret));
    }
}

#[test]
fn credential_bearing_or_ambiguous_base_urls_are_rejected() {
    for key in ["base_url", "app_base_url"] {
        for url in [
            "https://user:secret@example.test",
            "https://example.test?token=secret",
            "https://example.test#secret",
            "file:///tmp/api",
            "not a url",
        ] {
            let mut section = config("http://127.0.0.1:1");
            section.insert(key.into(), toml::Value::String(url.into()));
            assert!(GauzyConnector::from_config(&section).is_err(), "{key}");
        }
    }
}

#[tokio::test]
async fn legacy_mode_preserves_mapping_and_can_be_bound_to_one_workspace() {
    let server = Fixture::new(|_, _| reply(404, "{}"));
    let mut section = config(&server.base_url);
    for key in ["integration_id", "api_key_env", "api_secret_env"] {
        section.remove(key);
    }
    let connector = GauzyConnector::from_config(&section).unwrap();
    assert!(connector
        .resolve(&query("other", "slack", "T-other", false))
        .await
        .unwrap()
        .is_empty());
    assert!(server.calls().is_empty());
    let items = connector.resolve(&paired_query(false)).await.unwrap();
    assert_eq!(items[0].title, "Legacy task");
    let calls = server.calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(
        calls[0].headers.get("authorization").map(String::as_str),
        Some("Bearer fixture-legacy-token")
    );
    assert_eq!(
        calls[0].headers.get("tenant-id").map(String::as_str),
        Some("tenant-1")
    );
    let parsed = Url::parse(&format!("{}{}", server.base_url, calls[0].target)).unwrap();
    let params: HashMap<_, _> = parsed.query_pairs().collect();
    assert_eq!(
        params.get("where[members][id]").map(|s| s.as_ref()),
        Some("stale-employee")
    );
    assert_eq!(
        params.get("where[organizationId]").map(|s| s.as_ref()),
        Some("org-1")
    );
}
