use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use async_trait::async_trait;
use laravel::time::Timestamp;
use laravel_currency::Money;
use laravel_orders::OrderLine;

use super::webhooks::{self, Received, Webhook};
use super::{CheckoutRequest, GatewaySession, GatewayTax, PaymentEvent, PaymentGateway};
use crate::{Error, ShopPayment};

/// Where the fake's checkout page is, outside production: `/{session}` shows the order, and
/// `/{session}/pay` and `/{session}/cancel` pay or leave it.
pub(crate) const CHECKOUT: &str = "/shop/fake-checkout";

/// A gateway that keeps everything in memory, for tests and for development without Stripe keys.
/// It adds no tax. Its sessions are paid with [`pay`](Self::pay), which sends the webhook a real
/// payment would.
///
/// ```no_run
/// use laravel_shop::prelude::*;
///
/// let gateway = FakeGateway::new();
/// laravel::Application::configure().with_providers(|providers| {
///     providers.add(ShopServiceProvider::new().gateway(gateway.clone()));
/// });
/// ```
#[derive(Clone, Default)]
pub struct FakeGateway {
    state: Arc<Mutex<FakeState>>,
}

#[derive(Default)]
struct FakeState {
    sessions: Vec<FakeSession>,
    refunds: Vec<FakeRefund>,
    expired: Vec<String>,
    paid: Vec<String>,
    taxes: HashMap<String, Vec<GatewayTax>>,
    failing: bool,
}

/// A checkout session the fake opened, as checkout asked for it.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct FakeSession {
    pub id: String,
    pub url: String,
    pub order_id: i64,
    pub attempt: i64,
    /// The order's total, which the fake charges with no tax.
    pub total: Money,
    /// The order's lines: what a gateway's line items, such as Stripe's, are made of.
    pub lines: Vec<OrderLine>,
    pub idempotency_key: String,
    pub expires_at: Timestamp,
    pub success_url: String,
    pub cancel_url: String,
    pub email: Option<String>,
}

/// A refund the fake made.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct FakeRefund {
    pub id: String,
    /// The [`ShopPayment`] refunded.
    pub shop_payment_id: i64,
    pub amount: Money,
    pub idempotency_key: String,
}

impl FakeGateway {
    /// A fake with nothing in it.
    ///
    /// ```
    /// let gateway = laravel_shop::FakeGateway::new();
    /// assert!(gateway.sessions().is_empty());
    /// ```
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    fn state(&self) -> MutexGuard<'_, FakeState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn check(&self) -> laravel::Result<()> {
        if self.state().failing {
            return Err(Error::gateway("the fake gateway is failing").into());
        }
        Ok(())
    }

    /// The sessions opened, one for each idempotency key.
    ///
    /// ```
    /// assert!(laravel_shop::FakeGateway::new().sessions().is_empty());
    /// ```
    #[must_use]
    pub fn sessions(&self) -> Vec<FakeSession> {
        self.state().sessions.clone()
    }

    /// The refunds made, one for each idempotency key.
    ///
    /// ```
    /// assert!(laravel_shop::FakeGateway::new().refunds().is_empty());
    /// ```
    #[must_use]
    pub fn refunds(&self) -> Vec<FakeRefund> {
        self.state().refunds.clone()
    }

    /// The ids of the sessions expired.
    ///
    /// ```
    /// assert!(laravel_shop::FakeGateway::new().expired().is_empty());
    /// ```
    #[must_use]
    pub fn expired(&self) -> Vec<String> {
        self.state().expired.clone()
    }

    /// Name the taxes of a session, which [`PaymentGateway::taxes`] then reports, as Stripe Tax's
    /// breakdown would. The fake still charges none itself.
    ///
    /// ```
    /// use laravel_currency::Money;
    /// use laravel_shop::{FakeGateway, GatewayTax};
    ///
    /// let gateway = FakeGateway::new();
    /// gateway.tax("cs_fake_1", vec![GatewayTax::new("VAT", "20", Money::of("2.00", "EUR")?)]);
    /// # Ok::<(), laravel_currency::Error>(())
    /// ```
    pub fn tax(&self, session_id: impl Into<String>, taxes: Vec<GatewayTax>) {
        self.state().taxes.insert(session_id.into(), taxes);
    }

    /// Make every call fail, as an outage would, until it's called with `false`.
    ///
    /// ```
    /// let gateway = laravel_shop::FakeGateway::new();
    /// gateway.fail(true);
    /// ```
    pub fn fail(&self, failing: bool) {
        self.state().failing = failing;
    }

    /// Pay the session: send the `checkout.session.completed` webhook a payment sends, with a new
    /// event id, for its order's total. From now on, closing the session fails with
    /// [`Error::SessionPaid`], as Stripe's would.
    ///
    /// ```no_run
    /// # async fn example(gateway: laravel_shop::FakeGateway, checkout: laravel_shop::ShopCheckout) -> laravel::Result<()> {
    /// gateway.pay(checkout.payment.session_id.as_deref().unwrap()).await?;
    /// # Ok(()) }
    /// ```
    ///
    /// # Errors
    ///
    /// [`Error::Gateway`] for a session the fake didn't open or expired, and the reason the
    /// webhook couldn't be handled, which `shop:sweep` tries again.
    pub async fn pay(&self, session_id: &str) -> laravel::Result<()> {
        let event = {
            let mut state = self.state();
            let session = state
                .sessions
                .iter()
                .find(|session| session.id == session_id)
                .cloned()
                .ok_or_else(|| {
                    Error::gateway(format!(
                        "the fake gateway has no checkout session `{session_id}`: it forgets them when the server restarts, so check out again"
                    ))
                })?;
            if state.expired.contains(&session.id) {
                return Err(
                    Error::gateway(format!("checkout session `{session_id}` expired")).into(),
                );
            }
            if !state.paid.contains(&session.id) {
                state.paid.push(session.id.clone());
            }
            paid(&session)?
        };
        let webhook = Webhook {
            id: format!("evt_fake_{}", laravel::str::random(16)),
            gateway: "fake".into(),
            kind: "checkout.session.completed".into(),
            event: Some(event),
        };
        match webhooks::receive(webhook).await? {
            Received::Deferred(error) => Err(laravel::Error::msg(error)),
            _ => Ok(()),
        }
    }
}

/// The event a payment of the session sends, with no tax.
fn paid(session: &FakeSession) -> laravel::Result<PaymentEvent> {
    Ok(PaymentEvent::Paid {
        session_id: session.id.clone(),
        payment_id: Some(format!("pi_fake_{}", session.id)),
        order_id: Some(session.order_id),
        attempt: Some(session.attempt),
        total: session.total,
        tax: Money::zero(session.total.currency).map_err(Error::from)?,
    })
}

#[async_trait]
impl PaymentGateway for FakeGateway {
    fn name(&self) -> &str {
        "fake"
    }

    async fn create_checkout(&self, request: &CheckoutRequest) -> laravel::Result<GatewaySession> {
        self.check()?;
        let mut state = self.state();
        if let Some(session) = state
            .sessions
            .iter()
            .find(|session| session.idempotency_key == request.idempotency_key)
        {
            return Ok(GatewaySession {
                id: session.id.clone(),
                url: session.url.clone(),
            });
        }
        let id = format!("cs_fake_{}", laravel::str::random(16));
        let url = format!(
            "{}{CHECKOUT}/{id}",
            laravel::config().app.url.trim_end_matches('/')
        );
        state.sessions.push(FakeSession {
            id: id.clone(),
            url: url.clone(),
            order_id: request.order.id,
            attempt: request.attempt,
            total: request.order.total,
            lines: request.lines.clone(),
            idempotency_key: request.idempotency_key.clone(),
            expires_at: request.expires_at,
            success_url: request.success_url.clone(),
            cancel_url: request.cancel_url.clone(),
            email: request.email.clone(),
        });
        Ok(GatewaySession { id, url })
    }

    async fn retrieve_checkout(&self, session_id: &str) -> laravel::Result<Option<PaymentEvent>> {
        self.check()?;
        let state = self.state();
        let session = state
            .sessions
            .iter()
            .find(|session| session.id == session_id)
            .ok_or_else(|| {
                Error::gateway(format!(
                    "the fake gateway has no checkout session `{session_id}`"
                ))
            })?;
        if state.paid.contains(&session.id) {
            return paid(session).map(Some);
        }
        Ok(state
            .expired
            .contains(&session.id)
            .then(|| PaymentEvent::Expired {
                session_id: session.id.clone(),
                order_id: Some(session.order_id),
                attempt: Some(session.attempt),
            }))
    }

    async fn expire_checkout(&self, session_id: &str) -> laravel::Result<()> {
        self.check()?;
        let mut state = self.state();
        if state.paid.iter().any(|paid| paid == session_id) {
            return Err(Error::SessionPaid.into());
        }
        if !state.expired.iter().any(|expired| expired == session_id) {
            state.expired.push(session_id.to_owned());
        }
        Ok(())
    }

    async fn refund(
        &self,
        payment: &ShopPayment,
        amount: &Money,
        idempotency_key: &str,
    ) -> laravel::Result<String> {
        self.check()?;
        let mut state = self.state();
        if let Some(refund) = state
            .refunds
            .iter()
            .find(|refund| refund.idempotency_key == idempotency_key)
        {
            return Ok(refund.id.clone());
        }
        let id = format!("re_fake_{}", state.refunds.len() + 1);
        state.refunds.push(FakeRefund {
            id: id.clone(),
            shop_payment_id: payment.id,
            amount: *amount,
            idempotency_key: idempotency_key.to_owned(),
        });
        Ok(id)
    }

    async fn taxes(&self, session_id: &str) -> laravel::Result<Vec<GatewayTax>> {
        self.check()?;
        Ok(self
            .state()
            .taxes
            .get(session_id)
            .cloned()
            .unwrap_or_default())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ShopPaymentStatus;

    #[tokio::test]
    async fn refunds_once_for_each_idempotency_key() {
        let usd = |cents| Money::of_minor(cents, "USD").unwrap();
        let payment = ShopPayment {
            id: 7,
            organization_id: 0,
            order_id: 42,
            gateway: "fake".into(),
            session_id: Some("cs_fake_1".into()),
            url: None,
            attempt: 1,
            status: ShopPaymentStatus::Paid,
            payment_id: Some("pi_fake_1".into()),
            email: None,
            total: usd(1000),
            tax: usd(0),
            refunded: usd(0),
            tax_refunded: usd(0),
            expires_at: Timestamp::UNIX_EPOCH,
            paid_at: None,
            created_at: Timestamp::UNIX_EPOCH,
            updated_at: Timestamp::UNIX_EPOCH,
            __connection: Default::default(),
        };
        let gateway = FakeGateway::new();
        let first = gateway
            .refund(&payment, &usd(400), "refund-1")
            .await
            .unwrap();
        let again = gateway
            .refund(&payment, &usd(400), "refund-1")
            .await
            .unwrap();
        let second = gateway
            .refund(&payment, &usd(100), "refund-2")
            .await
            .unwrap();
        assert_eq!(first, again);
        assert_ne!(first, second);
        assert_eq!(gateway.refunds().len(), 2);
        assert_eq!(gateway.refunds()[0].shop_payment_id, 7);

        gateway.fail(true);
        assert!(
            gateway
                .refund(&payment, &usd(100), "refund-3")
                .await
                .is_err()
        );
    }
}
