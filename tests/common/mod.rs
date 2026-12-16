//! A cluster of application instances in one process, sharing one database the way separate
//! servers do: each `Application` has its own connection pool and container, and the database is
//! the only thing they share. Every test gets a database of its own, migrated for real. The unit
//! tests use it too.
//!
//! The database is SQLite in a file, or the server `TEST_DATABASE_URL` names, as CI's PostgreSQL
//! and MySQL jobs do: each test creates its own database there.

#![allow(dead_code, reason = "each test file uses some of these")]

use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};

use laravel::db::{self, col};
use laravel::foundation::ApplicationBuilder;
use laravel::testing::prelude::*;
use laravel::time::{SignedDuration, Timestamp};
use laravel_cart::{Cart, Item};
use laravel_orders::{Order, OrderEvent, OrderPaid, OrderRefunded, Outbox};
use laravel_shop::prelude::*;
#[cfg(feature = "stripe")]
use laravel_shop::testing::{SendsStripeWebhooks, StripeEvent};
use laravel_shop::{CheckoutRequest, GatewaySession};
use serde::de::DeserializeOwned;

/// The webhook signing secret the test apps have, to sign events with.
pub const WEBHOOK_SECRET: &str = "whsec_test";

/// Several instances of one application on one database, sharing one fake gateway, as servers
/// share Stripe.
pub struct Cluster {
    pub apps: Vec<Application>,
    pub gateway: FakeGateway,
    database: Database,
}

/// Where a test's database lives, to delete it afterwards.
enum Database {
    File(String),
    /// The server's URL and the database's name.
    Server(String, String),
}

impl Cluster {
    /// Run `work` on instance `i`, as a request to that server would.
    pub async fn on<T>(&self, i: usize, work: impl AsyncFnOnce() -> T) -> T {
        self.apps[i % self.apps.len()].scope(work).await
    }

    /// Every result of `work`, run once for each of `n` requests, spread over the servers, all
    /// at once.
    pub async fn race<T: Send + 'static>(
        &self,
        n: usize,
        work: impl Fn(usize) -> Pin<Box<dyn Future<Output = T> + Send>>,
    ) -> Vec<T> {
        let tasks: Vec<_> = (0..n)
            .map(|i| {
                let app = self.apps[i % self.apps.len()].clone();
                let job = work(i);
                tokio::spawn(async move { app.scope(async || job.await).await })
            })
            .collect();
        let mut results = Vec::with_capacity(n);
        for task in tasks {
            results.push(task.await.expect("a request panicked"));
        }
        results
    }
}

impl Drop for Cluster {
    fn drop(&mut self) {
        match &self.database {
            Database::File(file) => {
                for suffix in ["", "-wal", "-shm"] {
                    let _ = std::fs::remove_file(format!("{file}{suffix}"));
                }
            }
            // A runtime of its own, as `Drop` can't await, connected to the server's own
            // database, as a database can't be dropped from inside it.
            Database::Server(server, name) => {
                let (server, name) = (server.clone(), name.clone());
                let dropped = std::thread::spawn(move || {
                    let (maintenance, sql) = if server.starts_with("postgres") {
                        (
                            "postgres",
                            format!("DROP DATABASE IF EXISTS \"{name}\" WITH (FORCE)"),
                        )
                    } else {
                        ("mysql", format!("DROP DATABASE IF EXISTS `{name}`"))
                    };
                    let app = app()
                        .with_env("DATABASE_URL", format!("{server}/{maintenance}"))
                        .create();
                    let runtime = tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                        .expect("a runtime to drop the database");
                    runtime.block_on(app.scope(async || {
                        db::default_connection()?
                            .query(db::AssertSqlSafe(sql))
                            .statement()
                            .await
                    }))
                });
                if let Ok(Err(error)) = dropped.join() {
                    eprintln!("couldn't drop the test database: {error}");
                }
            }
        }
    }
}

static DATABASES: AtomicU64 = AtomicU64::new(0);

/// A new database's URL: a file for SQLite, or a database on `TEST_DATABASE_URL`'s server.
fn new_database() -> (String, Database) {
    let name = format!(
        "shop_{}_{}",
        std::process::id(),
        DATABASES.fetch_add(1, Ordering::Relaxed)
    );
    match std::env::var("TEST_DATABASE_URL") {
        Ok(url) => {
            let (server, _) = url
                .rsplit_once('/')
                .expect("TEST_DATABASE_URL names a database");
            (
                format!("{server}/{name}"),
                Database::Server(server.to_owned(), name),
            )
        }
        Err(_) => {
            let file = std::env::temp_dir().join(format!("{name}.sqlite"));
            let file = file.to_string_lossy().into_owned();
            (
                format!("sqlite://{file}?mode=rwc&journal_mode=wal&busy_timeout=20000"),
                Database::File(file),
            )
        }
    }
}

/// `n` instances on a new, migrated database, with the shop's provider and a fake gateway.
pub async fn cluster(n: usize) -> Cluster {
    cluster_of(n, |provider| provider).await
}

/// `n` instances on a new, migrated database, with the provider `configure` makes of one with a
/// fake gateway, and with the test user under the `organization` and `rewards` features.
pub async fn cluster_of(
    n: usize,
    configure: impl Fn(ShopServiceProvider) -> ShopServiceProvider,
) -> Cluster {
    cluster_with(n, &[], configure).await
}

/// `n` instances as [`cluster`] makes them, with the settings `envs` names too, as in
/// `[("SHOP_LATE_PAYMENTS", "keep")]`.
pub async fn cluster_with_env(n: usize, envs: &[(&str, &str)]) -> Cluster {
    cluster_with(n, envs, |provider| provider).await
}

async fn cluster_with(
    n: usize,
    envs: &[(&str, &str)],
    configure: impl Fn(ShopServiceProvider) -> ShopServiceProvider,
) -> Cluster {
    let (url, database) = new_database();
    let gateway = FakeGateway::new();
    let apps: Vec<Application> = (0..n)
        .map(|_| {
            let provider = configure(features(
                ShopServiceProvider::new().gateway(gateway.clone()),
            ));
            app()
                .with_envs([
                    ("DATABASE_URL", url.as_str()),
                    ("DB_MAX_CONNECTIONS", "4"),
                    ("SHOP_STRIPE_WEBHOOK_SECRET", WEBHOOK_SECRET),
                    ("INVOICES_SELLER_NAME", "Test Shop"),
                ])
                .with_envs(envs.iter().copied())
                .with_providers(|providers| {
                    providers.add(provider);
                })
                .create()
        })
        .collect();
    apps[0]
        .command("migrate:fresh --force")
        .await
        .assert_successful();
    Cluster {
        apps,
        gateway,
        database,
    }
}

/// Boot one instance as [`cluster`] makes them, with the settings `envs` names too, on no
/// database: what its providers' boot checks say.
pub async fn boot_with_env(envs: &[(&str, &str)]) -> laravel::Result<()> {
    let provider = features(ShopServiceProvider::new().gateway(FakeGateway::new()));
    app()
        .with_envs([
            ("SHOP_STRIPE_WEBHOOK_SECRET", WEBHOOK_SECRET),
            ("INVOICES_SELLER_NAME", "Test Shop"),
        ])
        .with_envs(envs.iter().copied())
        .with_providers(|providers| {
            providers.add(provider);
        })
        .create()
        .boot()
        .await
}

/// An app with the test file's own `#[listener]`s.
fn app() -> ApplicationBuilder {
    Application::configure()
        .for_testing(env!("CARGO_MANIFEST_DIR"))
        .with_events(|events, _| {
            events.discover(env!("CARGO_CRATE_NAME"));
        })
}

/// The providers the `organization`, `invoices` and `rewards` features need, for the test user.
fn features(provider: ShopServiceProvider) -> ShopServiceProvider {
    #[cfg(feature = "invoices")]
    let provider = provider.invoices::<User>(laravel_invoices::InvoicesServiceProvider::new());
    #[cfg(feature = "organization")]
    let provider =
        provider.organization(laravel_organization::OrganizationServiceProvider::<User>::new());
    #[cfg(feature = "rewards")]
    let provider = provider.rewards::<User>(
        "purchase",
        laravel_rewards::RewardsServiceProvider::new()
            .rule(laravel_rewards::Rule::new("purchase").points(10)),
    );
    provider
}

/// The app's customer, for the `organization`, `invoices` and `rewards` features.
#[cfg(any(feature = "organization", feature = "invoices", feature = "rewards"))]
#[laravel::model::model]
#[derive(laravel::auth::Authenticatable)]
pub struct User {
    pub id: i64,
    pub name: String,
    pub email: String,
    #[serde(skip)]
    pub password: laravel::hash::PasswordHash,
    #[serde(skip)]
    pub remember_token: Option<laravel::auth::RememberToken>,
}

#[cfg(feature = "organization")]
impl laravel_organization::HasOrganizations for User {}

#[cfg(feature = "invoices")]
impl laravel_invoices::HasInvoices for User {}

#[cfg(feature = "rewards")]
impl laravel_rewards::HasPoints for User {}

/// `n` servers whose orders earn a point a dollar.
#[cfg(feature = "rewards")]
pub async fn per_dollar(n: usize) -> Cluster {
    cluster_of(n, |provider| {
        let rule = laravel_rewards::Rule::new("purchase").per(usd("1.00"), 1);
        provider.rewards::<User>(
            "purchase",
            laravel_rewards::RewardsServiceProvider::new().rule(rule),
        )
    })
    .await
}

/// A new customer's id, in a users table like the app's, named as `email` before its `@`.
#[cfg(any(feature = "invoices", feature = "rewards"))]
pub async fn customer(email: &str) -> laravel::Result<i64> {
    let connection = db::default_connection()?;
    if !connection.schema().has_table("users").await? {
        connection
            .schema()
            .create("users", |table| {
                table.id();
                table.string("name");
                table.string("email");
                table.string("password");
                table.string("remember_token").nullable();
            })
            .await?;
    }
    db::table("users")
        .insert_get_id(
            db::values! { name: email.split('@').next(), email: email, password: "unused" },
            "id",
        )
        .await
}

/// The customer's points.
#[cfg(feature = "rewards")]
pub async fn points(customer: i64) -> laravel::Result<i64> {
    use laravel_rewards::HasPoints as _;

    let user: Option<User> = User::query().filter(User::id.eq(customer)).first().await?;
    user.expect("the customer").points().await
}

pub fn usd(amount: &str) -> Money {
    Money::of(amount, "USD").unwrap()
}

/// User `user`'s cart, with two shirts at 19.00 in it.
pub async fn shirts(user: i64) -> Cart {
    let mut cart = Cart::for_user(user).await.unwrap();
    cart.add(&Item::new("SHIRT", "Shirt", usd("19.00")), 2)
        .await
        .unwrap();
    cart
}

/// User `user`'s two shirts, checked out: 38.00 to pay.
pub async fn checkout(user: i64) -> ShopCheckout {
    Shop::checkout(&shirts(user).await)
        .email("ada@example.com")
        .await
        .unwrap()
}

pub fn session_id(checkout: &ShopCheckout) -> String {
    checkout.payment.session_id.clone().unwrap()
}

pub async fn reload(order: &Order) -> Order {
    Order::find_by_number(&order.number).await.unwrap()
}

/// The order's latest payment.
pub async fn payment(order: &Order) -> ShopPayment {
    ShopPayment::for_order(order).await.unwrap().unwrap()
}

/// The order's refunds, oldest first.
pub async fn refunds(order: &Order) -> Vec<ShopRefund> {
    ShopRefund::query()
        .filter(
            ShopRefund::order_id.eq(order.id)
                & ShopRefund::organization_id.eq(order.organization_id),
        )
        .order_by(ShopRefund::id.asc())
        .get()
        .await
        .unwrap()
}

/// The order placed with laravel-orders and paid at its checkout through `app`'s webhook, with
/// `tax` on top as Stripe Tax adds it: an order a cart can't make, such as one with a billing
/// address, is paid this way.
#[cfg(feature = "stripe")]
pub async fn paid(app: &Application, order: laravel_orders::NewOrder, tax: &str) -> Order {
    let order = Order::place(order).await.unwrap();
    let checkout = Shop::resume(&order).await.unwrap();
    (app.stripe_webhook(StripeEvent::paid(&checkout).tax(usd(tax)))
        .await)
        .assert_ok();
    reload(&order).await
}

/// Each `E` in laravel-orders' outbox, in the order they happened.
pub async fn recorded<E: OrderEvent + DeserializeOwned>() -> laravel::Result<Vec<E>> {
    let payloads: Vec<String> = db::table("orders_outbox")
        .filter(col("name").eq(E::NAME))
        .order_by("id")
        .pluck("payload")
        .await?;
    payloads
        .iter()
        .map(|payload| Ok(serde_json::from_str(payload)?))
        .collect()
}

/// Every waiting order and shop event published, as the `orders:outbox` and `shop:outbox` ticks
/// do, or the first listener's error: each outbox keeps it on the row and carries on.
pub async fn delivered() -> laravel::Result<()> {
    Outbox::publish().await?;
    laravel_shop::Outbox::publish().await?;
    for outbox in ["orders_outbox", "shop_outbox"] {
        let errors: Vec<String> = db::table(outbox)
            .filter(col("last_error").is_not_null())
            .pluck("last_error")
            .await?;
        if let Some(error) = errors.into_iter().next() {
            return Err(laravel::Error::msg(error));
        }
    }
    Ok(())
}

/// The refund failed by the gateway, twice, and the shop's outbox published: then its
/// `RefundFailed` heard again.
#[cfg(feature = "stripe")]
pub async fn failed(shop: &Cluster, refund: &ShopRefund) {
    for _ in 0..2 {
        (shop.apps[0]
            .stripe_webhook(StripeEvent::refund_failed(refund))
            .await)
            .assert_ok();
    }
    shop.apps[0].tick("shop:outbox").await.unwrap();
    shop.on(0, async || -> laravel::Result<()> {
        let payloads: Vec<String> = db::table("shop_outbox")
            .filter(col("name").eq("RefundFailed"))
            .pluck("payload")
            .await?;
        for payload in payloads {
            laravel::event::dispatch(serde_json::from_str::<laravel_shop::RefundFailed>(
                &payload,
            )?)
            .await?;
        }
        Ok(())
    })
    .await
    .unwrap();
}

/// Every paid and refunded event heard again, as when a server stops before the outbox marks it
/// published.
pub async fn delivered_again() -> laravel::Result<()> {
    for paid in recorded::<OrderPaid>().await? {
        laravel::event::dispatch(paid).await?;
    }
    for refunded in recorded::<OrderRefunded>().await? {
        laravel::event::dispatch(refunded).await?;
    }
    Ok(())
}

/// The fake gateway, with every session just paid and its webhook still on the way: retrieving
/// one says it's paid, and closing it fails, as Stripe's do.
pub struct JustPaid(pub FakeGateway);

#[laravel_shop::async_trait]
impl PaymentGateway for JustPaid {
    fn name(&self) -> &str {
        self.0.name()
    }

    async fn create_checkout(&self, request: &CheckoutRequest) -> laravel::Result<GatewaySession> {
        self.0.create_checkout(request).await
    }

    async fn retrieve_checkout(&self, session_id: &str) -> laravel::Result<Option<PaymentEvent>> {
        self.0.retrieve_checkout(session_id).await?;
        let sessions = self.0.sessions();
        let session = sessions.iter().find(|session| session.id == session_id);
        let session = session.expect("retrieve_checkout found it");
        Ok(Some(PaymentEvent::Paid {
            session_id: session.id.clone(),
            payment_id: Some(format!("pi_fake_{}", session.id)),
            order_id: Some(session.order_id),
            attempt: Some(session.attempt),
            total: session.total,
            tax: Money::zero(session.total.currency).unwrap(),
        }))
    }

    async fn expire_checkout(&self, _: &str) -> laravel::Result<()> {
        Err(Error::SessionPaid.into())
    }

    async fn refund(
        &self,
        payment: &ShopPayment,
        amount: &Money,
        idempotency_key: &str,
    ) -> laravel::Result<String> {
        self.0.refund(payment, amount, idempotency_key).await
    }
}

/// `seconds` from now, by the app's clock.
pub fn from_now(seconds: i64) -> Timestamp {
    laravel::now().timestamp() + SignedDuration::from_secs(seconds)
}

/// The order's rows of `table`, by its `key` column, to move their times. The shop's clock is
/// the database's, and `laravel_shop::testing::travel` moves only its leases and retries, so
/// moving an expiry is the one write a test makes.
pub fn rows(table: &str, key: &str, order: &Order) -> db::Builder {
    db::table(table)
        .filter(col(key).eq(order.id) & col("organization_id").eq(order.organization_id))
}

/// The package's error inside a `laravel::Error`, or a panic naming the error that isn't one.
pub fn error(error: &laravel::Error) -> Error {
    Error::from_laravel(error)
        .cloned()
        .unwrap_or_else(|| panic!("not the package's error: {error}"))
}
