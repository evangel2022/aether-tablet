#[path = "included_secret.rs"]
mod x;

fn included_alias() {
    let _: x::TP;
}
