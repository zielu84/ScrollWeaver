fn main() {
    if let Err(err) = scrollweaver::cli::run() {
        eprintln!("Error: {err:#}");
        std::process::exit(err.downcast_ref::<scrollweaver::cli::ExitStatus>().map_or(1, |s| s.code()));
    }
}
