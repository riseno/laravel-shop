//! Payments: the [`PaymentGateway`] trait, and the webhooks that confirm payments. Every webhook
//! is stored once under its gateway and event id, and handled under a lease, so a duplicate does
//! nothing and a crash leaves it for `shop:sweep`.

pub(crate) mod fake;
pub(crate) mod settle;
pub(crate) mod webhooks;

use async_trait::async_trait;
use laravel::time::Timestamp;
use laravel_currency::Money;
use laravel_orders::{Order, OrderLine};
use serde::{Deserialize, Serialize};

use crate::ShopPayment;

pub use fake::{FakeGateway, FakeRefund, FakeSession};

/// How long a handler has a webhook or a refund before another server may take it, in seconds.
pub(crate) const LEASE: i64 = 60;

/// A payment provider: it opens checkout sessions, reads and expires them, and refunds. Stripe and
/// [`FakeGateway`] come with the package; give another to
/// [`ShopServiceProvider::gateway`](crate::ShopServiceProvider::gateway).
///
/// ```no_run
/// use laravel_currency::Money;
/// use laravel_shop::{CheckoutRequest, GatewaySession, PaymentEvent, PaymentGateway, ShopPayment, async_trait};
///
/// struct Paddle;
///
/// #[async_trait]
/// impl PaymentGateway for Paddle {
///     fn name(&self) -> &str {
///         "paddle"
///     }
///
///     async fn create_checkout(&self, request: &CheckoutRequest) -> laravel::Result<GatewaySession> {
///         todo!("open a checkout with request.idempotency_key")
///     }
///
///     async fn retrieve_checkout(&self, session_id: &str) -> laravel::Result<Option<PaymentEvent>> {
///         Ok(None)
///     }
///
///     async fn expire_checkout(&self, session_id: &str) -> laravel::Result<()> {
///         Ok(())
///     }
///
///     async fn refund(&self, payment: &ShopPayment, amount: &Money, idempotency_key: &str) -> laravel::Result<String> {
///         todo!("refund `amount` of payment.payment_id")
///     }
/// }
/// ```
#[async_trait]
pub trait PaymentGateway: Send + Sync + 'static {
    /// The name payments record, such as `stripe`.
    fn name(&self) -> &str;

    /// Open a checkout session for the order, with the gateway's tax on top of its total. Two
    /// calls with one `idempotency_key` must open one session, as a retry after a crash sends the
    /// same key.
    async fn create_checkout(&self, request: &CheckoutRequest) -> laravel::Result<GatewaySession>;

    /// What the session says now, as its webhook would: [`PaymentEvent::Paid`] or
    /// [`PaymentEvent::Expired`], or `None` while it's open. The success page settles from it, so
    /// a customer back from paying sees the order paid before the webhook comes.
    async fn retrieve_checkout(&self, session_id: &str) -> laravel::Result<Option<PaymentEvent>>;

    /// Close the session, so it can't be paid any more. One that expired already is fine; one that
    /// was paid, though its webhook may not have come yet, fails with
    /// [`Error::SessionPaid`](crate::Error::SessionPaid).
    async fn expire_checkout(&self, session_id: &str) -> laravel::Result<()>;

    /// Refund `amount` of the payment, tax included, and return the gateway's refund id. Two calls
    /// with one `idempotency_key` must refund once.
    async fn refund(
        &self,
        payment: &ShopPayment,
        amount: &Money,
        idempotency_key: &str,
    ) -> laravel::Result<String>;

    /// The taxes the paid session charged, each with its name, percent and amount, which add up
    /// to its tax. Invoices name them; a gateway that can't say returns none, and the invoice then
    /// shows the tax at the rate it comes to.
    async fn taxes(&self, session_id: &str) -> laravel::Result<Vec<GatewayTax>> {
        let _ = session_id;
        Ok(Vec::new())
    }
}

/// A tax a paid session charged, as [`PaymentGateway::taxes`] reads it.
///
/// ```
/// use laravel_currency::Money;
/// use laravel_shop::GatewayTax;
///
/// let tax = GatewayTax::new("Sales Tax (New York)", "8.875", Money::of("8.88", "USD")?);
/// assert_eq!(tax.percent, "8.875");
/// # Ok::<(), laravel_currency::Error>(())
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct GatewayTax {
    pub name: String,
    /// The rate, such as `8.875` for 8.875%.
    pub percent: String,
    pub amount: Money,
}

impl GatewayTax {
    /// A tax of `amount` at `percent`, named as the gateway names it.
    ///
    /// ```
    /// # use laravel_currency::Money;
    /// let vat = laravel_shop::GatewayTax::new("VAT", "20", Money::of("2.00", "EUR")?);
    /// # Ok::<(), laravel_currency::Error>(())
    /// ```
    #[must_use]
    pub fn new(name: impl Into<String>, percent: impl Into<String>, amount: Money) -> Self {
        Self {
            name: name.into(),
            percent: percent.into(),
            amount,
        }
    }
}

/// What [`PaymentGateway::create_checkout`] opens a session for.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct CheckoutRequest {
    pub order: Order,
    /// The order's lines, which with its discount and shipping make its total.
    pub lines: Vec<OrderLine>,
    /// Which checkout of the order it is, from 1, as [`ShopPayment::attempt`].
    pub attempt: i64,
    pub success_url: String,
    pub cancel_url: String,
    /// The same for every try at this attempt.
    pub idempotency_key: String,
    /// When the order's time to pay runs out, by the database's clock: the session should close
    /// then, or as soon after as the gateway allows.
    pub expires_at: Timestamp,
    pub email: Option<String>,
}

/// A checkout session a gateway opened.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GatewaySession {
    pub id: String,
    /// Where the customer pays.
    pub url: String,
}

/// A payment event, as every gateway's webhooks come to it. Amounts are the gateway's, from its
/// signed event or its API, never from a request. More may come, so a `match` on one needs a `_`
/// arm:
///
/// ```compile_fail
/// use laravel_shop::PaymentEvent;
///
/// fn kind(event: &PaymentEvent) -> &'static str {
///     match event {
///         PaymentEvent::Paid { .. } => "paid",
///         PaymentEvent::Expired { .. } => "expired",
///         PaymentEvent::Refunded { .. } => "refunded",
///         PaymentEvent::RefundFailed { .. } => "refund failed",
///     }
/// }
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
#[non_exhaustive]
pub enum PaymentEvent {
    /// The session was paid: `total` with the gateway's `tax` in it. `order_id` and `attempt` are
    /// the checkout it was opened for, from its metadata, which find the payment when a crash
    /// kept the session's id from being stored.
    Paid {
        session_id: String,
        payment_id: Option<String>,
        order_id: Option<i64>,
        attempt: Option<i64>,
        total: Money,
        tax: Money,
    },
    /// The session expired unpaid.
    Expired {
        session_id: String,
        order_id: Option<i64>,
        attempt: Option<i64>,
    },
    /// The payment was refunded, by the shop or in the gateway's dashboard: `refunded` of it in
    /// all, tax included.
    Refunded { payment_id: String, refunded: Money },
    /// A refund the gateway took has failed since, so the money stayed with the shop. `refund_id`
    /// is the gateway's, as [`PaymentGateway::refund`] returned it, and `reason` the gateway's
    /// word for why, such as Stripe's `expired_or_canceled_card`: `unknown` when it gave none.
    RefundFailed { refund_id: String, reason: String },
}

/// The application's gateway.
#[allow(dead_code, reason = "steps 2 and 3 call it")]
pub(crate) async fn gateway() -> laravel::Result<laravel::container::Inject<dyn PaymentGateway>> {
    laravel::resolve::<dyn PaymentGateway>().await
}

/// Seconds to wait after `attempts` failures: half a minute, doubling, up to 32 minutes.
pub(crate) fn backoff(attempts: i64) -> i64 {
    30_i64 << (attempts.clamp(1, 7) - 1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backoff_doubles_up_to_32_minutes() {
        assert_eq!(backoff(1), 30);
        assert_eq!(backoff(2), 60);
        assert_eq!(backoff(5), 480);
        assert_eq!(backoff(7), 1920);
        assert_eq!(backoff(i64::MAX), 1920);
        assert_eq!(backoff(i64::MIN), 30);
    }
}
