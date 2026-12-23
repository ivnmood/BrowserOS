//! Keeps the conversation's working tab pointed at the page it last addressed.
//!
//! `tabs action="open"` and `browser.open` choose the working tab before creating one.
//! Creation sets it, a run's primitives set it in the script hook, and the granular
//! tools set it here. Without this, `snapshot`/`act`/`navigate` on an older tab would
//! leave the pointer on the last created page, and the next open would navigate the
//! wrong one.

use crate::api::mcp::dispatch::{ToolEffect, ToolEffectContext, page_id};
use browseros_mcp::ToolResult;
use futures_util::future::BoxFuture;

pub fn apply(context: ToolEffectContext<'_>) -> BoxFuture<'_, anyhow::Result<Option<ToolResult>>> {
    Box::pin(async move {
        if context.result.is_error || context.cancelled || context.call.flags.close_page {
            return Ok(None);
        }
        let Some(identity) = context.call.identity.as_ref() else {
            return Ok(None);
        };
        let Some(page) = page_id(context.call, context.result) else {
            return Ok(None);
        };
        context
            .call
            .state
            .sessions
            .ownership()
            .set_working_page(identity.ownership_key.clone(), page)
            .await;
        Ok(None)
    })
}

const _: ToolEffect = apply;
