#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::env;
use std::ffi::OsString;
use std::path::PathBuf;

use clap::Parser;

use video_dupes::app;
use video_dupes::cli::Cli;

/// Просим Windows Per-Monitor V2 DPI awareness до создания первого окна.
/// Тогда `native_pixels_per_point` в GUI отражает реальный системный масштаб
/// (125–175%), который использует «умная» нормализация интерфейса.
#[cfg(windows)]
fn ensure_per_monitor_dpi_awareness() {
    // windows-sys в проекте собран без фичи Win32_UI_HiDpi, поэтому берём
    // единственную нужную функцию напрямую из системной user32.dll.
    #[link(name = "user32")]
    unsafe extern "system" {
        fn SetProcessDpiAwarenessContext(value: isize) -> i32;
    }
    const DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2: isize = -4;
    // SAFETY: вызов не работает с памятью процесса, а контекст — системная
    // константа. Ошибка безопасна и игнорируется: DPI awareness мог быть уже
    // задан манифестом или будет выставлен winit при создании event loop.
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
}

#[cfg(not(windows))]
fn ensure_per_monitor_dpi_awareness() {}

/// Запущен ли процесс с перенаправленным в канал (pipe) stdout.
///
/// Интерактивный запуск `VOID_CLEANER.exe "<папка>"` (Проводник, ярлык,
/// терминал) открывает GUI с этой папкой. Автоматизированные сценарии
/// (batch-тесты и скрипты, читающие вывод через pipe) сохраняют прежний
/// консольный режим сканирования переданной папки.
#[cfg(windows)]
fn stdout_is_pipe() -> bool {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetStdHandle(std_handle: u32) -> *mut core::ffi::c_void;
        fn GetFileType(file: *mut core::ffi::c_void) -> u32;
    }
    const STD_OUTPUT_HANDLE: u32 = 0xFFFF_FFF5;
    const FILE_TYPE_PIPE: u32 = 0x0003;
    // SAFETY: обе функции только читают состояние стандартного дескриптора
    // вывода и не работают с памятью процесса.
    let handle = unsafe { GetStdHandle(STD_OUTPUT_HANDLE) };
    if handle.is_null() {
        return false;
    }
    unsafe { GetFileType(handle) == FILE_TYPE_PIPE }
}

#[cfg(not(windows))]
fn stdout_is_pipe() -> bool {
    false
}

fn main() {
    ensure_per_monitor_dpi_awareness();
    let args: Vec<OsString> = env::args_os().collect();
    let auto_sort_requested = args
        .iter()
        .skip(1)
        .any(|argument| argument == "--auto-sort");
    let minimized_requested = args
        .iter()
        .skip(1)
        .any(|argument| argument == "--minimized");
    // Позиционный аргумент-папка (например, "%1" / "%V" из контекстного меню
    // Проводника) запускает GUI с этой папкой в качестве источника скана.
    let existing_folder = args.iter().skip(1).find_map(|argument| {
        let text = argument.to_string_lossy();
        if text.starts_with('-') {
            return None;
        }
        let path = PathBuf::from(argument);
        path.is_dir().then_some(path)
    });
    // Пакетные CLI-флаги имеют приоритет над запуском GUI по папке.
    let cli_batch_flags = args.iter().skip(1).any(|argument| {
        let text = argument.to_string_lossy();
        text.starts_with('-') && text.as_ref() != "--gui" && text.as_ref() != "--minimized"
    });
    let want_gui = !auto_sort_requested
        && !cli_batch_flags
        && (args.len() <= 1
            || args.get(1).is_some_and(|argument| argument == "--gui")
            || minimized_requested
            || (existing_folder.is_some() && !stdout_is_pipe()));
    if want_gui {
        let result = match (minimized_requested, existing_folder) {
            (true, Some(folder)) => video_dupes::gui::run_minimized_with_folder(folder),
            (true, None) => video_dupes::gui::run_minimized(),
            (false, Some(folder)) => video_dupes::gui::run_with_folder(folder),
            (false, None) => video_dupes::gui::run(),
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
        match video_dupes::smart_organizer::run_auto_sort_with_dry_run(cli.silent, cli.dry_run) {
            Ok(report) => {
                // --silent подавляет только текст: ошибка (например, отсутствие
                // исходной папки) обязана завершить процесс ненулевым кодом.
                if !report.errors.is_empty() {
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
