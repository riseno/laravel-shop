//! Refunds through the gateway, recorded on the order with their share of the tax.

use std::future::{Future, IntoFuture};
use std::pin::Pin;

use laravel::db::{self, Transaction, col, values};
use laravel::model::{create, update};
use laravel::time::Timestamp;
use laravel_currency::{Money, Rounding};
use laravel_orders::{Order, OrderError};

use crate::integrations::organization::{in_organization, unscoped};
use crate::models::clock;
use crate::payments::{LEASE, backoff, gateway};
use crate::{
    Error, Shop, ShopPayment, ShopPaymentStatus, ShopRefund, ShopRefundKind, ShopRefundStatus,
};

/// How many times a payment's transaction runs when the database cancels it for a deadlock.
const ATTEMPTS: u32 = 5;

/// How many refunds a sweep sends.
const BATCH: u64 = 100;

impl Shop {
    /// Refunds the order through its gateway, and records it on the order: what the lines or the
    /// amount come to, with their share of the tax. Never more than was paid, even when two
    /// refunds run at once.
    ///
    /// The refund is recorded first, then sent. When the gateway doesn't take it, it comes back
    /// [`Pending`](ShopRefundStatus::Pending), and `shop:sweep` sends it again.
    ///
    /// ```no_run
    /// use laravel_shop::prelude::*;
    ///
    /// # async fn example(mut order: laravel_orders::Order, line: i64) -> laravel::Result<()> {
    /// Shop::refund(&mut order).line(line, 1).restock().because("Arrived damaged").await?;
    /// # Ok(()) }
    /// ```
    ///
    /// # Errors
    ///
    /// - laravel-orders' `NotPaid` when the order hasn't been paid through the shop.
    /// - Its `RefundTooLarge` when it's more than is left, whose `refundable` is what's left of
    ///   the payment, tax included.
    /// - Its `Invalid` or `LineNotFound` when the lines, the amount or the reason can't be
    ///   refunded, as its message says.
    /// - [`Error::Money`] when the amount is in another currency than the order's.
    /// - When the database can't be written.
    pub fn refund(order: &mut Order) -> PendingShopRefund<'_> {
        PendingShopRefund {
            order,
            lines: Vec::new(),
            amount: None,
            all: false,
            restock: false,
            reason: None,
        }
    }
}

/// A refund, run when awaited. See [`Shop::refund`].
#[derive(Debug)]
#[must_use = "a refund does nothing until it's awaited"]
pub struct PendingShopRefund<'a> {
    order: &'a mut Order,
    lines: Vec<(i64, i64)>,
    amount: Option<Money>,
    all: bool,
    restock: bool,
    reason: Option<String>,
}

impl PendingShopRefund<'_> {
    /// `quantity` units of line `line`: their price plus their tax.
    ///
    /// ```no_run
    /// # async fn example(mut order: laravel_orders::Order, line: i64) -> laravel::Result<()> {
    /// laravel_shop::Shop::refund(&mut order).line(line, 1).await?;
    /// # Ok(()) }
    /// ```
    pub fn line(mut self, line: i64, quantity: i64) -> Self {
        self.lines.push((line, quantity));
        self
    }

    /// `amount` back to the customer, tax included.
    ///
    /// ```no_run
    /// use laravel_shop::prelude::*;
    ///
    /// # async fn example(mut order: laravel_orders::Order) -> laravel::Result<()> {
    /// Shop::refund(&mut order).amount(Money::of("5.00", "USD")?).await?;
    /// # Ok(()) }
    /// ```
    pub fn amount(mut self, amount: Money) -> Self {
        self.amount = Some(amount);
        self
    }

    /// All that's left.
    ///
    /// ```no_run
    /// # async fn example(mut order: laravel_orders::Order) -> laravel::Result<()> {
    /// laravel_shop::Shop::refund(&mut order).all().await?;
    /// # Ok(()) }
    /// ```
    pub fn all(mut self) -> Self {
        self.all = true;
        self
    }

    /// Puts the refunded lines' units back in stock, as laravel-orders' `restock` does.
    ///
    /// ```no_run
    /// # async fn example(mut order: laravel_orders::Order, line: i64) -> laravel::Result<()> {
    /// laravel_shop::Shop::refund(&mut order).line(line, 1).restock().await?;
    /// # Ok(()) }
    /// ```
    pub fn restock(mut self) -> Self {
        self.restock = true;
        self
    }

    /// Why, for the order's history.
    ///
    /// ```no_run
    /// # async fn example(mut order: laravel_orders::Order) -> laravel::Result<()> {
    /// laravel_shop::Shop::refund(&mut order).all().because("Arrived damaged").await?;
    /// # Ok(()) }
    /// ```
    pub fn because(mut self, reason: impl Into<String>) -> Self {
        self.reason = Some(reason.into());
        self
    }
}

impl<'a> IntoFuture for PendingShopRefund<'a> {
    type Output = laravel::Result<ShopRefund>;
    type IntoFuture = Pin<Box<dyn Future<Output = Self::Output> + Send + 'a>>;

    fn into_future(self) -> Self::IntoFuture {
        let Self {
            order: target,
            lines,
            amount,
            all,
            restock,
            reason,
        } = self;
        Box::pin(async move {
            let paid = ShopPayment::for_order(target)
                .await?
                .filter(|payment| payment.status == ShopPaymentStatus::Paid)
                .ok_or(laravel_orders::Error::NotPaid)?;
            let reference = format!("shop_{}", laravel::str::ulid());
            let (id, order) = transaction(async move |tx| {
                let (payment, mut order) = lock_payment(&paid).await?;
                let refundable = payment.refundable().map_err(Error::from)?;
                let too_large =
                    || laravel::Error::from(laravel_orders::Error::RefundTooLarge { refundable });
                let mut recording = order.refund(reference.as_str());
                for &(line, quantity) in &lines {
                    recording = recording.line(line, quantity);
                }
                if all {
                    recording = recording.all();
                }
                if restock {
                    recording = recording.restock();
                }
                if let Some(reason) = &reason {
                    recording = recording.because(reason);
                }
                // The amount is tax included, and laravel-orders' order has no tax: it records
                // what's left once the amount's share of the tax is out. laravel-orders refuses
                // an amount of zero or less.
                if let Some(amount) = amount {
                    recording = recording.amount(if amount.is_positive() {
                        if amount.greater_than(refundable).map_err(Error::from)? {
                            return Err(too_large());
                        }
                        let tax = tax_share(&payment, amount, true).map_err(Error::from)?;
                        amount.subtract(tax).map_err(Error::from)?
                    } else {
                        amount
                    });
                }
                let recorded = recording.await.map_err(|error| {
                    if error.is_refund_too_large() {
                        too_large()
                    } else {
                        error
                    }
                })?;
                let tax = match amount {
                    Some(amount) => amount.subtract(recorded.amount),
                    None => tax_share(&payment, recorded.amount, false),
                }
                .map_err(Error::from)?;
                let refund = create!(ShopRefund {
                    organization_id: payment.organization_id,
                    order_id: payment.order_id,
                    shop_payment_id: payment.id,
                    order_refund_id: Some(recorded.id),
                    kind: ShopRefundKind::Refund,
                    amount: recorded.amount.add(tax).map_err(Error::from)?,
                    tax,
                    attempts: 0,
                })
                .await?;
                add_refunded(&payment, refund.amount, tax).await?;
                send_after_commit(tx, &refund).await?;
                Ok((refund.id, order))
            })
            .await?;
            *target = order;
            ShopRefund::query()
                .filter(
                    ShopRefund::id.eq(id) & ShopRefund::organization_id.eq(target.organization_id),
                )
                .first()
                .await?
                .ok_or_else(|| laravel::Error::msg(format!("shop refund {id} disappeared")))
        })
    }
}

/// Runs `body` in a transaction, and again when the database cancels it for a deadlock. The
/// body is boxed, as each of the transaction's layers would copy it onto the stack of a debug
/// build, and a 2 MB thread's runs out.
pub(crate) async fn transaction<T>(
    body: impl AsyncFnOnce(&mut Transaction<'_>) -> laravel::Result<T> + Clone,
) -> laravel::Result<T> {
    db::transaction_with_attempts(ATTEMPTS, async move |tx: &mut Transaction<'_>| {
        Box::pin(body(tx)).await
    })
    .await
}

/// Locks the payment's row, then its order's, and reads both as they are now, the order without
/// its lines. Every change to a payment takes these locks in this order, so changes take turns
/// on every server. The locks are writes, not `lock_for_update` reads, as MySQL's snapshot of a
/// transaction starts at its first read, and a read before the locks could miss the last change.
pub(crate) async fn lock_payment(payment: &ShopPayment) -> laravel::Result<(ShopPayment, Order)> {
    let row =
        ShopPayment::id.eq(payment.id) & ShopPayment::organization_id.eq(payment.organization_id);
    let order = Order::id.eq(payment.order_id) & Order::organization_id.eq(payment.organization_id);
    update!(ShopPayment::query().filter(row.clone()) { updated_at: laravel::now() }).await?;
    update!(Order::query().filter(order.clone()) { updated_at: laravel::now() }).await?;
    let gone = || {
        laravel::Error::msg(format!(
            "shop payment {} or its order disappeared",
            payment.id
        ))
    };
    Ok((
        ShopPayment::query()
            .filter(row)
            .first()
            .await?
            .ok_or_else(gone)?,
        Order::query()
            .filter(order)
            .first()
            .await?
            .ok_or_else(gone)?,
    ))
}

/// Adds `amount`, `tax` of it, to what's been refunded of `payment`, locked and as it is now.
pub(crate) async fn add_refunded(
    payment: &ShopPayment,
    amount: Money,
    tax: Money,
) -> laravel::Result<()> {
    update!(ShopPayment::query().filter(
        ShopPayment::id.eq(payment.id) & ShopPayment::organization_id.eq(payment.organization_id)
    ) {
        refunded: payment.refunded.add(amount).map_err(Error::from)?,
        tax_refunded: payment.tax_refunded.add(tax).map_err(Error::from)?,
    })
    .await?;
    Ok(())
}

/// The tax in `part` of what's left of `payment`: `part` is tax included, or, without
/// `with_tax`, what laravel-orders recorded before tax. Its share of the payment's tax, rounded,
/// and the last refund takes what's left of the tax.
pub(crate) fn tax_share(
    payment: &ShopPayment,
    part: Money,
    with_tax: bool,
) -> Result<Money, laravel_currency::Error> {
    let tax_left = payment.tax.subtract(payment.tax_refunded)?;
    let left = payment.refundable()?;
    let (whole, rest) = if with_tax {
        (payment.total, left.subtract(part)?)
    } else {
        let before_tax = left.subtract(tax_left)?;
        (
            payment.total.subtract(payment.tax)?,
            before_tax.subtract(part)?,
        )
    };
    if whole.is_zero() || !rest.is_positive() {
        return Ok(tax_left);
    }
    let share = part
        .exact()
        .multiply(payment.tax.amount)
        .divide(whole.amount)
        .round(Rounding::HalfUp)?;
    let share = Money::min([share, tax_left])?;
    // What a tax-included part leaves can't be less than the tax it leaves.
    if with_tax {
        Money::max([share, tax_left.subtract(rest)?])
    } else {
        Ok(share)
    }
}

/// Sends `refund` once the transaction commits. A failure is logged and left for `shop:sweep`,
/// as the refund is recorded either way.
pub(crate) async fn send_after_commit(
    tx: &Transaction<'_>,
    refund: &ShopRefund,
) -> laravel::Result<()> {
    let (id, organization_id) = (refund.id, refund.organization_id);
    tx.after_commit(move || async move {
        if let Err(error) = send(id, organization_id).await {
            tracing::warn!(refund = id, %error, "A refund couldn't be sent: shop:sweep sends it again");
        }
        Ok(())
    })
    .await
}

/// Sends refund `id` to the gateway under a lease: whether the gateway took it. `false` too when
/// another server has it, or it's sent. A refusal is kept on the refund, and `shop:sweep` sends
/// it again after a backoff.
async fn send(id: i64, organization_id: i64) -> laravel::Result<bool> {
    let row = db::table("shop_refunds")
        .filter(col("id").eq(id) & col("organization_id").eq(organization_id));
    let claimed = row
        .clone()
        .filter(col("status").eq(ShopRefundStatus::Pending))
        .filter(col("locked_until").is_null() | col("locked_until").le(clock::now()?))
        .update(values! { locked_until: clock::later(LEASE)?, attempts: col("attempts") + 1 })
        .await?;
    if claimed == 0 {
        return Ok(false);
    }
    let gone = || laravel::Error::msg(format!("shop refund {id} or its payment disappeared"));
    let refund = ShopRefund::query()
        .filter(ShopRefund::id.eq(id) & ShopRefund::organization_id.eq(organization_id))
        .first()
        .await?
        .ok_or_else(gone)?;
    let payment = ShopPayment::query()
        .filter(
            ShopPayment::id.eq(refund.shop_payment_id)
                & ShopPayment::organization_id.eq(organization_id),
        )
        .first()
        .await?
        .ok_or_else(gone)?;
    let key = format!("shop-refund-{id}");
    match gateway()
        .await?
        .refund(&payment, &refund.amount, &key)
        .await
    {
        Ok(gateway_refund_id) => {
            row.update(values! {
                status: ShopRefundStatus::Refunded,
                gateway_refund_id: gateway_refund_id,
                last_error: None::<String>,
                locked_until: None::<Timestamp>,
                updated_at: laravel::now(),
            })
            .await?;
            Ok(true)
        }
        Err(error) => {
            tracing::warn!(refund = id, %error, "The gateway didn't take a refund: shop:sweep sends it again");
            row.update(values! {
                last_error: error.to_string(),
                locked_until: clock::later(backoff(refund.attempts))?,
            })
            .await?;
            Ok(false)
        }
    }
}

/// Sends the refunds the gateway hasn't taken yet, whose lease is free: how many it sent. One
/// just recorded is its server's to send.
pub(crate) async fn send_due() -> laravel::Result<u64> {
    let due: Vec<(i64, i64)> = unscoped(
        db::table("shop_refunds")
            .select(["id", "organization_id"])
            .filter(col("status").eq(ShopRefundStatus::Pending))
            .filter(col("locked_until").is_null() | col("locked_until").le(clock::now()?))
            .filter(col("attempts").gt(0) | col("created_at").le(clock::later(-LEASE)?))
            .order_by("id")
            .limit(BATCH)
            .get(),
    )
    .await?;
    let mut sent = 0;
    for (id, organization_id) in due {
        match in_organization(organization_id, || send(id, organization_id)).await? {
            Some(true) => sent += 1,
            Some(false) => {}
            // Out of the way of the next sweeps, which would take it first every time.
            None => {
                tracing::warn!(
                    refund = id,
                    organization = organization_id,
                    "A refund's organization is gone, so it wasn't sent"
                );
                unscoped(
                    db::table("shop_refunds")
                        .filter(col("id").eq(id) & col("organization_id").eq(organization_id))
                        .update(values! { locked_until: clock::later(backoff(i64::MAX))? }),
                )
                .await?;
            }
        }
    }
    Ok(sent)
}

#[cfg(test)]
mod tests {
    use laravel::db::{col, values};
    use laravel::time::Timestamp;

    use super::*;
    use crate::common::{cluster, usd};
    use crate::payments::settle::process;
    use crate::payments::settle::tests::{checkout, paid_event, refunds, reload, row, session_id};

    /// Just what laravel-orders' error is, as a race's results must be `Send`.
    fn orders_error(error: &laravel::Error) -> Option<laravel_orders::Error> {
        laravel_orders::Error::from_laravel(error).cloned()
    }

    #[tokio::test]
    async fn refunds_by_line_by_amount_and_all_that_is_left_with_their_tax() {
        let shop = cluster(1).await;
        shop.on(0, async || {
            let checkout = checkout().await;
            process(paid_event(&checkout, "41.04", "3.04"))
                .await
                .unwrap();
            let mut order = reload(&checkout.order).await;
            let line = order.lines.iter().next().unwrap().id;

            let by_line = Shop::refund(&mut order)
                .line(line, 1)
                .restock()
                .because("Arrived damaged")
                .await
                .unwrap();
            // Its stock goes back through laravel-inventory, which these lines aren't from.
            assert_eq!(
                reload(&order).await.line(line).unwrap().refunded_quantity,
                1
            );
            let by_amount = Shop::refund(&mut order).amount(usd("5.40")).await.unwrap();
            let rest = Shop::refund(&mut order).all().await.unwrap();
            let made = [&by_line, &by_amount, &rest]
                .map(|refund| (refund.amount, refund.tax, refund.status));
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

            let payment = row(&checkout).await;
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
        let shop = cluster(2).await;
        let checkout = shop
            .on(0, async || {
                let checkout = checkout().await;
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
            assert_eq!(row(&checkout).await.refunded, usd("30.00"))
        })
        .await;
    }

    #[tokio::test]
    async fn keeps_a_refund_the_gateway_refused_and_the_sweep_sends_it_once() {
        let shop = cluster(2).await;
        let order = shop
            .on(0, async || {
                let checkout = checkout().await;
                shop.gateway.pay(&session_id(&checkout)).await.unwrap();
                let mut order = reload(&checkout.order).await;
                shop.gateway.fail(true);
                let refund = Shop::refund(&mut order).all().await.unwrap();
                assert_eq!(
                    (refund.status, refund.attempts),
                    (ShopRefundStatus::Pending, 1)
                );
                assert!(refund.last_error.is_some());
                assert_eq!(order.refunds().await.unwrap().len(), 1);

                // Not until its backoff is over.
                shop.gateway.fail(false);
                assert_eq!(send_due().await.unwrap(), 0);
                db::table("shop_refunds")
                    .filter(col("organization_id").eq(order.organization_id))
                    .update(values! { locked_until: None::<Timestamp> })
                    .await
                    .unwrap();
                order
            })
            .await;
        let sent = shop
            .race(4, |_| Box::pin(async { send_due().await.unwrap() }))
            .await;
        assert_eq!(sent.iter().sum::<u64>(), 1);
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
            assert_eq!(shop.gateway.refunds().len(), 1);
        })
        .await;
    }

    #[tokio::test]
    async fn leaves_a_refund_just_recorded_to_its_own_server() {
        let shop = cluster(1).await;
        shop.on(0, async || {
            let checkout = checkout().await;
            shop.gateway.pay(&session_id(&checkout)).await.unwrap();
            // As a crash between the commit and the send leaves one.
            let fresh = create!(ShopRefund {
                organization_id: checkout.payment.organization_id,
                order_id: checkout.payment.order_id,
                shop_payment_id: checkout.payment.id,
                kind: ShopRefundKind::Refund,
                amount: usd("1.00"),
                tax: usd("0.00"),
                attempts: 0,
            })
            .await
            .unwrap();
            assert_eq!(send_due().await.unwrap(), 0);
            db::table("shop_refunds")
                .filter(col("id").eq(fresh.id) & col("organization_id").eq(fresh.organization_id))
                .update(values! { created_at: clock::later(-LEASE - 1).unwrap() })
                .await
                .unwrap();
            assert_eq!(send_due().await.unwrap(), 1);
            assert_eq!(
                refunds(&checkout.order).await[0].status,
                ShopRefundStatus::Refunded
            );
        })
        .await;
    }

    #[tokio::test]
    async fn refuses_an_order_the_shop_has_not_been_paid_for() {
        let shop = cluster(1).await;
        shop.on(0, async || {
            let mut checkout = checkout().await;
            let error = Shop::refund(&mut checkout.order).all().await.unwrap_err();
            assert_eq!(orders_error(&error), Some(laravel_orders::Error::NotPaid));
            assert!(shop.gateway.refunds().is_empty());
        })
        .await;
    }

    #[test]
    fn shares_the_tax_out_so_the_refunds_add_up_to_it() {
        let payment = |total, tax, refunded, tax_refunded| ShopPayment {
            id: 1,
            organization_id: 0,
            order_id: 1,
            gateway: "fake".into(),
            session_id: None,
            url: None,
            attempt: 1,
            status: ShopPaymentStatus::Paid,
            payment_id: None,
            email: None,
            total,
            tax,
            refunded,
            tax_refunded,
            expires_at: Timestamp::UNIX_EPOCH,
            paid_at: None,
            created_at: Timestamp::UNIX_EPOCH,
            updated_at: Timestamp::UNIX_EPOCH,
            __connection: Default::default(),
        };
        let (mut refunded, mut tax_refunded) = (usd("0.00"), usd("0.00"));
        let mut shares = Vec::new();
        for part in ["3.33", "3.33", "3.34"] {
            let share = tax_share(
                &payment(usd("10.00"), usd("1.00"), refunded, tax_refunded),
                usd(part),
                true,
            )
            .unwrap();
            refunded = refunded.add(usd(part)).unwrap();
            tax_refunded = tax_refunded.add(share).unwrap();
            shares.push(share);
        }
        assert_eq!(shares, [usd("0.33"), usd("0.33"), usd("0.34")]);
        assert_eq!(tax_refunded, usd("1.00"));
        // 0.05 of the last 0.10 would leave 0.05 to hold 0.08 of tax: it takes 0.03 of it.
        assert_eq!(
            tax_share(
                &payment(usd("1.10"), usd("0.10"), usd("1.00"), usd("0.02")),
                usd("0.05"),
                true
            )
            .unwrap(),
            usd("0.03")
        );
        // What laravel-orders recorded, before tax.
        assert_eq!(
            tax_share(
                &payment(usd("41.04"), usd("3.04"), usd("0.00"), usd("0.00")),
                usd("19.00"),
                false
            )
            .unwrap(),
            usd("1.52")
        );
    }
}
