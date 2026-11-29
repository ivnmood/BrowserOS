// neo-local: shared by extension_updates and tab_keeper. Moved out of extension_updates.rs.
//! Attaches to an extension's service worker over CDP, evaluates JavaScript in it, and detaches.

use browseros_core::{BrowserSession, CoreError, PageJs, SessionId};
use serde_json::{Value, json};
use std::{sync::Arc, time::Duration};

/// One service worker target of an extension.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkerTarget {
    pub target_id: String,
    pub browser_context_id: Option<String>,
}

/// Lists the service workers whose url starts with `chrome-extension://<ext_id>/`.
pub async fn list_workers(
    browser: &BrowserSession,
    ext_id: &str,
) -> Result<Vec<WorkerTarget>, String> {
    let targets = browser
        .cdp("Target.getTargets", json!({}), None)
        .await
        .map_err(|e| e.to_string())?;
    let prefix = format!("chrome-extension://{ext_id}/");
    let infos = targets["targetInfos"].as_array().ok_or("missing targets")?;
    Ok(infos
        .iter()
        .filter(|t| {
            t["type"] == "service_worker"
                && t["url"].as_str().is_some_and(|u| u.starts_with(&prefix))
        })
        .filter_map(|t| {
            Some(WorkerTarget {
                target_id: t["targetId"].as_str()?.to_string(),
                browser_context_id: t["browserContextId"].as_str().map(str::to_string),
            })
        })
        .collect())
}

/// Attaches to a worker target. Dropping the attachment without `detach` still detaches.
pub async fn attach(
    browser: &Arc<BrowserSession>,
    target_id: &str,
) -> Result<WorkerAttachment, String> {
    let attached = browser
        .cdp(
            "Target.attachToTarget",
            json!({"targetId":target_id,"flatten":true}),
            None,
        )
        .await
        .map_err(|e| e.to_string())?;
    let session = SessionId::from(
        attached["sessionId"]
            .as_str()
            .ok_or("missing attached session")?
            .to_string(),
    );
    Ok(WorkerAttachment {
        browser: browser.clone(),
        session,
        active: true,
    })
}

// neo-local
/// Attaches, evaluates `expression`, and detaches, all within `timeout`.
///
/// The attach runs in its own task. When the timeout or a cancel gives up on it while it is still
/// attaching, it finishes on its own and the attachment it gets is dropped, which detaches that
/// session, so no debugger session is left on the worker.
pub async fn eval_in_worker(
    browser: &Arc<BrowserSession>,
    target_id: &str,
    expression: String,
    timeout: Duration,
) -> Result<Value, String> {
    let attaching = {
        let browser = browser.clone();
        let target_id = target_id.to_string();
        tokio::spawn(async move { attach(&browser, &target_id).await })
    };
    let run = async {
        let attachment = attaching.await.map_err(|e| e.to_string())??;
        let result = evaluate(browser, attachment.session(), expression).await;
        attachment.detach().await;
        result
    };
    tokio::time::timeout(timeout, run)
        .await
        .map_err(|_| "extension worker evaluation timed out".to_string())
        .and_then(|result| result)
}

pub async fn evaluate(
    browser: &BrowserSession,
    session: &SessionId,
    expression: String,
) -> Result<Value, String> {
    let worker = browser.protocol_session(session.clone());
    // A service worker has one JavaScript context, which is what the page world names there.
    match PageJs::page_world(&worker).eval_value(&expression).await {
        Ok(result) => result
            .value
            .ok_or_else(|| "extension worker returned no value".into()),
        Err(CoreError::PageScript(_)) => Err("extension worker rejected the request".into()),
        Err(error) => Err(error.to_string()),
    }
}

/// A cancelled timeout must not strand a debugger session on the worker. Normal
/// completion detaches synchronously; cancellation schedules the same bounded
/// cleanup. Detaching a worker already destroyed by reload is harmless.
pub struct WorkerAttachment {
    browser: Arc<BrowserSession>,
    session: SessionId,
    active: bool,
}

impl WorkerAttachment {
    #[must_use]
    pub fn session(&self) -> &SessionId {
        &self.session
    }

    pub async fn detach(mut self) {
        detach_worker(&self.browser, &self.session).await;
        self.active = false;
    }
}

impl Drop for WorkerAttachment {
    fn drop(&mut self) {
        if self.active
            && let Ok(runtime) = tokio::runtime::Handle::try_current()
        {
            let browser = self.browser.clone();
            let session = self.session.clone();
            runtime.spawn(async move {
                detach_worker(&browser, &session).await;
            });
        }
    }
}

async fn detach_worker(browser: &BrowserSession, session: &SessionId) {
    let _ = tokio::time::timeout(
        Duration::from_secs(2),
        browser.cdp(
            "Target.detachFromTarget",
            json!({"sessionId":session.as_str()}),
            None,
        ),
    )
    .await;
}
