//! Проверка обновлений в GitHub Releases и безопасная самозамена `.exe`.
//!
//! Модуль намеренно не использует HTTP-крейты: для сети вызываются только
//! встроенные в Windows `curl.exe` и `powershell.exe`. JSON разбирается уже
//! имеющейся зависимостью `serde_json`.

use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use serde_json::Value;

const RELEASES_API_URL: &str =
    "https://api.github.com/repos/Pittbur18/VOID_CLEANER/releases/latest";
const REPOSITORY_URL: &str = "https://github.com/Pittbur18/VOID_CLEANER";
const UPDATE_DIR_NAME: &str = "void_cleaner_update";
const UPDATE_SCRIPT_NAME: &str = "apply_update.cmd";
const GITHUB_RATE_LIMIT: &str =
    "GitHub временно ограничил частоту запросов. Повторите попытку через несколько минут.";
const GITHUB_TLS_ERROR: &str = "Не удалось установить защищённое соединение с GitHub. Проверьте интернет, системное время, системные сертификаты или прокси и повторите попытку.";
const SHA256_MISMATCH_ERROR: &str = "Ошибка проверки целостности SHA-256: файл повреждён или не совпадает с контрольной суммой релиза";

/// Скрипт-помощник. Пути передаются через переменные окружения, поэтому сам
/// `.cmd` остаётся ASCII и не зависит от кодовой страницы консоли.
const APPLY_UPDATE_SCRIPT: &str = r#"@echo off
setlocal
chcp 65001 >nul
ping -n 2 127.0.0.1 >nul
set "SOURCE=%VOID_UPDATE_SOURCE%"
set "TARGET=%VOID_UPDATE_TARGET%"
if not defined SOURCE exit /b 1
if not defined TARGET exit /b 1
set /a TRIES=0
set "COPY_OK=0"
:retry
copy /Y "%SOURCE%" "%TARGET%" >nul 2>&1
if not errorlevel 1 set "COPY_OK=1"
if "%COPY_OK%"=="1" goto launch
set /a TRIES+=1
if %TRIES% GEQ 20 goto launch
ping -n 2 127.0.0.1 >nul
goto retry
:launch
set "VOID_UPDATE_SOURCE="
set "VOID_UPDATE_TARGET="
start "" "%TARGET%"
if "%COPY_OK%"=="1" del /F /Q "%SOURCE%" >nul 2>&1
(goto) 2>nul & del "%~f0" >nul 2>&1
"#;

/// Информация о доступном релизе.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdateInfo {
    /// Версия без ведущей `v`, например `1.2.0`.
    pub latest_version: String,
    pub release_name: String,
    pub notes: String,
    pub download_url: String,
    pub asset_name: String,
    pub html_url: String,
    /// Размер ассета в байтах; `0`, если GitHub его не сообщил.
    pub size: u64,
    /// URL приложенного к релизу текстового файла контрольной суммы
    /// (`*.sha256`, `sha256sums.txt`), если он опубликован.
    pub checksum_url: Option<String>,
    /// Запасной SHA-256 из тела релиза (64 hex-символа), если отдельный файл
    /// контрольной суммы не приложен.
    pub checksum_sha256: Option<String>,
}

/// Результат фоновой проверки.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpdateCheckResult {
    UpdateAvailable(UpdateInfo),
    UpToDate { current_version: String },
    Error(String),
}

/// Прогресс скачивания для UI.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DownloadProgress {
    pub downloaded: u64,
    pub total: Option<u64>,
}

/// Результат обязательной проверки SHA-256 скачанного обновления.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Sha256Status {
    /// Локально вычисленный SHA-256 совпал с суммой из релиза.
    Verified { digest: String },
    /// В релизе не опубликовано ни файла `.sha256`, ни хэша в описании;
    /// установка остаётся возможной только по явному решению пользователя.
    NotPublished,
}

/// Скачанный и проверенный `.exe`, готовый к замене после подтверждения.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DownloadedUpdate {
    pub version: String,
    pub exe_path: PathBuf,
    pub asset_name: String,
    pub sha256: Sha256Status,
}

/// Версия текущего исполняемого файла из `Cargo.toml`.
pub fn current_version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}

/// Запускает проверку последнего релиза в фоне. Результат приходит в `on_result`
/// уже из фонового потока; GUI отправляет его в свой канал сообщений.
pub fn check_for_updates_async<F>(on_result: F)
where
    F: FnOnce(UpdateCheckResult) + Send + 'static,
{
    std::thread::spawn(move || {
        on_result(check_for_updates());
    });
}

/// Синхронная часть проверки (удобна для тестов без сети через внутренние
/// функции разбора ответа).
fn check_for_updates() -> UpdateCheckResult {
    let output = match hidden_command("curl.exe")
        .args([
            "-sSL",
            "-H",
            "User-Agent: VOID_CLEANER",
            "-H",
            "Accept: application/vnd.github+json",
            "--max-time",
            "10",
            RELEASES_API_URL,
        ])
        .stdin(Stdio::null())
        .output()
    {
        Ok(output) => output,
        Err(error) => {
            return UpdateCheckResult::Error(format!(
                "Не удалось запустить встроенный curl.exe для проверки обновлений: {error}"
            ));
        }
    };
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    if !output.status.success() {
        return UpdateCheckResult::Error(process_failure(&stderr, &stdout, "проверку обновлений"));
    }
    parse_latest_release(current_version(), &stdout)
}

/// Скачивает ассет в `%TEMP%\void_cleaner_update`, при необходимости
/// распаковывает `.zip` и сообщает о готовности `.exe`.
///
/// Сам процесс не заменяется: для этого UI после подтверждения пользователя
/// вызывает [`apply_downloaded_update`].
pub fn download_and_apply_update_async<P, F>(info: UpdateInfo, on_progress: P, on_done: F)
where
    P: Fn(DownloadProgress) + Send + 'static,
    F: FnOnce(Result<DownloadedUpdate, String>) + Send + 'static,
{
    std::thread::spawn(move || {
        on_done(download_update(&info, &on_progress));
    });
}

/// Пишет `apply_update.cmd` и запускает его скрыто. Скрипт ждёт выхода
/// текущего процесса, заменяет только `.exe` и перезапускает приложение.
/// `config.json`, кэш и `void_cleaner_data` не затрагиваются.
pub fn apply_downloaded_update(downloaded: &DownloadedUpdate) -> Result<(), String> {
    let update_dir = update_dir();
    let canonical_dir = fs::canonicalize(&update_dir)
        .map_err(|error| format!("Не найдена временная папка обновления: {error}"))?;
    let exe = fs::canonicalize(&downloaded.exe_path)
        .map_err(|error| format!("Скачанный файл обновления недоступен: {error}"))?;
    if !exe.starts_with(&canonical_dir) {
        return Err("Скачанный файл находится вне папки обновления.".to_string());
    }
    if !exe.is_file() {
        return Err("Скачанный файл обновления не является файлом.".to_string());
    }
    if !exe
        .extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| extension.eq_ignore_ascii_case("exe"))
    {
        return Err("Для самозамены требуется файл .exe.".to_string());
    }
    // Повторная проверка прямо перед заменой закрывает окно между скачиванием
    // и установкой: подменённый в %TEMP% файл не будет запущен.
    if downloaded.asset_name.to_ascii_lowercase().ends_with(".exe") {
        if let Sha256Status::Verified { digest } = &downloaded.sha256 {
            match certutil_sha256(&exe) {
                Ok(actual) if actual.eq_ignore_ascii_case(digest) => {}
                Ok(_) => {
                    let _ = fs::remove_file(&exe);
                    return Err(SHA256_MISMATCH_ERROR.to_string());
                }
                Err(error) => return Err(error),
            }
        }
    }
    let current_exe = std::env::current_exe()
        .map_err(|error| format!("Не удалось определить путь текущего .exe: {error}"))?;
    let canonical_current = fs::canonicalize(&current_exe).unwrap_or_else(|_| current_exe.clone());
    if exe == canonical_current {
        return Err("Скачанный файл совпадает с текущим .exe.".to_string());
    }

    let script_path = update_dir.join(UPDATE_SCRIPT_NAME);
    let script = APPLY_UPDATE_SCRIPT.replace('\n', "\r\n");
    fs::write(&script_path, script.as_bytes())
        .map_err(|error| format!("Не удалось создать скрипт обновления: {error}"))?;

    let mut command = hidden_command("cmd.exe");
    command
        .args(["/D", "/Q", "/C"])
        .arg(&script_path)
        // В скрипт передаём обычные абсолютные пути без префикса `\\?\`,
        // который добавляет `canonicalize`: `cmd.exe` и `start` работают с
        // ним нестабильно.
        .env("VOID_UPDATE_SOURCE", &downloaded.exe_path)
        .env("VOID_UPDATE_TARGET", &current_exe)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    match command.spawn() {
        Ok(_) => Ok(()),
        Err(error) => {
            let _ = fs::remove_file(&script_path);
            Err(format!("Не удалось запустить скрипт обновления: {error}"))
        }
    }
}

fn update_dir() -> PathBuf {
    std::env::temp_dir().join(UPDATE_DIR_NAME)
}

fn normalize_version(value: &str) -> String {
    value.trim().trim_start_matches(['v', 'V']).to_string()
}

fn parse_version(value: &str) -> Option<(u64, u64, u64)> {
    let trimmed = value.trim().trim_start_matches(['v', 'V']);
    let core = trimmed.split(['-', '+']).next()?;
    let mut parts = core.split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next().unwrap_or("0").parse().ok()?;
    let patch = parts.next().unwrap_or("0").parse().ok()?;
    Some((major, minor, patch))
}

fn parse_latest_release(current_version: &str, body: &str) -> UpdateCheckResult {
    let json: Value = match serde_json::from_str(body) {
        Ok(json) => json,
        Err(error) => {
            return UpdateCheckResult::Error(format!(
                "Некорректный ответ GitHub API при проверке обновлений: {error}"
            ));
        }
    };
    if let Some(message) = json.get("message").and_then(Value::as_str) {
        return UpdateCheckResult::Error(github_message(message));
    }
    let Some(tag) = json
        .get("tag_name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|tag| !tag.is_empty())
    else {
        return UpdateCheckResult::Error("GitHub API не вернул тег последнего релиза.".to_string());
    };
    let Some(latest) = parse_version(tag) else {
        return UpdateCheckResult::Error(format!(
            "GitHub вернул нераспознанную версию релиза: {tag}"
        ));
    };
    let Some(current) = parse_version(current_version) else {
        return UpdateCheckResult::Error(format!(
            "Не удалось разобрать установленную версию: {current_version}"
        ));
    };
    if latest <= current {
        return UpdateCheckResult::UpToDate {
            current_version: normalize_version(current_version),
        };
    }

    let html_url = json
        .get("html_url")
        .and_then(Value::as_str)
        .filter(|url| !url.trim().is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| format!("{REPOSITORY_URL}/releases/tag/{tag}"));
    let Some(asset) = select_asset(json.get("assets")) else {
        return UpdateCheckResult::Error(format!(
            "В релизе v{} не найден .exe или .zip для автоматической установки. Откройте страницу релиза: {html_url}",
            normalize_version(tag)
        ));
    };
    let body_text = json.get("body").and_then(Value::as_str).unwrap_or_default();
    let notes = body_text.trim().to_string();
    let release_name = json
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim()
        .to_string();
    let checksum_url = find_checksum_asset_url(json.get("assets"), &asset.name);
    let checksum_sha256 = find_sha256_in_text(body_text);

    UpdateCheckResult::UpdateAvailable(UpdateInfo {
        latest_version: normalize_version(tag),
        release_name,
        notes,
        download_url: asset.url,
        asset_name: asset.name,
        html_url,
        size: asset.size,
        checksum_url,
        checksum_sha256,
    })
}

struct ReleaseAsset {
    name: String,
    url: String,
    size: u64,
}

fn select_asset(assets: Option<&Value>) -> Option<ReleaseAsset> {
    let assets = assets?.as_array()?;
    let mut preferred_exe = None;
    let mut first_exe = None;
    let mut preferred_zip = None;
    let mut first_zip = None;
    for asset in assets {
        let Some(name) = asset
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|name| !name.is_empty())
        else {
            continue;
        };
        let Some(url) = asset
            .get("browser_download_url")
            .and_then(Value::as_str)
            .filter(|url| is_allowed_download_url(url))
        else {
            continue;
        };
        let lower = name.to_ascii_lowercase();
        let is_exe = lower.ends_with(".exe");
        let is_zip = lower.ends_with(".zip");
        if !is_exe && !is_zip {
            continue;
        }
        let preferred = lower.contains("void_cleaner");
        let target = match (is_exe, preferred) {
            (true, true) => &mut preferred_exe,
            (true, false) => &mut first_exe,
            (false, true) => &mut preferred_zip,
            (false, false) => &mut first_zip,
        };
        if target.is_none() {
            *target = Some(ReleaseAsset {
                name: name.to_string(),
                url: url.to_string(),
                size: asset.get("size").and_then(Value::as_u64).unwrap_or(0),
            });
        }
    }
    preferred_exe.or(first_exe).or(preferred_zip).or(first_zip)
}

fn is_allowed_download_url(url: &str) -> bool {
    let Some(rest) = url.strip_prefix("https://") else {
        return false;
    };
    let host = rest
        .split('/')
        .next()
        .unwrap_or_default()
        .rsplit('@')
        .next()
        .unwrap_or_default()
        .split(':')
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();
    host == "github.com" || host.ends_with(".githubusercontent.com")
}

/// Ищет в ассетах релиза текстовый файл контрольной суммы. Предпочтение
/// отдаётся файлу, имя которого содержит имя выбранного `.exe`/`.zip`.
fn find_checksum_asset_url(assets: Option<&Value>, target_name: &str) -> Option<String> {
    let assets = assets?.as_array()?;
    let target = target_name.to_ascii_lowercase();
    let mut fallback = None;
    for asset in assets {
        let Some(name) = asset
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|name| !name.is_empty())
        else {
            continue;
        };
        let Some(url) = asset
            .get("browser_download_url")
            .and_then(Value::as_str)
            .filter(|url| is_allowed_download_url(url))
        else {
            continue;
        };
        let lower = name.to_ascii_lowercase();
        let is_checksum = lower.ends_with(".sha256") || lower.ends_with("sha256sums.txt");
        if !is_checksum {
            continue;
        }
        if lower.contains(&target) {
            return Some(url.to_string());
        }
        if fallback.is_none() {
            fallback = Some(url.to_string());
        }
    }
    fallback
}

/// Ищет 64-символьный SHA-256 в описании релиза. Сначала смотрит строки с
/// подписью `SHA-256`/`SHA256`, затем — любой одиночный 64-hex токен.
fn find_sha256_in_text(text: &str) -> Option<String> {
    for line in text.lines() {
        let lower = line.to_ascii_lowercase();
        if lower.contains("sha-256") || lower.contains("sha256") {
            if let Some(hash) = find_standalone_sha256(line) {
                return Some(hash);
            }
        }
    }
    find_standalone_sha256(text)
}

/// Возвращает первый одиночный 64-символьный hex-токен. Более длинные
/// hex-последовательности (ключи, подписи) не принимаются.
fn find_standalone_sha256(text: &str) -> Option<String> {
    let mut run_start = None;
    for (index, byte) in text.bytes().enumerate() {
        if byte.is_ascii_hexdigit() {
            if run_start.is_none() {
                run_start = Some(index);
            }
        } else if let Some(start) = run_start.take() {
            if index - start == 64 {
                return Some(text[start..index].to_ascii_lowercase());
            }
        }
    }
    if let Some(start) = run_start {
        if text.len() - start == 64 {
            return Some(text[start..].to_ascii_lowercase());
        }
    }
    None
}

/// Разбирает текст файла контрольной суммы. Для `sha256sums.txt` выбирает
/// строку с именем скачанного ассета, для одиночного `.sha256` — первый хэш.
fn parse_checksum_text(text: &str, asset_name: &str) -> Option<String> {
    let target = asset_name.to_ascii_lowercase();
    let mut fallback = None;
    for line in text.lines() {
        let Some(hash) = find_standalone_sha256(line) else {
            continue;
        };
        if line.to_ascii_lowercase().contains(&target) {
            return Some(hash);
        }
        if fallback.is_none() {
            fallback = Some(hash);
        }
    }
    fallback.or_else(|| find_standalone_sha256(text))
}

fn fetch_checksum_text(url: &str) -> Result<String, String> {
    let output = hidden_command("curl.exe")
        .args([
            "-sSL",
            "-H",
            "User-Agent: VOID_CLEANER",
            "--max-time",
            "30",
            url,
        ])
        .stdin(Stdio::null())
        .output()
        .map_err(|error| {
            format!(
                "Не удалось запустить встроенный curl.exe для загрузки контрольной суммы SHA-256: {error}"
            )
        })?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    if !output.status.success() {
        return Err(process_failure(
            &stderr,
            &stdout,
            "загрузку контрольной суммы SHA-256",
        ));
    }
    Ok(stdout.into_owned())
}

/// Возвращает ожидаемый SHA-256 релиза: из приложенного файла контрольной
/// суммы, а при его отсутствии — из тела релиза.
fn expected_sha256_for_update(info: &UpdateInfo) -> Result<Option<String>, String> {
    if let Some(url) = &info.checksum_url {
        let text = fetch_checksum_text(url)?;
        if let Some(hash) = parse_checksum_text(&text, &info.asset_name) {
            return Ok(Some(hash));
        }
        if let Some(hash) = &info.checksum_sha256 {
            return Ok(Some(hash.clone()));
        }
        return Err(
            "В приложенном файле контрольной суммы SHA-256 не найден корректный хэш.".to_string(),
        );
    }
    Ok(info.checksum_sha256.clone())
}

/// Вычисляет SHA-256 файла встроенным `certutil.exe` без окна консоли.
fn certutil_sha256(path: &Path) -> Result<String, String> {
    let output = hidden_command("certutil.exe")
        .args(["-hashfile"])
        .arg(path)
        .arg("SHA256")
        .stdin(Stdio::null())
        .output()
        .map_err(|error| {
            format!("Не удалось запустить certutil.exe для проверки SHA-256: {error}")
        })?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    if !output.status.success() {
        return Err(process_failure(&stderr, &stdout, "проверку SHA-256"));
    }
    find_standalone_sha256(&stdout)
        .ok_or_else(|| "certutil.exe не вернул SHA-256 скачанного файла.".to_string())
}

fn download_update<P: Fn(DownloadProgress)>(
    info: &UpdateInfo,
    on_progress: &P,
) -> Result<DownloadedUpdate, String> {
    let dir = update_dir();
    fs::create_dir_all(&dir)
        .map_err(|error| format!("Не удалось создать временную папку обновления: {error}"))?;
    let archive = info.asset_name.to_ascii_lowercase().ends_with(".zip");
    let file_name = safe_asset_file_name(&info.asset_name)?;
    let destination = dir.join(&file_name);
    let _ = fs::remove_file(&destination);

    let log_path = dir.join("curl-download.log");
    let log = File::create(&log_path)
        .map_err(|error| format!("Не удалось подготовить журнал загрузки: {error}"))?;
    let mut command = hidden_command("curl.exe");
    command
        .args(["-fL", "--max-time", "120", "-o"])
        .arg(&destination)
        .arg(&info.download_url)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::from(log));
    let mut child = command.spawn().map_err(|error| {
        let _ = fs::remove_file(&log_path);
        format!("Не удалось запустить встроенный curl.exe для загрузки обновления: {error}")
    })?;

    let total = (info.size > 0).then_some(info.size);
    let mut last_reported = 0_u64;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                let downloaded = fs::metadata(&destination)
                    .map(|metadata| metadata.len())
                    .unwrap_or(0);
                if downloaded != last_reported {
                    last_reported = downloaded;
                    on_progress(DownloadProgress { downloaded, total });
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            Err(error) => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = fs::remove_file(&destination);
                let _ = fs::remove_file(&log_path);
                return Err(format!("Не удалось дождаться загрузки обновления: {error}"));
            }
        }
    };
    let log_text = fs::read_to_string(&log_path).unwrap_or_default();
    let _ = fs::remove_file(&log_path);
    if !status.success() {
        let _ = fs::remove_file(&destination);
        return Err(process_failure(
            &curl_error_detail(&log_text),
            "",
            "загрузку обновления",
        ));
    }
    let downloaded = fs::metadata(&destination)
        .map(|metadata| metadata.len())
        .unwrap_or(0);
    if downloaded == 0 {
        let _ = fs::remove_file(&destination);
        return Err("GitHub вернул пустой файл обновления.".to_string());
    }
    on_progress(DownloadProgress { downloaded, total });

    // Обязательная проверка целостности скачанного ассета до распаковки и до
    // любого запуска. Для `.exe` это сам VOID_CLEANER.exe, для `.zip` — архив,
    // который затем распаковывается.
    let expected = match expected_sha256_for_update(info) {
        Ok(expected) => expected,
        Err(error) => {
            let _ = fs::remove_file(&destination);
            return Err(error);
        }
    };
    let sha256 = match expected {
        Some(expected) => {
            let actual = match certutil_sha256(&destination) {
                Ok(actual) => actual,
                Err(error) => {
                    let _ = fs::remove_file(&destination);
                    return Err(error);
                }
            };
            if !actual.eq_ignore_ascii_case(&expected) {
                let _ = fs::remove_file(&destination);
                return Err(SHA256_MISMATCH_ERROR.to_string());
            }
            Sha256Status::Verified { digest: actual }
        }
        None => Sha256Status::NotPublished,
    };

    let exe_path = if archive {
        let extract_dir = dir.join("extracted");
        extract_archive(&destination, &extract_dir)?;
        let exe = find_update_exe(&extract_dir)
            .ok_or_else(|| "В скачанном архиве обновления не найден .exe.".to_string())?;
        let _ = fs::remove_file(&destination);
        exe
    } else {
        destination
    };
    Ok(DownloadedUpdate {
        version: info.latest_version.clone(),
        exe_path,
        asset_name: info.asset_name.clone(),
        sha256,
    })
}

fn safe_asset_file_name(name: &str) -> Result<String, String> {
    let file_name = Path::new(name)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_default();
    let sanitized: String = file_name
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() || matches!(character, '.' | '-' | '_' | ' ') {
                character
            } else {
                '_'
            }
        })
        .collect();
    let lower = sanitized.to_ascii_lowercase();
    if sanitized.is_empty() || !(lower.ends_with(".exe") || lower.ends_with(".zip")) {
        return Err(format!("Недопустимое имя файла обновления: {name}"));
    }
    Ok(sanitized)
}

fn extract_archive(archive: &Path, destination: &Path) -> Result<(), String> {
    if destination.exists() {
        fs::remove_dir_all(destination)
            .map_err(|error| format!("Не удалось очистить папку распаковки: {error}"))?;
    }
    fs::create_dir_all(destination)
        .map_err(|error| format!("Не удалось создать папку распаковки: {error}"))?;
    let script = format!(
        "Expand-Archive -LiteralPath {} -DestinationPath {} -Force",
        powershell_literal(archive),
        powershell_literal(destination)
    );
    let output = hidden_command("powershell.exe")
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-ExecutionPolicy",
            "Bypass",
            "-Command",
            &script,
        ])
        .stdin(Stdio::null())
        .output()
        .map_err(|error| {
            format!("Не удалось запустить распаковку обновления через PowerShell: {error}")
        })?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stdout = String::from_utf8_lossy(&output.stdout);
        let detail = if stderr.trim().is_empty() {
            stdout.trim()
        } else {
            stderr.trim()
        };
        let detail = detail.lines().last().unwrap_or_default().trim();
        return Err(if detail.is_empty() {
            "Не удалось распаковать архив обновления.".to_string()
        } else {
            format!("Не удалось распаковать архив обновления: {detail}")
        });
    }
    Ok(())
}

fn powershell_literal(path: &Path) -> String {
    format!("'{}'", path.display().to_string().replace('\'', "''"))
}

fn find_update_exe(root: &Path) -> Option<PathBuf> {
    let mut fallback = None;
    let mut stack = vec![(root.to_path_buf(), 0_u8)];
    while let Some((directory, depth)) = stack.pop() {
        let Ok(entries) = fs::read_dir(&directory) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            if kind.is_dir() {
                if depth < 4 {
                    stack.push((path, depth + 1));
                }
            } else if kind.is_file()
                && path
                    .extension()
                    .and_then(|extension| extension.to_str())
                    .is_some_and(|extension| extension.eq_ignore_ascii_case("exe"))
            {
                let name = path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .unwrap_or_default();
                if name.eq_ignore_ascii_case("VOID_CLEANER.exe") {
                    return Some(path);
                }
                if fallback.is_none() {
                    fallback = Some(path);
                }
            }
        }
    }
    fallback
}

fn github_message(message: &str) -> String {
    if message.to_ascii_lowercase().contains("rate limit") {
        GITHUB_RATE_LIMIT.to_string()
    } else if message.eq_ignore_ascii_case("not found") {
        "Последний релиз Pittbur18/VOID_CLEANER не найден: репозиторий или релизы недоступны."
            .to_string()
    } else {
        format!("GitHub API сообщает: {}", shorten(message, 180))
    }
}

fn process_failure(stderr: &str, stdout: &str, action: &str) -> String {
    let combined = format!("{stdout}\n{stderr}").to_ascii_lowercase();
    if combined.contains("rate limit") {
        return GITHUB_RATE_LIMIT.to_string();
    }
    if combined.contains("could not resolve")
        || combined.contains("failed to connect")
        || combined.contains("couldn't connect")
        || combined.contains("timed out")
        || combined.contains("timeout")
    {
        return format!(
            "Нет подключения к GitHub: не удалось выполнить {action}. Проверьте интернет и повторите попытку."
        );
    }
    if combined.contains("schannel") || combined.contains("ssl") || combined.contains("certificate")
    {
        return GITHUB_TLS_ERROR.to_string();
    }
    let detail = if stderr.trim().is_empty() {
        stdout
    } else {
        stderr
    };
    let detail = detail
        .lines()
        .rev()
        .find(|line| !line.trim().is_empty())
        .map(str::trim)
        .unwrap_or_default();
    if detail.is_empty() {
        format!("Не удалось выполнить {action}: GitHub недоступен.")
    } else {
        format!("Не удалось выполнить {action}: {}", shorten(detail, 240))
    }
}

fn curl_error_detail(log: &str) -> String {
    log.lines()
        .rev()
        .find_map(|line| {
            line.find("curl:")
                .map(|index| line[index..].trim().to_string())
        })
        .unwrap_or_default()
}

fn shorten(text: &str, max_chars: usize) -> String {
    let mut characters = text.chars();
    let shortened: String = characters.by_ref().take(max_chars).collect();
    if characters.next().is_some() {
        format!("{shortened}…")
    } else {
        shortened
    }
}

fn hidden_command(program: &str) -> Command {
    let mut command = Command::new(program);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    command
}

#[cfg(test)]
mod tests {
    use super::*;

    fn release(assets: &str) -> String {
        format!(
            r#"{{
                "tag_name": "v1.2.0",
                "name": "VOID_CLEANER 1.2.0",
                "body": "Исправлены ошибки.",
                "html_url": "https://github.com/Pittbur18/VOID_CLEANER/releases/tag/v1.2.0",
                "assets": {assets}
            }}"#
        )
    }

    #[test]
    fn version_parser_compares_three_numeric_parts() {
        assert_eq!(parse_version("v1.2.0"), Some((1, 2, 0)));
        assert_eq!(parse_version("1.10.3-beta"), Some((1, 10, 3)));
        assert_eq!(normalize_version(" v1.2.0 "), "1.2.0");
        assert!(parse_version("v1.2.0") > parse_version("v1.1.9"));
        assert!(parse_version("v1.2.0") <= parse_version("v1.2.0"));
    }

    #[test]
    fn release_json_prefers_named_exe_asset() {
        let body = release(
            r#"[
                {"name": "VOID_CLEANER-v1.2.0.zip", "browser_download_url": "https://github.com/Pittbur18/VOID_CLEANER/releases/download/v1.2.0/VOID_CLEANER-v1.2.0.zip", "size": 10},
                {"name": "VOID_CLEANER.exe", "browser_download_url": "https://github.com/Pittbur18/VOID_CLEANER/releases/download/v1.2.0/VOID_CLEANER.exe", "size": 2048}
            ]"#,
        );
        match parse_latest_release("1.0.4", &body) {
            UpdateCheckResult::UpdateAvailable(info) => {
                assert_eq!(info.latest_version, "1.2.0");
                assert_eq!(info.asset_name, "VOID_CLEANER.exe");
                assert_eq!(
                    info.download_url,
                    "https://github.com/Pittbur18/VOID_CLEANER/releases/download/v1.2.0/VOID_CLEANER.exe"
                );
                assert_eq!(info.size, 2048);
                assert_eq!(info.notes, "Исправлены ошибки.");
            }
            other => panic!("ожидалось обновление, получено: {other:?}"),
        }
    }

    #[test]
    fn release_json_falls_back_to_zip_and_reports_current_version() {
        let body = release(
            r#"[{"name": "release.zip", "browser_download_url": "https://github.com/Pittbur18/VOID_CLEANER/releases/download/v1.2.0/release.zip", "size": 100}]"#,
        );
        match parse_latest_release("1.0.4", &body) {
            UpdateCheckResult::UpdateAvailable(info) => {
                assert_eq!(info.asset_name, "release.zip");
            }
            other => panic!("ожидалось обновление из zip, получено: {other:?}"),
        }
        assert_eq!(
            parse_latest_release("1.2.0", &body),
            UpdateCheckResult::UpToDate {
                current_version: "1.2.0".to_string()
            }
        );
    }

    #[test]
    fn rate_limit_and_network_errors_are_human_readable() {
        let limited = r#"{"message":"API rate limit exceeded for 127.0.0.1"}"#;
        match parse_latest_release("1.0.4", limited) {
            UpdateCheckResult::Error(message) => assert!(message.contains("ограничил частоту")),
            other => panic!("ожидалась ошибка лимита, получено: {other:?}"),
        }
        let offline = process_failure(
            "curl: (6) Could not resolve host: api.github.com",
            "",
            "проверку обновлений",
        );
        assert!(offline.contains("Нет подключения к GitHub"));
        let tls = process_failure(
            "curl: (35) schannel: AcquireCredentialsHandle failed",
            "",
            "проверку обновлений",
        );
        assert!(tls.contains("защищённое соединение с GitHub"));
    }

    #[test]
    fn apply_script_waits_copies_relaunches_and_cleans_up() {
        assert!(APPLY_UPDATE_SCRIPT.contains("ping -n 2 127.0.0.1 >nul"));
        assert!(APPLY_UPDATE_SCRIPT.contains("copy /Y \"%SOURCE%\" \"%TARGET%\""));
        assert!(APPLY_UPDATE_SCRIPT.contains("start \"\" \"%TARGET%\""));
        assert!(APPLY_UPDATE_SCRIPT.contains("del /F /Q \"%SOURCE%\""));
        assert!(APPLY_UPDATE_SCRIPT.contains("del \"%~f0\""));
        assert!(!APPLY_UPDATE_SCRIPT.contains("config.json"));
        assert!(!APPLY_UPDATE_SCRIPT.contains("void_cleaner_data"));
    }

    #[test]
    fn companion_sha256_asset_is_extracted_and_preferred() {
        let digest = "a".repeat(64);
        let payload = serde_json::json!({
            "tag_name": "v1.2.0",
            "name": "VOID_CLEANER 1.2.0",
            "html_url": "https://github.com/Pittbur18/VOID_CLEANER/releases/tag/v1.2.0",
            "body": format!("SHA-256: {digest}"),
            "assets": [
                {
                    "name": "VOID_CLEANER.exe",
                    "browser_download_url": "https://github.com/Pittbur18/VOID_CLEANER/releases/download/v1.2.0/VOID_CLEANER.exe",
                    "size": 100
                },
                {
                    "name": "VOID_CLEANER.exe.sha256",
                    "browser_download_url": "https://github.com/Pittbur18/VOID_CLEANER/releases/download/v1.2.0/VOID_CLEANER.exe.sha256",
                    "size": 64
                }
            ]
        })
        .to_string();
        match parse_latest_release("1.0.0", &payload) {
            UpdateCheckResult::UpdateAvailable(info) => {
                assert_eq!(
                    info.checksum_url.as_deref(),
                    Some(
                        "https://github.com/Pittbur18/VOID_CLEANER/releases/download/v1.2.0/VOID_CLEANER.exe.sha256"
                    )
                );
                assert_eq!(info.checksum_sha256.as_deref(), Some(digest.as_str()));
            }
            other => panic!("ожидалось обновление, получено: {other:?}"),
        }
    }

    #[test]
    fn sha256_is_extracted_from_release_body_without_checksum_asset() {
        let digest = "0123456789abcdef".repeat(4);
        let payload = serde_json::json!({
            "tag_name": "v1.2.0",
            "name": "VOID_CLEANER 1.2.0",
            "html_url": "https://github.com/Pittbur18/VOID_CLEANER/releases/tag/v1.2.0",
            "body": format!("Контрольная сумма SHA-256:\n{digest}"),
            "assets": [{
                "name": "VOID_CLEANER.exe",
                "browser_download_url": "https://github.com/Pittbur18/VOID_CLEANER/releases/download/v1.2.0/VOID_CLEANER.exe",
                "size": 100
            }]
        })
        .to_string();
        match parse_latest_release("1.0.0", &payload) {
            UpdateCheckResult::UpdateAvailable(info) => {
                assert!(info.checksum_url.is_none());
                assert_eq!(info.checksum_sha256.as_deref(), Some(digest.as_str()));
            }
            other => panic!("ожидалось обновление, получено: {other:?}"),
        }
    }

    #[test]
    fn sha256sums_asset_is_used_when_attached() {
        let assets = serde_json::json!([
            {
                "name": "VOID_CLEANER-v1.2.0.zip",
                "browser_download_url": "https://github.com/Pittbur18/VOID_CLEANER/releases/download/v1.2.0/VOID_CLEANER-v1.2.0.zip"
            },
            {
                "name": "sha256sums.txt",
                "browser_download_url": "https://github.com/Pittbur18/VOID_CLEANER/releases/download/v1.2.0/sha256sums.txt"
            }
        ]);
        assert_eq!(
            find_checksum_asset_url(Some(&assets), "VOID_CLEANER-v1.2.0.zip").as_deref(),
            Some(
                "https://github.com/Pittbur18/VOID_CLEANER/releases/download/v1.2.0/sha256sums.txt"
            )
        );
    }

    #[test]
    fn checksum_text_parser_selects_matching_asset_and_rejects_wrong_lengths() {
        let other = "1".repeat(64);
        let wanted = "2".repeat(64);
        let sums = format!("{other}  other.exe\n{wanted}  VOID_CLEANER.exe\n");
        assert_eq!(
            parse_checksum_text(&sums, "VOID_CLEANER.exe"),
            Some(wanted.clone())
        );
        assert_eq!(
            parse_checksum_text(&wanted, "VOID_CLEANER.exe"),
            Some(wanted)
        );
        assert_eq!(find_standalone_sha256(&"a".repeat(63)), None);
        assert_eq!(find_standalone_sha256(&"b".repeat(65)), None);
        let prefixed = format!("SHA256: {}", "c".repeat(64));
        assert_eq!(find_standalone_sha256(&prefixed), Some("c".repeat(64)));
    }
}
