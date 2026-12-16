//! Refunds through the gateway: by line, by amount or all of it, never more than was paid on any
//! number of servers, and sent once when the gateway is back.

#![cfg(feature = "stripe")]

mod common;

use common::{checkout, payment, refunds, reload, session_id, usd};
use laravel::testing::prelude::*;
use laravel_orders::Order;
use laravel_shop::prelude::*;
use laravel_shop::testing::{SendsStripeWebhooks, StripeEvent};

/// Just what laravel-orders' error is, as a race's results must be `Send`.
fn orders_error(error: &laravel::Error) -> Option<laravel_orders::Error> {
    laravel_orders::Error::from_laravel(error).cloned()
}

#[tokio::test]
async fn refunds_by_line_by_amount_and_all_that_is_left_with_their_tax() {
    let shop = common::cluster(1).await;
    let checkout = shop.on(0, async || checkout(1).await).await;
    (shop.apps[0])
        .stripe_webhook(StripeEvent::paid(&checkout).tax(usd("3.04")))
        .await
        .assert_ok();
    shop.on(0, async || {
        let mut order = reload(&checkout.order).await;
        let line = order.lines.iter().next().unwrap().id;

        let by_line = Shop::refund(&mut order)
            .line(line, 1)
            .restock()
            .because("Arrived damaged")
            .await
            .unwrap();
        assert_eq!(
            reload(&order).await.line(line).unwrap().refunded_quantity,
            1
        );
        let by_amount = Shop::refund(&mut order).amount(usd("5.40")).await.unwrap();
        let rest = Shop::refund(&mut order).all().await.unwrap();
        let made =
            [&by_line, &by_amount, &rest].map(|refund| (refund.amount, refund.tax, refund.status));
        assert_eq!(
            made,
            [
                (usd("20.52"), usd("1.52"), ShopRefundStatus::Refunded),
                (usd("5.40"), usd("0.40"), ShopRefundStatus::Refunded),
                (usd("15.12"), usd("1.12"), ShopRefundStatus::Refunded),
            ]
        );
        let error = Shop::refund(&mut order)
            .amount(usd("1.00"))
            .await
            .unwrap_err();
        assert_eq!(
            orders_error(&error),
            Some(laravel_orders::Error::RefundTooLarge {
                refundable: usd("0.00")
            })
        );

        let payment = payment(&order).await;
        assert_eq!(
            (payment.refunded, payment.tax_refunded),
            (usd("41.04"), usd("3.04"))
        );
        let sent = shop.gateway.refunds();
        assert_eq!(
            sent.iter().map(|refund| refund.amount).collect::<Vec<_>>(),
            [usd("20.52"), usd("5.40"), usd("15.12")]
        );
        let on_order = order.refunds().await.unwrap();
        let recorded: Vec<_> = on_order
            .iter()
            .map(|refund| (refund.amount, refund.restock, refund.reason.as_deref()))
            .collect();
        assert_eq!(
            recorded,
            [
                (usd("19.00"), true, Some("Arrived damaged")),
                (usd("5.00"), false, None),
                (usd("14.00"), false, None),
            ]
        );
        let ids: Vec<_> = on_order.iter().map(|refund| Some(refund.id)).collect();
        assert_eq!(
            refunds(&order)
                .await
                .iter()
                .map(|refund| refund.order_refund_id)
                .collect::<Vec<_>>(),
            ids
        );
    })
    .await;
}

#[tokio::test]
async fn refunds_no_more_than_was_paid_when_two_servers_refund_at_once() {
    let shop = common::cluster(2).await;
    let checkout = shop
        .on(0, async || {
            let checkout = checkout(1).await;
            shop.gateway.pay(&session_id(&checkout)).await.unwrap();
            checkout
        })
        .await;
    let number = checkout.order.number.clone();
    let mut results = shop
        .race(2, |_| {
            let number = number.clone();
            Box::pin(async move {
                let mut order = Order::find_by_number(&number).await.unwrap();
                let refund = Shop::refund(&mut order).amount(usd("30.00")).await;
                refund
                    .map(|refund| refund.amount)
                    .map_err(|error| orders_error(&error))
            })
        })
        .await;
    results.sort_by_key(Result::is_err);
    assert_eq!(
        results,
        [
            Ok(usd("30.00")),
            Err(Some(laravel_orders::Error::RefundTooLarge {
                refundable: usd("8.00")
            }))
        ]
    );
    assert_eq!(shop.gateway.refunds().len(), 1);
    shop.on(1, async || {
        payment(&checkout.order).await.assert_refunded(usd("30.00"));
    })
    .await;
}

#[tokio::test]
async fn keeps_a_refund_the_gateway_refused_and_the_sweep_sends_it_once() {
    let shop = common::cluster(2).await;
    let order = shop
        .on(0, async || {
            let checkout = checkout(1).await;
            shop.gateway.pay(&session_id(&checkout)).await.unwrap();
            shop.gateway.fail(true);
            let mut order = reload(&checkout.order).await;
            let refund = Shop::refund(&mut order).all().await.unwrap();
            assert_eq!(
                (refund.status, refund.attempts),
                (ShopRefundStatus::Pending, 1)
            );
            assert!(refund.last_error.is_some());
            assert_eq!(order.refunds().await.unwrap().len(), 1);
            order
        })
        .await;

    // Not until its backoff is over.
    shop.gateway.fail(false);
    (shop.apps[0].command("shop:sweep").await).assert_error_output_contains("sent 0 refunds");
    shop.on(0, async || {
        laravel_shop::testing::travel(10.seconds()).await
    })
    .await
    .unwrap();
    (shop.apps[0].command("shop:sweep").await).assert_error_output_contains("sent 0 refunds");
    shop.on(0, async || laravel_shop::testing::travel(1.hour()).await)
        .await
        .unwrap();
    let swept = shop
        .race(4, |i| {
            let app = shop.apps[i % 2].clone();
            Box::pin(async move { app.command("shop:sweep").await.error_output().to_owned() })
        })
        .await;
    assert_eq!(
        swept
            .iter()
            .filter(|output| output.contains("sent 1 refunds"))
            .count(),
        1,
        "{swept:?}"
    );
    shop.on(0, async || {
        let refunds = refunds(&order).await;
        let [refund] = refunds.as_slice() else {
            panic!("one refund, not {refunds:?}")
        };
        assert_eq!(
            (
                refund.status,
                refund.gateway_refund_id.as_deref(),
                refund.attempts
            ),
            (ShopRefundStatus::Refunded, Some("re_fake_1"), 2)
        );
        assert_eq!(refund.last_error, None);
    })
    .await;
    assert_eq!(shop.gateway.refunds().len(), 1);
}

#[tokio::test]
async fn refuses_an_order_the_shop_has_not_been_paid_for() {
    let shop = common::cluster(1).await;
    shop.on(0, async || {
        let mut checkout = checkout(1).await;
        let error = Shop::refund(&mut checkout.order).all().await.unwrap_err();
        assert_eq!(orders_error(&error), Some(laravel_orders::Error::NotPaid));
    })
    .await;
    assert!(shop.gateway.refunds().is_empty());
}
