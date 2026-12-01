//! Dev/test wrapper. The dashboard body lives in
//! [`scootie_ui::applet_main`]; the multicall binary dispatches to the same
//! function.

fn main() {
    let args = scootie_log::init_cli();
    std::process::exit(scootie_ui::applet_main(args));
}
