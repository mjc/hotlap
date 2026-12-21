use std::io::Write;

use hotlap::process::{CancellationScope, CliWriter};

fn main() {
    let cancellation = match CancellationScope::enter() {
        Ok(scope) => scope,
        Err(error) => {
            eprintln!("error: {error}");
            std::process::exit(1);
        }
    };
    let exit_code = match run() {
        Ok(exit_code) => exit_code,
        Err(error) => {
            if let Ok(mut stderr) = CliWriter::stderr() {
                let _ = stderr.write_all(hotlap::output::format_cli_error(&*error).as_bytes());
                let _ = stderr.flush();
            }
            1
        }
    };
    std::process::exit(i32::from(cancellation.exit_code().unwrap_or(exit_code)));
}

fn run() -> hotlap::backends::BackendResult<u8> {
    hotlap::run_cli_to_writers(
        std::env::args_os(),
        std::io::BufWriter::new(CliWriter::stdout()?),
        CliWriter::stderr()?,
    )
}
