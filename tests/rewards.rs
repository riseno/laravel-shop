//! Rewards: a paid order earns its customer's points once, and its refunds take them back once,
//! whenever, on whichever server and however often the outbox delivers them.

#![cfg(feature = "rewards")]

mod common;
mod paying;

use common::{User, usd};
use laravel::db::{self, values};
use laravel_orders::prelude::{NewLine, NewOrder, ShippingMethod};
use laravel_orders::{OrderPaid, OrderRefunded};
use laravel_rewards::{EntryKind, HasPoints, LedgerEntry, RewardsServiceProvider, Rule};
use paying::{delivered, delivered_again, paid, recorded, refunded};

/// `n` servers whose orders earn a point a dollar.
async fn per_dollar(n: usize) -> common::Cluster {
    common::cluster_of(n, |provider| {
        let rule = Rule::new("purchase").per(usd("1.00"), 1);
        provider.rewards::<User>("purchase", RewardsServiceProvider::new().rule(rule))
    })
    .await
}

/// A new customer's id, in a users table like the app's.
async fn customer(email: &str) -> laravel::Result<i64> {
    let connection = db::default_connection()?;
    if !connection.schema().has_table("users").await? {
        connection
            .schema()
            .create("users", |table| {
                table.id();
                table.string("email");
                table.string("password");
                table.string("remember_token").nullable();
            })
            .await?;
    }
    db::table("users")
        .insert_get_id(values! { email: email, password: "unused" }, "id")
        .await
}

/// The customer's points.
async fn points(customer: i64) -> laravel::Result<i64> {
    let user: Option<User> = User::query().filter(User::id.eq(customer)).first().await?;
    user.expect("the customer").points().await
}

/// An order of three mugs, a teapot and shipping, 49.49 before its tax.
fn tea_set(customer: i64) -> NewOrder {
    NewOrder::new()
        .customer(customer)
        .line(NewLine::new("Mug", usd("8.50")).quantity(3))
        .line(NewLine::new("Teapot", usd("19.00")))
        .shipping(ShippingMethod::new("Standard", usd("4.99")))
}

#[tokio::test]
async fn earns_a_fixed_rule_once_and_takes_it_back_when_the_order_is_refunded() {
    let shop = common::cluster(1).await;
    shop.on(0, async || -> laravel::Result<()> {
        let ada = customer("ada@example.com").await?;
        let mut order = paid(tea_set(ada), "4.13").await?;
        delivered().await?;
        delivered_again().await?;
        assert_eq!(points(ada).await?, 10);

        let mug = order.lines[0].id;
        let refund = order.refund("re_1").line(mug, 1).await?;
        refunded(&refund, "0.24").await?;
        delivered().await?;
        assert_eq!(
            points(ada).await?,
            10,
            "a part refund keeps a fixed rule's points"
        );

        let refund = order.refund("re_rest").all().await?;
        refunded(&refund, "3.89").await?;
        delivered().await?;
        delivered_again().await?;
        assert_eq!(points(ada).await?, 0);
        assert_eq!(LedgerEntry::query().count().await?, 2);
        Ok(())
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn takes_back_each_refunds_share_of_a_per_dollar_rule() {
    let shop = per_dollar(1).await;
    shop.on(0, async || -> laravel::Result<()> {
        let ada = customer("ada@example.com").await?;
        let mut order = paid(tea_set(ada), "4.13").await?;
        delivered().await?;
        assert_eq!(
            points(ada).await?,
            49,
            "a point a dollar of the 49.49 before tax"
        );

        let refund = order.refund("re_1").amount(usd("10.00")).await?;
        refunded(&refund, "0.83").await?;
        delivered().await?;
        delivered_again().await?;
        assert_eq!(points(ada).await?, 40);

        let refund = order.refund("re_rest").all().await?;
        refunded(&refund, "3.30").await?;
        delivered().await?;
        assert_eq!(points(ada).await?, 0);
        Ok(())
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn earns_on_what_is_left_when_a_refund_is_heard_first() {
    let shop = per_dollar(1).await;
    shop.on(0, async || -> laravel::Result<()> {
        let ada = customer("ada@example.com").await?;
        let mut order = paid(tea_set(ada), "4.13").await?;
        let refund = order.refund("re_1").amount(usd("10.00")).await?;
        let [heard_first] = recorded::<OrderRefunded>().await?.try_into().unwrap();
        let [paid] = recorded::<OrderPaid>().await?.try_into().unwrap();

        laravel::event::dispatch(heard_first.clone()).await?;
        assert_eq!(points(ada).await?, 0);
        laravel::event::dispatch(paid).await?;
        assert_eq!(points(ada).await?, 39, "a point a dollar of the 39.49 kept");
        laravel::event::dispatch(heard_first).await?;

        assert_eq!(points(ada).await?, 39, "the refund the earn left out");
        let earned: Vec<LedgerEntry> = LedgerEntry::query().get().await?;
        assert_eq!(earned.len(), 1);
        assert_eq!(
            earned[0].metadata["refunds"],
            serde_json::json!([refund.id])
        );
        Ok(())
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn earns_nothing_for_a_guest() {
    let shop = common::cluster(1).await;
    shop.on(0, async || -> laravel::Result<()> {
        let order = NewOrder::new()
            .email("guest@example.com")
            .line(NewLine::new("Mug", usd("8.50")));
        paid(order, "0.70").await?;
        delivered().await?;
        assert_eq!(LedgerEntry::query().count().await?, 0);
        Ok(())
    })
    .await
    .unwrap();
}

/// Every order event so far, heard by eight requests at once on four servers, half of them in
/// the order they happened and half the other way round: refunds before payments.
async fn race(shop: &common::Cluster) -> laravel::Result<()> {
    let (paid, refunded) = shop
        .on(0, async || {
            Ok::<_, laravel::Error>((
                recorded::<OrderPaid>().await?,
                recorded::<OrderRefunded>().await?,
            ))
        })
        .await?;
    let results = shop
        .race(8, |i| {
            let (paid, refunded) = (paid.clone(), refunded.clone());
            Box::pin(async move {
                if i % 2 == 1 {
                    for event in refunded.iter().rev() {
                        laravel::event::dispatch(event.clone()).await?;
                    }
                }
                for event in paid {
                    laravel::event::dispatch(event).await?;
                }
                if i % 2 == 0 {
                    for event in refunded {
                        laravel::event::dispatch(event).await?;
                    }
                }
                Ok::<_, laravel::Error>(())
            })
        })
        .await;
    results.into_iter().collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn earns_takes_back_and_invoices_once_across_servers() {
    let shop = per_dollar(4).await;
    let (ada, mut refunding) = shop
        .on(0, async || -> laravel::Result<_> {
            let ada = customer("ada@example.com").await?;
            paid(tea_set(ada), "4.13").await?;
            let mut refunding = paid(tea_set(ada), "4.13").await?;
            let mug = refunding.lines[0].id;
            let refund = refunding.refund("re_1").line(mug, 1).await?;
            refunded(&refund, "0.71").await?;
            Ok((ada, refunding))
        })
        .await
        .unwrap();

    race(&shop).await.unwrap();
    shop.on(1, async || -> laravel::Result<()> {
        delivered().await?;
        assert_eq!(
            points(ada).await?,
            49 + 40,
            "the second order earns on what it kept"
        );
        let earned = LedgerEntry::query().filter(LedgerEntry::kind.eq(EntryKind::Earned));
        assert_eq!(earned.count().await?, 2);
        #[cfg(feature = "invoices")]
        {
            use laravel_invoices::{Invoice, InvoiceKind};
            let kind = |kind| Invoice::query().filter(Invoice::kind.eq(kind)).count();
            assert_eq!(kind(InvoiceKind::Invoice).await?, 2);
            assert_eq!(kind(InvoiceKind::CreditNote).await?, 1);
        }
        let refund = refunding.refund("re_rest").all().await?;
        refunded(&refund, "3.42").await?;
        Ok(())
    })
    .await
    .unwrap();

    race(&shop).await.unwrap();
    shop.on(2, async || -> laravel::Result<()> {
        delivered_again().await?;
        assert_eq!(points(ada).await?, 49);
        assert_eq!(LedgerEntry::query().count().await?, 3);
        #[cfg(feature = "invoices")]
        {
            let invoice = laravel_invoices::Invoice::of_source("shop_orders", refunding.id).await?;
            let invoice = invoice.expect("the refunded order's invoice");
            assert_eq!(invoice.credit_notes().count().await?, 2);
            assert_eq!(invoice.credited, invoice.total);
        }
        Ok(())
    })
    .await
    .unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn takes_back_a_refund_made_while_its_order_earns() {
    let shop = per_dollar(4).await;
    let (ada, order) = shop
        .on(0, async || -> laravel::Result<_> {
            let ada = customer("ada@example.com").await?;
            Ok((ada, paid(tea_set(ada), "4.13").await?))
        })
        .await
        .unwrap();
    let [paid] = shop
        .on(0, recorded::<OrderPaid>)
        .await
        .unwrap()
        .try_into()
        .unwrap();

    let results = shop
        .race(8, |i| {
            let (paid, mut order) = (paid.clone(), order.clone());
            Box::pin(async move {
                if i > 0 {
                    return laravel::event::dispatch(paid).await;
                }
                let refund = order.refund("re_1").amount(usd("10.00")).await?;
                refunded(&refund, "0.83").await?;
                for event in recorded::<OrderRefunded>().await? {
                    laravel::event::dispatch(event).await?;
                }
                Ok(())
            })
        })
        .await;
    results
        .into_iter()
        .collect::<laravel::Result<()>>()
        .unwrap();

    // Earned on 49.49 less the refund's 9, or on the 39.49 left: never on all of it.
    let points = shop.on(1, async || points(ada).await).await.unwrap();
    assert!(matches!(points, 39 | 40), "{points} points");
}
