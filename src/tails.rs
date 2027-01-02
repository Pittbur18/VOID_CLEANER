//! «Уборка хвостов и пустых папок»: пустые каталоги-матрёшки, файлы нулевого
//! размера, недокачанные/временные хвосты старше 24 часов и битые ярлыки `.lnk`.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime};

pub const TEMP_TAIL_MIN_AGE: Duration = Duration::from_secs(24 * 60 * 60);
pub const TEMP_TAIL_EXTENSIONS: [&str; 5] = ["crdownload", "part", "opdownload", "tmp", "bak"];

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum TailKind {
    EmptyFolder,
    ZeroByte,
    Temporary,
    BrokenShortcut,
}

impl TailKind {
    pub const ALL: [Self; 4] = [
        Self::EmptyFolder,
        Self::ZeroByte,
        Self::Temporary,
        Self::BrokenShortcut,
    ];

    pub const fn index(self) -> usize {
        match self {
            Self::EmptyFolder => 0,
            Self::ZeroByte => 1,
            Self::Temporary => 2,
            Self::BrokenShortcut => 3,
        }
    }

    pub const fn title(self) -> &'static str {
        match self {
            Self::EmptyFolder => "ПУСТЫЕ ПАПКИ",
            Self::ZeroByte => "ФАЙЛЫ 0 БАЙТ",
            Self::Temporary => "НЕДОКАЧАННЫЕ И ВРЕМЕННЫЕ ХВОСТЫ",
            Self::BrokenShortcut => "БИТЫЕ ЯРЛЫКИ",
        }
    }

    pub const fn description(self) -> &'static str {
        match self {
            Self::EmptyFolder => "Каталоги без единого файла во всей вложенной структуре",
            Self::ZeroByte => "Пустые битые файлы, оставшиеся после сбоев",
            Self::Temporary => "crdownload, part, opdownload, tmp, bak старше 24 часов",
            Self::BrokenShortcut => "Ярлыки .lnk, цель которых больше не существует",
        }
    }
}

#[derive(Debug, Clone)]
pub struct TailItem {
    pub path: PathBuf,
    pub kind: TailKind,
    /// Размер файла в байтах; у пустых папок — 0.
    pub bytes: u64,
    pub detail: String,
}

#[derive(Debug, Clone, Default)]
pub struct TailScan {
    pub root: PathBuf,
    pub items: Vec<TailItem>,
    pub errors: usize,
    pub scanned_dirs: u64,
    pub scanned_files: u64,
    /// Корень сам является системным защищённым каталогом — обход не выполнялся.
    pub protected_root: bool,
}

/// Системные каталоги, которые нельзя предлагать к удалению и в которые
/// уборка хвостов не заходит.
pub fn is_protected_system_dir(path: &Path) -> bool {
    if path.parent().is_none() {
        return true;
    }
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    matches!(
        name.as_str(),
        "windows"
            | "program files"
            | "program files (x86)"
            | "programdata"
            | "users"
            | "$recycle.bin"
            | "system volume information"
            | "recovery"
            | "perflogs"
            | "config.msi"
            | "msocache"
    )
}

pub fn is_temp_tail_name(name: &str) -> bool {
    Path::new(name)
        .extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| {
            TEMP_TAIL_EXTENSIONS
                .iter()
                .any(|known| extension.eq_ignore_ascii_case(known))
        })
}

/// Скрытый или Read-Only элемент (атрибуты Windows). Вне Windows — `false`.
fn is_hidden_or_readonly(path: &Path) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_READONLY: u32 = 0x1;
        const FILE_ATTRIBUTE_HIDDEN: u32 = 0x2;
        fs::symlink_metadata(path).is_ok_and(|meta| {
            meta.file_attributes() & (FILE_ATTRIBUTE_HIDDEN | FILE_ATTRIBUTE_READONLY) != 0
        })
    }
    #[cfg(not(windows))]
    {
        let _ = path;
        false
    }
}

/// Истинно, если в каталоге нет ни одного файла, ссылки или защищённого
/// системного подкаталога во всей вложенной структуре.
pub fn is_empty_folder_tree(dir: &Path) -> bool {
    let Ok(entries) = fs::read_dir(dir) else {
        return false;
    };
    for entry in entries {
        let Ok(entry) = entry else {
            return false;
        };
        let Ok(file_type) = entry.file_type() else {
            return false;
        };
        // Любой скрытый или Read-Only элемент — содержимое: такую папку
        // нельзя помечать как «ПУСТАЯ ПАПКА» и предлагать к удалению.
        if is_hidden_or_readonly(&entry.path()) {
            return false;
        }
        if file_type.is_symlink() || !file_type.is_dir() {
            return false;
        }
        if is_protected_system_dir(&entry.path()) {
            return false;
        }
        if !is_empty_folder_tree(&entry.path()) {
            return false;
        }
    }
    true
}

pub fn temp_tail_old_enough(modified: Option<SystemTime>, now: SystemTime) -> bool {
    modified
        .and_then(|modified| now.duration_since(modified).ok())
        .is_some_and(|age| age >= TEMP_TAIL_MIN_AGE)
}

/// Полный обход `root`. Пустые папки-матрёшки схлопываются до самого верхнего
/// пустого каталога; системные каталоги не обходятся и не предлагаются.
pub fn scan_tails(root: &Path, enabled: &[bool; 4], now: SystemTime) -> TailScan {
    scan_tails_with_cancel(root, enabled, now, Arc::new(AtomicBool::new(false)))
}

/// То же сканирование с внешним флагом отмены.
pub fn scan_tails_with_cancel(
    root: &Path,
    enabled: &[bool; 4],
    now: SystemTime,
    cancel: Arc<AtomicBool>,
) -> TailScan {
    let mut scan = TailScan {
        root: root.to_path_buf(),
        ..TailScan::default()
    };
    // Корень диска (например, `D:\`) сканировать можно, но сам он никогда не
    // предлагается к удалению. Защищённые именованные каталоги — нельзя.
    if root.parent().is_some() && is_protected_system_dir(root) {
        scan.protected_root = true;
        return scan;
    }
    match fs::symlink_metadata(root) {
        Ok(metadata) if metadata.is_dir() => {
            let mut items = Vec::new();
            let _ = visit_dir(root, 0, enabled, now, &mut scan, &mut items, &cancel);
            items.sort_by(|left, right| {
                left.kind
                    .cmp(&right.kind)
                    .then_with(|| left.path.cmp(&right.path))
            });
            scan.items = items;
        }
        _ => scan.errors += 1,
    }
    scan
}

/// Возвращает `(есть_содержимое, число_папок_в_пустом_поддереве)`.
fn visit_dir(
    dir: &Path,
    depth: usize,
    enabled: &[bool; 4],
    now: SystemTime,
    scan: &mut TailScan,
    out: &mut Vec<TailItem>,
    cancel: &AtomicBool,
) -> (bool, u64) {
    let mut has_content = false;
    let mut empty_children: Vec<(PathBuf, u64)> = Vec::new();
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(_) => {
            scan.errors += 1;
            return (true, 0);
        }
    };
    for entry in entries {
        if cancel.load(Ordering::Relaxed) {
            break;
        }
        let Ok(entry) = entry else {
            scan.errors += 1;
            has_content = true;
            continue;
        };
        let path = entry.path();
        let Ok(file_type) = entry.file_type() else {
            scan.errors += 1;
            has_content = true;
            continue;
        };
        // Кэшируем атрибуты для бейджей в GUI (фоновый поток, не UI).
        crate::system::remember_entry_attributes(&path);
        if file_type.is_symlink() {
            // Ссылки и точки повторной обработки не трогаем и считаем содержимым.
            has_content = true;
            continue;
        }
        if file_type.is_dir() {
            if is_protected_system_dir(&path) {
                has_content = true;
                continue;
            }
            let child_protected = is_hidden_or_readonly(&path);
            scan.scanned_dirs += 1;
            let (child_has_content, child_empty_count) =
                visit_dir(&path, depth + 1, enabled, now, scan, out, cancel);
            // Скрытая/Read-Only папка сама является содержимым родителя:
            // родитель не должен считаться пустым, даже если внутри пусто.
            if child_protected || child_has_content {
                has_content = true;
            } else {
                empty_children.push((path, child_empty_count));
            }
            continue;
        }
        if !file_type.is_file() {
            has_content = true;
            continue;
        }
        has_content = true;
        scan.scanned_files += 1;
        let Ok(metadata) = entry.metadata() else {
            scan.errors += 1;
            continue;
        };
        let size = metadata.len();
        if enabled[TailKind::ZeroByte.index()] && size == 0 {
            out.push(TailItem {
                path: path.clone(),
                kind: TailKind::ZeroByte,
                bytes: 0,
                detail: "0 байт".to_string(),
            });
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.eq_ignore_ascii_case("desktop.ini") || name.eq_ignore_ascii_case("thumbs.db") {
            continue;
        }
        if enabled[TailKind::Temporary.index()]
            && is_temp_tail_name(&name)
            && temp_tail_old_enough(metadata.modified().ok(), now)
        {
            let hours = metadata
                .modified()
                .ok()
                .and_then(|modified| now.duration_since(modified).ok())
                .map_or(0, |age| age.as_secs() / 3600);
            out.push(TailItem {
                path: path.clone(),
                kind: TailKind::Temporary,
                bytes: size,
                detail: format!("временный хвост · {hours} ч"),
            });
        }
        if enabled[TailKind::BrokenShortcut.index()]
            && path
                .extension()
                .and_then(|extension| extension.to_str())
                .is_some_and(|extension| extension.eq_ignore_ascii_case("lnk"))
        {
            if let Some(target) = read_shortcut_target(&path) {
                if !target.exists() {
                    out.push(TailItem {
                        path,
                        kind: TailKind::BrokenShortcut,
                        bytes: size,
                        detail: format!("цель не найдена: {}", target.display()),
                    });
                }
            }
        }
    }
    if has_content {
        if enabled[TailKind::EmptyFolder.index()] {
            for (path, nested) in empty_children {
                out.push(TailItem {
                    path,
                    kind: TailKind::EmptyFolder,
                    bytes: 0,
                    detail: format!("включая вложенные пустые папки: {nested}"),
                });
            }
        }
        (true, 0)
    } else if depth == 0 {
        // Сам корень никогда не предлагаем удалить: отдаём его пустых детей.
        if enabled[TailKind::EmptyFolder.index()] {
            for (path, nested) in empty_children {
                out.push(TailItem {
                    path,
                    kind: TailKind::EmptyFolder,
                    bytes: 0,
                    detail: format!("включая вложенные пустые папки: {nested}"),
                });
            }
        }
        (true, 0)
    } else {
        let nested = empty_children.iter().map(|(_, count)| *count).sum::<u64>() + 1;
        (false, nested)
    }
}

// ---------------------------------------------------------------------------
// Разбор ярлыков Windows (.lnk, MS-SHLLINK)
// ---------------------------------------------------------------------------

pub fn read_shortcut_target(path: &Path) -> Option<PathBuf> {
    let bytes = fs::read(path).ok()?;
    lnk_target_from_bytes(&bytes)
}

pub fn is_broken_shortcut(path: &Path) -> bool {
    read_shortcut_target(path)
        .is_some_and(|target| !target.as_os_str().is_empty() && !target.exists())
}

fn ansi_string(bytes: &[u8]) -> String {
    let end = bytes
        .iter()
        .position(|byte| *byte == 0)
        .unwrap_or(bytes.len());
    String::from_utf8_lossy(&bytes[..end]).into_owned()
}

fn utf16_string(bytes: &[u8]) -> String {
    let units: Vec<u16> = bytes
        .chunks_exact(2)
        .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
        .collect();
    let end = units
        .iter()
        .position(|unit| *unit == 0)
        .unwrap_or(units.len());
    String::from_utf16_lossy(&units[..end])
}

fn read_u16(data: &[u8], offset: usize) -> Option<usize> {
    Some(u16::from_le_bytes(data.get(offset..offset + 2)?.try_into().ok()?) as usize)
}

fn read_u32(data: &[u8], offset: usize) -> Option<usize> {
    Some(u32::from_le_bytes(data.get(offset..offset + 4)?.try_into().ok()?) as usize)
}

fn expand_env_vars(raw: &str) -> String {
    raw.split('%')
        .enumerate()
        .map(|(index, part)| {
            if index % 2 == 1 && !part.is_empty() {
                std::env::var(part).unwrap_or_else(|_| format!("%{part}%"))
            } else {
                part.to_string()
            }
        })
        .collect::<Vec<_>>()
        .join("%")
}

fn join_base_suffix(base: &str, suffix: &str) -> String {
    if suffix.is_empty() {
        base.to_string()
    } else if base.ends_with('\\') || base.ends_with('/') {
        format!("{base}{suffix}")
    } else {
        format!("{base}\\{suffix}")
    }
}

/// Достаёт целевой путь из бинарного Shell Link. Поддерживаются LinkInfo
/// (локальный путь, Unicode и ANSI), EnvironmentVariableDataBlock и
/// относительный путь. Неизвестный формат → `None` (ярлык не считаем битым).
pub fn lnk_target_from_bytes(data: &[u8]) -> Option<PathBuf> {
    if data.len() < 0x4C || u32::from_le_bytes(data[0..4].try_into().ok()?) != 0x4C {
        return None;
    }
    let flags = u32::from_le_bytes(data[20..24].try_into().ok()?);
    let mut offset = 0x4C_usize;
    if flags & 0x01 != 0 {
        let id_list_size = read_u16(data, offset)?;
        offset = offset.checked_add(2)?.checked_add(id_list_size)?;
    }
    let mut local_target: Option<String> = None;
    if flags & 0x02 != 0 {
        let info_size = read_u32(data, offset)?;
        let info_start = offset.checked_add(4)?;
        let info = data.get(info_start..info_start.checked_add(info_size)?)?;
        if info.len() >= 0x1C {
            let header_size = read_u32(info, 4)?;
            let info_flags = read_u32(info, 8)?;
            if info_flags & 0x01 != 0 {
                let base_ansi_offset = read_u32(info, 16)?;
                let suffix_ansi_offset = read_u32(info, 24)?;
                let mut base = if base_ansi_offset != 0 {
                    ansi_string(info.get(base_ansi_offset..)?)
                } else {
                    String::new()
                };
                let mut suffix = if suffix_ansi_offset != 0 {
                    ansi_string(info.get(suffix_ansi_offset..)?)
                } else {
                    String::new()
                };
                if header_size >= 0x24 && info.len() >= 0x24 {
                    let base_unicode_offset = read_u32(info, 28)?;
                    let suffix_unicode_offset = read_u32(info, 32)?;
                    if base_unicode_offset != 0 {
                        let unicode_base = utf16_string(info.get(base_unicode_offset..)?);
                        if !unicode_base.is_empty() {
                            base = unicode_base;
                        }
                    }
                    if suffix_unicode_offset != 0 {
                        let unicode_suffix = utf16_string(info.get(suffix_unicode_offset..)?);
                        if !unicode_suffix.is_empty() {
                            suffix = unicode_suffix;
                        }
                    }
                }
                if !base.is_empty() {
                    local_target = Some(join_base_suffix(&base, &suffix));
                }
            }
        }
        offset = info_start.checked_add(info_size)?;
    }
    // Строки LinkTargetIDList/LinkInfo: HasName, HasRelativePath, HasWorkingDir,
    // HasArguments, HasIconLocation — каждая с префиксом длины в UTF-16.
    let mut relative_target: Option<String> = None;
    for (bit, is_relative) in [
        (0x04_u32, false),
        (0x08, true),
        (0x10, false),
        (0x20, false),
        (0x40, false),
    ] {
        if flags & bit != 0 {
            let count = read_u16(data, offset)?;
            let bytes = data.get(offset + 2..offset + 2 + count * 2)?;
            if is_relative {
                relative_target = Some(utf16_string(bytes));
            }
            offset = offset.checked_add(2 + count * 2)?;
        }
    }
    // ExtraData: цепочка блоков (размер, сигнатура, данные).
    let mut env_target: Option<String> = None;
    while offset + 4 <= data.len() {
        let block_size = read_u32(data, offset)?;
        if block_size < 4 || offset + block_size > data.len() {
            break;
        }
        if block_size >= 8 {
            let signature = read_u32(data, offset + 4).unwrap_or(0);
            if signature == 0xA000_0001 && block_size >= 8 + 260 + 520 {
                let unicode = utf16_string(&data[offset + 8 + 260..offset + 8 + 260 + 520]);
                let ansi = ansi_string(&data[offset + 8..offset + 8 + 260]);
                let target = if unicode.is_empty() { ansi } else { unicode };
                if !target.is_empty() {
                    env_target = Some(expand_env_vars(&target));
                }
            }
        }
        offset += block_size;
    }
    if let Some(target) = env_target {
        return Some(PathBuf::from(target));
    }
    if let Some(target) = local_target {
        return Some(PathBuf::from(target));
    }
    relative_target.map(PathBuf::from)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::time::UNIX_EPOCH;

    struct TempDir(PathBuf);
    impl TempDir {
        fn new(tag: &str) -> Self {
            let unique = format!(
                "vc_tails_{tag}_{}_{}",
                std::process::id(),
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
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

    #[cfg(windows)]
    fn set_windows_attributes(path: &Path, extra: u32) {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::Storage::FileSystem::{GetFileAttributesW, SetFileAttributesW};
        let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
        // SAFETY: строка завершается NUL и живёт на время вызовов.
        let attributes = unsafe { GetFileAttributesW(wide.as_ptr()) };
        let ok = unsafe { SetFileAttributesW(wide.as_ptr(), attributes | extra) };
        assert_ne!(ok, 0);
    }

    #[cfg(windows)]
    #[test]
    fn hidden_and_readonly_entries_are_content_and_still_scanned() {
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_ATTRIBUTE_HIDDEN, FILE_ATTRIBUTE_READONLY,
        };
        let temp = TempDir::new("protected_attributes");
        let root = &temp.0;
        for folder in [
            "with_hidden",
            "with_readonly",
            "with_service",
            "truly_empty",
        ] {
            fs::create_dir_all(root.join(folder)).unwrap();
        }
        let hidden = root.join("with_hidden").join("hidden.txt");
        let readonly = root.join("with_readonly").join("readonly.txt");
        let desktop = root.join("with_service").join("desktop.ini");
        let thumbs = root.join("with_service").join("Thumbs.db");
        for path in [&hidden, &readonly, &desktop, &thumbs] {
            fs::write(path, b"x").unwrap();
        }
        set_windows_attributes(&hidden, FILE_ATTRIBUTE_HIDDEN);
        set_windows_attributes(&readonly, FILE_ATTRIBUTE_READONLY);
        set_windows_attributes(&desktop, FILE_ATTRIBUTE_HIDDEN);
        set_windows_attributes(&thumbs, FILE_ATTRIBUTE_HIDDEN);
        let hidden_zero = root.join("hidden_zero.txt");
        let readonly_zero = root.join("readonly_zero.txt");
        fs::write(&hidden_zero, b"").unwrap();
        fs::write(&readonly_zero, b"").unwrap();
        set_windows_attributes(&hidden_zero, FILE_ATTRIBUTE_HIDDEN);
        set_windows_attributes(&readonly_zero, FILE_ATTRIBUTE_READONLY);

        assert!(!is_empty_folder_tree(&root.join("with_hidden")));
        assert!(!is_empty_folder_tree(&root.join("with_readonly")));
        assert!(!is_empty_folder_tree(&root.join("with_service")));
        assert!(is_empty_folder_tree(&root.join("truly_empty")));

        let scan = scan_tails(root, &[true, true, false, false], SystemTime::now());
        let empty: Vec<_> = scan
            .items
            .iter()
            .filter(|item| item.kind == TailKind::EmptyFolder)
            .map(|item| item.path.strip_prefix(root).unwrap().to_path_buf())
            .collect();
        assert_eq!(empty, vec![PathBuf::from("truly_empty")]);
        let zero: Vec<_> = scan
            .items
            .iter()
            .filter(|item| item.kind == TailKind::ZeroByte)
            .map(|item| item.path.file_name().unwrap().to_os_string())
            .collect();
        assert!(zero.iter().any(|name| name == "hidden_zero.txt"));
        assert!(zero.iter().any(|name| name == "readonly_zero.txt"));

        for path in [
            &readonly,
            &readonly_zero,
            &hidden,
            &desktop,
            &thumbs,
            &hidden_zero,
        ] {
            let mut permissions = fs::metadata(path).unwrap().permissions();
            #[allow(clippy::permissions_set_readonly_false)]
            permissions.set_readonly(false);
            let _ = fs::set_permissions(path, permissions);
        }
    }

    /// Минимальный .lnk с LinkInfo и ANSI-целью.
    fn fake_lnk(target: &str) -> Vec<u8> {
        let mut data = vec![0_u8; 0x4C];
        data[0..4].copy_from_slice(&0x4C_u32.to_le_bytes());
        data[20..24].copy_from_slice(&0x02_u32.to_le_bytes());
        let base = target.as_bytes();
        let header_size = 0x1C_usize;
        let base_offset = header_size;
        let suffix_offset = base_offset + base.len() + 1;
        let info_size = suffix_offset + 1;
        let mut info = vec![0_u8; info_size];
        info[0..4].copy_from_slice(&(info_size as u32).to_le_bytes());
        info[4..8].copy_from_slice(&(header_size as u32).to_le_bytes());
        info[8..12].copy_from_slice(&1_u32.to_le_bytes());
        info[16..20].copy_from_slice(&(base_offset as u32).to_le_bytes());
        info[24..28].copy_from_slice(&(suffix_offset as u32).to_le_bytes());
        info[base_offset..base_offset + base.len()].copy_from_slice(base);
        data.extend_from_slice(&(info_size as u32).to_le_bytes());
        data.extend_from_slice(&info);
        data
    }

    #[test]
    fn protected_system_directories_are_never_offered() {
        assert!(is_protected_system_dir(Path::new(r"C:\Windows")));
        assert!(is_protected_system_dir(Path::new(r"C:\Program Files")));
        assert!(is_protected_system_dir(Path::new(r"C:\ProgramData")));
        assert!(is_protected_system_dir(Path::new(r"C:\Users")));
        assert!(is_protected_system_dir(Path::new(r"C:\")));
        assert!(!is_protected_system_dir(Path::new(r"D:\Downloads")));
        let temp = TempDir::new("protected");
        fs::create_dir_all(temp.0.join("Windows").join("empty")).unwrap();
        fs::write(temp.0.join("keep.txt"), b"x").unwrap();
        let scan = scan_tails(&temp.0, &[true, true, true, true], SystemTime::now());
        assert!(
            scan.items
                .iter()
                .all(|item| item.kind != TailKind::EmptyFolder)
        );
    }

    #[test]
    fn nested_empty_folders_collapse_to_topmost_and_root_is_never_offered() {
        let temp = TempDir::new("nested");
        let root = &temp.0;
        fs::create_dir_all(root.join("matryoshka").join("level2").join("level3")).unwrap();
        fs::create_dir_all(root.join("other_empty")).unwrap();
        fs::create_dir_all(root.join("with_file")).unwrap();
        fs::write(root.join("with_file").join("keep.txt"), b"data").unwrap();

        let scan = scan_tails(root, &[true, false, false, false], SystemTime::now());
        let empty: Vec<_> = scan
            .items
            .iter()
            .filter(|item| item.kind == TailKind::EmptyFolder)
            .map(|item| item.path.strip_prefix(root).unwrap().to_path_buf())
            .collect();
        assert_eq!(
            empty,
            vec![PathBuf::from("matryoshka"), PathBuf::from("other_empty")]
        );
        assert!(scan.items.iter().all(|item| item.path != *root));
    }

    #[test]
    fn detects_zero_byte_and_only_old_temp_tails() {
        let temp = TempDir::new("files");
        let root = &temp.0;
        fs::write(root.join("zero.txt"), b"").unwrap();
        let old = root.join("setup.exe.crdownload");
        fs::write(&old, b"partial").unwrap();
        let now = SystemTime::now();
        let old_time = now - Duration::from_secs(48 * 3600);
        let handle = fs::OpenOptions::new().write(true).open(&old).unwrap();
        let _ = handle.set_modified(old_time);
        drop(handle);
        let fresh = root.join("fresh.tmp");
        fs::write(&fresh, b"new").unwrap();

        let scan = scan_tails(root, &[false, true, true, false], now);
        let zero: Vec<_> = scan
            .items
            .iter()
            .filter(|item| item.kind == TailKind::ZeroByte)
            .collect();
        let temporary: Vec<_> = scan
            .items
            .iter()
            .filter(|item| item.kind == TailKind::Temporary)
            .collect();
        assert_eq!(zero.len(), 1);
        assert!(zero[0].path.ends_with("zero.txt"));
        assert_eq!(temporary.len(), 1);
        assert!(temporary[0].path.ends_with("setup.exe.crdownload"));
        assert!(
            scan.items
                .iter()
                .all(|item| !item.path.ends_with("fresh.tmp"))
        );
        assert!(is_temp_tail_name("a.CRDOWNLOAD"));
        assert!(is_temp_tail_name("x.bak"));
        assert!(!is_temp_tail_name("x.txt"));
    }

    #[test]
    fn parses_lnk_target_and_detects_broken_shortcut() {
        let temp = TempDir::new("lnk");
        let root = &temp.0;
        let existing = root.join("exists.txt");
        fs::write(&existing, b"ok").unwrap();
        let missing = root.join("missing_target_987654.txt");

        let parsed = lnk_target_from_bytes(&fake_lnk(&missing.to_string_lossy())).unwrap();
        assert_eq!(parsed, missing);
        let good = root.join("good.lnk");
        let bad = root.join("bad.lnk");
        let mut file = fs::File::create(&good).unwrap();
        file.write_all(&fake_lnk(&existing.to_string_lossy()))
            .unwrap();
        drop(file);
        let mut file = fs::File::create(&bad).unwrap();
        file.write_all(&fake_lnk(&missing.to_string_lossy()))
            .unwrap();
        drop(file);
        assert!(!is_broken_shortcut(&good));
        assert!(is_broken_shortcut(&bad));

        let scan = scan_tails(root, &[false, false, false, true], SystemTime::now());
        assert_eq!(scan.items.len(), 1);
        assert!(scan.items[0].path.ends_with("bad.lnk"));
        assert!(scan.items[0].detail.contains("missing_target_987654"));
    }

    #[test]
    fn garbage_lnk_is_not_treated_as_broken() {
        assert_eq!(lnk_target_from_bytes(b"not a shortcut"), None);
        assert!(!is_temp_tail_name("file.tmp.txt"));
    }
}
