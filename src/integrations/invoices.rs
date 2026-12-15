//! laravel-invoices: an invoice when an order is paid, and a credit note for each refund.

use laravel::container::Registrar;

/// Listen for paid and refunded orders.
pub(crate) fn register(app: &mut Registrar) {
    let _ = app;
    // step 4: issue the invoice on `OrderPaid`, and a credit note on `OrderRefunded`.
}
