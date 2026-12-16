//! The shop's glue to Stripe and to the optional store crates.

#[cfg(feature = "invoices")]
pub(crate) mod invoices;
pub(crate) mod organization;
#[cfg(feature = "rewards")]
pub(crate) mod rewards;
#[cfg(feature = "stripe")]
pub(crate) mod stripe;

/// The order's customer: the `U` whose key is its customer id, or `None` for a guest, a
/// customer id that isn't a number, or a customer that no longer exists.
#[cfg(any(feature = "invoices", feature = "rewards"))]
async fn customer<U: laravel::model::Model>(
    order: &laravel_orders::Order,
) -> laravel::Result<Option<U>> {
    let Some(id) = order
        .customer_id
        .as_deref()
        .and_then(|id| id.parse::<i64>().ok())
    else {
        return Ok(None);
    };
    laravel::db::table(U::META.table)
        .filter(laravel::db::col(U::META.key.name()).eq(id))
        .first::<U>()
        .await
}
