//! rawDAWg executable: CLI entry (headless render, device listing, safe mode)
//! and the native dark GUI.
//!
//! On Windows it is a GUI program, in every build, so no terminal opens beside the window
//! (ADR 0026). The unit tests, built from this file too, stay a console program.
#![cfg_attr(all(windows, not(test)), windows_subsystem = "windows")]

mod audio;
mod calibrate;
mod cli;
mod console;
mod live_route;
mod plugins;
mod prefs;
mod theme;
mod ui;

use clap::Parser;

fn main() {
    let args = cli::Args::try_parse().unwrap_or_else(|e| {
        console::join_terminal();
        if e.use_stderr() && console::show_unprinted(&e.to_string()) {
            std::process::exit(e.exit_code());
        }
        e.exit()
    });
    let window = args.opens_window();
    if !window {
        console::join_terminal();
    }
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).format_timestamp_millis().init();
    let code = match cli::run(args) {
        Ok(code) => code,
        Err(e) => {
            let message = format!("rawDAWg: {e:#}");
            // only for the window: a box would hold up a render that runs unattended
            if !(window && console::show_unprinted(&message)) {
                eprintln!("{message}");
            }
            2
        }
    };
    std::process::exit(code);
}
