//! Dev binary for the `ecu` applet. The multicall binary calls
//! [`scootie_ecu::applet_main`] directly; this only owns logging and the exit.

fn main() {
    let args = scootie_log::init_cli();
    std::process::exit(scootie_ecu::applet_main(args));
}
