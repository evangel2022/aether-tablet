use crate::core_loop::a0::identity::TestPrincipal;

fn allowed_test_only_use() {
    let _ = TestPrincipal::new("fixture", "TEST IDENTITY");
}
