//! Stripe's events for a test, signed with `STRIPE_WEBHOOK_SECRET` as Stripe signs them.

use laravel::Application;
use laravel::testing::TestRequest;
use laravel_currency::Money;
use serde_json::Value;

use crate::{ShopCheckout, ShopRefund};

/// A Stripe event for a test to send to the webhook, named for what it fakes, with the amounts
/// Stripe would send.
///
/// ```no_run
/// use laravel::testing::prelude::*;
/// use laravel_shop::testing::{SendsStripeWebhooks, StripeEvent};
///
/// # async fn example(app: laravel::Application, checkout: laravel_shop::ShopCheckout) {
/// app.stripe_webhook(StripeEvent::paid(&checkout)).await.assert_ok();
/// # }
/// ```
#[derive(Debug, Clone)]
pub struct StripeEvent {
    #[allow(dead_code, reason = "step 3 builds it")]
    event: Value,
}

impl StripeEvent {
    /// `checkout.session.completed`, paid: the order's total, with no tax unless
    /// [`tax`](Self::tax) adds some.
    ///
    /// ```no_run
    /// # fn example(checkout: laravel_shop::ShopCheckout) {
    /// let event = laravel_shop::testing::StripeEvent::paid(&checkout);
    /// # }
    /// ```
    #[must_use]
    pub fn paid(checkout: &ShopCheckout) -> Self {
        let _ = checkout;
        todo!("step 3: a paid session's event")
    }

    /// `checkout.session.expired`.
    ///
    /// ```no_run
    /// # fn example(checkout: laravel_shop::ShopCheckout) {
    /// let event = laravel_shop::testing::StripeEvent::expired(&checkout);
    /// # }
    /// ```
    #[must_use]
    pub fn expired(checkout: &ShopCheckout) -> Self {
        let _ = checkout;
        todo!("step 3: an expired session's event")
    }

    /// `charge.refunded`, with `refunded` of the payment refunded in all, as Stripe counts it.
    ///
    /// ```no_run
    /// use laravel_shop::prelude::*;
    ///
    /// # fn example(checkout: ShopCheckout) -> Result<(), laravel_currency::Error> {
    /// let event = laravel_shop::testing::StripeEvent::refunded(&checkout, Money::of("5.00", "USD")?);
    /// # Ok(()) }
    /// ```
    #[must_use]
    pub fn refunded(checkout: &ShopCheckout, refunded: Money) -> Self {
        let _ = (checkout, refunded);
        todo!("step 3: a refunded charge's event")
    }

    /// `refund.failed`, for a refund the gateway took.
    ///
    /// ```no_run
    /// # fn example(refund: laravel_shop::ShopRefund) {
    /// let event = laravel_shop::testing::StripeEvent::refund_failed(&refund);
    /// # }
    /// ```
    #[must_use]
    pub fn refund_failed(refund: &ShopRefund) -> Self {
        let _ = refund;
        todo!("step 3: a failed refund's event")
    }

    /// The tax Stripe Tax added on top of the total.
    ///
    /// ```no_run
    /// use laravel_shop::prelude::*;
    /// use laravel_shop::testing::StripeEvent;
    ///
    /// # fn example(checkout: ShopCheckout) -> Result<(), laravel_currency::Error> {
    /// let event = StripeEvent::paid(&checkout).tax(Money::of("1.60", "USD")?);
    /// # Ok(()) }
    /// ```
    #[must_use]
    pub fn tax(self, tax: Money) -> Self {
        let _ = tax;
        todo!("step 3: a paid session's tax")
    }
}

/// `app.stripe_webhook(event)`: post the event to the webhook, signed with
/// `STRIPE_WEBHOOK_SECRET` now.
///
/// ```no_run
/// use laravel::testing::prelude::*;
/// use laravel_shop::testing::{SendsStripeWebhooks, StripeEvent};
///
/// # async fn example(app: laravel::Application, checkout: laravel_shop::ShopCheckout) {
/// app.stripe_webhook(StripeEvent::expired(&checkout)).await.assert_ok();
/// # }
/// ```
pub trait SendsStripeWebhooks {
    /// The signed request, to await.
    fn stripe_webhook(&self, event: StripeEvent) -> TestRequest;
}

impl SendsStripeWebhooks for Application {
    fn stripe_webhook(&self, event: StripeEvent) -> TestRequest {
        let _ = event;
        todo!("step 3: post the signed event to the webhook")
    }
}
