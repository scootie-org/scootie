//! Dev binary for the `bluetooth` applet. The multicall binary calls
//! [`scootie_bluetooth::applet_main`] directly; this only owns logging and the
//! exit.

fn main() {
    let args = scootie_log::init_cli();
    std::process::exit(scootie_bluetooth::applet_main(args));
}
