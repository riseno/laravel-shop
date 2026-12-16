//! laravel-invoices: an invoice when an order is paid, a credit note for each refund once its
//! money has gone, and a paid re-billing invoice when it fails after that, each to the cent of
//! what the gateway took or gave back.

use laravel::container::Registrar;
use laravel::db;
use laravel::event::Event;
use laravel::model::update;
use laravel_currency::Money;
use laravel_invoices::{
    HasInvoices, IntoBuyer, Invoice, InvoiceStatus, InvoicesError, Line, Party, Tax,
};
use laravel_orders::{Order, OrderPaid, OrderRefundLine, OrderRefunded};

use crate::events::{self, RefundFailed, RefundSent};
use crate::integrations::customer;
use crate::integrations::organization::in_organization;
use crate::models::refunding::transaction;
use crate::payments::gateway;
use crate::{ShopPayment, ShopPaymentStatus, ShopRefund, ShopRefundStatus};

/// The table an order's invoice names as its source.
const ORDERS: &str = "shop_orders";
/// The table a refund's credit note names as its source: its first, when it's shared over the
/// order's invoices, and `shop_refunds_2` and on its others.
const REFUNDS: &str = "shop_refunds";
/// The table a failed refund's re-billing invoice names as its source.
const FAILED: &str = "shop_refunds_failed";

/// Listen for paid, refunded and failed orders, the invoice's buyer being the `U` whose key is
/// the order's customer id. The outboxes deliver each event at least once, on any server, in no
/// set order: an order gets one invoice, each refund its credit note once its money has gone,
/// even when it goes before the invoice is there, and each failed one a re-billing invoice.
pub(crate) fn register<U: HasInvoices>(app: &mut Registrar) {
    app.events()
        .listen(async |paid: Event<OrderPaid>| {
            in_organization(paid.organization_id, || invoice::<U>(&paid)).await?;
            Ok(())
        })
        .listen(async |refunded: Event<OrderRefunded>| {
            in_organization(refunded.organization_id, || refund(&refunded)).await?;
            Ok(())
        })
        // The shop's outbox has their organization current.
        .listen(async |sent: Event<RefundSent>| {
            let order = events::order(sent.order_id, sent.organization_id).await?;
            credit(&order, sent.refund_id).await
        })
        .listen(async |failed: Event<RefundFailed>| rebill::<U>(&failed).await);
}

/// The order's invoice, issued unless it has one and marked paid, then the credit notes of the
/// refunds whose money went before it.
async fn invoice<U: HasInvoices>(paid: &OrderPaid) -> laravel::Result<()> {
    let order = paid.order().await?;
    let invoice = match Invoice::of_source(ORDERS, order.id).await? {
        Some(invoice) => invoice,
        None => match issue::<U>(&order).await {
            Ok(Some(invoice)) => invoice,
            Ok(None) => return Ok(()),
            // Another server issued it as this one priced it.
            Err(error) if error.is_already_issued() => {
                Invoice::of_source(ORDERS, order.id).await?.ok_or(error)?
            }
            Err(error) => return Err(error),
        },
    };
    mark_paid(&invoice).await?;
    let refunds = ShopRefund::query()
        .filter(
            ShopRefund::order_id.eq(order.id)
                & ShopRefund::organization_id.eq(order.organization_id)
                & ShopRefund::status.eq(ShopRefundStatus::Refunded),
        )
        .order_by(ShopRefund::id)
        .get()
        .await?;
    for refund in &refunds {
        credit(&order, refund.id).await?;
    }
    Ok(())
}

/// The invoice of the order's lines, its shipping and the gateway's tax, which comes to what the
/// payment took, made out to its customer, or `None` for an order paid without the shop, whose
/// tax it doesn't know: the shop records its payment paid in the transaction that marks the
/// order paid.
async fn issue<U: HasInvoices>(order: &Order) -> laravel::Result<Option<Invoice>> {
    let payment = ShopPayment::for_order(order)
        .await?
        .filter(|payment| payment.status == ShopPaymentStatus::Paid);
    let Some(payment) = payment else {
        tracing::warn!(
            order = order.number,
            "An order paid without a shop payment gets no invoice, as the shop doesn't know its tax: take its payment with Shop::checkout, or issue its invoice with laravel-invoices"
        );
        return Ok(None);
    };
    let mut lines: Vec<(Line, Money)> = order
        .lines
        .iter()
        .map(|line| {
            let mut invoiced = Line::new(&line.title, line.unit_price).quantity(line.quantity);
            if !line.discount.is_zero() {
                invoiced = invoiced.discount(line.discount);
            }
            (invoiced, line.total)
        })
        .collect();
    if order.shipping.is_positive() {
        lines.push((Line::new(shipping(order), order.shipping), order.shipping));
    }
    let mut buyer = Customer(buyer(order, &payment), None);
    if let Some(customer) = customer::<U>(order).await? {
        let (details, model) = (&customer).into_buyer();
        if !details.name.trim().is_empty() {
            buyer.0.name = details.name;
        }
        buyer.1 = model;
    }
    let mut pending = Invoice::make()
        .currency(order.total.currency)
        .source(ORDERS, order.id)
        .buyer(buyer);
    // Its organization sells it, numbering its invoices apart; outside one, INVOICES_SELLER_*.
    #[cfg(feature = "organization")]
    if let Some(organization) = laravel_organization::Organization::current() {
        pending = pending.seller(&organization);
    }
    for (line, taxes) in taxed(lines, &taxes(&payment, order.total).await?)? {
        pending = pending.fixed_line(line, taxes);
    }
    pending.issue().await.map(Some)
}

/// The taxes the payment took, each with its amount: as the gateway names them when it can say
/// and they add up to the payment's tax, else one `Tax` at the rate the tax comes to of `pre_tax`.
async fn taxes(payment: &ShopPayment, pre_tax: Money) -> laravel::Result<Vec<(Tax, Money)>> {
    if payment.tax.is_zero() {
        return Ok(Vec::new());
    }
    if let Some(session) = &payment.session_id {
        let given = gateway().await?.taxes(session).await?;
        let adds_up = !given.is_empty()
            && given
                .iter()
                .all(|tax| tax.amount.currency == payment.tax.currency)
            && Money::sum(given.iter().map(|tax| tax.amount))? == payment.tax;
        if adds_up {
            return Ok(given
                .into_iter()
                .map(|tax| (Tax::new(tax.name, tax.percent.as_str()), tax.amount))
                .collect());
        }
    }
    Ok(vec![(
        Tax::new("Tax", rate(payment.tax, pre_tax).as_str()),
        payment.tax,
    )])
}

/// The credit note of the ShopRefund that records the refund, as a refund made in the gateway's
/// dashboard has gone already.
async fn refund(refunded: &OrderRefunded) -> laravel::Result<()> {
    let Some(refund) = ShopRefund::query()
        .filter(
            ShopRefund::order_refund_id.eq(refunded.refund_id)
                & ShopRefund::organization_id.eq(refunded.organization_id),
        )
        .first()
        .await?
    else {
        tracing::warn!(
            order = refunded.number,
            refund = refunded.refund_id,
            "An order refund the shop didn't make gets no credit note: refund with Shop::refund, which knows the tax"
        );
        return Ok(());
    };
    credit(&refunded.order().await?, refund.id).await
}

/// Refund `id`'s credit note once its money has gone, unless it has one: on the first of the
/// order's invoices that can hold it, else shared over them. Before the order's invoice is
/// there, the invoice's listener credits it.
async fn credit(order: &Order, id: i64) -> laravel::Result<()> {
    transaction(async |_| {
        lock_invoice(order).await?;
        let Some(refund) = locked(order.organization_id, id).await? else {
            return Ok(());
        };
        let Some(order_refund) = refund.order_refund_id else {
            return Ok(());
        };
        if refund.status != ShopRefundStatus::Refunded
            || Invoice::of_source(REFUNDS, refund.id).await?.is_some()
        {
            return Ok(());
        }
        let documents = documents(order).await?;
        if documents.is_empty() {
            tracing::info!(
                order = order.number,
                refund = refund.id,
                "A refund of an order with no invoice gets no credit note yet: it's credited when the order's invoice is issued, and an order paid before invoices were on gets none"
            );
            return Ok(());
        }
        let left = documents
            .iter()
            .map(Invoice::creditable)
            .collect::<Result<Vec<_>, _>>()?;
        match left
            .iter()
            .position(|left| left.amount >= refund.amount.amount)
        {
            Some(at) => detailed(&documents[at], order, &refund, order_refund).await,
            None => shared(&documents, &left, &refund).await,
        }
    })
    .await
}

/// Refund `id` as its row is now, its lock taken first, so its credit note, its failure and its
/// re-billing take turns on every server.
async fn locked(organization_id: i64, id: i64) -> laravel::Result<Option<ShopRefund>> {
    let row = ShopRefund::id.eq(id) & ShopRefund::organization_id.eq(organization_id);
    update!(ShopRefund::query().filter(row.clone()) { updated_at: laravel::now() }).await?;
    ShopRefund::query().filter(row).first().await
}

/// The order's invoice locked before the transaction reads anything, so the order's credit notes
/// take turns: a MySQL transaction reads the rows as they were at its first read, and
/// laravel-invoices locks the invoice it credits with an update that changes nothing, so a credit
/// note another server issued after that read would be lost from the invoice's credited total.
async fn lock_invoice(order: &Order) -> laravel::Result<()> {
    db::table("invoices")
        .filter(db::col("source_type").eq(ORDERS) & db::col("source_id").eq(order.id))
        .update(db::values! { status: db::col("status") })
        .await?;
    Ok(())
}

/// What the order's refunds are credited on, oldest first: its invoice, then the re-billing
/// invoices of its failed refunds. None when it has no invoice.
async fn documents(order: &Order) -> laravel::Result<Vec<Invoice>> {
    let Some(invoice) = Invoice::of_source(ORDERS, order.id).await? else {
        return Ok(Vec::new());
    };
    let failed: Vec<i64> = ShopRefund::query()
        .filter(
            ShopRefund::order_id.eq(order.id)
                & ShopRefund::organization_id.eq(order.organization_id)
                & ShopRefund::status.eq(ShopRefundStatus::Failed),
        )
        .get()
        .await?
        .iter()
        .map(|refund| refund.id)
        .collect();
    let mut documents = vec![invoice];
    if !failed.is_empty() {
        let rebilled = Invoice::query()
            .filter(Invoice::source_type.eq(FAILED) & Invoice::source_id.is_in(failed))
            .order_by(Invoice::id);
        documents.extend(rebilled.get().await?);
    }
    Ok(documents)
}

/// The refund's credit note on `document`: the order's lines at what the refund gave back of
/// each, the rest, such as shipping, on a line of its own, and its tax shared out as the
/// document's taxes were, so it comes to the refund's amount.
async fn detailed(
    document: &Invoice,
    order: &Order,
    refund: &ShopRefund,
    order_refund: i64,
) -> laravel::Result<()> {
    let pre_tax = refund.amount.subtract(refund.tax)?;
    let refunded = OrderRefundLine::query()
        .filter(
            OrderRefundLine::refund_id.eq(order_refund)
                & OrderRefundLine::organization_id.eq(order.organization_id),
        )
        .order_by(OrderRefundLine::id)
        .get()
        .await?;
    let mut lines = Vec::new();
    for refunded in &refunded {
        let Some(line) = order.line(refunded.order_line_id) else {
            continue;
        };
        let (quantity, share) = (refunded.quantity, refunded.amount);
        // A line's last unit carries the cents its total doesn't split evenly, which can be more
        // than its price.
        let unit = Money {
            amount: line
                .unit_price
                .amount
                .max((share.amount + quantity - 1) / quantity),
            ..share
        };
        let discount = unit.times(quantity)?.subtract(share)?;
        let mut credited = Line::new(&line.title, unit).quantity(quantity);
        if !discount.is_zero() {
            credited = credited.discount(discount);
        }
        lines.push((credited, share));
    }
    let rest = lines
        .iter()
        .try_fold(pre_tax, |rest, (_, share)| rest.subtract(*share))?;
    if rest.is_negative() {
        lines = vec![(Line::new("Refund", pre_tax), pre_tax)];
    } else if rest.is_positive() {
        let name = if lines.is_empty() || rest.amount > order.shipping.amount {
            "Refund".to_owned()
        } else {
            shipping(order)
        };
        lines.push((Line::new(name, rest), rest));
    }
    let mut note = document.credit().source(REFUNDS, refund.id);
    for (line, taxes) in taxed(lines, &shared_taxes(document, refund.tax, pre_tax)?)? {
        note = note.fixed_line(line, taxes);
    }
    note.await.map(drop)
}

/// The refund shared over `documents` in order, each giving back what it has `left`, on a
/// `Refund` line with its share of the tax: when no one of them can hold it, such as a refund of
/// all of an order whose earlier refund failed after its credit note.
async fn shared(documents: &[Invoice], left: &[Money], refund: &ShopRefund) -> laravel::Result<()> {
    let mut rest = refund.amount;
    let mut parts = Vec::new();
    for (document, left) in documents.iter().zip(left) {
        let part = Money::min([*left, rest])?;
        if part.is_positive() {
            parts.push((document, part));
            rest = rest.subtract(part)?;
        }
    }
    // A re-billing invoice not issued yet: its refund's failure comes again.
    if rest.is_positive() {
        return Err(laravel::Error::msg(format!(
            "shop refund {} is {rest} more than its order's invoices have left to credit",
            refund.id
        )));
    }
    let taxes = refund
        .tax
        .allocate(&ratios(parts.iter().map(|(_, part)| *part)))?;
    for (at, ((document, part), tax)) in parts.into_iter().zip(taxes).enumerate() {
        let pre_tax = part.subtract(tax)?;
        let line = vec![(Line::new("Refund", pre_tax), pre_tax)];
        let mut note = document.credit().source(source(at), refund.id);
        for (line, taxes) in taxed(line, &shared_taxes(document, tax, pre_tax)?)? {
            note = note.fixed_line(line, taxes);
        }
        note.await?;
    }
    Ok(())
}

/// The source table of a refund's credit note `at` its place among them.
fn source(at: usize) -> String {
    match at {
        0 => REFUNDS.to_owned(),
        _ => format!("{REFUNDS}_{}", at + 1),
    }
}

/// `tax` shared out as `document`'s taxes were, else one `Tax` at the rate it comes to of
/// `pre_tax`.
fn shared_taxes(
    document: &Invoice,
    tax: Money,
    pre_tax: Money,
) -> laravel::Result<Vec<(Tax, Money)>> {
    if tax.is_zero() {
        return Ok(Vec::new());
    }
    if document.taxes.is_empty() {
        return Ok(vec![(Tax::new("Tax", rate(tax, pre_tax).as_str()), tax)]);
    }
    let shares = tax.allocate(&ratios(document.taxes.iter().map(|tax| tax.amount)))?;
    Ok(document
        .taxes
        .iter()
        .zip(shares)
        .map(|(tax, share)| {
            let credited = Tax {
                name: tax.name.clone(),
                percent: tax.percent.clone(),
                inclusive: tax.inclusive,
            };
            (credited, share)
        })
        .collect())
}

/// A paid re-billing invoice of what the failed refund's credit notes gave back, once: the money
/// never went, and the notes stay, as laravel-invoices voids none.
async fn rebill<U: HasInvoices>(failed: &RefundFailed) -> laravel::Result<()> {
    transaction(async |_| {
        let Some(refund) = locked(failed.organization_id, failed.refund_id).await? else {
            return Ok(());
        };
        if refund.status != ShopRefundStatus::Failed
            || Invoice::of_source(FAILED, refund.id).await?.is_some()
        {
            return Ok(());
        }
        let mut notes = Vec::new();
        while let Some(note) = Invoice::of_source(&source(notes.len()), refund.id).await? {
            notes.push(note);
        }
        let Some(first) = notes.first() else {
            return Ok(());
        };
        let model = first
            .buyer_id
            .filter(|_| first.buyer_type.as_deref() == Some(U::META.table))
            .map(|id| (U::META.table, id));
        let named: Vec<String> = notes.iter().map(Invoice::name).collect();
        let mut pending = Invoice::make()
            .currency(first.currency())
            .source(FAILED, refund.id)
            .buyer(Customer(first.buyer.clone(), model))
            .seller(first.seller.clone())
            .notes(format!(
                "The refund {} credited failed, so it's billed again",
                named.join(", ")
            ));
        if let Some(organization) = first.organization_id {
            pending = pending.organization(organization);
        }
        for note in &notes {
            for line in note.lines().get().await? {
                let taxes: Vec<Money> = line.taxes.iter().map(|tax| tax.amount).collect();
                pending = pending.fixed_line(line.to_line(), taxes);
            }
        }
        mark_paid(&pending.issue().await?).await
    })
    .await
}

/// Mark the invoice paid, unless it is.
async fn mark_paid(invoice: &Invoice) -> laravel::Result<()> {
    if invoice.status == InvoiceStatus::Issued
        && let Err(error) = invoice.mark_paid().await
        && !error.is_already_paid()
    {
        return Err(error);
    }
    Ok(())
}

/// Each line with every tax, and its share of each tax's amount by what it comes to, so the
/// shares add up to the tax to the cent.
fn taxed(
    lines: Vec<(Line, Money)>,
    taxes: &[(Tax, Money)],
) -> laravel::Result<Vec<(Line, Vec<Money>)>> {
    let ratios = ratios(lines.iter().map(|(_, amount)| *amount));
    let shares = taxes
        .iter()
        .map(|(_, amount)| amount.allocate(&ratios))
        .collect::<Result<Vec<_>, _>>()?;
    Ok(lines
        .into_iter()
        .enumerate()
        .map(|(at, (mut line, _))| {
            for (tax, _) in taxes {
                line = line.tax(tax.clone());
            }
            (line, shares.iter().map(|share| share[at]).collect())
        })
        .collect())
}

/// The amounts as ratios to share by, evenly when they're all nothing.
fn ratios(amounts: impl Iterator<Item = Money>) -> Vec<u64> {
    let ratios: Vec<u64> = amounts
        .map(|amount| u64::try_from(amount.amount).unwrap_or(0))
        .collect();
    if ratios.iter().all(|&ratio| ratio == 0) {
        return vec![1; ratios.len()];
    }
    ratios
}

/// What `tax` is of `pre_tax`, in percent to two places, such as `8.25`, at most `100` as an
/// invoice's taxes are: the amounts carry the cents.
fn rate(tax: Money, pre_tax: Money) -> String {
    if pre_tax.amount <= 0 {
        return "0".to_owned();
    }
    let (tax, pre_tax) = (i128::from(tax.amount), i128::from(pre_tax.amount));
    let hundredths = ((tax * 10_000 + pre_tax / 2) / pre_tax).min(10_000);
    format!("{}.{:02}", hundredths / 100, hundredths % 100)
}

/// The order's shipping line's name: its method's service, or `Shipping`.
fn shipping(order: &Order) -> String {
    order
        .shipping_method
        .as_ref()
        .map_or_else(|| "Shipping".to_owned(), |method| method.service.clone())
}

/// Who the order's invoiced to: its billing name, else its email, else `Guest`, with the email
/// and the billing address.
fn buyer(order: &Order, payment: &ShopPayment) -> Party {
    let email = order.email.clone().or_else(|| payment.email.clone());
    let address = order.billing_address.as_deref();
    let name = address
        .and_then(|address| address.name.clone())
        .or_else(|| email.clone())
        .unwrap_or_else(|| "Guest".to_owned());
    let Some(address) = address else {
        return Party {
            email,
            ..Party::new(name)
        };
    };
    Party {
        address: [&address.line1, &address.line2]
            .into_iter()
            .flatten()
            .cloned()
            .collect(),
        city: address.city.clone(),
        postcode: address.postcode.clone(),
        region: address.region.clone(),
        country: Some(address.country.clone()),
        email,
        ..Party::new(name)
    }
}

/// An invoice's buyer: the details it shows, and the model it's made out to, if any, so that
/// model's `invoices()` finds it.
struct Customer(Party, Option<(&'static str, i64)>);

impl IntoBuyer for Customer {
    fn into_buyer(self) -> (Party, Option<(&'static str, i64)>) {
        (self.0, self.1)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn usd(amount: &str) -> Money {
        Money::of(amount, "USD").unwrap()
    }

    #[test]
    fn rate_is_what_the_tax_comes_to_in_hundredths_of_a_percent() {
        assert_eq!(rate(usd("8.25"), usd("100.00")), "8.25");
        assert_eq!(rate(usd("1.00"), usd("3.00")), "33.33");
        assert_eq!(rate(usd("2.00"), usd("3.00")), "66.67");
        assert_eq!(rate(usd("0.07"), usd("1.00")), "7.00");
        assert_eq!(rate(usd("5.00"), usd("1.00")), "100.00");
        assert_eq!(rate(usd("1.00"), usd("0.00")), "0");
    }

    #[test]
    fn ratios_share_evenly_when_every_amount_is_nothing() {
        assert_eq!(ratios([usd("1.50"), usd("0")].into_iter()), [150, 0]);
        assert_eq!(ratios([usd("0"), usd("0")].into_iter()), [1, 1]);
    }

    #[test]
    fn a_refunds_further_credit_notes_are_numbered_from_2() {
        assert_eq!(source(0), "shop_refunds");
        assert_eq!(source(1), "shop_refunds_2");
    }
}
