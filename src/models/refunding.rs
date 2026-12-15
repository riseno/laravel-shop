//! Refunds through the gateway, recorded on the order with their share of the tax.

use std::future::{Future, IntoFuture};
use std::pin::Pin;

use laravel_currency::Money;
use laravel_orders::Order;

use crate::{Shop, ShopRefund};

impl Shop {
    /// Refunds the order through its gateway, and records it on the order: what the lines or the
    /// amount come to, with their share of the tax. Never more than was paid, even when two
    /// refunds run at once.
    ///
    /// ```no_run
    /// use laravel_shop::prelude::*;
    ///
    /// # async fn example(mut order: laravel_orders::Order, line: i64) -> laravel::Result<()> {
    /// Shop::refund(&mut order).line(line, 1).restock().because("Arrived damaged").await?;
    /// # Ok(()) }
    /// ```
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
#[allow(dead_code, reason = "step 3 reads them")]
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
        Box::pin(async move { todo!("step 3: Shop::refund") })
    }
}

/// Sends the refunds the gateway hasn't taken yet, whose lease is free: how many it sent.
pub(crate) async fn send_due() -> laravel::Result<u64> {
    Ok(0)
}
