//! Settling payment events: a paid session pays its order, or is late; an expired one closes;
//! a refund made in the dashboard or failed since is recorded.

use std::pin::Pin;

use laravel::db::Transaction;
use laravel::model::{create, update};
use laravel::time::Timestamp;
use laravel_currency::Money;
use laravel_orders::{
    FulfilmentStatus, Order, OrderError, OrderLine, OrderRefund, OrderRefundLine, Payment,
    PaymentStatus,
};

use super::PaymentEvent;
use crate::events::outbox;
use crate::integrations::organization::{in_organization, unscoped};
use crate::models::refunding::{
    add_refunded, lock_payment, send_after_commit, tax_share, transaction,
};
use crate::{
    Error, LatePayments, OrderPaidLate, RefundFailed, ShopConfig, ShopPayment, ShopPaymentStatus,
    ShopRefund, ShopRefundKind, ShopRefundStatus,
};

/// Do what the event says, once however often it comes. An event that comes before its row is
/// an `Err`, so it comes again.
pub(crate) async fn process(event: PaymentEvent) -> laravel::Result<()> {
    match event {
        PaymentEvent::Paid {
            session_id,
            payment_id,
            order_id,
            attempt,
            total,
            tax,
        } => {
            let payment = session(&session_id, order_id, attempt).await?;
            let organization_id = payment.organization_id;
            as_organization(organization_id, || {
                paid(payment, session_id, payment_id, total, tax)
            })
            .await
        }
        PaymentEvent::Expired {
            session_id,
            order_id,
            attempt,
        } => {
            let payment = session(&session_id, order_id, attempt).await?;
            let row = ShopPayment::id.eq(payment.id)
                & ShopPayment::organization_id.eq(payment.organization_id)
                & ShopPayment::status.eq(ShopPaymentStatus::Open);
            as_organization(payment.organization_id, || async {
                update!(ShopPayment::query().filter(row) { status: ShopPaymentStatus::Expired })
                    .await?;
                Ok(())
            })
            .await
        }
        PaymentEvent::Refunded {
            payment_id,
            refunded,
        } => {
            let payment = unscoped(ShopPayment::first_where(
                ShopPayment::payment_id.eq(payment_id.as_str()),
            ))
            .await?
            .ok_or_else(|| {
                laravel::Error::msg(format!(
                    "no shop payment has gateway payment `{payment_id}` yet"
                ))
            })?;
            let organization_id = payment.organization_id;
            as_organization(organization_id, || dashboard_refund(payment, refunded)).await
        }
        PaymentEvent::RefundFailed { refund_id, reason } => {
            let refund = unscoped(ShopRefund::first_where(
                ShopRefund::gateway_refund_id.eq(refund_id.as_str()),
            ))
            .await?
            .ok_or_else(|| {
                laravel::Error::msg(format!(
                    "no shop refund has gateway refund `{refund_id}` yet"
                ))
            })?;
            let organization_id = refund.organization_id;
            as_organization(organization_id, || failed(refund, reason)).await
        }
    }
}

/// The payment of a session: by its id, or by the order and attempt its metadata names when a
/// crash kept the id from being written.
async fn session(
    session_id: &str,
    order_id: Option<i64>,
    attempt: Option<i64>,
) -> laravel::Result<ShopPayment> {
    if let Some(payment) = ShopPayment::find_session(session_id).await? {
        return Ok(payment);
    }
    if let (Some(order_id), Some(attempt)) = (order_id, attempt) {
        let unwritten = ShopPayment::order_id.eq(order_id)
            & ShopPayment::attempt.eq(attempt)
            & ShopPayment::session_id.is_null();
        if let Some(payment) = unscoped(ShopPayment::first_where(unwritten)).await? {
            return Ok(payment);
        }
    }
    Err(laravel::Error::msg(format!(
        "no shop payment has checkout session `{session_id}` yet"
    )))
}

/// Runs `work` as organization `id`. One that's gone has nothing left to settle. Built and boxed
/// here, as a debug build would keep each arm's future on the stack of the `match` in `process`.
fn as_organization<F>(
    id: i64,
    work: impl FnOnce() -> F,
) -> Pin<Box<impl Future<Output = laravel::Result<()>>>>
where
    F: Future<Output = laravel::Result<()>>,
{
    Box::pin(async move {
        if in_organization(id, work).await?.is_none() {
            tracing::warn!(
                organization = id,
                "A payment event's organization is gone, so it was ignored"
            );
        }
        Ok(())
    })
}

/// Records what the gateway took, and pays the order with it, before tax; or, when the order
/// can't take it, makes it late.
async fn paid(
    found: ShopPayment,
    session_id: String,
    payment_id: Option<String>,
    total: Money,
    tax: Money,
) -> laravel::Result<()> {
    transaction(async move |tx| {
        let (mut payment, mut order) = lock_payment(&found).await?;
        if matches!(payment.status, ShopPaymentStatus::Paid | ShopPaymentStatus::Late) {
            return Ok(());
        }
        let before_tax = total.subtract(tax).map_err(Error::from)?;
        let paid_already = order.payment_status != PaymentStatus::Pending;
        let late = match order
            .mark_paid(Payment::new(&payment.gateway, &session_id, before_tax))
            .await
        {
            Ok(recorded) if recorded.applied => None,
            // A second payment of an order another paid is refunded, whatever
            // `SHOP_LATE_PAYMENTS` says: it would charge the customer twice.
            Ok(_) => Some(
                paid_already || ShopConfig::current().late_payments == LatePayments::Refund,
            ),
            // Refunded in full, as a late payment, whatever `SHOP_LATE_PAYMENTS` says: the order
            // can't take it.
            Err(error) if error.is_amount_mismatch() => {
                tracing::error!(
                    order = order.id,
                    expected = %order.total,
                    paid = %before_tax,
                    "A payment didn't come to its order's total, so it's refunded in full"
                );
                Some(true)
            }
            Err(error) => return Err(error),
        };
        let status = if late.is_some() {
            ShopPaymentStatus::Late
        } else {
            ShopPaymentStatus::Paid
        };
        update!(ShopPayment::query().filter(
            ShopPayment::id.eq(payment.id) & ShopPayment::organization_id.eq(payment.organization_id)
        ) {
            session_id: &session_id,
            payment_id: payment_id.clone(),
            total: total,
            tax: tax,
            paid_at: laravel::now(),
            status: status,
        })
        .await?;
        (payment.total, payment.tax) = (total, tax);
        match late {
            Some(refund) => paid_late(tx, &payment, refund).await,
            None => Ok(()),
        }
    })
    .await
}

/// A payment its order couldn't take: refunded in full when `refund` says so, and
/// `OrderPaidLate` in the outbox.
async fn paid_late(
    tx: &Transaction<'_>,
    payment: &ShopPayment,
    refund: bool,
) -> laravel::Result<()> {
    let mut refund_id = None;
    if refund && payment.total.is_positive() {
        let refund = create!(ShopRefund {
            organization_id: payment.organization_id,
            order_id: payment.order_id,
            shop_payment_id: payment.id,
            kind: ShopRefundKind::Late,
            amount: payment.total,
            tax: payment.tax,
            attempts: 0,
        })
        .await?;
        add_refunded(payment, payment.total, payment.tax).await?;
        send_after_commit(tx, &refund).await?;
        refund_id = Some(refund.id);
    }
    outbox::record(&OrderPaidLate {
        id: outbox::id(),
        order_id: payment.order_id,
        organization_id: payment.organization_id,
        payment_id: payment.id,
        amount: payment.total,
        refund_id,
    })
    .await
}

/// A refund from the gateway's side, such as its dashboard: what `refunded`, the payment's
/// refunds in all, adds to what the shop has, recorded on the order with its tax share. A late
/// payment's order wasn't paid, so it adds to the payment alone.
async fn dashboard_refund(found: ShopPayment, refunded: Money) -> laravel::Result<()> {
    transaction(async move |_| {
        let (payment, mut order) = lock_payment(&found).await?;
        let amount = refunded.subtract(payment.refunded).map_err(Error::from)?;
        if !amount.is_positive() {
            return Ok(());
        }
        let tax = tax_share(&payment, amount, true).map_err(Error::from)?;
        if payment.status == ShopPaymentStatus::Late {
            return add_refunded(&payment, amount, tax).await;
        }
        // Never more than laravel-orders has left, as it refuses that.
        let before_tax = Money::min([
            amount.subtract(tax).map_err(Error::from)?,
            order.refundable()?,
        ])
        .map_err(Error::from)?;
        let mut order_refund_id = None;
        if before_tax.is_positive() {
            let recorded = order
                .refund(format!("shop_{}", laravel::str::ulid()))
                .amount(before_tax)
                .because("Refunded in the payment gateway")
                .await?;
            order_refund_id = Some(recorded.id);
        }
        create!(ShopRefund {
            organization_id: payment.organization_id,
            order_id: payment.order_id,
            shop_payment_id: payment.id,
            order_refund_id: order_refund_id,
            kind: ShopRefundKind::Dashboard,
            status: ShopRefundStatus::Refunded,
            amount: amount,
            tax: tax,
            attempts: 0,
        })
        .await?;
        add_refunded(&payment, amount, tax).await
    })
    .await
}

/// A refund the gateway refused for good, or failed after taking it: `Failed`, once, and
/// `RefundFailed` in the outbox with it. It no longer counts: it comes off what's been refunded
/// of the payment, and its order refund off the order, so the order can be refunded again.
pub(crate) async fn failed(refund: ShopRefund, reason: String) -> laravel::Result<()> {
    let found = ShopPayment::query()
        .filter(
            ShopPayment::id.eq(refund.shop_payment_id)
                & ShopPayment::organization_id.eq(refund.organization_id),
        )
        .first()
        .await?
        .ok_or_else(|| {
            laravel::Error::msg(format!("shop refund {}'s payment disappeared", refund.id))
        })?;
    transaction(async move |_| {
        let (payment, order) = lock_payment(&found).await?;
        let row = ShopRefund::id.eq(refund.id)
            & ShopRefund::organization_id.eq(refund.organization_id)
            & ShopRefund::status.ne(ShopRefundStatus::Failed);
        let changed = update!(ShopRefund::query().filter(row) {
            status: ShopRefundStatus::Failed,
            last_error: &reason,
        })
        .await?;
        if changed == 0 {
            return Ok(());
        }
        update!(ShopPayment::query().filter(
            ShopPayment::id.eq(payment.id) & ShopPayment::organization_id.eq(payment.organization_id)
        ) {
            refunded: payment.refunded.subtract(refund.amount).map_err(Error::from)?,
            tax_refunded: payment.tax_refunded.subtract(refund.tax).map_err(Error::from)?,
        })
        .await?;
        if let Some(order_refund) = refund.order_refund_id {
            take_back(&order, order_refund).await?;
        }
        outbox::record(&RefundFailed {
            id: outbox::id(),
            order_id: refund.order_id,
            organization_id: refund.organization_id,
            refund_id: refund.id,
            reason: reason.clone(),
        })
        .await
    })
    .await
}

/// Takes order refund `id` off `order`, locked and as it is now: what it refunded of the order
/// and of its lines, and the statuses it moved. laravel-orders has no way to, so the shop writes
/// them. The refund's rows and its history stay, as what was tried, and so does what it restocked,
/// as the goods came back.
async fn take_back(order: &Order, id: i64) -> laravel::Result<()> {
    let organization_id = order.organization_id;
    let Some(recorded) = OrderRefund::query()
        .filter(OrderRefund::id.eq(id) & OrderRefund::organization_id.eq(organization_id))
        .first()
        .await?
    else {
        return Ok(());
    };
    let refunded_lines = OrderRefundLine::query()
        .filter(
            OrderRefundLine::refund_id.eq(id)
                & OrderRefundLine::organization_id.eq(organization_id),
        )
        .get()
        .await?;
    for line in &refunded_lines {
        update!(OrderLine::query().filter(
            OrderLine::id.eq(line.order_line_id) & OrderLine::organization_id.eq(organization_id)
        ) {
            refunded_quantity -= line.quantity,
        })
        .await?;
    }
    let refunded = order
        .refunded
        .subtract(recorded.amount)
        .map_err(Error::from)?;
    let row = Order::id.eq(order.id) & Order::organization_id.eq(organization_id);
    update!(Order::query().filter(row.clone()) {
        refunded: refunded,
        payment_status: if refunded.is_positive() {
            PaymentStatus::PartlyRefunded
        } else {
            PaymentStatus::Paid
        },
        refunded_at: None::<Timestamp>,
    })
    .await?;
    // Refunding what was left to ship fulfilled the order, and it's left to ship again.
    if order.fulfilment_status == FulfilmentStatus::Fulfilled {
        let lines = OrderLine::query()
            .filter(
                OrderLine::order_id.eq(order.id) & OrderLine::organization_id.eq(organization_id),
            )
            .get()
            .await?;
        let to_ship =
            |line: &OrderLine| line.quantity - line.refunded_quantity - line.fulfilled_quantity;
        if lines.iter().any(|line| to_ship(line) > 0) {
            update!(Order::query().filter(row) {
                fulfilment_status: FulfilmentStatus::Partial,
                fulfilled_at: None::<Timestamp>,
            })
            .await?;
        }
    }
    Ok(())
}
