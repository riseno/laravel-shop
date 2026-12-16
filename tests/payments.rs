//! Settling payments from the gateway's webhooks and the success page, once on any number of
//! servers, and the shop's events, published once from its outbox.

#![cfg(feature = "stripe")]

mod common;

use common::{JustPaid, checkout, payment, recorded, refunds, reload, session_id, usd};
use laravel::db::values;
use laravel::testing::prelude::*;
use laravel_orders::{OrderAction, OrderPaid, PaymentStatus};
use laravel_shop::prelude::*;
use laravel_shop::testing::{SendsStripeWebhooks, StripeEvent};
use laravel_shop::{OrderPaidLate, RefundFailed};

#[tokio::test]
async fn pays_once_from_webhooks_and_the_success_page_on_two_servers() {
    let shop = common::cluster(2).await;
    let checkout = shop.on(0, async || checkout(1).await).await;
    let session_id = session_id(&checkout);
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
        let payment = payment(&checkout.order).await;
        assert_eq!(payment.status, ShopPaymentStatus::Paid);
        assert_eq!(payment.payment_id, Some(format!("pi_fake_{session_id}")));
        let order = reload(&checkout.order).await;
        assert_eq!(order.payment_status, PaymentStatus::Paid);
        order
            .assert_history(&[OrderAction::Placed, OrderAction::Paid])
            .await;
        assert_eq!(order.payments().await.unwrap().len(), 1);
        assert_eq!(recorded::<OrderPaid>().await.unwrap().len(), 1);
    })
    .await;
}

#[tokio::test]
async fn records_the_gateways_tax_and_pays_the_order_before_it_once() {
    let shop = common::cluster(1).await;
    let app = &shop.apps[0];
    let checkout = shop.on(0, async || checkout(1).await).await;
    let paid = StripeEvent::paid(&checkout).tax(usd("3.04"));
    (app.stripe_webhook(paid.clone()).await).assert_json_path("result", "Handled");
    (app.stripe_webhook(paid).await).assert_json_path("result", "Duplicate");
    // Another event for the same payment.
    let again = StripeEvent::paid(&checkout).tax(usd("3.04"));
    (app.stripe_webhook(again).await).assert_json_path("result", "Handled");

    shop.on(0, async || {
        let payment = payment(&checkout.order).await;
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
        assert_eq!(recorded::<OrderPaid>().await.unwrap().len(), 1);
    })
    .await;
}

#[tokio::test]
async fn pays_the_latest_checkout_of_the_order_an_http_test_has() {
    let shop = common::cluster(1).await;
    let order = shop
        .on(0, async || {
            let first = checkout(1).await;
            (common::rows("shop_payments", "order_id", &first.order))
                .update(values! { expires_at: common::from_now(-60) })
                .await
                .unwrap();
            Shop::resume(&first.order).await.unwrap().order
        })
        .await;
    (shop.apps[0]
        .stripe_webhook(StripeEvent::paid(&order).tax(usd("3.04")))
        .await)
        .assert_json_path("result", "Handled");
    shop.on(0, async || {
        let payment = payment(&order).await;
        payment.assert_paid();
        assert_eq!((payment.attempt, payment.total), (2, usd("41.04")));
    })
    .await;
}

#[tokio::test]
async fn a_refund_heard_before_its_payment_waits_for_the_sweep() {
    let shop = common::cluster(1).await;
    let checkout = shop.on(0, async || checkout(1).await).await;
    (shop.apps[0])
        .stripe_webhook(StripeEvent::refunded(&checkout, usd("10.00")))
        .await
        .assert_ok()
        .assert_see("Deferred");
    shop.on(0, async || {
        shop.gateway.pay(&session_id(&checkout)).await.unwrap();
        laravel_shop::testing::travel(1.hour()).await.unwrap();
    })
    .await;
    shop.apps[0].command("shop:sweep").await.assert_successful();

    shop.on(0, async || {
        let made: Vec<_> = refunds(&checkout.order)
            .await
            .iter()
            .map(|refund| (refund.kind, refund.status, refund.amount))
            .collect();
        assert_eq!(
            made,
            [(
                ShopRefundKind::Dashboard,
                ShopRefundStatus::Refunded,
                usd("10.00")
            )]
        );
        payment(&checkout.order).await.assert_refunded(usd("10.00"));
    })
    .await;
}

#[tokio::test]
async fn refunds_a_late_payment_once() {
    let shop = common::cluster(1).await;
    let (checkout, events) = shop
        .on(0, async || {
            let events = laravel::event::fake().only::<OrderPaidLate>();
            let checkout = checkout(1).await;
            checkout.order.expire_now().await.unwrap();
            shop.gateway.pay(&session_id(&checkout)).await.unwrap();
            (checkout, events)
        })
        .await;
    let refund = shop
        .on(0, async || {
            let payment = payment(&checkout.order).await;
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
            assert_eq!(
                sent.iter()
                    .map(|sent| (sent.amount, sent.idempotency_key.clone()))
                    .collect::<Vec<_>>(),
                [(usd("38.00"), format!("shop-refund-{}", refund.id))]
            );
            reload(&checkout.order)
                .await
                .assert_history(&[OrderAction::Placed, OrderAction::LatePayment])
                .await;
            refund.clone()
        })
        .await;

    // The refund's own charge.refunded, and the payment again, add nothing.
    (shop.apps[0])
        .stripe_webhook(StripeEvent::refunded(&checkout, usd("38.00")))
        .await
        .assert_ok();
    shop.apps[0].tick("shop:outbox").await.unwrap();
    shop.on(0, async || {
        shop.gateway.pay(&session_id(&checkout)).await.unwrap();
        assert_eq!(refunds(&checkout.order).await.len(), 1);
    })
    .await;
    assert_eq!(shop.gateway.refunds().len(), 1);
    let [late] = events.dispatched::<OrderPaidLate>().try_into().unwrap();
    assert_eq!(
        (late.amount, late.refund_id),
        (usd("38.00"), Some(refund.id))
    );
}

#[tokio::test]
async fn keeps_a_late_payment_but_refunds_a_wrong_amount_in_full() {
    let shop = common::cluster_with_env(1, &[("SHOP_LATE_PAYMENTS", "keep")]).await;
    let (late, wrong, events) = shop
        .on(0, async || {
            let events = laravel::event::fake().only::<OrderPaidLate>();
            let late = checkout(1).await;
            late.order.expire_now().await.unwrap();
            shop.gateway.pay(&session_id(&late)).await.unwrap();
            (late, checkout(2).await, events)
        })
        .await;
    let mut short = wrong.clone();
    short.order.total = usd("30.00");
    (shop.apps[0].stripe_webhook(StripeEvent::paid(&short)).await)
        .assert_json_path("result", "Handled");
    shop.apps[0].tick("shop:outbox").await.unwrap();

    shop.on(0, async || {
        assert_eq!(payment(&late.order).await.status, ShopPaymentStatus::Late);
        assert!(refunds(&late.order).await.is_empty());

        let payment = payment(&wrong.order).await;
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
    let shop = common::cluster(1).await;
    let app = &shop.apps[0];
    let (open, paid) = shop
        .on(0, async || {
            let (open, paid) = (checkout(1).await, checkout(2).await);
            shop.gateway.pay(&session_id(&paid)).await.unwrap();
            (open, paid)
        })
        .await;
    app.stripe_webhook(StripeEvent::expired(&open))
        .await
        .assert_ok();
    app.stripe_webhook(StripeEvent::expired(&paid))
        .await
        .assert_ok();

    shop.on(0, async || {
        assert_eq!(
            payment(&open.order).await.status,
            ShopPaymentStatus::Expired
        );
        assert_eq!(
            reload(&open.order).await.payment_status,
            PaymentStatus::Pending
        );
        assert_eq!(payment(&paid.order).await.status, ShopPaymentStatus::Paid);
    })
    .await;
}

#[tokio::test]
async fn records_a_dashboard_refund_once_and_the_shops_own_not_at_all() {
    let shop = common::cluster(1).await;
    let app = &shop.apps[0];
    let checkout = shop.on(0, async || checkout(1).await).await;
    app.stripe_webhook(StripeEvent::paid(&checkout).tax(usd("3.04")))
        .await
        .assert_ok();
    // Two events of the one refund made in Stripe's dashboard.
    for _ in 0..2 {
        app.stripe_webhook(StripeEvent::refunded(&checkout, usd("10.26")))
            .await
            .assert_ok();
    }
    let mut order = shop
        .on(0, async || {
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
            let order = reload(&checkout.order).await;
            let on_order = order.refunds().await.unwrap();
            assert_eq!(
                on_order
                    .iter()
                    .map(|refund| refund.amount)
                    .collect::<Vec<_>>(),
                [usd("9.50")]
            );
            order
        })
        .await;

    let refund = shop
        .on(0, async || {
            Shop::refund(&mut order).amount(usd("5.13")).await.unwrap()
        })
        .await;
    assert_eq!((refund.amount, refund.tax), (usd("5.13"), usd("0.38")));
    // The shop's own, as Stripe reports it back.
    app.stripe_webhook(StripeEvent::refunded(&checkout, usd("15.39")))
        .await
        .assert_ok();
    shop.on(0, async || {
        assert_eq!(refunds(&checkout.order).await.len(), 2);
        let payment = payment(&checkout.order).await;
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
async fn takes_a_failed_refund_off_the_payment_and_the_order_once() {
    let shop = common::cluster(1).await;
    let (mut order, events) = shop
        .on(0, async || {
            let events = laravel::event::fake().only::<RefundFailed>();
            let checkout = checkout(1).await;
            shop.gateway.pay(&session_id(&checkout)).await.unwrap();
            (reload(&checkout.order).await, events)
        })
        .await;
    let refund = shop
        .on(0, async || Shop::refund(&mut order).all().await.unwrap())
        .await;
    assert_eq!(
        (refund.status, refund.gateway_refund_id.as_deref()),
        (ShopRefundStatus::Refunded, Some("re_fake_1"))
    );
    for _ in 0..2 {
        (shop.apps[0]
            .stripe_webhook(StripeEvent::refund_failed(&refund))
            .await)
            .assert_ok();
    }
    shop.apps[0].tick("shop:outbox").await.unwrap();

    shop.on(0, async || {
        let refunds = refunds(&order).await;
        assert_eq!(
            (refunds[0].status, refunds[0].last_error.as_deref()),
            (ShopRefundStatus::Failed, Some("declined"))
        );
        let paid = payment(&order).await;
        assert_eq!((paid.refunded, paid.tax_refunded), (usd("0"), usd("0")));
        let mut order = reload(&order).await;
        assert_eq!(
            (order.payment_status, order.refunded, order.refunded_at),
            (PaymentStatus::Paid, usd("0"), None)
        );
        assert!(order.lines.iter().all(|line| line.refunded_quantity == 0));
        assert_eq!(order.refunds().await.unwrap().len(), 1);

        let again = Shop::refund(&mut order).all().await.unwrap();
        assert_eq!(
            (again.status, again.amount),
            (ShopRefundStatus::Refunded, usd("38.00"))
        );
        assert_eq!(reload(&order).await.payment_status, PaymentStatus::Refunded);
    })
    .await;
    let [failed] = events.dispatched::<RefundFailed>().try_into().unwrap();
    assert_eq!(
        (failed.refund_id, failed.reason.as_str()),
        (refund.id, "declined")
    );
}

#[tokio::test]
async fn delivers_the_shops_events_from_another_server_when_one_goes_down() {
    let shop = common::cluster(2).await;
    let checkout = shop
        .on(0, async || {
            let checkout = checkout(1).await;
            checkout.order.expire_now().await.unwrap();
            shop.gateway.pay(&session_id(&checkout)).await.unwrap();
            checkout
        })
        .await;
    let late = shop
        .on(0, async || refunds(&checkout.order).await.remove(0))
        .await;
    (shop.apps[0]
        .stripe_webhook(StripeEvent::refund_failed(&late))
        .await)
        .assert_ok();
    // Server 0 goes down before its tick publishes any event: the late payment, its refund
    // going, and its failure.

    let events = shop
        .on(1, async || {
            laravel::event::fake()
                .only::<OrderPaidLate>()
                .only::<RefundFailed>()
        })
        .await;
    (shop.apps[1].command("shop:sweep").await).assert_error_output_contains("published 3 events");
    (shop.apps[1].command("shop:sweep").await).assert_error_output_contains("published 0 events");
    let [paid_late] = events.dispatched::<OrderPaidLate>().try_into().unwrap();
    let [failed] = events.dispatched::<RefundFailed>().try_into().unwrap();
    assert_eq!(
        (paid_late.refund_id, failed.refund_id),
        (Some(late.id), late.id)
    );
    assert_ne!(paid_late.id, failed.id);
}

#[cfg(feature = "organization")]
#[tokio::test]
async fn settles_a_webhook_in_its_payments_organization() {
    use laravel::model::create;
    use laravel_organization::Organization;

    let shop = common::cluster(1).await;
    let (acme, checkout) = shop
        .on(0, async || {
            let acme = create!(Organization {
                name: "Acme",
                owner_id: 1
            })
            .await
            .unwrap();
            let checkout = acme
                .execute(|| async { Ok(checkout(1).await) })
                .await
                .unwrap();
            (acme, checkout)
        })
        .await;
    assert_eq!(checkout.payment.organization_id, acme.id);
    shop.on(0, async || {
        // As the webhook comes, in no organization.
        shop.gateway.pay(&session_id(&checkout)).await.unwrap();
        acme.execute(|| async {
            assert_eq!(
                payment(&checkout.order).await.status,
                ShopPaymentStatus::Paid
            );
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

#[tokio::test]
async fn knows_no_session_the_shop_did_not_open() {
    let shop = common::cluster(1).await;
    shop.apps[0]
        .get("/shop/checkout/success?session_id=cs_fake_unknown")
        .await
        .assert_status(404);
}

#[tokio::test]
async fn sends_the_customer_on_when_the_gateway_cannot_say_and_settles_when_it_can() {
    let gateway = FakeGateway::new();
    let shop = common::cluster_of(1, |provider| provider.gateway(JustPaid(gateway.clone()))).await;
    let checkout = shop.on(0, async || checkout(1).await).await;
    let page = format!(
        "/shop/checkout/success?session_id={}",
        session_id(&checkout)
    );
    let thanks = format!("/?order={}", checkout.order.id);

    gateway.fail(true);
    (shop.apps[0].get(&page).await)
        .assert_status(303)
        .assert_redirect_to(&thanks);
    shop.on(0, async || {
        assert_eq!(
            payment(&checkout.order).await.status,
            ShopPaymentStatus::Open
        )
    })
    .await;

    gateway.fail(false);
    (shop.apps[0].get(&page).await)
        .assert_status(303)
        .assert_redirect_to(&thanks);
    shop.on(0, async || {
        assert_eq!(
            payment(&checkout.order).await.status,
            ShopPaymentStatus::Paid
        )
    })
    .await;
}

#[tokio::test]
async fn adds_the_order_to_the_query_each_url_has() {
    let shop = common::cluster_with_env(
        1,
        &[
            ("SHOP_SUCCESS_URL", "https://example.com/thanks?from=shop"),
            ("SHOP_CANCEL_URL", "/basket"),
        ],
    )
    .await;
    let checkout = shop.on(0, async || checkout(1).await).await;
    let (session_id, id) = (session_id(&checkout), checkout.order.id);

    (shop.apps[0]
        .get(format!("/shop/checkout/success?session_id={session_id}"))
        .await)
        .assert_status(303)
        .assert_redirect_to(format!("https://example.com/thanks?from=shop&order={id}"));
    (shop.apps[0]
        .get(format!("/shop/checkout/cancel?order={id}"))
        .await)
        .assert_status(303)
        .assert_redirect_to(format!("/basket?order={id}"));
}

#[tokio::test]
async fn sends_each_event_through_the_webhook_with_the_apps_prefix() {
    let shop = common::cluster_with_env(1, &[("STRIPE_PREFIX", "eu")]).await;
    let app = &shop.apps[0];
    let handled = async |event| {
        app.stripe_webhook(event)
            .await
            .assert_ok()
            .assert_json_path("result", "Handled");
    };
    let (checkout, other) = shop
        .on(0, async || (checkout(1).await, checkout(2).await))
        .await;

    handled(StripeEvent::paid(&checkout).tax(usd("3.04"))).await;
    let refund = shop
        .on(0, async || {
            let mut order = reload(&checkout.order).await;
            Shop::refund(&mut order).amount(usd("10.26")).await.unwrap()
        })
        .await;
    // The shop's own refund, as Stripe reports it back, then one made in Stripe's dashboard.
    handled(StripeEvent::refunded(&checkout, usd("10.26"))).await;
    handled(StripeEvent::refunded(&checkout, usd("20.52"))).await;
    handled(StripeEvent::refund_failed(&refund)).await;
    handled(StripeEvent::expired(&other)).await;

    shop.on(0, async || {
        // The dashboard's refund, as the failed one no longer counts.
        let paid = payment(&checkout.order).await;
        assert_eq!(
            (paid.status, paid.tax, paid.refunded, paid.tax_refunded),
            (
                ShopPaymentStatus::Paid,
                usd("3.04"),
                usd("10.26"),
                usd("0.76")
            )
        );
        let made: Vec<_> = refunds(&checkout.order)
            .await
            .iter()
            .map(|refund| (refund.kind, refund.status))
            .collect();
        assert_eq!(
            made,
            [
                (ShopRefundKind::Refund, ShopRefundStatus::Failed),
                (ShopRefundKind::Dashboard, ShopRefundStatus::Refunded),
            ]
        );
        assert_eq!(
            payment(&other.order).await.status,
            ShopPaymentStatus::Expired
        );
    })
    .await;
}
