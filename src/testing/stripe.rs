//! Stripe's events for a test, signed with `STRIPE_WEBHOOK_SECRET` as Stripe signs them.

use laravel::Application;
use laravel::testing::{MakesHttpRequests, TestResponse};
use laravel_currency::Money;
use serde_json::{Value, json};

use crate::service_provider::WEBHOOK;
use crate::{ShopCheckout, ShopConfig, ShopRefund, sign_stripe_webhook};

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
    event: Value,
}

impl StripeEvent {
    /// `checkout.session.completed`, paid: the order's total, with no tax unless
    /// [`tax`](Self::tax) adds some. Its payment is the one
    /// [`FakeGateway::pay`](crate::FakeGateway::pay) names, so the two mix.
    ///
    /// ```no_run
    /// # fn example(checkout: laravel_shop::ShopCheckout) {
    /// let event = laravel_shop::testing::StripeEvent::paid(&checkout);
    /// # }
    /// ```
    ///
    /// # Panics
    ///
    /// When the checkout has no session, or its total isn't in Stripe's units.
    #[must_use]
    pub fn paid(checkout: &ShopCheckout) -> Self {
        let mut session = session(checkout, "complete", "paid");
        session["payment_intent"] = intent(checkout).into();
        Self::new("checkout.session.completed", session)
    }

    /// `checkout.session.expired`.
    ///
    /// ```no_run
    /// # fn example(checkout: laravel_shop::ShopCheckout) {
    /// let event = laravel_shop::testing::StripeEvent::expired(&checkout);
    /// # }
    /// ```
    ///
    /// # Panics
    ///
    /// When the checkout has no session, or its total isn't in Stripe's units.
    #[must_use]
    pub fn expired(checkout: &ShopCheckout) -> Self {
        Self::new(
            "checkout.session.expired",
            session(checkout, "expired", "unpaid"),
        )
    }

    /// `charge.refunded`, with `refunded` of the payment refunded in all, as Stripe counts it.
    /// Its charge carries the session's metadata, as Stripe copies it from the payment.
    ///
    /// ```no_run
    /// use laravel_shop::prelude::*;
    ///
    /// # fn example(checkout: ShopCheckout) -> Result<(), laravel_currency::Error> {
    /// let event = laravel_shop::testing::StripeEvent::refunded(&checkout, Money::of("5.00", "USD")?);
    /// # Ok(()) }
    /// ```
    ///
    /// # Panics
    ///
    /// When the checkout has no session, or `refunded` isn't in Stripe's units.
    #[must_use]
    pub fn refunded(checkout: &ShopCheckout, refunded: Money) -> Self {
        Self::new(
            "charge.refunded",
            json!({
                "id": format!("ch_fake_{}", laravel::str::random(16)),
                "object": "charge",
                "payment_intent": intent(checkout),
                "amount_refunded": stripe_amount(refunded),
                "currency": refunded.stripe_currency(),
                "metadata": metadata(checkout),
            }),
        )
    }

    /// `refund.failed`, for a refund the gateway took, as the card's bank declined it.
    ///
    /// ```no_run
    /// # fn example(refund: laravel_shop::ShopRefund) {
    /// let event = laravel_shop::testing::StripeEvent::refund_failed(&refund);
    /// # }
    /// ```
    ///
    /// # Panics
    ///
    /// When the gateway hasn't taken the refund, so it has no gateway id.
    #[must_use]
    pub fn refund_failed(refund: &ShopRefund) -> Self {
        let id = (refund.gateway_refund_id.as_deref())
            .unwrap_or_else(|| panic!("refund {} hasn't been sent, so it can't fail", refund.id));
        Self::new(
            "refund.failed",
            json!({
                "id": id,
                "object": "refund",
                "status": "failed",
                "failure_reason": "declined",
                "amount": stripe_amount(refund.amount),
                "currency": refund.amount.stripe_currency(),
                "metadata": {"shop_order_id": refund.order_id.to_string()},
            }),
        )
    }

    /// The tax Stripe Tax added on top of the total, on [`paid`](Self::paid)'s event.
    ///
    /// ```no_run
    /// use laravel_shop::prelude::*;
    /// use laravel_shop::testing::StripeEvent;
    ///
    /// # fn example(checkout: ShopCheckout) -> Result<(), laravel_currency::Error> {
    /// let event = StripeEvent::paid(&checkout).tax(Money::of("1.60", "USD")?);
    /// # Ok(()) }
    /// ```
    ///
    /// # Panics
    ///
    /// On another event, or when `tax` isn't in Stripe's units.
    #[must_use]
    pub fn tax(mut self, tax: Money) -> Self {
        assert_eq!(
            self.event["type"], "checkout.session.completed",
            "only a paid session has tax"
        );
        let session = &mut self.event["data"]["object"];
        let tax = stripe_amount(tax);
        session["amount_total"] =
            (session["amount_total"].as_i64().unwrap_or_default() + tax).into();
        session["total_details"]["amount_tax"] = tax.into();
        self
    }

    /// An event of `kind` about `object`, with an id of its own, from the shop's own account.
    fn new(kind: &str, object: Value) -> Self {
        let event = json!({
            "id": format!("evt_fake_{}", laravel::str::random(24)),
            "object": "event",
            "type": kind,
            "livemode": false,
            "data": {"object": object},
        });
        Self { event }
    }
}

/// The checkout's session, as Stripe has it.
fn session(checkout: &ShopCheckout, status: &str, payment_status: &str) -> Value {
    json!({
        "id": session_id(checkout),
        "object": "checkout.session",
        "status": status,
        "payment_status": payment_status,
        "payment_intent": null,
        "amount_total": stripe_amount(checkout.order.total),
        "total_details": {"amount_discount": 0, "amount_shipping": 0, "amount_tax": 0},
        "currency": checkout.order.total.stripe_currency(),
        "metadata": metadata(checkout),
    })
}

/// The metadata the shop opens a session with, but the prefix, which the app adds as it sends.
fn metadata(checkout: &ShopCheckout) -> Value {
    json!({
        "shop_order_id": checkout.payment.order_id.to_string(),
        "shop_attempt": checkout.payment.attempt.to_string(),
    })
}

fn session_id(checkout: &ShopCheckout) -> &str {
    (checkout.payment.session_id.as_deref()).unwrap_or_else(|| {
        panic!(
            "shop payment {} has no checkout session",
            checkout.payment.id
        )
    })
}

/// The session's payment, named as [`FakeGateway::pay`](crate::FakeGateway::pay) names it.
fn intent(checkout: &ShopCheckout) -> String {
    format!("pi_fake_{}", session_id(checkout))
}

fn stripe_amount(money: Money) -> i64 {
    money
        .to_stripe_amount()
        .unwrap_or_else(|error| panic!("Stripe can't count {money}: {error}"))
}

/// `app.stripe_webhook(event)`: post the event to the webhook, signed with
/// `STRIPE_WEBHOOK_SECRET` at the app's time, which [`travel`](Application::travel) moves, and
/// tagged with `STRIPE_PREFIX` when it's set.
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
    /// The webhook's response.
    ///
    /// # Panics
    ///
    /// When `STRIPE_WEBHOOK_SECRET` isn't set.
    fn stripe_webhook(&self, event: StripeEvent) -> impl Future<Output = TestResponse> + Send;
}

impl SendsStripeWebhooks for Application {
    async fn stripe_webhook(&self, mut event: StripeEvent) -> TestResponse {
        let (config, now) = self
            .scope(async || {
                (
                    ShopConfig::current(),
                    laravel::now().timestamp().as_second(),
                )
            })
            .await;
        if let Some(prefix) = config.prefix() {
            event.event["data"]["object"]["metadata"]["shop_prefix"] = prefix.into();
        }
        let secret = (config.webhook_secret)
            .filter(|secret| !secret.is_empty())
            .expect("set STRIPE_WEBHOOK_SECRET to send Stripe's events");
        let body = event.event.to_string();
        let signature = sign_stripe_webhook(body.as_bytes(), &secret, now);
        self.post(WEBHOOK)
            .header("content-type", "application/json")
            .header("stripe-signature", signature)
            .body(body)
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::{cluster_with_env, usd};
    use crate::payments::settle::tests::{checkout, refunds, reload, row};
    use crate::{Shop, ShopPaymentStatus, ShopRefundKind, ShopRefundStatus};

    #[tokio::test]
    async fn sends_each_event_through_the_webhook_with_the_apps_prefix() {
        let shop = cluster_with_env(1, &[("STRIPE_PREFIX", "eu")]).await;
        let app = &shop.apps[0];
        let handled = async |event| {
            app.stripe_webhook(event)
                .await
                .assert_ok()
                .assert_json_path("result", "Handled");
        };
        let (checkout, other) = shop
            .on(0, async || (checkout().await, checkout().await))
            .await;

        handled(StripeEvent::paid(&checkout).tax(usd("3.04"))).await;
        let refund = shop
            .on(0, async || {
                let mut order = reload(&checkout.order).await;
                Shop::refund(&mut order).amount(usd("10.26")).await.unwrap()
            })
            .await;
        // The shop's own refund, as Stripe reports it back, then one made in Stripe's dashboard.
        handled(StripeEvent::refunded(&checkout, usd("10.26"))).await;
        handled(StripeEvent::refunded(&checkout, usd("20.52"))).await;
        handled(StripeEvent::refund_failed(&refund)).await;
        handled(StripeEvent::expired(&other)).await;

        shop.on(0, async || {
            let payment = row(&checkout).await;
            assert_eq!(
                (
                    payment.status,
                    payment.tax,
                    payment.refunded,
                    payment.tax_refunded
                ),
                (
                    ShopPaymentStatus::Paid,
                    usd("3.04"),
                    usd("20.52"),
                    usd("1.52")
                )
            );
            let made: Vec<_> = refunds(&checkout.order)
                .await
                .iter()
                .map(|refund| (refund.kind, refund.status))
                .collect();
            assert_eq!(
                made,
                [
                    (ShopRefundKind::Refund, ShopRefundStatus::Failed),
                    (ShopRefundKind::Dashboard, ShopRefundStatus::Refunded),
                ]
            );
            assert_eq!(row(&other).await.status, ShopPaymentStatus::Expired);
        })
        .await;
    }
}
