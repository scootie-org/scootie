//! Dev binary for the `alarm` applet. The multicall binary calls
//! [`scootie_alarm::applet_main`] directly; this only owns logging and the exit.

fn main() {
    let args = scootie_log::init_cli();
    std::process::exit(scootie_alarm::applet_main(args));
}
