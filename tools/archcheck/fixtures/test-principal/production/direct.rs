use crate::core_loop::a0::identity::TestPrincipal;

fn production_direct_use() {
    let _ = TestPrincipal::new("fixture", "TEST IDENTITY");
}
