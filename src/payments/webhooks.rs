//! Gateways' webhooks: stored once under their gateway and event id, then handled under a lease.

use std::future::Future;
use std::pin::Pin;

use laravel::db::{self, col, values};
use laravel::time::Timestamp;

use super::{LEASE, PaymentEvent, backoff, settle};
use crate::models::clock;

const WEBHOOKS: &str = "shop_webhooks";

/// A gateway's webhook, verified and read: its event id, stored once for its gateway, and the
/// payment event, or `None` for one the shop doesn't handle.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Webhook {
    /// The gateway's id for the event, such as Stripe's `evt_..`.
    pub(crate) id: String,
    pub(crate) gateway: String,
    /// The gateway's name for the event, such as `checkout.session.completed`.
    pub(crate) kind: String,
    pub(crate) event: Option<PaymentEvent>,
}

/// What [`receive`] did with a webhook.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Received {
    /// Stored and handled.
    Handled,
    /// Seen before, so nothing was done.
    Duplicate,
    /// Stored, but handling it failed: `shop:sweep` tries again.
    Deferred(String),
    /// Not an event the shop handles.
    Ignored,
}

/// Store the webhook under its gateway and event id, once, then handle it. A repeat does
/// nothing; one whose handling fails is kept for `shop:sweep`, so the gateway may be told it
/// arrived. Fails only when the database can't be written, so the gateway sends it again.
pub(crate) async fn receive(webhook: Webhook) -> laravel::Result<Received> {
    let Some(event) = &webhook.event else {
        return Ok(Received::Ignored);
    };
    let stored = db::table(WEBHOOKS)
        .insert_or_ignore(values! {
            gateway: &webhook.gateway,
            event_id: &webhook.id,
            "type": &webhook.kind,
            payload: serde_json::to_string(event)?,
            created_at: clock::now()?,
        })
        .await?;
    if stored == 0 {
        return Ok(Received::Duplicate);
    }
    Ok(match handle(&webhook.gateway, &webhook.id).await? {
        None => Received::Duplicate,
        Some(Ok(())) => Received::Handled,
        Some(Err(error)) => Received::Deferred(error),
    })
}

/// Handle a stored webhook under a lease: `None` when another server has it or it's handled.
pub(crate) async fn handle(
    gateway: &str,
    event_id: &str,
) -> laravel::Result<Option<Result<(), String>>> {
    let row = db::table(WEBHOOKS).filter(col("gateway").eq(gateway) & col("event_id").eq(event_id));
    let claimed = row
        .clone()
        .filter(col("processed_at").is_null())
        .filter(col("locked_until").is_null() | col("locked_until").le(clock::now()?))
        .update(values! { locked_until: clock::later(LEASE)?, attempts: col("attempts") + 1 })
        .await?;
    if claimed == 0 {
        return Ok(None);
    }
    let (payload, attempts): (String, i64) = row
        .clone()
        .select(["payload", "attempts"])
        .first()
        .await?
        .ok_or_else(|| laravel::Error::msg(format!("webhook `{event_id}` disappeared")))?;
    let outcome = match serde_json::from_str::<PaymentEvent>(&payload) {
        Ok(event) => process(event).await,
        Err(error) => Err(error.into()),
    };
    match outcome {
        Ok(()) => {
            row.update(values! { processed_at: clock::now()?, locked_until: None::<Timestamp>, last_error: None::<String> })
                .await?;
            Ok(Some(Ok(())))
        }
        Err(error) => {
            tracing::warn!(webhook = event_id, gateway, %error, "A payment webhook couldn't be handled yet");
            row.update(values! { locked_until: clock::later(backoff(attempts))?, last_error: error.to_string() })
                .await?;
            Ok(Some(Err(error.to_string())))
        }
    }
}

/// The webhooks to handle again, by gateway and event id, oldest first: those that failed, and
/// those whose receiver went down before it took them. One just stored is its receiver's.
pub(crate) async fn due_webhooks(limit: u64) -> laravel::Result<Vec<(String, String)>> {
    db::table(WEBHOOKS)
        .select(["gateway", "event_id"])
        .filter(col("processed_at").is_null())
        .filter(col("locked_until").is_null() | col("locked_until").le(clock::now()?))
        .filter(col("attempts").gt(0) | col("created_at").le(clock::later(-LEASE)?))
        .order_by("created_at")
        .limit(limit)
        .get()
        .await
}

/// Do what the event says. Boxed, as a debug build keeps stack room for every future a future
/// awaits, and settling a late payment awaits a refund.
fn process(event: PaymentEvent) -> Pin<Box<dyn Future<Output = laravel::Result<()>> + Send>> {
    Box::pin(settle::process(event))
}
