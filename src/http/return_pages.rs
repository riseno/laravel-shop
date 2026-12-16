//! The pages a customer comes back to from the gateway's: success, which settles the payment from
//! the gateway before its webhook comes, and cancel, which leaves the order pending.

use laravel::config::Section;
use laravel::container::Registrar;
use laravel::prelude::*;
use laravel::rate_limit::{self, Limit};

use crate::payments::{gateway, settle};
use crate::{ShopConfig, ShopPayment, ShopPaymentStatus};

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
/// logged, and the webhook settles it. Anyone can load the page, so it asks the gateway about an
/// open session 5 times a minute at most, on each server.
async fn success(
    config: Section<ShopConfig>,
    Query(back): Query<Success>,
) -> laravel::Result<Redirect> {
    let payment = ShopPayment::find_session(&back.session_id)
        .await?
        .or_abort(404)?;
    let settled = async {
        let key = format!("shop-success-{}", payment.id);
        if payment.status != ShopPaymentStatus::Open
            || rate_limit::attempt(&key, Limit::per_minute(5))
                .await?
                .is_err()
        {
            return Ok(());
        }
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

/// `url` with `order={id}` added to its query, before its fragment.
fn with_order(url: &str, id: i64) -> String {
    let (url, fragment) = url.split_at(url.find('#').unwrap_or(url.len()));
    let separator = if url.contains('?') { '&' } else { '?' };
    format!("{url}{separator}order={id}{fragment}")
}
