pub use crate::core_loop::a0 as bridge;

fn production_intermediate_use() {
    let _ = bridge::identity::TestPrincipal::new("fixture", "TEST IDENTITY");
}
