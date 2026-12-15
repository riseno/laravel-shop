//! laravel-rewards: points for a paid order, taken back on a refund.

use laravel::container::Registrar;

/// Listen for paid and refunded orders, earning `rule` for a customer of type `U`.
#[expect(clippy::extra_unused_type_parameters, reason = "step 4 uses it")]
pub(crate) fn register<U: laravel_rewards::HasPoints>(app: &mut Registrar, rule: &str) {
    let _ = (app, rule);
    // step 4: earn `rule` on `OrderPaid`, and take its share back on `OrderRefunded`.
}
