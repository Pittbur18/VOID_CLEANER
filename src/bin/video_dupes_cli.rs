//! Консольный helper для `.cmd`-обёрток.
//!
//! Основной `VOID_CLEANER.exe` собран как windows-subsystem, чтобы не показывать
//! консоль при двойном клике. `cmd.exe` не ждёт такие GUI-процессы в batch-
//! файлах, поэтому обёртки вызывают этот обычный console-subsystem бинарник.
//! Вся бизнес-логика у него та же (`video_dupes::app`).

use clap::Parser;

use video_dupes::app;
use video_dupes::cli::Cli;

fn main() {
    let cli = Cli::parse();
    if let Err(error) = app::run(cli) {
        eprintln!("Ошибка: {error:#}");
        std::process::exit(1);
    }
}
