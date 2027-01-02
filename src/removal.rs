//! Безопасное удаление файлов: корзина, безвозвратное удаление и симуляция.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use crate::scan::FileInfo;

/// Снимает атрибут «только для чтения» перед удалением/переносом, чтобы
/// Windows не отвечал `Access Denied` на read-only файлы и каталоги.
pub fn clear_readonly_for_removal(path: &Path) -> io::Result<()> {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::Storage::FileSystem::{
            GetFileAttributesW, INVALID_FILE_ATTRIBUTES, SetFileAttributesW,
        };
        const FILE_ATTRIBUTE_READONLY: u32 = 0x1;
        let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
        // SAFETY: строка завершается NUL и живёт на время обоих вызовов.
        let attributes = unsafe { GetFileAttributesW(wide.as_ptr()) };
        if attributes == INVALID_FILE_ATTRIBUTES {
            return Err(io::Error::last_os_error());
        }
        if attributes & FILE_ATTRIBUTE_READONLY == 0 {
            return Ok(());
        }
        let ok =
            unsafe { SetFileAttributesW(wide.as_ptr(), attributes & !FILE_ATTRIBUTE_READONLY) };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
    #[cfg(not(windows))]
    {
        let metadata = fs::symlink_metadata(path)?;
        if metadata.permissions().readonly() {
            let mut permissions = metadata.permissions();
            #[allow(clippy::permissions_set_readonly_false)]
            permissions.set_readonly(false);
            fs::set_permissions(path, permissions)?;
        }
        Ok(())
    }
}

/// Способ удаления.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RemovalMode {
    /// Перемещение в системную корзину (поведение по умолчанию).
    Trash,
    /// Безвозвратное удаление через `std::fs::remove_file` (флаг --permanent).
    Permanent,
}

/// Результат обработки одного файла.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RemovalOutcome {
    Trashed { bytes: u64 },
    PermanentlyDeleted { bytes: u64 },
    Simulated { bytes: u64, permanent: bool },
}

/// Счётчики фактических и симулированных удалений.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct DeleteStats {
    /// Файлов успешно удалено из исходных папок (корзина + безвозвратно).
    pub deleted_files: u64,
    pub trashed_files: u64,
    pub permanently_deleted_files: u64,
    pub failed_deletions: u64,
    /// Группы, удаление которых отменено: файл, который должен был остаться,
    /// изменился или исчез после сканирования.
    pub skipped_groups: u64,
    /// Объём файлов, перемещённых в корзину. Место освобождается после её очистки.
    pub trashed_bytes: u64,
    /// Реально освобождённое место: только безвозвратно удалённые файлы.
    pub freed_bytes: u64,
    /// Сколько файлов было бы удалено в режиме --dry-run.
    pub simulated_files: u64,
    pub simulated_trashed_bytes: u64,
    pub simulated_freed_bytes: u64,
}

impl DeleteStats {
    pub fn record(&mut self, outcome: RemovalOutcome) {
        match outcome {
            RemovalOutcome::Trashed { bytes } => {
                self.deleted_files = self.deleted_files.saturating_add(1);
                self.trashed_files = self.trashed_files.saturating_add(1);
                self.trashed_bytes = self.trashed_bytes.saturating_add(bytes);
            }
            RemovalOutcome::PermanentlyDeleted { bytes } => {
                self.deleted_files = self.deleted_files.saturating_add(1);
                self.permanently_deleted_files = self.permanently_deleted_files.saturating_add(1);
                self.freed_bytes = self.freed_bytes.saturating_add(bytes);
            }
            RemovalOutcome::Simulated { bytes, permanent } => {
                self.simulated_files = self.simulated_files.saturating_add(1);
                if permanent {
                    self.simulated_freed_bytes = self.simulated_freed_bytes.saturating_add(bytes);
                } else {
                    self.simulated_trashed_bytes =
                        self.simulated_trashed_bytes.saturating_add(bytes);
                }
            }
        }
    }

    pub fn record_failure(&mut self) {
        self.failed_deletions = self.failed_deletions.saturating_add(1);
    }

    pub fn record_skipped_group(&mut self) {
        self.skipped_groups = self.skipped_groups.saturating_add(1);
    }
}

/// Причина, по которой файл не был удалён.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RemovalFailureKind {
    /// Корзина недоступна, заполнена или не вмещает файл.
    RecycleBinBlocked,
    /// Другая ошибка: файл изменился, нет доступа и т. п.
    Other,
}

/// Ошибка удаления с признаком, можно ли предложить безвозвратное удаление.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemovalFailure {
    pub kind: RemovalFailureKind,
    pub message: String,
}

struct TrashFailure {
    code: i32,
    message: String,
}

fn changed_file_error(reason: &str) -> String {
    format!("файл изменился после сканирования ({reason}); он не был удалён")
}

/// Проверяет, что файл всё ещё существует, остаётся обычным файлом (не
/// символической ссылкой) и имеет те же размер и время изменения, что и при
/// сканировании.
///
/// Вызывается непосредственно перед каждым удалением (включая симуляцию), а
/// также для файлов, которые остаются в группе: если сохраняемая копия уже
/// изменилась или исчезла, удалять остальные копии этой группы нельзя.
pub fn validate_unchanged(file: &FileInfo) -> Result<(), String> {
    let metadata = fs::symlink_metadata(&file.path)
        .map_err(|error| format!("файл больше недоступен: {error}"))?;

    if metadata.file_type().is_symlink() {
        return Err(changed_file_error("путь подменён символической ссылкой"));
    }
    if !metadata.file_type().is_file() {
        return Err(changed_file_error("это больше не обычный файл"));
    }
    // symlink_metadata на Windows не считает junction символической ссылкой,
    // поэтому отдельно проверяем атрибут reparse-точки через WinAPI без
    // перехода по ссылке. Ошибка проверки трактуется как «файл изменился».
    match crate::scan::hard_link_info(&file.path) {
        Ok(information) if information.is_reparse_point => {
            return Err(changed_file_error(
                "путь подменён reparse-точкой (символической ссылкой или junction)",
            ));
        }
        Ok(_) => {}
        Err(error) => {
            return Err(changed_file_error(&format!(
                "не удалось проверить тип файла: {error}"
            )));
        }
    }
    if metadata.len() != file.size {
        return Err(changed_file_error(&format!(
            "размер был {} байт, стал {} байт",
            file.size,
            metadata.len()
        )));
    }

    let modified = metadata
        .modified()
        .map_err(|error| format!("не удалось проверить время изменения: {error}"))?;
    if modified != file.modified {
        return Err(changed_file_error("время изменения не совпадает"));
    }

    Ok(())
}

/// Удаляет (или симулирует удаление) один ранее просканированный файл.
///
/// Перед любым действием, кроме открытия на чтение, проверяется неизменность
/// файла. В режиме `dry_run` проверка тоже выполняется, но ни корзина, ни
/// `remove_file` не вызываются. Ошибка возвращается как текст для вывода
/// предупреждения; остальные файлы можно обрабатывать дальше.
pub fn remove_scanned_file(
    file: &FileInfo,
    mode: RemovalMode,
    dry_run: bool,
) -> Result<RemovalOutcome, String> {
    remove_scanned_file_detailed(file, mode, dry_run).map_err(|failure| failure.message)
}

/// То же, что [`remove_scanned_file`], но отдельно помечает ошибки корзины,
/// после которых пользователю можно предложить безвозвратное удаление.
pub fn remove_scanned_file_detailed(
    file: &FileInfo,
    mode: RemovalMode,
    dry_run: bool,
) -> Result<RemovalOutcome, RemovalFailure> {
    validate_unchanged(file).map_err(|message| RemovalFailure {
        kind: RemovalFailureKind::Other,
        message,
    })?;

    if dry_run {
        return Ok(RemovalOutcome::Simulated {
            bytes: file.size,
            permanent: matches!(mode, RemovalMode::Permanent),
        });
    }

    match mode {
        RemovalMode::Trash => match delete_to_recycle_bin(&file.path, file.size) {
            Ok(()) => Ok(RemovalOutcome::Trashed { bytes: file.size }),
            Err(failure) => {
                let kind = if is_recycle_bin_blocked(failure.code, &failure.message) {
                    RemovalFailureKind::RecycleBinBlocked
                } else {
                    RemovalFailureKind::Other
                };
                Err(RemovalFailure {
                    kind,
                    message: format!("не удалось переместить в корзину: {}", failure.message),
                })
            }
        },
        RemovalMode::Permanent => clear_readonly_for_removal(&file.path)
            .and_then(|()| fs::remove_file(&file.path))
            .map(|()| RemovalOutcome::PermanentlyDeleted { bytes: file.size })
            .map_err(|error| RemovalFailure {
                kind: RemovalFailureKind::Other,
                message: format!("не удалось удалить безвозвратно: {error}"),
            }),
    }
}

/// Перемещает пустой каталог (в том числе «матрёшку» из пустых вложенных
/// папок) в корзину Windows парой `$I/$R`. Вызывающий обязан предварительно
/// убедиться, что в поддереве нет файлов.
pub fn recycle_empty_directory(path: &std::path::Path) -> Result<(), String> {
    clear_readonly_for_removal(path)
        .map_err(|error| format!("не удалось снять атрибут «только для чтения»: {error}"))?;
    #[cfg(windows)]
    {
        delete_to_recycle_bin(path, 0).map_err(|failure| failure.message)
    }
    #[cfg(not(windows))]
    {
        trash::delete(path).map_err(|error| error.to_string())
    }
}

#[cfg(not(windows))]
fn trash_failure(error: trash::Error) -> TrashFailure {
    let code = match &error {
        trash::Error::Os { code, .. } => *code,
        _ => 0,
    };
    TrashFailure {
        code,
        message: error.to_string(),
    }
}

fn delete_to_recycle_bin(path: &std::path::Path, size: u64) -> Result<(), TrashFailure> {
    clear_readonly_for_removal(path).map_err(|error| TrashFailure {
        code: 0,
        message: format!("не удалось снять атрибут «только для чтения»: {error}"),
    })?;
    #[cfg(windows)]
    {
        // Shell-операции (включая Microsoft.VisualBasic.FileSystem.DeleteFile)
        // возвращают ERROR_CALL_NOT_IMPLEMENTED, если процесс запущен без
        // интерактивного рабочего стола. Поэтому раскладываем корзину сами:
        // переносим файл в $Recycle.Bin\<SID> под именем $R… и рядом пишем
        // служебный $I… с исходным путём, размером и временем удаления.
        windows_recycle::recycle(path, size).map_err(|message| TrashFailure { code: 0, message })
    }
    #[cfg(not(windows))]
    {
        trash::delete(path).map_err(trash_failure)
    }
}

#[cfg(windows)]
mod windows_recycle {
    use std::ffi::{OsStr, OsString};
    use std::fs::{self, OpenOptions};
    use std::io::{ErrorKind, Write};
    use std::os::windows::ffi::OsStrExt;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

    use windows_sys::Win32::Foundation::{CloseHandle, GetLastError, HANDLE, LocalFree};
    use windows_sys::Win32::Security::Authorization::ConvertSidToStringSidW;
    use windows_sys::Win32::Security::{GetTokenInformation, TOKEN_QUERY, TOKEN_USER, TokenUser};
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

    /// Каталог корзины в корне тома. Имя регистронезависимо в Windows.
    const RECYCLE_BIN_DIR: &str = "$Recycle.Bin";
    const NAME_ALPHABET: &[u8; 36] = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZ";
    /// Смещение между 1601-01-01 (FILETIME) и 1970-01-01 (UNIX).
    const FILETIME_EPOCH_OFFSET_SECONDS: u64 = 11_644_473_600;
    static RANDOM_STATE: AtomicU64 = AtomicU64::new(0);

    /// Переносит файл в корзину текущего пользователя на том же томе.
    ///
    /// Сначала создаётся `$I<id>.<ext>` (исходный путь, размер, время удаления),
    /// затем файл атомарно переименовывается в `$R<id>.<ext>` рядом с ним.
    /// Если переименовать не удалось, служебный файл удаляется и исходный файл
    /// остаётся на месте.
    pub(super) fn recycle(path: &Path, size: u64) -> Result<(), String> {
        let path = std::path::absolute(path)
            .map_err(|error| format!("не удалось определить путь к файлу: {error}"))?;
        let native_result = (|| {
            let root = volume_root(&path)?;
            let sid = current_user_sid()?;
            let bin_dir = root.join(RECYCLE_BIN_DIR).join(sid);
            recycle_into(&bin_dir, &path, size)
        })();

        match native_result {
            Ok(()) => Ok(()),
            Err(native_error) => recycle_with_powershell(&path).map_err(|shell_error| {
                format!("{native_error}; запасной способ через PowerShell: {shell_error}")
            }),
        }
    }

    /// Запасной способ для систем, где защита Windows не разрешает неизвестному
    /// exe создавать файлы в `$Recycle.Bin`. PowerShell — доверенная подпись
    /// Microsoft — раскладывает ту же пару `$I`/`$R` через .NET. Shell API
    /// (SHFileOperation/VisualBasic) здесь не используется: без Проводника оно
    /// возвращает ERROR_CALL_NOT_IMPLEMENTED.
    fn recycle_with_powershell(path: &Path) -> Result<(), String> {
        use std::os::windows::process::CommandExt;
        use std::process::{Command, Stdio};

        const SCRIPT: &str = r#"
$ErrorActionPreference = 'Stop'
[Console]::OutputEncoding = [System.Text.Encoding]::UTF8
try {
    $path = $env:VIDEO_DUPES_TRASH_PATH
    if ([string]::IsNullOrEmpty($path)) { throw 'VIDEO_DUPES_TRASH_PATH is empty' }
    $file = Get-Item -LiteralPath $path -Force
    if ($file.PSIsContainer) { throw 'path is not a file' }
    $originalPath = [IO.Path]::GetFullPath($path)
    if ($originalPath.StartsWith('\\?\UNC\')) {
        $originalPath = '\\' + $originalPath.Substring(8)
    } elseif ($originalPath.StartsWith('\\?\')) {
        $originalPath = $originalPath.Substring(4)
    }
    $pathChars = $originalPath + [char]0
    $pathBytes = [Text.Encoding]::Unicode.GetBytes($pathChars)
    $info = [byte[]]::new(28 + $pathBytes.Length)
    [BitConverter]::GetBytes([uint64]2).CopyTo($info, 0)
    [BitConverter]::GetBytes([uint64]$file.Length).CopyTo($info, 8)
    [BitConverter]::GetBytes([uint64][DateTime]::UtcNow.ToFileTimeUtc()).CopyTo($info, 16)
    [BitConverter]::GetBytes([uint32]$pathChars.Length).CopyTo($info, 24)
    $pathBytes.CopyTo($info, 28)
    $sid = [Security.Principal.WindowsIdentity]::GetCurrent().User.Value
    $bin = [IO.Path]::Combine([IO.Path]::Combine([IO.Path]::GetPathRoot($originalPath), '$Recycle.Bin'), $sid)
    [void][IO.Directory]::CreateDirectory($bin)
    $ext = [IO.Path]::GetExtension($originalPath)
    for ($attempt = 0; $attempt -lt 16; $attempt++) {
        $id = [Guid]::NewGuid().ToString('N').Substring(0, 6).ToUpperInvariant()
        $infoPath = [IO.Path]::Combine($bin, '$I' + $id + $ext)
        $dataPath = [IO.Path]::Combine($bin, '$R' + $id + $ext)
        if ([IO.File]::Exists($infoPath) -or [IO.File]::Exists($dataPath)) { continue }
        try {
            $stream = [IO.File]::Open($infoPath, [IO.FileMode]::CreateNew, [IO.FileAccess]::Write, [IO.FileShare]::None)
        } catch [System.IO.IOException] {
            if ([IO.File]::Exists($infoPath)) { continue }
            throw
        }
        try {
            $stream.Write($info, 0, $info.Length)
        } finally {
            $stream.Dispose()
        }
        try {
            [IO.File]::Move($originalPath, $dataPath)
        } catch {
            [IO.File]::Delete($infoPath)
            throw
        }
        if ([IO.File]::Exists($originalPath)) { throw 'file still exists after move' }
        exit 0
    }
    throw 'could not allocate a free recycle bin name'
} catch {
    [Console]::Error.WriteLine($_.Exception.Message)
    exit 1
}
"#;

        // CREATE_NO_WINDOW: не показывать консоль PowerShell поверх окна программы.
        let output = Command::new("powershell.exe")
            .args([
                "-NoLogo",
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                SCRIPT,
            ])
            .env("VIDEO_DUPES_TRASH_PATH", path)
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .creation_flags(0x0800_0000)
            .output()
            .map_err(|error| format!("не удалось запустить PowerShell: {error}"))?;

        if output.status.success() && !path.exists() {
            return Ok(());
        }
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        if output.status.success() {
            Err("PowerShell завершился успешно, но файл остался на месте".into())
        } else if stderr.is_empty() {
            Err(format!(
                "PowerShell не смог переместить файл (код выхода {:?})",
                output.status.code()
            ))
        } else {
            Err(stderr)
        }
    }

    /// Раскладывает $I/$R в указанном каталоге корзины. Вынесено отдельно,
    /// чтобы тест мог проверить всю последовательность в своей временной папке.
    fn recycle_into(bin_dir: &Path, path: &Path, size: u64) -> Result<(), String> {
        fs::create_dir_all(bin_dir).map_err(|error| {
            format!("не удалось открыть корзину {}: {error}", bin_dir.display())
        })?;
        let original_path_units = original_path_units(path);
        let deleted_at = current_filetime();
        let info = build_info_bytes(&original_path_units, size, deleted_at)?;
        let (info_path, data_path) = create_info_file(bin_dir, path, &info)?;

        if let Err(error) = fs::rename(path, &data_path) {
            let _ = fs::remove_file(&info_path);
            return Err(format!("не удалось перенести файл в корзину: {error}"));
        }
        Ok(())
    }

    fn volume_root(absolute: &Path) -> Result<PathBuf, String> {
        absolute
            .ancestors()
            .last()
            .filter(|root| !root.as_os_str().is_empty())
            .map(Path::to_path_buf)
            .ok_or_else(|| "не удалось определить корень тома для корзины".to_string())
    }

    /// Создаёт служебный файл корзины, подбирая свободное имя. Возвращает пути
    /// `$I…` и `$R…`; сам файл данных переименовывается вызывающим кодом.
    fn create_info_file(
        bin_dir: &Path,
        original: &Path,
        info: &[u8],
    ) -> Result<(PathBuf, PathBuf), String> {
        let extension = original.extension().filter(|ext| !ext.is_empty());
        for _ in 0..128 {
            let id = next_id();
            let info_path = bin_dir.join(entry_name("$I", &id, extension));
            let data_path = bin_dir.join(entry_name("$R", &id, extension));
            if data_path.exists() {
                continue;
            }

            match OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&info_path)
            {
                Ok(mut file) => {
                    if let Err(error) = file.write_all(info) {
                        drop(file);
                        let _ = fs::remove_file(&info_path);
                        return Err(format!(
                            "не удалось записать служебные данные корзины: {error}"
                        ));
                    }
                    // Другой процесс мог занять $R между проверкой и записью $I.
                    if data_path.exists() {
                        let _ = fs::remove_file(&info_path);
                        continue;
                    }
                    return Ok((info_path, data_path));
                }
                Err(error) if error.kind() == ErrorKind::AlreadyExists => continue,
                Err(error) => {
                    return Err(format!(
                        "не удалось создать служебный файл корзины {}: {error}",
                        info_path.display()
                    ));
                }
            }
        }
        Err("не удалось подобрать свободное имя для корзины".into())
    }

    fn entry_name(prefix: &str, id: &str, extension: Option<&OsStr>) -> OsString {
        let mut name = OsString::from(prefix);
        name.push(id);
        if let Some(extension) = extension {
            name.push(".");
            name.push(extension);
        }
        name
    }

    /// Сериализует метаданные корзины Windows Vista+ (формат $I версии 2).
    /// Все целые — little-endian; путь — UTF-16LE с завершающим нулём, а поле
    /// длины считает символы UTF-16 вместе с этим нулём.
    fn build_info_bytes(
        original_path_units: &[u16],
        size: u64,
        deleted_at: u64,
    ) -> Result<Vec<u8>, String> {
        let path_length = original_path_units
            .len()
            .checked_add(1)
            .and_then(|length| u32::try_from(length).ok())
            .ok_or_else(|| "слишком длинный путь для корзины".to_string())?;
        let mut bytes = Vec::with_capacity(28 + original_path_units.len() * 2 + 2);
        bytes.extend_from_slice(&2_u64.to_le_bytes());
        bytes.extend_from_slice(&size.to_le_bytes());
        bytes.extend_from_slice(&deleted_at.to_le_bytes());
        bytes.extend_from_slice(&path_length.to_le_bytes());
        for unit in original_path_units
            .iter()
            .copied()
            .chain(std::iter::once(0))
        {
            bytes.extend_from_slice(&unit.to_le_bytes());
        }
        Ok(bytes)
    }

    /// Убирает verbatim-префикс `\\?\` из пути, чтобы в корзине сохранился
    /// обычный путь `D:\папка\файл.mp4` (или UNC-путь), пригодный для
    /// восстановления через Проводник.
    fn original_path_units(path: &Path) -> Vec<u16> {
        let mut units: Vec<u16> = path.as_os_str().encode_wide().collect();
        const VERBATIM: [u16; 4] = [92, 92, 63, 92]; // \\?\
        const VERBATIM_UNC: [u16; 8] = [92, 92, 63, 92, 85, 78, 67, 92]; // \\?\UNC\

        if units.starts_with(&VERBATIM_UNC) {
            let mut unc = vec![92, 92];
            unc.extend_from_slice(&units[VERBATIM_UNC.len()..]);
            units = unc;
        } else if units.starts_with(&VERBATIM) {
            units.drain(..VERBATIM.len());
        }
        units
    }

    fn current_filetime() -> u64 {
        let since_epoch = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default();
        (since_epoch
            .as_secs()
            .saturating_add(FILETIME_EPOCH_OFFSET_SECONDS))
        .saturating_mul(10_000_000)
        .saturating_add(u64::from(since_epoch.subsec_nanos()) / 100)
    }

    fn next_id() -> String {
        let counter = RANDOM_STATE.fetch_add(1, Ordering::Relaxed);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_nanos() as u64)
            .unwrap_or_default();
        let mut state = nanos
            ^ (u64::from(std::process::id()) << 32)
            ^ counter.wrapping_mul(0x9E37_79B9_7F4A_7C15);
        // SplitMix64: нужен только равномерный идентификатор, не секрет.
        state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        state = (state ^ (state >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        state = (state ^ (state >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        state ^= state >> 31;

        let mut id = String::with_capacity(6);
        for _ in 0..6 {
            id.push(NAME_ALPHABET[(state % NAME_ALPHABET.len() as u64) as usize] as char);
            state /= NAME_ALPHABET.len() as u64;
        }
        id
    }

    struct OwnedToken(HANDLE);

    impl Drop for OwnedToken {
        fn drop(&mut self) {
            // SAFETY: дескриптор получен из OpenProcessToken и ещё не закрыт.
            unsafe {
                CloseHandle(self.0);
            }
        }
    }

    fn last_error(operation: &str) -> String {
        // SAFETY: GetLastError не принимает аргументов и не владеет памятью.
        let code = unsafe { GetLastError() };
        format!(
            "{operation}: {}",
            std::io::Error::from_raw_os_error(code as i32)
        )
    }

    /// Возвращает строковый SID пользователя из маркера текущего процесса.
    fn current_user_sid() -> Result<String, String> {
        // SAFETY: все указатели ниже указывают на локальные буферы или
        // принадлежат Windows; выделенная ConvertSidToStringSidW память
        // освобождается через LocalFree, дескриптор маркера — через Drop.
        unsafe {
            let mut raw_token: HANDLE = std::ptr::null_mut();
            if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut raw_token) == 0 {
                return Err(last_error("не удалось открыть маркер пользователя"));
            }
            let token = OwnedToken(raw_token);

            let mut needed = 0_u32;
            GetTokenInformation(token.0, TokenUser, std::ptr::null_mut(), 0, &mut needed);
            if needed == 0 {
                return Err(last_error("не удалось получить данные пользователя"));
            }
            let word_count = (needed as usize).div_ceil(std::mem::size_of::<usize>());
            let mut buffer = vec![0_usize; word_count];
            if GetTokenInformation(
                token.0,
                TokenUser,
                buffer.as_mut_ptr().cast(),
                needed,
                &mut needed,
            ) == 0
            {
                return Err(last_error("не удалось получить SID пользователя"));
            }
            let user = &*(buffer.as_ptr().cast::<TOKEN_USER>());

            let mut raw_sid: *mut u16 = std::ptr::null_mut();
            if ConvertSidToStringSidW(user.User.Sid, &mut raw_sid) == 0 {
                return Err(last_error("не удалось преобразовать SID пользователя"));
            }
            let mut length = 0_usize;
            while *raw_sid.add(length) != 0 {
                length += 1;
            }
            let units = std::slice::from_raw_parts(raw_sid, length).to_vec();
            LocalFree(raw_sid.cast());

            String::from_utf16(&units)
                .map_err(|error| format!("не удалось прочитать SID пользователя: {error}"))
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn info_file_uses_vista_layout_and_utf16_path() {
            let path: Vec<u16> = "D:\\Видео\\ролик.mp4".encode_utf16().collect();
            let bytes = build_info_bytes(&path, 0x1234_5678_9ABC_DEF0, 133_000_000_000_000_000)
                .expect("метаданные корзины");

            assert_eq!(bytes.len(), 28 + (path.len() + 1) * 2);
            assert_eq!(u64::from_le_bytes(bytes[0..8].try_into().unwrap()), 2);
            assert_eq!(
                u64::from_le_bytes(bytes[8..16].try_into().unwrap()),
                0x1234_5678_9ABC_DEF0
            );
            assert_eq!(
                u64::from_le_bytes(bytes[16..24].try_into().unwrap()),
                133_000_000_000_000_000
            );
            assert_eq!(
                u32::from_le_bytes(bytes[24..28].try_into().unwrap()) as usize,
                path.len() + 1
            );
            let stored: Vec<u16> = bytes[28..]
                .chunks_exact(2)
                .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
                .collect();
            assert_eq!(stored.last(), Some(&0));
            assert_eq!(&stored[..path.len()], path.as_slice());
        }

        #[test]
        fn verbatim_prefix_is_removed_from_original_path() {
            let path = Path::new(r"\\?\D:\Видео\ролик.mp4");
            let units = original_path_units(path);
            assert_eq!(
                units,
                "D:\\Видео\\ролик.mp4".encode_utf16().collect::<Vec<_>>()
            );

            let unc = Path::new(r"\\?\UNC\server\share\video.mp4");
            assert_eq!(
                original_path_units(unc),
                r"\\server\share\video.mp4"
                    .encode_utf16()
                    .collect::<Vec<_>>()
            );
        }

        #[test]
        fn recycle_entry_keeps_original_extension() {
            let name = entry_name("$I", "ABC123", Some(OsStr::new("mp4")));
            assert_eq!(name, OsString::from("$IABC123.mp4"));
            let name = entry_name("$R", "ABC123", None);
            assert_eq!(name, OsString::from("$RABC123"));
        }

        #[test]
        fn recycle_into_creates_matching_pair_and_moves_the_file() {
            let base = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .join("target")
                .join("tmp")
                .join(format!("unit_recycle_{}", std::process::id()));
            let _ = fs::remove_dir_all(&base);
            let source_dir = base.join("source");
            let bin_dir = base.join("fake_recycle_bin").join("test-sid");
            fs::create_dir_all(&source_dir).unwrap();
            let source = source_dir.join("ролик.mp4");
            let data = b"video payload with a non-ASCII name";
            fs::write(&source, data).unwrap();

            recycle_into(&bin_dir, &source, data.len() as u64)
                .expect("перенести в тестовую корзину");
            assert!(!source.exists(), "исходный файл должен исчезнуть");

            let names: Vec<String> = fs::read_dir(&bin_dir)
                .unwrap()
                .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
                .collect();
            assert_eq!(names.len(), 2, "должны быть ровно $I и $R: {names:?}");
            let data_name = names
                .iter()
                .find(|name| name.starts_with("$R"))
                .expect("файл данных $R");
            let info_name = names
                .iter()
                .find(|name| name.starts_with("$I"))
                .expect("служебный файл $I");
            let id = data_name
                .strip_prefix("$R")
                .and_then(|rest| rest.strip_suffix(".mp4"))
                .expect("имя $R с исходным расширением");
            assert_eq!(id.len(), 6);
            assert_eq!(info_name, &format!("$I{id}.mp4"));
            assert_eq!(fs::read(bin_dir.join(data_name)).unwrap(), data);

            let info = fs::read(bin_dir.join(info_name)).unwrap();
            assert_eq!(u64::from_le_bytes(info[0..8].try_into().unwrap()), 2);
            assert_eq!(
                u64::from_le_bytes(info[8..16].try_into().unwrap()),
                data.len() as u64
            );
            assert_ne!(u64::from_le_bytes(info[16..24].try_into().unwrap()), 0);
            let stored_units: Vec<u16> = info[28..]
                .chunks_exact(2)
                .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
                .collect();
            let mut expected = original_path_units(&source);
            expected.push(0);
            assert_eq!(stored_units, expected);

            fs::remove_dir_all(&base).unwrap();
        }

        #[test]
        fn failed_move_removes_the_orphan_info_file() {
            let base = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .join("target")
                .join("tmp")
                .join(format!("unit_recycle_fail_{}", std::process::id()));
            let _ = fs::remove_dir_all(&base);
            let bin_dir = base.join("fake_recycle_bin");
            let missing = base.join("missing.mp4");

            let error = recycle_into(&bin_dir, &missing, 10).expect_err("файла нет");
            assert!(
                error.contains("не удалось перенести файл в корзину"),
                "{error}"
            );
            assert_eq!(fs::read_dir(&bin_dir).unwrap().count(), 0);
            assert!(!missing.exists());

            fs::remove_dir_all(&base).unwrap();
        }
    }
}

/// Отчёт о безопасной замене дубликатов жёсткими ссылками.
///
/// Операция частичная: ошибка на одном дубликате не прерывает обработку
/// остальных, а попадает в `failed`/`errors`. `is_success()` истинно, только
/// если не было ни одной ошибки (включая ошибки финальной проверки).
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct HardlinkReport {
    /// Путь файла-хранителя (он никогда не заменяется).
    pub keeper: PathBuf,
    /// Сколько дубликатов реально заменено жёсткой ссылкой на keeper.
    pub converted: usize,
    /// Сколько дубликатов уже были жёсткими ссылками на keeper и пропущены.
    pub already_linked: usize,
    /// Сколько дубликатов не обработано из-за ошибки.
    pub failed: usize,
    /// Оценка физически освобождённых байт: размер учитывается только для
    /// заменённого дубликата, у которого до замены не было других ссылок.
    pub freed_bytes: u64,
    /// Тексты ошибок (с путём дубликата) для показа пользователю.
    pub errors: Vec<String>,
}

impl HardlinkReport {
    /// Истинно, если операция завершилась без единой ошибки.
    pub fn is_success(&self) -> bool {
        self.failed == 0 && self.errors.is_empty()
    }

    /// Число дубликатов, для которых вынесено какое-либо решение.
    pub fn processed(&self) -> usize {
        self.converted + self.already_linked + self.failed
    }
}

/// Безопасно заменяет `duplicates` жёсткими ссылками на `keeper`.
///
/// Для каждого дубликата проверяются: обычный файл (не каталог и не reparse-
/// точка), тот же том, файловая система NTFS, совпадение размера и полного
/// BLAKE3 с `keeper`. Затем в каталоге дубликата создаётся временная жёсткая
/// ссылка на `keeper`; перед атомарной подменой (`MoveFileExW` с
/// `MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH`) все проверки
/// повторяются, а после подмены сверяется физическая идентичность файла.
///
/// `keeper` никогда не заменяется и не копируется. При любой ошибке исходный
/// дубликат не удаляется, временная ссылка удаляется; если файл уже является
/// жёсткой ссылкой на `keeper`, он пропускается (`already_linked`) без роста
/// числа ссылок. На не-Windows возвращается явная ошибка в отчёте.
pub fn replace_duplicates_with_hardlinks(keeper: &Path, duplicates: &[PathBuf]) -> HardlinkReport {
    let mut report = HardlinkReport {
        keeper: keeper.to_path_buf(),
        ..HardlinkReport::default()
    };
    #[cfg(not(windows))]
    {
        report.failed = duplicates.len().max(1);
        report.errors.push(
            "замена дубликатов жёсткими ссылками поддерживается только в Windows".to_string(),
        );
        report
    }
    #[cfg(windows)]
    {
        replace_duplicates_with_hardlinks_windows(keeper, duplicates, &mut report);
        report
    }
}

#[cfg(windows)]
mod hardlink_support {
    use std::fs;
    use std::io;
    use std::os::windows::ffi::OsStrExt;
    use std::path::Path;

    use windows_sys::Win32::Foundation::{CloseHandle, GENERIC_READ, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, CreateHardLinkW, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
        FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, GetFinalPathNameByHandleW,
        GetVolumeInformationW, MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH, MoveFileExW,
        OPEN_EXISTING, VOLUME_NAME_GUID,
    };

    fn to_wide(path: &Path) -> Vec<u16> {
        path.as_os_str().encode_wide().chain(Some(0)).collect()
    }

    /// Создаёт жёсткую ссылку `link` на существующий файл `existing`.
    /// Никогда не перезаписывает существующий `link`.
    pub(super) fn create_hard_link(link: &Path, existing: &Path) -> io::Result<()> {
        let link_wide = to_wide(link);
        let existing_wide = to_wide(existing);
        // SAFETY: обе строки завершаются NUL; третий аргумент — допустимый NULL.
        let ok = unsafe {
            CreateHardLinkW(link_wide.as_ptr(), existing_wide.as_ptr(), std::ptr::null())
        };
        if ok == 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    }

    /// Заменяет `duplicate` заранее созданной временной ссылкой `temporary`.
    /// `MoveFileExW` не меняет атрибуты/ACL объекта keeper, в отличие от
    /// `ReplaceFileW`, а при ошибке оставляет исходный дубликат на месте.
    pub(super) fn replace_with_temp_link(temporary: &Path, duplicate: &Path) -> io::Result<()> {
        let temporary_wide = to_wide(temporary);
        let duplicate_wide = to_wide(duplicate);
        // SAFETY: строки завершаются NUL; флаги — документированные константы.
        let ok = unsafe {
            MoveFileExW(
                temporary_wide.as_ptr(),
                duplicate_wide.as_ptr(),
                MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
            )
        };
        if ok == 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    }

    /// Проверяет, что файл лежит на томе с файловой системой NTFS.
    ///
    /// Корень тома берётся из финального пути handle в форме
    /// `\\?\Volume{GUID}\...`, поэтому корректно работает и для точек
    /// монтирования, а не только для букв дисков.
    pub(super) fn is_ntfs_volume(path: &Path) -> io::Result<bool> {
        let wide_path = to_wide(path);
        // SAFETY: wide_path завершается NUL; handle закрывается ниже при
        // любом исходе работы с ним.
        unsafe {
            let handle = CreateFileW(
                wide_path.as_ptr(),
                GENERIC_READ,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                std::ptr::null(),
                OPEN_EXISTING,
                FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
                std::ptr::null_mut(),
            );
            if handle == INVALID_HANDLE_VALUE {
                return Err(io::Error::last_os_error());
            }
            let result = ntfs_volume_from_handle(handle);
            CloseHandle(handle);
            result
        }
    }

    unsafe fn ntfs_volume_from_handle(
        handle: windows_sys::Win32::Foundation::HANDLE,
    ) -> io::Result<bool> {
        let mut path_buffer = vec![0_u16; 32_768];
        // SAFETY: буфер действителен и достаточен для VOLUME_NAME_GUID.
        let length = unsafe {
            GetFinalPathNameByHandleW(
                handle,
                path_buffer.as_mut_ptr(),
                path_buffer.len() as u32,
                VOLUME_NAME_GUID,
            )
        };
        if length == 0 || length as usize >= path_buffer.len() {
            return Err(io::Error::last_os_error());
        }
        let final_path = String::from_utf16_lossy(&path_buffer[..length as usize]);
        let volume_start = final_path.find("Volume{").ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "не удалось определить корень тома файла",
            )
        })?;
        let relative_end = final_path[volume_start..].find('\\').ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "не удалось определить корень тома файла",
            )
        })?;
        let root = format!("{}\\", &final_path[..volume_start + relative_end]);
        let root_wide: Vec<u16> = root.encode_utf16().chain(Some(0)).collect();
        let mut filesystem_buffer = [0_u16; 32];
        // SAFETY: все строковые буферы действительны; NULL-аргументы
        // допустимы для необязательных выходных параметров.
        let ok = unsafe {
            GetVolumeInformationW(
                root_wide.as_ptr(),
                std::ptr::null_mut(),
                0,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                filesystem_buffer.as_mut_ptr(),
                filesystem_buffer.len() as u32,
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        let name_length = filesystem_buffer
            .iter()
            .position(|&unit| unit == 0)
            .unwrap_or(filesystem_buffer.len());
        let filesystem_name = String::from_utf16_lossy(&filesystem_buffer[..name_length]);
        Ok(filesystem_name.eq_ignore_ascii_case("NTFS"))
    }

    /// Проверяет, что `duplicate` всё ещё доступен как отдельный обычный файл
    /// после неудачной попытки подмены.
    pub(super) fn original_is_intact(
        duplicate: &Path,
        expected_identity: crate::scan::FileIdentity,
        expected_size: u64,
    ) -> bool {
        fs::symlink_metadata(duplicate)
            .map(|metadata| metadata.file_type().is_file() && metadata.len() == expected_size)
            .unwrap_or(false)
            && crate::scan::hard_link_info(duplicate)
                .map(|information| {
                    !information.is_reparse_point
                        && !information.is_directory
                        && information.identity() == expected_identity
                        && information.size == expected_size
                })
                .unwrap_or(false)
    }
}

#[cfg(windows)]
fn replace_duplicates_with_hardlinks_windows(
    keeper: &Path,
    duplicates: &[PathBuf],
    report: &mut HardlinkReport,
) {
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::SystemTime;

    use crate::hash::hash_full;
    use crate::scan::{FileIdentity, HardLinkInfo, clear_hard_link_cache, hard_link_info};

    use windows_sys::Win32::Foundation::{ERROR_ALREADY_EXISTS, ERROR_FILE_EXISTS};

    #[derive(Debug, Clone, Copy)]
    struct PairSnapshot {
        keeper: HardLinkInfo,
        duplicate: HardLinkInfo,
        already_linked: bool,
    }

    fn inspect_regular_file(path: &Path) -> Result<HardLinkInfo, String> {
        let information = hard_link_info(path)
            .map_err(|error| format!("не удалось получить сведения о ссылках: {error}"))?;
        if information.is_reparse_point {
            return Err(
                "путь является reparse-точкой (символической ссылкой или junction); переход по ней запрещён"
                    .to_string(),
            );
        }
        if information.is_directory {
            return Err("путь является каталогом, а не обычным файлом".to_string());
        }
        Ok(information)
    }

    fn modified_stamp(path: &Path) -> Result<Option<SystemTime>, String> {
        let metadata = fs::symlink_metadata(path)
            .map_err(|error| format!("не удалось перечитать метаданные: {error}"))?;
        Ok(metadata.modified().ok())
    }

    fn same_snapshot_except_links(left: &HardLinkInfo, right: &HardLinkInfo) -> bool {
        left.identity() == right.identity()
            && left.size == right.size
            && left.is_reparse_point == right.is_reparse_point
            && left.is_directory == right.is_directory
    }

    /// Полная проверка пары перед изменением: обычные файлы, один том, NTFS,
    /// одинаковые размер и полный BLAKE3, стабильность файлов во время чтения.
    fn validate_pair(keeper: &Path, duplicate: &Path) -> Result<PairSnapshot, String> {
        let keeper_before =
            inspect_regular_file(keeper).map_err(|message| format!("keeper: {message}"))?;
        let duplicate_before =
            inspect_regular_file(duplicate).map_err(|message| format!("дубликат: {message}"))?;
        if keeper_before.volume_serial != duplicate_before.volume_serial {
            return Err("keeper и дубликат находятся на разных томах".to_string());
        }
        let is_ntfs = hardlink_support::is_ntfs_volume(keeper)
            .map_err(|error| format!("не удалось определить файловую систему тома: {error}"))?;
        if !is_ntfs {
            return Err("файловая система тома не NTFS".to_string());
        }

        if keeper_before.identity() == duplicate_before.identity() {
            return Ok(PairSnapshot {
                keeper: keeper_before,
                duplicate: duplicate_before,
                already_linked: true,
            });
        }
        if keeper_before.size != duplicate_before.size {
            return Err(format!(
                "размеры не совпадают: keeper {} байт, дубликат {} байт",
                keeper_before.size, duplicate_before.size
            ));
        }

        let keeper_modified = modified_stamp(keeper)?;
        let duplicate_modified = modified_stamp(duplicate)?;
        let keeper_hash = hash_full(keeper, keeper_before.size)
            .map_err(|error| format!("не удалось вычислить полный BLAKE3 keeper: {error}"))?;
        let duplicate_hash = hash_full(duplicate, duplicate_before.size)
            .map_err(|error| format!("не удалось вычислить полный BLAKE3 дубликата: {error}"))?;
        if keeper_hash != duplicate_hash {
            return Err("содержимое не совпадает (полный BLAKE3 различается)".to_string());
        }

        let keeper_after = inspect_regular_file(keeper)
            .map_err(|message| format!("keeper после чтения: {message}"))?;
        let duplicate_after = inspect_regular_file(duplicate)
            .map_err(|message| format!("дубликат после чтения: {message}"))?;
        if !same_snapshot_except_links(&keeper_before, &keeper_after)
            || modified_stamp(keeper)? != keeper_modified
        {
            return Err("keeper изменился во время проверки".to_string());
        }
        if !same_snapshot_except_links(&duplicate_before, &duplicate_after)
            || modified_stamp(duplicate)? != duplicate_modified
        {
            return Err("дубликат изменился во время проверки".to_string());
        }
        Ok(PairSnapshot {
            keeper: keeper_after,
            duplicate: duplicate_after,
            already_linked: false,
        })
    }

    fn record_failure(report: &mut HardlinkReport, duplicate: &Path, message: String) {
        report.failed += 1;
        report
            .errors
            .push(format!("{}: {message}", duplicate.display()));
    }

    fn create_temp_hardlink(
        keeper: &Path,
        duplicate: &Path,
        expected_keeper: &HardLinkInfo,
    ) -> Result<(PathBuf, HardLinkInfo), String> {
        static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);
        let parent = duplicate
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));

        let mut last_error = None;
        for _ in 0..16 {
            let temporary = parent.join(format!(
                ".video_dupes_hardlink_{}_{}.tmp",
                std::process::id(),
                NEXT_TEMP.fetch_add(1, Ordering::Relaxed)
            ));
            match hardlink_support::create_hard_link(&temporary, keeper) {
                Ok(()) => {
                    let information = match hard_link_info(&temporary) {
                        Ok(information) => information,
                        Err(error) => {
                            let _ = fs::remove_file(&temporary);
                            return Err(format!(
                                "не удалось проверить временную жёсткую ссылку: {error}"
                            ));
                        }
                    };
                    if information.is_reparse_point
                        || information.is_directory
                        || information.identity() != expected_keeper.identity()
                    {
                        let _ = fs::remove_file(&temporary);
                        return Err("временная жёсткая ссылка не указывает на keeper".to_string());
                    }
                    return Ok((temporary, information));
                }
                Err(error) => {
                    let code = error.raw_os_error();
                    let already_exists = code == Some(ERROR_ALREADY_EXISTS as i32)
                        || code == Some(ERROR_FILE_EXISTS as i32);
                    if !already_exists {
                        return Err(format!(
                            "не удалось создать временную жёсткую ссылку в каталоге дубликата: {error}"
                        ));
                    }
                    last_error = Some(error);
                }
            }
        }
        Err(format!(
            "не удалось подобрать свободное имя временной жёсткой ссылки: {}",
            last_error
                .map(|error| error.to_string())
                .unwrap_or_else(|| "неизвестная ошибка".to_string())
        ))
    }

    for duplicate in duplicates {
        let first = match validate_pair(keeper, duplicate) {
            Ok(snapshot) => snapshot,
            Err(message) => {
                record_failure(report, duplicate, message);
                continue;
            }
        };
        if first.already_linked {
            report.already_linked += 1;
            continue;
        }

        // Временная ссылка создаётся в каталоге дубликата (значит, на том же
        // томе), но указывает на keeper. Она никогда не перезаписывает
        // существующий файл: CreateHardLinkW этого не умеет.
        let (temporary, _temporary_information) =
            match create_temp_hardlink(keeper, duplicate, &first.keeper) {
                Ok(created) => created,
                Err(message) => {
                    record_failure(report, duplicate, message);
                    continue;
                }
            };

        // Повторная полная проверка непосредственно перед подменой.
        let second = match validate_pair(keeper, duplicate) {
            Ok(snapshot) => snapshot,
            Err(message) => {
                let _ = fs::remove_file(&temporary);
                record_failure(report, duplicate, message);
                continue;
            }
        };
        let unchanged = !second.already_linked
            && same_snapshot_except_links(&first.keeper, &second.keeper)
            && same_snapshot_except_links(&first.duplicate, &second.duplicate)
            && second.keeper.links == first.keeper.links.saturating_add(1);
        if !unchanged {
            let _ = fs::remove_file(&temporary);
            record_failure(
                report,
                duplicate,
                "файлы изменились во время подготовки замены; дубликат не тронут".to_string(),
            );
            continue;
        }

        // За короткое время между проверкой и MoveFileExW дополнительно
        // убеждаемся, что оба пути всё ещё указывают на проверенные объекты.
        let keeper_now = inspect_regular_file(keeper);
        let duplicate_now = inspect_regular_file(duplicate);
        let still_same = matches!(
            (&keeper_now, &duplicate_now),
            (Ok(keeper_now), Ok(duplicate_now))
                if same_snapshot_except_links(keeper_now, &second.keeper)
                    && same_snapshot_except_links(duplicate_now, &second.duplicate)
        );
        if !still_same {
            let _ = fs::remove_file(&temporary);
            record_failure(
                report,
                duplicate,
                "файлы изменились перед подменой; дубликат не тронут".to_string(),
            );
            continue;
        }

        let expected_keeper_identity: FileIdentity = second.keeper.identity();
        let expected_duplicate_identity: FileIdentity = second.duplicate.identity();
        let expected_duplicate_size = second.duplicate.size;
        let expected_keeper_links_after = second.keeper.links;
        let freed = if second.duplicate.links == 1 {
            second.duplicate.size
        } else {
            0
        };

        if let Err(error) = hardlink_support::replace_with_temp_link(&temporary, duplicate) {
            // Исходный дубликат должен остаться на месте; временную ссылку
            // (наш единственный новый объект) убираем в любом случае.
            let _ = fs::remove_file(&temporary);
            clear_hard_link_cache();
            let intact = hardlink_support::original_is_intact(
                duplicate,
                expected_duplicate_identity,
                expected_duplicate_size,
            );
            let suffix = if intact {
                "исходный дубликат не изменён"
            } else {
                "ВНИМАНИЕ: не удалось подтвердить сохранность исходного дубликата"
            };
            record_failure(
                report,
                duplicate,
                format!("не удалось атомарно заменить файл: {error}; {suffix}"),
            );
            continue;
        }
        // После успешного переименования временного имени уже нет; вызов
        // remove_file безопасен и страхует от неожиданного остатка.
        let _ = fs::remove_file(&temporary);
        clear_hard_link_cache();
        report.converted += 1;
        report.freed_bytes = report.freed_bytes.saturating_add(freed);

        // Финальная проверка: дубликат и keeper — один и тот же физический
        // объект, а число ссылок keeper выросло ровно на одну новую ссылку
        // (временная ссылка поглощена переименованием).
        match (hard_link_info(keeper), hard_link_info(duplicate)) {
            (Ok(keeper_after), Ok(duplicate_after))
                if !keeper_after.is_reparse_point
                    && !keeper_after.is_directory
                    && !duplicate_after.is_reparse_point
                    && !duplicate_after.is_directory
                    && keeper_after.identity() == expected_keeper_identity
                    && duplicate_after.identity() == expected_keeper_identity =>
            {
                if keeper_after.links != expected_keeper_links_after {
                    record_failure(
                        report,
                        duplicate,
                        format!(
                            "замена выполнена, но число ссылок keeper неожиданно: ожидалось {}, получено {}",
                            expected_keeper_links_after, keeper_after.links
                        ),
                    );
                }
            }
            (Ok(_), Ok(_)) => {
                record_failure(
                    report,
                    duplicate,
                    "после замены физическая идентичность дубликата не совпала с keeper"
                        .to_string(),
                );
            }
            (Err(error), _) | (_, Err(error)) => {
                record_failure(
                    report,
                    duplicate,
                    format!("не удалось перепроверить file identity после замены: {error}"),
                );
            }
        }
    }
}

/// Распознаёт ошибки Windows, когда корзина не может принять файл: он слишком
/// велик, корзина заполнена или недоступна на этом диске.
fn is_recycle_bin_blocked(code: i32, description: &str) -> bool {
    const COPYENGINE_E_DISK_FULL: i32 = 0x8027_0032_u32 as i32;
    const COPYENGINE_E_DISK_FULL_CLEAN: i32 = 0x8027_0033_u32 as i32;
    const COPYENGINE_E_RECYCLE_UNKNOWN_ERROR: i32 = 0x8027_0035_u32 as i32;
    const COPYENGINE_E_RECYCLE_FORCE_NUKE: i32 = 0x8027_0036_u32 as i32;
    const COPYENGINE_E_RECYCLE_SIZE_TOO_BIG: i32 = 0x8027_0037_u32 as i32;
    const COPYENGINE_E_RECYCLE_PATH_TOO_LONG: i32 = 0x8027_0038_u32 as i32;
    const COPYENGINE_E_RECYCLE_BIN_NOT_FOUND: i32 = 0x8027_003A_u32 as i32;
    const ERROR_HANDLE_DISK_FULL: i32 = 0x8007_0027_u32 as i32;
    const ERROR_DISK_FULL: i32 = 0x8007_0070_u32 as i32;

    if [
        COPYENGINE_E_DISK_FULL,
        COPYENGINE_E_DISK_FULL_CLEAN,
        COPYENGINE_E_RECYCLE_UNKNOWN_ERROR,
        COPYENGINE_E_RECYCLE_FORCE_NUKE,
        COPYENGINE_E_RECYCLE_SIZE_TOO_BIG,
        COPYENGINE_E_RECYCLE_PATH_TOO_LONG,
        COPYENGINE_E_RECYCLE_BIN_NOT_FOUND,
        ERROR_HANDLE_DISK_FULL,
        ERROR_DISK_FULL,
    ]
    .contains(&code)
    {
        return true;
    }

    // Запасной вариант для обёрток с другим HRESULT, но тем же текстом причины.
    let description = description.to_ascii_lowercase();
    [
        "too large for the recycle bin",
        "too deep for the recycle bin",
        "destination is full",
        "recycle bin is not available",
        "recycle bin could not be found",
    ]
    .iter()
    .any(|needle| description.contains(needle))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(windows)]
    struct TempDir(PathBuf);

    #[cfg(windows)]
    impl TempDir {
        fn new(label: &str) -> Self {
            static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let path = std::env::temp_dir().join(format!(
                "video_dupes_removal_{label}_{}_{}",
                std::process::id(),
                NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            ));
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    #[cfg(windows)]
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[cfg(windows)]
    fn write_temp_file(directory: &Path, name: &str, content: &[u8]) -> PathBuf {
        let path = directory.join(name);
        fs::write(&path, content).unwrap();
        path
    }

    /// Возвращает false (и тест завершается без ошибки), если временный каталог
    /// расположен не на NTFS: такие тесты должны корректно пропускаться.
    #[cfg(windows)]
    fn require_ntfs_for_hardlink_tests(directory: &Path) -> bool {
        if matches!(hardlink_support::is_ntfs_volume(directory), Ok(true)) {
            true
        } else {
            eprintln!(
                "Пропуск теста жёстких ссылок: временный каталог не на NTFS ({})",
                directory.display()
            );
            false
        }
    }

    #[cfg(windows)]
    fn directory_names(directory: &Path) -> Vec<String> {
        fs::read_dir(directory)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect()
    }

    #[cfg(windows)]
    #[test]
    fn replace_two_duplicates_with_hardlinks_keeps_data() {
        let directory = TempDir::new("replace_two");
        if !require_ntfs_for_hardlink_tests(directory.path()) {
            return;
        }
        let content: Vec<u8> = (0..8192_u32)
            .map(|index| ((index * 37 + 11) % 251) as u8)
            .collect();
        let keeper = write_temp_file(directory.path(), "keeper.mp4", &content);
        let first = write_temp_file(directory.path(), "copy one.mp4", &content);
        let second = write_temp_file(directory.path(), "copy two.mp4", &content);
        let keeper_before = crate::scan::hard_link_info(&keeper).unwrap();
        assert_eq!(keeper_before.links, 1);
        let keeper_modified = fs::symlink_metadata(&keeper).unwrap().modified().unwrap();

        let report = replace_duplicates_with_hardlinks(&keeper, &[first.clone(), second.clone()]);
        assert!(report.is_success(), "ошибки: {:?}", report.errors);
        assert_eq!(report.converted, 2);
        assert_eq!(report.already_linked, 0);
        assert_eq!(report.failed, 0);
        assert_eq!(report.freed_bytes, 2 * content.len() as u64);

        for path in [&keeper, &first, &second] {
            assert_eq!(fs::read(path).unwrap(), content, "{}", path.display());
            let information = crate::scan::hard_link_info(path).unwrap();
            assert_eq!(information.identity(), keeper_before.identity());
            assert!(!information.is_reparse_point);
        }
        let keeper_after = crate::scan::hard_link_info(&keeper).unwrap();
        assert_eq!(
            keeper_after.links,
            keeper_before.links + 2,
            "две новые ссылки на keeper; временных ссылок не осталось"
        );
        assert_eq!(keeper_after.identity(), keeper_before.identity());
        assert_eq!(keeper_after.size, content.len() as u64);
        assert_eq!(
            fs::symlink_metadata(&keeper).unwrap().modified().unwrap(),
            keeper_modified,
            "содержимое и mtime keeper не изменились"
        );

        let mut names = directory_names(directory.path());
        names.sort();
        assert_eq!(names, ["copy one.mp4", "copy two.mp4", "keeper.mp4"]);
    }

    #[cfg(windows)]
    #[test]
    fn replace_rejects_other_content_or_size_without_changes() {
        let directory = TempDir::new("replace_reject");
        if !require_ntfs_for_hardlink_tests(directory.path()) {
            return;
        }
        let keeper = write_temp_file(directory.path(), "keeper.mp4", &vec![0xAA_u8; 4096]);
        let other_content = write_temp_file(directory.path(), "other.mp4", &vec![0xBB_u8; 4096]);
        let other_size = write_temp_file(directory.path(), "short.mp4", &[0xAA_u8; 100]);

        let keeper_before = crate::scan::hard_link_info(&keeper).unwrap();
        let other_before = crate::scan::hard_link_info(&other_content).unwrap();
        let short_before = crate::scan::hard_link_info(&other_size).unwrap();

        let disagreeing_content =
            replace_duplicates_with_hardlinks(&keeper, std::slice::from_ref(&other_content));
        assert!(!disagreeing_content.is_success());
        assert_eq!(disagreeing_content.converted, 0);
        assert_eq!(disagreeing_content.already_linked, 0);
        assert_eq!(disagreeing_content.failed, 1);
        assert!(
            disagreeing_content
                .errors
                .iter()
                .any(|error| error.contains("BLAKE3")),
            "{:?}",
            disagreeing_content.errors
        );

        let disagreeing_size =
            replace_duplicates_with_hardlinks(&keeper, std::slice::from_ref(&other_size));
        assert!(!disagreeing_size.is_success());
        assert_eq!(disagreeing_size.converted, 0);
        assert_eq!(disagreeing_size.failed, 1);
        assert!(
            disagreeing_size
                .errors
                .iter()
                .any(|error| error.contains("размеры")),
            "{:?}",
            disagreeing_size.errors
        );

        // Ни один из отвергнутых дубликатов не изменён и не потерян.
        assert_eq!(fs::read(&other_content).unwrap(), vec![0xBB_u8; 4096]);
        assert_eq!(fs::read(&other_size).unwrap(), vec![0xAA_u8; 100]);
        assert_eq!(fs::read(&keeper).unwrap(), vec![0xAA_u8; 4096]);
        assert_eq!(
            crate::scan::hard_link_info(&other_content)
                .unwrap()
                .identity(),
            other_before.identity()
        );
        assert_eq!(
            crate::scan::hard_link_info(&other_size).unwrap().identity(),
            short_before.identity()
        );
        assert_eq!(
            crate::scan::hard_link_info(&keeper).unwrap().identity(),
            keeper_before.identity()
        );
        assert_eq!(crate::scan::hard_link_info(&keeper).unwrap().links, 1);
        assert_eq!(
            directory_names(directory.path()).len(),
            3,
            "временные ссылки должны быть убраны"
        );
    }

    #[cfg(windows)]
    #[test]
    fn replace_skips_existing_hardlinks_and_never_touches_keeper() {
        let directory = TempDir::new("replace_skip");
        if !require_ntfs_for_hardlink_tests(directory.path()) {
            return;
        }
        let content = vec![0x5A_u8; 2048];
        let keeper = write_temp_file(directory.path(), "keeper.mp4", &content);
        let linked = directory.path().join("already-linked.mp4");
        fs::hard_link(&keeper, &linked).unwrap();
        let before = crate::scan::hard_link_info(&keeper).unwrap();
        assert_eq!(before.links, 2);

        let report = replace_duplicates_with_hardlinks(&keeper, &[linked.clone(), keeper.clone()]);
        assert!(report.is_success(), "ошибки: {:?}", report.errors);
        assert_eq!(report.converted, 0);
        assert_eq!(report.already_linked, 2);
        assert_eq!(report.failed, 0);
        assert_eq!(report.freed_bytes, 0);
        assert_eq!(crate::scan::hard_link_info(&keeper).unwrap().links, 2);
        assert_eq!(
            crate::scan::hard_link_info(&keeper).unwrap().identity(),
            before.identity()
        );
        assert_eq!(fs::read(&keeper).unwrap(), content);
        assert_eq!(fs::read(&linked).unwrap(), content);
        assert_eq!(directory_names(directory.path()).len(), 2);
    }

    #[cfg(windows)]
    #[test]
    fn replace_rejects_reparse_point_duplicate_when_symlink_can_be_created() {
        let directory = TempDir::new("replace_reparse");
        if !require_ntfs_for_hardlink_tests(directory.path()) {
            return;
        }
        let content = vec![0x33_u8; 1024];
        let keeper = write_temp_file(directory.path(), "keeper.mp4", &content);
        let link = directory.path().join("link.mp4");
        if std::os::windows::fs::symlink_file(&keeper, &link).is_err() {
            eprintln!("Пропуск: нет прав на создание символической ссылки");
            return;
        }
        let before = crate::scan::hard_link_info(&keeper).unwrap();
        let report = replace_duplicates_with_hardlinks(&keeper, std::slice::from_ref(&link));
        assert!(!report.is_success());
        assert_eq!(report.converted, 0);
        assert_eq!(report.already_linked, 0);
        assert_eq!(report.failed, 1);
        assert!(
            report.errors.iter().any(|error| error.contains("reparse")),
            "{:?}",
            report.errors
        );
        assert!(
            fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(fs::read(&link).unwrap(), content);
        assert_eq!(fs::read(&keeper).unwrap(), content);
        assert_eq!(
            crate::scan::hard_link_info(&keeper).unwrap().links,
            before.links
        );
        assert_eq!(
            crate::scan::hard_link_info(&keeper).unwrap().identity(),
            before.identity()
        );
    }

    #[cfg(not(windows))]
    #[test]
    fn replace_hardlinks_reports_explicit_error_on_non_windows() {
        let report = replace_duplicates_with_hardlinks(
            Path::new("keeper.mp4"),
            &[PathBuf::from("duplicate.mp4")],
        );
        assert!(!report.is_success());
        assert!(
            report
                .errors
                .iter()
                .any(|error| error.contains("только в Windows"))
        );
    }

    #[test]
    fn stats_distinguish_trash_and_permanent_deletion() {
        let mut stats = DeleteStats::default();
        stats.record(RemovalOutcome::Trashed { bytes: 100 });
        stats.record(RemovalOutcome::PermanentlyDeleted { bytes: 40 });
        stats.record(RemovalOutcome::Simulated {
            bytes: 7,
            permanent: false,
        });
        stats.record(RemovalOutcome::Simulated {
            bytes: 9,
            permanent: true,
        });
        stats.record_failure();
        stats.record_skipped_group();

        assert_eq!(stats.deleted_files, 2);
        assert_eq!(stats.trashed_files, 1);
        assert_eq!(stats.permanently_deleted_files, 1);
        assert_eq!(stats.trashed_bytes, 100);
        assert_eq!(stats.freed_bytes, 40);
        assert_eq!(stats.simulated_files, 2);
        assert_eq!(stats.simulated_trashed_bytes, 7);
        assert_eq!(stats.simulated_freed_bytes, 9);
        assert_eq!(stats.failed_deletions, 1);
        assert_eq!(stats.skipped_groups, 1);
    }

    #[test]
    fn recycle_bin_capacity_errors_are_recognized() {
        assert!(is_recycle_bin_blocked(
            0x8027_0037_u32 as i32,
            "windows error: the item is too large for the Recycle Bin"
        ));
        assert!(is_recycle_bin_blocked(
            0x8027_0032_u32 as i32,
            "windows error: the destination is full"
        ));
        assert!(!is_recycle_bin_blocked(
            0x8007_0005_u32 as i32,
            "windows error: access denied"
        ));
    }
}
