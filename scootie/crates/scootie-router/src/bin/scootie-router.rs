fn main() {
    let args = scootie_log::init_cli();
    std::process::exit(scootie_router::applet_main(args));
}
