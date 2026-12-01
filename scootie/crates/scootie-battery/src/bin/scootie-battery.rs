//! Dev binary for the `battery` applet. The multicall binary calls
//! [`scootie_battery::applet_main`] directly; this only owns logging and the
//! exit.

fn main() {
    let args = scootie_log::init_cli();
    std::process::exit(scootie_battery::applet_main(args));
}
