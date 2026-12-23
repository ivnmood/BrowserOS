//! Shared creation defaults for the direct script and granular tab adapters.
//! Inherited grouping is a preference; explicit grouping remains core-validated
//! intent. Neither can widen the request's captured browser scope.

use crate::framework::ToolCtx;
use browseros_core::{
    CoreError, PageId, WindowId,
    navigation::GotoOutcome,
    pages::{NewPageOptions, PageInfo, same_page_url},
};
use serde_json::{Value, json};

/// One page opened through the host's reuse policy, or created when the policy has no tab.
pub(super) struct OpenedByPolicy {
    pub page: PageInfo,
    /// `true` when [`ToolCtx::inner_call_hook`] supplied an existing tab.
    pub reused: bool,
    /// What the navigation to the requested URL reported. `None` when the tab already
    /// showed that exact URL, so no navigation was sent.
    pub load: Option<Result<GotoOutcome, CoreError>>,
}

/// Opens `url` in a reusable tab when `reuse` is set, otherwise in a new one.
///
/// This is the single policy seam for page-opening paths. `tabs action="open"` and
/// `browser.open` pass `true`; `tabs action="new"` and `browser.pages.newPage` pass
/// `false`. An explicit new-page request still gets a page at the URL it named: when the
/// task already shows that exact URL, the host returns it instead of creating a
/// duplicate. `fresh` skips that recall and always creates.
///
/// A host lease is always released before returning, including when the page vanished
/// between selection and navigation.
pub(super) async fn open_page_by_policy(
    ctx: &ToolCtx,
    url: &str,
    options: NewPageOptions,
    reuse: bool,
    fresh: bool,
    group_id: Option<&str>,
) -> Result<OpenedByPolicy, CoreError> {
    // An explicit window is a placement request; reusing a tab elsewhere would ignore
    // it. The same applies to a new page in a named group, which `group_id` already
    // narrows through the host policy.
    if options.window_id.is_none()
        && let Some(hook) = &ctx.inner_call_hook
    {
        let leased = if reuse {
            hook.reusable_page(url, group_id).await
        } else if fresh {
            // The caller asked for a second tab at this URL, so do not recall one.
            None
        } else {
            hook.reusable_page_for_new_tab(url, group_id).await
        };
        if let Some(page_id) = leased {
            let page_id = PageId(page_id);
            let prepared: Result<Option<OpenedByPolicy>, CoreError> = async {
                let info = ctx.browser.refresh_page(page_id.clone()).await?;
                let Some(info) = info else {
                    return Ok(None);
                };
                // An exact URL match is already the page the caller asked for. Navigating
                // again would reload it and discard form state for no reason. A trailing
                // slash is not a different page: browsers drop it on readback.
                if same_page_url(&info.url, url) {
                    return Ok(Some(OpenedByPolicy {
                        page: info,
                        reused: true,
                        load: None,
                    }));
                }
                // A new-tab request must never turn into a navigation of a page the caller
                // asked to keep. The tab moved between selection and refresh, so create
                // the tab that was requested instead.
                if !reuse {
                    return Ok(None);
                }
                let nav = ctx.browser.nav(page_id.clone()).await?;
                let load = nav.goto(url).await;
                let page = ctx
                    .browser
                    .refresh_page(page_id.clone())
                    .await?
                    .unwrap_or(info);
                Ok(Some(OpenedByPolicy {
                    page,
                    reused: true,
                    load: Some(load),
                }))
            }
            .await;
            hook.finish_page_reuse(page_id.0).await;
            match prepared {
                Ok(Some(opened)) => return Ok(opened),
                // The tab closed or left this view between the host's selection and the
                // navigation. A new page is the only correct answer; the host lease is gone.
                Ok(None) => {}
                Err(CoreError::UnknownPage(_) | CoreError::UnknownPageShort(_)) => {}
                // A refusal (person control, a profile that went away) must reach the caller
                // rather than turning into a new tab, which would hide what happened.
                Err(error) => return Err(error),
            }
        }
    }
    let opened = ctx.browser.open_page(url, options).await?;
    Ok(OpenedByPolicy {
        page: opened.page,
        reused: false,
        load: opened.load,
    })
}

pub(super) async fn tab_group_for_creation(
    ctx: &ToolCtx,
    explicit_group: Option<String>,
    requested_window: Option<WindowId>,
) -> Result<Option<String>, CoreError> {
    // Preserve explicit conflicts for core to reject, and preserve legacy
    // unbound grouping without adding a native lookup to that path.
    if explicit_group.is_some() {
        return Ok(explicit_group);
    }
    let Some(group) = ctx.defaults.default_tab_group_id.as_ref() else {
        return Ok(None);
    };
    let Some(scope) = ctx.browser.scope()? else {
        return Ok(Some(group.clone()));
    };
    let Some(destination) = requested_window.or(scope.placement_window) else {
        return Ok(None);
    };

    // The default group can move after capture, and an explicit destination can
    // differ from working placement. Consult its actual eligible native window
    // through the same captured view. If it does not match, leave grouping to
    // the host's destination-specific effect instead of restricting placement.
    // Core still revalidates a retained group immediately before creation.
    let result = ctx
        .browser
        .cdp("Browser.getTabGroups", json!({}), None)
        .await?;
    let compatible = result
        .get("groups")
        .and_then(Value::as_array)
        .is_some_and(|groups| {
            groups.iter().any(|candidate| {
                candidate.get("groupId").and_then(Value::as_str) == Some(group.as_str())
                    && candidate.get("windowId").and_then(Value::as_i64) == Some(destination.0)
            })
        });
    Ok(compatible.then(|| group.clone()))
}
