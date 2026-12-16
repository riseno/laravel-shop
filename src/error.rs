use laravel::errors::Status;
use serde::Serialize;
use serde_json::{Value, json};

/// Why the shop couldn't check out, take a webhook or refund. Its `Display` is for the developer,
/// and says what to do next in code; [`message`](Self::message) is for the customer, in plain
/// words; [`code`](Self::code) names it for a client.
///
/// The package's async calls return a `laravel::Error` that carries it. Returned from a handler
/// with `?`, a webhook that isn't Stripe's answers `400`, a session paid while it was being
/// closed `409`, an argument that's wrong `422`, the gateway out of reach `502`, and a setting
/// that's wrong `500`. A request that expects JSON, refused with a 4xx, gets
/// `{"message": .., "error": .., ..}`: the plain message, the code, and the error's fields, even
/// with `APP_DEBUG` off; the developer's message is logged at `debug`. The siblings' errors, such
/// as laravel-orders' `RefundTooLarge`, pass through as theirs. [`ShopError`] checks which it is,
/// and [`Error::from_laravel`] gets it back to match on its fields:
///
/// ```no_run
/// use laravel_shop::prelude::*;
///
/// # async fn example(mut order: laravel_orders::Order) -> laravel::Result<()> {
/// match Shop::cancel(&mut order).await {
///     Err(error) if error.is_session_paid() => { /* the webhook marks it paid: refund it */ }
///     result => { result?; }
/// }
/// # Ok(()) }
/// ```
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error, Status, Serialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum Error {
    /// A setting isn't one the shop can work with, as `message` says.
    #[error("{setting} {message}")]
    #[status(500)]
    Config { setting: String, message: String },

    /// The gateway couldn't be reached, or refused the call, as `message` says. Nothing changed.
    /// When it's `retryable`, try again, or let `shop:sweep` do it. When it isn't, the gateway
    /// refused the call for good, as Stripe does a refund of a disputed charge, so `shop:sweep`
    /// fails the refund and sends [`RefundFailed`](crate::RefundFailed). A gateway of the app's
    /// own says which:
    ///
    /// ```
    /// let refused = laravel_shop::Error::Gateway {
    ///     message: "The charge was disputed".into(),
    ///     retryable: false,
    /// };
    /// ```
    #[error("{message}")]
    #[status(502)]
    Gateway {
        message: String,
        /// Whether the same call can still work, as after a timeout, a rate limit or a `5xx`.
        #[serde(skip)]
        retryable: bool,
    },

    /// A webhook's `Stripe-Signature` is missing, bad or too old, as the reason says: it isn't
    /// from Stripe, or it's signed with another endpoint's secret.
    #[error(
        "The webhook's Stripe-Signature isn't valid ({0}): set SHOP_STRIPE_WEBHOOK_SECRET to the signing secret of this endpoint in Stripe's dashboard, and check the server's clock"
    )]
    #[status(400)]
    InvalidSignature(String),

    /// The checkout session was paid while the shop was closing it, though its webhook may not
    /// have come yet. The order will be marked paid.
    #[error(
        "The order's checkout session was paid while it was being closed, so the order wasn't cancelled: its webhook marks it paid, then refund it with Shop::refund(&mut order) if it must not ship"
    )]
    #[status(409)]
    SessionPaid,

    /// An argument isn't one the call can take. `reason` says what to fix in a customer's words,
    /// such as "This order has already been paid.", and is the `message` a JSON client gets;
    /// `message` says it for the developer, naming the call.
    ///
    /// ```
    /// use laravel_shop::Error;
    ///
    /// let error = Error::Invalid {
    ///     reason: "This order has already been paid.".into(),
    ///     message: "Shop::resume(&order) was given a paid order: show its receipt instead".into(),
    /// };
    /// assert_eq!(error.message(), "This order has already been paid.");
    /// ```
    #[error("{message}")]
    #[status(422)]
    Invalid {
        #[serde(skip)]
        reason: String,
        message: String,
    },

    /// Money was refused by laravel-currency, as its message says: an amount in another currency
    /// than the order's, or one too large.
    #[error(transparent)]
    #[status(422)]
    #[serde(skip)]
    Money(#[from] laravel_currency::Error),
}

impl Error {
    /// The error of a setting that's wrong, as `message` says.
    pub(crate) fn config(setting: &str, message: impl Into<String>) -> Self {
        Self::Config {
            setting: setting.to_owned(),
            message: message.into(),
        }
    }

    /// The error of a gateway that failed, as `message` says, for a call that can be tried again.
    pub(crate) fn gateway(message: impl Into<String>) -> Self {
        Self::Gateway {
            message: message.into(),
            retryable: true,
        }
    }

    /// What to tell the customer, in plain words, unlike the developer's `Display`. It's the
    /// `message` a JSON client gets.
    ///
    /// ```
    /// use laravel_shop::Error;
    ///
    /// let unsigned = Error::InvalidSignature("no v1 signature matches".into());
    /// assert_eq!(unsigned.message(), "That request isn't from Stripe.");
    /// assert!(unsigned.to_string().contains("SHOP_STRIPE_WEBHOOK_SECRET"));
    /// ```
    #[must_use]
    pub fn message(&self) -> String {
        match self {
            Self::Config { .. } => "Payments aren't set up yet.".to_owned(),
            Self::Gateway { .. } => {
                "We couldn't reach the payment provider. Please try again.".to_owned()
            }
            Self::InvalidSignature(_) => "That request isn't from Stripe.".to_owned(),
            Self::SessionPaid => "This order has just been paid.".to_owned(),
            Self::Invalid { reason, .. } => reason.clone(),
            Self::Money(error) => error.to_string(),
        }
    }

    /// The body a JSON client gets: the plain [`message`](Self::message), the
    /// [`code`](Self::code) as `error`, and the error's fields but a `message` of its own, which
    /// the plain message says.
    pub(crate) fn body(&self) -> Value {
        let mut body = json!({ "message": self.message(), "error": self.code() });
        if let Ok(Value::Object(tagged)) = serde_json::to_value(self)
            && let Some((_, Value::Object(fields))) = tagged.into_iter().next()
        {
            for (field, value) in fields {
                if field != "message" {
                    body[field] = value;
                }
            }
        }
        body
    }

    /// The package's error inside a `laravel::Error`, as the async calls return it.
    ///
    /// ```
    /// use laravel_shop::Error;
    ///
    /// let error: laravel::Error = Error::SessionPaid.into();
    ///
    /// assert!(matches!(Error::from_laravel(&error), Some(Error::SessionPaid)));
    /// ```
    #[must_use]
    pub fn from_laravel(error: &laravel::Error) -> Option<&Self> {
        error.downcast_ref::<Self>()
    }
}

/// The checks of [`ShopError`], each of a variant, with its doc comment and example, and the code
/// a client gets: the check's name without `is_`, unless it's given.
macro_rules! checks {
    (@code $method:ident) => { &stringify!($method)[3..] };
    (@code $method:ident $code:literal) => { $code };
    ($($method:ident => $variant:ident $(as $code:literal)?,)*) => {
        /// Checks on a `laravel::Error` for each error, so the common case needs no `match`:
        /// `error.is_gateway_failed()`. It's in the prelude. [`Error::from_laravel`] gets the
        /// error back, to match on its fields. No check shares a name with a store crate's, or
        /// laravel-ticketing's, so their preludes can be in scope with it.
        ///
        /// ```no_run
        /// use laravel_shop::prelude::*;
        ///
        /// # async fn example(mut order: laravel_orders::Order) -> laravel::Result<()> {
        /// match Shop::refund(&mut order).all().await {
        ///     Err(error) if error.is_gateway_failed() => { /* shop:sweep sends it again */ }
        ///     result => { result?; }
        /// }
        /// # Ok(()) }
        /// ```
        pub trait ShopError {
            $(
                #[doc = concat!("Whether this is [`Error::", stringify!($variant), "`].")]
                ///
                /// ```
                /// use laravel_shop::prelude::*;
                ///
                #[doc = concat!("fn refused(error: &laravel::Error) -> bool {\n    error.", stringify!($method), "()\n}")]
                /// ```
                fn $method(&self) -> bool;
            )*
        }

        impl Error {
            /// The error's name for a client, as JSON's `error` gives it: its check's name
            /// without `is_`, such as `gateway_failed` for
            /// [`is_gateway_failed`](ShopError::is_gateway_failed), but `invalid` for
            /// [`is_shop_invalid`](ShopError::is_shop_invalid), as the siblings name it.
            ///
            /// ```
            /// use laravel_shop::Error;
            ///
            /// assert_eq!(Error::SessionPaid.code(), "session_paid");
            /// ```
            #[must_use]
            pub fn code(&self) -> &'static str {
                match self {
                    $(Self::$variant { .. } => checks!(@code $method $($code)?),)*
                }
            }
        }

        impl ShopError for laravel::Error {
            $(
                fn $method(&self) -> bool {
                    matches!(self.downcast_ref(), Some(Error::$variant { .. }))
                }
            )*
        }
    };
}

checks! {
    is_shop_misconfigured => Config,
    is_gateway_failed => Gateway,
    is_signature_rejected => InvalidSignature as "invalid_signature",
    is_session_paid => SessionPaid,
    is_shop_invalid => Invalid as "invalid",
    is_shop_money_rejected => Money as "money_rejected",
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gives_json_clients_a_code_a_plain_message_and_the_fields() {
        assert_eq!(
            Error::InvalidSignature("no v1 signature matches".into()).body(),
            json!({ "message": "That request isn't from Stripe.", "error": "invalid_signature" }),
            "the reason stays in the log"
        );
        assert_eq!(
            Error::SessionPaid.body(),
            json!({ "message": "This order has just been paid.", "error": "session_paid" })
        );
        assert_eq!(
            Error::Invalid {
                reason: "This order has already been paid.".into(),
                message: "Shop::resume(&order) was given a paid order".into(),
            }
            .body(),
            json!({ "message": "This order has already been paid.", "error": "invalid" }),
            "the customer is told why, and the developer's message stays in the log"
        );
        assert_eq!(
            Error::gateway("Stripe: Invalid API Key provided: sk_test_***").body(),
            json!({
                "message": "We couldn't reach the payment provider. Please try again.",
                "error": "gateway_failed",
            }),
            "the gateway's answer stays in the log"
        );
        assert_eq!(
            Error::config("SHOP_SUCCESS_URL", "is ftp://x").body(),
            json!({ "message": "Payments aren't set up yet.", "error": "shop_misconfigured", "setting": "SHOP_SUCCESS_URL" })
        );

        let money = Error::Money(laravel_currency::Error::Overflow).body();
        assert_eq!(money["error"], "money_rejected");
        assert!(money["message"].as_str().unwrap().contains("too large"));
    }
}
