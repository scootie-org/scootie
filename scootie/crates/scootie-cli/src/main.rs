//! Dev/test wrapper. The applet body lives in [`scootie_cli::applet_main`];
//! the multicall binary dispatches to the same function.

fn main() {
    let args = scootie_log::init_cli();
    std::process::exit(scootie_cli::applet_main(args));
}
