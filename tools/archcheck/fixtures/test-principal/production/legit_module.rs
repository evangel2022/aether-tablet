#[path = "legit_target.rs"]
mod m;

fn legitimate_module_use() {
    let _ = m::VALUE;
}
