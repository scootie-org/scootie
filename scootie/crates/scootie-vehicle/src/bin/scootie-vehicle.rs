//! `scootie-vehicle` dev wrapper.
//!
//! The applet body lives in [`scootie_vehicle::applet_main`]; the multicall
//! binary calls it directly. This bin stays for integration tests and manual
//! debugging.

fn main() {
    let args = scootie_log::init_cli();
    std::process::exit(scootie_vehicle::applet_main(args));
}
