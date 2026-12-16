//! The Checkout Session of an order: its line items, Stripe Tax, and when it closes.

use laravel_currency::Money;
use laravel_orders::{Address, OrderLine};

use super::{Stripe, field};
use crate::{CheckoutRequest, Error, GatewaySession};

/// The most line items a session in `payment` mode takes.
const MOST_ITEMS: usize = 100;

/// Open the request's session, with Stripe Tax on top of the order's total: every price is tax
/// exclusive, and the tax goes by the order's shipping address, else the billing address the
/// customer gives.
pub(super) async fn create(
    stripe: &Stripe,
    request: &CheckoutRequest,
) -> laravel::Result<GatewaySession> {
    let order = &request.order;
    let currency = order.total.stripe_currency();
    let mut form = vec![
        field("mode", "payment"),
        field("client_reference_id", order.id),
        field("success_url", &request.success_url),
        field("cancel_url", &request.cancel_url),
        field("expires_at", request.expires_at.as_second()),
        field("automatic_tax[enabled]", true),
    ];
    for (i, (name, amount, quantity)) in items(&request.lines)?.into_iter().enumerate() {
        let price = format!("line_items[{i}][price_data]");
        form.extend([
            field(&format!("{price}[currency]"), &currency),
            field(&format!("{price}[product_data][name]"), name),
            field(&format!("{price}[unit_amount]"), amount),
            field(&format!("{price}[tax_behavior]"), "exclusive"),
            field(&format!("line_items[{i}][quantity]"), quantity),
        ]);
    }
    if let Some(method) = &order.shipping_method {
        let rate = "shipping_options[0][shipping_rate_data]";
        form.extend([
            field(&format!("{rate}[type]"), "fixed_amount"),
            field(&format!("{rate}[display_name]"), &method.service),
            field(
                &format!("{rate}[fixed_amount][amount]"),
                method.price.to_stripe_amount().map_err(Error::from)?,
            ),
            field(&format!("{rate}[fixed_amount][currency]"), &currency),
            field(&format!("{rate}[tax_behavior]"), "exclusive"),
        ]);
    }
    match &order.shipping_address {
        Some(address) => form.push(field("customer", customer(stripe, request, address).await?)),
        None => {
            form.push(field("billing_address_collection", "required"));
            form.extend(
                request
                    .email
                    .iter()
                    .map(|email| field("customer_email", email)),
            );
        }
    }
    form.extend(stripe.metadata("metadata", order.id, request.attempt));
    // A free order's session has no payment intent to put metadata on.
    if !order.total.is_zero() {
        form.extend(stripe.metadata("payment_intent_data[metadata]", order.id, request.attempt));
    }
    let session = stripe
        .post("/v1/checkout/sessions", &request.idempotency_key, form)
        .await?;
    match (session["id"].as_str(), session["url"].as_str()) {
        (Some(id), Some(url)) => Ok(GatewaySession {
            id: id.to_owned(),
            url: url.to_owned(),
        }),
        _ => Err(Error::gateway("Stripe answered a checkout session without an id or url").into()),
    }
}

/// The lines as line items, each its name, unit amount and quantity: at its unit price when its
/// total divides by its quantity, else once at its total, so the items always add up to it.
fn items(lines: &[OrderLine]) -> laravel::Result<Vec<(String, i64, i64)>> {
    let (each, rest) = lines.split_at(if lines.len() > MOST_ITEMS {
        MOST_ITEMS - 1
    } else {
        lines.len()
    });
    let mut items = Vec::with_capacity(MOST_ITEMS.min(lines.len()));
    for line in each {
        let total = line.total.to_stripe_amount().map_err(Error::from)?;
        let unit = (line.total.amount % line.quantity == 0)
            .then(|| Money::of_minor(line.total.amount / line.quantity, line.total.currency))
            .and_then(|unit| unit.and_then(Money::to_stripe_amount).ok());
        items.push(match unit {
            Some(unit) => (line.title.clone(), unit, line.quantity),
            None => (format!("{} × {}", line.title, line.quantity), total, 1),
        });
    }
    if !rest.is_empty() {
        items.push(merged(rest)?);
    }
    Ok(items)
}

/// Stripe's last line item, for the lines past its limit: their total, once.
// ponytail: right only while every line has the account's default tax code; with per-product tax
// codes, merged lines of different codes must be refused or split instead.
fn merged(lines: &[OrderLine]) -> laravel::Result<(String, i64, i64)> {
    let mut total = Money::zero(lines[0].total.currency).map_err(Error::from)?;
    for line in lines {
        total = total.add(line.total).map_err(Error::from)?;
    }
    let total = total.to_stripe_amount().map_err(Error::from)?;
    Ok((format!("{} more items", lines.len()), total, 1))
}

/// The order's customer, made once for the order, with its shipping address for Stripe Tax and
/// as its address, so Checkout asks for neither.
async fn customer(
    stripe: &Stripe,
    request: &CheckoutRequest,
    address: &Address,
) -> laravel::Result<String> {
    let order = &request.order;
    let mut form: Vec<_> = address
        .name
        .iter()
        .map(|name| field("name", name))
        .chain(request.email.iter().map(|email| field("email", email)))
        .collect();
    for object in ["address", "shipping[address]"] {
        form.push(field(&format!("{object}[country]"), &address.country));
        for (key, value) in [
            ("line1", &address.line1),
            ("line2", &address.line2),
            ("city", &address.city),
            ("state", &address.region),
            ("postal_code", &address.postcode),
        ] {
            form.extend(
                value
                    .iter()
                    .map(|value| field(&format!("{object}[{key}]"), value)),
            );
        }
    }
    form.push(field(
        "shipping[name]",
        address.name.as_ref().unwrap_or(&order.number),
    ));
    let key = format!("shop-order-{}-customer", order.id);
    let customer = stripe.post("/v1/customers", &key, form).await?;
    customer["id"]
        .as_str()
        .map(str::to_owned)
        .ok_or_else(|| Error::gateway("Stripe answered a customer without an id").into())
}

#[cfg(test)]
mod tests {
    use laravel::db::Json;
    use laravel::http::client;
    use laravel_cart::{Cart, Checkout, Item};
    use laravel_orders::{Order, ShippingMethod};
    use serde_json::json;

    use super::*;
    use crate::ShopConfig;
    use crate::common::{cluster, usd};

    fn stripe(prefix: Option<&str>) -> Stripe {
        Stripe::from_config(&ShopConfig {
            secret: Some("sk_test_fake".into()),
            prefix: prefix.map(Into::into),
            ..ShopConfig::default()
        })
        .unwrap()
    }

    /// The request for a placed order of two shirts at 19.00, whose item is `id`.
    async fn request(id: &str) -> CheckoutRequest {
        let mut cart = Cart::for_user(42).await.unwrap();
        cart.add(&Item::new(id, "Shirt", usd("19.00")), 2)
            .await
            .unwrap();
        let order = cart
            .checkout(async |checkout: Checkout| Order::place(checkout).await)
            .await
            .unwrap();
        CheckoutRequest {
            lines: order.lines.iter().cloned().collect(),
            attempt: 1,
            success_url: "https://shop.test/shop/checkout/success".into(),
            cancel_url: "https://shop.test/shop/checkout/cancel".into(),
            idempotency_key: format!("shop-order-{}-checkout-1", order.id),
            expires_at: order.created_at,
            email: Some("ada@example.com".into()),
            order,
        }
    }

    fn sessions() -> client::HttpFake {
        client::fake()
            .with(
                "*/v1/checkout/sessions",
                json!({ "id": "cs_test_1", "url": "https://checkout.stripe.com/c/pay/cs_test_1" }),
            )
            .with("*/v1/customers", json!({ "id": "cus_1" }))
            .prevent_stray_requests()
    }

    fn assert_form(form: &serde_json::Value, fields: &[(&str, &str)], absent: &[&str]) {
        for (name, value) in fields {
            assert_eq!(form[name], *value, "{name} in {form}");
        }
        for name in absent {
            assert!(form.get(name).is_none(), "{name} in {form}");
        }
    }

    #[tokio::test]
    async fn opens_a_tax_exclusive_session_that_collects_the_billing_address() {
        let shop = cluster(1).await;
        shop.on(0, async || {
            let http = sessions();
            let mut request = request("STRIPE-BILLING").await;
            let mut indivisible = request.lines[0].clone();
            (indivisible.title, indivisible.quantity) = ("Mug".into(), 3);
            indivisible.total = usd("10.00");
            request.lines.push(indivisible);
            let session = create(&stripe(None), &request).await.unwrap();
            assert_eq!(session.id, "cs_test_1");
            assert_eq!(session.url, "https://checkout.stripe.com/c/pay/cs_test_1");

            let sent = http.sent();
            let (id, expires) = (
                request.order.id.to_string(),
                request.expires_at.as_second().to_string(),
            );
            assert_form(
                &sent[0].data(),
                &[
                    ("mode", "payment"),
                    ("client_reference_id", &id),
                    ("success_url", "https://shop.test/shop/checkout/success"),
                    ("cancel_url", "https://shop.test/shop/checkout/cancel"),
                    ("expires_at", &expires),
                    ("automatic_tax[enabled]", "true"),
                    ("line_items[0][price_data][currency]", "usd"),
                    ("line_items[0][price_data][product_data][name]", "Shirt"),
                    ("line_items[0][price_data][unit_amount]", "1900"),
                    ("line_items[0][price_data][tax_behavior]", "exclusive"),
                    ("line_items[0][quantity]", "2"),
                    ("line_items[1][price_data][product_data][name]", "Mug × 3"),
                    ("line_items[1][price_data][unit_amount]", "1000"),
                    ("line_items[1][quantity]", "1"),
                    ("billing_address_collection", "required"),
                    ("customer_email", "ada@example.com"),
                    ("metadata[shop_order_id]", &id),
                    ("metadata[shop_attempt]", "1"),
                    ("payment_intent_data[metadata][shop_order_id]", &id),
                    ("payment_intent_data[metadata][shop_attempt]", "1"),
                ],
                &[
                    "customer",
                    "shipping_options[0][shipping_rate_data][type]",
                    "metadata[shop_prefix]",
                ],
            );
            assert_eq!(
                sent[0].header("idempotency-key"),
                Some(request.idempotency_key.as_str())
            );

            // A free order's session has no payment intent.
            request.order.total = Money::zero(request.order.currency).unwrap();
            create(&stripe(None), &request).await.unwrap();
            assert_form(
                &http.sent()[1].data(),
                &[("metadata[shop_order_id]", &id)],
                &["payment_intent_data[metadata][shop_order_id]"],
            );
        })
        .await;
    }

    #[tokio::test]
    async fn gives_a_shipped_order_a_customer_at_its_address_and_its_shipping_rate() {
        let shop = cluster(1).await;
        shop.on(0, async || {
            let http = sessions();
            let mut request = request("STRIPE-SHIPPED").await;
            request.order.shipping_address = Some(Json(
                Address::new("GB")
                    .name("Ada Lovelace")
                    .line1("12 St James's Square")
                    .city("London")
                    .postcode("SW1Y 4JH"),
            ));
            request.order.shipping_method =
                Some(Json(ShippingMethod::new("Express", usd("15.00"))));
            create(&stripe(Some("eu")), &request).await.unwrap();

            let sent = http.sent();
            assert!(
                sent[0].url().ends_with("/v1/customers"),
                "{}",
                sent[0].url()
            );
            assert_eq!(
                sent[0].header("idempotency-key"),
                Some(format!("eu-shop-order-{}-customer", request.order.id).as_str())
            );
            let mut address = Vec::new();
            for object in ["address", "shipping[address]"] {
                for (key, value) in [
                    ("country", "GB"),
                    ("line1", "12 St James's Square"),
                    ("city", "London"),
                    ("postal_code", "SW1Y 4JH"),
                ] {
                    address.push((format!("{object}[{key}]"), value));
                }
            }
            let mut fields: Vec<_> = address
                .iter()
                .map(|(name, value)| (name.as_str(), *value))
                .collect();
            fields.extend([
                ("name", "Ada Lovelace"),
                ("email", "ada@example.com"),
                ("shipping[name]", "Ada Lovelace"),
            ]);
            assert_form(
                &sent[0].data(),
                &fields,
                &["address[line2]", "address[state]"],
            );

            let rate = "shipping_options[0][shipping_rate_data]";
            assert_eq!(
                sent[1].header("idempotency-key"),
                Some(format!("eu-{}", request.idempotency_key).as_str())
            );
            assert_form(
                &sent[1].data(),
                &[
                    ("customer", "cus_1"),
                    (&format!("{rate}[type]"), "fixed_amount"),
                    (&format!("{rate}[display_name]"), "Express"),
                    (&format!("{rate}[fixed_amount][amount]"), "1500"),
                    (&format!("{rate}[fixed_amount][currency]"), "usd"),
                    (&format!("{rate}[tax_behavior]"), "exclusive"),
                    ("metadata[shop_prefix]", "eu"),
                    ("payment_intent_data[metadata][shop_prefix]", "eu"),
                ],
                &["billing_address_collection", "customer_email"],
            );
        })
        .await;
    }

    #[tokio::test]
    async fn merges_the_lines_past_stripes_limit_and_keeps_zero_decimal_amounts() {
        let shop = cluster(1).await;
        shop.on(0, async || {
            let request = request("STRIPE-MANY").await;
            let lines = vec![request.lines[0].clone(); 101];
            let merged = items(&lines).unwrap();
            assert_eq!(merged.len(), 100);
            assert_eq!(merged[0], ("Shirt".into(), 1900, 2));
            assert_eq!(merged[99], ("2 more items".into(), 7600, 1));

            let mut yen = request.lines[0].clone();
            yen.total = Money::of("1000", "JPY").unwrap();
            assert_eq!(items(&[yen]).unwrap(), [("Shirt".into(), 500, 2)]);
        })
        .await;
    }
}
