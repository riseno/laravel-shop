//! Checkout: placing the order and opening its session, resuming it, and cancelling it unpaid.

use std::future::{Future, IntoFuture};
use std::pin::Pin;

use laravel::container::Registrar;
use laravel::db::{self, col, values};
use laravel::event::Event;
use laravel::model::{create, update};
use laravel_cart::{Cart, CartError as _, Checkout};
use laravel_currency::Money;
use laravel_orders::{Inbox, NewOrder, Order, OrderCancelled, PaymentStatus};

use crate::integrations::organization::{check_current, current_organization, in_organization};
use crate::models::clock;
use crate::payments::gateway;
use crate::{
    CheckoutRequest, Error, Shop, ShopCheckout, ShopError, ShopPayment, ShopPaymentStatus,
};

/// laravel-rust-client 0.3.0's `Client::new` timeouts, in seconds, which it doesn't export: the
/// whole request's and the connection's.
const CLIENT_TIMEOUT: i64 = 30;
const CLIENT_CONNECT: i64 = 10;

/// How long a checkout may still be waiting for the gateway's session, in seconds. A payment
/// without a session older than this gets a new attempt, with a new idempotency key, as Stripe
/// answers a key with its first answer, a failure too, for a day.
const STALE: i64 = CLIENT_TIMEOUT + CLIENT_CONNECT + 20;

/// The soonest a session may close, in seconds: Stripe's close 30 minutes after they open at the
/// soonest, and a payment may wait [`STALE`] for its session.
const SHORTEST: i64 = 32 * 60;

/// The latest a session may close, in seconds: Stripe's close within a day of opening.
const LONGEST: i64 = 24 * 60 * 60 - STALE;

impl Shop {
    /// Places the cart's order through laravel-orders, which closes the cart, and opens a checkout
    /// session for it with the gateway's tax: Stripe Checkout with Stripe Tax. The same cart
    /// checked out again, from a double click or a second server, gets the same order and
    /// session. So does a signed-in customer's empty cart, as a second tab's is once the first
    /// checked out, while the order of their latest checkout is still to pay.
    ///
    /// ```no_run
    /// use laravel_cart::Cart;
    /// use laravel_shop::prelude::*;
    ///
    /// # async fn example(cart: Cart) -> laravel::Result<()> {
    /// let checkout = Shop::checkout(&cart).email("ada@example.com").await?;
    /// # Ok(()) }
    /// ```
    pub fn checkout(cart: &Cart) -> PendingShopCheckout<'_> {
        PendingShopCheckout { cart, email: None }
    }

    /// The order's open session, to "continue to payment", or a new one after it expired.
    ///
    /// ```no_run
    /// use laravel_shop::prelude::*;
    ///
    /// # async fn example(order: laravel_orders::Order) -> laravel::Result<()> {
    /// let checkout = Shop::resume(&order).await?;
    /// # Ok(()) }
    /// ```
    ///
    /// # Errors
    ///
    /// [`Error::Invalid`](crate::Error::Invalid) for a paid order, laravel-orders' `Cancelled`
    /// for one cancelled or past its time to pay, its `NotFound` for another organization's, and
    /// [`Error::Gateway`](crate::Error::Gateway) when the gateway can't open a session: call it
    /// again.
    pub async fn resume(order: &Order) -> laravel::Result<ShopCheckout> {
        check_current(order)?;
        open(
            Order::find_by_number(&order.number).await?,
            "Shop::resume(&order)",
        )
        .await
    }

    /// Cancels an unpaid order: its session expires first, so it can't be paid after.
    ///
    /// ```no_run
    /// use laravel_shop::prelude::*;
    ///
    /// # async fn example(mut order: laravel_orders::Order) -> laravel::Result<()> {
    /// Shop::cancel(&mut order).because("Changed my mind").await?;
    /// # Ok(()) }
    /// ```
    pub fn cancel(order: &mut Order) -> PendingShopCancel<'_> {
        PendingShopCancel {
            order,
            reason: None,
        }
    }
}

/// A checkout, run when awaited. See [`Shop::checkout`].
#[derive(Debug)]
#[must_use = "a checkout does nothing until it's awaited"]
pub struct PendingShopCheckout<'a> {
    cart: &'a Cart,
    email: Option<String>,
}

impl PendingShopCheckout<'_> {
    /// The customer's email, for the receipt and the order.
    ///
    /// ```no_run
    /// # async fn example(cart: laravel_cart::Cart) -> laravel::Result<()> {
    /// let checkout = laravel_shop::Shop::checkout(&cart).email("ada@example.com").await?;
    /// # Ok(()) }
    /// ```
    pub fn email(mut self, email: impl Into<String>) -> Self {
        self.email = Some(email.into());
        self
    }
}

impl<'a> IntoFuture for PendingShopCheckout<'a> {
    type Output = laravel::Result<ShopCheckout>;
    type IntoFuture = Pin<Box<dyn Future<Output = Self::Output> + Send + 'a>>;

    /// # Errors
    ///
    /// laravel-cart's and laravel-orders' errors when the order can't be placed, such as
    /// `PricesChanged`, or `Empty` for an empty cart whose customer has no order still to pay,
    /// [`Error::Gateway`](crate::Error::Gateway) when the gateway can't open a session, which
    /// [`Shop::resume`] tries again, and [`Error::Invalid`](crate::Error::Invalid) once the cart's
    /// order is paid.
    fn into_future(self) -> Self::IntoFuture {
        Box::pin(async move {
            let email = self.email;
            let placed = self
                .cart
                .clone()
                .checkout(async move |checkout: Checkout| {
                    let order = NewOrder::from(checkout);
                    Order::place(match email {
                        Some(email) => order.email(email),
                        None => order,
                    })
                    .await
                })
                .await;
            // The cart's checked out already, by a double click or another server: its order.
            // A second tab's cart is a new one, empty: its customer's order still to pay.
            let order = match placed {
                Ok(order) => order,
                Err(error) => match Order::for_cart(self.cart).await? {
                    Some(order) => order,
                    None if error.is_empty() => match waiting(self.cart).await? {
                        Some(order) => order,
                        None => return Err(error),
                    },
                    None => return Err(error),
                },
            };
            open(order, "Shop::checkout(&cart)").await
        })
    }
}

/// An unpaid order's cancel, run when awaited. See [`Shop::cancel`].
#[derive(Debug)]
#[must_use = "a cancel does nothing until it's awaited"]
pub struct PendingShopCancel<'a> {
    order: &'a mut Order,
    reason: Option<String>,
}

impl PendingShopCancel<'_> {
    /// Why, for the order's history.
    ///
    /// ```no_run
    /// # async fn example(mut order: laravel_orders::Order) -> laravel::Result<()> {
    /// laravel_shop::Shop::cancel(&mut order).because("Changed my mind").await?;
    /// # Ok(()) }
    /// ```
    pub fn because(mut self, reason: impl Into<String>) -> Self {
        self.reason = Some(reason.into());
        self
    }
}

impl<'a> IntoFuture for PendingShopCancel<'a> {
    type Output = laravel::Result<Order>;
    type IntoFuture = Pin<Box<dyn Future<Output = Self::Output> + Send + 'a>>;

    /// # Errors
    ///
    /// [`Error::SessionPaid`](crate::Error::SessionPaid) when the session was just paid, so the
    /// order wasn't cancelled, [`Error::Invalid`](crate::Error::Invalid) for a paid order,
    /// [`Error::Gateway`](crate::Error::Gateway) when the gateway can't close the session, and
    /// laravel-orders' errors, such as `Cancelled` once it's cancelled or `NotFound` for another
    /// organization's order.
    fn into_future(self) -> Self::IntoFuture {
        Box::pin(async move {
            check_current(self.order)?;
            if self.order.payment_status != PaymentStatus::Pending {
                return Err(Error::Invalid {
                    reason: "This order has been paid: refund it instead.".into(),
                    message: "Shop::cancel(&mut order) was given a paid order: refund it with Shop::refund(&mut order) instead".into(),
                }
                .into());
            }
            close(self.order.id, self.order.organization_id).await?;
            let cancel = self.order.cancel();
            match self.reason {
                Some(reason) => cancel.because(reason).await,
                None => cancel.await,
            }
        })
    }
}

/// Whether the order is past its time to pay, so expired, though `orders:expire` hasn't run yet.
async fn overdue(order: &Order) -> laravel::Result<bool> {
    Order::query()
        .filter(
            Order::id.eq(order.id)
                & Order::organization_id.eq(order.organization_id)
                & Order::expires_at.expr().le(clock::now()?),
        )
        .exists()
        .await
}

/// The order of the cart's customer's latest checkout in the current organization, with its
/// lines, while it's still to pay. A guest's closed cart can't be found again.
async fn waiting(cart: &Cart) -> laravel::Result<Option<Order>> {
    let Some(customer) = &cart.user_id else {
        return Ok(None);
    };
    let latest = Order::query()
        .filter(
            Order::organization_id.eq(current_organization())
                & Order::customer_id.eq(customer.as_str())
                & Order::cart_id.is_not_null(),
        )
        .order_by(Order::id.desc())
        .first()
        .await?;
    match latest {
        Some(order)
            if order.payment_status == PaymentStatus::Pending
                && !order.is_cancelled()
                && !overdue(&order).await? =>
        {
            Order::find_for(customer, order.id).await.map(Some)
        }
        _ => Ok(None),
    }
}

/// The order's checkout: its open session, or a new one. `call` names the caller in errors.
async fn open(order: Order, call: &str) -> laravel::Result<ShopCheckout> {
    let paid = || -> laravel::Error {
        Error::Invalid {
            reason: "This order has already been paid.".into(),
            message: format!(
                "{call} found order {} paid: show its receipt instead",
                order.number
            ),
        }
        .into()
    };
    if order.payment_status != PaymentStatus::Pending {
        return Err(paid());
    }
    if order.is_cancelled() || overdue(&order).await? {
        return Err(laravel_orders::Error::Cancelled.into());
    }
    let mut payment = match ShopPayment::for_order(&order).await? {
        Some(latest) if latest.status == ShopPaymentStatus::Paid => return Err(paid()),
        Some(latest) => {
            if usable(&latest).await? {
                latest
            } else {
                attempt(&order, latest.attempt + 1).await?
            }
        }
        None => attempt(&order, 1).await?,
    };
    if payment.session_id.is_none() {
        let base = laravel::config().app.url.trim_end_matches('/').to_owned();
        let request = CheckoutRequest {
            order: order.clone(),
            lines: order.lines.iter().cloned().collect(),
            attempt: payment.attempt,
            success_url: format!("{base}/shop/checkout/success?session_id={{CHECKOUT_SESSION_ID}}"),
            cancel_url: format!("{base}/shop/checkout/cancel?order={}", order.id),
            idempotency_key: format!("shop-order-{}-checkout-{}", order.id, payment.attempt),
            expires_at: payment.expires_at,
            email: payment.email.clone(),
        };
        let session = gateway().await?.create_checkout(&request).await?;
        update!(ShopPayment::query().filter(
            ShopPayment::id.eq(payment.id) & ShopPayment::organization_id.eq(payment.organization_id)
        ) {
            session_id: &session.id,
            url: &session.url,
        })
        .await?;
        payment.session_id = Some(session.id);
        payment.url = Some(session.url);
    }
    let url = payment.url.clone().unwrap_or_default();
    Ok(ShopCheckout {
        order,
        payment,
        url,
    })
}

/// Whether the checkout can go on with the payment: it's open, and so is its session, or it's
/// still waiting for one.
async fn usable(payment: &ShopPayment) -> laravel::Result<bool> {
    if payment.status != ShopPaymentStatus::Open {
        return Ok(false);
    }
    let open = match payment.session_id {
        Some(_) => ShopPayment::expires_at.expr().gt(clock::now()?),
        None => ShopPayment::created_at.expr().gt(clock::later(-STALE)?),
    };
    ShopPayment::query()
        .filter(
            ShopPayment::id.eq(payment.id)
                & ShopPayment::organization_id.eq(payment.organization_id)
                & open,
        )
        .exists()
        .await
}

/// The order's payment for checkout attempt `n`, once though servers race to make it. Its
/// session closes when the order's time to pay runs out, within the times Stripe allows.
async fn attempt(order: &Order, n: i64) -> laravel::Result<ShopPayment> {
    let gateway = gateway().await?.name().to_owned();
    let zero = Money::zero(order.currency).map_err(Error::from)?;
    let made = db::transaction(async |_| {
        let payment = create!(ShopPayment {
            organization_id: order.organization_id,
            order_id: order.id,
            gateway: &gateway,
            attempt: n,
            email: order.email.as_deref(),
            total: zero,
            tax: zero,
            refunded: zero,
            tax_refunded: zero,
            expires_at: order.expires_at.unwrap_or(order.created_at),
        })
        .await?;
        let row = || {
            db::table("shop_payments").filter(
                col("id").eq(payment.id) & col("organization_id").eq(payment.organization_id),
            )
        };
        // By the database's clock, which `usable` compares it with.
        row().update(values! { created_at: clock::now()? }).await?;
        let longest = values! { expires_at: clock::later(LONGEST)? };
        if order.expires_at.is_some() {
            row()
                .filter(col("expires_at").lt(clock::later(SHORTEST)?))
                .update(values! { expires_at: clock::later(SHORTEST)? })
                .await?;
            row()
                .filter(col("expires_at").gt(clock::later(LONGEST)?))
                .update(longest)
                .await?;
        } else {
            row().update(longest).await?;
        }
        ShopPayment::first_where(
            ShopPayment::id.eq(payment.id)
                & ShopPayment::organization_id.eq(payment.organization_id),
        )
        .await?
        .ok_or_else(|| laravel::Error::msg(format!("shop payment {} disappeared", payment.id)))
    })
    .await;
    // Another server made it first; a unique violation ends a PostgreSQL transaction, so it's
    // read after.
    match made {
        Err(error) if db::is_unique_violation(&error) => ShopPayment::first_where(
            ShopPayment::order_id.eq(order.id)
                & ShopPayment::organization_id.eq(order.organization_id)
                & ShopPayment::attempt.eq(n),
        )
        .await?
        .ok_or(error),
        made => made,
    }
}

/// Close the order's open sessions, so they can't be paid, and mark them expired. A session
/// that was paid is left open, and fails it with [`Error::SessionPaid`] once the rest are closed.
async fn close(order_id: i64, organization_id: i64) -> laravel::Result<()> {
    let open = ShopPayment::query()
        .filter(
            ShopPayment::order_id.eq(order_id)
                & ShopPayment::organization_id.eq(organization_id)
                & ShopPayment::status.eq(ShopPaymentStatus::Open),
        )
        .get()
        .await?;
    let gateway = gateway().await?;
    let mut paid = None;
    for payment in open {
        if let Some(session) = &payment.session_id {
            match gateway.expire_checkout(session).await {
                Err(error) if error.is_session_paid() => {
                    paid = Some(error);
                    continue;
                }
                expired => expired?,
            }
        }
        update!(ShopPayment::query().filter(
            ShopPayment::id.eq(payment.id)
                & ShopPayment::organization_id.eq(organization_id)
                & ShopPayment::status.eq(ShopPaymentStatus::Open)
        ) {
            status: ShopPaymentStatus::Expired,
        })
        .await?;
    }
    paid.map_or(Ok(()), Err)
}

/// Close the sessions of an order laravel-orders cancelled or expired, once for each event. One
/// paid meanwhile is left to its webhook, which finds the order cancelled and pays it late.
async fn expire_sessions(cancelled: Event<OrderCancelled>) -> laravel::Result<()> {
    in_organization(cancelled.organization_id, || {
        Inbox::once("shop-expire-session", &cancelled.id, async || match close(
            cancelled.order_id,
            cancelled.organization_id,
        )
        .await
        {
            Err(error) if error.is_session_paid() => Ok(()),
            closed => closed,
        })
    })
    .await?;
    Ok(())
}

/// Checkout's listeners, such as expiring the session of an order laravel-orders cancels.
pub(crate) fn register(app: &mut Registrar) {
    app.events().listen(expire_sessions);
}
