//! Settling payment events: a paid session pays its order, or is late; an expired one closes;
//! a refund made in the dashboard or failed since is recorded.

use super::PaymentEvent;
use crate::ShopPayment;

/// Do what the event says, once however often it comes.
pub(crate) async fn process(event: PaymentEvent) -> laravel::Result<()> {
    match event {
        PaymentEvent::Paid { session_id, .. } | PaymentEvent::Expired { session_id, .. } => {
            let Some(payment) = ShopPayment::find_session(&session_id).await? else {
                return Err(laravel::Error::msg(format!(
                    "no shop payment has checkout session `{session_id}` yet"
                )));
            };
            let _ = payment;
            todo!("step 3: settle a paid or expired session")
        }
        PaymentEvent::Refunded { .. } | PaymentEvent::RefundFailed { .. } => {
            todo!("step 3: record a refund from the gateway")
        }
    }
}
