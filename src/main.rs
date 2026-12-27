#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::env;
use std::ffi::OsString;

use clap::Parser;

use video_dupes::app;
use video_dupes::cli::Cli;

fn main() {
    let args: Vec<OsString> = env::args_os().collect();
    let auto_sort_requested = args
        .iter()
        .skip(1)
        .any(|argument| argument == "--auto-sort");
    let minimized_requested = args
        .iter()
        .skip(1)
        .any(|argument| argument == "--minimized");
    let want_gui = !auto_sort_requested
        && (args.len() <= 1
            || args.get(1).is_some_and(|argument| argument == "--gui")
            || minimized_requested);
    if want_gui {
        let result = if minimized_requested {
            video_dupes::gui::run_minimized()
        } else {
            video_dupes::gui::run()
        };
        if let Err(error) = result {
            eprintln!("Ошибка GUI: {error}");
        }
        return;
    }

    // CLI-режим (`--silent`, `--dump-ui-screens`, пакетная обработка) всегда
    // работает без звука.
    video_dupes::sound::disable_for_cli();

    #[cfg(all(windows, not(debug_assertions)))]
    unsafe {
        // Release-бинарник собран как windows-subsystem. Если его всё же
        // запустили из консоли с аргументами, подхватываем родительский консоль.
        windows_sys::Win32::System::Console::AttachConsole(
            windows_sys::Win32::System::Console::ATTACH_PARENT_PROCESS,
        );
    }

    let cli = Cli::parse_from(args);
    if cli.auto_sort {
        match video_dupes::smart_organizer::run_auto_sort(cli.silent) {
            Ok(report) => {
                if !report.errors.is_empty() && !cli.silent {
                    std::process::exit(1);
                }
                return;
            }
            Err(error) => {
                if !cli.silent {
                    eprintln!("Ошибка автосортировки: {error}");
                }
                std::process::exit(1);
            }
        }
    }
    if let Err(error) = app::run(cli) {
        eprintln!("Ошибка: {error:#}");
        std::process::exit(1);
    }
}
