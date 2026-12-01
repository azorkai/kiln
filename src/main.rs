#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let code = match args.first().map(String::as_str) {
        None => match kiln::app::run() {
            Ok(()) => 0,
            Err(e) => {
                attach_console();
                eprintln!("kiln: cannot open the window: {e}");
                1
            }
        },
        // The elevated writer started by the window or the CLI. No console output.
        Some("--helper") => kiln::job::helper_main(&args),
        Some(_) => {
            attach_console();
            kiln::cli::run(&args)
        }
    };
    std::process::exit(code);
}

/// Release builds use the Windows GUI subsystem (no console window pops up when the app is
/// started from Explorer). When run from a terminal with arguments, print to that terminal.
fn attach_console() {
    #[cfg(windows)]
    // SAFETY: plain Win32 call without pointers.
    unsafe {
        use windows_sys::Win32::System::Console::{ATTACH_PARENT_PROCESS, AttachConsole};
        AttachConsole(ATTACH_PARENT_PROCESS);
    }
}
