//! Invoices: a paid order's invoice and each refund's credit note come to the cent of what the
//! gateway took or gave back, once each, whenever and however often the outbox delivers them.

#![cfg(all(feature = "invoices", feature = "stripe"))]

mod common;

use std::sync::Arc;
use std::time::Duration;

use common::{User, customer, delivered, delivered_again, failed, paid, recorded, usd};
use laravel::testing::prelude::*;
use laravel_invoices::{HasInvoices as _, Invoice, InvoiceKind, InvoiceLine, InvoiceStatus, Line};
use laravel_orders::prelude::{Address, NewLine, NewOrder, Order, Payment, ShippingMethod};
use laravel_orders::{OrderPaid, OrderRefunded};
use laravel_shop::{GatewayTax, prelude::*};
use tokio::sync::Notify;

/// The order's invoice.
async fn invoice_of(order: &Order) -> laravel::Result<Invoice> {
    Ok(Invoice::of_source("shop_orders", order.id)
        .await?
        .expect("the order's invoice"))
}

/// Each line's description, and its tax and total.
async fn lines(invoice: &Invoice) -> laravel::Result<Vec<(String, Money, Money)>> {
    let lines: Vec<InvoiceLine> = invoice.lines().order_by(InvoiceLine::id).get().await?;
    Ok(lines
        .into_iter()
        .map(|line| (line.description, line.tax, line.total))
        .collect())
}

/// How many invoices there are of `kind`.
async fn count(kind: InvoiceKind) -> laravel::Result<u64> {
    Invoice::query()
        .filter(Invoice::kind.eq(kind))
        .count()
        .await
}

#[tokio::test]
async fn invoices_a_paid_order_to_the_cent_of_what_it_took() {
    let shop = common::cluster(1).await;
    shop.on(0, async || -> laravel::Result<()> {
        let order = NewOrder::new()
            .email("ada@example.com")
            .line(NewLine::new("Mug", usd("8.50")).quantity(3))
            .line(NewLine::new("Teapot", usd("19.00")))
            .shipping(ShippingMethod::new("Standard", usd("4.99")))
            .bill_to(
                Address::new("GB")
                    .name("Ada Lovelace")
                    .line1("12 St James's Square")
                    .city("London")
                    .postcode("SW1Y 4JH"),
            );
        // 4.13 on 49.49 is 8.345%, which no line's share comes to evenly.
        let order = paid(&shop.apps[0], order, "4.13").await;
        delivered().await?;

        let invoice = invoice_of(&order).await?;
        let payment = ShopPayment::for_order(&order).await?.unwrap();
        assert_eq!(invoice.status, InvoiceStatus::Paid);
        assert_eq!(
            (invoice.subtotal, invoice.tax, invoice.total),
            (usd("49.49"), usd("4.13"), usd("53.62"))
        );
        assert_eq!(invoice.total, payment.total);
        assert_eq!(invoice.seller.name, "Test Shop");
        assert_eq!(invoice.buyer.name, "Ada Lovelace");
        assert_eq!(invoice.buyer.email.as_deref(), Some("ada@example.com"));
        assert_eq!(invoice.buyer.city.as_deref(), Some("London"));
        let taxes: Vec<_> = invoice
            .taxes
            .iter()
            .map(|tax| (tax.name.as_str(), tax.percent.as_str(), tax.amount))
            .collect();
        assert_eq!(taxes, [("Tax", "8.35", usd("4.13"))]);
        assert_eq!(
            lines(&invoice).await?,
            [
                ("Mug".to_owned(), usd("2.13"), usd("27.63")),
                ("Teapot".to_owned(), usd("1.58"), usd("20.58")),
                ("Standard".to_owned(), usd("0.42"), usd("5.41")),
            ]
        );

        delivered_again().await?;
        assert_eq!(count(InvoiceKind::Invoice).await?, 1);
        Ok(())
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn names_the_taxes_as_the_gateway_does_when_they_add_up() {
    let shop = common::cluster(1).await;
    shop.on(0, async || -> laravel::Result<()> {
        let lamp = NewOrder::new().line(NewLine::new("Lamp", usd("40.00")));
        let lamp = paid(&shop.apps[0], lamp, "8.60").await;
        shop.gateway.tax(
            common::payment(&lamp).await.session_id.unwrap(),
            vec![
                GatewayTax::new("VAT", "20", usd("8.00")),
                GatewayTax::new("City tax", "1.5", usd("0.60")),
            ],
        );
        // The gateway's 2.00 isn't the 2.15 the payment's tax was.
        let book = NewOrder::new().line(NewLine::new("Book", usd("10.00")));
        let book = paid(&shop.apps[0], book, "2.15").await;
        shop.gateway.tax(
            common::payment(&book).await.session_id.unwrap(),
            vec![GatewayTax::new("VAT", "20", usd("2.00"))],
        );
        delivered().await?;

        let taxes = async |order| -> laravel::Result<Vec<(String, String, Money)>> {
            let invoice = invoice_of(order).await?;
            Ok(invoice
                .taxes
                .iter()
                .map(|tax| (tax.name.clone(), tax.percent.clone(), tax.amount))
                .collect())
        };
        assert_eq!(
            taxes(&lamp).await?,
            [
                ("VAT".to_owned(), "20".to_owned(), usd("8.00")),
                ("City tax".to_owned(), "1.5".to_owned(), usd("0.60")),
            ]
        );
        assert_eq!(
            taxes(&book).await?,
            [("Tax".to_owned(), "21.5".to_owned(), usd("2.15"))]
        );
        assert_eq!(invoice_of(&lamp).await?.total, usd("48.60"));
        Ok(())
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn credits_each_refund_once_to_what_it_gave_back() {
    let shop = common::cluster(1).await;
    shop.on(0, async || -> laravel::Result<()> {
        let order = NewOrder::new()
            .line(
                NewLine::new("Sticker", usd("1.00"))
                    .quantity(3)
                    .discount(usd("0.01")),
            )
            .shipping(ShippingMethod::new("Post", usd("2.00")));
        let mut order = paid(&shop.apps[0], order, "0.50").await;
        let sticker = order.lines[0].id;
        let mut refunds = Vec::new();
        for _ in 0..3 {
            refunds.push(Shop::refund(&mut order).line(sticker, 1).await?);
        }
        refunds.push(Shop::refund(&mut order).amount(usd("2.20")).await?);
        delivered().await?;

        let invoice = invoice_of(&order).await?;
        let notes: Vec<Invoice> = invoice.credit_notes().order_by(Invoice::id).get().await?;
        let totals: Vec<Money> = notes.iter().map(|note| note.total).collect();
        assert_eq!(totals, [usd("1.09"), usd("1.09"), usd("1.11"), usd("2.20")]);
        for (note, refund) in notes.iter().zip(&refunds) {
            assert_eq!(note.kind, InvoiceKind::CreditNote);
            assert_eq!(note.credited_invoice_id, Some(invoice.id));
            assert_eq!(note.total, refund.amount);
        }
        let first: Vec<InvoiceLine> = notes[0].lines().get().await?;
        assert_eq!(
            (first[0].unit_price, first[0].discount, first[0].total),
            (usd("1.00"), usd("0.01"), usd("1.09"))
        );
        let last_unit: Vec<InvoiceLine> = notes[2].lines().get().await?;
        assert_eq!(last_unit[0].unit_price, usd("1.01"));
        assert_eq!(
            lines(&notes[3]).await?,
            [("Refund".to_owned(), usd("0.20"), usd("2.20"))]
        );
        assert_eq!(invoice_of(&order).await?.credited, usd("5.49"));

        delivered_again().await?;
        assert_eq!(count(InvoiceKind::CreditNote).await?, 4);
        Ok(())
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn credits_a_full_refund_with_its_shipping() {
    let shop = common::cluster(1).await;
    shop.on(0, async || -> laravel::Result<()> {
        let order = NewOrder::new()
            .line(NewLine::new("Mug", usd("8.50")).quantity(3))
            .shipping(ShippingMethod::new("Standard", usd("4.99")));
        let mut order = paid(&shop.apps[0], order, "2.44").await;
        Shop::refund(&mut order).all().await?;
        delivered().await?;

        let notes: Vec<Invoice> = invoice_of(&order).await?.credit_notes().get().await?;
        assert_eq!(notes.len(), 1);
        assert_eq!(notes[0].total, usd("32.93"));
        assert_eq!(
            lines(&notes[0]).await?,
            [
                ("Mug".to_owned(), usd("2.04"), usd("27.54")),
                ("Standard".to_owned(), usd("0.40"), usd("5.39")),
            ]
        );
        Ok(())
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn credits_a_refund_heard_before_its_invoice() {
    let shop = common::cluster(1).await;
    shop.on(0, async || -> laravel::Result<()> {
        let order = NewOrder::new().line(NewLine::new("Mug", usd("8.50")).quantity(2));
        let mut order = paid(&shop.apps[0], order, "1.70").await;
        let line = order.lines[0].id;
        Shop::refund(&mut order).line(line, 1).await?;
        let [heard_first] = recorded::<OrderRefunded>().await?.try_into().unwrap();
        let [paid] = recorded::<OrderPaid>().await?.try_into().unwrap();

        laravel::event::dispatch(heard_first.clone()).await?;
        assert_eq!(Invoice::query().count().await?, 0);
        // Heard without an error, so the outbox won't deliver it again: the invoice credits it.
        laravel::event::dispatch(paid).await?;

        let invoice = invoice_of(&order).await?;
        let notes: Vec<Invoice> = invoice.credit_notes().get().await?;
        assert_eq!(invoice.total, usd("18.70"));
        assert_eq!(notes.len(), 1);
        assert_eq!(notes[0].total, usd("9.35"));
        laravel::event::dispatch(heard_first).await?;
        assert_eq!(count(InvoiceKind::CreditNote).await?, 1);
        Ok(())
    })
    .await
    .unwrap();
}

/// A credit note issued on another server while a refund's is being issued stays in the invoice's
/// credited total, as on MySQL a transaction reads the rows as they were at its first read.
#[tokio::test(flavor = "multi_thread")]
async fn counts_a_credit_note_issued_meanwhile() {
    let shop = common::cluster(1).await;
    let (order, refunded) = shop
        .on(0, async || -> laravel::Result<_> {
            let mugs = NewOrder::new().line(NewLine::new("Mug", usd("8.50")).quantity(2));
            let mut order = paid(&shop.apps[0], mugs, "0").await;
            delivered().await?;
            let mug = order.lines[0].id;
            Shop::refund(&mut order).line(mug, 1).await?;
            let [refunded] = recorded::<OrderRefunded>().await?.try_into().unwrap();
            Ok((order, refunded))
        })
        .await
        .unwrap();

    let issuing = Arc::new(Notify::new());
    let results = shop
        .race(2, |i| {
            let (issuing, order, refunded) = (issuing.clone(), order.clone(), refunded.clone());
            Box::pin(async move {
                if i == 1 {
                    issuing.notified().await;
                    return laravel::event::dispatch(refunded).await;
                }
                laravel::db::transaction(async |_| {
                    let goodwill = Line::new("Goodwill", usd("1.00"));
                    invoice_of(&order).await?.credit().line(goodwill).await?;
                    issuing.notify_one();
                    // Held open as the refund's credit note starts.
                    tokio::time::sleep(Duration::from_millis(500)).await;
                    Ok(())
                })
                .await
            })
        })
        .await;
    results
        .into_iter()
        .collect::<laravel::Result<()>>()
        .unwrap();

    shop.on(0, async || -> laravel::Result<()> {
        assert_eq!(count(InvoiceKind::CreditNote).await?, 2);
        assert_eq!(invoice_of(&order).await?.credited, usd("9.50"));
        Ok(())
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn invoices_a_guest_by_email_or_as_a_guest() {
    let shop = common::cluster(1).await;
    shop.on(0, async || -> laravel::Result<()> {
        let mug = || NewLine::new("Mug", usd("8.50"));
        let emailed = NewOrder::new().email("guest@example.com").line(mug());
        let emailed = paid(&shop.apps[0], emailed, "0").await;
        let unknown = paid(&shop.apps[0], NewOrder::new().line(mug()), "0").await;
        delivered().await?;

        let emailed = invoice_of(&emailed).await?;
        assert_eq!(emailed.buyer.name, "guest@example.com");
        assert_eq!(emailed.buyer.email.as_deref(), Some("guest@example.com"));
        assert_eq!((emailed.buyer_type, emailed.buyer_id), (None, None));
        assert!(emailed.taxes.is_empty());
        assert_eq!(emailed.total, usd("8.50"));
        assert_eq!(invoice_of(&unknown).await?.buyer.name, "Guest");
        Ok(())
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn invoices_the_customer_who_paid_under_their_name() {
    let shop = common::cluster(1).await;
    shop.on(0, async || -> laravel::Result<()> {
        let ada = customer("ada@example.com").await?;
        let mug = NewOrder::new()
            .customer(ada)
            .email("ada@example.com")
            .line(NewLine::new("Mug", usd("8.50")));
        let order = paid(&shop.apps[0], mug, "0").await;
        delivered().await?;

        let invoice = invoice_of(&order).await?;
        assert_eq!(
            (invoice.buyer_type.as_deref(), invoice.buyer_id),
            (Some("users"), Some(ada))
        );
        assert_eq!(invoice.buyer.name, "ada");
        assert_eq!(invoice.buyer.email.as_deref(), Some("ada@example.com"));
        let ada: Option<User> = User::query().filter(User::id.eq(ada)).first().await?;
        assert_eq!(ada.expect("ada").invoices().count().await?, 1);
        Ok(())
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn credits_a_refund_once_its_money_has_gone() {
    let shop = common::cluster(1).await;
    let order = shop
        .on(0, async || -> laravel::Result<_> {
            let mugs = NewOrder::new().line(NewLine::new("Mug", usd("8.50")).quantity(2));
            let mut order = paid(&shop.apps[0], mugs, "0").await;
            delivered().await?;
            shop.gateway.throttle_refunds();
            let mug = order.lines[0].id;
            let throttled = Shop::refund(&mut order).line(mug, 1).await?;
            assert_eq!(throttled.status, ShopRefundStatus::Pending);
            delivered().await?;
            assert_eq!(
                count(InvoiceKind::CreditNote).await?,
                0,
                "not before the gateway takes it"
            );
            laravel_shop::testing::travel(1.hour()).await?;
            Ok(order)
        })
        .await
        .unwrap();

    (shop.apps[0].command("shop:sweep").await).assert_error_output_contains("sent 1 refunds");
    shop.on(0, async || -> laravel::Result<()> {
        delivered().await?;
        assert_eq!(count(InvoiceKind::CreditNote).await?, 1);

        shop.gateway.refuse_refunds("The charge was disputed");
        let mut order = common::reload(&order).await;
        let mug = order.lines[0].id;
        let refused = Shop::refund(&mut order).line(mug, 1).await?;
        assert_eq!(refused.status, ShopRefundStatus::Failed);
        delivered().await?;
        delivered_again().await?;
        assert_eq!(
            count(InvoiceKind::CreditNote).await?,
            1,
            "nor once it's refused"
        );
        assert_eq!(count(InvoiceKind::Invoice).await?, 1);
        Ok(())
    })
    .await
    .unwrap();
}

/// A refund the gateway took, then failed after its credit note, is billed again, once; a later
/// refund the order's invoice can't hold is credited on it and the re-billing invoice.
#[tokio::test]
async fn bills_again_a_refund_that_fails_after_its_credit_note() {
    let shop = common::cluster(1).await;
    let (ada, order, refund) = shop
        .on(0, async || -> laravel::Result<_> {
            let ada = customer("ada@example.com").await?;
            let mugs = NewOrder::new()
                .customer(ada)
                .line(NewLine::new("Mug", usd("10.00")).quantity(2));
            let mut order = paid(&shop.apps[0], mugs, "2.00").await;
            let refund = Shop::refund(&mut order).amount(usd("11.00")).await?;
            delivered().await?;
            Ok((ada, order, refund))
        })
        .await
        .unwrap();

    failed(&shop, &refund).await;
    shop.on(0, async || -> laravel::Result<()> {
        delivered().await?;
        let note = Invoice::of_source("shop_refunds", refund.id).await?;
        let note = note.expect("the refund's credit note");
        let rebilled = Invoice::of_source("shop_refunds_failed", refund.id).await?;
        let rebilled = rebilled.expect("the re-billing invoice");
        assert_eq!(
            (rebilled.kind, rebilled.status),
            (InvoiceKind::Invoice, InvoiceStatus::Paid)
        );
        assert_eq!((rebilled.total, rebilled.tax), (note.total, note.tax));
        assert_eq!(
            (rebilled.buyer_type.as_deref(), rebilled.buyer_id),
            (Some("users"), Some(ada))
        );
        assert_eq!(count(InvoiceKind::Invoice).await?, 2);

        // All 22.00 back: the 11.00 the invoice has left, and the 11.00 billed again.
        let mut order = common::reload(&order).await;
        let again = Shop::refund(&mut order).all().await?;
        delivered().await?;
        delivered_again().await?;
        let invoice = invoice_of(&order).await?;
        let credited = async |source, credited: &Invoice| -> laravel::Result<_> {
            let note = Invoice::of_source(source, again.id).await?.expect(source);
            assert_eq!(note.credited_invoice_id, Some(credited.id));
            Ok((note.total, note.tax))
        };
        assert_eq!(
            credited("shop_refunds", &invoice).await?,
            (usd("11.00"), usd("1.00"))
        );
        assert_eq!(
            credited("shop_refunds_2", &rebilled).await?,
            (usd("11.00"), usd("1.00"))
        );
        assert_eq!(invoice.credited, invoice.total);
        let rebilled = Invoice::of_source("shop_refunds_failed", refund.id).await?;
        assert_eq!(
            rebilled.map(|rebilled| rebilled.credited),
            Some(usd("11.00"))
        );
        assert_eq!(count(InvoiceKind::CreditNote).await?, 3);
        Ok(())
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn gives_no_invoice_to_an_order_paid_without_the_shop() {
    let shop = common::cluster(1).await;
    shop.on(0, async || -> laravel::Result<()> {
        let mut order =
            Order::place(NewOrder::new().line(NewLine::new("Mug", usd("8.50")))).await?;
        let total = order.total;
        order
            .mark_paid(Payment::new("bank", "transfer-1", total))
            .await?;
        // Heard without an error, so the outbox doesn't deliver it again and again.
        delivered().await?;
        assert_eq!(Invoice::query().count().await?, 0);
        Ok(())
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn shares_the_tax_over_more_lines_than_stripe_takes() {
    let shop = common::cluster(1).await;
    shop.on(0, async || -> laravel::Result<()> {
        // Stripe takes 100 lines, so the gateway sends these as 99 and one of the other two.
        let order = (0..101).fold(NewOrder::new(), |order, i| {
            order.line(NewLine::new(format!("Card {i}"), usd("1.00")))
        });
        let order = paid(&shop.apps[0], order, "8.33").await;
        delivered().await?;

        let invoice = invoice_of(&order).await?;
        let lines = lines(&invoice).await?;
        assert_eq!(lines.len(), 101);
        let taxes = Money::sum(lines.iter().map(|(_, tax, _)| *tax))?;
        assert_eq!(taxes, usd("8.33"));
        assert!(
            lines
                .iter()
                .all(|(_, tax, _)| *tax == usd("0.08") || *tax == usd("0.09"))
        );
        assert_eq!(invoice.total, usd("109.33"));
        Ok(())
    })
    .await
    .unwrap();
}

/// Without organizations, the shop has one seller, `INVOICES_SELLER_*`: without it no paid order
/// could be invoiced, so the app doesn't start.
#[cfg(not(feature = "organization"))]
#[tokio::test]
async fn refuses_to_start_without_a_seller() {
    for unset in ["", "  "] {
        let error = common::boot_with_env(&[("INVOICES_SELLER_NAME", unset)])
            .await
            .unwrap_err();
        assert!(
            matches!(common::error(&error), Error::Config { setting, .. } if setting == "INVOICES_SELLER_NAME"),
            "{error}"
        );
        assert!(error.to_string().contains("INVOICES_SELLER_*"), "{error}");
    }
}

/// With organizations, each sells its own orders, under its name and the details in its
/// settings, and numbers its invoices apart from the others' invoices.
#[cfg(feature = "organization")]
#[tokio::test]
async fn each_organization_invoices_its_own_orders() {
    use laravel::model::create;
    use laravel_organization::{HasSettings as _, Organization};

    let shop = common::cluster(1).await;
    shop.on(0, async || -> laravel::Result<()> {
        let mut invoices = Vec::new();
        for (name, tax_id) in [("Acme", Some("GB123456789")), ("Globex", None)] {
            let mut organization = create!(Organization {
                name: name,
                owner_id: 1
            })
            .await?;
            if let Some(tax_id) = tax_id {
                (organization.settings_mut())
                    .set("invoices", serde_json::json!({ "tax_id": tax_id }))
                    .await?;
            }
            let mug = NewOrder::new().line(NewLine::new("Mug", usd("8.50")));
            let order = (organization
                .execute(|| async { Ok(paid(&shop.apps[0], mug, "0").await) }))
            .await?;
            delivered().await?;
            let invoice = invoice_of(&order).await?;
            assert_eq!(invoice.organization_id, Some(organization.id));
            invoices.push(invoice);
        }
        let sellers: Vec<_> = (invoices.iter())
            .map(|invoice| {
                (
                    invoice.seller.name.as_str(),
                    invoice.seller.tax_id.as_deref(),
                )
            })
            .collect();
        assert_eq!(sellers, [("Acme", Some("GB123456789")), ("Globex", None)]);
        assert_eq!(invoices[0].number, invoices[1].number);
        Ok(())
    })
    .await
    .unwrap();
}
