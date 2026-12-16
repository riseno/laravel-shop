//! The shop's outbox, as laravel-orders' is: an event is a row written in the transaction that
//! made the change, so it commits or rolls back with it. Publishing claims each row with a lease,
//! dispatches it, then marks it published: a crash before the mark leaves the row to publish
//! again once the lease runs out, and the event's `id` lets listeners drop the repeat.

use laravel::db::{self, col, values};
use serde::Serialize;

use super::{OrderPaidLate, RefundFailed, RefundSent};
use crate::integrations::organization::in_organization;
use crate::models::clock;

const OUTBOX: &str = "shop_outbox";

/// How long a publisher has a row before another may take it, in seconds.
const LEASE: i64 = 60;

/// An event the outbox carries.
pub(crate) trait ShopEvent: Serialize {
    const NAME: &'static str;

    fn id(&self) -> &str;

    /// The organization its listeners hear it in.
    fn organization_id(&self) -> i64;
}

impl ShopEvent for OrderPaidLate {
    const NAME: &'static str = "OrderPaidLate";

    fn id(&self) -> &str {
        &self.id
    }

    fn organization_id(&self) -> i64 {
        self.organization_id
    }
}

impl ShopEvent for RefundSent {
    const NAME: &'static str = "RefundSent";

    fn id(&self) -> &str {
        &self.id
    }

    fn organization_id(&self) -> i64 {
        self.organization_id
    }
}

impl ShopEvent for RefundFailed {
    const NAME: &'static str = "RefundFailed";

    fn id(&self) -> &str {
        &self.id
    }

    fn organization_id(&self) -> i64 {
        self.organization_id
    }
}

/// Write `event` to the outbox, in the caller's transaction.
pub(crate) async fn record<E: ShopEvent>(event: &E) -> laravel::Result<()> {
    db::table(OUTBOX)
        .insert(values! {
            event_id: event.id(),
            name: E::NAME,
            payload: serde_json::to_string(event)?,
            created_at: clock::now()?,
        })
        .await?;
    Ok(())
}

/// A new event id: a ULID, which sorts by when it was made.
pub(crate) fn id() -> String {
    laravel::str::ulid().to_string()
}

#[derive(db::FromRow)]
struct Row {
    id: i64,
    name: String,
    payload: String,
}

/// The shop's outbox: its events waiting to be published, and the publisher. The provider's
/// `shop:outbox` tick publishes every second, so an application calls it in a test, after
/// laravel-orders' `Outbox::publish()`, to hear a refund's credit note or `RefundFailed` there
/// and then.
///
/// ```no_run
/// # async fn example() -> laravel::Result<()> {
/// laravel_orders::Outbox::publish().await?;
/// laravel_shop::Outbox::publish().await?;
/// # Ok(()) }
/// ```
pub struct Outbox;

impl Outbox {
    /// Publish every event that's waiting, oldest first, and return how many were. Safe on every
    /// server at once: each row is claimed by one conditional update.
    ///
    /// # Errors
    ///
    /// Fails when the database can't be read or written. A listener's failure is kept on the
    /// row, which is published again after the lease, and doesn't stop the others.
    pub async fn publish() -> laravel::Result<u64> {
        let mut published = 0;
        loop {
            let rows: Vec<Row> = db::table(OUTBOX)
                .select(["id", "name", "payload"])
                .filter(col("published_at").is_null())
                .filter(col("locked_until").is_null() | col("locked_until").le(clock::now()?))
                .order_by("id")
                .limit(100)
                .get()
                .await?;
            if rows.is_empty() {
                return Ok(published);
            }
            let mut claimed_any = false;
            for row in rows {
                if !claim(row.id).await? {
                    continue;
                }
                claimed_any = true;
                match dispatch(&row.name, &row.payload).await {
                    Ok(()) => {
                        db::table(OUTBOX)
                            .filter(col("id").eq(row.id))
                            .update(
                                values! { published_at: clock::now()?, last_error: None::<String> },
                            )
                            .await?;
                        published += 1;
                    }
                    Err(error) => {
                        tracing::warn!(event = row.name, %error, "A shop event's listener failed");
                        db::table(OUTBOX)
                            .filter(col("id").eq(row.id))
                            .update(values! { last_error: error.to_string() })
                            .await?;
                    }
                }
            }
            if !claimed_any {
                return Ok(published);
            }
        }
    }
}

/// Take the row for one lease, unless it's published or another publisher has it.
async fn claim(id: i64) -> laravel::Result<bool> {
    let claimed = db::table(OUTBOX)
        .filter(col("id").eq(id) & col("published_at").is_null())
        .filter(col("locked_until").is_null() | col("locked_until").le(clock::now()?))
        .update(values! { locked_until: clock::later(LEASE)?, attempts: col("attempts") + 1 })
        .await?;
    Ok(claimed > 0)
}

/// Dispatch a row's event by its name.
async fn dispatch(name: &str, payload: &str) -> laravel::Result<()> {
    match name {
        OrderPaidLate::NAME => dispatch_in_organization::<OrderPaidLate>(payload).await,
        RefundSent::NAME => dispatch_in_organization::<RefundSent>(payload).await,
        RefundFailed::NAME => dispatch_in_organization::<RefundFailed>(payload).await,
        other => Err(laravel::Error::msg(format!(
            "the shop's outbox has an event it doesn't know: `{other}`, so a newer version of the package wrote it: deploy that version on every server"
        ))),
    }
}

/// Dispatch the event in `payload` with its organization current. One whose organization is
/// gone has no one to hear it.
async fn dispatch_in_organization<E>(payload: &str) -> laravel::Result<()>
where
    E: ShopEvent + serde::de::DeserializeOwned + Send + Sync + 'static,
{
    let event: E = serde_json::from_str(payload)?;
    let organization = event.organization_id();
    if in_organization(organization, || laravel::event::dispatch(event))
        .await?
        .is_none()
    {
        tracing::warn!(
            organization,
            event = E::NAME,
            "A shop event's organization is gone, so no one heard it"
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use laravel::time::ToSpan;

    use super::*;
    use crate::common::{cluster, usd};

    fn failed(refund_id: i64) -> RefundFailed {
        RefundFailed {
            id: id(),
            order_id: 1,
            organization_id: 0,
            refund_id,
            reason: "expired_or_canceled_card".into(),
        }
    }

    #[tokio::test]
    async fn publishes_each_event_once_on_every_server_at_once() {
        let shop = cluster(2).await;
        shop.on(0, async || {
            for refund_id in 1..=3 {
                record(&failed(refund_id)).await.unwrap();
            }
            record(&OrderPaidLate {
                id: id(),
                order_id: 1,
                organization_id: 0,
                payment_id: 1,
                amount: usd("19.00"),
                refund_id: None,
            })
            .await
            .unwrap();
        })
        .await;
        let published = shop
            .race(4, |_| Box::pin(async { Outbox::publish().await.unwrap() }))
            .await;
        assert_eq!(published.iter().sum::<u64>(), 4);
        shop.on(1, async || assert_eq!(Outbox::publish().await.unwrap(), 0))
            .await;
    }

    #[tokio::test]
    async fn publishes_again_with_the_same_id_after_a_crash_before_the_mark() {
        let shop = cluster(2).await;
        let event = failed(7);
        shop.on(0, async || {
            record(&event).await.unwrap();
            // The publisher claims the only row, then dies before it dispatches or marks it.
            assert!(claim(1).await.unwrap());
        })
        .await;
        shop.on(1, async || {
            let events = laravel::event::fake().only::<RefundFailed>();
            assert_eq!(
                Outbox::publish().await.unwrap(),
                0,
                "the lease is the dead server's"
            );
            crate::testing::travel(1.minute()).await.unwrap();
            assert_eq!(Outbox::publish().await.unwrap(), 1);
            let [delivered] = events.dispatched::<RefundFailed>().try_into().unwrap();
            assert_eq!(*delivered, event);
        })
        .await;
    }
}
