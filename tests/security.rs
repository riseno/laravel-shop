//! Attacks on the shop from the outside: forged webhooks, the success page hit to wear down the
//! gateway, return URLs, and a second payment of an order already paid.

#![cfg(feature = "stripe")]

mod common;

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use common::{checkout, from_now, payment, refunds, rows, session_id, usd};
use laravel::db::values;
use laravel::testing::prelude::*;
use laravel_shop::prelude::*;
use laravel_shop::testing::{SendsStripeWebhooks, StripeEvent};
use laravel_shop::{CheckoutRequest, GatewaySession, OrderPaidLate, sign_stripe_webhook};

#[tokio::test]
async fn refuses_every_event_when_the_webhook_secret_is_empty() {
    let shop = common::cluster_with_env(1, &[("STRIPE_WEBHOOK_SECRET", "")]).await;
    let checkout = shop.on(0, async || checkout(1).await).await;
    let body = serde_json::json!({
        "id": "evt_forged",
        "type": "checkout.session.completed",
        "data": { "object": {
            "object": "checkout.session",
            "id": session_id(&checkout),
            "status": "complete",
            "payment_intent": "pi_forged",
            "payment_status": "paid",
            "amount_total": 3800,
            "total_details": { "amount_tax": 0 },
            "currency": "usd",
            "metadata": {
                "shop_order_id": checkout.order.id.to_string(),
                "shop_attempt": "1",
            },
        }},
    })
    .to_string();
    // Signed with the empty key the app has, as anyone can.
    let now = shop.on(0, async || from_now(0).as_second()).await;
    let signature = sign_stripe_webhook(body.as_bytes(), "", now);
    (shop.apps[0].post("/shop/stripe/webhook"))
        .header("content-type", "application/json")
        .header("stripe-signature", signature)
        .body(body)
        .await
        .assert_status(500);
    shop.on(0, async || {
        assert_eq!(
            payment(&checkout.order).await.status,
            ShopPaymentStatus::Open
        )
    })
    .await;
}

/// The fake gateway, counting the sessions retrieved.
struct Counting(FakeGateway, Arc<AtomicUsize>);

#[laravel_shop::async_trait]
impl PaymentGateway for Counting {
    fn name(&self) -> &str {
        self.0.name()
    }

    async fn create_checkout(&self, request: &CheckoutRequest) -> laravel::Result<GatewaySession> {
        self.0.create_checkout(request).await
    }

    async fn retrieve_checkout(&self, session_id: &str) -> laravel::Result<Option<PaymentEvent>> {
        self.1.fetch_add(1, Ordering::Relaxed);
        self.0.retrieve_checkout(session_id).await
    }

    async fn expire_checkout(&self, session_id: &str) -> laravel::Result<()> {
        self.0.expire_checkout(session_id).await
    }

    async fn refund(
        &self,
        payment: &ShopPayment,
        amount: &Money,
        idempotency_key: &str,
    ) -> laravel::Result<String> {
        self.0.refund(payment, amount, idempotency_key).await
    }
}

#[tokio::test]
async fn asks_the_gateway_a_few_times_a_minute_at_most_from_the_success_page() {
    let (gateway, retrieved) = (FakeGateway::new(), Arc::new(AtomicUsize::new(0)));
    let shop = common::cluster_of(1, |provider| {
        provider.gateway(Counting(gateway.clone(), retrieved.clone()))
    })
    .await;
    let checkout = shop.on(0, async || checkout(1).await).await;
    let page = format!(
        "/shop/checkout/success?session_id={}",
        session_id(&checkout)
    );
    for _ in 0..20 {
        shop.apps[0].get(&page).await.assert_status(303);
    }
    assert_eq!(retrieved.load(Ordering::Relaxed), 5);

    // Once it's settled, the page has nothing to ask.
    let other = shop
        .on(0, async || {
            let other = common::checkout(2).await;
            gateway.pay(&session_id(&other)).await.unwrap();
            other
        })
        .await;
    let paid = format!("/shop/checkout/success?session_id={}", session_id(&other));
    for _ in 0..3 {
        shop.apps[0].get(&paid).await.assert_status(303);
    }
    assert_eq!(retrieved.load(Ordering::Relaxed), 5);
}

#[tokio::test]
async fn keeps_the_fragment_of_a_return_url_last() {
    let shop = common::cluster_with_env(
        1,
        &[
            ("SHOP_SUCCESS_URL", "/thanks?from=shop#paid"),
            ("SHOP_CANCEL_URL", "/basket#cart"),
        ],
    )
    .await;
    let checkout = shop.on(0, async || checkout(1).await).await;
    let id = checkout.order.id;
    (shop.apps[0]
        .get(format!(
            "/shop/checkout/success?session_id={}",
            session_id(&checkout)
        ))
        .await)
        .assert_redirect_to(format!("/thanks?from=shop&order={id}#paid"));
    (shop.apps[0]
        .get(format!("/shop/checkout/cancel?order={id}"))
        .await)
        .assert_redirect_to(format!("/basket?order={id}#cart"));
}

#[tokio::test]
async fn refunds_a_second_payment_of_a_paid_order_though_late_payments_are_kept() {
    let shop = common::cluster_with_env(1, &[("SHOP_LATE_PAYMENTS", "keep")]).await;
    let (first, events) = shop
        .on(0, async || {
            let events = laravel::event::fake().only::<OrderPaidLate>();
            let first = checkout(1).await;
            // Its session runs out, so the customer starts another and pays it, then the first.
            rows("shop_payments", "order_id", &first.order)
                .update(values! { expires_at: from_now(-60) })
                .await
                .unwrap();
            let second = Shop::resume(&first.order).await.unwrap();
            assert_eq!(second.payment.attempt, 2);
            shop.gateway.pay(&session_id(&second)).await.unwrap();
            (first, events)
        })
        .await;
    (shop.apps[0].stripe_webhook(StripeEvent::paid(&first)).await)
        .assert_json_path("result", "Handled");
    shop.apps[0].tick("shop:outbox").await.unwrap();

    shop.on(0, async || {
        let refunds = refunds(&first.order).await;
        let [refund] = refunds.as_slice() else {
            panic!("one refund, not {refunds:?}")
        };
        assert_eq!(
            (
                refund.kind,
                refund.status,
                refund.amount,
                refund.shop_payment_id
            ),
            (
                ShopRefundKind::Late,
                ShopRefundStatus::Refunded,
                usd("38.00"),
                first.payment.id
            )
        );
        assert_eq!(shop.gateway.refunds().len(), 1);
        let [late] = events.dispatched::<OrderPaidLate>().try_into().unwrap();
        assert_eq!(
            (late.payment_id, late.refund_id),
            (first.payment.id, Some(refund.id))
        );
    })
    .await;
}
