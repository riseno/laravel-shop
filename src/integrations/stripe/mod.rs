//! Stripe: Checkout Sessions with Stripe Tax, refunds, and the signed webhook, through Laravel's
//! HTTP client, so `client::fake()` answers it in tests.

mod checkout;
mod webhook;

use std::fmt;

use async_trait::async_trait;
use laravel::http::client;
use laravel_currency::Money;
use serde_json::Value;

pub use webhook::sign;
pub(crate) use webhook::{is_for, parse, verify};

use crate::{
    CheckoutRequest, Error, GatewaySession, GatewayTax, PaymentEvent, PaymentGateway, ShopConfig,
    ShopPayment,
};

/// The metadata key that names the order of a session the shop opened. A customer can't set
/// metadata, as they can a Payment Link's `client_reference_id`, so only it is trusted.
const ORDER: &str = "shop_order_id";

/// The metadata key that names the session's checkout attempt of its order.
const ATTEMPT: &str = "shop_attempt";

/// The metadata key that names the app, by its `STRIPE_PREFIX`, on an account it shares.
const PREFIX: &str = "shop_prefix";

/// The Stripe gateway, each call sent with an idempotency key. Its `Debug` hides the secret key.
#[derive(Clone)]
pub(crate) struct Stripe {
    secret: String,
    api_base: String,
    prefix: Option<String>,
}

impl fmt::Debug for Stripe {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Stripe")
            .field("secret", &"[redacted]")
            .field("api_base", &self.api_base)
            .field("prefix", &self.prefix)
            .finish()
    }
}

impl Stripe {
    /// The gateway `STRIPE_SECRET` configures, if it's set.
    pub(crate) fn from_config(config: &ShopConfig) -> Option<Self> {
        let secret = config.secret.clone().filter(|secret| !secret.is_empty())?;
        Some(Self {
            secret,
            api_base: config.api_base.trim_end_matches('/').to_owned(),
            prefix: config.prefix().map(str::to_owned),
        })
    }

    async fn post(
        &self,
        path: &str,
        idempotency_key: &str,
        form: Vec<(String, String)>,
    ) -> laravel::Result<Value> {
        self.send(path, idempotency_key, form)
            .await?
            .map_err(|(_, message)| Error::gateway(message).into())
    }

    /// Post the form with the idempotency key, prefixed with `STRIPE_PREFIX`, and return Stripe's
    /// answer, or the status and message of its refusal.
    async fn send(
        &self,
        path: &str,
        idempotency_key: &str,
        form: Vec<(String, String)>,
    ) -> laravel::Result<Result<Value, (u16, String)>> {
        let key = match &self.prefix {
            Some(prefix) => format!("{prefix}-{idempotency_key}"),
            None => idempotency_key.to_owned(),
        };
        let response = client::post(format!("{}{path}", self.api_base))
            .token(&self.secret)
            .header("idempotency-key", key)
            .form(form)
            .await
            .map_err(unreachable)?;
        Ok(answer(&response))
    }

    /// Get the object at `path`, or the status and message of Stripe's refusal.
    async fn get(&self, path: &str) -> laravel::Result<Result<Value, (u16, String)>> {
        let response = client::get(format!("{}{path}", self.api_base))
            .token(&self.secret)
            .await
            .map_err(unreachable)?;
        Ok(answer(&response))
    }

    /// The metadata fields that name the order and its attempt, and the app when it has a
    /// prefix, under `object`, such as `metadata` or `payment_intent_data[metadata]`.
    fn metadata(&self, object: &str, order: i64, attempt: i64) -> Vec<(String, String)> {
        let mut fields = vec![
            field(&format!("{object}[{ORDER}]"), order),
            field(&format!("{object}[{ATTEMPT}]"), attempt),
        ];
        fields.extend(
            (self.prefix.as_ref()).map(|prefix| field(&format!("{object}[{PREFIX}]"), prefix)),
        );
        fields
    }
}

/// Stripe's answer, or the status and message of its refusal.
fn answer(response: &client::Response) -> Result<Value, (u16, String)> {
    let body: Value = response.json().unwrap_or(Value::Null);
    if !response.successful() {
        let message = body["error"]["message"]
            .as_str()
            .map_or_else(|| format!("status {}", response.status()), str::to_owned);
        return Err((response.status().as_u16(), format!("Stripe: {message}")));
    }
    Ok(body)
}

/// The gateway's error for a call that got no answer from Stripe.
fn unreachable(error: client::Error) -> laravel::Error {
    Error::gateway(format!(
        "Stripe couldn't be reached ({error}): try again, which the idempotency key makes safe, and check STRIPE_API_BASE and the server's network"
    ))
    .into()
}

fn field(name: &str, value: impl ToString) -> (String, String) {
    (name.to_owned(), value.to_string())
}

#[async_trait]
impl PaymentGateway for Stripe {
    fn name(&self) -> &str {
        "stripe"
    }

    async fn create_checkout(&self, request: &CheckoutRequest) -> laravel::Result<GatewaySession> {
        checkout::create(self, request).await
    }

    async fn retrieve_checkout(&self, session_id: &str) -> laravel::Result<Option<PaymentEvent>> {
        match self
            .get(&format!("/v1/checkout/sessions/{session_id}"))
            .await?
        {
            Ok(session) => webhook::session_event(&session),
            Err((_, message)) => Err(Error::gateway(message).into()),
        }
    }

    async fn expire_checkout(&self, session_id: &str) -> laravel::Result<()> {
        let path = format!("/v1/checkout/sessions/{session_id}");
        let key = format!("shop-session-{session_id}-expire");
        let message = match self
            .send(&format!("{path}/expire"), &key, Vec::new())
            .await?
        {
            Ok(_) => return Ok(()),
            Err((400..=499, message)) => message,
            Err((_, message)) => return Err(Error::gateway(message).into()),
        };
        // Stripe expires only an open session: one that's complete was paid, though its webhook
        // may not have come yet, and one that's expired, or that Stripe doesn't have, can't be.
        match self.get(&path).await? {
            Ok(found) if found["status"] == "complete" => Err(Error::SessionPaid.into()),
            Ok(found) if found["status"] == "expired" => Ok(()),
            Err((404, _)) => {
                tracing::info!(session = session_id, %message, "Stripe has no such checkout session");
                Ok(())
            }
            Ok(_) => Err(Error::gateway(message).into()),
            Err((_, message)) => Err(Error::gateway(message).into()),
        }
    }

    async fn refund(
        &self,
        payment: &ShopPayment,
        amount: &Money,
        idempotency_key: &str,
    ) -> laravel::Result<String> {
        let intent = payment.payment_id.as_deref().ok_or_else(|| {
            Error::gateway(format!(
                "shop payment {} has no Stripe payment to refund",
                payment.id
            ))
        })?;
        let mut form = vec![
            field("payment_intent", intent),
            field("amount", amount.to_stripe_amount().map_err(Error::from)?),
        ];
        form.extend(self.metadata("metadata", payment.order_id, payment.attempt));
        // A request Stripe finds wrong, or a card's refusal, fails the same however often it's
        // sent. A rate limit, a key that's wrong and a 5xx can pass.
        let refund = match self.send("/v1/refunds", idempotency_key, form).await? {
            Ok(refund) => refund,
            Err((400 | 402, message)) => {
                return Err(Error::Gateway {
                    message,
                    retryable: false,
                }
                .into());
            }
            Err((_, message)) => return Err(Error::gateway(message).into()),
        };
        refund["id"]
            .as_str()
            .map(str::to_owned)
            .ok_or_else(|| Error::gateway("Stripe answered a refund without an id").into())
    }

    async fn taxes(&self, session_id: &str) -> laravel::Result<Vec<GatewayTax>> {
        let path =
            format!("/v1/checkout/sessions/{session_id}?expand%5B%5D=total_details.breakdown");
        match self.get(&path).await? {
            Ok(session) => webhook::taxes(&session),
            Err((_, message)) => Err(Error::gateway(message).into()),
        }
    }
}

#[cfg(test)]
mod tests {
    use laravel::db::values;
    use laravel::testing::prelude::*;
    use laravel::time::Timestamp;
    use laravel_orders::Order;
    use serde_json::json;

    use super::*;
    use crate::common::{checkout, cluster, cluster_of, refunds, rows};
    use crate::testing::{SendsStripeWebhooks, StripeEvent};
    use crate::{RefundFailed, Shop, ShopError, ShopRefundStatus};

    #[test]
    fn keeps_its_secret_out_of_debug_output() {
        let config = ShopConfig {
            secret: Some("sk_test_hidden".into()),
            ..ShopConfig::default()
        };
        let stripe = format!("{:?}", Stripe::from_config(&config).unwrap());
        assert!(!stripe.contains("hidden"), "{stripe}");
    }

    #[tokio::test]
    async fn fails_as_the_gateway_when_stripe_cant_be_reached() {
        let shop = cluster(1).await;
        shop.on(0, async || {
            let _http = client::fake()
                .with("*", client::failed_connection())
                .prevent_stray_requests();
            let config = ShopConfig {
                secret: Some("sk_test_unused".into()),
                ..ShopConfig::default()
            };
            let stripe = Stripe::from_config(&config).unwrap();
            for error in [
                stripe.retrieve_checkout("cs_1").await.unwrap_err(),
                stripe.expire_checkout("cs_1").await.unwrap_err(),
            ] {
                assert!(error.is_gateway_failed(), "{error}");
                assert!(error.to_string().contains("STRIPE_API_BASE"), "{error}");
            }
        })
        .await;
    }

    #[tokio::test]
    async fn sends_a_throttled_refund_again_and_fails_a_refused_one_once() {
        let stripe = Stripe::from_config(&ShopConfig {
            secret: Some("sk_test_unused".into()),
            ..ShopConfig::default()
        })
        .unwrap();
        let shop = cluster_of(2, |provider| provider.gateway(stripe.clone())).await;
        let refused = || {
            client::response()
                .status(400)
                .json(json!({ "error": { "message": "Charge ch_1 has been disputed." } }))
        };
        let throttled = client::response()
            .status(429)
            .json(json!({ "error": { "message": "Too many requests." } }));
        let (first, events, checkout) = shop
            .on(0, async || {
                let http = client::fake()
                    .with(
                        "*/v1/checkout/sessions",
                        json!({ "id": "cs_test_1", "url": "https://checkout.stripe.com/c/pay/cs_test_1" }),
                    )
                    .with(
                        "*/v1/refunds",
                        client::sequence().push(throttled).when_empty(refused()),
                    )
                    .prevent_stray_requests();
                let events = laravel::event::fake().only::<RefundFailed>();
                (http, events, checkout(1).await)
            })
            .await;
        // Either server's sweep may publish the event.
        let (second, other_events) = shop
            .on(1, async || {
                let http = client::fake()
                    .with("*/v1/refunds", refused())
                    .prevent_stray_requests();
                (http, laravel::event::fake().only::<RefundFailed>())
            })
            .await;
        (shop.apps[0]
            .stripe_webhook(StripeEvent::paid(&checkout))
            .await)
            .assert_ok();
        let order = shop
            .on(0, async || {
                let mut order = Order::find_by_number(&checkout.order.number).await.unwrap();
                let refund = Shop::refund(&mut order).all().await.unwrap();
                assert_eq!(
                    (refund.status, refund.last_error.as_deref()),
                    (
                        ShopRefundStatus::Pending,
                        Some("Stripe: Too many requests.")
                    )
                );
                rows("shop_refunds", "order_id", &order)
                    .update(values! { locked_until: None::<Timestamp> })
                    .await
                    .unwrap();
                order
            })
            .await;
        shop.race(4, |i| {
            let app = shop.apps[i % 2].clone();
            Box::pin(async move {
                app.command("shop:sweep").await.assert_successful();
            })
        })
        .await;
        shop.apps[0].tick("shop:outbox").await.unwrap();

        shop.on(0, async || {
            let refunds = refunds(&order).await;
            assert_eq!(
                (refunds[0].status, refunds[0].last_error.as_deref()),
                (
                    ShopRefundStatus::Failed,
                    Some("Stripe: Charge ch_1 has been disputed.")
                )
            );
        })
        .await;
        let sent = |http: &client::HttpFake| {
            let sent = http.sent();
            sent.iter()
                .filter(|request| request.url().ends_with("/v1/refunds"))
                .count()
        };
        assert_eq!(sent(&first) + sent(&second), 2);
        assert_eq!(
            events.dispatched::<RefundFailed>().len()
                + other_events.dispatched::<RefundFailed>().len(),
            1
        );
    }
}
