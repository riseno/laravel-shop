//! The pages a customer comes back to from the gateway's: success, which settles the payment from
//! the gateway before its webhook comes, and cancel, which leaves the order pending.

use laravel::config::Section;
use laravel::container::Registrar;
use laravel::prelude::*;

use crate::payments::{gateway, settle};
use crate::{ShopConfig, ShopPayment};

/// The success and cancel routes, outside the `web` group, as the webhook is.
pub(crate) fn register(app: &mut Registrar) {
    app.routing().routes(|route| {
        route.get("/shop/checkout/success", success);
        route.get("/shop/checkout/cancel", cancel);
    });
}

#[laravel::query]
struct Success {
    session_id: String,
}

#[laravel::query]
struct Cancel {
    order: i64,
}

/// `GET /shop/checkout/success?session_id=..`, which Stripe fills in: settle the session as its
/// webhook would, then on to `SHOP_SUCCESS_URL` with the order. A gateway that can't say is
/// logged, and the webhook settles it.
async fn success(
    config: Section<ShopConfig>,
    Query(back): Query<Success>,
) -> laravel::Result<Redirect> {
    let payment = ShopPayment::find_session(&back.session_id)
        .await?
        .or_abort(404)?;
    let settled = async {
        match gateway().await?.retrieve_checkout(&back.session_id).await? {
            Some(event) => settle::process(event).await,
            None => Ok(()),
        }
    };
    if let Err(error) = settled.await {
        tracing::warn!(payment = payment.id, %error, "The success page couldn't settle a payment: its webhook will");
    }
    Ok(Redirect::to(with_order(&config.success_url, payment.order_id)).status(303))
}

/// `GET /shop/checkout/cancel?order=..`: on to `SHOP_CANCEL_URL` with the order, which stays
/// pending.
async fn cancel(config: Section<ShopConfig>, Query(back): Query<Cancel>) -> Redirect {
    Redirect::to(with_order(&config.cancel_url, back.order)).status(303)
}

/// `url` with `order={id}` added to its query.
fn with_order(url: &str, id: i64) -> String {
    let separator = if url.contains('?') { '&' } else { '?' };
    format!("{url}{separator}order={id}")
}

#[cfg(test)]
mod tests {
    use laravel::testing::prelude::*;

    use crate::ShopPaymentStatus;
    use crate::common::{cluster, cluster_with_env};
    use crate::payments::settle::tests::{checkout, open, place, row, session};

    #[tokio::test]
    async fn knows_no_session_the_shop_did_not_open() {
        let shop = cluster(1).await;
        shop.apps[0]
            .get("/shop/checkout/success?session_id=cs_fake_unknown")
            .await
            .assert_status(404);
    }

    #[tokio::test]
    async fn sends_the_customer_on_when_the_gateway_cannot_say_and_settles_when_it_can() {
        let shop = cluster(1).await;
        let (checkout, session) = shop
            .on(0, async || {
                let order = place().await;
                let session = session(&order).await;
                // Paid before the row, so only the success page settles it.
                assert!(shop.gateway.pay(&session.id).await.is_err());
                (open(order).await, session)
            })
            .await;
        let page = format!("/shop/checkout/success?session_id={}", session.id);
        let thanks = format!("/?order={}", checkout.order.id);

        shop.gateway.fail(true);
        shop.apps[0]
            .get(&page)
            .await
            .assert_status(303)
            .assert_redirect_to(&thanks);
        shop.on(0, async || {
            assert_eq!(row(&checkout).await.status, ShopPaymentStatus::Open)
        })
        .await;

        shop.gateway.fail(false);
        shop.apps[0]
            .get(&page)
            .await
            .assert_status(303)
            .assert_redirect_to(&thanks);
        shop.on(0, async || {
            assert_eq!(row(&checkout).await.status, ShopPaymentStatus::Paid)
        })
        .await;
    }

    #[tokio::test]
    async fn adds_the_order_to_the_query_each_url_has() {
        let shop = cluster_with_env(
            1,
            &[
                ("SHOP_SUCCESS_URL", "https://example.com/thanks?from=shop"),
                ("SHOP_CANCEL_URL", "/basket"),
            ],
        )
        .await;
        let checkout = shop.on(0, checkout).await;
        let (session_id, id) = (checkout.payment.session_id.unwrap(), checkout.order.id);

        (shop.apps[0]
            .get(format!("/shop/checkout/success?session_id={session_id}"))
            .await)
            .assert_status(303)
            .assert_redirect_to(format!("https://example.com/thanks?from=shop&order={id}"));
        (shop.apps[0]
            .get(format!("/shop/checkout/cancel?order={id}"))
            .await)
            .assert_status(303)
            .assert_redirect_to(format!("/basket?order={id}"));
    }
}
