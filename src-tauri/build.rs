//! P1-7B: teach tauri-build which commands this crate defines.
//!
//! # Why this file must name them
//!
//! Tauri v2 gates every `#[tauri::command]` behind its ACL. A capability is built
//! from *permissions*, and a permission only exists if something declared the
//! command it covers. Naming them here makes tauri-build emit
//! `allow-<command>` / `deny-<command>` for exactly these four and nothing else --
//! which is what lets `capabilities/default.json` grant them individually instead
//! of opening a wildcard.
//!
//! The list is deliberately literal rather than derived: a wildcard would mean any
//! future command is reachable from the renderer the moment it is written, and the
//! whole point of the capability file is that reachability is a decision someone
//! made on purpose.
fn main() {
    tauri_build::try_build(
        tauri_build::Attributes::new().app_manifest(
            tauri_build::AppManifest::new().commands(&[
                "get_provider_status",
                "save_provider_config",
                "save_api_key",
                "clear_api_key",
                "save_ui_locale",
                "open_artifact",
                "auth_get_state",
                "auth_initialize",
                "auth_login",
                "auth_get_session",
                "auth_logout",
                "auth_reset_begin",
                "auth_reset_complete",
                "auth_change_password",
            ]),
        ),
    )
    .expect("failed to run tauri-build");
}
