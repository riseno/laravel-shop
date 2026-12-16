//! The shop's own events. Each is written to the shop's outbox in the transaction that made the
//! change, then dispatched as a Laravel event by the `shop:outbox` tick or `shop:sweep`, on
//! whichever server gets to it first, so a `#[listener]` hears it and `#[listener(queued)]` hands
//! it to the queue. A crash after the commit still delivers it, and may deliver it twice: give its
//! `id` to laravel-orders' `Inbox::once`. An order's own events, such as `OrderPaid` and
//! `OrderRefunded`, are laravel-orders'.

pub(crate) mod outbox;

use laravel::event::Event;
use laravel::queue::Queueable;
use laravel_currency::Money;
use serde::{Deserialize, Serialize};

/// A payment came after its order expired or was cancelled, so the order stayed as it was. With
/// `SHOP_LATE_PAYMENTS=refund`, the default, it went back to the customer through the gateway,
/// as `refund_id` says; with `keep`, the app decides: ship the order another way, or refund it in
/// the gateway's dashboard. A second payment of an order another payment paid goes back either
/// way, as keeping it would charge the customer twice.
///
/// ```no_run
/// use laravel::event::{Event, listener};
/// use laravel_shop::OrderPaidLate;
///
/// #[listener]
/// async fn tell_support(event: Event<OrderPaidLate>) -> laravel::Result<()> {
///     if event.refund_id.is_none() {
///         tracing::warn!(order = event.order_id, "kept a late payment of {}", event.amount);
///     }
///     Ok(())
/// }
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Event, Queueable)]
#[non_exhaustive]
pub struct OrderPaidLate {
    /// The event's id, a ULID, the same on every delivery: hand it to laravel-orders'
    /// `Inbox::once` to act once.
    pub id: String,
    pub order_id: i64,
    /// The order's organization, `0` without the `organization` feature.
    pub organization_id: i64,
    /// The [`ShopPayment`](crate::ShopPayment) that was paid late.
    pub payment_id: i64,
    /// What the customer paid, tax included.
    pub amount: Money,
    /// The [`ShopRefund`](crate::ShopRefund) that sends it back, or `None` when it's kept.
    pub refund_id: Option<i64>,
}

/// A refund the gateway took didn't reach the customer, such as to a closed card, as `reason`
/// says: the money is still the shop's, so pay the customer back another way.
///
/// ```no_run
/// use laravel::event::{Event, listener};
/// use laravel_orders::Inbox;
/// use laravel_shop::RefundFailed;
///
/// #[listener]
/// async fn tell_support(event: Event<RefundFailed>) -> laravel::Result<()> {
///     Inbox::once("support", &event.id, async || {
///         tracing::error!(order = event.order_id, "a refund failed: {}", event.reason);
///         Ok(())
///     })
///     .await?;
///     Ok(())
/// }
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Event, Queueable)]
#[non_exhaustive]
pub struct RefundFailed {
    /// The event's id, a ULID, the same on every delivery: hand it to laravel-orders'
    /// `Inbox::once` to act once.
    pub id: String,
    pub order_id: i64,
    /// The order's organization, `0` without the `organization` feature.
    pub organization_id: i64,
    /// The [`ShopRefund`](crate::ShopRefund) that failed.
    pub refund_id: i64,
    pub reason: String,
}
