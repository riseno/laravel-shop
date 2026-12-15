use laravel::http::{IntoResponse, Redirect, Response};
use laravel_orders::Order;

use crate::ShopPayment;

/// The shop's calls: [`checkout`](Shop::checkout), [`resume`](Shop::resume),
/// [`cancel`](Shop::cancel) and [`refund`](Shop::refund).
///
/// ```no_run
/// use laravel_cart::Cart;
/// use laravel_shop::prelude::*;
///
/// async fn checkout() -> laravel::Result<ShopCheckout> {
///     Shop::checkout(&Cart::current().await?).await
/// }
/// ```
#[derive(Debug)]
pub struct Shop;

/// What a checkout gives: the order it placed, its payment, and the URL where the customer pays.
/// A handler returns it as is, a `303 See Other` to the URL.
///
/// ```no_run
/// use laravel_cart::Cart;
/// use laravel_shop::prelude::*;
///
/// # async fn example(cart: Cart) -> laravel::Result<()> {
/// let checkout = Shop::checkout(&cart).await?;
/// println!("order {} pays at {}", checkout.order.number, checkout.url);
/// # Ok(()) }
/// ```
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct ShopCheckout {
    pub order: Order,
    pub payment: ShopPayment,
    /// The gateway's page, such as Stripe Checkout's.
    pub url: String,
}

impl IntoResponse for ShopCheckout {
    fn into_response(self) -> Response {
        Redirect::to(self.url).status(303).into_response()
    }
}
