//! A test's helpers: checks of a payment, each panicking with what it is, [`travel`] past the
//! shop's leases and retries, and with the `stripe` feature, Stripe's events, signed as Stripe
//! signs them. A test fakes the gateway with [`FakeGateway`](crate::FakeGateway).

#[cfg(feature = "stripe")]
mod stripe;

use laravel::db::{self, Driver, values};
use laravel::time::ZonedDateTimeArithmetic;

use laravel_currency::Money;

#[cfg(feature = "stripe")]
pub use stripe::{Payable, SendsStripeWebhooks, StripeEvent};

use crate::integrations::organization::unscoped;
use crate::{ShopPayment, ShopPaymentStatus};

/// Move the database's clock forward by `amount` for the shop's leases and retries, so the next
/// `shop:sweep` or `shop:outbox` takes what was waiting: a webhook, refund or event whose backoff
/// or lease ends within `amount` is due. The shop reads the time from the database, which
/// `app.travel` doesn't move, so this moves the times the shop wrote back instead, in the tables
/// of the default connection, of every organization. Order and checkout expiry stay where they
/// are.
///
/// ```no_run
/// use laravel::testing::prelude::*;
/// use laravel::time::ToSpan;
/// use laravel_shop::FakeGateway;
///
/// # async fn test(app: laravel::Application, gateway: FakeGateway) -> laravel::Result<()> {
/// gateway.throttle_refunds();
/// // ... refund an order: its first try is throttled, and it waits.
/// laravel_shop::testing::travel(1.hour()).await?;
/// app.command("shop:sweep").await.assert_successful();
/// # Ok(()) }
/// ```
///
/// # Errors
///
/// When the amount goes past 2554 or the database can't be written.
pub async fn travel(amount: impl Into<ZonedDateTimeArithmetic>) -> laravel::Result<()> {
    let now = laravel::now();
    let seconds = now.duration_until(&now.checked_add(amount)?).as_secs();
    let (locked_until, created_at) = match db::default_connection()?.driver() {
        Driver::Postgres => (
            db::raw!("locked_until - make_interval(secs => {seconds})"),
            db::raw!("created_at - make_interval(secs => {seconds})"),
        ),
        Driver::MySql | Driver::MariaDb => (
            db::raw!("locked_until - INTERVAL {seconds} SECOND"),
            db::raw!("created_at - INTERVAL {seconds} SECOND"),
        ),
        Driver::Sqlite => {
            let modifier = format!("{:+} seconds", -seconds);
            (
                db::raw!("strftime('%Y-%m-%dT%H:%M:%f+00:00', locked_until, {modifier})"),
                db::raw!("strftime('%Y-%m-%dT%H:%M:%f+00:00', created_at, {modifier})"),
            )
        }
    };
    for table in ["shop_webhooks", "shop_refunds", "shop_outbox"] {
        let moved = values! { locked_until: locked_until.clone(), created_at: created_at.clone() };
        unscoped(db::table(table).update(moved)).await?;
    }
    Ok(())
}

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
