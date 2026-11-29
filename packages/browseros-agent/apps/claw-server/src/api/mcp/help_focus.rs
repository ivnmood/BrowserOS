//! neo-local: puts the page a human was asked to help with in front of them, in a usable state.
//!
//! The cockpit runs once per profile and can only focus tabs of its own profile, so the server,
//! which sees every profile over CDP, does the focusing. Everything here is best effort: a
//! failure is logged and never fails the help request.
use browseros_core::{BrowserSession, PageId, target::BrowserView};
use serde_json::{Value, json};
use std::{sync::Arc, time::Duration};
use tokio_util::sync::CancellationToken;
use tracing::warn;

/// Chromium keeps an emulation a session left behind until it is overridden and cleared. This
/// pause lets the override apply before the clear.
const SETTLE: Duration = Duration::from_millis(300);
/// The activation phase, so a stuck browser call can never keep this task alive for long. It
/// never wraps the set/clear pair: once the override was sent, the clear must always follow.
const ACTIVATE_TOTAL: Duration = Duration::from_secs(5);
/// One CDP step. `Runtime.evaluate` hangs while the page shows an alert, confirm or
/// beforeunload dialog, so a step that does not answer is logged and skipped.
const STEP: Duration = Duration::from_millis(1500);
/// Reading the geometry (evaluate, then the layout-metrics fallback) shares this limit.
const READ_GEOMETRY: Duration = Duration::from_secs(2);

async fn step<T>(
    name: &str,
    call: impl std::future::Future<Output = Result<T, browseros_core::CoreError>>,
) -> Option<T> {
    match tokio::time::timeout(STEP, call).await {
        Ok(Ok(value)) => Some(value),
        Ok(Err(error)) => {
            warn!(%error, "help focus: {name} failed");
            None
        }
        Err(_) => {
            warn!("help focus: {name} timed out");
            None
        }
    }
}

/// Drops any leftover device-metrics emulation on `page`, then activates its tab and restores a
/// minimized window.
///
/// Page-level calls go through the agent's own bound `view` (its page session). Browser-level
/// calls (`Target.activateTarget`, window bounds) are not in the agent's scoped root CDP policy,
/// so they go through an unbound view of the same browser, the trusted path the server already
/// uses for its own tab and group management. The agent policy is not widened.
pub(super) async fn present_for_human(
    browser: &Arc<BrowserSession>,
    view: &BrowserView,
    page: PageId,
    cancel: &CancellationToken,
) {
    let Some(session) = step("page session", view.page_session(page)).await else {
        return;
    };
    // Always runs to its paired clear, even if the request has ended meanwhile.
    normalize_view(view, &session.session_id).await;
    if cancel.is_cancelled() {
        return;
    }
    if tokio::time::timeout(
        ACTIVATE_TOTAL,
        activate(browser, &session.target_id.0, cancel),
    )
    .await
    .is_err()
    {
        warn!("help focus: activation gave up after {ACTIVATE_TOTAL:?}");
    }
}

async fn activate(browser: &Arc<BrowserSession>, target_id: &str, cancel: &CancellationToken) {
    let root = BrowserView::unbound(browser.clone(), None);
    step(
        "Target.activateTarget",
        root.cdp(
            "Target.activateTarget",
            json!({ "targetId": target_id }),
            None,
        ),
    )
    .await;
    let window = step(
        "Browser.getWindowForTarget",
        root.cdp(
            "Browser.getWindowForTarget",
            json!({ "targetId": target_id }),
            None,
        ),
    )
    .await;
    let Some(window) = window else { return };
    if cancel.is_cancelled() {
        return;
    }
    let minimized = window
        .pointer("/bounds/windowState")
        .and_then(Value::as_str)
        == Some("minimized");
    if let (true, Some(window_id)) = (minimized, window.get("windowId")) {
        step(
            "Browser.setWindowBounds",
            root.cdp(
                "Browser.setWindowBounds",
                json!({ "windowId": window_id, "bounds": { "windowState": "normal" } }),
                None,
            ),
        )
        .await;
    }
}

async fn normalize_view(view: &BrowserView, session: &browseros_core::SessionId) {
    let geometry = tokio::time::timeout(READ_GEOMETRY, read_geometry(view, session))
        .await
        .ok()
        .flatten();
    let Some((width, height, dpr)) = geometry else {
        warn!("help focus: could not read the page geometry, leaving the view as is");
        return;
    };
    step(
        "Emulation.setDeviceMetricsOverride",
        view.cdp(
            "Emulation.setDeviceMetricsOverride",
            json!({
                "width": width,
                "height": height,
                "deviceScaleFactor": dpr,
                "mobile": false,
                "scale": 1,
            }),
            Some(session),
        ),
    )
    .await;
    tokio::time::sleep(SETTLE).await;
    // Clear even when the override failed: it is the step that removes leftovers.
    step(
        "Emulation.clearDeviceMetricsOverride",
        view.cdp(
            "Emulation.clearDeviceMetricsOverride",
            json!({}),
            Some(session),
        ),
    )
    .await;
}

async fn read_geometry(
    view: &BrowserView,
    session: &browseros_core::SessionId,
) -> Option<(f64, f64, f64)> {
    let evaluated = step(
        "Runtime.evaluate",
        view.cdp(
            "Runtime.evaluate",
            json!({
                "expression": "({w: innerWidth, h: innerHeight, dpr: devicePixelRatio})",
                "returnByValue": true,
            }),
            Some(session),
        ),
    )
    .await;
    if let Some(reply) = evaluated
        && let Some(value) = reply.pointer("/result/value")
        && let (Some(w), Some(h), Some(dpr)) = (
            value.get("w").and_then(Value::as_f64),
            value.get("h").and_then(Value::as_f64),
            value.get("dpr").and_then(Value::as_f64),
        )
        && w > 0.0
        && h > 0.0
    {
        return Some((w.round(), h.round(), if dpr > 0.0 { dpr } else { 1.0 }));
    }
    let metrics = step(
        "Page.getLayoutMetrics",
        view.cdp("Page.getLayoutMetrics", json!({}), Some(session)),
    )
    .await?;
    let viewport = metrics
        .get("cssVisualViewport")
        .or_else(|| metrics.get("cssLayoutViewport"))?;
    let w = viewport.get("clientWidth").and_then(Value::as_f64)?;
    let h = viewport.get("clientHeight").and_then(Value::as_f64)?;
    (w > 0.0 && h > 0.0).then(|| (w.round(), h.round(), 1.0))
}
