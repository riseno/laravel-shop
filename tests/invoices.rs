//! Invoices: a paid order's invoice and each refund's credit note come to the cent of what the
//! gateway took or gave back, once each, whenever and however often the outbox delivers them.

#![cfg(feature = "invoices")]

mod common;
mod paying;

use common::usd;
use laravel_invoices::{Invoice, InvoiceKind, InvoiceLine, InvoiceStatus};
use laravel_orders::prelude::{Address, NewLine, NewOrder, Order, Payment, ShippingMethod};
use laravel_orders::{OrderPaid, OrderRefunded};
use laravel_shop::{GatewayTax, prelude::*};
use paying::{delivered, delivered_again, paid, recorded, refunded, session};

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
        let order = paid(order, "4.13").await?;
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
        let lamp = paid(
            NewOrder::new().line(NewLine::new("Lamp", usd("40.00"))),
            "8.60",
        )
        .await?;
        shop.gateway.tax(
            session(&lamp),
            vec![
                GatewayTax::new("VAT", "20", usd("8.00")),
                GatewayTax::new("City tax", "1.5", usd("0.60")),
            ],
        );
        // The gateway's 2.00 isn't the 2.15 the payment's tax was.
        let book = paid(
            NewOrder::new().line(NewLine::new("Book", usd("10.00"))),
            "2.15",
        )
        .await?;
        shop.gateway.tax(
            session(&book),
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
        let mut order = paid(order, "0.50").await?;
        let sticker = order.lines[0].id;
        let mut refunds = Vec::new();
        for i in 0..3 {
            let refund = order.refund(format!("re_{i}")).line(sticker, 1).await?;
            refunds.push(refunded(&refund, "0.10").await?);
        }
        let refund = order.refund("re_rest").amount(usd("2.00")).await?;
        refunds.push(refunded(&refund, "0.20").await?);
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
        let mut order = paid(order, "2.44").await?;
        let refund = order.refund("re_all").all().await?;
        refunded(&refund, "2.44").await?;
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
        let mut order = paid(order, "1.70").await?;
        let line = order.lines[0].id;
        let refund = order.refund("re_1").line(line, 1).await?;
        refunded(&refund, "0.85").await?;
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

#[tokio::test]
async fn invoices_a_guest_by_email_or_as_a_guest() {
    let shop = common::cluster(1).await;
    shop.on(0, async || -> laravel::Result<()> {
        let mug = || NewLine::new("Mug", usd("8.50"));
        let emailed = paid(NewOrder::new().email("guest@example.com").line(mug()), "0").await?;
        let unknown = paid(NewOrder::new().line(mug()), "0").await?;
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
        let order = paid(order, "8.33").await?;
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
