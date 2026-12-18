#![windows_subsystem = "windows"]

fn main() -> std::process::ExitCode {
    // Each failure exits with its own code (`screen_fix_protocol::exit`).
    match screen_fix_elevated::run_collector() {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(failure) => std::process::ExitCode::from(screen_fix_protocol::exit::collector_exit_code(failure.reason())),
    }
}
