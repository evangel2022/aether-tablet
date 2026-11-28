// P0-7.5: the desktop shell is a GUI app, not a console app.
//
// Without this attribute the executable is linked with the CONSOLE subsystem,
// so double-clicking it opens a black terminal window alongside the app — and
// that window is what a normal user sees first. `windows` is always set for the
// desktop target, so the attribute is unconditional here.
#![windows_subsystem = "windows"]

fn main() {
    aether_tablet_desktop_lib::run()
}
