//! Stripe's events for a test, signed with `SHOP_STRIPE_WEBHOOK_SECRET` as Stripe signs them.

use laravel::Application;
use laravel::testing::{MakesHttpRequests, TestResponse};
use laravel_currency::Money;
use laravel_orders::Order;
use serde_json::{Value, json};

use crate::integrations::organization::unscoped;
use crate::service_provider::WEBHOOK;
use crate::{ShopCheckout, ShopConfig, ShopPayment, ShopRefund, sign_stripe_webhook};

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
    /// The order and organization whose latest checkout a [`paid`](Self::paid) event of an order
    /// names, read as it's sent.
    latest: Option<(i64, i64)>,
}

/// What [`StripeEvent::paid`] pays: a checkout's session, or an order's latest checkout.
#[derive(Debug, Clone, Copy)]
#[non_exhaustive]
pub enum Payable<'a> {
    Checkout(&'a ShopCheckout),
    Order(&'a Order),
}

impl<'a> From<&'a ShopCheckout> for Payable<'a> {
    fn from(checkout: &'a ShopCheckout) -> Self {
        Self::Checkout(checkout)
    }
}

impl<'a> From<&'a Order> for Payable<'a> {
    fn from(order: &'a Order) -> Self {
        Self::Order(order)
    }
}

impl StripeEvent {
    /// `checkout.session.completed`, paid: the order's total, with no tax unless
    /// [`tax`](Self::tax) adds some. Its payment is the one
    /// [`FakeGateway::pay`](crate::FakeGateway::pay) names, so the two mix. Given an order, as
    /// an HTTP test has, it pays the order's latest checkout, read as the event is sent.
    ///
    /// ```no_run
    /// # fn example(checkout: laravel_shop::ShopCheckout, order: laravel_orders::Order) {
    /// use laravel_shop::testing::StripeEvent;
    ///
    /// let event = StripeEvent::paid(&checkout);
    /// let event = StripeEvent::paid(&order);
    /// # }
    /// ```
    ///
    /// # Panics
    ///
    /// When the checkout has no session, or its total isn't in Stripe's units; and as it's sent,
    /// when the order has no checkout with a session.
    #[must_use]
    pub fn paid<'a>(payable: impl Into<Payable<'a>>) -> Self {
        let paid = |order| session(order, "complete", "paid");
        match payable.into() {
            Payable::Checkout(checkout) => Self::new(
                "checkout.session.completed",
                named(paid(&checkout.order), &checkout.payment),
            ),
            Payable::Order(order) => Self {
                latest: Some((order.id, order.organization_id)),
                ..Self::new("checkout.session.completed", paid(order))
            },
        }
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
            named(
                session(&checkout.order, "expired", "unpaid"),
                &checkout.payment,
            ),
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
                "payment_intent": intent(&checkout.payment),
                "amount_refunded": stripe_amount(refunded),
                "currency": refunded.stripe_currency(),
                "metadata": metadata(&checkout.payment),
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

    /// The event's JSON, as Stripe posts it: tagged with `STRIPE_PREFIX` when it's set, and
    /// naming an order's latest checkout for [`paid`](Self::paid) of an order. Read in the app,
    /// as `app.scope(..)` runs it, for a request a test or a load script sends itself.
    ///
    /// ```no_run
    /// # async fn example(app: laravel::Application, order: laravel_orders::Order) {
    /// let event = laravel_shop::testing::StripeEvent::paid(&order);
    /// let body = app.scope(async || event.body().await).await;
    /// # }
    /// ```
    ///
    /// # Panics
    ///
    /// For [`paid`](Self::paid) of an order with no checkout with a session.
    pub async fn body(&self) -> String {
        let mut event = self.event.clone();
        if let Some((order, organization)) = self.latest {
            let latest = unscoped(
                ShopPayment::query()
                    .filter(
                        ShopPayment::order_id.eq(order)
                            & ShopPayment::organization_id.eq(organization),
                    )
                    .order_by(ShopPayment::attempt.desc())
                    .first(),
            )
            .await
            .unwrap_or_else(|error| panic!("order {order}'s checkout can't be read: {error}"))
            .unwrap_or_else(|| panic!("order {order} hasn't gone to checkout"));
            event["data"]["object"] = named(event["data"]["object"].take(), &latest);
        }
        if let Some(prefix) = ShopConfig::current().prefix() {
            event["data"]["object"]["metadata"]["shop_prefix"] = prefix.into();
        }
        event.to_string()
    }

    /// The `Stripe-Signature` header Stripe sends [`body`](Self::body) with, signed with `secret`
    /// at `timestamp`, in seconds since 1970. Read in the app, as `body` is.
    ///
    /// ```no_run
    /// # async fn example(app: laravel::Application, event: laravel_shop::testing::StripeEvent) {
    /// let signature = app.scope(async || event.signature("whsec_test", 1_700_000_000).await).await;
    /// # }
    /// ```
    ///
    /// # Panics
    ///
    /// As [`body`](Self::body) does.
    pub async fn signature(&self, secret: &str, timestamp: i64) -> String {
        sign_stripe_webhook(self.body().await.as_bytes(), secret, timestamp)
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
        Self {
            event,
            latest: None,
        }
    }
}

/// The order's session, as Stripe has it, but for its payment's, which [`named`] adds.
fn session(order: &Order, status: &str, payment_status: &str) -> Value {
    json!({
        "object": "checkout.session",
        "status": status,
        "payment_status": payment_status,
        "payment_intent": null,
        "amount_total": stripe_amount(order.total),
        "total_details": {"amount_discount": 0, "amount_shipping": 0, "amount_tax": 0},
        "currency": order.total.stripe_currency(),
    })
}

/// The session named for the payment: its id, the metadata the shop opens it with but for the
/// prefix, which the app adds as it sends, and once paid, its payment.
fn named(mut session: Value, payment: &ShopPayment) -> Value {
    session["id"] = session_id(payment).into();
    if session["payment_status"] == "paid" {
        session["payment_intent"] = intent(payment).into();
    }
    session["metadata"] = metadata(payment);
    session
}

fn metadata(payment: &ShopPayment) -> Value {
    json!({
        "shop_order_id": payment.order_id.to_string(),
        "shop_attempt": payment.attempt.to_string(),
    })
}

fn session_id(payment: &ShopPayment) -> &str {
    (payment.session_id.as_deref())
        .unwrap_or_else(|| panic!("shop payment {} has no checkout session", payment.id))
}

/// The session's payment, named as [`FakeGateway::pay`](crate::FakeGateway::pay) names it.
fn intent(payment: &ShopPayment) -> String {
    format!("pi_fake_{}", session_id(payment))
}

fn stripe_amount(money: Money) -> i64 {
    money
        .to_stripe_amount()
        .unwrap_or_else(|error| panic!("Stripe can't count {money}: {error}"))
}

/// `app.stripe_webhook(event)`: post the event to the webhook, signed with
/// `SHOP_STRIPE_WEBHOOK_SECRET` at the app's time, which [`travel`](Application::travel) moves,
/// and tagged with `STRIPE_PREFIX` when it's set.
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
    /// When `SHOP_STRIPE_WEBHOOK_SECRET` isn't set, or as [`StripeEvent::body`] does.
    fn stripe_webhook(&self, event: StripeEvent) -> impl Future<Output = TestResponse> + Send;
}

impl SendsStripeWebhooks for Application {
    async fn stripe_webhook(&self, event: StripeEvent) -> TestResponse {
        let (body, signature) = self
            .scope(async || {
                let secret = (ShopConfig::current().webhook_secret)
                    .filter(|secret| !secret.is_empty())
                    .expect("set SHOP_STRIPE_WEBHOOK_SECRET to send Stripe's events");
                let now = laravel::now().timestamp().as_second();
                let body = event.body().await;
                let signature = sign_stripe_webhook(body.as_bytes(), &secret, now);
                (body, signature)
            })
            .await;
        self.post(WEBHOOK)
            .header("content-type", "application/json")
            .header("stripe-signature", signature)
            .body(body)
            .await
    }
}
