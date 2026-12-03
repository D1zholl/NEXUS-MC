#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

fn main() {
    let previous_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let _ = nexus_mc::logging::fatal_to_disk(&format!("PANIC: {info}"));
        previous_hook(info);
    }));

    if let Err(error) = nexus_mc::headless::run_from_args() {
        // In GUI builds there is no console, so always leave a trace on disk.
        let _ = nexus_mc::logging::fatal_to_disk(&format!("{error:#}"));
        use std::io::Write;
        let _ = writeln!(std::io::stderr(), "NEXUS MC: {error:#}");
        std::process::exit(1);
    }
}
