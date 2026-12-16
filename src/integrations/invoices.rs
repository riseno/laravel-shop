//! laravel-invoices: an invoice when an order is paid, and a credit note for each refund, each
//! to the cent of what the gateway took or gave back.

use laravel::container::Registrar;
use laravel::event::Event;
use laravel_currency::Money;
use laravel_invoices::{Invoice, InvoiceStatus, InvoicesError, Line, Party, Tax};
use laravel_orders::{Order, OrderPaid, OrderRefundLine, OrderRefunded};

use crate::integrations::organization::in_organization;
use crate::payments::gateway;
use crate::{ShopPayment, ShopPaymentStatus, ShopRefund};

/// The table an order's invoice names as its source.
const ORDERS: &str = "shop_orders";
/// The table a refund's credit note names as its source.
const REFUNDS: &str = "shop_refunds";

/// Listen for paid and refunded orders. The outbox delivers each event at least once, on any
/// server, in no set order: an order gets one invoice, and each refund one credit note, even when
/// its refund is heard first.
pub(crate) fn register(app: &mut Registrar) {
    app.events()
        .listen(async |paid: Event<OrderPaid>| {
            in_organization(paid.organization_id, || invoice(&paid)).await?;
            Ok(())
        })
        .listen(async |refunded: Event<OrderRefunded>| {
            in_organization(refunded.organization_id, || refund(&refunded)).await?;
            Ok(())
        });
}

/// The order's invoice, issued unless it has one and marked paid, then the credit notes of the
/// refunds heard before it.
async fn invoice(paid: &OrderPaid) -> laravel::Result<()> {
    let order = paid.order().await?;
    let invoice = match Invoice::of_source(ORDERS, order.id).await? {
        Some(invoice) => invoice,
        None => match issue(&order).await {
            Ok(Some(invoice)) => invoice,
            Ok(None) => return Ok(()),
            // Another server issued it as this one priced it.
            Err(error) if error.is_already_issued() => {
                Invoice::of_source(ORDERS, order.id).await?.ok_or(error)?
            }
            Err(error) => return Err(error),
        },
    };
    if invoice.status == InvoiceStatus::Issued
        && let Err(error) = invoice.mark_paid().await
        && !error.is_already_paid()
    {
        return Err(error);
    }
    // A refund heard before the invoice was there found none to credit, and its ShopRefund
    // committed before its event did, so it's here.
    let refunds = ShopRefund::query()
        .filter(
            ShopRefund::order_id.eq(order.id)
                & ShopRefund::organization_id.eq(order.organization_id)
                & ShopRefund::order_refund_id.is_not_null(),
        )
        .order_by(ShopRefund::id)
        .get()
        .await?;
    for refund in &refunds {
        credit(&invoice, &order, refund).await?;
    }
    Ok(())
}

/// The invoice of the order's lines, its shipping and the gateway's tax, which comes to what the
/// payment took, or `None` for an order paid without the shop, whose tax it doesn't know: the
/// shop records its payment paid in the transaction that marks the order paid.
async fn issue(order: &Order) -> laravel::Result<Option<Invoice>> {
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
    let mut pending = Invoice::make()
        .currency(order.total.currency)
        .source(ORDERS, order.id)
        .buyer(buyer(order, &payment));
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

/// The credit note of the ShopRefund that records the refund, once the order's invoice is there:
/// before it, the invoice's listener credits the refund.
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
    let Some(invoice) = Invoice::of_source(ORDERS, refunded.order_id).await? else {
        tracing::info!(
            order = refunded.number,
            refund = refunded.refund_id,
            "A refund of an order with no invoice gets no credit note yet: it's credited when the order's invoice is issued, and an order paid before invoices were on gets none"
        );
        return Ok(());
    };
    credit(&invoice, &refunded.order().await?, &refund).await
}

/// The refund's credit note, unless it has one: the order's lines at what the refund gave back of
/// each, the rest, such as shipping, on a line of its own, and its tax shared out as the
/// invoice's taxes were, so it comes to the refund's amount.
async fn credit(invoice: &Invoice, order: &Order, refund: &ShopRefund) -> laravel::Result<()> {
    let Some(order_refund) = refund.order_refund_id else {
        return Ok(());
    };
    if Invoice::of_source(REFUNDS, refund.id).await?.is_some() {
        return Ok(());
    }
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
    let taxes = if refund.tax.is_zero() {
        Vec::new()
    } else if invoice.taxes.is_empty() {
        vec![(
            Tax::new("Tax", rate(refund.tax, pre_tax).as_str()),
            refund.tax,
        )]
    } else {
        let shares = refund
            .tax
            .allocate(&ratios(invoice.taxes.iter().map(|tax| tax.amount)))?;
        invoice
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
            .collect()
    };
    let mut note = invoice.credit().source(REFUNDS, refund.id);
    for (line, taxes) in taxed(lines, &taxes)? {
        note = note.fixed_line(line, taxes);
    }
    match note.await {
        // Another server credited it as this one shared it out.
        Err(error) if !error.is_already_issued() => Err(error),
        _ => Ok(()),
    }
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
}
