//! «ПАКЕТНЫЙ РЕНЕЙМЕР»: безопасное переименование файлов верхнего уровня
//! выбранной папки по комбинируемым правилам.
//!
//! План строится без изменений на диске (Dry-Run). Конфликты имён заранее
//! разрешаются суффиксом ` (1)`, ` (2)`, …; успешные переименования
//! записываются в отдельный Undo-журнал внутри `void_cleaner_data`.

use std::collections::HashSet;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use serde::{Deserialize, Serialize};

use crate::smart_organizer::{MoveRecord, undo_journal_dir};

fn is_protected_system_name(name: &std::ffi::OsStr) -> bool {
    name.to_str().is_some_and(|name| {
        matches!(
            name.to_ascii_lowercase().as_str(),
            "windows"
                | "program files"
                | "program files (x86)"
                | "programdata"
                | "$recycle.bin"
                | "system volume information"
                | "$windows.~bt"
                | "winsxs"
                | "system32"
                | "syswow64"
                | ".git"
                | "desktop.ini"
                | "thumbs.db"
        )
    })
}

/// Комбинируемые правила пакетного переименования.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RenameRules {
    /// Удалить `[...]`, `(1080p)`, `(720p)`, `_final`, `- копия`.
    pub clean_junk: bool,
    /// Заменить `_` на пробелы и схлопнуть двойные пробелы.
    pub replace_underscores: bool,
    /// Что найти в имени (без расширения).
    pub find: String,
    /// На что заменить найденное.
    pub replace: String,
    /// Поиск без учёта регистра.
    pub case_insensitive: bool,
    /// Добавить дату изменения файла `YYYY-MM-DD_`.
    pub prepend_date: bool,
    /// Последовательная нумерация `Префикс_001.ext`.
    pub numbering: bool,
    /// Префикс нумерации; пустой — использовать очищенное имя файла.
    pub number_prefix: String,
    /// Начальный номер последовательности.
    pub number_start: u64,
}

impl Default for RenameRules {
    fn default() -> Self {
        Self {
            clean_junk: true,
            replace_underscores: true,
            find: String::new(),
            replace: String::new(),
            case_insensitive: true,
            prepend_date: false,
            numbering: false,
            number_prefix: "Файл".to_string(),
            number_start: 1,
        }
    }
}

/// Одна строка предпросмотра «Было → Стало».
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RenameItem {
    pub source: PathBuf,
    pub original_name: String,
    pub new_name: String,
    pub changed: bool,
}

/// Результат Dry-Run-построения плана.
#[derive(Debug, Clone, Default)]
pub struct RenamePlan {
    pub folder: PathBuf,
    pub items: Vec<RenameItem>,
    pub changed_count: usize,
    pub errors: Vec<String>,
}

/// Итог применения плана.
#[derive(Debug, Clone, Default)]
pub struct RenameOutcome {
    pub renamed: usize,
    pub errors: Vec<String>,
    pub transaction: RenameTransaction,
}

/// Запись транзакции переименований для Undo-журнала.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RenameTransaction {
    #[serde(default)]
    pub timestamp: String,
    #[serde(default)]
    pub label: String,
    #[serde(default)]
    pub renames: Vec<MoveRecord>,
}

/// Итог отката последней транзакции переименований.
#[derive(Debug, Clone, Default)]
pub struct RenameUndoOutcome {
    pub had_transaction: bool,
    pub restored: usize,
    pub remaining_transactions: usize,
    pub errors: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
struct RenameJournalFile {
    #[serde(default)]
    version: u32,
    #[serde(default)]
    transactions: Vec<RenameTransaction>,
}

/// Построить предпросмотр переименования файлов верхнего уровня папки.
pub fn build_plan(folder: &Path, rules: &RenameRules) -> RenamePlan {
    let mut plan = RenamePlan {
        folder: folder.to_path_buf(),
        ..RenamePlan::default()
    };
    if folder.components().any(|component| match component {
        std::path::Component::Normal(name) => is_protected_system_name(name),
        _ => false,
    }) {
        plan.errors
            .push("системная папка защищена: переименование внутри неё запрещено".to_string());
        return plan;
    }
    let entries = match fs::read_dir(folder) {
        Ok(entries) => entries,
        Err(error) => {
            plan.errors
                .push(format!("не удалось открыть папку: {error}"));
            return plan;
        }
    };
    let mut files: Vec<(String, PathBuf, Option<SystemTime>)> = Vec::new();
    for entry in entries.flatten() {
        let file_type = match entry.file_type() {
            Ok(file_type) => file_type,
            Err(_) => continue,
        };
        if !file_type.is_file() {
            continue;
        }
        if is_protected_system_name(&entry.file_name()) {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        let modified = entry.metadata().ok().and_then(|meta| meta.modified().ok());
        files.push((name, entry.path(), modified));
    }
    files.sort_by(|left, right| {
        left.0
            .to_ascii_lowercase()
            .cmp(&right.0.to_ascii_lowercase())
            .then_with(|| left.0.cmp(&right.0))
    });
    // Все существующие имена зарезервированы: цель не должна совпасть ни с
    // исходным именем любого файла, ни с ранее выбранной целью.
    let mut reserved: HashSet<String> = files
        .iter()
        .map(|(name, _, _)| name.to_ascii_lowercase())
        .collect();
    for (ordinal, (original_name, source, modified)) in files.iter().enumerate() {
        let (stem, extension) = split_name(original_name);
        let transformed = rules.transformed_stem(stem, *modified, ordinal as u64);
        let changed = transformed != stem;
        let new_stem = transformed;
        let mut new_name = original_name.clone();
        if changed {
            let mut suffix = 0_u64;
            loop {
                let candidate = if suffix == 0 {
                    join_name(&new_stem, extension)
                } else {
                    join_name(&format!("{new_stem} ({suffix})"), extension)
                };
                let key = candidate.to_ascii_lowercase();
                if !reserved.contains(&key) {
                    new_name = candidate;
                    break;
                }
                suffix += 1;
                if suffix > 100_000 {
                    plan.errors
                        .push(format!("не удалось подобрать имя для {original_name}"));
                    break;
                }
            }
        }
        let final_changed = new_name != *original_name;
        if final_changed {
            reserved.insert(new_name.to_ascii_lowercase());
        }
        plan.items.push(RenameItem {
            source: source.clone(),
            original_name: original_name.clone(),
            new_name,
            changed: final_changed,
        });
    }
    plan.changed_count = plan.items.iter().filter(|item| item.changed).count();
    plan
}

/// Применить план: только изменённые строки, без перезаписи существующих
/// файлов, с записью каждой успешной пары в Undo-журнал.
pub fn execute_plan(plan: &RenamePlan) -> RenameOutcome {
    execute_plan_with_journal(plan, &rename_journal_path())
}

/// То же, что [`execute_plan`], но с явным путём Undo-журнала (для тестов
/// и изолированных сценариев).
pub fn execute_plan_with_journal(plan: &RenamePlan, journal_path: &Path) -> RenameOutcome {
    let mut outcome = RenameOutcome::default();
    let mut renames: Vec<MoveRecord> = Vec::new();
    for item in plan.items.iter().filter(|item| item.changed) {
        if !item.source.is_file() {
            outcome
                .errors
                .push(format!("файл не найден: {}", item.source.display()));
            continue;
        }
        let destination = item.source.with_file_name(&item.new_name);
        if destination.exists() {
            outcome
                .errors
                .push(format!("имя уже занято: {}", destination.display()));
            continue;
        }
        let renamed = item
            .source
            .parent()
            .map_or(Ok(()), crate::removal::clear_readonly_for_removal)
            .and_then(|()| crate::removal::clear_readonly_for_removal(&item.source))
            .and_then(|()| fs::rename(&item.source, &destination));
        match renamed {
            Ok(()) => {
                outcome.renamed += 1;
                renames.push(MoveRecord {
                    source: item.source.clone(),
                    destination,
                });
            }
            Err(error) => outcome.errors.push(format!(
                "{} → {}: {error}",
                item.source.display(),
                destination.display()
            )),
        }
    }
    outcome.transaction = RenameTransaction {
        timestamp: chrono::Local::now().to_rfc3339(),
        label: "Пакетный ренеймер".to_string(),
        renames,
    };
    if !outcome.transaction.renames.is_empty() {
        if let Err(error) = record_rename_transaction_at(journal_path, &outcome.transaction) {
            outcome
                .errors
                .push(format!("не удалось записать Undo-журнал: {error}"));
        }
    }
    outcome
}

/// Путь отдельного журнала пакетного ренеймера в `void_cleaner_data`.
pub fn rename_journal_path() -> PathBuf {
    undo_journal_dir().join("batch_rename_journal.json")
}

/// Есть ли что отменять.
pub fn has_rename_journal() -> bool {
    has_rename_journal_at(&rename_journal_path())
}

pub fn has_rename_journal_at(path: &Path) -> bool {
    !load_rename_journal(path).is_empty()
}

pub fn load_rename_journal(path: &Path) -> Vec<RenameTransaction> {
    let Ok(text) = fs::read_to_string(path) else {
        return Vec::new();
    };
    let text = text.trim_start_matches('\u{feff}');
    if let Ok(file) = serde_json::from_str::<RenameJournalFile>(text) {
        return file.transactions;
    }
    serde_json::from_str::<Vec<RenameTransaction>>(text).unwrap_or_default()
}

pub fn save_rename_journal(path: &Path, transactions: &[RenameTransaction]) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let file = RenameJournalFile {
        version: 1,
        transactions: transactions.to_vec(),
    };
    let json = serde_json::to_string_pretty(&file)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    let temporary = path.with_extension("json.tmp");
    fs::write(&temporary, json)?;
    fs::rename(&temporary, path).or_else(|_| {
        let _ = fs::remove_file(&temporary);
        fs::write(path, b"")
    })?;
    Ok(())
}

pub fn record_rename_transaction_at(
    path: &Path,
    transaction: &RenameTransaction,
) -> io::Result<()> {
    let mut transactions = load_rename_journal(path);
    transactions.push(transaction.clone());
    if transactions.len() > 30 {
        let excess = transactions.len() - 30;
        transactions.drain(0..excess);
    }
    save_rename_journal(path, &transactions)
}

pub fn record_rename_transaction(transaction: &RenameTransaction) -> io::Result<()> {
    record_rename_transaction_at(&rename_journal_path(), transaction)
}

/// Откатить последнюю транзакцию: вернуть каждому файлу исходное имя.
/// Неудачные пары остаются в журнале для повторной попытки.
pub fn undo_last_rename_at(path: &Path) -> RenameUndoOutcome {
    let mut transactions = load_rename_journal(path);
    let Some(transaction) = transactions.pop() else {
        return RenameUndoOutcome::default();
    };
    let mut outcome = RenameUndoOutcome {
        had_transaction: true,
        ..RenameUndoOutcome::default()
    };
    let mut failed: Vec<MoveRecord> = Vec::new();
    for record in transaction.renames.iter().rev() {
        let renamed = &record.destination;
        let original = &record.source;
        if original.exists() {
            outcome
                .errors
                .push(format!("исходное имя уже занято: {}", original.display()));
            failed.push(record.clone());
            continue;
        }
        if !renamed.exists() {
            outcome.errors.push(format!(
                "переименованный файл не найден: {}",
                renamed.display()
            ));
            failed.push(record.clone());
            continue;
        }
        let restored = renamed
            .parent()
            .map_or(Ok(()), crate::removal::clear_readonly_for_removal)
            .and_then(|()| crate::removal::clear_readonly_for_removal(renamed))
            .and_then(|()| fs::rename(renamed, original));
        match restored {
            Ok(()) => outcome.restored += 1,
            Err(error) => {
                outcome
                    .errors
                    .push(format!("{}: {error}", renamed.display()));
                failed.push(record.clone());
            }
        }
    }
    if failed.is_empty() {
        let _ = save_rename_journal(path, &transactions);
    } else {
        let mut retry = transaction;
        retry.renames = failed;
        transactions.push(retry);
        let _ = save_rename_journal(path, &transactions);
    }
    outcome.remaining_transactions = transactions.len();
    outcome
}

pub fn undo_last_rename() -> RenameUndoOutcome {
    undo_last_rename_at(&rename_journal_path())
}

fn split_name(name: &str) -> (&str, &str) {
    match name.rsplit_once('.') {
        Some((stem, extension)) if !stem.is_empty() => (stem, extension),
        _ => (name, ""),
    }
}

fn join_name(stem: &str, extension: &str) -> String {
    if extension.is_empty() {
        stem.to_string()
    } else {
        format!("{stem}.{extension}")
    }
}

impl RenameRules {
    /// Применить правила к основе имени. Расширение не изменяется.
    fn transformed_stem(&self, stem: &str, modified: Option<SystemTime>, ordinal: u64) -> String {
        let mut value = stem.to_string();
        if self.clean_junk {
            value = strip_junk(&value);
        }
        if self.replace_underscores {
            value = collapse_spaces(&value.replace('_', " "));
        }
        if !self.find.is_empty() {
            value = replace_text(&value, &self.find, &self.replace, self.case_insensitive);
        }
        value = collapse_spaces(&value);
        let date_prefix = if self.prepend_date {
            modified.map(|time| {
                let local: chrono::DateTime<chrono::Local> = time.into();
                format!("{}_", local.format("%Y-%m-%d"))
            })
        } else {
            None
        };
        if self.numbering {
            let prefix = self.number_prefix.trim();
            let base = if prefix.is_empty() {
                value.trim().to_string()
            } else {
                prefix.to_string()
            };
            let base = if base.is_empty() {
                "Файл".to_string()
            } else {
                base
            };
            let sequence = self.number_start.saturating_add(ordinal);
            value = format!("{base}_{sequence:03}");
        }
        if value.trim().is_empty() {
            value = stem.to_string();
        }
        match date_prefix {
            Some(prefix) => format!("{prefix}{value}"),
            None => value,
        }
    }
}

/// Удалить `[...]`, `(1080p)`, `(720p)`, `_final`, `- копия`.
fn strip_junk(stem: &str) -> String {
    let mut value = strip_brackets(stem);
    loop {
        let mut earliest: Option<(usize, usize)> = None;
        for pattern in ["(1080p)", "(720p)", "_final", "- копия"] {
            if let Some((start, end)) = find_ci(&value, pattern) {
                if earliest.is_none_or(|(current, _)| start < current) {
                    earliest = Some((start, end));
                }
            }
        }
        let Some((start, end)) = earliest else {
            break;
        };
        value.replace_range(start..end, "");
    }
    collapse_spaces(&value)
}

fn strip_brackets(stem: &str) -> String {
    let mut out = String::new();
    let mut depth = 0_u32;
    for ch in stem.chars() {
        match ch {
            '[' => depth += 1,
            ']' if depth > 0 => depth -= 1,
            _ if depth == 0 => out.push(ch),
            _ => {}
        }
    }
    out
}

fn collapse_spaces(value: &str) -> String {
    value.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn replace_text(haystack: &str, needle: &str, replacement: &str, case_insensitive: bool) -> String {
    if needle.is_empty() {
        return haystack.to_string();
    }
    if !case_insensitive {
        return haystack.replace(needle, replacement);
    }
    let mut out = String::new();
    let mut rest = haystack;
    while let Some((start, end)) = find_ci(rest, needle) {
        out.push_str(&rest[..start]);
        out.push_str(replacement);
        rest = &rest[end..];
    }
    out.push_str(rest);
    out
}

fn find_ci(haystack: &str, needle: &str) -> Option<(usize, usize)> {
    let needle_lower: Vec<char> = needle.chars().flat_map(char::to_lowercase).collect();
    if needle_lower.is_empty() {
        return None;
    }
    let chars: Vec<(usize, char)> = haystack.char_indices().collect();
    for start in 0..chars.len() {
        if let Some(end) = match_ci_at(&chars, start, &needle_lower) {
            return Some((chars[start].0, end));
        }
    }
    None
}

fn match_ci_at(chars: &[(usize, char)], start: usize, needle: &[char]) -> Option<usize> {
    let mut matched = 0_usize;
    let mut end;
    for &(byte, ch) in &chars[start..] {
        for lower in ch.to_lowercase() {
            if matched >= needle.len() || needle[matched] != lower {
                return None;
            }
            matched += 1;
        }
        end = byte + ch.len_utf8();
        if matched == needle.len() {
            return Some(end);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn junk_tags_underscores_and_find_replace_are_applied_in_order() {
        let rules = RenameRules {
            find: "video".to_string(),
            replace: "Клип".to_string(),
            case_insensitive: true,
            ..RenameRules::default()
        };
        let transformed = rules.transformed_stem("My_VIDEO [1080p] _final", None, 0);
        assert_eq!(transformed, "My Клип");
    }

    #[test]
    fn plan_resolves_collisions_and_undo_restores_original_names() {
        let root = std::env::temp_dir().join(format!(
            "vd_batch_rename_test_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |value| value.as_nanos())
        ));
        fs::create_dir_all(&root).expect("create temp dir");
        let tagged = root.join("Photo (1080p).jpg");
        let plain = root.join("Photo.jpg");
        fs::write(&tagged, b"a").expect("write tagged");
        fs::write(&plain, b"b").expect("write plain");
        let plan = build_plan(&root, &RenameRules::default());
        assert!(plan.errors.is_empty(), "{:?}", plan.errors);
        assert_eq!(plan.items.len(), 2);
        let tagged_item = plan
            .items
            .iter()
            .find(|item| item.original_name == "Photo (1080p).jpg")
            .expect("tagged item");
        assert_eq!(tagged_item.new_name, "Photo (1).jpg");
        assert!(tagged_item.changed);
        let plain_item = plan
            .items
            .iter()
            .find(|item| item.original_name == "Photo.jpg")
            .expect("plain item");
        assert!(!plain_item.changed);

        let journal = root.join("journal.json");
        let outcome = execute_plan_with_journal(&plan, &journal);
        assert!(outcome.errors.is_empty(), "{:?}", outcome.errors);
        assert_eq!(outcome.renamed, 1);
        assert!(root.join("Photo (1).jpg").is_file());
        assert!(root.join("Photo.jpg").is_file());
        assert!(has_rename_journal_at(&journal));

        let undo = undo_last_rename_at(&journal);
        assert!(undo.had_transaction);
        assert_eq!(undo.restored, 1);
        assert!(undo.errors.is_empty(), "{:?}", undo.errors);
        assert!(tagged.is_file());
        assert!(!root.join("Photo (1).jpg").exists());
        assert!(!has_rename_journal_at(&journal));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn sequential_numbering_uses_prefix_and_start_index() {
        let rules = RenameRules {
            clean_junk: false,
            replace_underscores: false,
            numbering: true,
            number_prefix: "Клип".to_string(),
            number_start: 5,
            ..RenameRules::default()
        };
        assert_eq!(rules.transformed_stem("a", None, 0), "Клип_005");
        assert_eq!(rules.transformed_stem("b", None, 2), "Клип_007");
    }

    #[test]
    fn protected_system_directory_and_service_files_are_skipped() {
        let root = std::env::temp_dir().join(format!(
            "vd_batch_rename_protected_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |value| value.as_nanos())
        ));
        let system = root.join("Windows");
        fs::create_dir_all(&system).unwrap();
        fs::write(system.join("system.ini"), b"system").unwrap();
        let plan = build_plan(&system, &RenameRules::default());
        assert!(!plan.errors.is_empty());
        assert!(plan.items.is_empty());

        fs::write(root.join("desktop.ini"), b"service").unwrap();
        fs::write(root.join("visible.txt"), b"visible").unwrap();
        let plan = build_plan(&root, &RenameRules::default());
        assert_eq!(plan.items.len(), 1);
        assert_eq!(plan.items[0].original_name, "visible.txt");
        let _ = fs::remove_dir_all(&root);
    }

    #[cfg(windows)]
    #[test]
    fn readonly_file_is_renamed_and_undo_also_clears_readonly() {
        let root = std::env::temp_dir().join(format!(
            "vd_batch_rename_readonly_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |value| value.as_nanos())
        ));
        fs::create_dir_all(&root).expect("create temp dir");
        let source = root.join("Clip (1080p).mp4");
        fs::write(&source, b"video").expect("write file");
        let mut permissions = fs::metadata(&source).unwrap().permissions();
        permissions.set_readonly(true);
        fs::set_permissions(&source, permissions).expect("set readonly");

        let plan = build_plan(&root, &RenameRules::default());
        let journal = root.join("journal.json");
        let outcome = execute_plan_with_journal(&plan, &journal);
        assert!(outcome.errors.is_empty(), "{:?}", outcome.errors);
        let renamed = root.join("Clip.mp4");
        assert!(renamed.is_file());
        assert!(
            !fs::metadata(&renamed).unwrap().permissions().readonly(),
            "readonly должен быть снят перед rename"
        );

        let mut renamed_permissions = fs::metadata(&renamed).unwrap().permissions();
        renamed_permissions.set_readonly(true);
        fs::set_permissions(&renamed, renamed_permissions).unwrap();
        let undo = undo_last_rename_at(&journal);
        assert!(undo.errors.is_empty(), "{:?}", undo.errors);
        assert!(source.is_file());
        assert!(!fs::metadata(&source).unwrap().permissions().readonly());
        let _ = fs::remove_dir_all(&root);
    }
}
