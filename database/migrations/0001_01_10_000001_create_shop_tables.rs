use laravel::db::Transaction;
use laravel_currency::MoneyBlueprint;

pub async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    // One Checkout Session of an order, and what the gateway took on it. `organization_id` is 0
    // without the `organization` feature. `attempt` is unique in its order, so two servers
    // checking out one order open one session; `session_id` is unique, as gateways' ids don't
    // clash (Stripe's `cs_..`, the fake's `cs_fake_..`), so a webhook finds its row by it alone.
    // `total` and `tax` are Stripe's signed amounts, the tax apart, as orders have none;
    // `refunded` and `tax_refunded` only grow, under the row's lock.
    tx.schema()
        .create("shop_payments", |table| {
            table.id();
            table.big_integer("organization_id").default(0);
            table.foreign_id("order_id").references("orders").cascade_on_delete();
            table.string("gateway").length(64);
            table.string("session_id").length(191).nullable();
            table.text("url").nullable();
            table.big_integer("attempt");
            table.string("status").length(32).default("open");
            table.string("payment_id").length(191).nullable();
            table.string("email").nullable();
            table.money("total");
            table.money("tax");
            table.money("refunded");
            table.money("tax_refunded");
            table.timestamp("expires_at");
            table.timestamp("paid_at").nullable();
            table.timestamps();
            table.unique(["organization_id", "order_id", "attempt"]);
            table.unique(["session_id"]);
            table.index(["payment_id"]);
        })
        .await?;

    // A refund sent to the gateway: written in the transaction that records it on the order, then
    // sent after the commit, so `shop:sweep` sends again what the gateway didn't take.
    // `locked_until` is the lease of the server sending it.
    tx.schema()
        .create("shop_refunds", |table| {
            table.id();
            table.big_integer("organization_id").default(0);
            table.foreign_id("order_id").references("orders").cascade_on_delete();
            table
                .foreign_id("shop_payment_id")
                .references("shop_payments")
                .cascade_on_delete();
            table.big_integer("order_refund_id").nullable();
            table.string("kind").length(32);
            table.string("status").length(32).default("pending");
            table.money("amount");
            table.money("tax");
            table.string("gateway_refund_id").length(191).nullable();
            table.big_integer("attempts").default(0);
            table.text("last_error").nullable();
            table.timestamp("locked_until").nullable();
            table.timestamps();
            table.index(["status", "locked_until"]);
            table.index(["gateway_refund_id"]);
        })
        .await?;

    // Each gateway event, stored once under its id, then handled under a lease. No
    // `organization_id`: a webhook comes outside any organization, and its row says which.
    tx.schema()
        .create("shop_webhooks", |table| {
            table.id();
            table.string("gateway").length(64);
            table.string("event_id").length(191);
            table.string("type").length(64);
            table.long_text("payload");
            table.big_integer("attempts").default(0);
            table.timestamp("locked_until").nullable();
            table.timestamp("processed_at").nullable();
            table.text("last_error").nullable();
            table.timestamp("created_at");
            table.unique(["gateway", "event_id"]);
            table.index(["processed_at", "created_at"]);
        })
        .await?;

    // The shop's events, written in the transaction that made the change and published after it
    // under a lease, as laravel-orders' outbox is, so a crash between the commit and the dispatch
    // still delivers them. No `organization_id`: the event names its own.
    tx.schema()
        .create("shop_outbox", |table| {
            table.id();
            table.string("event_id").length(26).unique();
            table.string("name").length(64);
            table.long_text("payload");
            table.big_integer("attempts").default(0);
            table.timestamp("locked_until").nullable();
            table.timestamp("published_at").nullable();
            table.text("last_error").nullable();
            table.timestamp("created_at").nullable();
            table.index(["published_at", "id"]);
        })
        .await
}
