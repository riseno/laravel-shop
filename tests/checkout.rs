//! Checkout: one order and one session for a cart however often it checks out, on however many
//! servers; resuming its session or opening a new one; and cancelling or expiring it unpaid.

mod common;

use common::{JustPaid, from_now, rows, session_id, shirts, usd};
use laravel::db::values;
use laravel::testing::prelude::*;
use laravel::time::Timestamp;
use laravel_cart::{Cart, CartError as _};
use laravel_orders::prelude::{NewLine, NewOrder, ShippingMethod};
use laravel_orders::{Order, Outbox};
use laravel_shop::prelude::*;

fn assert_about(at: Timestamp, seconds: i64) {
    let off = at.as_second() - from_now(seconds).as_second();
    assert!(off.abs() <= 30, "{at} is {off}s off {seconds}s from now");
}

/// How many orders and payments the order's organization has. The database assertions can't
/// count them, as the `organization` feature's guard refuses to read every organization's rows.
async fn counts(order: &Order) -> (u64, u64) {
    let orders = Order::query().filter(Order::organization_id.eq(order.organization_id));
    let payments =
        ShopPayment::query().filter(ShopPayment::organization_id.eq(order.organization_id));
    (
        orders.count().await.unwrap(),
        payments.count().await.unwrap(),
    )
}

async fn latest(order: &Order) -> ShopPaymentStatus {
    ShopPayment::for_order(order).await.unwrap().unwrap().status
}

fn assert_cancelled(error: &laravel::Error) {
    assert!(
        matches!(
            laravel_orders::Error::from_laravel(error),
            Some(laravel_orders::Error::Cancelled)
        ),
        "{error}"
    );
}

fn assert_invalid(error: &laravel::Error) {
    assert!(
        matches!(common::error(error), Error::Invalid { .. }),
        "{error}"
    );
}

#[tokio::test]
async fn places_one_order_with_one_session_however_often_its_cart_checks_out() {
    let shop = common::cluster(1).await;
    shop.on(0, async || {
        let cart = shirts(42).await;
        let checkout = Shop::checkout(&cart)
            .email("ada@example.com")
            .await
            .unwrap();
        let (order, payment) = (&checkout.order, &checkout.payment);
        let sessions = shop.gateway.sessions();
        let [session] = sessions.as_slice() else {
            panic!("{sessions:?}")
        };
        let base = laravel::config().app.url.trim_end_matches('/').to_owned();
        assert_eq!(order.cart_id, Some(cart.id));
        assert_eq!(order.email.as_deref(), Some("ada@example.com"));
        assert_eq!(session.email.as_deref(), Some("ada@example.com"));
        assert_eq!(payment.attempt, 1);
        assert_eq!(payment.session_id.as_ref(), Some(&session.id));
        assert_eq!(
            session.idempotency_key,
            format!("shop-order-{}-checkout-1", order.id)
        );
        assert_eq!(
            session.success_url,
            format!("{base}/shop/checkout/success?session_id={{CHECKOUT_SESSION_ID}}")
        );
        assert_eq!(
            session.cancel_url,
            format!("{base}/shop/checkout/cancel?order={}", order.id)
        );
        assert_eq!((session.lines.len(), session.lines[0].quantity), (1, 2));
        assert_eq!(checkout.url, session.url);

        let again = Shop::checkout(&cart).await.unwrap();
        assert_eq!((again.order.id, &again.url), (order.id, &session.url));
        assert_eq!(shop.gateway.sessions().len(), 1);
        assert_eq!(counts(order).await, (1, 1));
    })
    .await;
}

#[tokio::test]
async fn the_fake_checkout_page_shows_the_order_by_its_number_with_its_shipping() {
    let shop = common::cluster(1).await;
    let (order, session) = shop
        .on(0, async || {
            let order = NewOrder::new()
                .line(NewLine::new("Mug", usd("8.50")).quantity(2))
                .shipping(ShippingMethod::new("Express", usd("4.99")));
            let order = Order::place(order).await.unwrap();
            let checkout = Shop::resume(&order).await.unwrap();
            (order, session_id(&checkout))
        })
        .await;
    (shop.apps[0]
        .get(format!("/shop/fake-checkout/{session}"))
        .await)
        .assert_ok()
        .assert_see(&format!("Order {}.", order.number))
        .assert_see_in_order(&[
            &format!("2 × Mug</td><td>{}", usd("17.00")),
            &format!("Express</td><td>{}", usd("4.99")),
            &format!("Total</th><th>{}", usd("21.99")),
        ]);
}

#[tokio::test]
async fn one_cart_checked_out_at_once_on_two_servers_gets_one_order_and_one_session() {
    let shop = common::cluster(2).await;
    let cart = shop.on(0, async || shirts(42).await).await;
    let checkouts = shop
        .race(4, |_| {
            let cart = cart.clone();
            Box::pin(async move {
                let checkout = Shop::checkout(&cart).await?;
                laravel::Result::<_>::Ok((checkout.order, checkout.url))
            })
        })
        .await;
    let (order, url) = checkouts[0].as_ref().unwrap();
    for checkout in &checkouts {
        let (other, other_url) = checkout.as_ref().unwrap();
        assert_eq!((other.id, other_url), (order.id, url));
    }
    assert_eq!(shop.gateway.sessions().len(), 1);
    assert_eq!(shop.on(1, async || counts(order).await).await, (1, 1));
}

#[tokio::test]
async fn a_second_tab_gets_the_order_its_customer_has_still_to_pay() {
    let shop = common::cluster(1).await;
    shop.on(0, async || {
        let assert_empty = async |user: i64| {
            let cart = Cart::for_user(user).await.unwrap();
            let error = Shop::checkout(&cart).await.unwrap_err();
            assert!(error.is_empty(), "{error}");
        };
        let first = Shop::checkout(&shirts(42).await).await.unwrap();
        // The first tab's checkout closed the cart: the second's is a new one, empty.
        let second = Shop::checkout(&Cart::for_user(42).await.unwrap())
            .await
            .unwrap();
        assert_eq!((second.order.id, &second.url), (first.order.id, &first.url));
        assert_eq!(shop.gateway.sessions().len(), 1);
        assert_eq!(counts(&first.order).await, (1, 1));
        assert_empty(7).await;

        first.order.expire_now().await.unwrap();
        assert_empty(42).await;
        let paid = Shop::checkout(&shirts(42).await).await.unwrap();
        shop.gateway.pay(&session_id(&paid)).await.unwrap();
        assert_empty(42).await;
    })
    .await;
}

#[tokio::test]
async fn a_checkout_the_gateway_failed_opens_the_same_session_when_tried_again() {
    let shop = common::cluster(1).await;
    shop.on(0, async || {
        let cart = shirts(42).await;
        shop.gateway.fail(true);
        let failed = Shop::checkout(&cart).await.unwrap_err();
        assert!(
            matches!(common::error(&failed), Error::Gateway { .. }),
            "{failed}"
        );
        shop.gateway.fail(false);
        let checkout = Shop::checkout(&cart).await.unwrap();
        let resumed = Shop::resume(&checkout.order).await.unwrap();
        let sessions = shop.gateway.sessions();
        assert_eq!(sessions.len(), 1);
        assert_eq!(
            sessions[0].idempotency_key,
            format!("shop-order-{}-checkout-1", checkout.order.id)
        );
        assert_eq!((checkout.payment.attempt, &resumed.url), (1, &checkout.url));
        assert_eq!(counts(&checkout.order).await, (1, 1));
    })
    .await;
}

#[tokio::test]
async fn a_checkout_left_waiting_too_long_for_its_session_gets_a_new_key() {
    let shop = common::cluster(1).await;
    shop.on(0, async || {
        // Its server went down, or Stripe answered 500, which it answers that key with for a day.
        let cart = shirts(42).await;
        shop.gateway.fail(true);
        assert!(Shop::checkout(&cart).await.is_err());
        shop.gateway.fail(false);
        let order = Order::for_cart(&cart).await.unwrap().unwrap();
        rows("shop_payments", "order_id", &order)
            .update(values! { created_at: from_now(-120) })
            .await
            .unwrap();

        let checkout = Shop::resume(&order).await.unwrap();
        assert_eq!(checkout.payment.attempt, 2);
        assert_eq!(
            shop.gateway.sessions()[0].idempotency_key,
            format!("shop-order-{}-checkout-2", order.id)
        );
        assert_eq!(counts(&order).await, (1, 2));
    })
    .await;
}

#[tokio::test]
async fn resumes_the_open_session_or_opens_a_new_one_once_it_closed() {
    let shop = common::cluster(1).await;
    shop.on(0, async || {
        let checkout = Shop::checkout(&shirts(42).await).await.unwrap();
        let resumed = Shop::resume(&checkout.order).await.unwrap();
        assert_eq!(resumed.url, checkout.url);
        assert_eq!(shop.gateway.sessions().len(), 1);

        rows("shop_payments", "order_id", &checkout.order)
            .update(values! { expires_at: from_now(-60) })
            .await
            .unwrap();
        let renewed = Shop::resume(&checkout.order).await.unwrap();
        assert_eq!(renewed.payment.attempt, 2);
        assert_ne!(renewed.url, checkout.url);
        assert_eq!(shop.gateway.sessions().len(), 2);
    })
    .await;
}

#[tokio::test]
async fn resume_refuses_an_order_paid_cancelled_or_past_its_time_to_pay() {
    let shop = common::cluster(1).await;
    shop.on(0, async || {
        let paid = common::checkout(1).await;
        shop.gateway.pay(&session_id(&paid)).await.unwrap();
        assert_invalid(&Shop::resume(&paid.order).await.unwrap_err());

        let mut cancelled = Shop::checkout(&shirts(2).await).await.unwrap().order;
        cancelled.cancel().await.unwrap();
        assert_cancelled(&Shop::resume(&cancelled).await.unwrap_err());

        // Before `orders:expire` gets to it.
        let overdue = Shop::checkout(&shirts(3).await).await.unwrap().order;
        overdue.expire_now().await.unwrap();
        assert_cancelled(&Shop::resume(&overdue).await.unwrap_err());
    })
    .await;
}

#[tokio::test]
async fn cancelling_an_unpaid_order_closes_its_session_first() {
    let shop = common::cluster(1).await;
    shop.on(0, async || {
        let mut checkout = Shop::checkout(&shirts(1).await).await.unwrap();
        let cancelled = Shop::cancel(&mut checkout.order)
            .because("Changed my mind")
            .await
            .unwrap();
        assert!(cancelled.is_cancelled());
        assert_eq!(cancelled.cancel_reason.as_deref(), Some("Changed my mind"));
        assert_eq!(
            shop.gateway.expired(),
            [checkout.payment.session_id.unwrap()]
        );

        let paid = common::checkout(2).await;
        shop.gateway.pay(&session_id(&paid)).await.unwrap();
        let mut paid = common::reload(&paid.order).await;
        assert_invalid(&Shop::cancel(&mut paid).await.unwrap_err());
        assert!(
            !Order::find_by_number(&paid.number)
                .await
                .unwrap()
                .is_cancelled()
        );
        assert_eq!(shop.gateway.expired().len(), 1);
        assert_eq!(latest(&cancelled).await, ShopPaymentStatus::Expired);
        assert_eq!(latest(&paid).await, ShopPaymentStatus::Paid);
    })
    .await;
}

#[tokio::test]
async fn an_order_whose_session_was_just_paid_isnt_cancelled() {
    let shop =
        common::cluster_of(1, |provider| provider.gateway(JustPaid(FakeGateway::new()))).await;
    shop.on(0, async || {
        let mut order = Shop::checkout(&shirts(1).await).await.unwrap().order;
        let refused = Shop::cancel(&mut order).await.unwrap_err();
        assert_eq!(common::error(&refused), Error::SessionPaid);
        assert!(
            !Order::find_by_number(&order.number)
                .await
                .unwrap()
                .is_cancelled()
        );
        assert_eq!(latest(&order).await, ShopPaymentStatus::Open);
    })
    .await;
}

#[tokio::test]
async fn an_order_laravel_orders_expires_has_its_session_closed() {
    let shop = common::cluster(2).await;
    let checkout = shop
        .on(0, async || {
            let checkout = Shop::checkout(&shirts(1).await).await.unwrap();
            checkout.order.expire_now().await.unwrap();
            checkout
        })
        .await;
    shop.apps[0]
        .command("orders:expire")
        .await
        .assert_successful();
    for published in shop.race(2, |_| Box::pin(Outbox::publish())).await {
        published.unwrap();
    }
    assert_eq!(
        shop.gateway.expired(),
        [checkout.payment.session_id.unwrap()]
    );
    let status = shop.on(1, async || latest(&checkout.order).await).await;
    assert_eq!(status, ShopPaymentStatus::Expired);
}

#[tokio::test]
async fn a_session_closes_with_its_order_within_the_times_stripe_allows() {
    // laravel-orders' 30 minutes, raised to Stripe's soonest and the wait for a session.
    let shop = common::cluster(1).await;
    shop.on(0, async || {
        let checkout = common::checkout(1).await;
        assert_about(checkout.payment.expires_at, 32 * 60);
        assert_eq!(
            shop.gateway.sessions()[0].expires_at,
            checkout.payment.expires_at
        );
    })
    .await;

    // Two hours, two days, and never, which Stripe's day caps.
    let day = 24 * 60 * 60 - 60;
    for (pay_within, closes) in [("120", 2 * 60 * 60), ("2880", day), ("0", day)] {
        let shop = common::cluster_with_env(1, &[("ORDERS_PAY_WITHIN_MINUTES", pay_within)]).await;
        shop.on(0, async || {
            assert_about(common::checkout(1).await.payment.expires_at, closes)
        })
        .await;
    }
}
