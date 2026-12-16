//! `shop:sweep`, which the scheduler runs every minute.

use laravel::console::{Console, clap};
use laravel::container::Registrar;

use crate::events::outbox;
use crate::models::refunding;
use crate::payments::webhooks;

/// How many webhooks a sweep takes.
const BATCH: u64 = 100;

/// Handle the webhooks that failed or whose server went down, send the refunds the gateway hasn't
/// taken, and publish the shop's events the `shop:outbox` tick hasn't. Each is under a lease, so
/// it's safe on every server at once.
#[derive(clap::Parser)]
#[command(name = "shop:sweep")]
pub(crate) struct SweepCommand;

#[laravel::console::command]
impl SweepCommand {
    async fn handle(self, console: &mut Console) -> laravel::Result<()> {
        let (mut handled, mut failed) = (0, 0);
        for (gateway, id) in webhooks::due_webhooks(BATCH).await? {
            match webhooks::handle(&gateway, &id).await? {
                Some(Ok(())) => handled += 1,
                Some(Err(_)) => failed += 1,
                None => {}
            }
        }
        let refunds = refunding::send_due().await?;
        let events = outbox::Outbox::publish().await?;
        console.success(format!(
            "Handled {handled} webhooks, sent {refunds} refunds and published {events} events."
        ));
        if failed > 0 {
            console.warn(format!(
                "{failed} webhooks failed and are left for the next sweep; the log says why."
            ));
        }
        Ok(())
    }
}

/// Register `shop:sweep`, and run it every minute on every server that runs the scheduler.
pub(crate) fn register(app: &mut Registrar) {
    app.commands().add::<SweepCommand>();
    app.schedule().command("shop:sweep").every_minute();
}
