fn main() {
    herdr_core::platform::unblock_signals();
    std::process::exit(herdr_core::cli::main());
}
