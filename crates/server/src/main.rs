const USAGE: &str = "usage: farsight-server [--version | --help]";

fn main() {
    match std::env::args().nth(1).as_deref() {
        Some("--version" | "-V") => println!("farsight-server {}", env!("CARGO_PKG_VERSION")),
        Some("--help" | "-h") | None => println!("{USAGE}"),
        Some(other) => {
            eprintln!("unknown argument: {other}\n{USAGE}");
            std::process::exit(2);
        }
    }
}
