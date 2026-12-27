use std::path::PathBuf;

use clap::Parser;

/// Поддерживаемые расширения видеофайлов (в нижнем регистре).
pub const VIDEO_EXTENSIONS: [&str; 16] = [
    "mp4", "mkv", "avi", "mov", "wmv", "flv", "webm", "m4v", "mpg", "mpeg", "ts", "mts", "m2ts",
    "3gp", "vob", "ogv",
];

/// Возвращает `true`, если расширение (без точки) входит в список видеоформатов.
pub fn is_supported_video_extension(extension: &str) -> bool {
    VIDEO_EXTENSIONS
        .iter()
        .any(|known| extension.eq_ignore_ascii_case(known))
}

fn parse_extension(raw: &str) -> Result<String, String> {
    let extension = raw.trim().trim_start_matches('.').to_ascii_lowercase();
    if extension.is_empty() {
        return Err(
            "пустое расширение; укажите видеоформаты через запятую, например mp4,mkv".into(),
        );
    }
    if !is_supported_video_extension(&extension) {
        return Err(format!(
            "неподдерживаемое расширение «{raw}»; доступны: {}",
            VIDEO_EXTENSIONS.join(", ")
        ));
    }
    Ok(extension)
}

fn parse_min_size_mb(raw: &str) -> Result<f64, String> {
    let value: f64 = raw
        .trim()
        .parse()
        .map_err(|_| "ожидается неотрицательное число в МБ, например 1 или 0.5".to_string())?;
    if !value.is_finite() || value < 0.0 {
        return Err("минимальный размер должен быть конечным неотрицательным числом в МБ".into());
    }
    if value * 1024.0 * 1024.0 >= u64::MAX as f64 {
        return Err("слишком большое значение минимального размера".into());
    }
    Ok(value)
}

/// Переводит значение из МБ (фактически МиБ: 1 МБ = 1024² байт) в байты с округлением вверх.
pub fn min_size_bytes(min_size_mb: f64) -> u64 {
    (min_size_mb * 1024.0 * 1024.0).ceil() as u64
}

/// Переводит порог `--delete-above` из МБ (фактически МиБ) в байты.
/// При переполнении возвращает `u64::MAX`: ни один файл не окажется строго больше.
pub fn delete_above_bytes(delete_above_mb: u64) -> u64 {
    delete_above_mb.saturating_mul(1024 * 1024)
}

/// Консольный интерфейс `video_dupes`.
#[derive(Debug, Parser)]
#[command(
    name = "video_dupes",
    version,
    about = "Быстрый поиск, сравнение и безопасное удаление дубликатов видеофайлов",
    long_about = "Рекурсивно ищет дубликаты видео по размеру, частичному хешу BLAKE3 (первые и последние \
                  64 КБ) и полному хешу BLAKE3. Без флага удаления только показывает найденные группы.",
    after_help = "Примеры:\n  video_dupes .\n  video_dupes \"D:\\Видео\" --interactive\n  \
                  video_dupes \"D:\\Видео\" --ext mp4,mkv --delete-all-except-oldest\n  \
                  video_dupes \"D:\\Видео\" --delete-all-except-newest --permanent --dry-run\n\n\
                  По умолчанию файлы перемещаются в системную корзину; безвозвратное удаление \
                  выполняется только с флагом --permanent."
)]
pub struct Cli {
    /// Директория для рекурсивного сканирования
    #[arg(value_name = "ПУТЬ", default_value = ".")]
    pub path: PathBuf,

    /// Минимальный размер видеофайла в МБ (0 отключает нижний порог; пустые файлы пропускаются всегда)
    #[arg(
        long,
        value_name = "МБ",
        default_value_t = 1.0,
        value_parser = parse_min_size_mb
    )]
    pub min_size: f64,

    /// Проверять только указанные видеоформаты через запятую, например: mp4,mkv
    #[arg(
        long = "ext",
        value_name = "РАСШИРЕНИЯ",
        value_delimiter = ',',
        value_parser = parse_extension
    )]
    pub extensions: Vec<String>,

    /// Не сканировать указанный каталог; можно повторять --exclude несколько раз
    #[arg(long, value_name = "ПУТЬ")]
    pub exclude: Vec<PathBuf>,

    /// Пошаговый интерактивный режим для каждой группы дубликатов
    #[arg(
        short = 'i',
        long,
        conflicts_with_all = ["delete_all_except_oldest", "delete_all_except_newest"]
    )]
    pub interactive: bool,

    /// Пакетно удалить все копии, кроме самого старого файла в каждой группе (с подтверждением)
    #[arg(
        long,
        conflicts_with_all = ["interactive", "delete_all_except_newest"]
    )]
    pub delete_all_except_oldest: bool,

    /// Пакетно удалить все копии, кроме самого нового файла в каждой группе (с подтверждением)
    #[arg(
        long,
        conflicts_with_all = ["interactive", "delete_all_except_oldest"]
    )]
    pub delete_all_except_newest: bool,

    /// Удалять только дубликаты с размером файла строго больше указанного значения в МБ
    /// (в пакетных режимах; без --delete-all-except-* и -i включает «оставить самый старый»)
    #[arg(long, value_name = "МБ")]
    pub delete_above: Option<u64>,

    /// Симуляция: показать план действий, не изменяя файлы
    #[arg(long)]
    pub dry_run: bool,

    /// Удалять безвозвратно через remove_file вместо перемещения в системную корзину
    #[arg(long)]
    pub permanent: bool,

    /// Просканировать заново, не используя сохранённый результат предыдущего сканирования
    #[arg(long)]
    pub rescan: bool,

    /// Служебный headless-режим: сохранить PNG-снимки ключевых экранов в папку
    #[arg(long, hide = true, value_name = "ПАПКА")]
    pub dump_ui_screens: Option<PathBuf>,

    /// Тихо выполнить автосортировку по сохранённому профилю и завершиться
    /// (планировщик задач; «Пылесос» в этом режиме запрещён)
    #[arg(long)]
    pub auto_sort: bool,

    /// Не выводить итог автосортировки (только вместе с --auto-sort)
    #[arg(long, requires = "auto_sort")]
    pub silent: bool,

    /// Запустить GUI сразу свёрнутым в системный трей (лёгкий фоновый таймер)
    #[arg(long)]
    pub minimized: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn video_extensions_are_case_insensitive() {
        assert!(is_supported_video_extension("MP4"));
        assert!(is_supported_video_extension("M2ts"));
        assert!(!is_supported_video_extension("txt"));
        assert!(!is_supported_video_extension("mp4 "));
        assert!(!is_supported_video_extension(""));
    }

    #[test]
    fn extension_parser_normalizes_and_rejects_non_video() {
        assert_eq!(parse_extension(" .MP4 ").unwrap(), "mp4");
        assert_eq!(parse_extension("mkv").unwrap(), "mkv");
        let error = parse_extension("exe").unwrap_err();
        assert!(error.contains("неподдерживаемое"));
        assert!(parse_extension("  ").is_err());
        assert!(parse_extension(".").is_err());
    }

    #[test]
    fn min_size_validation_and_conversion() {
        assert_eq!(parse_min_size_mb("1").unwrap(), 1.0);
        assert_eq!(parse_min_size_mb("0.5").unwrap(), 0.5);
        assert_eq!(min_size_bytes(1.0), 1_048_576);
        assert_eq!(min_size_bytes(0.5), 524_288);
        assert_eq!(min_size_bytes(0.000001), 2); // округление вверх
        assert_eq!(min_size_bytes(0.0), 0);
        assert!(parse_min_size_mb("-1").is_err());
        assert!(parse_min_size_mb("NaN").is_err());
        assert!(parse_min_size_mb("inf").is_err());
        assert!(parse_min_size_mb("abc").is_err());
    }

    #[test]
    fn cli_verifies_batch_and_interactive_conflicts() {
        use clap::CommandFactory;

        let cli = Cli::try_parse_from(["video_dupes", "--ext", "mp4,mkv", "--dry-run"]).unwrap();
        assert_eq!(cli.extensions, ["mp4", "mkv"]);
        assert!(cli.dry_run);

        assert!(
            Cli::try_parse_from(["video_dupes", "--interactive", "--delete-all-except-oldest"])
                .is_err()
        );
        assert!(
            Cli::try_parse_from([
                "video_dupes",
                "--delete-all-except-oldest",
                "--delete-all-except-newest"
            ])
            .is_err()
        );
        assert!(
            Cli::try_parse_from(["video_dupes", "--ext", "mp4,exe"]).is_err(),
            "неподдерживаемое расширение должно отклоняться clap"
        );
        let cli = Cli::try_parse_from(["video_dupes", "--delete-above", "500"]).unwrap();
        assert_eq!(cli.delete_above, Some(500));
        assert_eq!(delete_above_bytes(500), 500 * 1024 * 1024);
        assert!(Cli::try_parse_from(["video_dupes", "--delete-above", "abc"]).is_err());
        let dump = Cli::try_parse_from(["video_dupes", "--dump-ui-screens", "ui_screens"]).unwrap();
        assert_eq!(dump.dump_ui_screens, Some(PathBuf::from("ui_screens")));
        assert!(Cli::try_parse_from(["video_dupes", "--dump-ui-screens"]).is_err());
        Cli::command().debug_assert();
    }

    #[test]
    fn dump_ui_screens_flag_is_hidden_from_help() {
        use clap::CommandFactory;

        let help = Cli::command().render_help().to_string();
        assert!(!help.contains("dump-ui-screens"));
        assert!(!help.contains("ПАПКА"));
    }

    #[test]
    fn auto_sort_silent_and_minimized_flags_parse() {
        let cli = Cli::try_parse_from(["video_dupes", "--auto-sort", "--silent"]).unwrap();
        assert!(cli.auto_sort);
        assert!(cli.silent);
        assert!(!cli.minimized);
        let cli = Cli::try_parse_from(["video_dupes", "--minimized"]).unwrap();
        assert!(cli.minimized);
        assert!(!cli.auto_sort);
        // --silent имеет смысл только вместе с --auto-sort.
        assert!(Cli::try_parse_from(["video_dupes", "--silent"]).is_err());
    }
}
