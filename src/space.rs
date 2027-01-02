//! «Анализ места (Пожиратели места)»: фоновое дерево размеров каталогов и
//! топ-100 самых тяжёлых файлов с их возрастом.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Instant, SystemTime};

pub const TOP_FILES_LIMIT: usize = 100;
pub const TOP_FOLDERS_LIMIT: usize = 250;

#[derive(Debug, Clone)]
pub struct SpaceFolder {
    pub path: PathBuf,
    pub bytes: u64,
    pub files: u64,
    pub depth: usize,
}

#[derive(Debug, Clone)]
pub struct SpaceFile {
    pub path: PathBuf,
    pub size: u64,
    pub modified: Option<SystemTime>,
    pub accessed: Option<SystemTime>,
    /// Более позднее из времени изменения и последнего доступа.
    pub last_activity: Option<SystemTime>,
}

#[derive(Debug, Clone, Default)]
pub struct SpaceScan {
    pub root: PathBuf,
    pub total_bytes: u64,
    pub total_files: u64,
    pub total_dirs: u64,
    pub folders: Vec<SpaceFolder>,
    pub files: Vec<SpaceFile>,
    pub errors: usize,
    pub min_file_bytes: u64,
    /// Сколько всего файлов прошло порог (до ограничения топ-100).
    pub heavy_files_total: u64,
    pub elapsed_ms: u128,
}

/// Каталоги, которые анализ места не обходит.
pub fn is_skipped_directory(path: &Path) -> bool {
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    if matches!(
        name.as_str(),
        "windows"
            | "program files"
            | "program files (x86)"
            | "programdata"
            | "$recycle.bin"
            | "system volume information"
    ) {
        return true;
    }
    name == "winsxs"
        && path
            .parent()
            .and_then(|parent| parent.file_name())
            .and_then(|parent| parent.to_str())
            .is_some_and(|parent| parent.eq_ignore_ascii_case("windows"))
}

/// Сканирует `root` без перехода по символическим ссылкам. Файлы меньше
/// `min_file_bytes` не попадают в топ, но учитываются в общем объёме.
pub fn scan_space(root: &Path, min_file_bytes: u64) -> SpaceScan {
    scan_space_with_cancel(root, min_file_bytes, Arc::new(AtomicBool::new(false)))
}

/// То же сканирование, но с внешним флагом отмены: обход прерывается
/// на ближайшей итерации и возвращает уже собранную часть.
pub fn scan_space_with_cancel(
    root: &Path,
    min_file_bytes: u64,
    cancel: Arc<AtomicBool>,
) -> SpaceScan {
    let started = Instant::now();
    let mut scan = SpaceScan {
        root: root.to_path_buf(),
        min_file_bytes,
        ..SpaceScan::default()
    };
    let mut candidates: Vec<SpaceFile> = Vec::new();
    match fs::symlink_metadata(root) {
        Ok(metadata) if metadata.is_dir() => {
            let (bytes, _files) = visit_dir(root, 0, &mut scan, &mut candidates, &cancel);
            scan.total_bytes = bytes;
        }
        Ok(metadata) if metadata.is_file() => {
            scan.total_bytes = metadata.len();
            scan.total_files = 1;
        }
        _ => scan.errors = 1,
    }
    scan.folders.sort_by(|left, right| {
        right
            .bytes
            .cmp(&left.bytes)
            .then_with(|| left.path.cmp(&right.path))
    });
    scan.folders.truncate(TOP_FOLDERS_LIMIT);
    scan.heavy_files_total = candidates.len() as u64;
    candidates.sort_by(|left, right| {
        right
            .size
            .cmp(&left.size)
            .then_with(|| left.path.cmp(&right.path))
    });
    candidates.truncate(TOP_FILES_LIMIT);
    scan.files = candidates;
    scan.elapsed_ms = started.elapsed().as_millis();
    scan
}

fn visit_dir(
    dir: &Path,
    depth: usize,
    scan: &mut SpaceScan,
    candidates: &mut Vec<SpaceFile>,
    cancel: &AtomicBool,
) -> (u64, u64) {
    let mut bytes = 0_u64;
    let mut files = 0_u64;
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(_) => {
            scan.errors += 1;
            return (0, 0);
        }
    };
    for entry in entries {
        if cancel.load(Ordering::Relaxed) {
            break;
        }
        let Ok(entry) = entry else {
            scan.errors += 1;
            continue;
        };
        let path = entry.path();
        let Ok(file_type) = entry.file_type() else {
            scan.errors += 1;
            continue;
        };
        crate::system::remember_entry_attributes(&path);
        if file_type.is_symlink() {
            continue;
        }
        if file_type.is_dir() {
            if is_skipped_directory(&path) {
                continue;
            }
            scan.total_dirs += 1;
            let (child_bytes, child_files) = visit_dir(&path, depth + 1, scan, candidates, cancel);
            bytes += child_bytes;
            files += child_files;
            if child_bytes > 0 {
                scan.folders.push(SpaceFolder {
                    path,
                    bytes: child_bytes,
                    files: child_files,
                    depth: depth + 1,
                });
            }
        } else if file_type.is_file() {
            // Скрытые и Read-Only файлы (включая desktop.ini/Thumbs.db)
            // входят в объём и топ наравне с остальными.
            let Ok(metadata) = entry.metadata() else {
                scan.errors += 1;
                continue;
            };
            let size = metadata.len();
            bytes += size;
            files += 1;
            scan.total_files += 1;
            if size > 0 && size >= scan.min_file_bytes {
                let modified = metadata.modified().ok();
                let accessed = metadata.accessed().ok();
                let last_activity = match (modified, accessed) {
                    (Some(left), Some(right)) => Some(left.max(right)),
                    (left, right) => left.or(right),
                };
                candidates.push(SpaceFile {
                    path,
                    size,
                    modified,
                    accessed,
                    last_activity,
                });
            }
        }
    }
    (bytes, files)
}

/// Доля папки от общего объёма (0..=100).
pub fn folder_percent(bytes: u64, total: u64) -> f32 {
    if total == 0 {
        0.0
    } else {
        (bytes as f64 / total as f64 * 100.0) as f32
    }
}

/// Возраст в полных сутках с последнего изменения или доступа.
pub fn file_age_days(last_activity: Option<SystemTime>, now: SystemTime) -> Option<u64> {
    let elapsed = now.duration_since(last_activity?).ok()?;
    Some(elapsed.as_secs() / 86_400)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    struct TempDir(PathBuf);
    impl TempDir {
        fn new(tag: &str) -> Self {
            let unique = format!(
                "vc_space_{tag}_{}_{}",
                std::process::id(),
                SystemTime::now()
                    .duration_since(SystemTime::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            );
            let path = std::env::temp_dir().join(unique);
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn skips_recycle_bin_system_volume_and_winsxs() {
        assert!(is_skipped_directory(Path::new(r"C:\$RECYCLE.BIN")));
        assert!(is_skipped_directory(Path::new(
            r"D:\System Volume Information"
        )));
        assert!(is_skipped_directory(Path::new(r"C:\Windows\WinSxS")));
        assert!(!is_skipped_directory(Path::new(r"C:\Windows\System32")));
        assert!(!is_skipped_directory(Path::new(r"D:\WinSxS")));
    }

    #[test]
    fn collects_tree_totals_and_top_heavy_files() {
        let temp = TempDir::new("tree");
        let root = &temp.0;
        fs::create_dir_all(root.join("big").join("nested")).unwrap();
        fs::create_dir_all(root.join("small")).unwrap();
        fs::write(
            root.join("big").join("nested").join("huge.bin"),
            vec![1u8; 5000],
        )
        .unwrap();
        fs::write(root.join("big").join("mid.bin"), vec![2u8; 2500]).unwrap();
        fs::write(root.join("small").join("tiny.bin"), vec![3u8; 10]).unwrap();

        let scan = scan_space(root, 1000);
        assert_eq!(scan.total_bytes, 7510);
        assert_eq!(scan.total_files, 3);
        assert_eq!(scan.files.len(), 2);
        assert_eq!(scan.files[0].size, 5000);
        assert!(scan.files[0].path.ends_with("huge.bin"));
        assert_eq!(scan.files[1].size, 2500);
        assert_eq!(scan.heavy_files_total, 2);

        let big = scan
            .folders
            .iter()
            .find(|folder| folder.path.ends_with("big"))
            .expect("big folder present");
        assert_eq!(big.bytes, 7500);
        assert_eq!(big.files, 2);
        assert_eq!(big.depth, 1);
        assert!((folder_percent(big.bytes, scan.total_bytes) - 99.866).abs() < 0.01);
        assert!(scan.folders[0].bytes >= scan.folders[1].bytes);
    }

    #[test]
    fn top_files_are_capped_at_one_hundred() {
        let temp = TempDir::new("cap");
        let root = &temp.0;
        for index in 0..130 {
            fs::write(root.join(format!("f{index:03}.bin")), vec![0u8; 32]).unwrap();
        }
        let scan = scan_space(root, 1);
        assert_eq!(scan.heavy_files_total, 130);
        assert_eq!(scan.files.len(), TOP_FILES_LIMIT);
    }

    #[test]
    fn age_uses_full_days_and_handles_future_timestamps() {
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(200 * 86_400);
        let old = now - Duration::from_secs(10 * 86_400 + 5);
        assert_eq!(file_age_days(Some(old), now), Some(10));
        assert_eq!(file_age_days(Some(now), now), Some(0));
        assert_eq!(file_age_days(None, now), None);
        let future = now + Duration::from_secs(60);
        assert_eq!(file_age_days(Some(future), now), None);
    }

    #[cfg(windows)]
    #[test]
    fn hidden_and_readonly_files_are_counted_in_totals() {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_ATTRIBUTE_HIDDEN, FILE_ATTRIBUTE_NORMAL, FILE_ATTRIBUTE_READONLY,
            SetFileAttributesW,
        };
        fn set_attributes(path: &Path, attributes: u32) {
            let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
            // SAFETY: строка завершается NUL; SetFileAttributesW не владеет памятью.
            let ok = unsafe { SetFileAttributesW(wide.as_ptr(), attributes) };
            assert_ne!(ok, 0);
        }
        let temp = TempDir::new("hidden_readonly");
        let root = &temp.0;
        fs::write(root.join("normal.bin"), vec![0u8; 10]).unwrap();
        let hidden = root.join("hidden.bin");
        let readonly = root.join("readonly.bin");
        let desktop = root.join("desktop.ini");
        let thumbs = root.join("Thumbs.db");
        fs::write(&hidden, vec![1u8; 100]).unwrap();
        fs::write(&readonly, vec![2u8; 50]).unwrap();
        fs::write(&desktop, vec![3u8; 20]).unwrap();
        fs::write(&thumbs, vec![4u8; 30]).unwrap();
        set_attributes(&hidden, FILE_ATTRIBUTE_HIDDEN);
        set_attributes(&readonly, FILE_ATTRIBUTE_READONLY);
        set_attributes(&desktop, FILE_ATTRIBUTE_HIDDEN);
        set_attributes(&thumbs, FILE_ATTRIBUTE_HIDDEN | FILE_ATTRIBUTE_READONLY);

        let scan = scan_space(root, 1);
        assert_eq!(scan.total_files, 5);
        assert_eq!(scan.total_bytes, 210);
        assert_eq!(scan.heavy_files_total, 5);
        let hidden_badge = crate::system::cached_entry_attributes(&hidden);
        assert!(hidden_badge.hidden && !hidden_badge.readonly);
        let readonly_badge = crate::system::cached_entry_attributes(&readonly);
        assert!(!readonly_badge.hidden && readonly_badge.readonly);

        for path in [&hidden, &readonly, &desktop, &thumbs] {
            set_attributes(path, FILE_ATTRIBUTE_NORMAL);
        }
    }
}
