# laravel-shop

An online shop for [Laravel Rust](https://github.com/laravel/rust-framework) apps. One provider
registers the store crates: laravel-inventory, laravel-discount, laravel-shipping-calculator,
laravel-cart and laravel-orders. A cart checks out through Stripe Checkout with Stripe Tax, and
its signed webhook marks the order paid once, on any number of servers. Refunds go back through
Stripe and are recorded on the order.

## At a glance

```toml
laravel-shop = "0.1"   # features: stripe (default), invoices, rewards, organization
```

```rust,no_run
# use laravel::Application;
# use laravel_cart::Cart;
# use laravel_shop::prelude::*;
# async fn example(mut order: laravel_orders::Order, line: i64) -> laravel::Result<()> {
# Application::configure().with_providers(|providers| {
providers.add(ShopServiceProvider::new());            // src/app.rs, in place of the store crates' own
# });
// .env: STRIPE_SECRET=sk_..  STRIPE_WEBHOOK_SECRET=whsec_..  SHOP_SUCCESS_URL=/orders/thanks

// A handler: places the order, opens a Stripe Checkout Session with Stripe Tax, and 303s to it
async fn checkout() -> laravel::Result<ShopCheckout> { Shop::checkout(&Cart::current().await?).await }

let checkout = Shop::resume(&order).await?;                    // "continue to payment"
Shop::cancel(&mut order).because("Changed my mind").await?;    // unpaid: closes the session first
// Stripe posts to /shop/stripe/webhook, which marks the order paid once, with Stripe's tax

Shop::refund(&mut order).line(line, 1).restock().because("Arrived damaged").await?;  // or .amount(m), .all()
let payment = ShopPayment::for_order(&order).await?;          // what Stripe took: total, tax, refunded
// OrderPaidLate and RefundFailed, beside laravel-orders' OrderPaid, OrderRefunded, ..
# Ok(()) }
```

Every type, method, error, setting and table is in the [reference](docs/api.md).

## Contents

- [Install](#install)
- [Check out](#check-out)
- [The webhook](#the-webhook)
- [Refund](#refund)
- [Late payments](#late-payments)
- [When a call is refused](#when-a-call-is-refused)
- [What your app checks](#what-your-app-checks)
- [Test your app](#test-your-app)
- [Organizations](#organizations)
- [Invoices and rewards](#invoices-and-rewards)
- [What the owner decided](#what-the-owner-decided)
- [Limits](#limits)
- [Testing the crate](#testing-the-crate)

## Install

```rust,no_run
# use laravel::Application;
# use laravel_shop::prelude::*;
// src/app.rs
Application::configure().with_providers(|providers| {
    providers.add(ShopServiceProvider::new());
});
```

```sh
STRIPE_SECRET=sk_test_..           # or a restricted rk_..; unset, the shop uses the fake gateway
STRIPE_WEBHOOK_SECRET=whsec_..     # the signing secret of the /shop/stripe/webhook endpoint
SHOP_SUCCESS_URL=/orders/thanks    # where a paid customer lands, with ?order={id}
SHOP_CANCEL_URL=/checkout          # where a customer who left Stripe lands, with ?order={id}
```

Then run `laravel migrate`. The shop keeps `shop_payments`, `shop_refunds`, `shop_webhooks` and
`shop_outbox`, beside the store crates' own tables.

- `ShopServiceProvider` registers each store crate in turn: organization, inventory, discount,
  shipping, cart, orders, invoices, rewards. Don't add their providers yourself.
- To set one up, hand its provider over: `.cart(CartServiceProvider::new().buyable::<Product>())`.
- In Stripe's dashboard, add a webhook endpoint at `https://your.app/shop/stripe/webhook` with
  these events:
  - `checkout.session.completed`
  - `checkout.session.async_payment_succeeded`
  - `checkout.session.expired`
  - `charge.refunded`
  - `refund.failed`
- `shop:sweep` runs every minute on the scheduler, on every server at once. It retries what
  failed.
- Booting fails, naming the setting to fix:
  - when a return URL isn't a path or an http(s) URL, or has a backslash, a space or a control
    character;
  - when the tolerance isn't 1 to 3,600 seconds;
  - with the fake gateway in production.

## Check out

```rust,no_run
use laravel_cart::Cart;
use laravel_shop::prelude::*;

async fn checkout() -> laravel::Result<ShopCheckout> {
    Shop::checkout(&Cart::current().await?).email("ada@example.com").await
}
```

- The order is placed through laravel-orders, in the cart's transaction. The cart's holds, codes
  and shipping move to the order, and the cart closes.
- The cart is checked out once, even from a double click, two tabs or two servers: every caller
  gets the same order and the same Stripe session.
- The session has a line for each order line, plus the shipping. Stripe Tax adds tax on top
  (`tax_behavior=exclusive`).
- The session closes when the order's time to pay runs out.
- `ShopCheckout` is the order, its `ShopPayment` and the `url`. A handler returns it as a
  `303 See Other` to Stripe.
- A customer back from Stripe's cancel link finds the order still pending.
  - `Shop::resume(&order)` gives the same URL, or a new session after the first one expired.
  - `Shop::cancel(&mut order)` closes the session, then cancels the order.
- `Shop::resume(&order)` also opens the first session of an order placed with laravel-orders'
  `Order::place`, such as one with a billing address, which a cart can't give.

## The webhook

```sh
# Forwards your test account's events to the app, and prints the whsec_.. to use locally
stripe listen --forward-to localhost:8000/shop/stripe/webhook \
  --events checkout.session.completed,checkout.session.async_payment_succeeded,checkout.session.expired,charge.refunded,refund.failed
```

Stripe posts to `POST /shop/stripe/webhook`. There's nothing to write: the route is outside the
`web` group, so it has no CSRF check and no session. In development, give the secret the Stripe
CLI prints as `STRIPE_WEBHOOK_SECRET`. An empty one counts as unset, and every event is refused
with a `500` until it's set.

- An event whose `Stripe-Signature` is missing, bad or older than `STRIPE_WEBHOOK_TOLERANCE` is
  refused with `400` before anything is read.
- Amounts come from the signed event, never from a request.
- Each event is stored once by its id and handled under a lease. A retry from Stripe, or the same
  event on a second server, changes nothing.
- An event that can't be handled yet is kept, and `shop:sweep` tries it again with backoff, up to
  every 32 minutes, until it's handled.
  - Each app on a shared Stripe account needs its own `STRIPE_PREFIX`. Without one, their
    idempotency keys collide, and each gets the other's events, which it tries forever.
  - Stripe gets `200 {"received": true, ..}` once the event is stored, and a `500` if it can't
    be stored, so that Stripe sends it again.
- Events of another app on the same Stripe account (by `STRIPE_PREFIX`), of a connected account,
  or of a session the shop didn't open are acknowledged and ignored.
- `GET /shop/checkout/success` reads the session from Stripe and settles it as the webhook
  would, so a customer sees the order paid before the webhook comes. Anyone can load it, so it
  asks Stripe about an open session 5 times a minute at most, on each server.

## Refund

```rust,no_run
use laravel_shop::prelude::*;

# async fn example(mut order: laravel_orders::Order, line: i64) -> laravel::Result<()> {
Shop::refund(&mut order).line(line, 1).restock().because("Arrived damaged").await?;
Shop::refund(&mut order).amount(Money::of("5.00", "USD")?).await?;   // tax included
Shop::refund(&mut order).all().await?;                                // all that's left
# Ok(()) }
```

- The refund goes back through the order's gateway and is recorded on the order with
  laravel-orders' `refund`. Each refund carries its share of the tax, and the last one carries
  the rest, so the refunds add up to what was paid.
- A refund never goes over what was paid, even when two run at once on two servers. One over is
  laravel-orders' `RefundTooLarge`, with what's left, tax included. `.all()` with nothing left is
  laravel-orders' `Invalid`.
- When the gateway can't be reached, the refund is recorded as `Pending`, and `shop:sweep`
  sends it again, as it does after a rate limit, a wrong key or a `5xx`.
- When Stripe refuses a refund for good (a `400` or `402`, as for a disputed charge), or the money
  doesn't reach the customer, the refund is `Failed` and `RefundFailed` fires, once.
- A refund made in Stripe's dashboard is recorded on the order too, as a `Dashboard` refund.

## Late payments

```sh
SHOP_LATE_PAYMENTS=refund   # the default; or keep
```

A payment can come after its order expired or was cancelled: the customer paid in a tab left
open, or the webhook was slow. The order stays as it is, the `ShopPayment` is `Late`, and
`OrderPaidLate` fires.

- With `refund`, the payment goes back in full through the gateway, once.
- With `keep`, the app decides: ship the order another way, or refund it in Stripe's dashboard,
  which the shop then records.
- A second payment of an order another payment paid, from a session left open in another tab,
  goes back in full either way: `keep` never keeps a double charge. `OrderPaidLate` fires for it
  too.
- `OrderPaidLate` and `RefundFailed` go through the shop's outbox: written with the change, then
  dispatched by the `shop:outbox` tick, every second on every server, or by `shop:sweep`. A crash
  can deliver one twice with the same `id`, so a listener that mustn't run twice gives it to
  laravel-orders' `Inbox::once`.

```rust,no_run
use laravel::event::{Event, listener};
use laravel_shop::OrderPaidLate;

#[listener]
async fn tell_support(event: Event<OrderPaidLate>) -> laravel::Result<()> {
    if event.refund_id.is_none() {
        tracing::warn!(order = event.order_id, "kept a late payment of {}", event.amount);
    }
    Ok(())
}
```

## When a call is refused

```rust,no_run
use laravel_shop::prelude::*;

# async fn example(mut order: laravel_orders::Order) -> laravel::Result<()> {
match Shop::cancel(&mut order).await {
    Err(error) if error.is_session_paid() => { /* the webhook marks it paid: refund it instead */ }
    result => { result?; }
}
# Ok(()) }
```

- A refusal is a `laravel::Error` that carries the shop's `Error`. Its `ShopError` checks are in
  the prelude: `is_gateway_failed`, `is_session_paid`, `is_shop_invalid` and the rest. None of
  them shares a name with a store crate's check.
- `Error::from_laravel(&error)` gives the `Error`, for its fields.
- The store crates' errors, such as laravel-orders' `RefundTooLarge`, pass through as theirs.
- Returned from a handler, a refusal answers with one of these:
  - `400`: not from Stripe;
  - `409`: paid while it was being closed;
  - `422`: an argument;
  - `502`: the gateway;
  - `500`: a setting.
- A JSON request gets the customer's message, the code and the fields. The developer's message,
  which says what to do, is logged at `debug`.

```json
{"message": "That request isn't from Stripe.", "error": "invalid_signature"}
```

## What your app checks

The shop trusts Stripe's signed events, never what a browser sends, and leaves who may do what to
the app.

- `?order={id}` on the return pages is the order's id, in sequence, so anyone can type another.
  Show the order only to its customer.
- `Shop::checkout`, `Shop::resume`, `Shop::cancel` and `Shop::refund` do what they're asked.
  Call them from a handler that checked the order is the signed-in customer's, or that the user
  may refund it.
- Throttle the handler that checks out: each checkout holds the cart's stock and opens a Stripe
  session.

## Test your app

```rust,no_run
# use laravel::Application;
# use laravel_shop::prelude::*;
# async fn example(cart: laravel_cart::Cart) -> laravel::Result<()> {
let fake = FakeGateway::new();
# Application::configure().with_providers(|providers| {
providers.add(ShopServiceProvider::new().gateway(fake.clone()));   // the test's app
# });

let checkout = Shop::checkout(&cart).await?;
fake.pay(checkout.payment.session_id.as_deref().unwrap()).await?;   // the webhook a payment sends
ShopPayment::for_order(&checkout.order).await?.unwrap().assert_paid();
assert!(fake.refunds().is_empty());
# Ok(()) }
```

- `FakeGateway` keeps what it was asked in memory: `sessions()`, `refunds()` and `expired()`.
  `fail(true)` makes every call fail, as an outage would.
- Outside production, without `STRIPE_SECRET`, the shop uses a fake of its own. Its checkout page
  is at `/shop/fake-checkout/{session}`, with buttons that pay or go back.
- `app.stripe_webhook(StripeEvent::paid(&checkout))` sends a Stripe event signed with
  `STRIPE_WEBHOOK_SECRET`, as Stripe signs it (`testing::SendsStripeWebhooks`). To replay a
  recorded event, use `sign_stripe_webhook(body, secret, timestamp)`.
- No test needs a Stripe key or the network.

## Organizations

```rust,no_run
# #[cfg(feature = "organization")]
# mod example {
use laravel_organization::OrganizationServiceProvider;
use laravel_shop::prelude::*;
# use laravel::model::model;
# #[model] #[derive(laravel::auth::Authenticatable)] pub struct User { pub id: i64, pub email: String, #[serde(skip)] pub password: laravel::hash::PasswordHash, #[serde(skip)] pub remember_token: Option<laravel::auth::RememberToken> }
# impl laravel_organization::HasOrganizations for User {}

# fn example() {
let shop = ShopServiceProvider::new().organization(OrganizationServiceProvider::<User>::new());
# }
# }
```

- With the `organization` feature, each organization is a shop of its own. The store crates
  scope by it, and so do `shop_payments` and `shop_refunds`, through laravel-organization's
  guard.
- A webhook has no current organization: it finds its payment by the session, then acts as that
  payment's organization.
- Booting fails without `.organization(..)`.

## Invoices and rewards

```rust,no_run
# #[cfg(feature = "rewards")]
# mod example {
use laravel_rewards::{HasPoints, RewardsServiceProvider, Rule};
use laravel_shop::ShopServiceProvider;
# #[laravel::model::model] pub struct User { pub id: u64, pub email: String }
# impl HasPoints for User {}

# fn example() {
let rewards = RewardsServiceProvider::new().rule(Rule::new("purchase").points(10));
let shop = ShopServiceProvider::new().rewards::<User>("purchase", rewards);
# }
# }
```

- `invoices`: a paid order gets one laravel-invoices invoice of its lines, its shipping and
  Stripe's tax, and each refund gets one credit note. Hand the provider over with
  `.invoices(InvoicesServiceProvider::new())`.
- `rewards`: a paid order earns the rule for its customer, and each refund takes its share back.
  Booting fails without `.rewards::<User>(..)`.
- With both features on, don't also turn on laravel-rewards' own `invoices` earning, or an order
  earns twice.

## What the owner decided

1. **Tax** is kept by the shop. Stripe Tax adds it on top of the order's total, and
   `shop_payments` records what Stripe took and its tax. The order records the total before
   tax.
   - Tax on the order itself is proposed for laravel-orders 0.2.
2. **A late payment** is refunded automatically, or kept with `SHOP_LATE_PAYMENTS=keep`. Either
   way `OrderPaidLate` fires, and a second payment of an order already paid is refunded.
   Reopening a cancelled order for it is proposed for laravel-orders 0.2.
3. **The cancel page** leaves the order pending, so the customer can `Shop::resume` it.
   `Shop::cancel` closes the session, then cancels the order.
4. **Invoices** keep Stripe's tax as it is, through laravel-invoices 0.1.2's fixed-tax lines, so
   an invoice comes to what Stripe charged, to the cent.

## Limits

- **One gateway at a time**: Stripe, the fake, or your own `PaymentGateway`.
- **No tax codes per product**: Stripe Tax uses the account's preset tax code for every line.
- **No store pages or admin UI**: the shop's return pages only redirect.
- **No cancelling and refunding in one call**: `Shop::cancel` refuses a paid order and says to
  refund it.
- **A cancelled checkout doesn't refill the cart**: the cart closed at checkout, so the
  customer resumes the order instead.
- **The order's `total` and `refunded` are before tax**: read what the customer paid from
  `ShopPayment`.
- **A refund made with laravel-orders' `order.refund(..)` skips the shop**: it's recorded on the
  order but never sent to the gateway, so the customer gets nothing back. Refund with
  `Shop::refund`.
- **A refund sent again more than 24 hours after its first try** has outlived Stripe's
  idempotency key. If the first reached Stripe unanswered, the customer gets it twice, up to
  what's left on the charge, and the shop records the second as a `Dashboard` refund.
- **A dashboard refund made while a shop refund is `Pending`** comes to the right totals, but it
  can be recorded as two `Dashboard` refunds, the first short by what was pending.

## Testing the crate

```sh
cargo test --all-features --features laravel/database-sqlite   # everything, on SQLite
```

[docs/api.md](docs/api.md#testing-the-crate) says how to run it on PostgreSQL and MySQL, as CI
does.

## License

MIT.
