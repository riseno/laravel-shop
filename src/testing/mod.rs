//! A test's helpers: checks of a payment, each panicking with what it is, and with the `stripe`
//! feature, Stripe's events, signed as Stripe signs them. A test fakes the gateway with
//! [`FakeGateway`](crate::FakeGateway).

#[cfg(feature = "stripe")]
mod stripe;

use laravel_currency::Money;

#[cfg(feature = "stripe")]
pub use stripe::{SendsStripeWebhooks, StripeEvent};

use crate::{ShopPayment, ShopPaymentStatus};

impl ShopPayment {
    /// Panics unless the payment is paid.
    ///
    /// ```no_run
    /// use laravel_shop::prelude::*;
    ///
    /// # async fn example(order: laravel_orders::Order) -> laravel::Result<()> {
    /// ShopPayment::for_order(&order).await?.unwrap().assert_paid();
    /// # Ok(()) }
    /// ```
    ///
    /// # Panics
    ///
    /// When it's open, expired, or paid late.
    #[track_caller]
    pub fn assert_paid(&self) -> &Self {
        assert!(
            self.status == ShopPaymentStatus::Paid,
            "The payment is {:?}, not paid. {}",
            self.status,
            self.described()
        );
        self
    }

    /// Panics unless `refunded` of the payment has been refunded in all, tax included.
    ///
    /// ```no_run
    /// use laravel_shop::prelude::*;
    ///
    /// # async fn example(order: laravel_orders::Order) -> laravel::Result<()> {
    /// let payment = ShopPayment::for_order(&order).await?.unwrap();
    /// payment.assert_refunded(Money::of("5.00", "USD")?);
    /// # Ok(()) }
    /// ```
    ///
    /// # Panics
    ///
    /// When another amount has been refunded.
    #[track_caller]
    pub fn assert_refunded(&self, refunded: Money) -> &Self {
        assert!(
            self.refunded == refunded,
            "The payment has {} refunded, not {refunded}. {}",
            self.refunded,
            self.described()
        );
        self
    }

    fn described(&self) -> String {
        format!(
            "It's shop payment {} of order {}, attempt {}, by {}: {} paid, {} of it tax, {} refunded.",
            self.id, self.order_id, self.attempt, self.gateway, self.total, self.tax, self.refunded
        )
    }
}
