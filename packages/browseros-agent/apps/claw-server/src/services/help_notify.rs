// neo-local: one macOS notification per help request.
//! Every profile runs its own claw-app service worker, and each one raises a notification for
//! every open help request. The extension is signed into the browser app and cannot be rebuilt,
//! so the server makes the workers of the wrong profile stay quiet:
//!
//! 1. `GET /api/v1/neo-local/help-owner/{requestId}` names the tab and browser context that own a
//!    request.
//! 2. A wrapper around `chrome.notifications.create` is evaluated in each worker. It asks that
//!    endpoint, and skips the notification when `chrome.tabs.get` cannot see the tab.
//! 3. A worker that notified before the wrapper arrived gets `notifications.clear` 1.5 s after the
//!    request opens, unless it belongs to the owner's context.
//!
//! Any failure leaves the notification showing. Desktop mode only.

use super::{
    browser::{
        BrowserService,
        extension_worker::{self, WorkerTarget},
    },
    help::HelpRegistry,
};
use crate::{
    AppState,
    error::{CanonicalError, RequestId},
};
use axum::{
    Extension, Json,
    extract::{Path, State},
    http::StatusCode,
    response::{IntoResponse, Response},
};
use browseros_core::BrowserSession;
use serde_json::{Value, json};
use std::{collections::HashSet, sync::Arc, time::Duration};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

const EXTENSION_ID: &str = "pjimfkbpehlcllblajnpfamdfjhhlgkc";
const WRAPPER: &str = include_str!("help_notify.js");
const RECHECK: Duration = Duration::from_secs(30);
const EPOCH_CHECK: Duration = Duration::from_secs(5);
const FALLBACK_DELAY: Duration = Duration::from_millis(1500);
const EVAL_TIMEOUT: Duration = Duration::from_secs(5);

/// The wrapper source with the server's base URL filled in.
fn wrapper_source(base_url: &str) -> String {
    let literal = serde_json::to_string(base_url).unwrap_or_else(|_| "\"\"".into());
    WRAPPER.replace("__NEO_BASE__", &literal)
}

/// The browser context of a tab: `liveBrowserContextId`, or `browserContextId` when absent.
pub async fn tab_context(browser: &BrowserSession, tab_id: i64) -> Result<Option<String>, String> {
    let tabs = browser
        .cdp("Browser.getTabs", json!({}), None)
        .await
        .map_err(|e| e.to_string())?;
    Ok(context_in(&tabs, tab_id))
}

fn context_in(tabs: &Value, tab_id: i64) -> Option<String> {
    let tab = tabs["tabs"]
        .as_array()?
        .iter()
        .find(|t| t["tabId"].as_i64() == Some(tab_id))?;
    ["liveBrowserContextId", "browserContextId"]
        .iter()
        .find_map(|k| tab[*k].as_str().filter(|s| !s.is_empty()))
        .map(str::to_string)
}

/// GET /api/v1/neo-local/help-owner/{requestId}
pub async fn owner(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    Path(help_request_id): Path<String>,
) -> Response {
    let not_found = || {
        CanonicalError::new(
            StatusCode::NOT_FOUND,
            "not_found",
            "no open help request with that id",
            Some(&request_id),
        )
        .into_response()
    };
    let Some(entry) = state.help.open_request(&help_request_id).await else {
        return not_found();
    };
    let Some(tab_id) = entry.browser_tab_id() else {
        return not_found();
    };
    // neo-local: a continuation raises no new alert.
    let continuation = entry.is_continuation();
    let Some(browser) = state.browser.session().await else {
        return not_found();
    };
    match tab_context(&browser, tab_id).await {
        Ok(Some(context)) => Json(json!({
            "browserTabId": tab_id,
            "browserContextId": context,
            "continuation": continuation,
        }))
        .into_response(),
        _ => not_found(),
    }
}

/// Evaluates the wrapper once in each claw-app worker.
pub struct Injector {
    source: String,
    injected: HashSet<String>,
}

impl Injector {
    #[must_use]
    pub fn new(base_url: &str) -> Self {
        Self {
            source: wrapper_source(base_url),
            injected: HashSet::new(),
        }
    }

    /// Injects into workers not seen yet and returns how many were done now.
    pub async fn sync(&mut self, browser: &Arc<BrowserSession>) -> usize {
        let workers = match extension_worker::list_workers(browser, EXTENSION_ID).await {
            Ok(workers) => workers,
            Err(error) => {
                tracing::debug!(%error, "help notify: could not list claw-app workers");
                return 0;
            }
        };
        self.injected
            .retain(|id| workers.iter().any(|w| &w.target_id == id));
        let mut done = 0;
        for worker in workers {
            if self.injected.contains(&worker.target_id) {
                continue;
            }
            match extension_worker::eval_in_worker(
                browser,
                &worker.target_id,
                self.source.clone(),
                EVAL_TIMEOUT,
            )
            .await
            {
                Ok(result) => {
                    tracing::debug!(target_id = %worker.target_id, ?result, "help notify: wrapper checked");
                    self.injected.insert(worker.target_id);
                    done += 1;
                }
                Err(error) => {
                    tracing::debug!(target_id = %worker.target_id, %error, "help notify: wrapper not installed");
                }
            }
        }
        done
    }
}

/// Clears a request's notification in every claw-app worker outside `owner_context`.
/// A worker with no known context is left alone. Returns the workers cleared.
pub async fn clear_non_owner(
    browser: &Arc<BrowserSession>,
    request_id: &str,
    owner_context: &str,
) -> usize {
    clear_in_workers(browser, request_id, Some(owner_context)).await
}

// neo-local: `owner_context` None clears in every worker, the owner included. A continuation
// shows nothing, so a notification for it comes from a worker that missed the wrapper.
async fn clear_in_workers(
    browser: &Arc<BrowserSession>,
    request_id: &str,
    owner_context: Option<&str>,
) -> usize {
    let Ok(workers) = extension_worker::list_workers(browser, EXTENSION_ID).await else {
        return 0;
    };
    // Never clear when no worker belongs to the owner: the contexts may not be comparable.
    if let Some(owner_context) = owner_context
        && !workers
            .iter()
            .any(|w| w.browser_context_id.as_deref() == Some(owner_context))
    {
        tracing::info!(
            request_id,
            owner_context,
            "help notify: no claw-app worker in the owner context; not clearing"
        );
        return 0;
    }
    let id = serde_json::to_string(request_id).unwrap_or_default();
    let expression = format!("(chrome.notifications.clear({id}, () => {{}}), 'cleared')");
    let mut cleared = 0;
    for WorkerTarget {
        target_id,
        browser_context_id,
    } in workers
    {
        if let Some(owner_context) = owner_context
            && browser_context_id
                .as_deref()
                .is_none_or(|c| c == owner_context)
        {
            continue;
        }
        match extension_worker::eval_in_worker(
            browser,
            &target_id,
            expression.clone(),
            EVAL_TIMEOUT,
        )
        .await
        {
            Ok(_) => {
                tracing::info!(request_id, %target_id, "cleared duplicate help notification");
                cleared += 1;
            }
            Err(error) => tracing::debug!(%target_id, %error, "help notify: clear failed"),
        }
    }
    cleared
}

/// Clears a request's stray notification: outside the owner's context, or everywhere for a
/// continuation.
async fn clear_request(
    session: &Arc<BrowserSession>,
    request_id: &str,
    tab_id: i64,
    continuation: bool,
) {
    if continuation {
        clear_in_workers(session, request_id, None).await;
    } else if let Ok(Some(context)) = tab_context(session, tab_id).await {
        clear_non_owner(session, request_id, &context).await;
    }
}

/// Runs the fallback clear for every open help request.
async fn clear_open_requests(session: &Arc<BrowserSession>, help: &HelpRegistry) {
    for (request_id, tab_id, continuation) in help.open_requests().await {
        let Some(tab_id) = tab_id else { continue };
        clear_request(session, &request_id, tab_id, continuation).await;
    }
}

fn is_claw_worker_event(method: &str, params: &Value) -> bool {
    matches!(method, "Target.targetCreated" | "Target.targetInfoChanged")
        && params["targetInfo"]["type"] == "service_worker"
        && params["targetInfo"]["url"]
            .as_str()
            .is_some_and(|u| u.starts_with(&format!("chrome-extension://{EXTENSION_ID}/")))
}

pub fn start(
    browser: Arc<BrowserService>,
    help: Arc<HelpRegistry>,
    base_url: String,
    cancel: CancellationToken,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        loop {
            let Some(session) = browser.session().await else {
                tokio::select! {
                    () = cancel.cancelled() => return,
                    () = tokio::time::sleep(Duration::from_secs(1)) => continue,
                }
            };
            run_session(&browser, &session, &help, &base_url, &cancel).await;
            tokio::select! {
                () = cancel.cancelled() => return,
                () = tokio::time::sleep(Duration::from_secs(1)) => {}
            }
        }
    })
}

async fn run_session(
    browser: &BrowserService,
    session: &Arc<BrowserSession>,
    help: &Arc<HelpRegistry>,
    base_url: &str,
    cancel: &CancellationToken,
) {
    let mut events = session.cdp_events();
    if let Err(error) = session
        .cdp("Target.setDiscoverTargets", json!({"discover": true}), None)
        .await
    {
        tracing::debug!(%error, "help notify: target discovery failed");
        return;
    }
    let mut injector = Injector::new(base_url);
    let mut changes = help.subscribe();
    changes.mark_changed();
    let mut seen: HashSet<String> = HashSet::new();
    let mut recheck = tokio::time::interval(RECHECK);
    recheck.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut epoch_check = tokio::time::interval(EPOCH_CHECK);
    epoch_check.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    epoch_check.reset();
    // The ticker fires at once, which does the first injection.
    loop {
        tokio::select! {
            () = cancel.cancelled() => return,
            _ = recheck.tick() => { injector.sync(session).await; }
            _ = epoch_check.tick() => {
                let moved = match browser.session().await {
                    Some(current) => !Arc::ptr_eq(&current, session),
                    None => true,
                };
                if moved || !session.is_connected() {
                    return;
                }
            }
            event = events.recv() => match event {
                Ok(event) => {
                    if is_claw_worker_event(&event.method, &event.params) {
                        injector.sync(session).await;
                        // A worker that wakes late may already show a duplicate.
                        clear_open_requests(session, help).await;
                    }
                }
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                    events = session.cdp_events();
                    injector.sync(session).await;
                }
                Err(tokio::sync::broadcast::error::RecvError::Closed) => return,
            },
            changed = changes.changed() => {
                if changed.is_err() {
                    return;
                }
                changes.borrow_and_update();
                // neo-local: a replaced request's notification stays up in the owner profile.
                for id in help.take_superseded() {
                    clear_in_workers(session, &id, None).await;
                }
                let open = help.open_requests().await;
                seen.retain(|id| open.iter().any(|(open_id, _, _)| open_id == id));
                for (request_id, tab_id, continuation) in open {
                    let Some(tab_id) = tab_id else { continue };
                    if !seen.insert(request_id.clone()) {
                        continue;
                    }
                    let session = session.clone();
                    let cancel = cancel.clone();
                    tokio::spawn(async move {
                        tokio::select! {
                            () = cancel.cancelled() => return,
                            () = tokio::time::sleep(FALLBACK_DELAY) => {}
                        }
                        clear_request(&session, &request_id, tab_id, continuation).await;
                    });
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        build_router,
        config::{Config, NativeIdentity, ServerMode},
        ids::SessionId,
        services::help::HelpOpenParams,
    };
    use axum::{
        body::Body,
        http::{Request, header},
    };
    use browseros_cdp::{CdpError, CdpEvent, TargetedEvents};
    use browseros_core::{BrowserSessionHooks, CdpConnection, NativeCapabilities};
    use futures_util::future::BoxFuture;
    use std::sync::Mutex;
    use tokio::sync::{broadcast, mpsc};
    use tower::ServiceExt;

    fn ext_url() -> String {
        format!("chrome-extension://{EXTENSION_ID}/background.js")
    }

    /// Scripted browser: two claw-app workers (one per profile) and one tab in `ctx-a`.
    struct Fixture {
        workers: Vec<Value>,
        evals: Mutex<Vec<(String, String)>>,
        events: broadcast::Sender<Arc<CdpEvent>>,
        targeted: TargetedEvents,
    }

    impl Fixture {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                workers: vec![
                    json!({"type":"service_worker","targetId":"wa","browserContextId":"ctx-a","url":ext_url()}),
                    json!({"type":"service_worker","targetId":"wb","browserContextId":"ctx-b","url":ext_url()}),
                    json!({"type":"service_worker","targetId":"other","browserContextId":"ctx-b","url":"chrome-extension://zzz/sw.js"}),
                ],
                evals: Mutex::default(),
                events: broadcast::channel(8).0,
                targeted: TargetedEvents::default(),
            })
        }
        fn browser(self: &Arc<Self>) -> Arc<BrowserSession> {
            BrowserSession::new(self.clone(), BrowserSessionHooks::default())
        }
        fn evals(&self) -> Vec<(String, String)> {
            self.evals.lock().unwrap_or_else(|p| p.into_inner()).clone()
        }
    }

    impl CdpConnection for Fixture {
        fn send<'a>(
            &'a self,
            method: &'a str,
            params: Value,
            session: Option<&'a browseros_core::SessionId>,
        ) -> BoxFuture<'a, Result<Value, CdpError>> {
            self.send_at_epoch(1, method, params, session)
        }
        fn send_at_epoch<'a>(
            &'a self,
            _epoch: u64,
            method: &'a str,
            params: Value,
            session: Option<&'a browseros_core::SessionId>,
        ) -> BoxFuture<'a, Result<Value, CdpError>> {
            Box::pin(async move {
                Ok(match method {
                    "Target.getTargets" => json!({"targetInfos": self.workers}),
                    "Target.attachToTarget" => {
                        json!({"sessionId": format!("s-{}", params["targetId"].as_str().unwrap_or(""))})
                    }
                    "Target.detachFromTarget" => json!({}),
                    "Runtime.evaluate" => {
                        self.evals.lock().unwrap_or_else(|p| p.into_inner()).push((
                            session.map(|s| s.as_str().to_string()).unwrap_or_default(),
                            params["expression"].as_str().unwrap_or("").to_string(),
                        ));
                        json!({"result":{"value":"installed"}})
                    }
                    "Browser.getTabs" => json!({"tabs":[
                        {"tabId":7,"liveBrowserContextId":"ctx-a","browserContextId":"stale"},
                        {"tabId":8,"browserContextId":"ctx-b"}
                    ]}),
                    other => panic!("unexpected CDP call {other}"),
                })
            })
        }
        fn send_raw_json<'a>(
            &'a self,
            _: &'a str,
            _: &'a str,
            _: Option<&'a browseros_core::SessionId>,
        ) -> BoxFuture<'a, Result<String, CdpError>> {
            Box::pin(async { panic!("unexpected raw CDP") })
        }
        fn send_raw_json_at_epoch<'a>(
            &'a self,
            epoch: u64,
            method: &'a str,
            params_json: &'a str,
            session: Option<&'a browseros_core::SessionId>,
        ) -> BoxFuture<'a, Result<String, CdpError>> {
            Box::pin(async move {
                let params = serde_json::from_str(params_json).map_err(|e| CdpError::Protocol {
                    code: -1,
                    message: e.to_string(),
                })?;
                Ok(self
                    .send_at_epoch(epoch, method, params, session)
                    .await?
                    .to_string())
            })
        }
        fn events(&self) -> broadcast::Receiver<Arc<CdpEvent>> {
            self.events.subscribe()
        }
        fn events_targeted(&self, method: &str) -> mpsc::UnboundedReceiver<CdpEvent> {
            self.targeted.subscribe(method)
        }
        fn is_connected(&self) -> bool {
            true
        }
        fn connection_epoch(&self) -> u64 {
            1
        }
    }

    #[tokio::test]
    async fn help_notify_injects_once_per_worker() {
        let fixture = Fixture::new();
        let browser = fixture.browser();
        let mut injector = Injector::new("http://127.0.0.1:9200");
        assert_eq!(injector.sync(&browser).await, 2);
        assert_eq!(injector.sync(&browser).await, 0);
        let evals = fixture.evals();
        assert_eq!(evals.len(), 2);
        assert!(evals.iter().any(|(s, _)| s == "s-wa"));
        assert!(evals.iter().any(|(s, _)| s == "s-wb"));
        assert!(evals[0].1.contains("\"http://127.0.0.1:9200\""));
        assert!(!evals[0].1.contains("__NEO_BASE__"));
    }

    #[tokio::test]
    async fn help_notify_fallback_clears_only_non_owner_contexts() {
        let fixture = Fixture::new();
        let browser = fixture.browser();
        assert_eq!(clear_non_owner(&browser, "help-1", "ctx-a").await, 1);
        let evals = fixture.evals();
        assert_eq!(evals.len(), 1);
        assert_eq!(evals[0].0, "s-wb");
        assert!(evals[0].1.contains("notifications.clear(\"help-1\""));
    }

    // neo-local
    #[tokio::test]
    async fn help_notify_fallback_clears_a_continuation_in_every_worker() {
        let fixture = Fixture::new();
        let browser = fixture.browser();
        assert_eq!(clear_in_workers(&browser, "help-2", None).await, 2);
        let sessions: Vec<_> = fixture.evals().into_iter().map(|(s, _)| s).collect();
        assert!(sessions.contains(&"s-wa".to_string()));
        assert!(sessions.contains(&"s-wb".to_string()));
    }

    #[tokio::test]
    async fn help_notify_fallback_skips_when_no_worker_matches_owner() {
        let fixture = Fixture::new();
        let browser = fixture.browser();
        assert_eq!(clear_non_owner(&browser, "help-1", "ctx-zzz").await, 0);
        assert!(fixture.evals().is_empty());
    }

    #[tokio::test]
    async fn help_notify_context_prefers_live_id() {
        let fixture = Fixture::new();
        let browser = fixture.browser();
        assert_eq!(tab_context(&browser, 7).await, Ok(Some("ctx-a".into())));
        assert_eq!(tab_context(&browser, 8).await, Ok(Some("ctx-b".into())));
        assert_eq!(tab_context(&browser, 9).await, Ok(None));
    }

    async fn app(
        fixture: &Arc<Fixture>,
    ) -> anyhow::Result<(AppState, axum::Router, tempfile::TempDir)> {
        let dir = tempfile::tempdir()?;
        let mode = ServerMode::Desktop;
        let config = Arc::new(Config {
            server_port: 9200,
            cdp_port: 49337,
            proxy_port: None,
            resources_dir: dir.path().join("resources"),
            browserclaw_dir: dir.path().join("browserclaw"),
            session_idle: Duration::from_secs(300),
            session_complete_idle: Duration::from_secs(300),
            mcp_transport_idle: Duration::from_secs(300),
            session_retention: Duration::from_secs(7_200),
            session_sweep_interval: Duration::from_secs(60),
            replay_retention_days: 7,
            dev_mode: false,
            native: NativeIdentity {
                capabilities: NativeCapabilities::from_browseros_version(Some("0.51.1.3")),
                asserted: false,
            },
            mode,
            behavior: crate::config::Behavior::defaults(mode),
            behavior_ignored: Vec::new(),
        });
        let state = AppState::new_with_home(config, dir.path().join("home")).await?;
        state
            .browser
            .set_session_for_testing(fixture.browser())
            .await;
        let router = build_router(state.clone());
        Ok((state, router, dir))
    }

    async fn get(
        router: &axum::Router,
        uri: &str,
        origin: Option<&str>,
    ) -> anyhow::Result<StatusCode> {
        let mut req = Request::builder()
            .method("GET")
            .uri(uri)
            .header(header::HOST, "localhost");
        if let Some(origin) = origin {
            req = req.header(header::ORIGIN, origin);
        }
        Ok(router
            .clone()
            .oneshot(req.body(Body::empty())?)
            .await?
            .status())
    }

    // neo-local
    #[tokio::test]
    async fn help_notify_owner_endpoint_reports_a_continuation() -> anyhow::Result<()> {
        let fixture = Fixture::new();
        let (state, router, _dir) = app(&fixture).await?;
        let session = SessionId::new("s1".to_string());
        let open = |id: &str| HelpOpenParams {
            request_id: id.into(),
            reason: "stuck".into(),
            details: Some("solve".into()),
            resume_hint: None,
            kind: None,
            browser_tab_id: Some(7),
            url: None,
            title: None,
        };
        state.help.open(&session, open("help-1")).await;
        state.help.resolve(&session, None).await;
        state.help.open(&session, open("help-2")).await;
        let response = router
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/neo-local/help-owner/help-2")
                    .header(header::HOST, "localhost")
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await?;
        assert_eq!(
            serde_json::from_slice::<Value>(&bytes)?["continuation"],
            true
        );
        Ok(())
    }

    #[tokio::test]
    async fn help_notify_owner_endpoint() -> anyhow::Result<()> {
        let fixture = Fixture::new();
        let (state, router, _dir) = app(&fixture).await?;
        state
            .help
            .open(
                &SessionId::new("s1".to_string()),
                HelpOpenParams {
                    request_id: "help-1".into(),
                    reason: "stuck".into(),
                    details: None,
                    resume_hint: None,
                    kind: None,
                    browser_tab_id: Some(7),
                    url: None,
                    title: None,
                },
            )
            .await;
        let uri = "/api/v1/neo-local/help-owner/help-1";
        let response = router
            .clone()
            .oneshot(
                Request::builder()
                    .uri(uri)
                    .header(header::HOST, "localhost")
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await?;
        assert_eq!(
            serde_json::from_slice::<Value>(&bytes)?,
            json!({"browserTabId":7,"browserContextId":"ctx-a","continuation":false})
        );
        let ext = format!("chrome-extension://{EXTENSION_ID}");
        assert_eq!(get(&router, uri, Some(&ext)).await?, StatusCode::OK);
        assert_eq!(
            get(&router, "/api/v1/neo-local/help-owner/nope", None).await?,
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            get(&router, uri, Some("chrome-extension://other")).await?,
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            get(&router, uri, Some("http://evil.example")).await?,
            StatusCode::FORBIDDEN
        );
        Ok(())
    }
}
