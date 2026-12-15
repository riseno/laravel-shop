//! The shop's routes: the Stripe webhook, the fake gateway's checkout page, and the pages a
//! customer comes back to.

pub(crate) mod fake_checkout;
pub(crate) mod return_pages;
#[cfg(feature = "stripe")]
mod stripe_webhook;

#[cfg(feature = "stripe")]
pub(crate) use stripe_webhook::stripe_webhook;
