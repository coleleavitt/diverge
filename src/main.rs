fn main() {
    // One runtime for the whole run (src/runtime.rs); `exit` ends the process
    // without waiting for its threads, as it did for the std threads before.
    let runtime = match diverge::runtime::build() {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("diverge: cannot start the async runtime: {error}");
            std::process::exit(1);
        }
    };
    let _entered = runtime.enter();
    match diverge::run(std::env::args().skip(1)) {
        Ok(code) => std::process::exit(code),
        Err(error) => {
            eprint!("{}", error.stderr_text());
            std::process::exit(error.exit_code());
        }
    }
}
