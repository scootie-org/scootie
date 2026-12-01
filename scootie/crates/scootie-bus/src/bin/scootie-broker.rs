//! Dev binary for the `broker` applet. The multicall binary calls
//! [`scootie_bus::applet_main`] directly; this only owns logging and the exit.

fn main() {
    let args = scootie_log::init_cli();
    std::process::exit(scootie_bus::applet_main(args));
}
