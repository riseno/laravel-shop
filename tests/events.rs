//! The shop's events: heard in their order's organization, whose order `event.order()` reads
//! there, wherever it's called.

#![cfg(all(feature = "organization", feature = "stripe"))]

mod common;

use std::sync::Mutex;

use common::{checkout, refunds, session_id};
use laravel::db::{self, col};
use laravel::event::{Event, listener};
use laravel::model::create;
use laravel_orders::Order;
use laravel_organization::Organization;
use laravel_shop::testing::{SendsStripeWebhooks, StripeEvent};
use laravel_shop::{OrderPaidLate, RefundFailed};

/// Each event heard: its name, the organization current, and the number of the order
/// `event.order()` read.
static HEARD: Mutex<Vec<(&str, Option<i64>, String)>> = Mutex::new(Vec::new());

#[listener]
async fn hear_paid_late(event: Event<OrderPaidLate>) -> laravel::Result<()> {
    heard("OrderPaidLate", event.order().await?);
    Ok(())
}

#[listener]
async fn hear_failed(event: Event<RefundFailed>) -> laravel::Result<()> {
    heard("RefundFailed", event.order().await?);
    Ok(())
}

fn heard(name: &'static str, order: Order) {
    let organization = Organization::current().map(|organization| organization.id);
    HEARD
        .lock()
        .unwrap()
        .push((name, organization, order.number));
}

#[tokio::test]
async fn hears_each_event_in_its_orders_organization() {
    let shop = common::cluster(1).await;
    let (acme, order, late) = shop
        .on(0, async || -> laravel::Result<_> {
            let acme = create!(Organization {
                name: "Acme",
                owner_id: 1
            })
            .await?;
            let checkout = acme
                .execute(|| async {
                    let checkout = checkout(1).await;
                    checkout.order.expire_now().await?;
                    Ok(checkout)
                })
                .await?;
            // Paid late, as the webhook comes, in no organization.
            shop.gateway.pay(&session_id(&checkout)).await?;
            let late = acme
                .execute(|| async { Ok(refunds(&checkout.order).await.remove(0)) })
                .await?;
            Ok((acme, checkout.order, late))
        })
        .await
        .unwrap();
    (shop.apps[0]
        .stripe_webhook(StripeEvent::refund_failed(&late))
        .await)
        .assert_ok();
    shop.apps[0].tick("shop:outbox").await.unwrap();

    assert_eq!(
        *HEARD.lock().unwrap(),
        [
            ("OrderPaidLate", Some(acme.id), order.number.clone()),
            ("RefundFailed", Some(acme.id), order.number.clone()),
        ]
    );
    // As a queued listener's worker reads it, in no organization.
    shop.on(0, async || -> laravel::Result<()> {
        let payloads: Vec<String> = db::table("shop_outbox")
            .filter(col("name").eq("RefundFailed"))
            .pluck("payload")
            .await?;
        let failed: RefundFailed = serde_json::from_str(&payloads[0])?;
        let read = failed.order().await?;
        assert_eq!((read.id, read.lines.len()), (order.id, 1));
        Ok(())
    })
    .await
    .unwrap();
}
