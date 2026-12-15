//! The shop's glue to Stripe and to the optional store crates.

#[cfg(feature = "invoices")]
pub(crate) mod invoices;
pub(crate) mod organization;
#[cfg(feature = "rewards")]
pub(crate) mod rewards;
#[cfg(feature = "stripe")]
pub(crate) mod stripe;
