//! The `organization` feature: each laravel-organization `Organization` has payments and refunds
//! of its own, its orders'. Without the feature, everything is organization `0`.

#[cfg(feature = "organization")]
use laravel::model::Changes;
use laravel::model::{Draft, Hooks};
use laravel_orders::Order;

use crate::{ShopPayment, ShopRefund};

/// The current organization's id, or `0` outside one.
#[cfg(feature = "organization")]
pub(crate) fn current_organization() -> i64 {
    laravel_organization::Organization::current().map_or(0, |organization| organization.id)
}

/// `0`: without the `organization` feature there's one set of orders.
#[cfg(not(feature = "organization"))]
pub(crate) const fn current_organization() -> i64 {
    0
}

/// Refuses an order of another organization than the current one, as laravel-orders' own reads
/// do: its `NotFound`, or its `NoShop` with none current.
pub(crate) fn check_current(order: &Order) -> laravel::Result<()> {
    match current_organization() {
        id if id == order.organization_id => Ok(()),
        0 => Err(laravel_orders::Error::NoShop.into()),
        _ => Err(laravel_orders::Error::NotFound.into()),
    }
}

/// Runs `work` with organization `id` current, as a command, a listener or a job has none:
/// `None` when the organization is gone. Organization `0` is the orders placed outside one.
#[cfg(feature = "organization")]
pub(crate) async fn in_organization<T, F>(
    id: i64,
    work: impl FnOnce() -> F,
) -> laravel::Result<Option<T>>
where
    F: std::future::IntoFuture<Output = laravel::Result<T>>,
{
    use laravel_organization::{Organization, central};

    if id == 0 {
        return work().await.map(Some);
    }
    match central(|| Organization::find(id)).await? {
        Some(organization) => organization.execute(work).await.map(Some),
        None => Ok(None),
    }
}

/// Runs `work`: without the `organization` feature there's one set of orders.
#[cfg(not(feature = "organization"))]
pub(crate) async fn in_organization<T, F>(
    _: i64,
    work: impl FnOnce() -> F,
) -> laravel::Result<Option<T>>
where
    F: std::future::IntoFuture<Output = laravel::Result<T>>,
{
    work().await.map(Some)
}

/// Awaits `read` across every organization, as a webhook or `shop:sweep` has none current.
pub(crate) async fn unscoped<F: std::future::IntoFuture>(read: F) -> F::Output {
    #[cfg(feature = "organization")]
    return laravel_organization::without_organization_scope(read).await;
    #[cfg(not(feature = "organization"))]
    read.await
}

// With the feature, `#[belongs_to_organization]` makes the tables known to laravel-organization's
// guard, and its hooks, called last as it asks, check each write.
macro_rules! hooks {
    ($($model:ty),*) => {$(
        /// A new one belongs to the current organization, unless the create names one. With the
        /// `organization` feature, a write to another organization's row is refused.
        impl Hooks for $model {
            async fn creating(draft: &mut Draft<Self>) -> laravel::Result<()> {
                if draft.get(Self::organization_id).is_none() {
                    draft.set(Self::organization_id, current_organization());
                }
                #[cfg(feature = "organization")]
                laravel_organization::hooks::creating(draft)?;
                Ok(())
            }

            #[cfg(feature = "organization")]
            async fn updating(&mut self, changes: &Changes<Self>) -> laravel::Result<()> {
                laravel_organization::hooks::updating(self, changes).await
            }

            #[cfg(feature = "organization")]
            async fn deleting(&self) -> laravel::Result<()> {
                laravel_organization::hooks::deleting(self).await
            }
        }
    )*};
}

hooks!(ShopPayment, ShopRefund);
