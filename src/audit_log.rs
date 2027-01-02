//! Постоянный портативный журнал операций и счётчик освобождённого места.
//!
//! Файл `audit_log.json` хранится в `void_cleaner_data/` рядом с `config.json`,
//! то есть в портативном режиме — рядом с `VOID_CLEANER.exe`. Все изменения
//! выполняются под мьютексом и записываются атомарно (через временный файл),
//! чтобы журнал не повреждался при одновременных действиях из разных потоков.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde::{Deserialize, Serialize};

/// Каталог расширенного журнала рядом с `config.json`.
pub const AUDIT_DIRNAME: &str = "void_cleaner_data";
/// Имя файла журнала аудита.
pub const AUDIT_FILENAME: &str = "audit_log.json";
/// Сколько последних записей хранится в ленте журнала.
pub const MAX_RECENT_ENTRIES: usize = 200;

/// Одна завершённая операция в хронологической ленте журнала.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuditEntry {
    /// Локальные дата и время завершения операции.
    #[serde(default)]
    pub timestamp: String,
    /// Раздел интерфейса, например «ОЧИСТКА СИСТЕМЫ».
    #[serde(default)]
    pub section: String,
    /// Краткое человекочитаемое описание действия.
    #[serde(default)]
    pub action_summary: String,
    /// Сколько файлов/элементов было обработано.
    #[serde(default)]
    pub items_count: u64,
    /// Объём затронутых данных в байтах.
    #[serde(default)]
    pub bytes_affected: u64,
}

/// Содержимое `audit_log.json`: итоги за всё время и последние операции.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuditLog {
    #[serde(default)]
    pub total_freed_bytes: u64,
    #[serde(default)]
    pub total_files_cleaned: u64,
    #[serde(default)]
    pub total_files_sorted: u64,
    #[serde(default)]
    pub entries: Vec<AuditEntry>,
}

/// Как операция влияет на пожизненные счётчики.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuditKind {
    /// Очистка/удаление: байты и элементы прибавляются к освобождённому месту
    /// и числу очищенных файлов.
    Freed,
    /// Сортировка/перенос: элементы прибавляются к числу рассортированных.
    Sorted,
    /// Операция без изменения итоговых счётчиков (например, карантин).
    Notice,
}

/// Мьютекс на чтение-изменение-запись журнала.
static AUDIT_LOCK: Mutex<()> = Mutex::new(());

/// Путь `audit_log.json` в портативном `void_cleaner_data/` рядом с `config.json`.
pub fn audit_log_path() -> PathBuf {
    crate::config::config_path()
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."))
        .join(AUDIT_DIRNAME)
        .join(AUDIT_FILENAME)
}

/// Читает журнал из явного файла. Отсутствующий или повреждённый файл даёт
/// пустой журнал, чтобы аудит никогда не мешал работе приложения.
pub fn load_from(path: &Path) -> AuditLog {
    let Ok(text) = fs::read_to_string(path) else {
        return AuditLog::default();
    };
    let text = text.trim_start_matches('\u{feff}');
    serde_json::from_str(text).unwrap_or_default()
}

/// Читает журнал из портативного места хранения.
pub fn load() -> AuditLog {
    load_from(&audit_log_path())
}

fn save_to(path: &Path, log: &AuditLog) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|error| {
            format!(
                "не удалось создать каталог журнала {}: {error}",
                parent.display()
            )
        })?;
    }
    let json = serde_json::to_string_pretty(log)
        .map_err(|error| format!("не удалось сериализовать журнал аудита: {error}"))?;
    let tmp = path.with_extension("json.tmp");
    if let Err(error) = fs::write(&tmp, json.as_bytes()) {
        let _ = fs::remove_file(&tmp);
        return Err(format!(
            "не удалось записать журнал аудита {}: {error}",
            tmp.display()
        ));
    }
    if let Err(rename_error) = fs::rename(&tmp, path) {
        // Запасной путь для файловых систем, не разрешающих замену rename:
        // пишем итоговый файл напрямую и убираем временный.
        let direct = fs::write(path, json.as_bytes());
        let _ = fs::remove_file(&tmp);
        direct.map_err(|error| {
            format!(
                "не удалось сохранить журнал аудита {}: {rename_error}; {error}",
                path.display()
            )
        })?;
    }
    Ok(())
}

fn now_timestamp() -> String {
    chrono::Local::now().format("%d.%m.%Y %H:%M").to_string()
}

/// Потокобезопасно добавляет запись в журнал по явному пути и возвращает
/// обновлённый снимок. Используется в тестах и для изолированных сценариев.
#[allow(clippy::too_many_arguments)]
pub fn record_at(
    path: &Path,
    kind: AuditKind,
    section: &str,
    action_summary: &str,
    items_count: u64,
    bytes_affected: u64,
) -> AuditLog {
    let _guard = AUDIT_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let mut log = load_from(path);
    match kind {
        AuditKind::Freed => {
            log.total_freed_bytes = log.total_freed_bytes.saturating_add(bytes_affected);
            log.total_files_cleaned = log.total_files_cleaned.saturating_add(items_count);
        }
        AuditKind::Sorted => {
            log.total_files_sorted = log.total_files_sorted.saturating_add(items_count);
        }
        AuditKind::Notice => {}
    }
    log.entries.push(AuditEntry {
        timestamp: now_timestamp(),
        section: section.to_string(),
        action_summary: action_summary.to_string(),
        items_count,
        bytes_affected,
    });
    if log.entries.len() > MAX_RECENT_ENTRIES {
        let excess = log.entries.len() - MAX_RECENT_ENTRIES;
        log.entries.drain(0..excess);
    }
    let _ = save_to(path, &log);
    log
}

/// Потокобезопасно записывает завершённую операцию в портативный журнал и
/// возвращает актуальный снимок для немедленного обновления интерфейса.
///
/// Сбои записи не прерывают основную операцию: журнал — наблюдательный
/// побочный эффект, а не условие безопасности очистки.
pub fn record(
    kind: AuditKind,
    section: &str,
    action_summary: &str,
    items_count: u64,
    bytes_affected: u64,
) -> AuditLog {
    record_at(
        &audit_log_path(),
        kind,
        section,
        action_summary,
        items_count,
        bytes_affected,
    )
}

/// Очищает только ленту recent-записей, сохраняя пожизненные счётчики.
pub fn clear_history_at(path: &Path) -> AuditLog {
    let _guard = AUDIT_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let mut log = load_from(path);
    log.entries.clear();
    let _ = save_to(path, &log);
    log
}

/// Очищает ленту операций в портативном журнале; итоги за всё время остаются.
pub fn clear_history() -> AuditLog {
    clear_history_at(&audit_log_path())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_audit_path(tag: &str) -> PathBuf {
        std::env::temp_dir()
            .join(format!("vd_audit_log_test_{tag}_{}", std::process::id()))
            .join("void_cleaner_data")
            .join("audit_log.json")
    }

    #[test]
    fn record_tracks_lifetime_totals_and_chronological_entries() {
        let path = temp_audit_path("totals");
        let _ = fs::remove_dir_all(
            path.parent()
                .and_then(Path::parent)
                .unwrap_or(Path::new(".")),
        );

        let log = record_at(
            &path,
            AuditKind::Freed,
            "ОЧИСТКА СИСТЕМЫ",
            "Очистка мусора",
            3,
            1_024,
        );
        assert_eq!(log.total_freed_bytes, 1_024);
        assert_eq!(log.total_files_cleaned, 3);
        assert!(log.entries[0].timestamp.len() >= 16);

        let log = record_at(
            &path,
            AuditKind::Sorted,
            "СОРТИРОВКА",
            "Умная раскладка",
            5,
            4_096,
        );
        assert_eq!(log.total_files_sorted, 5);
        assert_eq!(
            log.total_freed_bytes, 1_024,
            "сортировка не освобождает место"
        );
        assert_eq!(log.entries.len(), 2);
        assert_eq!(log.entries[0].section, "ОЧИСТКА СИСТЕМЫ");
        assert_eq!(log.entries[1].section, "СОРТИРОВКА");

        let log = record_at(
            &path,
            AuditKind::Notice,
            "ОЧИСТКА СИСТЕМЫ",
            "AppData в карантин",
            2,
            9_999,
        );
        assert_eq!(log.total_freed_bytes, 1_024);
        assert_eq!(log.total_files_cleaned, 3);
        assert_eq!(log.total_files_sorted, 5);

        // Повторное чтение видит те же итоги: журнал действительно постоянный.
        let reloaded = load_from(&path);
        assert_eq!(reloaded.total_freed_bytes, 1_024);
        assert_eq!(reloaded.total_files_cleaned, 3);
        assert_eq!(reloaded.total_files_sorted, 5);
        assert_eq!(reloaded.entries.len(), 3);

        let cleared = clear_history_at(&path);
        assert!(cleared.entries.is_empty());
        assert_eq!(cleared.total_freed_bytes, 1_024);
        assert_eq!(cleared.total_files_sorted, 5);

        let _ = fs::remove_dir_all(
            path.parent()
                .and_then(Path::parent)
                .unwrap_or(Path::new(".")),
        );
    }

    #[test]
    fn corrupt_or_missing_file_loads_as_empty_log() {
        let path = temp_audit_path("corrupt");
        let _ = fs::remove_file(&path);
        assert_eq!(load_from(&path), AuditLog::default());
        if let Some(parent) = path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        fs::write(&path, b"{not valid json").expect("write corrupt log");
        assert_eq!(load_from(&path), AuditLog::default());
        let _ = fs::remove_file(&path);
    }

    #[test]
    fn audit_log_path_is_inside_void_cleaner_data_next_to_config() {
        let path = audit_log_path();
        assert_eq!(
            path.file_name().and_then(|name| name.to_str()),
            Some("audit_log.json")
        );
        assert_eq!(
            path.parent()
                .and_then(Path::file_name)
                .and_then(|name| name.to_str()),
            Some("void_cleaner_data")
        );
        assert_eq!(
            path.parent().and_then(Path::parent),
            Some(crate::config::config_path().parent().unwrap())
        );
    }
}
