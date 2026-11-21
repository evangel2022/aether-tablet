pub use crate::core_loop::a0::identity::TestPrincipal as TP;

fn production_reexport_use() {
    let _ = TP::new("fixture", "TEST IDENTITY");
}
