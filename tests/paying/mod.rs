//! Paying and refunding orders as steps 2 and 3 will, by hand, so the invoice and rewards
//! listeners hear what they'd hear from the shop: laravel-orders' events, and the shop's payment
//! and refund rows beside them. Step 5 rewrites these tests through `Shop::checkout` and
//! `Shop::refund` and deletes this.

#![allow(dead_code, reason = "each test file uses some of these")]

use laravel::db::{self, col, values};
use laravel::model::create;
use laravel::time::Timestamp;
use laravel_orders::prelude::{NewOrder, Order, OrderRefund, Payment};
use laravel_orders::{OrderEvent, Outbox};
use laravel_shop::prelude::*;
use serde::de::DeserializeOwned;

use crate::common::usd;

/// The order placed and paid, with `tax` on top, as the shop settles a payment: its payment
/// recorded paid with what the gateway took, then the order marked paid with that less the tax.
pub async fn paid(order: NewOrder, tax: &str) -> laravel::Result<Order> {
    let mut order = Order::place(order).await?;
    let tax = usd(tax);
    create!(ShopPayment {
        order_id: order.id,
        gateway: "fake",
        session_id: Some(session(&order)),
        attempt: 1,
        status: ShopPaymentStatus::Paid,
        email: order.email.clone(),
        total: order.total.add(tax)?,
        tax: tax,
        refunded: usd("0"),
        tax_refunded: usd("0"),
        expires_at: Timestamp::now(),
        paid_at: Some(Timestamp::now()),
    })
    .await?;
    let payment = Payment::new("fake", session(&order), order.total);
    order.mark_paid(payment).await?;
    Ok(order)
}

/// The id of the order's gateway session.
pub fn session(order: &Order) -> String {
    format!("cs_test_{}", order.id)
}

/// The refund recorded as the shop refunds: what the gateway gave back is the refund's amount
/// with `tax` on top.
pub async fn refunded(refund: &OrderRefund, tax: &str) -> laravel::Result<ShopRefund> {
    let payment = ShopPayment::query()
        .filter(
            ShopPayment::order_id.eq(refund.order_id)
                & ShopPayment::organization_id.eq(refund.organization_id),
        )
        .first()
        .await?
        .expect("the order's shop payment");
    let tax = usd(tax);
    create!(ShopRefund {
        order_id: refund.order_id,
        shop_payment_id: payment.id,
        order_refund_id: Some(refund.id),
        kind: ShopRefundKind::Refund,
        amount: refund.amount.add(tax)?,
        tax: tax,
        attempts: 0,
    })
    .await
}

/// Each `E` in laravel-orders' outbox, in the order they happened.
pub async fn recorded<E: OrderEvent + DeserializeOwned>() -> laravel::Result<Vec<E>> {
    let payloads: Vec<String> = db::table("orders_outbox")
        .filter(col("name").eq(E::NAME))
        .order_by("id")
        .pluck("payload")
        .await?;
    payloads
        .iter()
        .map(|payload| Ok(serde_json::from_str(payload)?))
        .collect()
}

/// Every waiting event published, or the first listener's error: the outbox keeps it on the row
/// and carries on.
pub async fn delivered() -> laravel::Result<()> {
    Outbox::publish().await?;
    let errors: Vec<String> = db::table("orders_outbox")
        .filter(col("last_error").is_not_null())
        .pluck("last_error")
        .await?;
    match errors.into_iter().next() {
        Some(error) => Err(laravel::Error::msg(error)),
        None => Ok(()),
    }
}

/// Every event published again, as the outbox does when a server stops before it marks one
/// published.
pub async fn delivered_again() -> laravel::Result<()> {
    db::table("orders_outbox")
        .update(values! { published_at: None::<Timestamp>, locked_until: None::<Timestamp> })
        .await?;
    delivered().await
}
