use laravel::model::model;
use laravel::prelude::*;
use laravel::time::Timestamp;
use laravel_currency::Money;
use serde::{Deserialize, Serialize};

/// One refund sent to the gateway: what goes back, the tax in it, and whether the gateway took
/// it. It's written in the transaction that records it on the order, then sent, so `shop:sweep`
/// sends again what the gateway didn't take.
///
/// ```no_run
/// use laravel_shop::prelude::*;
///
/// # async fn example(mut order: laravel_orders::Order) -> laravel::Result<()> {
/// let refund = Shop::refund(&mut order).all().await?;
/// if refund.status == ShopRefundStatus::Pending {
///     println!("{} goes back once the gateway takes it", refund.amount);
/// }
/// # Ok(()) }
/// ```
#[cfg_attr(
    feature = "organization",
    laravel_organization::belongs_to_organization
)]
#[model(table = "shop_refunds", hooks)]
#[non_exhaustive]
pub struct ShopRefund {
    pub id: i64,
    /// The organization it belongs to, its order's; `0` without the `organization` feature.
    #[default]
    pub organization_id: i64,
    pub order_id: i64,
    pub shop_payment_id: i64,
    /// laravel-orders' `OrderRefund` it records; `None` for a late payment's, as its order wasn't
    /// paid.
    pub order_refund_id: Option<i64>,
    pub kind: ShopRefundKind,
    #[default]
    pub status: ShopRefundStatus,
    /// What goes back, tax included.
    #[embed]
    pub amount: Money,
    /// The tax in it.
    #[embed]
    pub tax: Money,
    /// The gateway's refund, such as Stripe's `re_..`.
    pub gateway_refund_id: Option<String>,
    /// How many times it was sent.
    pub attempts: i64,
    /// Why the last send failed.
    pub last_error: Option<String>,
    pub created_at: Timestamp,
    pub updated_at: Timestamp,
}

/// Why a refund was made.
///
/// ```
/// use laravel_shop::ShopRefundKind;
///
/// assert_eq!(serde_json::to_value(ShopRefundKind::Dashboard).unwrap(), "dashboard");
/// ```
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize, Enum)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum ShopRefundKind {
    /// [`Shop::refund`](crate::Shop::refund).
    #[default]
    Refund,
    /// A payment that came after its order expired or was cancelled, sent back whole.
    Late,
    /// Made in the gateway's dashboard, and recorded from its webhook.
    Dashboard,
}

/// Whether the money went back.
///
/// ```
/// use laravel_shop::ShopRefundStatus;
///
/// assert_eq!(serde_json::to_value(ShopRefundStatus::Pending).unwrap(), "pending");
/// ```
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize, Enum)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum ShopRefundStatus {
    /// Waiting for the gateway to take it: `shop:sweep` sends it again.
    #[default]
    Pending,
    /// The gateway took it.
    Refunded,
    /// The gateway took it, then failed it, so the money stayed with the shop:
    /// [`RefundFailed`](crate::RefundFailed) fired.
    Failed,
}
