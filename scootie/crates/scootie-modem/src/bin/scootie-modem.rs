//! Dev binary for the `modem` applet. The multicall binary calls
//! [`scootie_modem::applet_main`] directly; this only owns logging and the exit.

fn main() {
    let args = scootie_log::init_cli();
    std::process::exit(scootie_modem::applet_main(args));
}
