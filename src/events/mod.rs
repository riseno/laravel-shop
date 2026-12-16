//! The shop's own events. Each is written to the shop's outbox in the transaction that made the
//! change, then dispatched as a Laravel event by the `shop:outbox` tick or `shop:sweep`, on
//! whichever server gets to it first, with its order's organization current, so a `#[listener]`
//! hears it in that organization, and `#[listener(queued)]` hands it to the queue, whose worker
//! has none: there, `event.order()` reads the order in its organization. A crash after the
//! commit still delivers it, and may deliver it twice: give its `id` to laravel-orders'
//! `Inbox::once`. An order's own events, such as `OrderPaid` and `OrderRefunded`, are
//! laravel-orders'.

pub(crate) mod outbox;

use laravel::event::Event;
use laravel::model::Relation;
use laravel::queue::Queueable;
use laravel_currency::Money;
use laravel_orders::{Order, OrderLine};
use serde::{Deserialize, Serialize};

use crate::integrations::organization::in_organization;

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

/// A refund didn't reach the customer, as `reason` says: the gateway refused it for good, as
/// Stripe does a refund of a disputed charge, or took it and failed it later, such as to a closed
/// card. The money is still the shop's, so pay the customer back another way, or refund the order
/// again.
///
/// The refund is [`Failed`](crate::ShopRefundStatus::Failed) and no longer counts: its amount
/// comes off what's been refunded of the payment, and its order refund off the order's refunded
/// total and status, so the order can be refunded again for it. A late payment's refund comes off
/// the payment alone, as the order wasn't paid by it. With the `invoices` feature, a refund that
/// had its credit note gets a paid re-billing invoice of what the note credited, whose source is
/// `shop_refunds_failed` and the refund's id; with `rewards`, the points it took back are given
/// back. Each once, however often the event comes.
///
/// ```no_run
/// use laravel::event::{Event, listener};
/// use laravel_orders::Inbox;
/// use laravel_shop::RefundFailed;
///
/// #[listener]
/// async fn tell_support(event: Event<RefundFailed>) -> laravel::Result<()> {
///     Inbox::once("support", &event.id, async || {
///         let order = event.order().await?;
///         tracing::error!(order = order.number, "a refund failed: {}", event.reason);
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

/// A refund's money went: the gateway took it. Crate-internal, for the credit note, which waits
/// for it.
#[derive(Debug, Clone, Serialize, Deserialize, Event)]
pub(crate) struct RefundSent {
    pub(crate) id: String,
    pub(crate) order_id: i64,
    pub(crate) organization_id: i64,
    pub(crate) refund_id: i64,
}

impl OrderPaidLate {
    /// The order, with its lines, read in its organization.
    ///
    /// ```no_run
    /// # async fn example(event: laravel_shop::OrderPaidLate) -> laravel::Result<()> {
    /// let order = event.order().await?;
    /// println!("{} was paid late", order.number);
    /// # Ok(()) }
    /// ```
    ///
    /// # Errors
    ///
    /// laravel-orders' `NotFound` when the order or its organization is gone, and when the
    /// database can't be read.
    pub async fn order(&self) -> laravel::Result<Order> {
        order(self.order_id, self.organization_id).await
    }
}

impl RefundFailed {
    /// The order, with its lines, read in its organization.
    ///
    /// ```no_run
    /// # async fn example(event: laravel_shop::RefundFailed) -> laravel::Result<()> {
    /// let order = event.order().await?;
    /// println!("{} can be refunded again", order.number);
    /// # Ok(()) }
    /// ```
    ///
    /// # Errors
    ///
    /// laravel-orders' `NotFound` when the order or its organization is gone, and when the
    /// database can't be read.
    pub async fn order(&self) -> laravel::Result<Order> {
        order(self.order_id, self.organization_id).await
    }
}

/// Order `id` with its lines, as laravel-orders' events read theirs.
pub(crate) async fn order(id: i64, organization_id: i64) -> laravel::Result<Order> {
    let read = in_organization(organization_id, || async {
        let row = Order::id.eq(id) & Order::organization_id.eq(organization_id);
        let Some(mut order) = Order::query().filter(row).first().await? else {
            return Ok(None);
        };
        order
            .load(Order::lines.query(|lines| {
                lines
                    .filter(OrderLine::organization_id.eq(organization_id))
                    .order_by(OrderLine::id.asc())
            }))
            .await?;
        Ok(Some(order))
    });
    read.await?
        .flatten()
        .ok_or_else(|| laravel_orders::Error::NotFound.into())
}
