fn main() {
    std::process::exit(ns_cli::dispatch::main(std::env::args().skip(1).collect()));
}
