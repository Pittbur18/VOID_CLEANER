//! Сценарий работы консольного приложения и вывод результатов.

use std::collections::{BTreeSet, HashSet};
use std::fs;
use std::io::{self, BufRead, IsTerminal, Write};
use std::path::Path;
use std::time::SystemTime;

use anyhow::{Context, Result};
use chrono::{DateTime, Local};

use crate::cli::{Cli, VIDEO_EXTENSIONS, delete_above_bytes, min_size_bytes};
use crate::duplicates::{
    DuplicateGroup, HashStats, KeepStrategy, find_duplicate_groups_with_progress,
};
use crate::progress::{Progress, Stage};
use crate::removal::{
    DeleteStats, RemovalFailure, RemovalFailureKind, RemovalMode, RemovalOutcome,
    remove_scanned_file_detailed, validate_unchanged,
};
use crate::scan::{FileInfo, ScanStats, scan_directory_with_exclusions};
use crate::session::{self, SavedScan};

const KIB: f64 = 1024.0;
const MIB: f64 = 1024.0 * 1024.0;
const GIB: f64 = 1024.0 * 1024.0 * 1024.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RunMode {
    View,
    Interactive,
    Batch(KeepStrategy),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Flow {
    Continue,
    Quit,
}

#[derive(Debug)]
enum RemovalAttempt {
    Done,
    Failed,
    RecycleBinBlocked(RemovalFailure),
}

/// Точка входа приложения: разбор уже выполнен clap, здесь — вся работа.
pub fn run(cli: Cli) -> Result<()> {
    // В консольном режиме звуковые эффекты GUI не должны воспроизводиться.
    crate::sound::disable_for_cli();
    if let Some(directory) = cli.dump_ui_screens.as_deref() {
        let files = crate::gui::dump_ui_screens(directory).map_err(anyhow::Error::msg)?;
        println!(
            "Сохранено снимков: {} → {}",
            files.len(),
            directory.display()
        );
        for file in &files {
            println!("{}", file.display());
        }
        return Ok(());
    }
    let root = std::path::absolute(&cli.path).with_context(|| {
        format!(
            "не удалось определить абсолютный путь {}",
            cli.path.display()
        )
    })?;
    let allowed_extensions: Option<HashSet<String>> = if cli.extensions.is_empty() {
        None
    } else {
        Some(
            cli.extensions
                .iter()
                .map(|extension| extension.to_ascii_lowercase())
                .collect(),
        )
    };
    let minimum_bytes = min_size_bytes(cli.min_size);
    let mut removal_mode = if cli.permanent {
        RemovalMode::Permanent
    } else {
        RemovalMode::Trash
    };
    let run_mode = if cli.interactive {
        RunMode::Interactive
    } else if cli.delete_all_except_oldest {
        RunMode::Batch(KeepStrategy::Oldest)
    } else if cli.delete_all_except_newest {
        RunMode::Batch(KeepStrategy::Newest)
    } else if cli.delete_above.is_some() {
        // Без явного пакетного режима и без -i порог включает правило «оставить самый старый».
        RunMode::Batch(KeepStrategy::Oldest)
    } else {
        RunMode::View
    };
    let mut state_extensions: Vec<String> = allowed_extensions
        .as_ref()
        .map(|extensions| extensions.iter().cloned().collect())
        .unwrap_or_default();
    state_extensions.sort();
    let state_path = session::state_path_for(
        &root,
        minimum_bytes,
        &state_extensions,
        &cli.exclude,
        "exact-blake3",
    );

    print_intro(&root, &cli, run_mode, removal_mode);
    let progress = Progress::new(io::stderr().is_terminal());
    let saved_scan = if !cli.rescan && cached_scan_root_is_valid(&root) {
        state_path
            .as_deref()
            .and_then(|path| load_saved_scan(path, &root, minimum_bytes, &state_extensions))
    } else {
        None
    };
    let (scan_stats, hash_stats, mut groups, resumed) = if let Some(saved) = saved_scan {
        println!(
            "Загружен сохранённый результат прошлого сканирования — повторное сканирование не требуется."
        );
        (saved.scan_stats, saved.hash_stats, saved.groups, true)
    } else {
        progress.begin_stage(Stage::Scan, None, None);
        let outcome = scan_directory_with_exclusions(
            &root,
            allowed_extensions.as_ref(),
            minimum_bytes,
            &cli.exclude,
            &progress,
        )?;
        let mut hash_stats = HashStats::default();
        let groups = find_duplicate_groups_with_progress(outcome.files, &mut hash_stats, &progress);
        progress.clear();
        (outcome.stats, hash_stats, groups, false)
    };
    if resumed {
        groups = valid_saved_groups(&groups);
    }
    print_scan_stats(&scan_stats, &hash_stats);

    let mut delete_stats = DeleteStats::default();
    let stdin = io::stdin();
    let mut input = stdin.lock();
    let group_count = groups.len();

    if groups.is_empty() {
        clear_scan_state(state_path.as_deref());
        println!("Дубликаты не найдены.");
        print_totals(&scan_stats, &hash_stats, 0, &delete_stats, cli.dry_run);
        return Ok(());
    }
    if !resumed {
        save_scan_state(
            state_path.as_deref(),
            &root,
            minimum_bytes,
            &state_extensions,
            &scan_stats,
            &hash_stats,
            &groups,
        );
    }

    print_legend();

    match run_mode {
        RunMode::View => {
            for (index, group) in groups.iter().enumerate() {
                print_group(group, index + 1, groups.len());
            }
            println!(
                "Файлы не изменялись. Для удаления используйте --interactive, \
                 --delete-all-except-oldest или --delete-all-except-newest."
            );
        }
        RunMode::Interactive => {
            print_interactive_help(cli.dry_run);
            for (index, group) in groups.iter().enumerate() {
                print_group(group, index + 1, groups.len());
                match prompt_group(
                    group,
                    &mut input,
                    &mut removal_mode,
                    cli.dry_run,
                    &mut delete_stats,
                )? {
                    Flow::Continue => println!(),
                    Flow::Quit => break,
                }
            }
        }
        RunMode::Batch(strategy) => {
            for (index, group) in groups.iter().enumerate() {
                print_group(group, index + 1, groups.len());
            }
            batch_delete(
                &groups,
                strategy,
                removal_mode,
                cli.dry_run,
                &mut input,
                &mut delete_stats,
                cli.delete_above,
            )?;
        }
    }

    let remaining_groups = valid_saved_groups(&groups);
    update_scan_state(
        state_path.as_deref(),
        &root,
        minimum_bytes,
        &state_extensions,
        &scan_stats,
        &hash_stats,
        &remaining_groups,
    );
    print_totals(
        &scan_stats,
        &hash_stats,
        group_count,
        &delete_stats,
        cli.dry_run,
    );
    Ok(())
}

fn cached_scan_root_is_valid(root: &Path) -> bool {
    fs::symlink_metadata(root)
        .map(|metadata| metadata.file_type().is_dir() && !metadata.file_type().is_symlink())
        .unwrap_or(false)
}

fn load_saved_scan(
    path: &Path,
    root: &Path,
    minimum_bytes: u64,
    extensions: &[String],
) -> Option<SavedScan> {
    match session::load(path, root, minimum_bytes, extensions) {
        Ok(saved) => saved,
        Err(error) => {
            eprintln!(
                "Предупреждение: не удалось прочитать сохранённый результат сканирования: {error}; выполняется новое сканирование."
            );
            None
        }
    }
}

/// Убирает из загруженного снимка файлы, которые уже удалены или изменились
/// после сканирования. Группы с одной оставшейся копией больше не нужны.
fn valid_saved_groups(groups: &[DuplicateGroup]) -> Vec<DuplicateGroup> {
    let mut remaining = groups.to_vec();
    for group in &mut remaining {
        group.files.retain(|file| validate_unchanged(file).is_ok());
    }
    remaining.retain(|group| group.files.len() >= 2);
    remaining
}

#[allow(clippy::too_many_arguments)]
fn save_scan_state(
    path: Option<&Path>,
    root: &Path,
    minimum_bytes: u64,
    extensions: &[String],
    scan: &ScanStats,
    hash: &HashStats,
    groups: &[DuplicateGroup],
) {
    let Some(path) = path else {
        return;
    };
    if let Err(error) = session::save(path, root, minimum_bytes, extensions, scan, hash, groups) {
        eprintln!(
            "Предупреждение: не удалось сохранить результат сканирования для повторного запуска: {error}"
        );
    }
}

fn update_scan_state(
    path: Option<&Path>,
    root: &Path,
    minimum_bytes: u64,
    extensions: &[String],
    scan: &ScanStats,
    hash: &HashStats,
    remaining_groups: &[DuplicateGroup],
) {
    if remaining_groups.is_empty() {
        clear_scan_state(path);
    } else {
        save_scan_state(
            path,
            root,
            minimum_bytes,
            extensions,
            scan,
            hash,
            remaining_groups,
        );
    }
}

fn clear_scan_state(path: Option<&Path>) {
    if let Some(path) = path {
        if let Err(error) = session::remove(path) {
            eprintln!(
                "Предупреждение: не удалось удалить сохранённый результат сканирования: {error}"
            );
        }
    }
}

fn print_intro(root: &Path, cli: &Cli, run_mode: RunMode, removal_mode: RemovalMode) {
    println!("Поиск дубликатов видео: {}", root.display());
    println!("Форматы: {}", extension_description(&cli.extensions));
    if !cli.exclude.is_empty() {
        let excluded = cli
            .exclude
            .iter()
            .map(|path| path.display().to_string())
            .collect::<Vec<_>>()
            .join("; ");
        println!("Исключённые каталоги: {excluded}");
    }
    println!(
        "Минимальный размер: {}",
        minimum_size_description(cli.min_size)
    );
    println!(
        "Служебные каталоги Windows ($RECYCLE.BIN, System Volume Information) \
         не сканируются."
    );
    println!(
        "Режим: {}",
        mode_description(run_mode, removal_mode, cli.dry_run)
    );
    if let Some(limit_mb) = cli.delete_above {
        match run_mode {
            RunMode::Batch(_) => {
                println!(
                    "Фильтр удаления: только дубликаты с размером файла строго больше {limit_mb} МБ."
                );
            }
            _ => {
                println!(
                    "Примечание: --delete-above действует только в пакетных режимах и не ограничивает интерактивный выбор."
                );
            }
        }
    }
    println!();
}

fn extension_description(selected: &[String]) -> String {
    if selected.is_empty() {
        return format!("все поддерживаемые ({})", VIDEO_EXTENSIONS.len());
    }
    let selected: HashSet<&str> = selected.iter().map(String::as_str).collect();
    let names: Vec<&str> = VIDEO_EXTENSIONS
        .iter()
        .copied()
        .filter(|extension| selected.contains(extension))
        .collect();
    names.join(", ")
}

fn minimum_size_description(min_size_mb: f64) -> String {
    if min_size_mb == 0.0 {
        "без нижнего порога (пустые файлы пропускаются всегда)".into()
    } else {
        format!("{min_size_mb} МБ")
    }
}

fn mode_description(run_mode: RunMode, removal_mode: RemovalMode, dry_run: bool) -> String {
    let mut text = match run_mode {
        RunMode::View => "только просмотр".to_string(),
        RunMode::Interactive => "интерактивный".to_string(),
        RunMode::Batch(KeepStrategy::Oldest) => {
            "пакетное удаление: оставить самый старый".to_string()
        }
        RunMode::Batch(KeepStrategy::Newest) => {
            "пакетное удаление: оставить самый новый".to_string()
        }
    };
    if run_mode != RunMode::View {
        text.push_str(match removal_mode {
            RemovalMode::Trash => "; способ: системная корзина",
            RemovalMode::Permanent => "; способ: безвозвратное удаление",
        });
        if dry_run {
            text.push_str("; симуляция (--dry-run)");
        }
    }
    text
}

fn print_scan_stats(scan: &ScanStats, hash: &HashStats) {
    println!(
        "Видеофайлов найдено: {}; просканировано после фильтров: {}.",
        scan.video_files_found, scan.scanned_videos
    );

    let mut skipped = Vec::new();
    if scan.skipped_empty > 0 {
        skipped.push(format!("пустых файлов: {}", scan.skipped_empty));
    }
    if scan.skipped_small > 0 {
        skipped.push(format!(
            "меньше минимального размера: {}",
            scan.skipped_small
        ));
    }
    if scan.skipped_system_dirs > 0 {
        skipped.push(format!(
            "служебных каталогов Windows: {}",
            scan.skipped_system_dirs
        ));
    }
    if scan.metadata_errors > 0 {
        skipped.push(format!("ошибок метаданных: {}", scan.metadata_errors));
    }
    if scan.walk_errors > 0 {
        skipped.push(format!("ошибок обхода: {}", scan.walk_errors));
    }
    if !skipped.is_empty() {
        println!("Пропущено: {}.", skipped.join("; "));
    }

    println!(
        "Кандидатов одинакового размера: {}; вычислено частичных хешей: {}; полных хешей: {}.",
        hash.size_candidates, hash.partial_hashed, hash.full_hashed
    );
    println!();
}

fn print_legend() {
    println!("Обозначения:");
    println!(
        "  [СТАРЕЙШИЙ] / [НОВЕЙШИЙ] — файл, который остаётся при old / new \
         (при равном времени выбирается лучшее имя);"
    );
    println!(
        "  [ЛУЧШЕЕ ИМЯ] — самый короткий информативный вариант без признаков копии \
         вроде «(1)» или «copy»."
    );
    println!();
}

fn plural_files(count: u64) -> &'static str {
    let last_two = count % 100;
    let last = count % 10;
    if (11..=14).contains(&last_two) {
        "файлов"
    } else {
        match last {
            1 => "файл",
            2..=4 => "файла",
            _ => "файлов",
        }
    }
}

fn print_group(group: &DuplicateGroup, number: usize, total: usize) {
    let oldest = group.oldest_index();
    let newest = group.newest_index();
    let best = group.best_name_index();
    let file_count = group.files.len() as u64;

    println!(
        "Группа {number} из {total} — {} {}, размер каждого {}, всего {}; можно освободить {}.",
        file_count,
        plural_files(file_count),
        format_size(group.size),
        format_size(group.total_bytes()),
        format_size(group.wasted_bytes())
    );

    for (index, file) in group.files.iter().enumerate() {
        let mut labels = String::new();
        if index == oldest {
            labels.push_str("  [СТАРЕЙШИЙ]");
        }
        if index == newest {
            labels.push_str("  [НОВЕЙШИЙ]");
        }
        if index == best {
            labels.push_str("  [ЛУЧШЕЕ ИМЯ]");
        }

        println!("  [{}] {}{}", index + 1, file.path.display(), labels);
        println!(
            "      Имя: {} | Размер: {} | Изменён: {}",
            display_name(file),
            format_size(file.size),
            format_timestamp(file.modified)
        );
    }
    println!();
}

fn display_name(file: &FileInfo) -> String {
    file.path
        .file_name()
        .unwrap_or_else(|| file.path.as_os_str())
        .to_string_lossy()
        .into_owned()
}

fn format_timestamp(time: SystemTime) -> String {
    let local: DateTime<Local> = time.into();
    local.format("%Y-%m-%d %H:%M:%S").to_string()
}

/// Размер в человекочитаемом виде: ГБ, МБ, КБ или байты для совсем маленьких файлов.
/// 1 МБ = 1024² байт, 1 ГБ = 1024³ байт.
fn format_size(bytes: u64) -> String {
    let value = bytes as f64;
    if value >= GIB {
        format!("{:.2} ГБ", value / GIB)
    } else if value >= MIB {
        format!("{:.2} МБ", value / MIB)
    } else if value >= KIB {
        format!("{:.2} КБ", value / KIB)
    } else {
        format!("{bytes} Б")
    }
}

/// Объём в гигабайтах для сводок и итогов. Для очень малых ненулевых объёмов
/// добавляет знаки после запятой, чтобы не показывать вводящий в заблуждение ноль.
fn format_gb(bytes: u64) -> String {
    if bytes == 0 {
        return "0.000 ГБ".into();
    }
    let gigabytes = bytes as f64 / GIB;
    if gigabytes < 0.0000005 {
        format!("{gigabytes:.9} ГБ")
    } else if gigabytes < 0.001 {
        format!("{gigabytes:.6} ГБ")
    } else {
        format!("{gigabytes:.3} ГБ")
    }
}

fn print_interactive_help(dry_run: bool) {
    if dry_run {
        println!("Интерактивный режим (симуляция --dry-run: файлы не будут изменены).");
    } else {
        println!("Интерактивный режим. Для каждой группы введите:");
    }
    println!(
        "  номера через пробел, например «2 3» — удалить выбранные файлы (хотя бы один остаётся);"
    );
    println!("  old — удалить все, кроме самого старого;");
    println!("  new — удалить все, кроме самого нового;");
    println!("  skip или Enter — пропустить группу;");
    println!("  quit — завершить работу.");
    println!("  Если корзина не принимает файл, программа предложит удалить его безвозвратно.");
    println!();
}

fn prompt_line(prompt: &str, reader: &mut dyn BufRead) -> io::Result<Option<String>> {
    print!("{prompt}");
    io::stdout().flush()?;

    // read_until, а не read_line: случайные не-UTF-8 байты на stdin не должны
    // обрывать сессию ошибкой. Такая строка станет нераспознанной командой
    // (в интерактиве) или ответом «нет» (при подтверждении).
    let mut line = Vec::new();
    if reader.read_until(b'\n', &mut line)? == 0 {
        println!();
        return Ok(None);
    }
    // В терминале перевод строки после ввода уже показывает сама консоль.
    // При перенаправленном stdin (скрипты, тесты) ответа в выводе не видно,
    // поэтому добавляем перевод строки, чтобы следующие сообщения были отдельными.
    if !io::stdout().is_terminal() {
        println!();
    }
    Ok(Some(String::from_utf8_lossy(&line).into_owned()))
}

fn parse_selection(input: &str, file_count: usize) -> Result<Vec<usize>, String> {
    let mut selected = BTreeSet::new();
    for token in input.split_whitespace() {
        match token.parse::<usize>() {
            Ok(number) if (1..=file_count).contains(&number) => {
                selected.insert(number - 1);
            }
            Ok(number) => {
                return Err(format!(
                    "Номер {number} вне диапазона 1..={file_count}. Введите номера файлов через пробел, old, new, skip или quit."
                ));
            }
            Err(_) => {
                return Err(format!(
                    "Не удалось разобрать «{token}». Введите номера файлов через пробел, old, new, skip/Enter или quit."
                ));
            }
        }
    }

    if selected.is_empty() {
        Err("Номера файлов не указаны.".into())
    } else {
        Ok(selected.into_iter().collect())
    }
}

fn is_yes(input: &str) -> bool {
    matches!(
        input.trim().to_lowercase().as_str(),
        "y" | "yes" | "д" | "да"
    )
}

/// Перед удалением проверяет все файлы группы, которые остаются. Если хотя бы
/// один из них изменился или исчез после сканирования, удалять остальные копии
/// нельзя: группа пропускается целиком, чтобы не потерять последнюю целую
/// копию содержимого.
fn ensure_unchanged_survivors(
    group: &DuplicateGroup,
    selected_for_removal: &[usize],
    stats: &mut DeleteStats,
) -> bool {
    let mut survivors = 0_usize;
    for (index, file) in group.files.iter().enumerate() {
        if selected_for_removal.contains(&index) {
            continue;
        }
        survivors += 1;
        if let Err(reason) = validate_unchanged(file) {
            stats.record_skipped_group();
            eprintln!(
                "Предупреждение: группа пропущена, удаление отменено: сохраняемый файл {}: {reason}",
                file.path.display()
            );
            return false;
        }
    }

    if survivors == 0 {
        stats.record_skipped_group();
        eprintln!(
            "Предупреждение: группа пропущена, удаление отменено: не выбран ни один сохраняемый файл."
        );
        return false;
    }
    true
}

fn prompt_group(
    group: &DuplicateGroup,
    reader: &mut dyn BufRead,
    mode: &mut RemovalMode,
    dry_run: bool,
    stats: &mut DeleteStats,
) -> Result<Flow> {
    loop {
        let Some(line) = prompt_line("Действие (номера | old | new | skip | quit): ", reader)?
        else {
            println!("Ввод завершён — выходим из интерактивного режима.");
            return Ok(Flow::Quit);
        };
        let input = line.trim();

        if input.is_empty() || input.eq_ignore_ascii_case("skip") {
            println!("Группа пропущена.");
            return Ok(Flow::Continue);
        }

        let command = input.to_lowercase();
        if command == "quit" || command == "q" {
            println!("Завершение по команде quit.");
            return Ok(Flow::Quit);
        }

        let (selected, keeper_message): (Vec<usize>, Option<String>) = if command == "old"
            || command == "new"
        {
            let strategy = if command == "old" {
                KeepStrategy::Oldest
            } else {
                KeepStrategy::Newest
            };
            let keeper = strategy.keeper_index(&group.files);
            let which = if command == "old" {
                "старого"
            } else {
                "нового"
            };
            let message = format!(
                "Оставляем [{}] {}; удаляем все остальные по правилу «кроме самого {which}».",
                keeper + 1,
                group.files[keeper].path.display()
            );
            let selected = (0..group.files.len())
                .filter(|&index| index != keeper)
                .collect();
            (selected, Some(message))
        } else {
            match parse_selection(input, group.files.len()) {
                Ok(indices) => {
                    if indices.len() == group.files.len() {
                        println!(
                            "Нельзя удалить все копии группы: хотя бы один файл должен остаться. \
                             Введите другие номера, old, new, skip или quit."
                        );
                        continue;
                    }
                    (indices, None)
                }
                Err(message) => {
                    println!("{message}");
                    continue;
                }
            }
        };

        // Сохраняемые файлы проверяются до удаления любых копий группы. Это
        // защищает от ситуации, когда keeper изменился или исчез, пока
        // пользователь читал список и подтверждал действие.
        if !ensure_unchanged_survivors(group, &selected, stats) {
            return Ok(Flow::Continue);
        }
        if let Some(message) = keeper_message {
            println!("{message}");
        }

        for index in selected {
            let file = &group.files[index];
            match execute_removal(file, *mode, dry_run, stats) {
                RemovalAttempt::Done | RemovalAttempt::Failed => {}
                RemovalAttempt::RecycleBinBlocked(failure) => {
                    if offer_permanent_after_recycle_block(file, &failure, reader)? {
                        *mode = RemovalMode::Permanent;
                        println!(
                            "Переключение на безвозвратное удаление (--permanent) для этого \
                             и последующих выбранных файлов."
                        );
                        let _ = execute_removal(file, *mode, dry_run, stats);
                    } else {
                        stats.record_failure();
                        println!(
                            "Файл оставлен; остальные выбранные файлы этой группы не изменены. \
                             Очистите корзину или запустите с --permanent."
                        );
                        break;
                    }
                }
            }
        }
        return Ok(Flow::Continue);
    }
}

fn batch_delete(
    groups: &[DuplicateGroup],
    strategy: KeepStrategy,
    mode: RemovalMode,
    dry_run: bool,
    reader: &mut dyn BufRead,
    stats: &mut DeleteStats,
    delete_above_mb: Option<u64>,
) -> Result<()> {
    let threshold_bytes = delete_above_mb.map(delete_above_bytes);
    let eligible_groups: Vec<&DuplicateGroup> = groups
        .iter()
        .filter(|group| threshold_bytes.is_none_or(|threshold| group.size > threshold))
        .collect();

    let mut plan: Vec<&FileInfo> = Vec::new();
    for group in &eligible_groups {
        let keeper = strategy.keeper_index(&group.files);
        plan.extend(
            group
                .files
                .iter()
                .enumerate()
                .filter(|(index, _)| *index != keeper)
                .map(|(_, file)| file),
        );
    }

    let planned_bytes = plan
        .iter()
        .fold(0_u64, |total, file| total.saturating_add(file.size));
    let planned_files = plan.len() as u64;
    let which = match strategy {
        KeepStrategy::Oldest => "самый старый",
        KeepStrategy::Newest => "самый новый",
    };

    println!("=== Сводка пакетного удаления ===");
    println!("Групп дубликатов: {}", groups.len());
    if let (Some(limit_mb), Some(limit_bytes)) = (delete_above_mb, threshold_bytes) {
        println!(
            "Фильтр размера (--delete-above): удаляются только дубликаты с размером файла строго больше {limit_mb} МБ ({limit_bytes} байт)."
        );
        println!(
            "Групп под фильтр: {} из {}; пропущено групп: {}.",
            eligible_groups.len(),
            groups.len(),
            groups.len().saturating_sub(eligible_groups.len())
        );
    }
    println!("Будет удалено видеофайлов: {planned_files} (в каждой группе остаётся {which}).");
    println!(
        "Объём удаляемых файлов: {} ({}).",
        format_gb(planned_bytes),
        format_size(planned_bytes)
    );
    if dry_run {
        println!("Режим: симуляция (--dry-run) — файлы изменены не будут.");
    }
    match mode {
        RemovalMode::Trash => {
            println!("Способ: перемещение в системную корзину.");
            println!(
                "Будет освобождено сейчас: 0.000 ГБ; после очистки корзины: {}.",
                format_gb(planned_bytes)
            );
        }
        RemovalMode::Permanent => {
            println!("Способ: безвозвратное удаление (--permanent).");
            println!("Будет освобождено: {}.", format_gb(planned_bytes));
        }
    }

    if planned_files == 0 {
        println!("Нет дубликатов для удаления; файлы не изменены.");
        println!();
        return Ok(());
    }

    let prompt = if dry_run {
        "Подтвердите симуляцию [y/N]: "
    } else {
        "Подтвердите удаление [y/N]: "
    };
    let answer = prompt_line(prompt, reader)?;
    if !answer.as_deref().is_some_and(is_yes) {
        println!("Операция отменена; файлы не изменены.");
        println!();
        return Ok(());
    }

    // План мог устареть, пока пользователь читал сводку и вводил ответ.
    // Непосредственно перед удалением каждой группы заново проверяем файл,
    // который остаётся; при расхождении вся группа пропускается.
    let mut current_mode = mode;
    'groups: for group in &eligible_groups {
        let keeper = strategy.keeper_index(&group.files);
        let deleting: Vec<usize> = (0..group.files.len())
            .filter(|&index| index != keeper)
            .collect();
        if !ensure_unchanged_survivors(group, &deleting, stats) {
            continue;
        }
        for index in deleting {
            let file = &group.files[index];
            match execute_removal(file, current_mode, dry_run, stats) {
                RemovalAttempt::Done | RemovalAttempt::Failed => {}
                RemovalAttempt::RecycleBinBlocked(failure) => {
                    if offer_permanent_after_recycle_block(file, &failure, reader)? {
                        current_mode = RemovalMode::Permanent;
                        println!(
                            "Переключение на безвозвратное удаление (--permanent) для этого \
                             и оставшихся файлов плана."
                        );
                        let _ = execute_removal(file, current_mode, dry_run, stats);
                    } else {
                        stats.record_failure();
                        println!(
                            "Файл и оставшиеся файлы плана не изменены. Очистите корзину \
                             или запустите с --permanent."
                        );
                        break 'groups;
                    }
                }
            }
        }
    }
    println!();
    Ok(())
}

/// Спрашивает разрешение перейти на безвозвратное удаление, если корзина не
/// приняла файл. Без явного «y/да» возвращает false.
fn offer_permanent_after_recycle_block(
    file: &FileInfo,
    failure: &RemovalFailure,
    reader: &mut dyn BufRead,
) -> Result<bool> {
    println!();
    println!("Корзина не принимает файл: {}", file.path.display());
    println!("Причина: {}", failure.message);
    println!(
        "Файл не изменён. Его можно удалить безвозвратно — это необратимо. При ответе y \
         этот и все последующие выбранные файлы также будут удалены безвозвратно."
    );
    let answer = prompt_line(
        "Удалить безвозвратно этот и последующие файлы? [y/N]: ",
        reader,
    )?;
    Ok(answer.as_deref().is_some_and(is_yes))
}

/// Пытается удалить файл выбранным способом. Ошибки корзины, после которых
/// имеет смысл предложить безвозвратное удаление, возвращаются вызывающему
/// коду без немедленной записи в счётчик ошибок.
fn execute_removal(
    file: &FileInfo,
    mode: RemovalMode,
    dry_run: bool,
    stats: &mut DeleteStats,
) -> RemovalAttempt {
    match remove_scanned_file_detailed(file, mode, dry_run) {
        Ok(outcome) => {
            stats.record(outcome);
            match outcome {
                RemovalOutcome::Trashed { .. } => {
                    println!("Перемещено в корзину: {}", file.path.display());
                }
                RemovalOutcome::PermanentlyDeleted { .. } => {
                    println!("Удалено безвозвратно: {}", file.path.display());
                }
                RemovalOutcome::Simulated { permanent, .. } => {
                    let action = if permanent {
                        "было бы удалено безвозвратно"
                    } else {
                        "было бы перемещено в корзину"
                    };
                    println!("[симуляция] {action}: {}", file.path.display());
                }
            }
            RemovalAttempt::Done
        }
        Err(failure) if failure.kind == RemovalFailureKind::RecycleBinBlocked => {
            RemovalAttempt::RecycleBinBlocked(failure)
        }
        Err(failure) => {
            stats.record_failure();
            eprintln!(
                "Предупреждение: {}: {}",
                file.path.display(),
                failure.message
            );
            RemovalAttempt::Failed
        }
    }
}

fn print_totals(
    scan: &ScanStats,
    hash: &HashStats,
    group_count: usize,
    delete: &DeleteStats,
    dry_run: bool,
) {
    println!("=== Итог ===");
    println!("Просканировано видео: {}", scan.scanned_videos);
    println!("Групп дубликатов найдено: {group_count}");
    println!(
        "Файлов удалено: {} (в корзину: {}, безвозвратно: {})",
        delete.deleted_files, delete.trashed_files, delete.permanently_deleted_files
    );
    println!("Освобождено: {}", format_gb(delete.freed_bytes));
    if delete.trashed_files > 0 {
        println!(
            "Перемещено в корзину: {} {} ({}); место освободится после очистки корзины.",
            delete.trashed_files,
            plural_files(delete.trashed_files),
            format_gb(delete.trashed_bytes)
        );
    }
    if delete.failed_deletions > 0 {
        println!("Не удалось удалить файлов: {}", delete.failed_deletions);
    }
    if delete.skipped_groups > 0 {
        println!(
            "Групп пропущено из-за изменений сохраняемых файлов: {}",
            delete.skipped_groups
        );
    }
    if dry_run {
        println!(
            "Симуляция (--dry-run): было бы удалено файлов: {}; в корзину: {}; освободилось бы: {}",
            delete.simulated_files,
            format_gb(delete.simulated_trashed_bytes),
            format_gb(delete.simulated_freed_bytes)
        );
    }
    println!(
        "Найдено видеофайлов по расширению: {}; пропущено пустых: {}; меньше минимального размера: {}; ошибок обхода/метаданных: {}.",
        scan.video_files_found,
        scan.skipped_empty,
        scan.skipped_small,
        scan.walk_errors.saturating_add(scan.metadata_errors)
    );
    println!(
        "Кандидатов после группировки по размеру: {}; частичных хешей: {}; полных хешей: {}.",
        hash.size_candidates, hash.partial_hashed, hash.full_hashed
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn size_formatting_is_human_readable() {
        assert_eq!(format_size(0), "0 Б");
        assert_eq!(format_size(512), "512 Б");
        assert_eq!(format_size(1536), "1.50 КБ");
        assert_eq!(format_size(1_048_576), "1.00 МБ");
        assert_eq!(format_size(5 * 1024 * 1024), "5.00 МБ");
        assert_eq!(format_size(2 * 1024 * 1024 * 1024), "2.00 ГБ");
        assert_eq!(format_gb(0), "0.000 ГБ");
        assert!(format_gb(2 * 1024 * 1024 * 1024).ends_with("ГБ"));
        assert!(format_gb(1024 * 1024).contains("0.000977"));
        assert_eq!(format_gb(1), "0.000000001 ГБ");
        assert_ne!(format_gb(400), "0.000000 ГБ");
    }

    #[test]
    fn russian_plural_forms() {
        assert_eq!(plural_files(1), "файл");
        assert_eq!(plural_files(2), "файла");
        assert_eq!(plural_files(4), "файла");
        assert_eq!(plural_files(5), "файлов");
        assert_eq!(plural_files(11), "файлов");
        assert_eq!(plural_files(12), "файлов");
        assert_eq!(plural_files(21), "файл");
        assert_eq!(plural_files(22), "файла");
        assert_eq!(plural_files(25), "файлов");
        assert_eq!(plural_files(111), "файлов");
    }

    #[test]
    fn selection_parsing_accepts_numbers_only_in_range() {
        assert_eq!(parse_selection("2 3", 3).unwrap(), vec![1, 2]);
        assert_eq!(parse_selection("3 1 3", 3).unwrap(), vec![0, 2]);
        assert!(parse_selection("0", 3).is_err());
        assert!(parse_selection("4", 3).is_err());
        assert!(parse_selection("2 x", 3).is_err());
        assert!(parse_selection("", 3).is_err());
    }

    #[test]
    fn yes_answers_are_recognized_and_default_is_no() {
        for answer in ["y", "Y", " yes ", "д", "ДА"] {
            assert!(is_yes(answer), "{answer}");
        }
        for answer in ["", "n", "no", "нет", "maybe"] {
            assert!(!is_yes(answer), "{answer}");
        }
    }

    #[test]
    fn extension_description_lists_selected_formats_in_catalogue_order() {
        assert!(extension_description(&[]).contains("16"));
        assert_eq!(
            extension_description(&["mkv".into(), "mp4".into()]),
            "mp4, mkv"
        );
    }
}
