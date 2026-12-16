//! The whole journey: a cart checked out and paid at Stripe, its invoice and points, then a part
//! refund with its credit note and its share of the points taken back, in no organization and in
//! one.

#![cfg(all(feature = "invoices", feature = "rewards", feature = "stripe"))]

mod common;

use common::{Cluster, customer, delivered, payment, per_dollar, points, reload, shirts, usd};
use laravel_invoices::{Invoice, InvoiceKind, InvoiceStatus};
use laravel_shop::prelude::*;
use laravel_shop::testing::{SendsStripeWebhooks, StripeEvent};

/// Ada, and the two shirts in Ada's cart checked out: 38.00 before Stripe's tax.
async fn check_out() -> laravel::Result<(i64, ShopCheckout)> {
    let ada = customer("ada@example.com").await?;
    let checkout = Shop::checkout(&shirts(ada).await)
        .email("ada@example.com")
        .await?;
    Ok((ada, checkout))
}

/// Stripe's webhook for the checkout, paid with 3.04 tax: 41.04.
async fn pay(shop: &Cluster, checkout: &ShopCheckout) {
    (shop.apps[0])
        .stripe_webhook(StripeEvent::paid(checkout).tax(usd("3.04")))
        .await
        .assert_ok()
        .assert_see("Handled");
}

/// Ada's paid order, invoiced and earning a point a dollar, then a shirt refunded, credited and
/// its points taken back.
async fn invoiced_earned_and_refunded(
    shop: &Cluster,
    ada: i64,
    checkout: &ShopCheckout,
) -> laravel::Result<()> {
    delivered().await?;
    let mut order = reload(&checkout.order).await;
    assert_eq!(payment(&order).await.status, ShopPaymentStatus::Paid);
    let invoice = Invoice::of_source("shop_orders", order.id)
        .await?
        .expect("the order's invoice");
    assert_eq!(invoice.status, InvoiceStatus::Paid);
    assert_eq!(
        (invoice.subtotal, invoice.tax, invoice.total),
        (usd("38.00"), usd("3.04"), usd("41.04"))
    );
    assert_eq!(invoice.buyer.email.as_deref(), Some("ada@example.com"));
    assert_eq!(points(ada).await?, 38);

    let shirt = order.lines[0].id;
    let refund = Shop::refund(&mut order).line(shirt, 1).await?;
    assert_eq!(
        (refund.amount, refund.tax, refund.status),
        (usd("20.52"), usd("1.52"), ShopRefundStatus::Refunded)
    );
    assert_eq!(shop.gateway.refunds().len(), 1);
    delivered().await?;
    let notes: Vec<Invoice> = invoice.credit_notes().get().await?;
    let [note] = notes.as_slice() else {
        panic!("one credit note, not {notes:?}")
    };
    assert_eq!(
        (note.kind, note.credited_invoice_id, note.total),
        (InvoiceKind::CreditNote, Some(invoice.id), usd("20.52"))
    );
    assert_eq!(points(ada).await?, 19);
    Ok(())
}

#[tokio::test]
async fn checks_out_pays_invoices_earns_and_refunds_with_a_credit_note() {
    let shop = per_dollar(1).await;
    let (ada, checkout) = shop.on(0, async || check_out().await).await.unwrap();
    pay(&shop, &checkout).await;
    shop.on(0, async || {
        invoiced_earned_and_refunded(&shop, ada, &checkout).await
    })
    .await
    .unwrap();
}

#[cfg(feature = "organization")]
#[tokio::test]
async fn takes_the_same_journey_in_an_organization() {
    use laravel::model::create;
    use laravel_organization::Organization;

    let shop = per_dollar(1).await;
    let (acme, (ada, checkout)) = shop
        .on(0, async || -> laravel::Result<_> {
            let acme = create!(Organization {
                name: "Acme",
                owner_id: 1
            })
            .await?;
            let checked_out = acme.execute(check_out).await?;
            Ok((acme, checked_out))
        })
        .await
        .unwrap();
    assert_eq!(checkout.order.organization_id, acme.id);
    // As the webhook comes, in no organization.
    pay(&shop, &checkout).await;
    shop.on(0, async || {
        acme.execute(|| invoiced_earned_and_refunded(&shop, ada, &checkout))
            .await
    })
    .await
    .unwrap();
}
