# Changelog

## 0.4.0

Laravel Rust 0.7.0 support. For laravel-rust 0.5, stay on 0.3.

- Built on `laravel-rust =0.7.0` and the store crates' 0.7 releases: laravel-currency, laravel-cart,
  laravel-discount, laravel-inventory, laravel-orders, laravel-shipping-calculator and, behind their
  features, laravel-invoices at 0.4, laravel-rewards at 0.5 and laravel-organization at 0.6.
- Nothing needed a fix to build; the public API is unchanged, and there is no migration. Laravel
  Rust 0.6 and 0.7 have changes of their own for an app: see its upgrade guide.
- Kept: `.cargo/config.toml`'s `RUST_MIN_STACK = "4194304"` and the README's note for apps, as
  0.7.0 does not change the transaction code the overflow came from.

## 0.3.0

Laravel Rust 0.5.0 support. 0.2 is for laravel-rust 0.4.

- Built on `laravel-rust =0.5.0` and the store crates' 0.5 releases: laravel-currency, laravel-cart,
  laravel-discount, laravel-inventory, laravel-orders, laravel-shipping-calculator and, behind their
  features, laravel-invoices at 0.3, laravel-rewards at 0.4 and laravel-organization at 0.5.
- Nothing in `src` needed a fix to build, and the public API is unchanged.
- Forced for the tests: laravel-rewards 0.3 scoped `LedgerEntry` to the current organization, so
  `tests/rewards.rs` reads it with `without_organization_scope()` under the `organization` feature.
- Kept: `.cargo/config.toml`'s `RUST_MIN_STACK = "4194304"` and the README's note for apps. The
  overflow came from `transaction_with_attempts` bodies through the store crates, which 0.5.0 does
  not change, and it was seen on PostgreSQL only.
- Laravel 0.5 runs a write outside a transaction again after a dropped connection. The shop's are
  safe to repeat: `shop_webhooks`' `insert_or_ignore` stores an event once by its id, and an event
  stored but not handled is picked up by `shop:sweep` after its lease; the outbox record is written
  in the caller's transaction; the other updates set fixed values. The claims of a webhook, a
  refund and an outbox row (`locked_until`, `attempts + 1`) are the exception: a repeated claim
  finds the row leased and skips it, so after a drop the row is tried when its lease ends, and its
  `attempts` can count one more than the tries made.

## 0.2.0

Laravel Rust 0.4.0 support. 0.1 is for laravel-rust 0.3.

- Built on `laravel-rust =0.4.0` and the store crates' 0.4 releases: laravel-currency, laravel-cart,
  laravel-discount, laravel-inventory, laravel-orders, laravel-shipping-calculator and, behind their
  features, laravel-invoices and laravel-rewards at 0.2, laravel-organization at 0.3.
- Nothing in `src` needed a fix to build, and the public API is unchanged. The suite passes on
  SQLite, PostgreSQL and MySQL, the cross-server race tests several times each.
- Forced for the tests: `.cargo/config.toml` sets `RUST_MIN_STACK = "4194304"` (left out of the
  package). On laravel-rust 0.4.0 a debug build's checkout through the store crates overflowed the
  2 MB test thread on PostgreSQL (`each_organization_invoices_its_own_orders`), as the README says
  apps' tests need; 0.4.0 does not fix it.
- `shop_webhooks`' `insert_or_ignore` (the one call) needs no check: it stores a signed Stripe
  event's id and type, or the fake gateway's own, which are far inside the columns' 191 and 64.

## 0.1.0

Released on 2026-12-17, for `laravel-rust` 0.3.0. The first version: an online shop for Laravel Rust apps, with checkout through Stripe Checkout and Stripe Tax, its webhook, and refunds.

- `ShopServiceProvider`: one provider that registers laravel-inventory, laravel-discount, laravel-shipping-calculator, laravel-cart and laravel-orders, and laravel-organization, laravel-invoices and laravel-rewards with their features. It adds the routes, `shop:sweep` and the `shop:outbox` tick. Booting fails, naming the setting to fix, on a bad setting, a missing feature provider, or the fake gateway in production.
- `Shop::checkout(&cart)`: the order placed through laravel-orders and one Stripe Checkout Session with Stripe Tax, the same for every caller on any number of servers. `Shop::resume(&order)` gives the open session or a new one; `Shop::cancel(&mut order)` closes the session, then cancels the order.
- `POST /shop/stripe/webhook`: the signature checked, each event stored once by its id and handled under a lease, a failure tried again by `shop:sweep` with backoff. A paid session marks its order paid once, with Stripe's tax kept on `ShopPayment`. A payment after its order closed is `Late` and is refunded, or kept with `SHOP_LATE_PAYMENTS=keep`.
- `Shop::refund(&mut order)`, by line, by amount or of all that's left: sent back through the gateway with an idempotency key, recorded on the order with its share of the tax, and never more than was paid, two servers at once included. One the gateway can't take stays `Pending` for `shop:sweep`; a refund made in Stripe's dashboard is recorded as a `Dashboard` refund.
- `OrderPaidLate` and `RefundFailed`, through the shop's outbox, each with an `id` for laravel-orders' `Inbox::once`.
- Feature `invoices`: one invoice for a paid order, to the cent of what Stripe took, naming Stripe's taxes, and one credit note for each refund. Feature `rewards`: a paid order's points earned once and each refund's share taken back. Feature `organization`: each organization a shop of its own.
- `PaymentGateway` for a gateway of your own; `FakeGateway` and `laravel_shop::testing` (`StripeEvent`, `SendsStripeWebhooks`, `assert_paid`, `assert_refunded`) for tests with no Stripe key and no network.
- A refund Stripe refuses for good is `Failed` with `RefundFailed`, once, and a second payment of an order already paid is refunded. The webhook secret is the shop's own, `SHOP_STRIPE_WEBHOOK_SECRET`, so the shop can share an app with laravel-ticketing.
- Tested on SQLite, PostgreSQL 16 and MySQL 8.4, with three servers sharing one database and Stripe's webhooks duplicated and out of order.
