use std::fmt;
use std::str::FromStr;
use std::sync::Arc;

use laravel::config::{Config, Env, Section};
use laravel::container::{Container, Registrar};
use laravel::foundation::ServiceProvider;
use laravel::http::{IntoResponse, Json};
use laravel::time::{ExactDuration, ToSpan};
use laravel_cart::CartServiceProvider;
use laravel_discount::DiscountServiceProvider;
use laravel_inventory::InventoryServiceProvider;
use laravel_orders::OrdersServiceProvider;
use laravel_shipping_calculator::ShippingServiceProvider;

use crate::events::outbox;
use crate::http::{fake_checkout, return_pages};
use crate::payments::fake::CHECKOUT;
use crate::{Error, FakeGateway, PaymentGateway, console, models};

laravel::db::migrations!(pub(crate) fn migrations = "database/migrations");

/// Where Stripe posts its events: give this path, on the app's URL, to the endpoint in Stripe's
/// dashboard.
#[cfg(feature = "stripe")]
pub(crate) const WEBHOOK: &str = "/shop/stripe/webhook";

/// Registers the shop, in place of the store crates' own providers: laravel-organization with
/// the feature, then laravel-inventory, laravel-discount, laravel-shipping-calculator,
/// laravel-cart, laravel-orders, laravel-invoices and laravel-rewards with their features, each
/// with its migrations, routes and commands; then the shop's tables, the Stripe webhook at
/// `/shop/stripe/webhook`, the return pages, and `shop:sweep` every minute. It renders the shop's
/// refusals as JSON for a request that expects it. Booting fails, with an error that names what to
/// fix, for a setting that's wrong, or for the fake gateway in production.
///
/// ```no_run
/// use laravel::Application;
/// use laravel_shop::prelude::*;
///
/// let app = Application::configure().with_providers(|providers| {
///     providers.add(ShopServiceProvider::new());
/// });
/// # let _ = app;
/// ```
#[derive(Clone, Default)]
pub struct ShopServiceProvider {
    inventory: InventoryServiceProvider,
    discount: DiscountServiceProvider,
    shipping: ShippingServiceProvider,
    cart: CartServiceProvider,
    orders: OrdersServiceProvider,
    #[cfg(feature = "organization")]
    organization: Option<Arc<dyn Sibling>>,
    #[cfg(feature = "invoices")]
    invoices: Option<Invoicing>,
    #[cfg(feature = "rewards")]
    rewards: Option<Rewarding>,
    gateway: Option<Arc<dyn PaymentGateway>>,
    /// The gateway, when it's a fake, which its checkout page and tests resolve.
    fake: Option<FakeGateway>,
}

impl ShopServiceProvider {
    /// The provider, with each store crate's provider as its `new()` makes it, and Stripe when
    /// `STRIPE_SECRET` is set, else a [`FakeGateway`].
    ///
    /// ```
    /// let provider = laravel_shop::ShopServiceProvider::new();
    /// ```
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// laravel-cart's provider, such as with the app's buyables and user type.
    ///
    /// ```
    /// use laravel_cart::CartServiceProvider;
    /// use laravel_shop::ShopServiceProvider;
    ///
    /// let provider = ShopServiceProvider::new().cart(CartServiceProvider::new());
    /// ```
    #[must_use]
    pub fn cart(mut self, cart: CartServiceProvider) -> Self {
        self.cart = cart;
        self
    }

    /// laravel-inventory's provider.
    ///
    /// ```
    /// use laravel_inventory::InventoryServiceProvider;
    /// use laravel_shop::ShopServiceProvider;
    ///
    /// let provider = ShopServiceProvider::new().inventory(InventoryServiceProvider::new());
    /// ```
    #[must_use]
    pub fn inventory(mut self, inventory: InventoryServiceProvider) -> Self {
        self.inventory = inventory;
        self
    }

    /// laravel-discount's provider.
    ///
    /// ```
    /// use laravel_discount::DiscountServiceProvider;
    /// use laravel_shop::ShopServiceProvider;
    ///
    /// let provider = ShopServiceProvider::new().discount(DiscountServiceProvider::new());
    /// ```
    #[must_use]
    pub fn discount(mut self, discount: DiscountServiceProvider) -> Self {
        self.discount = discount;
        self
    }

    /// laravel-shipping-calculator's provider, such as with a driver of the app's.
    ///
    /// ```
    /// use laravel_shipping_calculator::ShippingServiceProvider;
    /// use laravel_shop::ShopServiceProvider;
    ///
    /// let provider = ShopServiceProvider::new().shipping(ShippingServiceProvider::new());
    /// ```
    #[must_use]
    pub fn shipping(mut self, shipping: ShippingServiceProvider) -> Self {
        self.shipping = shipping;
        self
    }

    /// laravel-orders' provider, such as with the app's order numbers.
    ///
    /// ```
    /// use laravel_orders::OrdersServiceProvider;
    /// use laravel_shop::ShopServiceProvider;
    ///
    /// let provider = ShopServiceProvider::new()
    ///     .orders(OrdersServiceProvider::new().numbers(|n| format!("WEB-{:05}", n.sequence)));
    /// ```
    #[must_use]
    pub fn orders(mut self, orders: OrdersServiceProvider) -> Self {
        self.orders = orders;
        self
    }

    /// laravel-organization's provider, with the app's user type. The `organization` feature
    /// needs it: booting fails without it.
    ///
    /// ```no_run
    /// use laravel_organization::OrganizationServiceProvider;
    /// use laravel_shop::ShopServiceProvider;
    /// # use laravel::model::model;
    /// # #[model] #[derive(laravel::auth::Authenticatable)] pub struct User { pub id: i64, pub email: String, #[serde(skip)] pub password: laravel::hash::PasswordHash, #[serde(skip)] pub remember_token: Option<laravel::auth::RememberToken> }
    /// # impl laravel_organization::HasOrganizations for User {}
    ///
    /// let provider = ShopServiceProvider::new().organization(OrganizationServiceProvider::<User>::new());
    /// ```
    #[cfg(feature = "organization")]
    #[must_use]
    pub fn organization<U>(
        mut self,
        organization: laravel_organization::OrganizationServiceProvider<U>,
    ) -> Self
    where
        U: laravel_organization::HasOrganizations + laravel::auth::Authenticatable,
    {
        self.organization = Some(Arc::new(organization));
        self
    }

    /// laravel-invoices' provider, and the app's user type, a `U`: a paid order gets an invoice
    /// made out to its customer, so `user.invoices()` finds it, and each refund a credit note
    /// once its money has gone. The `invoices` feature needs it: booting fails without it.
    ///
    /// ```no_run
    /// use laravel::model::model;
    /// use laravel_invoices::{HasInvoices, InvoicesServiceProvider};
    /// use laravel_shop::ShopServiceProvider;
    ///
    /// #[model]
    /// pub struct User {
    ///     pub id: i64,
    ///     pub name: String,
    ///     pub email: String,
    /// }
    ///
    /// impl HasInvoices for User {}
    ///
    /// let provider = ShopServiceProvider::new().invoices::<User>(InvoicesServiceProvider::new());
    /// ```
    #[cfg(feature = "invoices")]
    #[must_use]
    pub fn invoices<U: laravel_invoices::HasInvoices>(
        mut self,
        invoices: laravel_invoices::InvoicesServiceProvider,
    ) -> Self {
        self.invoices = Some(Invoicing {
            provider: invoices,
            listen: crate::integrations::invoices::register::<U>,
        });
        self
    }

    /// laravel-rewards' provider, and the rule a paid order earns for its customer, a `U`; a
    /// refund takes its share back. The `rewards` feature needs it: booting fails without it.
    /// Don't also turn on laravel-rewards' own `invoices` earning, or an order earns twice.
    ///
    /// ```no_run
    /// use laravel::model::model;
    /// use laravel_rewards::{HasPoints, RewardsServiceProvider, Rule};
    /// use laravel_shop::ShopServiceProvider;
    ///
    /// #[model]
    /// pub struct User {
    ///     pub id: u64,
    ///     pub email: String,
    /// }
    ///
    /// impl HasPoints for User {}
    ///
    /// let rewards = RewardsServiceProvider::new().rule(Rule::new("purchase").points(10));
    /// let provider = ShopServiceProvider::new().rewards::<User>("purchase", rewards);
    /// ```
    #[cfg(feature = "rewards")]
    #[must_use]
    pub fn rewards<U: laravel_rewards::HasPoints>(
        mut self,
        rule: impl Into<String>,
        rewards: laravel_rewards::RewardsServiceProvider,
    ) -> Self {
        self.rewards = Some(Rewarding {
            provider: rewards,
            rule: rule.into(),
            listen: crate::integrations::rewards::register::<U>,
        });
        self
    }

    /// Takes payments through `gateway`, in place of Stripe or the fake: such as a
    /// [`FakeGateway`] a test keeps to see what it was asked.
    ///
    /// ```
    /// use laravel_shop::prelude::*;
    ///
    /// let fake = FakeGateway::new();
    /// let provider = ShopServiceProvider::new().gateway(fake.clone());
    /// ```
    #[must_use]
    pub fn gateway(mut self, gateway: impl PaymentGateway) -> Self {
        self.fake = (&gateway as &dyn std::any::Any)
            .downcast_ref::<FakeGateway>()
            .cloned();
        self.gateway = Some(Arc::new(gateway));
        self
    }
}

impl fmt::Debug for ShopServiceProvider {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ShopServiceProvider")
            .field("cart", &self.cart)
            .field("shipping", &self.shipping)
            .field("orders", &self.orders)
            .field(
                "gateway",
                &self.gateway.as_ref().map(|gateway| gateway.name()),
            )
            .finish_non_exhaustive()
    }
}

impl ServiceProvider for ShopServiceProvider {
    fn config(&self, config: &mut Config, env: &Env) {
        #[cfg(feature = "organization")]
        if let Some(organization) = &self.organization {
            organization.config(config, env);
        }
        self.inventory.config(config, env);
        self.discount.config(config, env);
        self.shipping.config(config, env);
        self.cart.config(config, env);
        self.orders.config(config, env);
        #[cfg(feature = "invoices")]
        if let Some(invoices) = &self.invoices {
            invoices.provider.config(config, env);
        }
        #[cfg(feature = "rewards")]
        if let Some(rewards) = &self.rewards {
            rewards.provider.config(config, env);
        }
        config.discover(env!("CARGO_CRATE_NAME"), env);
    }

    fn register(&self, app: &mut Registrar) {
        #[cfg(feature = "organization")]
        if let Some(organization) = &self.organization {
            organization.register(app);
        }
        self.inventory.register(app);
        self.discount.register(app);
        self.shipping.register(app);
        self.cart.register(app);
        self.orders.register(app);
        #[cfg(feature = "invoices")]
        if let Some(invoices) = &self.invoices {
            invoices.provider.register(app);
            (invoices.listen)(app);
        }
        #[cfg(feature = "rewards")]
        if let Some(rewards) = &self.rewards {
            rewards.provider.register(app);
            (rewards.listen)(app, &rewards.rule);
        }

        app.migrations().add(migrations());
        // A refusal tells a JSON client what it is and why, in plain words, and leaves the
        // developer's message, which names the calls to make, to the log.
        app.errors().render(|refusal: &Error, request, status| {
            if status.is_server_error() {
                return None;
            }
            let message = refusal.to_string().replace(char::is_control, " ");
            tracing::debug!(error = refusal.code(), "{message}");
            request
                .expects_json()
                .then(|| (status, Json(refusal.body())).into_response())
        });
        if let Some(fake) = &self.fake {
            app.instance(fake.clone());
        }
        let gateway = self.gateway.clone().unwrap_or_else(|| default_gateway(app));
        // The fake's checkout page, so a server without Stripe's keys takes payments. Never in
        // production, where boot refuses the fake.
        if gateway.name() == "fake" && !app.config().app.env.is_production() {
            app.routing().routes(|route| {
                let page = format!("{CHECKOUT}/{{session}}");
                route.get(&page, fake_checkout::show);
                route.post(&format!("{page}/pay"), fake_checkout::pay);
                route.post(&format!("{page}/cancel"), fake_checkout::cancel);
            });
        }
        app.instance_as::<dyn PaymentGateway>(gateway);
        // Outside the `web` group: Stripe sends no session and no CSRF token.
        #[cfg(feature = "stripe")]
        app.routing().routes(|route| {
            route.post(WEBHOOK, crate::http::stripe_webhook);
        });
        return_pages::register(app);
        models::checkout::register(app);
        app.ticks()
            .every(1.second(), async || {
                outbox::Outbox::publish().await.map(drop)
            })
            .name("shop:outbox");
        console::register(app);
    }

    async fn boot(&self, app: &Container) -> laravel::Result<()> {
        #[cfg(feature = "organization")]
        let Some(organization) = &self.organization else {
            return Err(Error::config(
                "ShopServiceProvider",
                "has the `organization` feature but no organization provider: give it .organization(OrganizationServiceProvider::<User>::new())",
            )
            .into());
        };
        #[cfg(feature = "organization")]
        organization.boot(app).await?;
        self.inventory.boot(app).await?;
        self.discount.boot(app).await?;
        self.shipping.boot(app).await?;
        self.cart.boot(app).await?;
        self.orders.boot(app).await?;
        #[cfg(feature = "invoices")]
        {
            let Some(invoices) = &self.invoices else {
                return Err(Error::config(
                    "ShopServiceProvider",
                    "has the `invoices` feature but no invoices provider: give it .invoices::<User>(InvoicesServiceProvider::new())",
                )
                .into());
            };
            invoices.provider.boot(app).await?;
        }
        // With organizations, each one is its orders' seller.
        #[cfg(all(feature = "invoices", not(feature = "organization")))]
        {
            let invoices = app.config().section::<laravel_invoices::InvoicesConfig>();
            if (invoices.seller_name.as_deref()).is_none_or(|name| name.trim().is_empty()) {
                return Err(Error::config(
                    "INVOICES_SELLER_NAME",
                    "isn't set, so no paid order could be invoiced: set it and the other INVOICES_SELLER_* settings to the shop's details",
                )
                .into());
            }
        }
        #[cfg(feature = "rewards")]
        {
            let Some(rewards) = &self.rewards else {
                return Err(Error::config(
                    "ShopServiceProvider",
                    "has the `rewards` feature but no rewards provider: give it .rewards::<User>(\"purchase\", RewardsServiceProvider::new().rule(Rule::new(\"purchase\").points(10)))",
                )
                .into());
            };
            rewards.provider.boot(app).await?;
        }

        let config = app.config().section::<ShopConfig>();
        config.check()?;
        let gateway = app.resolve::<dyn PaymentGateway>().await?;
        if gateway.name() == "fake" && app.config().app.env.is_production() {
            return Err(Error::config(
                "STRIPE_SECRET",
                "isn't set, so the shop would take payments with the fake gateway in production: set STRIPE_SECRET, or give ShopServiceProvider a gateway",
            )
            .into());
        }
        if gateway.name() == "stripe" && config.webhook_secret.is_none() {
            return Err(Error::config(
                "SHOP_STRIPE_WEBHOOK_SECRET",
                "isn't set, so no payment would be confirmed: give the signing secret, whsec_.., of the /shop/stripe/webhook endpoint in Stripe's dashboard",
            )
            .into());
        }
        Ok(())
    }
}

/// Stripe when `STRIPE_SECRET` is set, else a fake, which a test can resolve to see what it was
/// asked.
fn default_gateway(app: &mut Registrar) -> Arc<dyn PaymentGateway> {
    #[cfg(feature = "stripe")]
    if let Some(stripe) = crate::integrations::stripe::Stripe::from_config(app.config().section()) {
        return Arc::new(stripe);
    }
    let fake = FakeGateway::new();
    app.instance(fake.clone());
    Arc::new(fake)
}

/// A store crate's provider whose type the shop can't name, as `ServiceProvider` can't be a
/// `dyn` itself: laravel-organization's, generic over the app's user.
#[cfg(feature = "organization")]
trait Sibling: Send + Sync + 'static {
    fn config(&self, config: &mut Config, env: &Env);
    fn register(&self, app: &mut Registrar);
    fn boot<'a>(
        &'a self,
        app: &'a Container,
    ) -> std::pin::Pin<Box<dyn Future<Output = laravel::Result<()>> + Send + 'a>>;
}

#[cfg(feature = "organization")]
impl<U> Sibling for laravel_organization::OrganizationServiceProvider<U>
where
    U: laravel_organization::HasOrganizations + laravel::auth::Authenticatable,
{
    fn config(&self, config: &mut Config, env: &Env) {
        ServiceProvider::config(self, config, env);
    }

    fn register(&self, app: &mut Registrar) {
        ServiceProvider::register(self, app);
    }

    fn boot<'a>(
        &'a self,
        app: &'a Container,
    ) -> std::pin::Pin<Box<dyn Future<Output = laravel::Result<()>> + Send + 'a>> {
        Box::pin(ServiceProvider::boot(self, app))
    }
}

/// laravel-invoices' provider, and the listeners for the app's user type.
#[cfg(feature = "invoices")]
#[derive(Clone)]
struct Invoicing {
    provider: laravel_invoices::InvoicesServiceProvider,
    listen: fn(&mut Registrar),
}

/// laravel-rewards' provider, the rule a paid order earns, and the listeners for the app's user
/// type.
#[cfg(feature = "rewards")]
#[derive(Clone)]
struct Rewarding {
    provider: laravel_rewards::RewardsServiceProvider,
    rule: String,
    listen: fn(&mut Registrar, &str),
}

/// The shop's settings, read from these variables, then changed in code if the app likes:
///
/// | Variable | Default | What it sets |
/// | --- | --- | --- |
/// | `STRIPE_SECRET` | none | The secret key, `sk_..` or a restricted `rk_..`; none means the fake gateway |
/// | `SHOP_STRIPE_WEBHOOK_SECRET` | none | The webhook endpoint's signing secret, `whsec_..` |
/// | `STRIPE_WEBHOOK_TOLERANCE` | `300` | How old a signed event may be, in seconds: 1 to 3,600 |
/// | `STRIPE_API_BASE` | `https://api.stripe.com` | For stripe-mock or a proxy |
/// | `STRIPE_PREFIX` | none | Tags this app's sessions and idempotency keys, so apps can share an account |
/// | `SHOP_SUCCESS_URL` | `/` | Where a paid customer lands, with `?order={id}`: a path or an http(s) URL |
/// | `SHOP_CANCEL_URL` | `/` | Where a customer who left Stripe lands, with `?order={id}` |
/// | `SHOP_LATE_PAYMENTS` | `refund` | What a payment after its order expired or was cancelled gets: `refund` or `keep`. A second payment of an order already paid is refunded either way |
///
/// Boot refuses a setting that's wrong. Its `Debug` hides the secrets.
///
/// ```no_run
/// use laravel::Application;
/// use laravel_shop::prelude::*;
///
/// # fn example() {
/// Application::configure().with_config(|config, _env| {
///     let shop = config.section_mut::<ShopConfig>();
///     shop.success_url = "/orders/thanks".into();
///     shop.late_payments = LatePayments::Keep;
/// });
/// # }
/// ```
#[derive(Clone, Section)]
#[non_exhaustive]
pub struct ShopConfig {
    /// The secret key, `sk_..` or a restricted `rk_..`. Without it, the shop uses a
    /// [`FakeGateway`].
    #[env("STRIPE_SECRET")]
    pub secret: Option<String>,
    /// The webhook endpoint's signing secret, `whsec_..`.
    #[env("SHOP_STRIPE_WEBHOOK_SECRET")]
    pub webhook_secret: Option<String>,
    /// How old a signed event may be: 1 to 3,600 seconds.
    #[env("STRIPE_WEBHOOK_TOLERANCE", seconds, default = 300)]
    pub webhook_tolerance: ExactDuration,
    /// Stripe's API, for stripe-mock or a proxy.
    #[env("STRIPE_API_BASE", default = "https://api.stripe.com")]
    pub api_base: String,
    /// The app's own name on a Stripe account it shares with others, such as `eu`: it starts
    /// every idempotency key the shop sends, and the shop's sessions carry it as
    /// `metadata[shop_prefix]`, so the webhook ignores the other apps' events.
    #[env("STRIPE_PREFIX")]
    pub prefix: Option<String>,
    /// Where a paid customer lands, with `?order={id}`: a path, or an http(s) URL.
    #[env("SHOP_SUCCESS_URL", default = "/")]
    pub success_url: String,
    /// Where a customer who left Stripe's page lands, with `?order={id}`: a path, or an http(s)
    /// URL.
    #[env("SHOP_CANCEL_URL", default = "/")]
    pub cancel_url: String,
    /// What a payment after its order expired or was cancelled gets. A second payment of an
    /// order already paid is refunded whatever it says.
    #[env("SHOP_LATE_PAYMENTS", default = LatePayments::Refund)]
    pub late_payments: LatePayments,
}

impl ShopConfig {
    /// The settings as the app has them.
    pub(crate) fn current() -> Self {
        laravel::config().section::<Self>().clone()
    }

    /// The prefix, unless it's unset or empty.
    #[cfg(feature = "stripe")]
    pub(crate) fn prefix(&self) -> Option<&str> {
        self.prefix.as_deref().filter(|prefix| !prefix.is_empty())
    }

    /// The settings' error, if one is wrong.
    fn check(&self) -> Result<(), Error> {
        for (setting, url) in [
            ("SHOP_SUCCESS_URL", &self.success_url),
            ("SHOP_CANCEL_URL", &self.cancel_url),
        ] {
            let path = url.starts_with('/') && !url.starts_with("//");
            // Browsers read a backslash as a slash and drop tabs and newlines, so `/\evil.example`
            // and `/\t/evil.example` would go to another site.
            let misread = url.contains(|c: char| c == '\\' || c.is_whitespace() || c.is_control());
            if misread || !(path || url.starts_with("https://") || url.starts_with("http://")) {
                return Err(Error::config(
                    setting,
                    format!(
                        "is {url:?}: give a path such as /orders/thanks, or an http(s) URL such as https://example.com/orders/thanks"
                    ),
                ));
            }
        }
        let tolerance = self.webhook_tolerance.as_secs();
        if !(1..=3600).contains(&tolerance) {
            return Err(Error::config(
                "STRIPE_WEBHOOK_TOLERANCE",
                format!("is {tolerance}: give 1 to 3,600 seconds, such as 300"),
            ));
        }
        Ok(())
    }
}

impl fmt::Debug for ShopConfig {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let hidden = |secret: &Option<String>| secret.as_ref().map(|_| "[redacted]");
        formatter
            .debug_struct("ShopConfig")
            .field("secret", &hidden(&self.secret))
            .field("webhook_secret", &hidden(&self.webhook_secret))
            .field("webhook_tolerance", &self.webhook_tolerance)
            .field("api_base", &self.api_base)
            .field("prefix", &self.prefix)
            .field("success_url", &self.success_url)
            .field("cancel_url", &self.cancel_url)
            .field("late_payments", &self.late_payments)
            .finish()
    }
}

/// What a payment that comes after its order expired or was cancelled gets, as
/// `SHOP_LATE_PAYMENTS` names it. Either way its [`ShopPayment`](crate::ShopPayment) is
/// [`Late`](crate::ShopPaymentStatus::Late), the order stays as it was, and
/// [`OrderPaidLate`](crate::OrderPaidLate) fires. A second payment of an order another payment
/// paid is refunded either way, as keeping it would charge the customer twice.
///
/// ```
/// use laravel_shop::LatePayments;
///
/// assert_eq!("keep".parse::<LatePayments>(), Ok(LatePayments::Keep));
/// ```
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum LatePayments {
    /// Refunded in full through the gateway, once.
    #[default]
    Refund,
    /// Kept: the app decides, on `OrderPaidLate`, to ship it another way or refund it in the
    /// gateway's dashboard. It never keeps a double charge.
    Keep,
}

impl FromStr for LatePayments {
    type Err = String;

    fn from_str(choice: &str) -> Result<Self, Self::Err> {
        match choice {
            "refund" => Ok(Self::Refund),
            "keep" => Ok(Self::Keep),
            _ => Err(format!("{choice:?} isn't a choice: give refund or keep")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refuses_settings_that_are_wrong() {
        let config = ShopConfig::default;
        assert!(config().check().is_ok());
        assert_eq!(config().late_payments, LatePayments::Refund);

        let mut absolute = config();
        absolute.success_url = "https://example.com/thanks".into();
        absolute.cancel_url = "/checkout".into();
        assert!(absolute.check().is_ok());

        for url in [
            "thanks",
            "//evil.example",
            "/\\evil.example",
            "/\t/evil.example",
            "https://example.com/ thanks",
            "ftp://example.com",
            "",
        ] {
            let mut wrong = config();
            wrong.cancel_url = url.into();
            assert!(wrong.check().is_err(), "{url:?}");
        }
        let mut wrong = config();
        wrong.success_url = "javascript:alert(1)".into();
        assert_eq!(
            wrong.check().unwrap_err().to_string(),
            "SHOP_SUCCESS_URL is \"javascript:alert(1)\": give a path such as /orders/thanks, or an http(s) URL such as https://example.com/orders/thanks"
        );

        let mut tolerance = config();
        tolerance.webhook_tolerance = ExactDuration::default();
        assert_eq!(
            tolerance.check().unwrap_err().to_string(),
            "STRIPE_WEBHOOK_TOLERANCE is 0: give 1 to 3,600 seconds, such as 300"
        );
    }

    #[test]
    fn hides_the_secrets() {
        let config = ShopConfig {
            secret: Some("sk_test_hidden".into()),
            webhook_secret: Some("whsec_hidden".into()),
            ..ShopConfig::default()
        };
        let shown = format!("{config:?}");
        assert!(!shown.contains("hidden"), "{shown}");
        assert!(shown.contains("[redacted]"), "{shown}");
    }

    #[test]
    fn reads_each_late_payments_choice() {
        assert_eq!("refund".parse(), Ok(LatePayments::Refund));
        assert_eq!("keep".parse(), Ok(LatePayments::Keep));
        assert_eq!(
            "reopen".parse::<LatePayments>(),
            Err("\"reopen\" isn't a choice: give refund or keep".to_owned())
        );
    }
}
