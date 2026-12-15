//! The foundation: the shop's tables migrate, and Stripe's webhook takes only events it signed,
//! each stored once.

mod common;

#[tokio::test]
async fn migrates_the_shop_tables() {
    let shop = common::cluster(1).await;
    for table in ["shop_payments", "shop_refunds", "shop_webhooks"] {
        let exists = shop
            .on(0, async || {
                laravel::db::default_connection()?
                    .schema()
                    .has_table(table)
                    .await
            })
            .await;
        assert!(exists.unwrap(), "there's no `{table}` table");
    }
}

#[cfg(feature = "stripe")]
mod stripe {
    use super::*;
    use common::WEBHOOK_SECRET;
    use laravel::testing::prelude::*;
    use laravel_shop::sign_stripe_webhook;

    const WEBHOOK: &str = "/shop/stripe/webhook";

    /// A paid session's event for order 42, which has no shop payment.
    const PAID: &str = r#"{"id":"evt_1","type":"checkout.session.completed","data":{"object":{"object":"checkout.session","id":"cs_unknown","status":"complete","payment_intent":"pi_1","payment_status":"paid","amount_total":1000,"total_details":{"amount_tax":0},"currency":"usd","metadata":{"shop_order_id":"42","shop_attempt":"1"}}}}"#;

    fn signed(secret: &str) -> String {
        sign_stripe_webhook(
            PAID.as_bytes(),
            secret,
            laravel::time::Timestamp::now().as_second(),
        )
    }

    #[tokio::test]
    async fn refuses_an_event_without_a_good_signature() {
        let shop = common::cluster(1).await;
        let app = &shop.apps[0];
        app.post(WEBHOOK).body(PAID).await.assert_status(400);
        app.post(WEBHOOK)
            .header("accept", "application/json")
            .header("stripe-signature", signed("whsec_other"))
            .body(PAID)
            .await
            .assert_status(400)
            .assert_json_path("error", "invalid_signature");
        let stale = sign_stripe_webhook(PAID.as_bytes(), WEBHOOK_SECRET, 1_000_000_000);
        app.post(WEBHOOK)
            .header("stripe-signature", stale)
            .body(PAID)
            .await
            .assert_status(400);
        app.assert_database_empty("shop_webhooks").await;
    }

    #[tokio::test]
    async fn stores_a_signed_event_once_and_keeps_it_until_it_can_be_handled() {
        let shop = common::cluster(2).await;
        let send = async |i: usize| {
            shop.apps[i]
                .post(WEBHOOK)
                .header("stripe-signature", signed(WEBHOOK_SECRET))
                .body(PAID)
                .await
        };
        send(0).await.assert_successful().assert_json_path(
            "result",
            r#"Deferred("no shop payment has checkout session `cs_unknown` yet")"#,
        );
        send(1)
            .await
            .assert_successful()
            .assert_json_path("result", "Duplicate");
        shop.apps[0].assert_database_count("shop_webhooks", 1).await;
        shop.apps[0]
            .assert_database_has(
                "shop_webhooks",
                serde_json::json!({ "event_id": "evt_1", "attempts": 1 }),
            )
            .await;
    }
}
