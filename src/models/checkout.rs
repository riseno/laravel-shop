//! Checkout: placing the order and opening its session, resuming it, and cancelling it unpaid.

use std::future::{Future, IntoFuture};
use std::pin::Pin;

use laravel::container::Registrar;
use laravel_cart::Cart;
use laravel_orders::Order;

use crate::{Shop, ShopCheckout};

impl Shop {
    /// Places the cart's order through laravel-orders, which closes the cart, and opens a checkout
    /// session for it with the gateway's tax: Stripe Checkout with Stripe Tax. The same cart
    /// checked out again, from a double click, a second tab or a second server, gets the same
    /// order and session.
    ///
    /// ```no_run
    /// use laravel_cart::Cart;
    /// use laravel_shop::prelude::*;
    ///
    /// # async fn example(cart: Cart) -> laravel::Result<()> {
    /// let checkout = Shop::checkout(&cart).email("ada@example.com").await?;
    /// # Ok(()) }
    /// ```
    pub fn checkout(cart: &Cart) -> PendingShopCheckout<'_> {
        PendingShopCheckout { cart, email: None }
    }

    /// The order's open session, to "continue to payment", or a new one after it expired.
    ///
    /// ```no_run
    /// use laravel_shop::prelude::*;
    ///
    /// # async fn example(order: laravel_orders::Order) -> laravel::Result<()> {
    /// let checkout = Shop::resume(&order).await?;
    /// # Ok(()) }
    /// ```
    ///
    /// # Errors
    ///
    /// [`Error::Invalid`](crate::Error::Invalid) for a paid order, and laravel-orders'
    /// `Cancelled` for a cancelled one.
    pub async fn resume(order: &Order) -> laravel::Result<ShopCheckout> {
        let _ = order;
        todo!("step 2: Shop::resume")
    }

    /// Cancels an unpaid order: its session expires first, so it can't be paid after.
    ///
    /// ```no_run
    /// use laravel_shop::prelude::*;
    ///
    /// # async fn example(mut order: laravel_orders::Order) -> laravel::Result<()> {
    /// Shop::cancel(&mut order).because("Changed my mind").await?;
    /// # Ok(()) }
    /// ```
    pub fn cancel(order: &mut Order) -> PendingShopCancel<'_> {
        PendingShopCancel {
            order,
            reason: None,
        }
    }
}

/// A checkout, run when awaited. See [`Shop::checkout`].
#[derive(Debug)]
#[must_use = "a checkout does nothing until it's awaited"]
pub struct PendingShopCheckout<'a> {
    #[allow(dead_code, reason = "step 2 reads them")]
    cart: &'a Cart,
    #[allow(dead_code, reason = "step 2 reads them")]
    email: Option<String>,
}

impl PendingShopCheckout<'_> {
    /// The customer's email, for the receipt and the order.
    ///
    /// ```no_run
    /// # async fn example(cart: laravel_cart::Cart) -> laravel::Result<()> {
    /// let checkout = laravel_shop::Shop::checkout(&cart).email("ada@example.com").await?;
    /// # Ok(()) }
    /// ```
    pub fn email(mut self, email: impl Into<String>) -> Self {
        self.email = Some(email.into());
        self
    }
}

impl<'a> IntoFuture for PendingShopCheckout<'a> {
    type Output = laravel::Result<ShopCheckout>;
    type IntoFuture = Pin<Box<dyn Future<Output = Self::Output> + Send + 'a>>;

    fn into_future(self) -> Self::IntoFuture {
        Box::pin(async move { todo!("step 2: Shop::checkout") })
    }
}

/// An unpaid order's cancel, run when awaited. See [`Shop::cancel`].
#[derive(Debug)]
#[must_use = "a cancel does nothing until it's awaited"]
pub struct PendingShopCancel<'a> {
    #[allow(dead_code, reason = "step 2 reads them")]
    order: &'a mut Order,
    #[allow(dead_code, reason = "step 2 reads them")]
    reason: Option<String>,
}

impl PendingShopCancel<'_> {
    /// Why, for the order's history.
    ///
    /// ```no_run
    /// # async fn example(mut order: laravel_orders::Order) -> laravel::Result<()> {
    /// laravel_shop::Shop::cancel(&mut order).because("Changed my mind").await?;
    /// # Ok(()) }
    /// ```
    pub fn because(mut self, reason: impl Into<String>) -> Self {
        self.reason = Some(reason.into());
        self
    }
}

impl<'a> IntoFuture for PendingShopCancel<'a> {
    type Output = laravel::Result<Order>;
    type IntoFuture = Pin<Box<dyn Future<Output = Self::Output> + Send + 'a>>;

    /// # Errors
    ///
    /// [`Error::SessionPaid`](crate::Error::SessionPaid) when the session was just paid, and
    /// [`Error::Invalid`](crate::Error::Invalid) for a paid order.
    fn into_future(self) -> Self::IntoFuture {
        Box::pin(async move { todo!("step 2: Shop::cancel") })
    }
}

/// Checkout's listeners, such as expiring the session of an order laravel-orders cancels.
pub(crate) fn register(app: &mut Registrar) {
    let _ = app;
}
