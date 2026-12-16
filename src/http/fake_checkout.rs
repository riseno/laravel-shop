//! The fake gateway's checkout page, outside production: the order, and buttons that pay or
//! leave it as Stripe Checkout's would.

use laravel::container::Inject;
use laravel::prelude::*;
use laravel::view::Html;

use crate::payments::fake::CHECKOUT;
use crate::{FakeGateway, FakeSession, PaymentEvent, PaymentGateway};

/// `GET /shop/fake-checkout/{session}`: the order's number, lines, shipping and total, and while
/// it's open, buttons that pay it or go back.
pub(crate) async fn show(Params(id): Params<String>) -> laravel::Result<Html> {
    let (fake, session) = session(&id).await?;
    let shipping = (session.shipping.iter()).map(|method| (method.service.clone(), method.price));
    let lines: String = (session.lines.iter())
        .map(|line| {
            let title = match line.quantity {
                1 => line.title.clone(),
                quantity => format!("{quantity} × {}", line.title),
            };
            (title, line.total)
        })
        .chain(shipping)
        .map(|(title, total)| format!("<tr><td>{}</td><td>{total}</td></tr>\n", escape(&title)))
        .collect();
    let action = format!("{CHECKOUT}/{}", escape(&session.id));
    let buttons = match fake.retrieve_checkout(&session.id).await? {
        None => format!(
            r#"<form method="post" action="{action}/pay"><button>Pay {total}</button></form>
<form method="post" action="{action}/cancel"><button>Back to the shop</button></form>"#,
            total = session.total,
        ),
        Some(PaymentEvent::Paid { .. }) => "<p>This session is paid.</p>".to_owned(),
        Some(_) => "<p>This session has expired.</p>".to_owned(),
    };
    Ok(Html::raw(format!(
        r#"<!doctype html>
<html lang="en">
<meta charset="utf-8">
<title>Fake checkout</title>
<body style="font: 16px/1.5 system-ui, sans-serif; max-width: 32rem; margin: 2rem auto">
<h1>Fake checkout</h1>
<p>Order {order}.</p>
<table>
{lines}<tr><th>Total</th><th>{total}</th></tr>
</table>
<p>This is the fake gateway's page, which takes no money: paying sends the webhook a Stripe payment would.</p>
{buttons}
</body>
</html>"#,
        order = escape(&session.number),
        total = session.total,
    )))
}

/// `POST /shop/fake-checkout/{session}/pay`: pay the session, then on to its success URL.
pub(crate) async fn pay(Params(id): Params<String>) -> laravel::Result<Redirect> {
    let (fake, session) = session(&id).await?;
    fake.pay(&session.id).await?;
    let back = session
        .success_url
        .replace("{CHECKOUT_SESSION_ID}", &session.id);
    Ok(Redirect::to(back).status(303))
}

/// `POST /shop/fake-checkout/{session}/cancel`: back to its cancel URL, leaving the session open,
/// as Stripe's back link does. Stripe fills `{CHECKOUT_SESSION_ID}` in the success URL alone.
pub(crate) async fn cancel(Params(id): Params<String>) -> laravel::Result<Redirect> {
    let (_, session) = session(&id).await?;
    Ok(Redirect::to(session.cancel_url).status(303))
}

/// The fake and its session, or a `404` for one it didn't open or forgot when the server
/// restarted.
async fn session(id: &str) -> laravel::Result<(Inject<FakeGateway>, FakeSession)> {
    let fake = laravel::resolve::<FakeGateway>().await?;
    let session = (fake.sessions().into_iter())
        .find(|session| session.id == id)
        .or_abort(404)?;
    Ok((fake, session))
}

fn escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}
