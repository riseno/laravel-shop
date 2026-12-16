//! Settling payment events: a paid session pays its order, or is late; an expired one closes;
//! a refund made in the dashboard or failed since is recorded.

use laravel::db::Transaction;
use laravel::model::{create, update};
use laravel_currency::Money;
use laravel_orders::{OrderError, Payment};

use super::PaymentEvent;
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
            as_organization(
                organization_id,
                paid(payment, session_id, payment_id, total, tax),
            )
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
            as_organization(payment.organization_id, async {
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
            as_organization(organization_id, dashboard_refund(payment, refunded)).await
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
            as_organization(organization_id, failed(refund, reason)).await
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

/// Runs `work` as organization `id`. One that's gone has nothing left to settle.
async fn as_organization(
    id: i64,
    work: impl Future<Output = laravel::Result<()>>,
) -> laravel::Result<()> {
    if in_organization(id, || work).await?.is_none() {
        tracing::warn!(
            organization = id,
            "A payment event's organization is gone, so it was ignored"
        );
    }
    Ok(())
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
        let late = match order
            .mark_paid(Payment::new(&payment.gateway, &session_id, before_tax))
            .await
        {
            Ok(recorded) if recorded.applied => None,
            Ok(_) => Some(ShopConfig::current().late_payments == LatePayments::Refund),
            // Refunded in full, as a late payment, whatever `SHOP_LATE_PAYMENTS` says (open
            // item 6).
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
/// `OrderPaidLate` after the commit.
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
    let event = OrderPaidLate {
        order_id: payment.order_id,
        organization_id: payment.organization_id,
        payment_id: payment.id,
        amount: payment.total,
        refund_id,
    };
    tx.after_commit(move || async move {
        if let Err(error) = laravel::event::dispatch(event).await {
            tracing::error!(%error, "OrderPaidLate couldn't be dispatched");
        }
        Ok(())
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

/// A refund the gateway failed after taking it: `Failed`, once, and `RefundFailed`. The order's
/// refund stays, as the money is owed.
async fn failed(refund: ShopRefund, reason: String) -> laravel::Result<()> {
    let row = ShopRefund::id.eq(refund.id)
        & ShopRefund::organization_id.eq(refund.organization_id)
        & ShopRefund::status.ne(ShopRefundStatus::Failed);
    let changed = update!(ShopRefund::query().filter(row) {
        status: ShopRefundStatus::Failed,
        last_error: &reason,
    })
    .await?;
    if changed > 0 {
        laravel::event::dispatch(RefundFailed {
            order_id: refund.order_id,
            organization_id: refund.organization_id,
            refund_id: refund.id,
            reason,
        })
        .await?;
    }
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests {
    use laravel::db::{self, col, values};
    use laravel::testing::prelude::*;
    use laravel::time::Timestamp;
    use laravel_orders::prelude::*;

    use super::*;
    use crate::common::{cluster, cluster_with_env, usd};
    use crate::payments::webhooks::{Received, Webhook, receive};
    use crate::payments::{CheckoutRequest, GatewaySession, gateway};
    use crate::{Shop, ShopCheckout};

    /// Two shirts at 19.00, as the current organization.
    pub(crate) async fn place() -> Order {
        Order::place(
            NewOrder::new()
                .customer(42)
                .email("ada@example.com")
                .line(NewLine::new("Shirt", usd("19.00")).quantity(2)),
        )
        .await
        .unwrap()
    }

    /// The order's first session at the fake gateway, opened as checkout opens it: the same one
    /// every time.
    pub(crate) async fn session(order: &Order) -> GatewaySession {
        let base = laravel::config().app.url.trim_end_matches('/').to_owned();
        let request = CheckoutRequest {
            order: order.clone(),
            lines: order.lines.iter().cloned().collect(),
            attempt: 1,
            success_url: format!("{base}/shop/checkout/success?session_id={{CHECKOUT_SESSION_ID}}"),
            cancel_url: format!("{base}/shop/checkout/cancel?order={}", order.id),
            idempotency_key: format!("shop-order-{}-checkout-1", order.id),
            expires_at: order.expires_at.unwrap_or(order.created_at),
            email: order.email.clone(),
        };
        gateway()
            .await
            .unwrap()
            .create_checkout(&request)
            .await
            .unwrap()
    }

    /// The order's checkout: its session, and the shop's row for it.
    pub(crate) async fn open(order: Order) -> ShopCheckout {
        let session = session(&order).await;
        let zero = Money::zero(order.currency).unwrap();
        let payment = create!(ShopPayment {
            organization_id: order.organization_id,
            order_id: order.id,
            gateway: "fake",
            session_id: Some(session.id.clone()),
            url: Some(session.url.clone()),
            attempt: 1,
            email: order.email.clone(),
            total: zero,
            tax: zero,
            refunded: zero,
            tax_refunded: zero,
            expires_at: order.expires_at.unwrap_or(order.created_at),
        })
        .await
        .unwrap();
        ShopCheckout {
            order,
            payment,
            url: session.url,
        }
    }

    pub(crate) async fn checkout() -> ShopCheckout {
        open(place().await).await
    }

    pub(crate) fn session_id(checkout: &ShopCheckout) -> String {
        checkout.payment.session_id.clone().unwrap()
    }

    /// The gateway's word that `checkout` was paid `total`, `tax` of it tax.
    pub(crate) fn paid_event(checkout: &ShopCheckout, total: &str, tax: &str) -> PaymentEvent {
        PaymentEvent::Paid {
            session_id: session_id(checkout),
            payment_id: Some(format!("pi_fake_{}", session_id(checkout))),
            order_id: None,
            attempt: None,
            total: usd(total),
            tax: usd(tax),
        }
    }

    pub(crate) fn refunded_event(checkout: &ShopCheckout, refunded: &str) -> PaymentEvent {
        PaymentEvent::Refunded {
            payment_id: format!("pi_fake_{}", session_id(checkout)),
            refunded: usd(refunded),
        }
    }

    pub(crate) async fn row(checkout: &ShopCheckout) -> ShopPayment {
        ShopPayment::for_order(&checkout.order)
            .await
            .unwrap()
            .unwrap()
    }

    /// The order's shop refunds, oldest first.
    pub(crate) async fn refunds(order: &Order) -> Vec<ShopRefund> {
        ShopRefund::query()
            .filter(
                ShopRefund::order_id.eq(order.id)
                    & ShopRefund::organization_id.eq(order.organization_id),
            )
            .order_by(ShopRefund::id.asc())
            .get()
            .await
            .unwrap()
    }

    pub(crate) async fn reload(order: &Order) -> Order {
        Order::find_by_number(&order.number).await.unwrap()
    }

    async fn orders_paid() -> u64 {
        db::table("orders_outbox")
            .filter(col("name").eq("OrderPaid"))
            .count()
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn pays_once_from_webhooks_and_the_success_page_on_two_servers() {
        let shop = cluster(2).await;
        let (checkout, session_id) = shop
            .on(0, async || {
                let order = place().await;
                let session = session(&order).await;
                // Paid before the shop's row has the session: the webhook waits for the sweep.
                assert!(shop.gateway.pay(&session.id).await.is_err());
                (open(order).await, session.id)
            })
            .await;
        shop.race(6, |i| {
            let (gateway, app, session_id) = (
                shop.gateway.clone(),
                shop.apps[i % 2].clone(),
                session_id.clone(),
            );
            Box::pin(async move {
                if i % 3 == 0 {
                    app.get(format!("/shop/checkout/success?session_id={session_id}"))
                        .await
                        .assert_status(303);
                } else {
                    gateway.pay(&session_id).await.unwrap();
                }
            })
        })
        .await;
        shop.on(1, async || {
            let payment = row(&checkout).await;
            assert_eq!(payment.status, ShopPaymentStatus::Paid);
            assert_eq!(payment.payment_id, Some(format!("pi_fake_{session_id}")));
            let order = reload(&checkout.order).await;
            assert_eq!(order.payment_status, PaymentStatus::Paid);
            order
                .assert_history(&[OrderAction::Placed, OrderAction::Paid])
                .await;
            assert_eq!(order.payments().await.unwrap().len(), 1);
            assert_eq!(orders_paid().await, 1);
        })
        .await;
    }

    #[tokio::test]
    async fn records_the_gateways_tax_and_pays_the_order_before_it_once() {
        let shop = cluster(1).await;
        shop.on(0, async || {
            let checkout = checkout().await;
            let event = paid_event(&checkout, "41.04", "3.04");
            let webhook = Webhook {
                id: "evt_1".into(),
                gateway: "fake".into(),
                kind: "checkout.session.completed".into(),
                event: Some(event.clone()),
            };
            assert_eq!(receive(webhook.clone()).await.unwrap(), Received::Handled);
            assert_eq!(receive(webhook).await.unwrap(), Received::Duplicate);
            // Another event for the same payment, such as the success page's.
            process(event).await.unwrap();

            let payment = row(&checkout).await;
            assert_eq!(
                (payment.status, payment.total, payment.tax),
                (ShopPaymentStatus::Paid, usd("41.04"), usd("3.04"))
            );
            assert!(payment.paid_at.is_some());
            let order = reload(&checkout.order).await;
            order
                .assert_history(&[OrderAction::Placed, OrderAction::Paid])
                .await;
            let payments = order.payments().await.unwrap();
            assert_eq!(
                payments
                    .iter()
                    .map(|payment| payment.amount)
                    .collect::<Vec<_>>(),
                [usd("38.00")]
            );
            assert_eq!(orders_paid().await, 1);
        })
        .await;
    }

    #[tokio::test]
    async fn an_event_before_its_row_is_handled_by_the_sweep() {
        let shop = cluster(1).await;
        let checkout = shop
            .on(0, async || {
                let order = place().await;
                assert!(shop.gateway.pay(&session(&order).await.id).await.is_err());
                let checkout = open(order).await;
                assert_eq!(row(&checkout).await.status, ShopPaymentStatus::Open);
                // Past its backoff.
                db::table("shop_webhooks")
                    .filter(col("gateway").eq("fake"))
                    .update(values! { locked_until: None::<Timestamp> })
                    .await
                    .unwrap();
                checkout
            })
            .await;
        shop.apps[0].command("shop:sweep").await.assert_successful();
        shop.on(0, async || {
            assert_eq!(row(&checkout).await.status, ShopPaymentStatus::Paid)
        })
        .await;
    }

    #[tokio::test]
    async fn refunds_a_late_payment_once() {
        let shop = cluster(1).await;
        shop.on(0, async || {
            let events = laravel::event::fake().only::<OrderPaidLate>();
            let checkout = checkout().await;
            checkout.order.expire_now().await.unwrap();
            shop.gateway.pay(&session_id(&checkout)).await.unwrap();

            let payment = row(&checkout).await;
            assert_eq!(
                (payment.status, payment.refunded),
                (ShopPaymentStatus::Late, usd("38.00"))
            );
            let recorded = refunds(&checkout.order).await;
            let [refund] = recorded.as_slice() else {
                panic!("one refund, not {recorded:?}")
            };
            assert_eq!(
                (
                    refund.kind,
                    refund.status,
                    refund.amount,
                    refund.order_refund_id
                ),
                (
                    ShopRefundKind::Late,
                    ShopRefundStatus::Refunded,
                    usd("38.00"),
                    None
                )
            );
            let sent = shop.gateway.refunds();
            assert_eq!(sent.len(), 1);
            assert_eq!(
                (sent[0].amount, sent[0].idempotency_key.clone()),
                (usd("38.00"), format!("shop-refund-{}", refund.id))
            );
            let late = events.dispatched::<OrderPaidLate>();
            assert_eq!(late.len(), 1);
            assert_eq!(
                (late[0].amount, late[0].refund_id),
                (usd("38.00"), Some(refund.id))
            );
            reload(&checkout.order)
                .await
                .assert_history(&[OrderAction::Placed, OrderAction::LatePayment])
                .await;

            // The refund's own charge.refunded, and the payment again, add nothing.
            process(refunded_event(&checkout, "38.00")).await.unwrap();
            shop.gateway.pay(&session_id(&checkout)).await.unwrap();
            assert_eq!(refunds(&checkout.order).await.len(), 1);
            assert_eq!(shop.gateway.refunds().len(), 1);
            events.assert_dispatched_times::<OrderPaidLate>(1);
        })
        .await;
    }

    #[tokio::test]
    async fn keeps_a_late_payment_but_refunds_a_wrong_amount_in_full() {
        let shop = cluster_with_env(1, &[("SHOP_LATE_PAYMENTS", "keep")]).await;
        shop.on(0, async || {
            let events = laravel::event::fake().only::<OrderPaidLate>();
            let late = checkout().await;
            late.order.expire_now().await.unwrap();
            shop.gateway.pay(&session_id(&late)).await.unwrap();
            assert_eq!(row(&late).await.status, ShopPaymentStatus::Late);
            assert!(refunds(&late.order).await.is_empty());

            let wrong = checkout().await;
            process(paid_event(&wrong, "30.00", "0.00")).await.unwrap();
            let payment = row(&wrong).await;
            assert_eq!(
                (payment.status, payment.refunded),
                (ShopPaymentStatus::Late, usd("30.00"))
            );
            let refunds = refunds(&wrong.order).await;
            let [refund] = refunds.as_slice() else {
                panic!("one refund, not {refunds:?}")
            };
            assert_eq!(
                (refund.kind, refund.status, refund.amount),
                (
                    ShopRefundKind::Late,
                    ShopRefundStatus::Refunded,
                    usd("30.00")
                )
            );
            assert_eq!(shop.gateway.refunds().len(), 1);
            assert_eq!(
                reload(&wrong.order).await.payment_status,
                PaymentStatus::Pending
            );

            let late = events.dispatched::<OrderPaidLate>();
            assert_eq!(
                late.iter().map(|event| event.refund_id).collect::<Vec<_>>(),
                [None, Some(refund.id)]
            );
        })
        .await;
    }

    #[tokio::test]
    async fn expires_an_open_session_only() {
        let shop = cluster(1).await;
        shop.on(0, async || {
            let expired = |checkout: &ShopCheckout| PaymentEvent::Expired {
                session_id: session_id(checkout),
                order_id: None,
                attempt: None,
            };
            let open = checkout().await;
            process(expired(&open)).await.unwrap();
            assert_eq!(row(&open).await.status, ShopPaymentStatus::Expired);
            assert_eq!(
                reload(&open.order).await.payment_status,
                PaymentStatus::Pending
            );

            let paid = checkout().await;
            shop.gateway.pay(&session_id(&paid)).await.unwrap();
            process(expired(&paid)).await.unwrap();
            assert_eq!(row(&paid).await.status, ShopPaymentStatus::Paid);
        })
        .await;
    }

    #[tokio::test]
    async fn records_a_dashboard_refund_once_and_the_shops_own_not_at_all() {
        let shop = cluster(1).await;
        shop.on(0, async || {
            let checkout = checkout().await;
            process(paid_event(&checkout, "41.04", "3.04"))
                .await
                .unwrap();
            process(refunded_event(&checkout, "10.26")).await.unwrap();
            process(refunded_event(&checkout, "10.26")).await.unwrap();

            let recorded = refunds(&checkout.order).await;
            let [dashboard] = recorded.as_slice() else {
                panic!("one refund, not {recorded:?}")
            };
            assert_eq!(
                (
                    dashboard.kind,
                    dashboard.status,
                    dashboard.amount,
                    dashboard.tax
                ),
                (
                    ShopRefundKind::Dashboard,
                    ShopRefundStatus::Refunded,
                    usd("10.26"),
                    usd("0.76")
                )
            );
            assert!(dashboard.order_refund_id.is_some());
            let mut order = reload(&checkout.order).await;
            let on_order = order.refunds().await.unwrap();
            assert_eq!(
                on_order
                    .iter()
                    .map(|refund| refund.amount)
                    .collect::<Vec<_>>(),
                [usd("9.50")]
            );

            let refund = Shop::refund(&mut order).amount(usd("5.13")).await.unwrap();
            assert_eq!((refund.amount, refund.tax), (usd("5.13"), usd("0.38")));
            process(refunded_event(&checkout, "15.39")).await.unwrap();
            assert_eq!(refunds(&checkout.order).await.len(), 2);
            let payment = row(&checkout).await;
            assert_eq!(
                (payment.refunded, payment.tax_refunded),
                (usd("15.39"), usd("1.14"))
            );
            let on_order = order.refunds().await.unwrap();
            assert_eq!(
                on_order
                    .iter()
                    .map(|refund| refund.amount)
                    .collect::<Vec<_>>(),
                [usd("9.50"), usd("4.75")]
            );
        })
        .await;
    }

    #[tokio::test]
    async fn fails_a_refund_once_and_keeps_the_orders() {
        let shop = cluster(1).await;
        shop.on(0, async || {
            let events = laravel::event::fake().only::<RefundFailed>();
            let checkout = checkout().await;
            shop.gateway.pay(&session_id(&checkout)).await.unwrap();
            let mut order = reload(&checkout.order).await;
            let refund = Shop::refund(&mut order).all().await.unwrap();
            assert_eq!(
                (refund.status, refund.gateway_refund_id.as_deref()),
                (ShopRefundStatus::Refunded, Some("re_fake_1"))
            );

            for _ in 0..2 {
                let failed = PaymentEvent::RefundFailed {
                    refund_id: "re_fake_1".into(),
                    reason: "declined".into(),
                };
                process(failed).await.unwrap();
            }
            let refunds = refunds(&order).await;
            assert_eq!(
                (refunds[0].status, refunds[0].last_error.as_deref()),
                (ShopRefundStatus::Failed, Some("declined"))
            );
            let failed = events.dispatched::<RefundFailed>();
            assert_eq!(failed.len(), 1);
            assert_eq!(
                (failed[0].refund_id, failed[0].reason.as_str()),
                (refund.id, "declined")
            );
            assert_eq!(order.refunds().await.unwrap().len(), 1);
        })
        .await;
    }

    #[cfg(feature = "organization")]
    #[tokio::test]
    async fn settles_a_webhook_in_its_payments_organization() {
        use laravel_organization::Organization;

        let shop = cluster(1).await;
        shop.on(0, async || {
            let acme = create!(Organization {
                name: "Acme",
                owner_id: 1
            })
            .await
            .unwrap();
            let checkout = acme
                .execute(|| async { Ok(checkout().await) })
                .await
                .unwrap();
            assert_eq!(checkout.payment.organization_id, acme.id);
            // As the webhook comes, in no organization.
            shop.gateway.pay(&session_id(&checkout)).await.unwrap();
            acme.execute(|| async {
                assert_eq!(row(&checkout).await.status, ShopPaymentStatus::Paid);
                reload(&checkout.order)
                    .await
                    .assert_history(&[OrderAction::Placed, OrderAction::Paid])
                    .await;
                Ok(())
            })
            .await
            .unwrap();
        })
        .await;
    }
}
