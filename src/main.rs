mod cli;

fn main() {
    if let Err(e) = cli::run() {
        if e.downcast_ref::<std::io::Error>()
            .is_some_and(|e| e.kind() == std::io::ErrorKind::BrokenPipe)
        {
            return;
        }
        eprintln!("error: {e:#}");
        std::process::exit(omengrep::EXIT_ERROR);
    }
}
