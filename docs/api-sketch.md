# API sketch

**This is the design from before the code, not the API as shipped.** The README and `docs/api.md`
describe what shipped, and they win wherever they differ. The sketch shows the public API on one
screen, the concepts it has and the ones it leaves out, and why.

laravel-shop is the glue over the owner's store crates: laravel-inventory, laravel-discount,
laravel-shipping-calculator, laravel-cart and laravel-orders, with laravel-organization,
laravel-invoices and laravel-rewards as features. It adds only what none of them has: one
provider and config for all of them, payment through Stripe Checkout with Stripe Tax, the
webhook, refunds through Stripe, and the integrations between them.

## The whole package in one screen

```rust,ignore
use laravel_shop::prelude::*;

// Setup: src/app.rs and .env, in place of the siblings' own providers
providers.add(ShopServiceProvider::new().cart(CartServiceProvider::new().buyable::<Product>().user::<User>()));
// .inventory(..) .discount(..) .shipping(..) .orders(..) .organization(..) .invoices(..) .rewards::<User>(..) .gateway(..)
// STRIPE_SECRET=sk_..  STRIPE_WEBHOOK_SECRET=whsec_..  SHOP_SUCCESS_URL=/orders/thanks  SHOP_CANCEL_URL=/checkout

// Checkout: places the order, opens a Stripe Checkout Session with Stripe Tax, redirects to it
async fn checkout() -> laravel::Result<ShopCheckout> { Shop::checkout(&Cart::current().await?).await }
let checkout = Shop::checkout(&cart).email(&user.email).await?;   // checkout.url, checkout.order
let checkout = Shop::resume(&order).await?;                        // "continue to payment"
Shop::cancel(&mut order).because("Changed my mind").await?;        // unpaid: expires the session, then cancels

// Routes the shop adds: POST /shop/stripe/webhook, GET /shop/checkout/success, GET /shop/checkout/cancel

// Refunds through Stripe, recorded on the order, with their share of the tax
Shop::refund(&mut order).line(line_id, 1).restock().because("Arrived damaged").await?;
Shop::refund(&mut order).amount(usd("5.00")).await?;   Shop::refund(&mut order).all().await?;

// Reading what Stripe took
let payment = ShopPayment::for_order(&order).await?;   // Option: payment.total, payment.tax, payment.refunded

// Events: OrderPaidLate, RefundFailed, and laravel-orders' OrderPaid, OrderRefunded, ..

// Tests: the fake gateway, a signed webhook, and asserts
app.stripe_webhook(StripeEvent::paid(&checkout).tax(usd("1.60"))).await.assert_ok();
order.assert_payment(PaymentStatus::Paid);   payment.assert_paid();   payment.assert_refunded(usd("5.00"));
```

## Concepts, and only these

| Concept | What it is |
| --- | --- |
| `ShopServiceProvider` | Registers the store crates in order, the shop's tables, routes and `shop:sweep` |
| `Shop` | The calls: `checkout`, `resume`, `cancel`, `refund` |
| `ShopCheckout` | What a checkout gives: the order, its payment and the URL to redirect to |
| `ShopPayment` | A model: one Checkout Session for an order, and what Stripe took on it, tax apart |
| `ShopRefund` | A model: one refund sent to the gateway, its tax share and whether it went through |
| `PaymentGateway` | The driver trait: Stripe, the fake, or another gateway later |
| `PaymentEvent` | What a gateway tells the shop: paid, expired, refunded or a refund failed |
| `FakeGateway` | The gateway for tests and local work, with its own checkout page |
| Events | `OrderPaidLate`, `RefundFailed` |
| `ShopConfig` | The settings, from `STRIPE_*` and `SHOP_*` variables |

Left out of pass 1: other gateways, store pages, an admin UI, tax codes per product, saved
cards, subscriptions, cancelling and refunding in one call, and a cart refilled from a cancelled
order. Where they would go:

- **Other gateways**: a second `PaymentGateway`, given with `.gateway(..)`. Its webhook would be
  its own route beside `/shop/stripe/webhook`, feeding `PaymentEvent`s to the same settling.
- **Store pages, an admin UI**: the app's. The shop's two return pages only redirect.
- **Tax codes per product**: Stripe Tax uses the account's preset tax code for every line now. A
  `Buyable` tax code would go on laravel-cart's line, then `price_data[product_data][tax_code]`.
- **Cancel and refund in one call**: `Shop::cancel` refuses a paid order now and says to refund
  it. It would be `Shop::refund(..).all().restock()` then laravel-orders' `cancel().refund(..)`.
- **A cart refilled from an order**: the cart is closed at checkout (laravel-cart's rule), so a
  customer who cancels on Stripe comes back to `Shop::resume`, not to a cart. A
  `Cart::from_order(&order)` would need laravel-cart to reopen or copy lines.

## Names, and why

- **`Shop::checkout(&cart)`**: the owner's line. It takes the cart by reference and closes it
  (laravel-cart's checkout closes a cart once), so the order is the only thing left to pay.
- **It returns `ShopCheckout`, not a URL**: a handler returns it as is, a `303` to Stripe, so the
  common case stays one line. It carries the order too, so the app can show the number or keep the
  id without a second query; `checkout.url` is the URL.
- **`Shop::refund(&mut order)`**: the owner's `shop.refund(..)`, a static call like
  `Shop::checkout`, with laravel-orders' builder words: `.line(id, n)`, `.amount(m)`, `.all()`,
  `.restock()`, `.because(..)`. There's no reference to pass: the shop makes the refund, so it
  makes the reference too.
- **`.amount(m)` is what goes back to the customer, tax included**: as a person refunding reads
  "refund $5". The shop splits it into the order's part and the tax. `.line(..)` refunds what the
  lines cost plus their tax.
- **`resume`, `cancel`**: "continue to payment" and "cancel the order", what a customer back from
  Stripe's cancel link does next.
- **`ShopPayment`, `ShopRefund`, `ShopCheckout`**: `Shop` in front, because laravel-orders already
  has `Payment`, `OrderPayment` and `OrderRefund`, and an app imports both preludes.
- **`StripeEvent`**: a test's Stripe event, named for what it fakes.

## Every public item

Each item names the step that builds it. Step 1 is this foundation: its items are built, and
the rest are `todo!("step N")` stubs with these signatures.

### Setup

```rust,ignore
ShopServiceProvider::new() -> Self                  // step 1: the siblings with their defaults
    .cart(CartServiceProvider)                      // step 1: replace one sibling's provider
    .inventory(InventoryServiceProvider)  .discount(DiscountServiceProvider)
    .shipping(ShippingServiceProvider)    .orders(OrdersServiceProvider)
    .organization(OrganizationServiceProvider<U>)   // step 1, feature `organization`
    .invoices(InvoicesServiceProvider)              // step 4, feature `invoices`
    .rewards::<U: HasPoints>(rule, RewardsServiceProvider)   // step 4, feature `rewards`
    .gateway(impl PaymentGateway)                   // step 1: instead of Stripe, such as a FakeGateway
// shop:sweep, every minute: webhooks left unhandled and refunds the gateway didn't take yet
```

- **One provider** (step 1): the app adds `ShopServiceProvider` and none of the siblings' own.
  It runs each sibling's `config`, `register` and `boot` in this order: organization,
  inventory, discount, shipping, cart, orders, invoices, rewards, then the shop's own.
- **The gateway** (step 1): Stripe when `STRIPE_SECRET` is set, else a `FakeGateway` with its
  checkout page at `/shop/fake-checkout/{session}`. Boot refuses the fake in production:
  "set STRIPE_SECRET, or give ShopServiceProvider a gateway". `.gateway(..)` always wins.
- **Boot checks** (step 1): `STRIPE_WEBHOOK_SECRET` set when the gateway is Stripe, the return
  URLs relative or absolute http(s), the tolerance 1 to 3,600 seconds.

### Settings (`ShopConfig`, step 1)

One `shop` section. Its `Debug` hides the secrets.

| Variable | Default | What it sets |
| --- | --- | --- |
| `STRIPE_SECRET` | none | The secret key, `sk_..` or a restricted `rk_..`; none means the fake gateway |
| `STRIPE_WEBHOOK_SECRET` | none | The webhook endpoint's signing secret, `whsec_..` |
| `STRIPE_WEBHOOK_TOLERANCE` | `300` | How old a signed event may be, in seconds |
| `STRIPE_API_BASE` | `https://api.stripe.com` | For stripe-mock or a proxy |
| `STRIPE_PREFIX` | none | Tags this app's sessions and idempotency keys, so apps can share an account |
| `SHOP_SUCCESS_URL` | `/` | Where a paid customer lands, with `?order={id}` |
| `SHOP_CANCEL_URL` | `/` | Where a customer who left Stripe lands, with `?order={id}` |
| `SHOP_LATE_PAYMENTS` | `refund` | `refund` or `keep` a payment that came after its order closed |

### Checkout (step 2)

```rust,ignore
Shop::checkout(&Cart) -> PendingShopCheckout          // awaited: Result<ShopCheckout>
    .email(impl Into<String>)                         // the receipt and the order's email
Shop::resume(&Order) -> Result<ShopCheckout>          // the open session, or a new one after it expired
Shop::cancel(&mut Order) -> PendingShopCancel         // awaited: Result<Order>
    .because(impl Into<String>)

#[non_exhaustive] pub struct ShopCheckout {           // step 1
    pub order: Order,  pub payment: ShopPayment,  pub url: String,
}
impl IntoResponse for ShopCheckout                    // step 1: 303 See Other to the url
```

- **Places the order** through laravel-orders: `cart.checkout(|checkout| Order::place(..))`, so
  the cart's holds, codes and shipping move to the order in the cart's transaction.
- **Once per cart, on any number of servers**: a double click, two tabs or two servers. laravel-cart
  closes a cart once and laravel-orders' unique `(organization_id, cart_id)` refuses a second
  order; the loser finds the winner's order with `Order::for_cart(&cart)`. Then
  `insert_or_ignore` of the `(organization_id, order_id, attempt)` row in `shop_payments`, and
  the gateway call's idempotency key `shop-order-{id}-checkout-{attempt}`, give one Stripe
  session: every caller gets the same URL.
- **The Checkout Session** (step 2): `mode=payment`, one line per order line from its total
  (unit price × quantity when the total divides by the quantity, else one line "Shirt × 3"), the
  shipping as `shipping_options[0][shipping_rate_data]`, `automatic_tax[enabled]=true`, every
  price `tax_behavior=exclusive`, `client_reference_id` and metadata `shop_order_id`,
  `shop_attempt`, `shop_prefix` on the session and its payment intent. Amounts go through
  laravel-currency's `to_stripe_amount()`, so zero-decimal currencies are right.
- **The tax address**: Stripe Tax needs the customer's address. With the order's shipping address
  the shop creates a Stripe customer with it (`shipping[..]`, key `shop-order-{id}-customer`) and
  passes `customer`; without one, the session collects the billing address
  (`billing_address_collection=required`). Step 2 confirms the fields against Stripe's docs.
- **Expiry matches the order's**: the session's `expires_at` is the order's `expires_at`, kept
  within Stripe's 30 minutes to 24 hours. An order that never expires gets 24 hours, and
  `Shop::resume` opens attempt 2 after that.
- **When laravel-orders expires or cancels an order**, the shop's `OrderCancelled` listener
  expires its open session, so it can't be paid late.
- **A free order** (everything discounted, no shipping) still opens a session, which Stripe
  completes with `no_payment_required`, and it's paid with a zero payment.
- **`resume`** on a paid order: `Err(Invalid)`, "This order has already been paid.". On a
  cancelled one, laravel-orders' `Err(Cancelled)`.
- **`cancel`** is for an unpaid order: it expires the session first. If Stripe says the session
  just completed, `Err(SessionPaid)`, and the webhook will mark it paid. A paid order:
  `Err(Invalid)`, "This order has been paid: refund it instead.".

### Payments (`ShopPayment`, step 1)

```rust,ignore
#[non_exhaustive] pub struct ShopPayment {            // #[model(table = "shop_payments")]
    pub id: i64,  pub organization_id: i64,  pub order_id: i64,
    pub gateway: String,                              // "stripe", "fake"
    pub session_id: Option<String>,  pub url: Option<String>,  pub attempt: i64,
    pub status: ShopPaymentStatus,                    // Open, Paid, Expired, Late
    pub payment_id: Option<String>,                   // Stripe's payment intent
    pub email: Option<String>,
    pub total: Money,                                 // what the customer paid: the order's total + tax
    pub tax: Money,                                   // what Stripe Tax added
    pub refunded: Money,  pub tax_refunded: Money,    // refunded so far, and the tax in it
    pub expires_at: Timestamp,  pub paid_at: Option<Timestamp>,
    pub created_at: Timestamp,  pub updated_at: Timestamp,
}
ShopPayment::for_order(&Order) -> Result<Option<ShopPayment>>   // the paid one, else the latest
payment.refundable() -> Result<Money, laravel_currency::Error>  // total - refunded
```

### The webhook and the return pages (step 3)

```rust,ignore
POST /shop/stripe/webhook                   // step 1: verify, store once; step 3: settle
GET  /shop/checkout/success?session_id=..   // settles from Stripe, then SHOP_SUCCESS_URL?order={id}
GET  /shop/checkout/cancel?order=..         // SHOP_CANCEL_URL?order={id}: the order waits, see resume
```

- **No CSRF and no session**: the three routes are outside the `web` group, as a webhook must be.
- **Signed or refused** (step 1): `Stripe-Signature` must carry a `v1` HMAC-SHA256 of
  `{t}.{body}` under `STRIPE_WEBHOOK_SECRET`, within the tolerance. Missing, bad or old: `400`,
  and nothing is read. Amounts come from the signed event only, never from the query or the
  success page's request.
- **Once per event, on any number of servers** (step 1): the event id is stored in
  `shop_webhooks` with `insert_or_ignore`, then handled under a 60-second lease, so a retry or a
  second server changes nothing. A failure is retried by `shop:sweep` with backoff, and Stripe
  gets `200 {"received": true, "result": ..}` once the event is stored. If the database can't
  store it, `500`, and Stripe retries.
- **Another app's event** (`shop_prefix` not this app's, or a connected account's) is
  acknowledged and ignored. An event the shop doesn't use is acknowledged and not stored.
- **Paid** (`checkout.session.completed` paid or `no_payment_required`,
  `checkout.session.async_payment_succeeded`): under the `shop_payments` row's lock, record
  `amount_total` and `total_details.amount_tax`, then laravel-orders'
  `order.mark_paid(Payment::new(gateway, session_id, amount_total - amount_tax))`, which must
  equal the order's total. Paid twice is paid once: the row is `Paid` already, and the order's
  payment reference is unique.
- **Late** (owner's decision 2): when laravel-orders records the payment with `applied: false`
  (the order expired or was cancelled), the row is `Late` and `OrderPaidLate` fires. With
  `SHOP_LATE_PAYMENTS=refund`, the default, the shop first refunds `amount_total` in full through
  the gateway, keyed by the payment so it happens once: a `Late` `ShopRefund` that `shop:sweep`
  retries. With `keep`, the money stays, and a refund the app makes in Stripe's dashboard comes
  back as a `Dashboard` refund.
- **Amount mismatch**: if Stripe's pre-tax amount isn't the order's total (the order was changed
  under the session, which laravel-orders doesn't allow, so it would be a bug), the shop refunds in
  full as for a late payment and logs it at `error`.
- **Expired** (`checkout.session.expired`): the row is `Expired`; the order is left to
  laravel-orders' own expiry.
- **Refunded in the Stripe dashboard** (`charge.refunded`, which carries the charge's total
  refunded): what the shop didn't send is recorded as a `Dashboard` refund on the order (its
  pre-tax part, by the same tax split), so the order's refunded stays what Stripe refunded.
- **Refund failed** (`refund.failed`): the `ShopRefund` is `Failed`, and `RefundFailed` fires:
  the money didn't go back, and the app must refund another way.
- **The success page** asks the gateway for the session and settles it as the webhook would, so a
  customer sees "paid" even before the webhook lands; if Stripe can't be reached, it redirects
  anyway and the webhook settles. An unknown session is `404`.

### Refunds (step 3)

```rust,ignore
Shop::refund(&mut Order) -> PendingShopRefund         // awaited: Result<ShopRefund>
    .line(line: i64, quantity: i64)                   // those units' price plus their tax
    .amount(Money)                                    // what goes back, tax included
    .all()                                            // all that's left
    .restock()                                        // laravel-orders' restock
    .because(impl Into<String>)

#[non_exhaustive] pub struct ShopRefund {             // step 1: #[model(table = "shop_refunds")]
    pub id: i64,  pub organization_id: i64,  pub order_id: i64,  pub shop_payment_id: i64,
    pub order_refund_id: Option<i64>,                 // laravel-orders' OrderRefund; none for a late payment
    pub kind: ShopRefundKind,                         // Refund, Late, Dashboard
    pub status: ShopRefundStatus,                     // Pending, Refunded, Failed
    pub amount: Money,  pub tax: Money,               // what goes back, and the tax in it
    pub gateway_refund_id: Option<String>,            // Stripe's re_..
    pub attempts: i64,  pub last_error: Option<String>,
    pub created_at: Timestamp,  pub updated_at: Timestamp,
}
```

- **Never more than was paid, even two at once**: in one transaction the shop locks the
  `shop_payments` row, records laravel-orders' `order.refund("shop_{ulid}")` (a savepoint in the
  same transaction, whose own check refuses more than the order's refundable), adds the tax share,
  writes a `Pending` `ShopRefund` and adds both to the payment's `refunded`. Above what's left:
  laravel-orders' `Err(RefundTooLarge { refundable })`, with what's left tax included.
- **The tax share** is proportional to the order part, rounded to the currency, and the refund
  that empties the order takes all the tax that's left, so the refunds add up to what was paid
  exactly. It's Stripe's own split for a flat-amount refund.
- **Then the gateway**, after the commit, with idempotency key `shop-refund-{id}`. If the gateway
  can't be reached, the refund is returned `Pending` (`Ok`), and `shop:sweep` sends it again with
  backoff; the order already shows it refunded, as the money is owed. Stripe's answer makes it
  `Refunded`, or `Failed` with `RefundFailed`.
- **Only a paid order**: laravel-orders' `Err(NotPaid)`.

### Gateways (step 1)

```rust,ignore
#[async_trait] pub trait PaymentGateway: Send + Sync + 'static {
    fn name(&self) -> &str;                                                   // shop_payments.gateway
    async fn create_checkout(&self, &CheckoutRequest) -> Result<GatewaySession>;
    async fn retrieve_checkout(&self, session_id: &str) -> Result<Option<PaymentEvent>>;   // None while open
    async fn expire_checkout(&self, session_id: &str) -> Result<()>;          // Err(SessionPaid) once paid
    async fn refund(&self, &ShopPayment, &Money, idempotency_key: &str) -> Result<String>;
}
CheckoutRequest { order, lines, attempt, success_url, cancel_url, idempotency_key, expires_at, email }
PaymentEvent::Paid { session_id, payment_id, order_id, attempt, total, tax }  ::Expired  ::Refunded  ::RefundFailed
```

Stripe's gateway is `integrations/stripe/`: the client in `mod.rs`, the signature and events in
`webhook.rs` (step 1), and the Checkout Session's form in `checkout.rs` (step 2).

### Errors (step 1)

`laravel_shop::Error`, each saying what to do next, with a `message()` a customer can read:

| Variant | Status | Customer message |
| --- | --- | --- |
| `Config { setting, message }` | 500 | Payments aren't set up yet. |
| `Gateway { message }` | 502 | We couldn't reach the payment provider. Please try again. |
| `InvalidSignature(reason)` | 400 | That request isn't from Stripe. |
| `SessionPaid` | 409 | This order has just been paid. |
| `Invalid { reason, message }` | 422 | the reason, such as "This order has already been paid." |
| `Money` | 422 | as laravel-cart's |

`error.is_gateway_failed()` and the like test a `laravel::Error`, through the `ShopError` trait:
`is_shop_misconfigured`, `is_gateway_failed`, `is_signature_rejected`, `is_session_paid`,
`is_shop_invalid`, `is_shop_money_rejected`: none shares a name with a sibling's or
laravel-ticketing's, whose prelude has `is_invalid_signature` and `is_paid_elsewhere`. A JSON
request gets `{"message", "error", ..fields}` as the siblings' do, and the developer's message
is logged at `debug`. The siblings' errors (`NotEnoughStock`, `Closed`, `Cancelled`,
`RefundTooLarge`, ..) pass through as theirs.

### Events (step 1 declares, step 3 fires)

```rust,ignore
OrderPaidLate { order_id, organization_id, payment_id, amount, refund_id }   // paid after the order closed
RefundFailed { order_id, organization_id, refund_id, reason }              // the money didn't go back
```

Dispatched after the commit, as Laravel events. The rest are laravel-orders' (`OrderPaid`,
`OrderRefunded`, `OrderCancelled`, `LatePaymentReceived`, ..), through its outbox.

### Tables (step 1)

| Table | One row per | Unique |
| --- | --- | --- |
| `shop_payments` | Checkout Session of an order | `(organization_id, order_id, attempt)`, `session_id` |
| `shop_refunds` | refund sent to the gateway | |
| `shop_webhooks` | gateway event received | `(gateway, event_id)` |

### Organizations (step 1, feature `organization`)

Every table but `shop_webhooks` has an `organization_id`, 0 without the feature, set from
`Organization::current()` on create, and the models are laravel-organization's
`#[belongs_to_organization]` with its hooks, as laravel-orders' are. A webhook has no current
organization: it finds the `shop_payments` row across organizations by its session, then acts as
that row's organization (step 3 checks laravel-organization's call for it).

### Invoices and rewards (step 4)

- **`invoices`**: when an order is paid, a laravel-invoices invoice of its lines, shipping and
  Stripe's tax; on each refund, a credit note for it. laravel-invoices 0.1.2's `fixed_line` keeps
  Stripe's tax as it is, so the invoice comes to the payment to the cent, and its
  `source("shop_orders", order_id)` and `source("shop_refunds", refund_id)` make one document per
  order and per refund, without a table of the shop's.
- **`rewards`**: `.rewards::<User>("purchase", provider)` earns the rule for the paid order's
  customer, `Rewards::earn(&user, "purchase").spend(total).key("shop-order-{id}")`, and takes back
  its share on each refund with `Rewards::reverse(..).refund(amount)`. With both features, don't
  also turn on laravel-rewards' own `invoices` earning, or an order earns twice.

### Testing (step 1, with StripeEvent in step 3)

```rust,ignore
let fake = FakeGateway::new();                          // step 1
ShopServiceProvider::new().gateway(fake.clone());
fake.sessions()  .refunds()  .expired()  .fail(true)    // what it was asked; make it fail

app.stripe_webhook(StripeEvent::paid(&checkout).tax(usd("1.60"))).await.assert_ok();   // SendsStripeWebhooks: signed with STRIPE_WEBHOOK_SECRET
StripeEvent::expired(&checkout)  ::refunded(&checkout, cumulative)  ::refund_failed(&refund)
sign_stripe_webhook(body, secret, timestamp)            // step 1: a Stripe-Signature, for a recorded event

payment.assert_paid()  .assert_refunded(Money)          // step 1
order.assert_payment(PaymentStatus::Paid)                // laravel-orders'
```

No test needs a Stripe key or the network: the fake gateway answers, and the Stripe gateway's
tests use recorded payloads and laravel's HTTP fake.

## The tax design

Stripe Tax adds tax on top of the order's total. laravel-orders 0.1.0 has no tax, and its
`mark_paid` refuses an amount that isn't the total (`AmountMismatch`).

- **(a) Tax on the order, in laravel-orders 0.2**: `Order.tax`, `total = subtotal - discount +
  shipping + tax`, and `mark_paid` takes the total with tax. Clean, but a change to a released
  crate that the owner decides.
- **(b) A shop-side table** (chosen for pass 1): `shop_payments` keeps Stripe's signed
  `amount_total` and `amount_tax` per Checkout Session. `mark_paid` gets `amount_total -
  amount_tax`, which is the order's total. A refund adds its proportional share of the tax, and
  the last refund the rest, and the order records the part before tax.
- **(c) Prices with tax included, or Stripe Tax off**: against the owner's choice.

Recommendation: (b) now, and propose (a) for laravel-orders 0.2, when `shop_payments.tax` can
move onto the order and its refunds. The cost of (b): the order's `total` and `refunded` are
before tax, so an app reads what the customer paid from `ShopPayment`.

## Owner's decisions

Asked and answered 2026-12-15.

1. **Tax**: (b), a shop-side table, and (a) proposed for laravel-orders 0.2.
2. **A late payment** is refunded automatically through Stripe, once, or kept with
   `SHOP_LATE_PAYMENTS=keep`; `OrderPaidLate` fires either way. The session expires with the
   order to make it rare. Reopening the order for it is proposed for laravel-orders 0.2.
3. **The cancel page** leaves the order pending: `Shop::resume` reopens payment, the order
   expires on its own, and `Shop::cancel` expires the session and cancels.
4. **laravel-invoices' tax**: fixed lines and a source key, released in laravel-invoices 0.1.2,
   which the `invoices` feature uses.

Still open:

5. **Two Stripe crates in one app**: laravel-ticketing reads `STRIPE_WEBHOOK_SECRET` too, and each
   webhook endpoint has its own secret. A shop-only `SHOP_STRIPE_WEBHOOK_SECRET` would let both
   live in one app. The shop uses `STRIPE_WEBHOOK_SECRET` until the owner says.
6. **An amount mismatch** is refunded in full, as a late payment is. The other choice is to log
   it and leave the order unpaid for the app.
