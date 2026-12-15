//! The pages a customer comes back to from the gateway's: success, which settles the payment from
//! the gateway before its webhook comes, and cancel, which leaves the order pending.

use laravel::container::Registrar;

/// The success and cancel routes.
pub(crate) fn register(app: &mut Registrar) {
    let _ = app;
    // step 3: `GET /shop/checkout/success?session_id={CHECKOUT_SESSION_ID}`, which Stripe fills
    // in, and `GET /shop/checkout/cancel?order={id}`, as Stripe fills nothing in a cancel URL; on
    // to SHOP_SUCCESS_URL and SHOP_CANCEL_URL with `?order={id}`, or `&order={id}` when the URL
    // has a query already.
}
