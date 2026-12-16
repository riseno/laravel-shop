//! laravel-rewards: points for a paid order, taken back on a refund, and given back when the
//! refund fails.

use laravel::container::Registrar;
use laravel::db;
use laravel::event::Event;
use laravel::model::update;
use laravel_currency::Money;
use laravel_orders::{Order, OrderPaid, OrderRefunded};
use laravel_rewards::{EntryKind, Error, HasPoints, LedgerEntry, Rewards};
use serde_json::json;

use crate::integrations::customer;
use crate::integrations::organization::in_organization;
use crate::{RefundFailed, ShopRefund, ShopRefundStatus};

/// How many times an earn or reversal is tried when the database makes it a deadlock's victim.
const ATTEMPTS: u32 = 5;

/// Listen for paid, refunded and failed orders, earning `rule` for the `U` whose key is the
/// order's customer id. The outbox delivers each event at least once, on any server, in no set
/// order, and each earns, takes back or gives back once: an order earns on what it was paid less
/// its refunds by then, and those refunds take nothing back when they're heard. A guest's order
/// earns nothing.
pub(crate) fn register<U: HasPoints>(app: &mut Registrar, rule: &str) {
    let (rule, again) = (rule.to_owned(), rule.to_owned());
    app.events()
        .listen(move |paid: Event<OrderPaid>| {
            let rule = rule.clone();
            async move {
                let (order, organization) = (paid.order_id, paid.organization_id);
                let earned = in_organization(organization, || {
                    locked(order, organization, async |order| {
                        earn::<U>(&order, &rule).await
                    })
                });
                settle("OrderPaid", earned.await)
            }
        })
        .listen(async |refunded: Event<OrderRefunded>| {
            let taken = in_organization(refunded.organization_id, || take_back::<U>(&refunded));
            settle("OrderRefunded", taken.await)
        })
        .listen(move |failed: Event<RefundFailed>| {
            let rule = again.clone();
            async move {
                let given =
                    in_organization(failed.organization_id, || give_back::<U>(&failed, &rule));
                settle("RefundFailed", given.await)
            }
        });
}

/// `rule`'s points for what the order kept of its payment, once. The refunds it kept them after
/// are left out of what refunds take back; a failed one counts for nothing.
async fn earn<U: HasPoints>(order: &Order, rule: &str) -> laravel::Result<Option<LedgerEntry>> {
    let Some(customer) = customer::<U>(order).await? else {
        return Ok(None);
    };
    let kept = order.paid.subtract(order.refunded)?;
    if !kept.is_positive() {
        return Ok(None);
    }
    let failed = failed(order).await?;
    let refunds: Vec<i64> = order
        .refunds()
        .await?
        .iter()
        .map(|refund| refund.id)
        .filter(|id| !failed.contains(id))
        .collect();
    Rewards::earn(&customer, rule)
        .spend(kept)
        .metadata(json!({ "order": order.id, "refunds": refunds }))
        .key(earned(order.id))
        .await
}

/// The refund's share of the order's points: off what the order earned, then off what failed
/// refunds gave back, each up to the spend it was for. Nothing when the order earned after the
/// refund and left it out, or when the refund failed. Points that weren't for a spend, a fixed
/// rule's, have no share: they go back when the order's refunded in full.
async fn take_back<U: HasPoints>(refunded: &OrderRefunded) -> laravel::Result<Option<()>> {
    locked(refunded.order_id, refunded.organization_id, async |order| {
        let Some(customer) = customer::<U>(&order).await? else {
            return Ok(None);
        };
        let refund = refunded.refund_id;
        let (entries, reversals) = ledger(&customer, &order).await?;
        // Not earned yet: the earn leaves this refund out when it's heard.
        let Some(own) = entries.first() else {
            return Ok(None);
        };
        if left_out(own, refund)
            || reversals.iter().any(|reversal| took_back(reversal, refund))
            || failed(&order).await?.contains(&refund)
        {
            return Ok(None);
        }
        let for_spend = own.spend_amount.is_some();
        if !for_spend && order.refunded.amount < order.paid.amount {
            tracing::warn!(
                order = order.number,
                refund,
                "A part refund takes back none of a fixed rule's points: they go back when the order's refunded in full; give the rule a .per(..) to take back each refund's share"
            );
            return Ok(None);
        }
        let mut left = refunded.amount.amount;
        for entry in &entries {
            let key = if entry.id == own.id {
                format!("shop-refund-{refund}")
            } else {
                format!("shop-refund-{refund}-{}", entry.id)
            };
            let mut reversal = Rewards::reverse(&customer, entry.idempotency_key.clone().unwrap_or_default())
                .for_("refund")
                .key(key);
            if for_spend {
                let taken: i64 = reversals
                    .iter()
                    .filter(|reversal| reversal.reverses == Some(entry.id))
                    .filter_map(|reversal| reversal.spend_amount)
                    .sum();
                let part = (entry.spend_amount.unwrap_or(0) - taken).min(left);
                if part <= 0 {
                    continue;
                }
                left -= part;
                reversal = reversal.refund(Money {
                    amount: part,
                    ..refunded.amount
                });
            }
            reversal.await?;
        }
        Ok(Some(()))
    })
    .await
}

/// What a failed refund took back of the order's points, given back once: earned again on the
/// spend it took them back for, or a fixed rule's awarded. A refund the order earned after, and
/// left out, took nothing: its share is earned now. An order that hasn't earned earns now.
async fn give_back<U: HasPoints>(failed: &RefundFailed, rule: &str) -> laravel::Result<Option<()>> {
    let refund = ShopRefund::query()
        .filter(
            ShopRefund::id.eq(failed.refund_id)
                & ShopRefund::organization_id.eq(failed.organization_id),
        )
        .first()
        .await?;
    // A late payment's refund: its order wasn't paid by it, so it earned nothing.
    let Some(refund) = refund.and_then(|refund| refund.order_refund_id) else {
        return Ok(None);
    };
    locked(failed.order_id, failed.organization_id, async |order| {
        let Some(customer) = customer::<U>(&order).await? else {
            return Ok(None);
        };
        let (entries, reversals) = ledger(&customer, &order).await?;
        let Some(own) = entries.first() else {
            return earn::<U>(&order, rule).await.map(|_| Some(()));
        };
        let metadata = json!({ "order": order.id, "refund": refund });
        let taken: Vec<&LedgerEntry> = reversals
            .iter()
            .filter(|reversal| took_back(reversal, refund))
            .collect();
        if own.spend_amount.is_none() {
            let points: i64 = taken.iter().map(|reversal| -reversal.points).sum();
            if points > 0 {
                Rewards::award(&customer, points)
                    .for_("refund failed")
                    .metadata(metadata)
                    .key(given_back(refund))
                    .await?;
            }
            return Ok(Some(()));
        }
        let spend = if left_out(own, refund) {
            let refunds = order.refunds().await?;
            refunds
                .iter()
                .find(|recorded| recorded.id == refund)
                .map(|recorded| recorded.amount)
        } else {
            let spend: i64 = taken
                .iter()
                .filter_map(|reversal| reversal.spend_amount)
                .sum();
            (spend > 0).then_some(Money {
                amount: spend,
                ..order.paid
            })
        };
        if let Some(spend) = spend {
            Rewards::earn(&customer, rule)
                .spend(spend)
                .metadata(metadata)
                .key(given_back(refund))
                .await?;
        }
        Ok(Some(()))
    })
    .await
}

/// The key of the order's earned entry.
fn earned(order: i64) -> String {
    format!("shop-order-{order}")
}

/// The key of the entry that gave back what order refund `refund` took.
fn given_back(refund: i64) -> String {
    format!("shop-refund-failed-{refund}")
}

/// The customer's entries that earned on the order, oldest first, so its own earn, then those
/// that gave back its failed refunds' points; and the reversals of any of them.
async fn ledger<U: HasPoints>(
    customer: &U,
    order: &Order,
) -> laravel::Result<(Vec<LedgerEntry>, Vec<LedgerEntry>)> {
    let mut keys = vec![earned(order.id)];
    keys.extend(
        order
            .refunds()
            .await?
            .iter()
            .map(|refund| given_back(refund.id)),
    );
    let mut entries = customer
        .points_history()
        .filter(LedgerEntry::kind.eq(EntryKind::Earned) & LedgerEntry::idempotency_key.is_in(keys))
        .get()
        .await?;
    // A give-back is only ever posted after the order's own earn.
    entries.sort_by_key(|entry| entry.id);
    let reversals = customer
        .points_history()
        .filter(
            LedgerEntry::kind.eq(EntryKind::Reversed)
                & LedgerEntry::reverses.is_in(entries.iter().map(|entry| entry.id)),
        )
        .get()
        .await?;
    Ok((entries, reversals))
}

/// Whether the order's earn kept its points after order refund `refund`, which took none.
fn left_out(earned: &LedgerEntry, refund: i64) -> bool {
    earned.metadata["refunds"]
        .as_array()
        .into_iter()
        .flatten()
        .any(|id| id.as_i64() == Some(refund))
}

/// Whether `reversal` took back points for order refund `refund`.
fn took_back(reversal: &LedgerEntry, refund: i64) -> bool {
    let key = format!("shop-refund-{refund}");
    reversal
        .idempotency_key
        .as_deref()
        .is_some_and(|taken| taken == key || taken.starts_with(&format!("{key}-")))
}

/// The order refunds of the order's shop refunds that failed: they no longer count.
async fn failed(order: &Order) -> laravel::Result<Vec<i64>> {
    let failed = ShopRefund::query()
        .filter(
            ShopRefund::order_id.eq(order.id)
                & ShopRefund::organization_id.eq(order.organization_id)
                & ShopRefund::status.eq(ShopRefundStatus::Failed),
        )
        .get()
        .await?;
    Ok(failed
        .iter()
        .filter_map(|refund| refund.order_refund_id)
        .collect())
}

/// `work` on the order as it is now, in a transaction whose first statement locks its row, so an
/// order's earn, reversals and give-backs take turns on every server and each sees the last one's
/// points, and a refund failing, which locks the order too, comes before or after them:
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

/// A listener's result from what its earn, reversal or give-back did. The package's refusals,
/// such as a reached cap or a refund of an order that earned nothing, are logged and move
/// nothing, as hearing the event again won't change them. Other errors, such as the database's,
/// fail the listener, so the outbox delivers the event again.
fn settle<T>(event: &str, done: laravel::Result<T>) -> laravel::Result<()> {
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
