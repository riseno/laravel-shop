use laravel::config::Section;
use laravel::prelude::*;
use serde_json::{Value, json};

use crate::integrations::stripe::{is_for, parse, verify};
use crate::payments::webhooks::{self, Received};
use crate::{Error, ShopConfig};

/// `POST /shop/stripe/webhook`: verify Stripe's signature, then store and handle the event once.
/// Amounts come from the signed event, never the request. A webhook stored before answers `200`
/// again, and one the database can't store answers `500`, so Stripe sends it again. An event of
/// another app on the account, by its `STRIPE_PREFIX`, is ignored.
///
/// # Errors
///
/// [`Error::InvalidSignature`], a `400`, for a signature that's missing, old or doesn't match,
/// and a `400` for a body that isn't an event.
pub(crate) async fn stripe_webhook(
    config: Section<ShopConfig>,
    request: Request,
) -> laravel::Result<Json<Value>> {
    let secret = config.webhook_secret.as_deref().ok_or_else(|| {
        Error::config(
            "SHOP_STRIPE_WEBHOOK_SECRET",
            "isn't set: give the signing secret, whsec_.., of the /shop/stripe/webhook endpoint in Stripe's dashboard",
        )
    })?;
    let body = request.content().or_abort(400)?;
    let header = request
        .header("stripe-signature")
        .ok_or_else(|| Error::InvalidSignature("there's no Stripe-Signature header".into()))?;
    let tolerance = i64::try_from(config.webhook_tolerance.as_secs()).unwrap_or(i64::MAX);
    verify(
        body,
        header,
        secret,
        laravel::now().timestamp().as_second(),
        tolerance,
    )?;
    let received = if is_for(body, config.prefix()) {
        webhooks::receive(parse(body)?).await?
    } else {
        Received::Ignored
    };
    Ok(Json(
        json!({ "received": true, "result": format!("{received:?}") }),
    ))
}
