//! The Checkout Session of an order: its line items, Stripe Tax, and when it closes.

use super::Stripe;
use crate::{CheckoutRequest, GatewaySession};

/// Open the request's session, with Stripe Tax on top of the order's total.
pub(super) async fn create(
    stripe: &Stripe,
    request: &CheckoutRequest,
) -> laravel::Result<GatewaySession> {
    let _ = (stripe, request);
    todo!("step 2: open a Stripe Checkout Session")
}
