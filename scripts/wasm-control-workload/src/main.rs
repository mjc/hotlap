use std::process::ExitCode;

use wasm_control_workload as workload;

const USAGE: &str = "usage: wasm-control-workload {checksum|cpu|generic|alloc|wait}";

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match run(&args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("{message}");
            ExitCode::from(2)
        }
    }
}

fn run(args: &[String]) -> Result<(), String> {
    let [mode] = args else {
        return Err(USAGE.to_owned());
    };
    match mode.as_str() {
        "checksum" => println!("{}", workload::control_checksum()),
        "cpu" => println!(
            "{}",
            workload::cpu_loop(workload::CPU_SEED, workload::CPU_ROUNDS)
        ),
        "generic" => println!(
            "{}",
            workload::generic_callee(workload::CPU_SEED, workload::CPU_ROUNDS)
        ),
        "alloc" => {
            let report = workload::allocate_and_retain(workload::ALLOC_ROUNDS);
            println!(
                "checksum={} retained={} peak={} growth={}",
                report.checksum, report.retained_bytes, report.peak_capacity, report.growth_steps
            );
        }
        "wait" => {
            workload::wait(workload::WAIT_MILLIS);
            println!("waited={}", workload::WAIT_MILLIS);
        }
        _ => return Err(USAGE.to_owned()),
    }
    Ok(())
}
