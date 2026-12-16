//! laravel-rewards: points for a paid order, taken back on a refund.

use laravel::container::Registrar;
use laravel::db::{self, col};
use laravel::event::Event;
use laravel::model::update;
use laravel_orders::{Order, OrderPaid, OrderRefunded};
use laravel_rewards::{EntryKind, Error, HasPoints, LedgerEntry, Rewards};
use serde_json::json;

use crate::integrations::organization::in_organization;

/// How many times an earn or reversal is tried when the database makes it a deadlock's victim.
const ATTEMPTS: u32 = 5;

/// Listen for paid and refunded orders, earning `rule` for the `U` whose key is the order's
/// customer id. The outbox delivers each event at least once, on any server, in no set order, and
/// each earns or takes back once: an order earns on what it was paid less its refunds by then,
/// and those refunds take nothing back when they're heard. A guest's order earns nothing.
pub(crate) fn register<U: HasPoints>(app: &mut Registrar, rule: &str) {
    let rule = rule.to_owned();
    app.events()
        .listen(move |paid: Event<OrderPaid>| {
            let rule = rule.clone();
            async move {
                let earned = in_organization(paid.organization_id, || earn::<U>(&paid, &rule));
                settle("OrderPaid", earned.await.map(Option::flatten))
            }
        })
        .listen(async |refunded: Event<OrderRefunded>| {
            let taken = in_organization(refunded.organization_id, || take_back::<U>(&refunded));
            settle("OrderRefunded", taken.await.map(Option::flatten))
        });
}

/// `rule`'s points for what the order kept of its payment.
async fn earn<U: HasPoints>(paid: &OrderPaid, rule: &str) -> laravel::Result<Option<LedgerEntry>> {
    locked(paid.order_id, paid.organization_id, async |order| {
        let Some(customer) = customer::<U>(&order).await? else {
            return Ok(None);
        };
        let kept = order.paid.subtract(order.refunded)?;
        if !kept.is_positive() {
            return Ok(None);
        }
        let refunds: Vec<i64> = order
            .refunds()
            .await?
            .iter()
            .map(|refund| refund.id)
            .collect();
        Rewards::earn(&customer, rule)
            .spend(kept)
            .metadata(json!({ "order": order.id, "refunds": refunds }))
            .key(earned(order.id))
            .await
    })
    .await
}

/// The refund's share of the order's points, unless the order earned after it and left it out.
/// Points that weren't for a spend, a fixed rule's, have no share: they go back when the order's
/// refunded in full.
async fn take_back<U: HasPoints>(refunded: &OrderRefunded) -> laravel::Result<Option<LedgerEntry>> {
    locked(refunded.order_id, refunded.organization_id, async |order| {
        let Some(customer) = customer::<U>(&order).await? else {
            return Ok(None);
        };
        let key = earned(order.id);
        let entry = customer
            .points_history()
            .filter(
                LedgerEntry::idempotency_key.eq(key.as_str())
                    & LedgerEntry::kind.eq(EntryKind::Earned),
            )
            .first()
            .await?;
        // Not earned yet: the earn leaves this refund out when it's heard.
        let Some(entry) = entry else {
            return Ok(None);
        };
        let left_out = entry.metadata["refunds"]
            .as_array()
            .into_iter()
            .flatten()
            .any(|id| id.as_i64() == Some(refunded.refund_id));
        if left_out {
            return Ok(None);
        }
        let reverse = Rewards::reverse(&customer, key)
            .for_("refund")
            .key(format!("shop-refund-{}", refunded.refund_id));
        if entry.spend_amount.is_some() {
            return reverse.refund(refunded.amount).await;
        }
        if order.refunded.amount < order.paid.amount {
            tracing::warn!(
                order = order.number,
                refund = refunded.refund_id,
                "A part refund takes back none of a fixed rule's points: they go back when the order's refunded in full; give the rule a .per(..) to take back each refund's share"
            );
            return Ok(None);
        }
        reverse.await
    })
    .await
}

/// The key of the order's earned entry.
fn earned(order: i64) -> String {
    format!("shop-order-{order}")
}

/// The order's customer: the `U` whose key is its customer id, or `None` for a guest, a
/// customer id that isn't a number, or a customer that no longer exists.
async fn customer<U: HasPoints>(order: &Order) -> laravel::Result<Option<U>> {
    let Some(id) = order
        .customer_id
        .as_deref()
        .and_then(|id| id.parse::<i64>().ok())
    else {
        return Ok(None);
    };
    db::table(U::META.table)
        .filter(col(U::META.key.name()).eq(id))
        .first::<U>()
        .await
}

/// `work` on the order as it is now, in a transaction whose first statement locks its row, so an
/// order's earn and reversals take turns on every server and each sees the last one's points:
/// laravel-rewards looks for the customer's account before its own lock. `None` when the order
/// is gone.
async fn locked<T: Send>(
    id: i64,
    organization: i64,
    work: impl AsyncFnOnce(Order) -> laravel::Result<Option<T>> + Clone + Send,
) -> laravel::Result<Option<T>> {
    db::transaction_with_attempts(ATTEMPTS, async move |_| {
        let row = Order::id.eq(id) & Order::organization_id.eq(organization);
        update!(Order::query().filter(row.clone()) {
            updated_at: laravel::now(),
        })
        .await?;
        let Some(order) = Order::query().filter(row).first().await? else {
            return Ok(None);
        };
        work(order).await
    })
    .await
}

/// A listener's result from what its earn or reversal did. The package's refusals, such as a
/// reached cap or a refund of an order that earned nothing, are logged and earn nothing, as
/// hearing the event again won't change them. Other errors, such as the database's, fail the
/// listener, so laravel-orders' outbox delivers the event again.
fn settle(event: &str, done: laravel::Result<Option<LedgerEntry>>) -> laravel::Result<()> {
    let Err(error) = done else {
        return Ok(());
    };
    match Error::from_laravel(&error) {
        Some(refusal @ (Error::CapReached { .. } | Error::NotEarned { .. })) => {
            tracing::debug!(error = refusal.code(), "{event} moved no points: {refusal}");
        }
        Some(refusal) => {
            tracing::warn!(error = refusal.code(), "{event} moved no points: {refusal}");
        }
        None => return Err(error),
    }
    Ok(())
}
