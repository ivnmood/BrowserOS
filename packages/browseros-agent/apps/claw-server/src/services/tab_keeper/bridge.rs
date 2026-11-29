// neo-local
//! Tab discard, tab query and memory info, through the claw-app extension's service worker.
//! CDP has no tab discard, but that worker has `chrome.tabs.discard`. There is one worker per
//! browser profile, so every call names the browser context it is for.

use crate::services::browser::extension_worker::{self, WorkerTarget};
use browseros_core::BrowserSession;
use serde::Deserialize;
use serde_json::Value;
use std::{sync::Arc, time::Duration};

/// The claw-app component extension.
pub const CLAW_EXTENSION_ID: &str = "pjimfkbpehlcllblajnpfamdfjhhlgkc";
const EVAL_TIMEOUT: Duration = Duration::from_secs(3);

#[derive(Debug, thiserror::Error)]
pub enum BridgeError {
    /// The context has no running worker. The caller logs it once per context and skips it.
    #[error("no extension worker for browser context {0}")]
    NoWorker(String),
    #[error("{0}")]
    Worker(String),
    #[error("unexpected worker reply: {0}")]
    BadReply(String),
}

pub type BridgeResult<T> = Result<T, BridgeError>;

/// A tab as `chrome.tabs.query` reports it.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExtTab {
    pub id: i64,
    pub discarded: bool,
    #[serde(rename = "lastAccessed")]
    pub last_accessed_ms: Option<f64>,
    pub audible: bool,
    pub auto_discardable: bool,
    pub active: bool,
    pub pinned: bool,
    pub url: String,
    /// The navigation in flight, when there is one. Such a tab must not be discarded.
    #[serde(default)]
    pub pending_url: Option<String>,
    pub group_id: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Deserialize)]
pub struct MemoryInfo {
    pub capacity: f64,
    pub available: f64,
}

impl MemoryInfo {
    /// Available memory as a share of capacity, 0 when the capacity is unknown.
    #[must_use]
    pub fn ratio(&self) -> f64 {
        if self.capacity > 0.0 {
            self.available / self.capacity
        } else {
            0.0
        }
    }
}

const QUERY_JS: &str = "chrome.tabs.query({}).then(tabs => tabs.map(t => ({ \
    id: t.id, discarded: !!t.discarded, lastAccessed: t.lastAccessed ?? null, \
    audible: !!t.audible, autoDiscardable: t.autoDiscardable !== false, active: !!t.active, \
    pinned: !!t.pinned, url: t.url || '', pendingUrl: t.pendingUrl || null, \
    groupId: t.groupId ?? -1 })))";
const MEMORY_JS: &str = "chrome.system.memory.getInfo().then(m => \
    ({ capacity: m.capacity, available: m.availableCapacity }))";

fn discard_js(tab_id: i64) -> String {
    format!(
        "(async () => {{ const t = await chrome.tabs.get({tab_id}).catch(() => null); \
         if (!t || t.active || t.discarded || !t.url || t.pendingUrl) return false; \
         try {{ return !!(await chrome.tabs.discard({tab_id})); }} catch (e) {{ return false; }} }})()"
    )
}

#[derive(Debug, Clone, Copy, Default)]
pub struct ExtensionTabs;

impl ExtensionTabs {
    #[must_use]
    pub fn new() -> Self {
        Self
    }

    /// Browser contexts that have a running claw-app worker.
    pub async fn contexts(&self, session: &Arc<BrowserSession>) -> BridgeResult<Vec<String>> {
        let workers = extension_worker::list_workers(session, CLAW_EXTENSION_ID)
            .await
            .map_err(BridgeError::Worker)?;
        Ok(workers
            .into_iter()
            .filter_map(|w| w.browser_context_id)
            .collect())
    }

    /// Evaluates `expr` in the worker of extension `ext_id` that belongs to `context`.
    pub async fn eval_in_worker(
        &self,
        session: &Arc<BrowserSession>,
        context: &str,
        ext_id: &str,
        expr: &str,
    ) -> BridgeResult<Value> {
        let workers = extension_worker::list_workers(session, ext_id)
            .await
            .map_err(BridgeError::Worker)?;
        let worker: &WorkerTarget = workers
            .iter()
            .find(|w| w.browser_context_id.as_deref() == Some(context))
            .ok_or_else(|| BridgeError::NoWorker(context.to_string()))?;
        extension_worker::eval_in_worker(session, &worker.target_id, expr.to_string(), EVAL_TIMEOUT)
            .await
            .map_err(BridgeError::Worker)
    }

    /// Discards a tab. False when it is active, already discarded or gone.
    pub async fn discard(
        &self,
        session: &Arc<BrowserSession>,
        context: &str,
        tab_id: i64,
    ) -> BridgeResult<bool> {
        let value = self
            .eval_in_worker(session, context, CLAW_EXTENSION_ID, &discard_js(tab_id))
            .await?;
        Ok(value.as_bool().unwrap_or(false))
    }

    pub async fn query(
        &self,
        session: &Arc<BrowserSession>,
        context: &str,
    ) -> BridgeResult<Vec<ExtTab>> {
        let value = self
            .eval_in_worker(session, context, CLAW_EXTENSION_ID, QUERY_JS)
            .await?;
        serde_json::from_value(value).map_err(|e| BridgeError::BadReply(e.to_string()))
    }

    pub async fn memory(
        &self,
        session: &Arc<BrowserSession>,
        context: &str,
    ) -> BridgeResult<MemoryInfo> {
        let value = self
            .eval_in_worker(session, context, CLAW_EXTENSION_ID, MEMORY_JS)
            .await?;
        serde_json::from_value(value).map_err(|e| BridgeError::BadReply(e.to_string()))
    }
}

#[cfg(test)]
pub(crate) mod mock {
    //! A scripted CDP connection that answers the calls the bridge makes.
    use browseros_cdp::{CdpError, CdpEvent, TargetedEvents};
    use browseros_core::{BrowserSession, BrowserSessionHooks, CdpConnection, SessionId};
    use futures_util::future::BoxFuture;
    use serde_json::{Value, json};
    use std::sync::{Arc, Mutex, PoisonError};
    use tokio::sync::{broadcast, mpsc};

    pub struct MockCdp {
        pub targets: Mutex<Vec<Value>>,
        /// `(method, params)` of every call.
        pub calls: Mutex<Vec<(String, Value)>>,
        /// Value returned for `Runtime.evaluate`.
        pub eval_value: Mutex<Value>,
        replies: Mutex<std::collections::BTreeMap<String, Value>>,
        next_id: std::sync::atomic::AtomicI64,
        sequences: Mutex<std::collections::BTreeMap<String, Vec<Value>>>,
        delays: Mutex<std::collections::BTreeMap<String, std::time::Duration>>,
        events: broadcast::Sender<Arc<CdpEvent>>,
        targeted: TargetedEvents,
    }

    impl MockCdp {
        pub fn new(targets: Vec<Value>, eval_value: Value) -> Arc<Self> {
            Arc::new(Self {
                targets: Mutex::new(targets),
                calls: Mutex::default(),
                eval_value: Mutex::new(eval_value),
                replies: Mutex::default(),
                next_id: std::sync::atomic::AtomicI64::new(100),
                sequences: Mutex::default(),
                delays: Mutex::default(),
                events: broadcast::channel(8).0,
                targeted: TargetedEvents::default(),
            })
        }

        /// Scripts the reply to any other method.
        pub fn set_reply(&self, method: &str, reply: Value) {
            self.replies
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .insert(method.to_string(), reply);
        }

        /// Replies to `method` in turn; the last one repeats.
        pub fn set_sequence(&self, method: &str, replies: Vec<Value>) {
            self.sequences
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .insert(method.to_string(), replies);
        }

        /// Makes every answer to `method` wait this long.
        pub fn set_delay(&self, method: &str, delay: std::time::Duration) {
            self.delays
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .insert(method.to_string(), delay);
        }

        fn next(&self) -> i64 {
            self.next_id
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
        }

        /// The `(method, params)` of every call whose method is in `methods`, in order.
        pub fn calls_of(&self, methods: &[&str]) -> Vec<(String, Value)> {
            self.calls
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .iter()
                .filter(|(m, _)| methods.contains(&m.as_str()))
                .cloned()
                .collect()
        }

        pub fn session(self: &Arc<Self>) -> Arc<BrowserSession> {
            BrowserSession::new(self.clone(), BrowserSessionHooks::default())
        }

        pub fn methods(&self) -> Vec<String> {
            self.calls
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .iter()
                .map(|(m, _)| m.clone())
                .collect()
        }

        pub fn expressions(&self) -> Vec<String> {
            self.calls
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .iter()
                .filter(|(m, _)| m == "Runtime.evaluate")
                .filter_map(|(_, p)| p["expression"].as_str().map(str::to_string))
                .collect()
        }
    }

    impl CdpConnection for MockCdp {
        fn send<'a>(
            &'a self,
            method: &'a str,
            params: Value,
            session: Option<&'a SessionId>,
        ) -> BoxFuture<'a, Result<Value, CdpError>> {
            self.send_at_epoch(1, method, params, session)
        }

        fn send_at_epoch<'a>(
            &'a self,
            _expected_epoch: u64,
            method: &'a str,
            params: Value,
            _session: Option<&'a SessionId>,
        ) -> BoxFuture<'a, Result<Value, CdpError>> {
            Box::pin(async move {
                self.calls
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .push((method.to_string(), params));
                let delay = self
                    .delays
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .get(method)
                    .copied();
                if let Some(delay) = delay {
                    tokio::time::sleep(delay).await;
                }
                Ok(match method {
                    "Target.getTargets" => json!({
                        "targetInfos": self.targets.lock().unwrap_or_else(PoisonError::into_inner).clone()
                    }),
                    "Target.attachToTarget" => json!({"sessionId":"attached"}),
                    "Target.detachFromTarget" => json!({}),
                    "Runtime.evaluate" => json!({"result":{"value":
                        self.eval_value.lock().unwrap_or_else(PoisonError::into_inner).clone()}}),
                    "Browser.getTabInfo" => {
                        let mut sequences = self
                            .sequences
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner);
                        match sequences.get_mut("Browser.getTabInfo") {
                            Some(list) if list.len() > 1 => list.remove(0),
                            Some(list) if list.len() == 1 => list[0].clone(),
                            _ => json!({"tab":{"url":"https://committed.example/"}}),
                        }
                    }
                    "Browser.createWindow" => {
                        let window_id = self.next();
                        json!({"window":{"windowId":window_id,"activeTabId":self.next()}})
                    }
                    "Browser.createTab" => json!({"tab":{"tabId":self.next()}}),
                    "Browser.createTabGroup" => {
                        json!({"group":{"groupId":format!("{:032X}", self.next())}})
                    }
                    other => self
                        .replies
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .get(other)
                        .cloned()
                        .unwrap_or_else(|| json!({})),
                })
            })
        }

        fn send_raw_json<'a>(
            &'a self,
            _: &'a str,
            _: &'a str,
            _: Option<&'a SessionId>,
        ) -> BoxFuture<'a, Result<String, CdpError>> {
            Box::pin(async { Err(CdpError::ConnectionLost) })
        }

        fn send_raw_json_at_epoch<'a>(
            &'a self,
            _: u64,
            _: &'a str,
            _: &'a str,
            _: Option<&'a SessionId>,
        ) -> BoxFuture<'a, Result<String, CdpError>> {
            Box::pin(async { Err(CdpError::ConnectionLost) })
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
}

#[cfg(test)]
mod tests {
    use super::mock::MockCdp;
    use super::*;
    use serde_json::json;

    fn worker(target: &str, ext: &str, context: &str) -> Value {
        json!({"type":"service_worker","targetId":target,
               "url":format!("chrome-extension://{ext}/background.js"),
               "browserContextId":context})
    }

    fn two_profiles() -> Vec<Value> {
        vec![
            worker("w-a", CLAW_EXTENSION_ID, "ctx-a"),
            worker("w-b", CLAW_EXTENSION_ID, "ctx-b"),
            worker("w-other", "someotherextension", "ctx-c"),
        ]
    }

    #[tokio::test]
    async fn discard_attaches_to_the_worker_of_the_context_and_detaches() -> anyhow::Result<()> {
        let cdp = MockCdp::new(two_profiles(), json!(true));
        let session = cdp.session();
        assert!(ExtensionTabs::new().discard(&session, "ctx-b", 42).await?);
        let attach = cdp
            .calls
            .lock()
            .map_err(|e| anyhow::anyhow!("{e}"))?
            .iter()
            .find(|(m, _)| m == "Target.attachToTarget")
            .map(|(_, p)| p.clone());
        assert_eq!(attach.map(|p| p["targetId"].clone()), Some(json!("w-b")));
        assert!(cdp.expressions()[0].contains("chrome.tabs.discard(42)"));
        assert_eq!(
            cdp.methods().last().map(String::as_str),
            Some("Target.detachFromTarget")
        );
        Ok(())
    }

    #[tokio::test]
    async fn a_context_without_a_worker_reports_no_worker() {
        let cdp = MockCdp::new(two_profiles(), json!(true));
        let session = cdp.session();
        let result = ExtensionTabs::new().discard(&session, "ctx-c", 1).await;
        assert!(matches!(result, Err(BridgeError::NoWorker(c)) if c == "ctx-c"));
        assert!(!cdp.methods().contains(&"Target.attachToTarget".to_string()));
    }

    #[tokio::test]
    async fn query_and_memory_decode_the_worker_reply() -> anyhow::Result<()> {
        let tabs = json!([{"id":7,"discarded":false,"lastAccessed":1234.5,"audible":false,
            "autoDiscardable":true,"active":true,"pinned":false,"url":"https://a.com/","groupId":-1}]);
        let cdp = MockCdp::new(two_profiles(), tabs);
        let session = cdp.session();
        let found = ExtensionTabs::new().query(&session, "ctx-a").await?;
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].id, 7);
        assert_eq!(found[0].last_accessed_ms, Some(1234.5));
        assert_eq!(found[0].group_id, -1);

        *cdp.eval_value.lock().map_err(|e| anyhow::anyhow!("{e}"))? =
            json!({"capacity": 16.0e9, "available": 2.0e9});
        let memory = ExtensionTabs::new().memory(&session, "ctx-a").await?;
        assert!((memory.ratio() - 0.125).abs() < 1e-9);
        Ok(())
    }

    #[tokio::test]
    async fn contexts_lists_only_claw_app_workers() -> anyhow::Result<()> {
        let cdp = MockCdp::new(two_profiles(), json!(null));
        let session = cdp.session();
        let contexts = ExtensionTabs::new().contexts(&session).await?;
        assert_eq!(contexts, vec!["ctx-a", "ctx-b"]);
        Ok(())
    }

    // neo-local
    #[tokio::test]
    async fn an_attach_that_finishes_after_the_timeout_is_detached() {
        let cdp = MockCdp::new(Vec::new(), json!(true));
        cdp.set_delay("Target.attachToTarget", Duration::from_millis(80));
        let session = cdp.session();
        let result =
            extension_worker::eval_in_worker(&session, "w", "1".into(), Duration::from_millis(10))
                .await;
        assert!(result.is_err(), "the timeout covers the attach");
        // The attach completes in the background and its session is detached.
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(cdp.calls_of(&["Target.detachFromTarget"]).len(), 1);
        assert!(cdp.expressions().is_empty(), "nothing was evaluated");
    }

    // neo-local
    #[tokio::test]
    async fn a_normal_evaluation_detaches_once() {
        let cdp = MockCdp::new(Vec::new(), json!(true));
        let session = cdp.session();
        let value =
            extension_worker::eval_in_worker(&session, "w", "1".into(), Duration::from_secs(2))
                .await;
        assert_eq!(value, Ok(json!(true)));
        assert_eq!(cdp.calls_of(&["Target.detachFromTarget"]).len(), 1);
    }
}
