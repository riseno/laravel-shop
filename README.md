# laravel-shop

An online shop for [Laravel Rust](https://github.com/laravel/rust-framework) apps. One provider
registers the store crates: laravel-inventory, laravel-discount, laravel-shipping-calculator,
laravel-cart and laravel-orders. A cart checks out through Stripe Checkout with Stripe Tax, and
its signed webhook marks the order paid once, on any number of servers. Refunds go back through
Stripe and are recorded on the order.

## At a glance

```toml
laravel-shop = "0.4"       # features: stripe (default), invoices, rewards, organization
laravel-cart = "0.4"       # and the store crates the app names itself
laravel-orders = "0.4"
laravel-currency = "0.4"
```

```rust,no_run
# use laravel::Application;
# use laravel_cart::Cart;
# use laravel_shop::prelude::*;
# async fn example(mut order: laravel_orders::Order, line: i64) -> laravel::Result<()> {
# Application::configure().with_providers(|providers| {
providers.add(ShopServiceProvider::new());            // src/app.rs, in place of the store crates' own
# });
// .env: STRIPE_SECRET=sk_..  SHOP_STRIPE_WEBHOOK_SECRET=whsec_..  SHOP_SUCCESS_URL=/orders/thanks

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

```toml
[dependencies]
laravel-shop = { version = "0.4", features = ["invoices", "rewards"] }   # or none of them
laravel-cart = "0.4"       # Cart::current()
laravel-orders = "0.4"     # Order and its events
laravel-currency = "0.4"   # Money
# The crate of each provider you hand over, or of a feature you turn on
laravel-inventory = "0.4"
laravel-discount = "0.4"
laravel-shipping-calculator = "0.4"
laravel-invoices = { version = "0.4", default-features = false }   # leave the defaults for PDFs
laravel-rewards = "0.5"
laravel-organization = "0.6"
```

laravel-shop 0.4 is for laravel-rust 0.7, like every store crate it names (cart, currency, discount, inventory, orders, shipping-calculator and invoices at 0.4, rewards at 0.5, organization at 0.6). 0.3 is for laravel-rust 0.5, 0.2 for 0.4 and 0.1 for 0.3.

The shop turns on the store crates' features it needs (laravel-cart's and laravel-orders'
`inventory`, `discount` and `shipping`, and each one's `organization` with that feature), so add
them without features. laravel-invoices' default `pdf` feature makes each invoice's PDF with
Typst, which is a long build; leave it off unless the app shows PDFs.

```rust,no_run
# use laravel::Application;
# use laravel_shop::prelude::*;
// src/app.rs
Application::configure().with_providers(|providers| {
    providers.add(ShopServiceProvider::new());
});
```

```sh
STRIPE_SECRET=sk_test_..            # or a restricted rk_..; unset, the shop uses the fake gateway
SHOP_STRIPE_WEBHOOK_SECRET=whsec_.. # the signing secret of the /shop/stripe/webhook endpoint
SHOP_SUCCESS_URL=/orders/thanks     # where a paid customer lands, with ?order={id}
SHOP_CANCEL_URL=/checkout           # where a customer who left Stripe lands, with ?order={id}
INVOICES_SELLER_NAME="Mugs & Tees"  # with invoices: the shop's details, as INVOICES_SELLER_*
INVOICES_SELLER_COUNTRY=US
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
  - with the fake gateway in production;
  - with invoices and no `INVOICES_SELLER_NAME`, without organizations.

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
- The cart is checked out once, even from a double click or two servers: every caller gets the
  same order and the same Stripe session.
- A signed-in customer's second tab, whose cart is a new, empty one once the first checked out,
  gets the same too, while the order of their latest checkout is still to pay. A guest's second
  tab gets laravel-cart's `Empty`, as their closed cart can't be found again.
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
CLI prints as `SHOP_STRIPE_WEBHOOK_SECRET`. An empty one counts as unset, and every event is refused
with a `500` until it's set.

- An event whose `Stripe-Signature` is missing, bad or older than `STRIPE_WEBHOOK_TOLERANCE` is
  refused with `400` before anything is read.
- Amounts come from the signed event, never from a request.
- Each event is stored once by its id and handled under a lease. A retry from Stripe, or the same
  event on a second server, changes nothing.
- An event that can't be handled yet is kept, and `shop:sweep` tries it again with backoff, up to
  every 32 minutes, until it's handled.
  - Stripe gets `200 {"received": true, ..}` once the event is stored, and a `500` if it can't
    be stored, so that Stripe sends it again.
- Events of another app on the same Stripe account (by `STRIPE_PREFIX`), of a connected account,
  or of a session the shop didn't open are acknowledged and ignored.
  - Each app on a shared Stripe account needs its own `STRIPE_PREFIX`. Without one, their
    idempotency keys collide, and each gets the other's events, which it tries forever.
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
  - A `Failed` refund no longer counts: its amount comes off the payment's `refunded` and the
    order's, so the order can be refunded again for it, another way or through Stripe.
  - Its restock stays, and laravel-orders' refund record stays on the order beside it.
  - With invoices, a refund that fails after its credit note gets a paid re-billing invoice of
    what the note gave back, as laravel-invoices can't void a credit note.
- `.line(id, quantity)` needs the order's lines. `Order::find_by_number` and
  `Order::find_for(customer, id)` load them; `order.fresh()` and `Order::find_or_fail` don't.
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
- Their listeners run in the event's organization, and `event.order()` reads its order there,
  with its lines.
- laravel-orders' own events, `OrderPaid` and `OrderRefunded` among them, go through its outbox
  and its `orders:outbox` tick instead.

```rust,no_run
use laravel::event::{Event, listener};
use laravel_shop::OrderPaidLate;

#[listener]
async fn tell_support(event: Event<OrderPaidLate>) -> laravel::Result<()> {
    if event.refund_id.is_none() {
        let order = event.order().await?;
        tracing::warn!(order = order.number, "kept a late payment of {}", event.amount);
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

```sh
# .env.testing: any secret, which app.stripe_webhook(..) signs with
SHOP_STRIPE_WEBHOOK_SECRET=whsec_test
```

```rust,no_run
# #[cfg(feature = "stripe")]
# mod example {
# mod app {
#     pub fn shop() -> laravel_shop::ShopServiceProvider { laravel_shop::ShopServiceProvider::new() }
#     pub mod testing {
#         pub fn configure_with(shop: laravel_shop::ShopServiceProvider) -> laravel::foundation::ApplicationBuilder {
#             laravel::Application::configure().with_providers(move |providers| { providers.add(shop); })
#         }
#     }
# }
# async fn cart() -> laravel::Result<laravel_cart::Cart> { todo!() }
use laravel::testing::prelude::*;
use laravel_orders::Order;
use laravel_shop::prelude::*;
use laravel_shop::testing::{SendsStripeWebhooks, StripeEvent};

// A test with a gateway or settings of its own builds its app, with the app's shop provider
fn refusing() -> Application {
    let fake = FakeGateway::new();
    fake.refuse_refunds("The charge was disputed");
    app::testing::configure_with(app::shop().gateway(fake)).create()
}

#[laravel::test(app = refusing)]
async fn a_refused_refund_can_be_made_again(app: Application) -> laravel::Result<()> {
    let checkout = Shop::checkout(&cart().await?).await?;
    app.stripe_webhook(StripeEvent::paid(&checkout.order)).await.assert_ok();
    laravel_orders::Outbox::publish().await?;          // OrderPaid: its invoice and points

    let mut order = Order::find_by_number(&checkout.order.number).await?;
    let refund = Shop::refund(&mut order).all().await?;
    assert_eq!(refund.status, ShopRefundStatus::Failed);
    laravel_shop::Outbox::publish().await?;            // RefundFailed
    let payment = ShopPayment::for_order(&order).await?.unwrap();
    payment.assert_refunded(Money::of("0.00", "USD")?);
    assert!(app.resolve::<FakeGateway>().await.refunds().is_empty());   // the factory's fake
    Ok(())
}
# }
```

- Name the factory, `#[laravel::test(app = refusing)]`, for a test with its own gateway or
  settings: the test then runs inside that app, as `event::fake()` and the shop's calls need. A
  test that builds an app in its body runs outside it.
- `app.resolve::<FakeGateway>()` gives back the fake the app was handed. Most tests need none of
  their own: outside production, without `STRIPE_SECRET`, the shop uses a fake of its own, which
  resolves the same way.
- `FakeGateway` keeps what it was asked in memory: `sessions()`, `refunds()` and `expired()`.
  - `fail(true)` makes every call fail, as an outage would.
  - `refuse_refunds(reason)` refuses each refund for good, as Stripe does a disputed charge's.
  - `throttle_refunds()` fails each refund's first try, as Stripe's rate limit does, so a later
    `shop:sweep` sends it.
  - `allow_refunds()` makes refunds again.
- The fake's checkout page is at `/shop/fake-checkout/{session}`: the order's number, lines,
  shipping and total, with buttons that pay or go back.
- `app.stripe_webhook(event)` sends a Stripe event signed with `SHOP_STRIPE_WEBHOOK_SECRET`, as
  Stripe signs it (`testing::SendsStripeWebhooks`), and panics when the secret isn't set.
  - `StripeEvent::paid(&checkout)`, or `paid(&order)` for its latest checkout, as an HTTP test has
    only the order.
  - `event.body()` and `event.signature(secret, timestamp)`, awaited in the app, are the JSON
    and its `Stripe-Signature` header, for a request a test or a load script sends itself.
  - To replay a recorded event, use `sign_stripe_webhook(body, secret, timestamp)`.
- The events come through two outboxes, which a test publishes where the ticks would:
  - `laravel_orders::Outbox::publish()` sends laravel-orders' `OrderPaid`, `OrderRefunded` and the
    rest, and so the invoices and points that follow them.
  - `laravel_shop::Outbox::publish()` sends the shop's `OrderPaidLate` and `RefundFailed`, and
    the credit notes, which wait for each refund's money to go.
- The shop takes its leases and retries from the database's clock, which `app.travel` doesn't
  move. `laravel_shop::testing::travel(1.hour())` moves back the times the shop wrote, so the
  next `shop:sweep` sends what was waiting. Order and checkout expiry stay where they are.
- With laravel-invoices' `pdf` feature, fake the disk in each test that issues an invoice, before
  it issues: `let _pdfs = laravel::storage::fake("local")?;`.
- A `#[listener]` in a test file, outside the `app` crate, is heard once the test's app has
  `.with_events(|events, _| { events.discover(env!("CARGO_CRATE_NAME")); })`.
- No test needs a Stripe key or the network.
- A debug build's tests that check out through the store crates need a bigger test-thread stack
  than Rust's default (a framework issue). Set it in the app's `.cargo/config.toml`:
  `[env]` `RUST_MIN_STACK = "4194304"`.

## Organizations

```rust,no_run
# #[cfg(feature = "organization")]
# mod example {
use laravel::auth::Authenticate;
use laravel::http::{Next, middleware};
use laravel::prelude::*;
use laravel_organization::{IdentifyOrganization, Organization, OrganizationServiceProvider};
use laravel_shop::prelude::*;
# use laravel::model::model;
# #[model] #[derive(laravel::auth::Authenticatable)] pub struct User { pub id: i64, pub email: String, #[serde(skip)] pub password: laravel::hash::PasswordHash, #[serde(skip)] pub remember_token: Option<laravel::auth::RememberToken> }
# impl laravel_organization::HasOrganizations for User {}
# async fn checkout() {}
# async fn refund() {}

# fn example() {
let shop = ShopServiceProvider::new().organization(OrganizationServiceProvider::<User>::new());
# }

/// The shop the host names, as mugs.example.com: a storefront's customers aren't its members
#[middleware]
pub async fn storefront(request: Request, next: Next) -> laravel::Result<Response> {
    let host = request.header("host").or_abort(404)?;
    let slug = host.split('.').next().unwrap_or_default().to_owned();
    let shop = Organization::query().filter(Organization::slug.eq(slug)).first().await?;
    shop.or_abort(404)?.make_current();
    Ok(next.run(request).await)
}

pub fn routes(route: &mut Router) {
    route.middleware(storefront).group(|route| {
        route.post("/checkout", checkout);
    });
    route.middleware((Authenticate, IdentifyOrganization)).group(|route| {
        route.post("/admin/orders/{order}/refund", refund);   // the shop's staff, as members
    });
}
# }
```

- With the `organization` feature, each organization is a shop of its own. The store crates
  scope by it, and so do `shop_payments` and `shop_refunds`, through laravel-organization's
  guard.
- A storefront makes its shop current itself, from the host or a header, as `storefront` does:
  laravel-organization's `IdentifyOrganization` lets in members alone. The staff's routes stay
  under `(Authenticate, IdentifyOrganization)`.
- Every read and call is the current organization's: `ShopPayment::for_order`, `Shop::resume`,
  `Shop::cancel` and `Shop::refund` refuse another's order as laravel-orders' `NotFound`, and
  with none current, its `NoShop`. Read a customer's orders with `Order::scoped()`, or one of
  them with `Order::find_for(customer, id)`. A read without the organization, as
  `Order::query()` or `Order::find_or_fail(id)` is, fails with laravel-organization's
  `UnscopedQuery`.
- A row made with no organization current gets `organization_id` 0, and is seen by none of them.
- A seeder, a command or a test works in one shop inside `organization.execute(|| async { .. })`.
- A webhook has no current organization: it finds its payment by the session, then acts as that
  payment's organization. So do the shop's ticks and its events' listeners.
- With invoices, each organization sells its own orders, as laravel-invoices'
  `.seller(&organization)`, with numbers of its own: its name, and the details in its settings'
  `invoices` object (`address`, `postcode`, `city`, `region`, `country`, `tax_id`, `email`). Give
  each organization those before its first paid order. `INVOICES_SELLER_*` sells an order placed
  outside one.
- Booting fails without `.organization(..)`.

## Invoices and rewards

```rust,no_run
# #[cfg(all(feature = "invoices", feature = "rewards"))]
# mod example {
use laravel_invoices::{HasInvoices, InvoicesServiceProvider};
use laravel_rewards::{HasPoints, RewardsServiceProvider, Rule};
use laravel_shop::prelude::*;
# #[laravel::model::model] pub struct User { pub id: u64, pub name: String, pub email: String }
impl HasInvoices for User {}   // its `name` makes out the invoice, and user.invoices() lists them
impl HasPoints for User {}

# fn example() -> laravel::Result<()> {
let rule = Rule::new("purchase").per(Money::of("1.00", "USD")?, 1);   // a point a dollar
let shop = ShopServiceProvider::new()
    .invoices::<User>(InvoicesServiceProvider::new())
    .rewards::<User>("purchase", RewardsServiceProvider::new().rule(rule));
# Ok(()) }
# }
```

Both follow laravel-orders' `OrderPaid` and `OrderRefunded`, which go through its outbox and its
`orders:outbox` tick, and the shop's own events, which go through `shop:outbox`. A test publishes
both, as [Test your app](#test-your-app) shows.

- `invoices`: a paid order gets one laravel-invoices invoice of its lines, its shipping and
  Stripe's tax, to the cent of what Stripe charged, marked paid. Its source is `shop_orders` and
  the order's id.
  - The buyer is the customer who paid, as the `User` whose key is the order's customer id: it
    has their name, and the checkout's email. A guest's order buys as its email.
  - Each refund gets a credit note once its money has gone, sourced `shop_refunds` and the
    refund's id. A refund the invoice can't hold all of, after earlier credit notes, is split onto
    the re-billing invoices below, as `shop_refunds_2` and on.
  - A refund that fails after its credit note was issued gets a paid re-billing invoice of what
    it gave back, sourced `shop_refunds_failed` and the refund's id, as laravel-invoices can't
    void a credit note.
  - With organizations, each organization sells its own orders, with numbers of its own: see
    [Organizations](#organizations). Without, booting fails until `INVOICES_SELLER_NAME` is set.
  - Booting fails without `.invoices::<User>(..)`.
- `rewards`: a paid order earns the rule for its customer, on its total before tax, rounded down:
  $49.10 earns 49 points at a point a dollar. A guest's order earns nothing.
  - Each refund takes its share back, on its amount before tax, and a failed refund gives it
    back, once.
  - A `.points(n)` rule has no share to take: a part refund takes nothing back, and the refund
    that completes the order takes all of it. Give the rule a `.per(..)` to take each refund's
    share.
  - Booting fails without `.rewards::<User>(..)`.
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
5. **The webhook secret** is the shop's own, `SHOP_STRIPE_WEBHOOK_SECRET`, so the shop can share
   an app with laravel-ticketing.
6. **With organizations**, each organization is its own invoice seller, with its own numbering,
   through laravel-invoices' `.seller(&organization)`. Without them, a missing
   `INVOICES_SELLER_NAME` fails at boot.
7. **A `Failed` refund** no longer counts as refunded, so the order can be refunded again for it.
   A refund is credited only once its money has gone, a failure after its credit note gets a
   paid re-billing invoice, and its points come back once.
8. **The invoice's buyer** is the customer who paid, so `user.invoices()` finds it, with their
   name and the checkout's email.
9. **Test helpers**: `StripeEvent::paid(&order)`, `FakeGateway::refuse_refunds` and
   `throttle_refunds`, `testing::travel`, `event.order()` on the shop's events, and
   `StripeEvent::body` and `signature`.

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
- **A failed refund is undone in part**: its restock, laravel-orders' refund record and its
  credit notes stay, and the order's history gets no row for it. laravel-orders has no refund
  reversal and laravel-invoices no credit-note void.
- **A `charge.refunded` that comes after `refund.failed`** is recorded as a `Dashboard` refund
  of the failed one's amount.
- **A late payment's refund that fails** leaves its money with the shop: refund it in Stripe's
  dashboard.
- **Points given back** after a failed refund are earned again at the rule as it is then, and a
  rule's cap can stop them. With a `.points(n)` rule, a part refund that fails after the order
  was refunded in full keeps them taken.
- **`testing::travel`** moves only the shop's leases and retries, not laravel-orders' or the
  checkout's expiry.
- **The fake checkout page** shows no discount line.
- **A guest's second tab** gets laravel-cart's `Empty`: a guest's closed cart can't be found again.

## Testing the crate

```sh
cargo test --all-features --features laravel/database-sqlite   # everything, on SQLite
```

[docs/api.md](docs/api.md#testing-the-crate) says how to run it on PostgreSQL and MySQL, as CI
does.

## License

MIT.
