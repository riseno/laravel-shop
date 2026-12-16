//! Stripe's signed webhook: its signature, and the events the shop handles.

use hmac::{Hmac, KeyInit, Mac};
use laravel_currency::Money;
use serde_json::Value;
use sha2::Sha256;

use super::{ATTEMPT, ORDER, PREFIX};
use crate::payments::webhooks::Webhook;
use crate::{Error, GatewayTax, PaymentEvent};

/// Check a `Stripe-Signature` header against the body it signed: `t=` is when, and any `v1=` is
/// the HMAC-SHA256 of `"{t}.{body}"` with the endpoint's secret. Other schemes are ignored, as
/// Stripe asks. `now` and `tolerance` are seconds.
pub(crate) fn verify(
    body: &[u8],
    header: &str,
    secret: &str,
    now: i64,
    tolerance: i64,
) -> Result<(), Error> {
    let mut timestamp = None;
    let mut signatures = Vec::new();
    for entry in header.split(',') {
        match entry.trim().split_once('=') {
            Some(("t", value)) => timestamp = value.parse::<i64>().ok(),
            Some(("v1", value)) => signatures.extend(hex::decode(value).ok()),
            _ => {}
        }
    }
    let timestamp =
        timestamp.ok_or_else(|| Error::InvalidSignature("the header has no timestamp".into()))?;
    if now.abs_diff(timestamp) > tolerance.unsigned_abs() {
        return Err(Error::InvalidSignature(format!(
            "it was signed {}s from now, more than the {tolerance}s allowed",
            now.saturating_sub(timestamp)
        )));
    }
    let signed = mac(secret, timestamp, body);
    if signatures
        .iter()
        .any(|signature| signed.clone().verify_slice(signature).is_ok())
    {
        Ok(())
    } else {
        Err(Error::InvalidSignature("no v1 signature matches".into()))
    }
}

/// The `Stripe-Signature` header Stripe would send for `body` at `timestamp`, in seconds, for
/// tests and for replaying recorded events.
///
/// ```
/// let header = laravel_shop::sign_stripe_webhook(b"{}", "whsec_test", 1_800_000_000);
/// assert!(header.starts_with("t=1800000000,v1="));
/// ```
#[must_use]
pub fn sign(body: &[u8], secret: &str, timestamp: i64) -> String {
    let signature = hex::encode(mac(secret, timestamp, body).finalize().into_bytes());
    format!("t={timestamp},v1={signature}")
}

fn mac(secret: &str, timestamp: i64, body: &[u8]) -> Hmac<Sha256> {
    let mut mac =
        Hmac::<Sha256>::new_from_slice(secret.as_bytes()).expect("HMAC takes a key of any length");
    mac.update(timestamp.to_string().as_bytes());
    mac.update(b".");
    mac.update(body);
    mac
}

/// Read a Stripe event into a [`Webhook`]: the checkout and refund events the shop handles, and
/// `None` for the rest. An event is the shop's only for a session it opened, or that session's
/// payment, which name their order in metadata: a Payment Link's session or another
/// integration's pays nothing, and an event of a connected account is that account's.
pub(crate) fn parse(body: &[u8]) -> laravel::Result<Webhook> {
    let event: Value = serde_json::from_slice(body)?;
    let (Some(id), Some(kind)) = (event["id"].as_str(), event["type"].as_str()) else {
        return Err(laravel::abort_with(400, "the body isn't a Stripe event"));
    };
    let object = &event["data"]["object"];
    let ours = event["account"].is_null() && order_id(object).is_some();
    let payment = match kind {
        "checkout.session.completed"
        | "checkout.session.async_payment_succeeded"
        | "checkout.session.expired"
            if ours =>
        {
            session_event(object)?
        }
        "charge.refunded" if ours => match object["payment_intent"].as_str() {
            Some(payment_id) => Some(PaymentEvent::Refunded {
                payment_id: payment_id.to_owned(),
                refunded: money(object, &object["amount_refunded"])?,
            }),
            None => None,
        },
        "refund.failed" if ours => {
            (object["id"].as_str()).map(|refund_id| PaymentEvent::RefundFailed {
                refund_id: refund_id.to_owned(),
                reason: object["failure_reason"]
                    .as_str()
                    .unwrap_or("unknown")
                    .to_owned(),
            })
        }
        _ => None,
    };
    Ok(Webhook {
        id: id.to_owned(),
        gateway: "stripe".into(),
        kind: kind.to_owned(),
        event: payment,
    })
}

/// What a Checkout Session says, from its event or Stripe's API: paid, with Stripe's total and
/// tax, expired, or `None` while it's open or its payment pending, and for a session the shop
/// didn't open.
pub(super) fn session_event(session: &Value) -> laravel::Result<Option<PaymentEvent>> {
    let (Some(session_id), Some(order_id)) = (session["id"].as_str(), order_id(session)) else {
        return Ok(None);
    };
    let session_id = session_id.to_owned();
    let order_id = Some(order_id);
    let attempt = (session["metadata"][ATTEMPT].as_str()).and_then(|n| n.parse().ok());
    let paid = matches!(
        session["payment_status"].as_str(),
        Some("paid" | "no_payment_required")
    );
    Ok(match session["status"].as_str() {
        Some("complete") if paid => Some(PaymentEvent::Paid {
            session_id,
            payment_id: session["payment_intent"].as_str().map(str::to_owned),
            order_id,
            attempt,
            total: money(session, &session["amount_total"])?,
            // Without Stripe Tax, a session has none.
            tax: money(session, &session["total_details"]["amount_tax"])
                .or_else(|_| money(session, &Value::from(0)))?,
        }),
        Some("expired") => Some(PaymentEvent::Expired {
            session_id,
            order_id,
            attempt,
        }),
        _ => None,
    })
}

/// The taxes of a session retrieved with its `total_details.breakdown`, named as Stripe Tax names
/// them, such as `Sales Tax (New York)`, without the ones that came to nothing. One without a
/// percentage is left out too, so the rest don't add up and the invoice shows the tax at its rate.
pub(super) fn taxes(session: &Value) -> laravel::Result<Vec<GatewayTax>> {
    let breakdown = session["total_details"]["breakdown"]["taxes"].as_array();
    let mut taxes = Vec::new();
    for tax in breakdown.into_iter().flatten() {
        let amount = money(session, &tax["amount"])?;
        let rate = &tax["rate"];
        let Some(percent) = rate["percentage"].as_number() else {
            continue;
        };
        if amount.is_zero() {
            continue;
        }
        let mut name = rate["display_name"].as_str().unwrap_or("Tax").to_owned();
        if let Some(jurisdiction) = rate["jurisdiction"].as_str() {
            name = format!("{name} ({jurisdiction})");
        }
        taxes.push(GatewayTax::new(name, percent.to_string(), amount));
    }
    Ok(taxes)
}

/// The order a session the shop opened names, or its charge or refund.
fn order_id(object: &Value) -> Option<i64> {
    (object["metadata"][ORDER].as_str()).and_then(|id| id.parse().ok())
}

/// `amount`, in Stripe's units of the object's currency.
fn money(object: &Value, amount: &Value) -> laravel::Result<Money> {
    let (Some(amount), Some(currency)) = (amount.as_i64(), object["currency"].as_str()) else {
        return Err(laravel::Error::msg(format!(
            "Stripe sent {} `{}` without an amount and a currency",
            object["object"], object["id"]
        )));
    };
    Ok(Money::from_stripe(amount, currency).map_err(Error::from)?)
}

/// Whether a Stripe event is this app's, for apps that share a Stripe account, each with its own
/// `STRIPE_PREFIX`: one the shop tagged with another prefix isn't, nor one tagged with a prefix
/// when `prefix` is `None`. One without a prefix is, as sessions opened before an app set its
/// prefix have none.
pub(crate) fn is_for(body: &[u8], prefix: Option<&str>) -> bool {
    let Ok(event) = serde_json::from_slice::<Value>(body) else {
        return false;
    };
    match event["data"]["object"]["metadata"][PREFIX].as_str() {
        Some(tagged) => Some(tagged) == prefix,
        None => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn verifies_any_matching_v1_and_ignores_other_schemes() {
        let good = sign(b"body", "secret", 100);
        let v1 = good.split_once(",v1=").unwrap().1;
        let header = format!("t=100,v0=deadbeef,v1=00ff,v1={v1},secret=whsec_*");
        assert!(verify(b"body", &header, "secret", 100, 300).is_ok());
        assert!(verify(b"body!", &header, "secret", 100, 300).is_err());
        assert!(verify(b"body", &header, "other", 100, 300).is_err());
        assert!(verify(b"body", "v1=00", "secret", 100, 300).is_err());
        assert!(verify(b"body", &good, "secret", 401, 300).is_err());
    }

    #[test]
    fn refuses_timestamps_at_the_ends_of_time() {
        for t in [i64::MIN, i64::MIN + 100, i64::MAX] {
            let header = format!("t={t},v1=00");
            assert!(verify(b"body", &header, "secret", 100, 300).is_err());
        }
    }

    #[test]
    fn reads_the_events_it_handles() {
        let usd = |cents| Money::from_stripe(cents, "usd").unwrap();
        let completed = br#"{"id":"evt_1","type":"checkout.session.completed","data":{"object":{"object":"checkout.session","id":"cs_1","status":"complete","payment_intent":"pi_1","payment_status":"paid","amount_total":10800,"total_details":{"amount_tax":800},"currency":"usd","metadata":{"shop_order_id":"42","shop_attempt":"2"}}}}"#;
        assert_eq!(
            parse(completed).unwrap().event,
            Some(PaymentEvent::Paid {
                session_id: "cs_1".into(),
                payment_id: Some("pi_1".into()),
                order_id: Some(42),
                attempt: Some(2),
                total: usd(10800),
                tax: usd(800),
            })
        );
        // Stripe's units for krónur are hundredths, and a session without Stripe Tax has none...
        let krona = br#"{"id":"evt_8","type":"checkout.session.async_payment_succeeded","data":{"object":{"id":"cs_4","status":"complete","payment_status":"paid","amount_total":500000,"currency":"isk","metadata":{"shop_order_id":"43"}}}}"#;
        assert!(matches!(
            parse(krona).unwrap().event,
            Some(PaymentEvent::Paid { total, tax, attempt: None, .. })
                if total == Money::of(5000, "ISK").unwrap() && tax.is_zero()
        ));
        let unpaid = br#"{"id":"evt_2","type":"checkout.session.completed","data":{"object":{"id":"cs_1","status":"complete","payment_status":"unpaid","metadata":{"shop_order_id":"42"}}}}"#;
        assert_eq!(parse(unpaid).unwrap().event, None);
        let expired = br#"{"id":"evt_9","type":"checkout.session.expired","data":{"object":{"id":"cs_1","status":"expired","metadata":{"shop_order_id":"42","shop_attempt":"1"}}}}"#;
        assert_eq!(
            parse(expired).unwrap().event,
            Some(PaymentEvent::Expired {
                session_id: "cs_1".into(),
                order_id: Some(42),
                attempt: Some(1),
            })
        );
        // A session it didn't open, or another account's, is none of its business...
        let link = br#"{"id":"evt_4","type":"checkout.session.completed","data":{"object":{"id":"cs_2","status":"complete","payment_status":"paid","amount_total":100,"currency":"usd","client_reference_id":"42"}}}"#;
        assert_eq!(parse(link).unwrap().event, None);
        let connected = br#"{"id":"evt_5","type":"checkout.session.completed","account":"acct_1","data":{"object":{"id":"cs_3","status":"complete","payment_status":"paid","amount_total":100,"currency":"usd","metadata":{"shop_order_id":"42"}}}}"#;
        assert_eq!(parse(connected).unwrap().event, None);
        let refunded = br#"{"id":"evt_3","type":"charge.refunded","data":{"object":{"id":"ch_1","payment_intent":"pi_1","amount_refunded":1500,"currency":"usd","metadata":{"shop_order_id":"42"}}}}"#;
        assert_eq!(
            parse(refunded).unwrap().event,
            Some(PaymentEvent::Refunded {
                payment_id: "pi_1".into(),
                refunded: usd(1500),
            })
        );
        let theirs = br#"{"id":"evt_6","type":"charge.refunded","data":{"object":{"id":"ch_2","payment_intent":"pi_2","amount_refunded":1500,"currency":"usd"}}}"#;
        assert_eq!(parse(theirs).unwrap().event, None);
        let failed = br#"{"id":"evt_7","type":"refund.failed","data":{"object":{"id":"re_1","object":"refund","status":"failed","metadata":{"shop_order_id":"42"}}}}"#;
        assert_eq!(
            parse(failed).unwrap().event,
            Some(PaymentEvent::RefundFailed {
                refund_id: "re_1".into(),
                reason: "unknown".into(),
            })
        );
        // ...and a paid session without its amounts is refused, not paid with none.
        let bare = br#"{"id":"evt_10","type":"checkout.session.completed","data":{"object":{"id":"cs_5","status":"complete","payment_status":"paid","metadata":{"shop_order_id":"42"}}}}"#;
        assert!(parse(bare).is_err());
    }

    #[test]
    fn reads_the_tax_breakdown() {
        let session: Value = serde_json::from_str(r#"{"id":"cs_1","object":"checkout.session","currency":"usd","total_details":{"amount_tax":1093,"breakdown":{"taxes":[
            {"amount":888,"rate":{"display_name":"Sales Tax","percentage":8.875,"jurisdiction":"New York","inclusive":false}},
            {"amount":200,"rate":{"display_name":"VAT","percentage":20,"jurisdiction":null,"inclusive":false}},
            {"amount":0,"rate":{"display_name":"Exempt","percentage":0}},
            {"amount":5,"rate":{"display_name":"Levy","percentage":null}}]}}}"#).unwrap();
        let usd = |cents| Money::from_stripe(cents, "usd").unwrap();
        assert_eq!(
            taxes(&session).unwrap(),
            [
                GatewayTax::new("Sales Tax (New York)", "8.875", usd(888)),
                GatewayTax::new("VAT", "20", usd(200)),
            ]
        );
        let without: Value = serde_json::from_str(
            r#"{"id":"cs_2","currency":"usd","total_details":{"amount_tax":0}}"#,
        )
        .unwrap();
        assert!(taxes(&without).unwrap().is_empty());
    }

    #[test]
    fn takes_only_its_own_prefix() {
        let tagged =
            br#"{"data":{"object":{"metadata":{"shop_order_id":"7","shop_prefix":"eu"}}}}"#;
        assert!(is_for(tagged, Some("eu")));
        assert!(!is_for(tagged, Some("us")));
        assert!(!is_for(tagged, None));
        let untagged = br#"{"data":{"object":{"metadata":{"shop_order_id":"7"}}}}"#;
        assert!(is_for(untagged, Some("eu")));
        assert!(is_for(untagged, None));
    }
}
