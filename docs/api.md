# laravel-shop reference

The [README](../README.md) is the guide; this is the lookup. Every item here has a doc comment with
an example: `cargo doc --open --all-features --features laravel/database-sqlite`.

- [The prelude](#the-prelude)
- [Setup](#setup)
- [Settings](#settings)
- [Routes](#routes)
- [Checkout](#checkout)
- [Refunds](#refunds)
- [Payments and refunds](#payments-and-refunds)
- [Gateways](#gateways)
- [The fake gateway](#the-fake-gateway)
- [Events](#events)
- [Testing your app](#testing-your-app)
- [Errors](#errors)
- [Tables](#tables)
- [Testing the crate](#testing-the-crate)

## The prelude

`use laravel_shop::prelude::*;` brings `Shop`, `ShopCheckout`, `ShopPayment`, `ShopPaymentStatus`,
`ShopRefund`, `ShopRefundKind`, `ShopRefundStatus`, `ShopServiceProvider`, `ShopConfig`,
`LatePayments`, `PaymentGateway`, `PaymentEvent`, `FakeGateway`, `Error`, the `ShopError` checks,
Laravel's `ToSpan` (`2.hours()`), and laravel-currency's `Currency` and `Money`. The events,
the `Pending*` builders, `CheckoutRequest`, `GatewaySession`, `GatewayTax`, `FakeSession`,
`FakeRefund`, `sign_stripe_webhook` and the re-exported `async_trait` are at the crate's root, and
the test helpers are in `testing`. laravel-orders' and laravel-cart's preludes each have an
`Error` of their own too, so with them all in scope, name it by its crate, as
`laravel_shop::Error`.

## Setup

```rust,ignore
ShopServiceProvider::new()                         // every store crate, the routes, shop:sweep, the boot check
    .cart(CartServiceProvider::new().buyable::<Product>())   // one store crate set up your way
    .inventory(..)                                 // .discount(..), .shipping(..), .orders(..) alike
    .organization(OrganizationServiceProvider::<User>::new())   // `organization`: required with it
    .invoices::<User>(InvoicesServiceProvider::new())   // `invoices`: required with it; the User who buys
    .rewards::<User>("purchase", RewardsServiceProvider)   // `rewards`: required with it; the rule a paid order earns
    .gateway(gateway)                              // a PaymentGateway of your own, or a FakeGateway
```

- The provider registers, then boots, organization, inventory, discount, shipping, cart, orders,
  invoices and rewards, in that order. An app adds none of their providers itself.
- The gateway is the one given, else Stripe when `STRIPE_SECRET` is set, else a `FakeGateway`.
- `shop:sweep` is scheduled every minute, so the app needs the scheduler's cron entry. It handles
  up to 100 webhooks that failed or whose server stopped, sends the refunds the gateway hasn't
  taken, then publishes the shop's events. Each row is leased for 60 seconds, and a failure waits
  30 seconds, doubling up to 32 minutes. It prints "Handled 2 webhooks, sent 1 refunds and
  published 3 events.", and warns when webhooks failed.
- The `shop:outbox` tick publishes the shop's events every second, in the server, each
  `queue:work` worker and each command run with ticks.
- The shop turns on the store crates' features it needs, so an app adds each crate it names
  without features, at the shop's version, and there's one of each:

  | Crate | Line | For |
  | --- | --- | --- |
  | laravel-currency 0.1.1 | `laravel-currency = "0.1"` | `Money` |
  | laravel-cart 0.1.0 | `laravel-cart = "0.1"` | `Cart` |
  | laravel-orders 0.1.0 | `laravel-orders = "0.1"` | `Order` |
  | laravel-inventory, laravel-discount, laravel-shipping-calculator 0.1.0 | `"0.1"` | their providers |
  | laravel-organization 0.2.2 | `laravel-organization = "0.2"` | `organization` |
  | laravel-invoices 0.1.2 | `laravel-invoices = { version = "0.1.2", default-features = false }` | `invoices`; keep its default `pdf` for PDFs |
  | laravel-rewards 0.1.0 | `laravel-rewards = "0.1"` | `rewards` |

Booting fails with `Config`, naming the setting:

| When | Message |
| --- | --- |
| `organization` without `.organization(..)` | "ShopServiceProvider has the `organization` feature but no organization provider: give it .organization(OrganizationServiceProvider::<User>::new())" |
| `invoices` without `.invoices(..)` | "ShopServiceProvider has the `invoices` feature but no invoices provider: give it .invoices::<User>(InvoicesServiceProvider::new())" |
| `invoices` without `organization` or a seller | "INVOICES_SELLER_NAME isn't set, so no paid order could be invoiced: set it and the other INVOICES_SELLER_* settings to the shop's details" |
| `rewards` without `.rewards(..)` | "ShopServiceProvider has the `rewards` feature but no rewards provider: give it .rewards::<User>(..)" |
| The fake gateway in production | "STRIPE_SECRET isn't set, so the shop would take payments with the fake gateway in production: set STRIPE_SECRET, or give ShopServiceProvider a gateway" |
| Stripe without a webhook secret | "SHOP_STRIPE_WEBHOOK_SECRET isn't set, so no payment would be confirmed: give the signing secret, whsec_.., of the /shop/stripe/webhook endpoint in Stripe's dashboard" |
| A setting out of range | the setting's, below |

## Settings

| Variable | Default | What it sets | Out of range |
| --- | --- | --- | --- |
| `STRIPE_SECRET` | none: the fake | Stripe's secret or restricted key | |
| `SHOP_STRIPE_WEBHOOK_SECRET` | none | The webhook endpoint's signing secret, `whsec_..`; required with Stripe | Boot fails, as above |
| `STRIPE_WEBHOOK_TOLERANCE` | `300` | How old, in seconds, a signed event can be: 1 to 3,600 | Boot fails: "STRIPE_WEBHOOK_TOLERANCE is 0: give 1 to 3,600 seconds, such as 300" |
| `STRIPE_API_BASE` | `https://api.stripe.com` | Where Stripe's API is, for a proxy or stripe-mock | |
| `STRIPE_PREFIX` | none | A name for this app on a Stripe account it shares: it prefixes idempotency keys and tags metadata, and the webhook takes only its own events. Each app sharing an account needs one | |
| `SHOP_SUCCESS_URL` | `/` | Where a paid customer lands, with `?order={id}` | Boot fails: "SHOP_SUCCESS_URL is \"orders\": give a path such as /orders/thanks, or an http(s) URL such as https://example.com/orders/thanks" |
| `SHOP_CANCEL_URL` | `/` | Where a customer who left Stripe lands, with `?order={id}` | As `SHOP_SUCCESS_URL` |
| `SHOP_LATE_PAYMENTS` | `refund` | `refund` or `keep` a payment that came after its order closed. A second payment of an order already paid is refunded either way | Boot fails: "\"later\" isn't a choice: give refund or keep" |

```rust,ignore
Application::configure().with_config(|config, _env| {     // src/app.rs, over the variables
    let shop = config.section_mut::<ShopConfig>();
    shop.success_url = "/orders/thanks".into();
    shop.late_payments = LatePayments::Keep;               // Refund, Keep
    shop.webhook_tolerance = 2.minutes().into();           // ExactDuration
})
```

`ShopConfig`'s `Debug` hides both secrets.

## Routes

| Route | What it does |
| --- | --- |
| `POST /shop/stripe/webhook` | Stripe's events, outside the `web` group (`stripe`) |
| `GET /shop/checkout/success?session_id={CHECKOUT_SESSION_ID}` | Settles the session from Stripe, then redirects to `SHOP_SUCCESS_URL` |
| `GET /shop/checkout/cancel?order={id}` | Redirects to `SHOP_CANCEL_URL`, leaving the order pending |
| `GET /shop/fake-checkout/{session}` | The fake's checkout page, outside production with the shop's own fake |
| `POST /shop/fake-checkout/{session}/pay` | Pays the session, then redirects to its success URL |
| `POST /shop/fake-checkout/{session}/cancel` | Redirects to its cancel URL, leaving the session open |

- Stripe fills in `{CHECKOUT_SESSION_ID}` only in a success URL, so the cancel URL names the order.
- A redirect adds `?order={id}`, or `&order={id}` when the URL has a query already, before any
  `#fragment`. The id proves nothing: show the order only to its customer.
- The success page asks the gateway about an open session 5 times a minute at most, per session
  on each server, and not at all once it's settled.
- The webhook answers `200 {"received": true, "result": ..}` once the event is stored, `400` to a
  bad signature, and `500` when it can't store the event, so Stripe sends it again.

## Checkout

```rust,ignore
Shop::checkout(&cart).await -> ShopCheckout            // place the order, open its session
    .email("ada@example.com")                          // the customer's, on the session and the order
Shop::resume(&order).await -> ShopCheckout             // the open session, or a new one after it expired
Shop::cancel(&mut order).await -> Order                // close the session, then cancel the order
    .because("Changed my mind")                        // the order's history
```

| `ShopCheckout` | |
| --- | --- |
| `order: Order` | The placed order |
| `payment: ShopPayment` | Its session |
| `url: String` | Where to send the customer. As a response, it's a `303 See Other` to it. |

- `checkout` places the order with laravel-orders, then opens one session for it. A cart already
  checked out gives the same order and session. So does a signed-in customer's empty cart, as a
  second tab's is, while their latest checkout's order is still to pay; a guest's is `Empty`.
- `resume` opens the first session of an order placed with laravel-orders' `Order::place`. It
  refuses a paid order with `Invalid`, one cancelled or past its time to pay with laravel-orders'
  `Cancelled`, and fails with `Gateway` when the session can't be opened.
- With organizations, `resume`, `cancel` and `refund` refuse another organization's order with
  laravel-orders' `NotFound`, and any order with none current with its `NoShop`.
- `cancel` refuses with `SessionPaid` an order whose session was paid while it was being closed.

## Refunds

```rust,ignore
Shop::refund(&mut order).await -> ShopRefund
    .line(line, quantity)                              // its price and tax; again for more lines
    .amount(Money)                                     // or an amount, tax included
    .all()                                             // or all that's left
    .restock()                                         // the lines' units back in stock
    .because("Arrived damaged")                        // the order's history
```

- The refund and its share of the tax are recorded on the order, with laravel-orders' `refund`,
  in one transaction with its `ShopRefund`. It's sent to the gateway after the commit, with the
  refund's idempotency key.
- The payment's row lock keeps the refunds under what was paid. One over is laravel-orders'
  `RefundTooLarge { refundable }`, tax included, and `.all()` with nothing left is laravel-orders'
  `Invalid`.
- One the gateway can't take now stays `Pending`, and `shop:sweep` sends it again. One it refuses
  for good, or whose money doesn't reach the customer, is `Failed`, and `RefundFailed` fires
  once. A `Failed` refund no longer counts: its amount comes off the payment's `refunded` and the
  order's, so the order can be refunded again for it.
- `.line(..)` needs the order's lines: `Order::find_by_number` and `Order::find_for` load them,
  `fresh()` and `find_or_fail` don't.

## Payments and refunds

```rust,ignore
ShopPayment::for_order(&order).await -> Option<ShopPayment>   // the paid session, else the latest; the current organization's
payment.refundable() -> Result<Money, laravel_currency::Error>   // what's left to refund, tax included
```

| `ShopPayment` | |
| --- | --- |
| `id`, `organization_id`, `order_id` | |
| `gateway: String` | `"stripe"`, `"fake"`, or a gateway's own `name()` |
| `session_id`, `url: Option<String>` | The gateway's session |
| `attempt: i64` | 1 for the order's first session, 2 after it expired and was resumed, .. |
| `status: ShopPaymentStatus` | `Open`, `Paid`, `Expired`, or `Late`: paid after the order closed |
| `payment_id: Option<String>` | The gateway's payment, such as Stripe's `pi_..` |
| `email: Option<String>` | |
| `total`, `tax: Money` | What the gateway took, and its tax |
| `refunded`, `tax_refunded: Money` | What went back, and its tax, without the `Failed` refunds |
| `expires_at`, `paid_at`, `created_at`, `updated_at` | |

| `ShopRefund` | |
| --- | --- |
| `id`, `organization_id`, `order_id`, `shop_payment_id` | |
| `order_refund_id: Option<i64>` | laravel-orders' refund, once recorded |
| `kind: ShopRefundKind` | `Refund` (`Shop::refund`), `Late` (a late payment refunded) or `Dashboard` (made in the gateway's dashboard) |
| `status: ShopRefundStatus` | `Pending` (not yet taken by the gateway), `Refunded`, or `Failed` (refused, or its money didn't go): it no longer counts |
| `amount`, `tax: Money` | |
| `gateway_refund_id: Option<String>` | Such as Stripe's `re_..` |
| `attempts: i64`, `last_error: Option<String>` | The tries at sending it |
| `created_at`, `updated_at` | |

## Gateways

```rust,ignore
#[laravel_shop::async_trait]
impl PaymentGateway for MyGateway {
    fn name(&self) -> &str;                                                        // the shop_payments.gateway
    async fn create_checkout(&self, request: &CheckoutRequest) -> Result<GatewaySession>;
    async fn retrieve_checkout(&self, session_id: &str) -> Result<Option<PaymentEvent>>;   // None while open
    async fn expire_checkout(&self, session_id: &str) -> Result<()>;               // Error::SessionPaid if paid
    async fn refund(&self, payment: &ShopPayment, amount: &Money, idempotency_key: &str) -> Result<String>;
    async fn taxes(&self, session_id: &str) -> Result<Vec<GatewayTax>>;            // default: none
}
```

- Each call is sent with an idempotency key, so a call made again gives the same session or
  refund.
- `expire_checkout` on a session that's expired, or that the gateway doesn't have, succeeds.
- A gateway's failure is `Error::Gateway`, and nothing changes. A refund refused with
  `retryable: false` is `Failed`, with `RefundFailed`; one that's `retryable` is sent again by
  `shop:sweep`. Stripe's `400` and `402` aren't retryable; its `429`, `401`, `403` and `5xx` are.
- A gateway of your own reports its events with `PaymentEvent` from its own webhook route.

| `CheckoutRequest` | |
| --- | --- |
| `order: Order`, `lines: Vec<OrderLine>` | What the session charges for |
| `attempt: i64` | The order's session number, for the metadata |
| `success_url`, `cancel_url: String` | Stripe fills `{CHECKOUT_SESSION_ID}` in the first |
| `idempotency_key: String` | One for each order and attempt |
| `expires_at: Timestamp` | When the order's time to pay runs out |
| `email: Option<String>` | |

`GatewaySession` is the session's `id` and `url`. `GatewayTax::new(name, percent, amount)` is a
tax a paid session charged, such as `("VAT", "20", ..)`. Invoices name the taxes when they add up
to the payment's tax, and show one `Tax` at the rate it comes to otherwise.

| `PaymentEvent` | |
| --- | --- |
| `Paid { session_id, payment_id, order_id, attempt, total, tax }` | A session was paid: the gateway's signed amounts |
| `Expired { session_id, order_id, attempt }` | A session closed unpaid |
| `Refunded { payment_id, refunded }` | A payment's refunds now come to `refunded`, from any source |
| `RefundFailed { refund_id }` | The gateway couldn't send a refund's money |

Stripe's events are `checkout.session.completed` and `checkout.session.async_payment_succeeded`
(`Paid`), `checkout.session.expired` (`Expired`), `charge.refunded` (`Refunded`) and
`refund.failed` (`RefundFailed`). An event of a session without the shop's `shop_order_id`
metadata, of a connected account, or tagged with another `STRIPE_PREFIX` is acknowledged and
ignored.

## The fake gateway

```rust,ignore
let fake = FakeGateway::new();                  // Clone: every clone shares what it holds
fake.pay(session_id).await -> Result<()>        // the checkout.session.completed webhook, with a new event id
fake.sessions() -> Vec<FakeSession>             // one for each idempotency key
fake.refunds() -> Vec<FakeRefund>               // one for each idempotency key
fake.expired() -> Vec<String>                   // the sessions closed
fake.fail(true)                                 // every call fails with Error::Gateway until fail(false)
fake.refuse_refunds("The charge was disputed")  // each refund refused for good: Failed, with RefundFailed
fake.throttle_refunds()                         // each refund's first try fails, as a rate limit: shop:sweep sends it
fake.allow_refunds()                            // refunds go through again
fake.tax(session_id, vec![GatewayTax])          // the taxes `taxes` names for a session
```

- It charges no tax, and its sessions' URLs are its own checkout page: the order's number, lines,
  shipping and total.
- It keeps them in memory, so it forgets them when the server restarts.
- `pay` refuses with `Gateway` a session it doesn't have or that's expired. It also fails with
  the webhook's error, which `shop:sweep` tries again.
- `FakeSession` has `id`, `url`, `order_id`, `number`, `attempt`, `total`, `lines`, `shipping`,
  `idempotency_key`, `expires_at`, `success_url`, `cancel_url` and `email`.
- `FakeRefund` has `id`, `shop_payment_id`, `amount` and `idempotency_key`.

## Events

Each is a Laravel event, written to the `shop_outbox` in the change's transaction and published
by the `shop:outbox` tick or `shop:sweep`. Delivery is at least once: a crash between dispatching
and marking it published delivers it again, with the same `id`, a ULID, to give to
laravel-orders' `Inbox::once`. laravel-orders' events come as they do without the shop, through
its own outbox and `orders:outbox` tick: `OrderPlaced`, `OrderPaid`, `OrderRefunded`,
`OrderCancelled` and the rest. The shop's invoices and points follow those.

- `event.order().await` is the event's order, with its lines, read in its organization.
- With organizations, a listener runs as the event's organization.

| Event | Fields | When |
| --- | --- | --- |
| `OrderPaidLate` | `id`, `order_id`, `organization_id`, `payment_id` (the `ShopPayment`), `amount`, `refund_id: Option<i64>` (the `ShopRefund`, with `SHOP_LATE_PAYMENTS=refund`, or when the order was paid already) | A session was paid after its order expired, was cancelled or was paid by another |
| `RefundFailed` | `id`, `order_id`, `organization_id`, `refund_id` (the `ShopRefund`), `reason` | The gateway refused a refund for good, or couldn't send its money. With invoices, one after its credit note gets a paid re-billing invoice |

## Testing your app

```rust,ignore
payment.assert_paid()                            // panics unless Paid
payment.assert_refunded(Money)                   // panics unless `refunded` is it
app.stripe_webhook(StripeEvent::paid(&checkout)).await   // signed with SHOP_STRIPE_WEBHOOK_SECRET (testing::SendsStripeWebhooks)
StripeEvent::paid(&order)                        // its latest checkout, for an HTTP test
StripeEvent::expired(&checkout)
StripeEvent::refunded(&checkout, Money)          // charge.refunded, its refunds coming to it
StripeEvent::refund_failed(&refund)
    .tax(Money)                                  // the tax Stripe charged, on `paid`
event.body().await -> String                     // the JSON, read in the app
event.signature(secret, timestamp).await -> String   // its Stripe-Signature header
laravel_shop::testing::travel(1.hour()).await?   // the shop's leases and retries an hour on
laravel_orders::Outbox::publish().await?         // OrderPaid and the rest: invoices and points
laravel_shop::Outbox::publish().await?           // OrderPaidLate, RefundFailed and credit notes
sign_stripe_webhook(body, secret, timestamp) -> String   // a Stripe-Signature, for a recorded event
```

- `StripeEvent` and `SendsStripeWebhooks` need the `stripe` feature. `stripe_webhook` panics
  when `SHOP_STRIPE_WEBHOOK_SECRET` isn't set.
- A test with its own gateway names its app's factory, `#[laravel::test(app = factory)]`, so it
  runs inside that app; `app.resolve::<FakeGateway>()` gives back its fake.
- `travel` moves back the times the shop wrote by the database's clock, which `app.travel`
  doesn't move. laravel-orders' and the checkout's expiry stay.
- A debug build's tests that check out through the store crates need
  `[env] RUST_MIN_STACK = "4194304"` in the app's `.cargo/config.toml`.

## Errors

`laravel_shop::Error`, inside the `laravel::Error` the calls return. `Display` is for the
developer and says what to do; `message()` is for the customer; `code()` is the JSON `error`.
`Error::from_laravel(&error)` gets it back, for its fields.

| Error | Check | Status | Code | Customer message |
| --- | --- | --- | --- | --- |
| `Config { setting, message }` | `is_shop_misconfigured` | 500 | `shop_misconfigured` | Payments aren't set up yet. |
| `Gateway { message, retryable }` | `is_gateway_failed` | 502 | `gateway_failed` | We couldn't reach the payment provider. Please try again. |
| `InvalidSignature(reason)` | `is_signature_rejected` | 400 | `invalid_signature` | That request isn't from Stripe. |
| `SessionPaid` | `is_session_paid` | 409 | `session_paid` | This order has just been paid. |
| `Invalid { reason, message }` | `is_shop_invalid` | 422 | `invalid` | the reason |
| `Money(laravel_currency::Error)` | `is_shop_money_rejected` | 422 | `money_rejected` | laravel-currency's |

- The checks are `ShopError`'s, in the prelude. None shares a name with a store crate's, so they
  can all be in scope at once.
- The store crates' errors, such as laravel-orders' `RefundTooLarge`, pass through as theirs.
- Returned from a handler, a 4xx to a request that expects JSON is
  `{"message": .., "error": .., ..fields}`, even with `APP_DEBUG` off. Its developer message is
  logged at `debug`. `Invalid`'s `reason` is the `message`, and `Money` has no fields. A 500 is
  left to the framework, as any server error is.

## Tables

`laravel migrate` makes them, beside the store crates' own. Money is laravel-currency's `money`:
an `_amount` big integer and a `_currency` string(8). `organization_id` is a big integer
defaulting to 0, and laravel-organization's guard scopes it.

| Table | Columns | Unique |
| --- | --- | --- |
| `shop_payments` | `organization_id`, `order_id` cascading, `gateway` string(64), `session_id` string(191) nullable, `url` text nullable, `attempt`, `status` string(32), `payment_id` string(191) nullable, `email` nullable, `total`, `tax`, `refunded`, `tax_refunded` money, `expires_at`, `paid_at`, timestamps | `(organization_id, order_id, attempt)`, `session_id`; indexed `payment_id` |
| `shop_refunds` | `organization_id`, `order_id`, `shop_payment_id` cascading, `order_refund_id` nullable, `kind`, `status` string(32), `amount`, `tax` money, `gateway_refund_id` string(191) nullable, `attempts`, `last_error`, `locked_until`, timestamps | indexed `(status, locked_until)`, `gateway_refund_id` |
| `shop_webhooks` | `gateway` string(64), `event_id` string(191), `type` string(64), `payload` long text, `attempts`, `locked_until`, `processed_at`, `last_error`, `created_at`; no `organization_id`, as a webhook comes outside any | `(gateway, event_id)`; indexed `(processed_at, created_at)` |
| `shop_outbox` | `event_id` string(26), `name` string(64), `payload` long text, `attempts`, `locked_until`, `published_at`, `last_error`, `created_at`; no `organization_id`, as the event carries its own | `event_id`; indexed `(published_at, id)` |

With `invoices`, laravel-invoices names each document's source, by the `ShopRefund`'s id for a
refund's. Each is made once.

| Source | Document |
| --- | --- |
| `("shop_orders", order_id)` | The paid order's invoice, made out to its customer |
| `("shop_refunds", id)` | A refund's credit note, once its money has gone |
| `("shop_refunds_2", id)`, .. | A refund's second credit note and on, when no one document can hold all of it |
| `("shop_refunds_failed", id)` | The paid re-billing invoice of a refund that failed after its credit note |

A refund made without the shop, with laravel-orders' `order.refund(..)`, gets no credit note. With
organizations, each organization is the seller of its orders, `.seller(&organization)`, with
numbers of its own.

## Testing the crate

Each test makes a database of its own. laravel-rust-database 0.3.0 builds only with a driver, so
every command names one.

```sh
# SQLite, as CI's check job runs it
cargo test --features laravel/database-sqlite
cargo test --all-features --features laravel/database-sqlite

# PostgreSQL 16
docker run -d --rm --name shop-pg -e POSTGRES_PASSWORD=password -e POSTGRES_DB=shop -p 5432:5432 postgres:16
TEST_DATABASE_URL=postgres://postgres:password@127.0.0.1:5432/shop \
  cargo test --all-features --features laravel/database-postgres --lib --tests

# MySQL 8.4
docker run -d --rm --name shop-mysql -e MYSQL_ROOT_PASSWORD=password -e MYSQL_DATABASE=shop -p 3306:3306 mysql:8.4
TEST_DATABASE_URL=mysql://root:password@127.0.0.1:3306/shop \
  cargo test --all-features --features laravel/database-mysql --lib --tests
```

CI runs fmt, clippy with `-D warnings` three ways, the tests and the docs on SQLite, and the tests
on PostgreSQL 16 and MySQL 8.4, on every push. `tests/shop.rs` takes the whole journey, from a
cart to a refund's credit note, and `tests/distributed.rs` takes it on three servers, with
Stripe's webhooks duplicated and out of order.
