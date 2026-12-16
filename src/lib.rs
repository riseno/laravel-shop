#![doc = include_str!("../README.md")]

mod console;
mod error;
mod events;
mod http;
mod integrations;
mod models;
mod payments;
mod service_provider;
pub mod testing;

#[cfg(test)]
extern crate self as laravel_shop;
#[cfg(test)]
#[path = "../tests/common/mod.rs"]
mod common;

pub use async_trait::async_trait;
pub use error::{Error, ShopError};
pub use events::outbox::Outbox;
pub use events::{OrderPaidLate, RefundFailed};
#[cfg(feature = "stripe")]
pub use integrations::stripe::sign as sign_stripe_webhook;
pub use models::*;
pub use payments::{
    CheckoutRequest, FakeGateway, FakeRefund, FakeSession, GatewaySession, GatewayTax,
    PaymentEvent, PaymentGateway,
};
pub use service_provider::{LatePayments, ShopConfig, ShopServiceProvider};

/// What most code needs: `use laravel_shop::prelude::*;`, with laravel-currency's `Money` and
/// `Currency` and Laravel's `ToSpan`, as in `2.hours()`, beside the package's own. It sits beside
/// laravel-orders' and laravel-cart's preludes; each has an `Error` of its own, so with them all in
/// scope, name it by its crate, as `laravel_shop::Error`.
pub mod prelude {
    pub use crate::{
        Error, FakeGateway, LatePayments, PaymentEvent, PaymentGateway, Shop, ShopCheckout,
        ShopConfig, ShopError, ShopPayment, ShopPaymentStatus, ShopRefund, ShopRefundKind,
        ShopRefundStatus, ShopServiceProvider,
    };
    pub use laravel::time::ToSpan;
    pub use laravel_currency::{Currency, Money};
}
