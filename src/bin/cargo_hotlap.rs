use clap::Parser;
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
    let mut stdout = CliWriter::stdout()?;
    let mut stderr = CliWriter::stderr()?;
    let raw_args: Vec<std::ffi::OsString> = std::env::args_os().collect();
    let json_arg = hotlap::raw_args_request_json(&raw_args);
    let cli = match hotlap::cargo_cli::CargoCli::try_parse_from(
        hotlap::cargo_cli::normalize_cargo_args(raw_args),
    ) {
        Ok(cli) => cli,
        Err(error) => {
            let mut output = hotlap::cli_parse_output(&error);
            if error.use_stderr() && json_arg {
                output.stdout = hotlap::json_error_envelope_for(
                    &error,
                    hotlap::output::ErrorStage::CliParse,
                    output.exit_code,
                );
            }
            hotlap::write_cli_output(&output, &mut stdout, &mut stderr)?;
            stdout.flush()?;
            stderr.flush()?;
            return Ok(output.exit_code);
        }
    };
    let json = cli.command.json();
    match hotlap::run_parsed_cargo_cli(cli) {
        Ok(output) => {
            hotlap::write_cli_output(&output, &mut stdout, &mut stderr)?;
            stdout.flush()?;
            stderr.flush()?;
            Ok(output.exit_code)
        }
        Err(error) => {
            if json {
                let _ = stdout.write_all(
                    hotlap::json_error_envelope_for(&*error, cargo_error_stage(&*error), 1)
                        .as_bytes(),
                );
                let _ = stdout.flush();
            }
            Err(error)
        }
    }
}

fn cargo_error_stage(error: &(dyn std::error::Error + 'static)) -> hotlap::output::ErrorStage {
    if error.to_string().to_ascii_lowercase().contains("cargo") {
        hotlap::output::ErrorStage::Cargo
    } else {
        hotlap::output::ErrorReason::from_error(error).default_stage()
    }
}
