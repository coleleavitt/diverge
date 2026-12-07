fn main() {
    match diverge::run(std::env::args().skip(1)) {
        Ok(code) => std::process::exit(code),
        Err(error) => {
            eprint!("{}", error.stderr_text());
            std::process::exit(error.exit_code());
        }
    }
}
