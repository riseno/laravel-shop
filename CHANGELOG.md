# Changelog

## Unreleased

### 0.1.0

The first version, for `laravel-rust` 0.3.0. Not on crates.io yet.

- `ShopServiceProvider`: one provider that registers laravel-inventory, laravel-discount, laravel-shipping-calculator, laravel-cart and laravel-orders, and laravel-organization, laravel-invoices and laravel-rewards with their features. It adds the routes, `shop:sweep` and the `shop:outbox` tick. Booting fails, naming the setting to fix, on a bad setting, a missing feature provider, or the fake gateway in production.
- `Shop::checkout(&cart)`: the order placed through laravel-orders and one Stripe Checkout Session with Stripe Tax, the same for every caller on any number of servers. `Shop::resume(&order)` gives the open session or a new one; `Shop::cancel(&mut order)` closes the session, then cancels the order.
- `POST /shop/stripe/webhook`: the signature checked, each event stored once by its id and handled under a lease, a failure tried again by `shop:sweep` with backoff. A paid session marks its order paid once, with Stripe's tax kept on `ShopPayment`. A payment after its order closed is `Late` and is refunded, or kept with `SHOP_LATE_PAYMENTS=keep`.
- `Shop::refund(&mut order)`, by line, by amount or of all that's left: sent back through the gateway with an idempotency key, recorded on the order with its share of the tax, and never more than was paid, two servers at once included. One the gateway can't take stays `Pending` for `shop:sweep`; a refund made in Stripe's dashboard is recorded as a `Dashboard` refund.
- `OrderPaidLate` and `RefundFailed`, through the shop's outbox, each with an `id` for laravel-orders' `Inbox::once`.
- Feature `invoices`: one invoice for a paid order, to the cent of what Stripe took, naming Stripe's taxes, and one credit note for each refund. Feature `rewards`: a paid order's points earned once and each refund's share taken back. Feature `organization`: each organization a shop of its own.
- `PaymentGateway` for a gateway of your own; `FakeGateway` and `laravel_shop::testing` (`StripeEvent`, `SendsStripeWebhooks`, `assert_paid`, `assert_refunded`) for tests with no Stripe key and no network.
- Security review: the success page asks Stripe about an open session 5 times a minute at most on each server; a refund Stripe refuses for good (`400` or `402`) is `Failed` with `RefundFailed`, not sent forever, and `Error::Gateway` says whether a call is `retryable`; a second payment of an order already paid is refunded whatever `SHOP_LATE_PAYMENTS` says; a return URL with a backslash, whitespace or a control character fails boot; and `?order={id}` goes before a return URL's `#fragment`.
- Tested on SQLite, PostgreSQL 16 and MySQL 8.4, with three servers sharing one database and Stripe's webhooks duplicated and out of order.
