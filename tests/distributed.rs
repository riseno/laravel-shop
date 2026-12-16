//! The whole journey on three servers, with Stripe's webhooks duplicated and out of order, and the
//! order events delivered on every server and again: one invoice, a credit note for each refund,
//! the points of what's kept, and never more refunded than was paid.

#![cfg(all(feature = "invoices", feature = "rewards", feature = "stripe"))]

mod common;

use common::{
    Cluster, customer, delivered, delivered_again, payment, per_dollar, points, recorded, refunds,
    reload, shirts, usd,
};
use laravel::db::{self, values};
use laravel::testing::prelude::*;
use laravel::time::Timestamp;
use laravel_invoices::{Invoice, InvoiceKind};
use laravel_orders::{Order, OrderPaid};
use laravel_shop::PendingShopRefund;
use laravel_shop::prelude::*;
use laravel_shop::testing::{SendsStripeWebhooks, StripeEvent};

/// Each of `events` sent to the servers at once, twice over, as Stripe resends one it thinks
/// went missing.
async fn sent_twice(shop: &Cluster, events: &[StripeEvent]) {
    shop.race(events.len() * 2, |i| {
        let app = shop.apps[i % shop.apps.len()].clone();
        let event = events[i % events.len()].clone();
        Box::pin(async move {
            app.stripe_webhook(event).await.assert_ok();
        })
    })
    .await;
}

/// `work` on every server at once.
async fn everywhere<F>(shop: &Cluster, work: fn() -> F)
where
    F: Future<Output = laravel::Result<()>> + Send + 'static,
{
    let results = shop.race(shop.apps.len(), |_| Box::pin(work())).await;
    results
        .into_iter()
        .collect::<laravel::Result<()>>()
        .unwrap();
}

/// What each of three servers' refunds at once of the order `number` gave back, or why
/// laravel-orders refused it, the ones given back first.
async fn refunded_at_once(
    shop: &Cluster,
    number: &str,
    refund: fn(&mut Order) -> PendingShopRefund<'_>,
) -> Vec<Result<Money, Option<laravel_orders::Error>>> {
    let mut results = shop
        .race(3, |_| {
            let number = number.to_owned();
            Box::pin(async move {
                let mut order = Order::find_by_number(&number).await.unwrap();
                let refunded = refund(&mut order).await;
                refunded
                    .map(|refund| refund.amount)
                    .map_err(|error| laravel_orders::Error::from_laravel(&error).cloned())
            })
        })
        .await;
    results.sort_by_key(Result::is_err);
    results
}

#[tokio::test(flavor = "multi_thread")]
async fn takes_the_journey_once_on_three_servers_whatever_stripe_sends() {
    let shop = per_dollar(3).await;
    let ada = shop.on(0, async || customer("ada@example.com").await);
    let ada = ada.await.unwrap();
    let cart = shop.on(0, async || shirts(ada).await).await;
    let checkouts = shop
        .race(3, |_| {
            let cart = cart.clone();
            Box::pin(async move { Shop::checkout(&cart).email("ada@example.com").await })
        })
        .await;
    let checkout = checkouts[0].as_ref().unwrap().clone();
    for other in &checkouts {
        assert_eq!(other.as_ref().unwrap().order.id, checkout.order.id);
    }
    assert_eq!(shop.gateway.sessions().len(), 1);
    let number = checkout.order.number.clone();

    // Refunded in Stripe's dashboard, and heard before the payment.
    let dashboard = StripeEvent::refunded(&checkout, usd("10.26"));
    (shop.apps[1].stripe_webhook(dashboard.clone()).await).assert_see("Deferred");
    let paid = StripeEvent::paid(&checkout).tax(usd("3.04"));
    let paid_again = StripeEvent::paid(&checkout).tax(usd("3.04"));
    sent_twice(&shop, &[paid, paid_again, dashboard]).await;
    shop.on(0, async || {
        // Past its backoff.
        let backoff =
            db::table("shop_webhooks").update(values! { locked_until: None::<Timestamp> });
        backoff.await.unwrap();
    })
    .await;
    shop.race(3, |i| {
        let app = shop.apps[i].clone();
        Box::pin(async move {
            app.command("shop:sweep").await.assert_successful();
        })
    })
    .await;

    let by_shop = refunded_at_once(&shop, &number, |order| {
        Shop::refund(order).amount(usd("20.52"))
    })
    .await;
    let too_large = Err(Some(laravel_orders::Error::RefundTooLarge {
        refundable: usd("10.26"),
    }));
    assert_eq!(by_shop, [Ok(usd("20.52")), too_large.clone(), too_large]);
    // The shop's refund as Stripe reports it, and a report from before it, late.
    let reported = StripeEvent::refunded(&checkout, usd("30.78"));
    let stale = StripeEvent::refunded(&checkout, usd("10.26"));
    sent_twice(&shop, &[reported, stale]).await;
    everywhere(&shop, delivered).await;
    everywhere(&shop, delivered_again).await;
    shop.on(1, async || -> laravel::Result<()> {
        assert_eq!(recorded::<OrderPaid>().await?.len(), 1);
        let payment = payment(&checkout.order).await;
        assert_eq!(
            (payment.status, payment.total, payment.refunded),
            (ShopPaymentStatus::Paid, usd("41.04"), usd("30.78"))
        );
        assert_eq!(
            points(ada).await?,
            9,
            "a point a dollar of the 9.50 kept before tax"
        );
        Ok(())
    })
    .await
    .unwrap();

    let rest = refunded_at_once(&shop, &number, |order| Shop::refund(order).all()).await;
    let [given, refused @ ..] = rest.as_slice() else {
        panic!("{rest:?}")
    };
    assert_eq!(given, &Ok(usd("10.26")));
    for refused in refused {
        let nothing_left = matches!(refused, Err(Some(laravel_orders::Error::Invalid { .. })));
        assert!(nothing_left, "{refused:?}");
    }
    everywhere(&shop, delivered).await;
    everywhere(&shop, delivered_again).await;
    shop.on(2, async || -> laravel::Result<()> {
        let order = reload(&checkout.order).await;
        let made: Vec<_> = refunds(&order)
            .await
            .iter()
            .map(|refund| (refund.kind, refund.status, refund.amount))
            .collect();
        assert_eq!(
            made,
            [
                (
                    ShopRefundKind::Dashboard,
                    ShopRefundStatus::Refunded,
                    usd("10.26")
                ),
                (
                    ShopRefundKind::Refund,
                    ShopRefundStatus::Refunded,
                    usd("20.52")
                ),
                (
                    ShopRefundKind::Refund,
                    ShopRefundStatus::Refunded,
                    usd("10.26")
                ),
            ]
        );
        assert_eq!(payment(&order).await.refunded, usd("41.04"));
        assert_eq!(shop.gateway.refunds().len(), 2);

        let invoices = Invoice::query().filter(Invoice::kind.eq(InvoiceKind::Invoice));
        let [invoice]: [Invoice; 1] = invoices.get().await?.try_into().unwrap();
        let notes: Vec<Invoice> = invoice.credit_notes().order_by(Invoice::id).get().await?;
        let credited: Vec<Money> = notes.iter().map(|note| note.total).collect();
        assert_eq!(credited, [usd("10.26"), usd("20.52"), usd("10.26")]);
        assert_eq!(invoice.credited, invoice.total);
        assert_eq!(points(ada).await?, 0);
        Ok(())
    })
    .await
    .unwrap();
}
