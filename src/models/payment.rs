use laravel::model::model;
use laravel::prelude::*;
use laravel::time::Timestamp;
use laravel_currency::Money;
use laravel_orders::Order;
use serde::{Deserialize, Serialize};

use crate::integrations::organization::{current_organization, unscoped};

/// One checkout session of an order, and what the gateway took on it: Stripe's total and the tax
/// Stripe Tax added, apart, as laravel-orders' order has no tax, and what's been refunded of
/// both. An order has one per checkout attempt, numbered from 1; [`for_order`](Self::for_order)
/// finds the one that matters.
///
/// ```no_run
/// use laravel_shop::prelude::*;
///
/// # async fn example(order: laravel_orders::Order) -> laravel::Result<()> {
/// if let Some(payment) = ShopPayment::for_order(&order).await? {
///     println!("{} paid, {} of it tax", payment.total, payment.tax);
/// }
/// # Ok(()) }
/// ```
///
/// With the `organization` feature, a payment belongs to its order's organization.
#[cfg_attr(
    feature = "organization",
    laravel_organization::belongs_to_organization
)]
#[model(table = "shop_payments", hooks)]
#[non_exhaustive]
pub struct ShopPayment {
    pub id: i64,
    /// The organization it belongs to, its order's; `0` without the `organization` feature.
    #[default]
    pub organization_id: i64,
    pub order_id: i64,
    /// The gateway that opened it, such as `stripe` or `fake`.
    pub gateway: String,
    /// The gateway's session id, such as Stripe's `cs_..`; `None` until the gateway answers.
    pub session_id: Option<String>,
    /// Where the customer pays.
    pub url: Option<String>,
    /// Which checkout of the order it is, from 1.
    pub attempt: i64,
    #[default]
    pub status: ShopPaymentStatus,
    /// The gateway's payment, such as Stripe's payment intent `pi_..`.
    pub payment_id: Option<String>,
    pub email: Option<String>,
    /// What the customer paid: the order's total plus the tax. Zero until paid.
    #[embed]
    pub total: Money,
    /// What the gateway's tax added.
    #[embed]
    pub tax: Money,
    /// What's been refunded of the total, tax included.
    #[embed]
    pub refunded: Money,
    /// The tax in what's been refunded.
    #[embed]
    pub tax_refunded: Money,
    /// When the session closes unpaid, by the database's clock.
    pub expires_at: Timestamp,
    pub paid_at: Option<Timestamp>,
    pub created_at: Timestamp,
    pub updated_at: Timestamp,
}

impl ShopPayment {
    /// The order's payment: the paid one, else its latest checkout's, or `None` for an order
    /// that never went to checkout, or that's another organization's than the current one.
    ///
    /// ```no_run
    /// use laravel_shop::prelude::*;
    ///
    /// # async fn example(order: laravel_orders::Order) -> laravel::Result<()> {
    /// let payment = ShopPayment::for_order(&order).await?;
    /// # Ok(()) }
    /// ```
    ///
    /// # Errors
    ///
    /// Fails when the database can't be read.
    pub async fn for_order(order: &Order) -> laravel::Result<Option<Self>> {
        let mut payments = Self::query()
            .filter(Self::order_id.eq(order.id) & Self::organization_id.eq(current_organization()))
            .order_by(Self::attempt.desc())
            .get()
            .await?;
        let paid = payments
            .iter()
            .position(|payment| payment.status == ShopPaymentStatus::Paid);
        Ok(match paid {
            Some(paid) => Some(payments.swap_remove(paid)),
            None => payments.into_iter().next(),
        })
    }

    /// What's left to refund: the total less what's been refunded, tax included.
    ///
    /// ```no_run
    /// # fn example(payment: &laravel_shop::ShopPayment) -> Result<(), laravel_currency::Error> {
    /// println!("up to {} can be refunded", payment.refundable()?);
    /// # Ok(()) }
    /// ```
    ///
    /// # Errors
    ///
    /// Never for a payment the shop wrote, whose amounts share a currency.
    pub fn refundable(&self) -> Result<Money, laravel_currency::Error> {
        self.total.subtract(self.refunded)
    }

    /// The payment whose checkout session is `session_id`, in any organization, as a webhook has
    /// none current.
    pub(crate) async fn find_session(session_id: &str) -> laravel::Result<Option<Self>> {
        unscoped(Self::first_where(Self::session_id.eq(session_id))).await
    }
}

/// Where a checkout session is.
///
/// ```
/// use laravel_shop::ShopPaymentStatus;
///
/// assert_eq!(serde_json::to_value(ShopPaymentStatus::Late).unwrap(), "late");
/// ```
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize, Enum)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum ShopPaymentStatus {
    /// Waiting for the customer to pay.
    #[default]
    Open,
    /// Paid, and the order with it.
    Paid,
    /// Closed unpaid.
    Expired,
    /// Paid after its order expired or was cancelled, so the order wasn't: see
    /// [`LatePayments`](crate::LatePayments).
    Late,
}
