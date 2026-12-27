//! Сохранение результата сканирования, чтобы прерванное удаление можно было
//! продолжить без повторного обхода и хеширования диска.

use std::borrow::Borrow;
use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{self, BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::Instant;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use blake3::Hash;
use serde::{Deserialize, Serialize};

use crate::config;
use crate::duplicates::{DuplicateGroup, HashStats};
use crate::media::MediaKind;
use crate::music::MusicMeta;
use crate::scan::{FileInfo, ScanStats};
use crate::similar::VideoMeta;

const MAGIC: &[u8; 8] = b"VDSESS01";

/// Загруженный снимок последнего сканирования.
pub struct SavedScan {
    pub scan_stats: ScanStats,
    pub hash_stats: HashStats,
    pub groups: Vec<DuplicateGroup>,
}

fn root_key(root: &Path) -> String {
    let value = root.to_string_lossy().into_owned();
    if cfg!(windows) {
        value.to_lowercase()
    } else {
        value
    }
}

/// Путь к файлу состояния для конкретных корня и фильтров сканирования.
/// Разные каталоги и фильтры не перезаписывают результаты друг друга.
pub fn state_path(root: &Path, min_size_bytes: u64, extensions: &[String]) -> Option<PathBuf> {
    state_path_for(root, min_size_bytes, extensions, &[], "exact-blake3")
}

/// Путь к кэшу с учётом исключённых каталогов и режима поиска.
///
/// Исключения нормализуются и сортируются, поэтому их порядок в командной
/// строке не влияет на ключ. Любое изменение режима, фильтров или исключений
/// даёт другой файл состояния — старый снимок не будет ошибочно загружен.
pub fn state_path_for(
    root: &Path,
    min_size_bytes: u64,
    extensions: &[String],
    exclusions: &[PathBuf],
    search_mode: &str,
) -> Option<PathBuf> {
    state_path_for_with_hidden(
        root,
        min_size_bytes,
        extensions,
        exclusions,
        search_mode,
        false,
    )
}

/// То же, что [`state_path_for`], но с учётом флага `include_hidden`:
/// переключение чекбокса не должно брать старый снимок.
pub fn state_path_for_with_hidden(
    root: &Path,
    min_size_bytes: u64,
    extensions: &[String],
    exclusions: &[PathBuf],
    search_mode: &str,
    include_hidden: bool,
) -> Option<PathBuf> {
    let directory = config::cache_dir();
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"video-dupes-scan-state-v3\0");
    hasher.update(root_key(root).as_bytes());
    hasher.update(&[0]);
    hasher.update(&min_size_bytes.to_le_bytes());
    for extension in extensions {
        hasher.update(&[0]);
        hasher.update(extension.as_bytes());
    }
    hasher.update(b"\0search-mode\0");
    hasher.update(search_mode.as_bytes());
    hasher.update(b"\0include-hidden\0");
    hasher.update(&[u8::from(include_hidden)]);
    let mut excluded_keys: Vec<String> = exclusions
        .iter()
        .map(|path| normalized_path_key(path))
        .collect();
    excluded_keys.sort();
    for excluded in excluded_keys {
        hasher.update(b"\0excluded\0");
        hasher.update(excluded.as_bytes());
    }
    let key = hasher.finalize().to_hex().to_string();
    Some(directory.join(format!("{}.state", &key[..32])))
}

fn normalized_path_key(path: &Path) -> String {
    let absolute = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    let mut key = absolute.to_string_lossy().replace('/', "\\").to_lowercase();
    while key.len() > 2 && key.ends_with('\\') {
        key.pop();
    }
    key
}

/// Возвращает `None`, если файла состояния нет или он относится к другим
/// параметрам сканирования. Повреждённый файл — ошибка чтения.
pub fn load(
    path: &Path,
    root: &Path,
    min_size_bytes: u64,
    extensions: &[String],
) -> io::Result<Option<SavedScan>> {
    let file = match File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let mut reader = BufReader::new(file);
    let mut magic = [0_u8; MAGIC.len()];
    reader.read_exact(&mut magic)?;
    if &magic != MAGIC {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "несовместимый формат сохранённого результата",
        ));
    }

    let stored_root = read_string(&mut reader)?;
    let stored_min_size = read_u64(&mut reader)?;
    let stored_extensions = read_extensions(&mut reader)?;
    if stored_root != root_key(root)
        || stored_min_size != min_size_bytes
        || stored_extensions != extensions
    {
        return Ok(None);
    }

    let scan_stats = ScanStats {
        video_files_found: read_u64(&mut reader)?,
        scanned_videos: read_u64(&mut reader)?,
        skipped_empty: read_u64(&mut reader)?,
        skipped_small: read_u64(&mut reader)?,
        metadata_errors: read_u64(&mut reader)?,
        walk_errors: read_u64(&mut reader)?,
        skipped_system_dirs: read_u64(&mut reader)?,
    };
    let hash_stats = HashStats {
        size_candidates: read_u64(&mut reader)?,
        partial_hashed: read_u64(&mut reader)?,
        full_hashed: read_u64(&mut reader)?,
    };

    let group_count = read_u32(&mut reader)? as usize;
    if group_count > 1_000_000 {
        return Err(invalid_data("слишком много групп в файле состояния"));
    }
    let mut groups = Vec::with_capacity(group_count);
    for _ in 0..group_count {
        let size = read_u64(&mut reader)?;
        let partial_hash = read_hash(&mut reader)?;
        let full_hash = read_hash(&mut reader)?;
        let file_count = read_u32(&mut reader)? as usize;
        if file_count > 1_000_000 {
            return Err(invalid_data("слишком много файлов в файле состояния"));
        }
        let mut files = Vec::with_capacity(file_count);
        for _ in 0..file_count {
            let path = PathBuf::from(read_string(&mut reader)?);
            let size = read_u64(&mut reader)?;
            let modified = read_time(&mut reader)?;
            files.push(FileInfo {
                path,
                size,
                modified,
            });
        }
        groups.push(DuplicateGroup {
            size,
            partial_hash,
            full_hash,
            files,
        });
    }

    Ok(Some(SavedScan {
        scan_stats,
        hash_stats,
        groups,
    }))
}

/// Атомарно сохраняет результат сканирования.
pub fn save(
    path: &Path,
    root: &Path,
    min_size_bytes: u64,
    extensions: &[String],
    scan_stats: &ScanStats,
    hash_stats: &HashStats,
    groups: &[DuplicateGroup],
) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let temp_path = path.with_extension(format!("{}.tmp", std::process::id()));
    let result = (|| -> io::Result<()> {
        let mut writer = BufWriter::new(File::create(&temp_path)?);
        writer.write_all(MAGIC)?;
        write_string(&mut writer, &root_key(root))?;
        writer.write_all(&min_size_bytes.to_le_bytes())?;
        writer.write_all(&(extensions.len() as u32).to_le_bytes())?;
        for extension in extensions {
            write_string(&mut writer, extension)?;
        }

        write_u64s(
            &mut writer,
            &[
                scan_stats.video_files_found,
                scan_stats.scanned_videos,
                scan_stats.skipped_empty,
                scan_stats.skipped_small,
                scan_stats.metadata_errors,
                scan_stats.walk_errors,
                scan_stats.skipped_system_dirs,
                hash_stats.size_candidates,
                hash_stats.partial_hashed,
                hash_stats.full_hashed,
            ],
        )?;

        writer.write_all(&(groups.len() as u32).to_le_bytes())?;
        for group in groups {
            writer.write_all(&group.size.to_le_bytes())?;
            writer.write_all(group.partial_hash.as_bytes())?;
            writer.write_all(group.full_hash.as_bytes())?;
            writer.write_all(&(group.files.len() as u32).to_le_bytes())?;
            for file in &group.files {
                write_string(&mut writer, file.path.to_string_lossy().as_ref())?;
                writer.write_all(&file.size.to_le_bytes())?;
                writer.write_all(&encode_time(file.modified).to_le_bytes())?;
            }
        }
        writer.flush()?;
        writer.get_ref().sync_all()?;
        Ok(())
    })();
    if let Err(error) = result {
        let _ = fs::remove_file(&temp_path);
        return Err(error);
    }

    if let Err(first_error) = fs::rename(&temp_path, path) {
        // На Windows замена существующего файла может зависеть от версии/ФС.
        if !path.exists() {
            let _ = fs::remove_file(&temp_path);
            return Err(first_error);
        }
        if let Err(error) = fs::remove_file(path) {
            let _ = fs::remove_file(&temp_path);
            return Err(error);
        }
        fs::rename(&temp_path, path)?;
    }
    Ok(())
}

pub fn remove(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

fn invalid_data(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

fn write_u64s(writer: &mut impl Write, values: &[u64]) -> io::Result<()> {
    for value in values {
        writer.write_all(&value.to_le_bytes())?;
    }
    Ok(())
}

fn write_string(writer: &mut impl Write, value: &str) -> io::Result<()> {
    let bytes = value.as_bytes();
    if bytes.len() > u32::MAX as usize {
        return Err(invalid_data("слишком длинная строка"));
    }
    writer.write_all(&(bytes.len() as u32).to_le_bytes())?;
    writer.write_all(bytes)
}

fn read_u32(reader: &mut impl Read) -> io::Result<u32> {
    let mut bytes = [0_u8; 4];
    reader.read_exact(&mut bytes)?;
    Ok(u32::from_le_bytes(bytes))
}

fn read_u64(reader: &mut impl Read) -> io::Result<u64> {
    let mut bytes = [0_u8; 8];
    reader.read_exact(&mut bytes)?;
    Ok(u64::from_le_bytes(bytes))
}

fn read_string(reader: &mut impl Read) -> io::Result<String> {
    let length = read_u32(reader)? as usize;
    let mut bytes = vec![0_u8; length];
    reader.read_exact(&mut bytes)?;
    String::from_utf8(bytes)
        .map_err(|_| invalid_data("путь в файле состояния не является корректным UTF-8"))
}

fn read_extensions(reader: &mut impl Read) -> io::Result<Vec<String>> {
    let count = read_u32(reader)? as usize;
    if count > 1_000_000 {
        return Err(invalid_data("слишком много расширений в файле состояния"));
    }
    let mut extensions = Vec::with_capacity(count);
    for _ in 0..count {
        extensions.push(read_string(reader)?);
    }
    Ok(extensions)
}

fn read_hash(reader: &mut impl Read) -> io::Result<Hash> {
    let mut bytes = [0_u8; 32];
    reader.read_exact(&mut bytes)?;
    Ok(Hash::from_bytes(bytes))
}

fn encode_time(time: SystemTime) -> i128 {
    let (negative, duration) = match time.duration_since(UNIX_EPOCH) {
        Ok(duration) => (false, duration),
        Err(error) => (true, error.duration()),
    };
    let nanoseconds =
        i128::from(duration.as_secs()) * 1_000_000_000 + i128::from(duration.subsec_nanos());
    if negative { -nanoseconds } else { nanoseconds }
}

fn read_time(reader: &mut impl Read) -> io::Result<SystemTime> {
    let mut bytes = [0_u8; 16];
    reader.read_exact(&mut bytes)?;
    let nanoseconds = i128::from_le_bytes(bytes);
    if nanoseconds >= 0 {
        Ok(UNIX_EPOCH + duration_from_nanos(nanoseconds))
    } else {
        UNIX_EPOCH
            .checked_sub(duration_from_nanos(-nanoseconds))
            .ok_or_else(|| invalid_data("время в файле состояния вне допустимого диапазона"))
    }
}

fn duration_from_nanos(nanoseconds: i128) -> Duration {
    let seconds = (nanoseconds / 1_000_000_000) as u64;
    let subsec_nanos = (nanoseconds % 1_000_000_000) as u32;
    Duration::new(seconds, subsec_nanos)
}

// ---------------------------------------------------------------------------
// Универсальный дисковый кэш метаданных и хешей медиафайлов.
//
// Старый формат `.state` и функции выше не меняются: кэш живёт в отдельном
// файле `media_cache.json` внутри `config::cache_dir()`.
// ---------------------------------------------------------------------------

/// Имя файла универсального кэша внутри каталога кэша приложения.
pub const MEDIA_CACHE_FILE: &str = "media_cache.json";
/// Версия формата `media_cache.json`; файл другой версии игнорируется.
pub const MEDIA_CACHE_VERSION: u32 = 1;
/// Запись, не использованная дольше 30 суток, считается устаревшей.
pub const MEDIA_CACHE_TTL_SECS: u64 = 30 * 24 * 60 * 60;
/// TTL записей в виде `Duration`.
pub const MEDIA_CACHE_TTL: Duration = Duration::from_secs(MEDIA_CACHE_TTL_SECS);
/// Верхняя граница числа записей; при превышении удаляются самые старые.
pub const MEDIA_CACHE_MAX_ENTRIES: usize = 200_000;

const MEDIA_CACHE_FLUSH_OPS: usize = 256;
const MEDIA_CACHE_FLUSH_INTERVAL: Duration = Duration::from_secs(30);
const MEDIA_CACHE_PRUNE_INTERVAL: Duration = Duration::from_secs(60 * 60);

/// Ключ записи кэша: нормализованный путь + размер + время изменения.
///
/// Путь приводится к абсолютному, с `\` в качестве разделителя и в нижнем
/// регистре — так одна и та же запись находится независимо от регистра пути.
pub fn cache_key(path: &Path, size: u64, modified: SystemTime) -> String {
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"video-dupes-media-cache-v1\0");
    hasher.update(normalized_path_key(path).as_bytes());
    hasher.update(&[0]);
    hasher.update(&size.to_le_bytes());
    hasher.update(&encode_time(modified).to_le_bytes());
    hasher.finalize().to_hex().to_string()
}

/// Сохранённые аудиотеги и параметры трека (без обложки: её байты в JSON
/// не пишутся, обложка по-прежнему читается лениво при показе превью).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CachedAudioMeta {
    pub duration_sec: f64,
    pub bitrate_kbps: u32,
    pub sample_rate: u32,
    pub channels: u8,
    pub artist: String,
    pub title: String,
    pub album: String,
    pub format: String,
}

impl From<&MusicMeta> for CachedAudioMeta {
    fn from(meta: &MusicMeta) -> Self {
        Self {
            duration_sec: meta.duration_sec,
            bitrate_kbps: meta.bitrate_kbps,
            sample_rate: meta.sample_rate,
            channels: meta.channels,
            artist: meta.artist.clone(),
            title: meta.title.clone(),
            album: meta.album.clone(),
            format: meta.format.clone(),
        }
    }
}

impl CachedAudioMeta {
    /// Восстанавливает `MusicMeta`; обложка в кэше не хранится (`None`).
    pub fn to_music_meta(&self) -> MusicMeta {
        MusicMeta {
            duration_sec: self.duration_sec,
            bitrate_kbps: self.bitrate_kbps,
            sample_rate: self.sample_rate,
            channels: self.channels,
            artist: self.artist.clone(),
            title: self.title.clone(),
            album: self.album.clone(),
            cover: None,
            format: self.format.clone(),
        }
    }
}

/// Одна запись универсального кэша. Все поля сериализуются в JSON.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MediaCacheEntry {
    pub kind: MediaKind,
    pub path: PathBuf,
    pub size: u64,
    pub modified: SystemTime,
    /// Частичный BLAKE3 (hex), если он уже был вычислен.
    pub partial_blake3: Option<String>,
    /// Полный BLAKE3 (hex), если он уже был вычислен.
    pub full_blake3: Option<String>,
    pub photo_dhash: Option<u64>,
    pub photo_width: u32,
    pub photo_height: u32,
    pub photo_format: String,
    /// dHash ключевых кадров видео (обычно 4 значения).
    pub video_dhash: Vec<u64>,
    pub video_meta: Option<VideoMeta>,
    pub audio: Option<CachedAudioMeta>,
    /// Когда запись последний раз читали или записывали.
    pub last_seen: SystemTime,
}

impl MediaCacheEntry {
    /// Новая пустая запись; `last_seen` выставляется в текущее время.
    pub fn new(kind: MediaKind, path: PathBuf, size: u64, modified: SystemTime) -> Self {
        Self {
            kind,
            path,
            size,
            modified,
            partial_blake3: None,
            full_blake3: None,
            photo_dhash: None,
            photo_width: 0,
            photo_height: 0,
            photo_format: String::new(),
            video_dhash: Vec::new(),
            video_meta: None,
            audio: None,
            last_seen: SystemTime::now(),
        }
    }

    /// Запись для результата `photo::analyze_photos`.
    pub fn from_photo(file: &FileInfo, meta: &crate::photo::PhotoMeta) -> Self {
        let mut entry = Self::new(
            MediaKind::Photo,
            file.path.clone(),
            file.size,
            file.modified,
        );
        entry.photo_dhash = meta.dhash;
        entry.photo_width = meta.width;
        entry.photo_height = meta.height;
        entry.photo_format = meta.format.clone();
        entry
    }

    /// Запись для результата `music::read_music_meta` / `analyze_music`.
    pub fn from_music(file: &FileInfo, meta: &MusicMeta) -> Self {
        let mut entry = Self::new(
            MediaKind::Music,
            file.path.clone(),
            file.size,
            file.modified,
        );
        entry.audio = Some(CachedAudioMeta::from(meta));
        entry
    }

    /// Запись для результата `similar::analyze_video` / `analyze_videos`.
    pub fn from_video(file: &FileInfo, meta: &VideoMeta, hashes: &[u64]) -> Self {
        let mut entry = Self::new(
            MediaKind::Video,
            file.path.clone(),
            file.size,
            file.modified,
        );
        entry.video_meta = Some(meta.clone());
        entry.video_dhash = hashes.to_vec();
        entry
    }

    /// Ключ этой записи в кэше.
    pub fn key(&self) -> String {
        cache_key(&self.path, self.size, self.modified)
    }

    /// Обновляет `last_seen` на текущее время.
    pub fn touch(&mut self) {
        self.last_seen = SystemTime::now();
    }

    /// Истекла ли запись на момент `now` по TTL `last_seen`.
    pub fn is_expired(&self, now: SystemTime) -> bool {
        now.duration_since(self.last_seen)
            .is_ok_and(|age| age > MEDIA_CACHE_TTL)
    }

    fn has_finite_numbers(&self) -> bool {
        self.audio
            .as_ref()
            .is_none_or(|audio| audio.duration_sec.is_finite())
            && self
                .video_meta
                .as_ref()
                .is_none_or(|meta| meta.duration_sec.is_finite())
    }
}

/// Формат файла `media_cache.json` (версия + плоский список записей).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MediaCache {
    pub version: u32,
    pub entries: Vec<MediaCacheEntry>,
}

/// Частичный и полный BLAKE3 файла, полученные из кэша.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CachedFileHashes {
    pub partial_blake3: Option<String>,
    pub full_blake3: Option<String>,
}

impl CachedFileHashes {
    pub fn is_empty(&self) -> bool {
        self.partial_blake3.is_none() && self.full_blake3.is_none()
    }
}

/// Потокобезопасное хранилище кэша. Позволяет создать изолированный экземпляр
/// с произвольным путём (используется тестами), в приложении вызываются
/// глобальные функции ниже.
pub struct MediaCacheStore {
    path: PathBuf,
    entries: HashMap<String, MediaCacheEntry>,
    dirty_ops: usize,
    loaded: bool,
    last_prune: Instant,
    last_flush: Instant,
}

impl MediaCacheStore {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            entries: HashMap::new(),
            dirty_ops: 0,
            loaded: false,
            last_prune: Instant::now(),
            last_flush: Instant::now(),
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn len(&mut self) -> usize {
        self.ensure_loaded();
        self.entries.len()
    }

    pub fn is_empty(&mut self) -> bool {
        self.len() == 0
    }

    /// Переключает хранилище на другой файл, сбросив старые данные на диск.
    pub fn retarget(&mut self, path: PathBuf) {
        if self.path == path {
            return;
        }
        let _ = self.flush();
        *self = Self::new(path);
    }

    fn ensure_loaded(&mut self) {
        if self.loaded {
            return;
        }
        self.loaded = true;
        let Ok(bytes) = fs::read(&self.path) else {
            return;
        };
        let Ok(parsed) = serde_json::from_slice::<MediaCache>(&bytes) else {
            return;
        };
        if parsed.version != MEDIA_CACHE_VERSION {
            return;
        }
        let now = SystemTime::now();
        let mut dropped = 0_usize;
        for entry in parsed.entries {
            if entry.path.as_os_str().is_empty() || entry.is_expired(now) {
                dropped += 1;
                continue;
            }
            let key = entry.key();
            match self.entries.get(&key) {
                Some(existing) if existing.last_seen >= entry.last_seen => {
                    // Дублирующийся ключ: оставляем более свежую запись.
                    dropped += 1;
                }
                Some(_) => {
                    self.entries.insert(key, entry);
                    dropped += 1;
                }
                None => {
                    self.entries.insert(key, entry);
                }
            }
        }
        dropped += self.enforce_limit();
        if dropped > 0 {
            self.dirty_ops = self.dirty_ops.saturating_add(1);
        }
        self.last_prune = Instant::now();
        self.last_flush = Instant::now();
    }

    /// Возвращает запись по ключу (path, size, modified) и обновляет `last_seen`.
    /// Истёкшая запись удаляется и не возвращается.
    pub fn get(&mut self, path: &Path, size: u64, modified: SystemTime) -> Option<MediaCacheEntry> {
        self.ensure_loaded();
        let key = cache_key(path, size, modified);
        let now = SystemTime::now();
        if self
            .entries
            .get(&key)
            .is_some_and(|entry| entry.is_expired(now))
        {
            self.entries.remove(&key);
            self.dirty_ops = self.dirty_ops.saturating_add(1);
            self.maybe_flush();
            return None;
        }
        let entry = self.entries.get_mut(&key)?;
        entry.last_seen = now;
        let result = entry.clone();
        self.dirty_ops = self.dirty_ops.saturating_add(1);
        self.maybe_maintenance();
        self.maybe_flush();
        Some(result)
    }

    /// Вставляет или заменяет запись. `last_seen` берётся из переданной записи.
    pub fn put(&mut self, entry: impl Borrow<MediaCacheEntry>) {
        self.ensure_loaded();
        let entry = entry.borrow().clone();
        if !entry.has_finite_numbers() || entry.path.as_os_str().is_empty() {
            return;
        }
        self.entries.insert(entry.key(), entry);
        self.dirty_ops = self.dirty_ops.saturating_add(1);
        self.maybe_maintenance();
        self.maybe_flush();
    }

    /// Изменяет существующую запись и обновляет `last_seen`.
    /// Возвращает `None`, если записи нет или она истекла.
    pub fn update<R>(
        &mut self,
        path: &Path,
        size: u64,
        modified: SystemTime,
        update: impl FnOnce(&mut MediaCacheEntry) -> R,
    ) -> Option<R> {
        self.ensure_loaded();
        let key = cache_key(path, size, modified);
        let now = SystemTime::now();
        if self
            .entries
            .get(&key)
            .is_some_and(|entry| entry.is_expired(now))
        {
            self.entries.remove(&key);
            self.dirty_ops = self.dirty_ops.saturating_add(1);
            self.maybe_flush();
            return None;
        }
        let entry = self.entries.get_mut(&key)?;
        let result = update(entry);
        if !entry.has_finite_numbers() {
            return None;
        }
        entry.last_seen = now;
        self.dirty_ops = self.dirty_ops.saturating_add(1);
        self.maybe_flush();
        Some(result)
    }

    /// Удаляет истёкшие записи (TTL по `last_seen` относительно `now`) и
    /// избыточные самые старые записи. Возвращает число удалённых.
    pub fn prune(&mut self, now: SystemTime) -> usize {
        self.ensure_loaded();
        let before = self.entries.len();
        self.entries.retain(|_, entry| !entry.is_expired(now));
        self.enforce_limit();
        let removed = before - self.entries.len();
        self.last_prune = Instant::now();
        if removed > 0 {
            self.dirty_ops = self.dirty_ops.saturating_add(removed);
            let _ = self.flush();
        }
        removed
    }

    /// Полностью очищает кэш в памяти и удаляет файл с диска.
    pub fn clear(&mut self) -> io::Result<()> {
        self.entries.clear();
        self.dirty_ops = 0;
        self.loaded = true;
        self.last_prune = Instant::now();
        self.last_flush = Instant::now();
        match fs::remove_file(&self.path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error),
        }
    }

    /// Атомарно сохраняет все записи в `media_cache.json` (tmp + rename).
    pub fn flush(&mut self) -> io::Result<()> {
        self.ensure_loaded();
        if self.dirty_ops == 0 {
            return Ok(());
        }
        let mut entries: Vec<MediaCacheEntry> = self
            .entries
            .values()
            .filter(|entry| entry.has_finite_numbers())
            .cloned()
            .collect();
        entries.sort_by_key(MediaCacheEntry::key);
        let payload = MediaCache {
            version: MEDIA_CACHE_VERSION,
            entries,
        };
        let bytes = serde_json::to_vec(&payload).map_err(io::Error::other)?;
        let result = write_atomic(&self.path, &bytes);
        self.last_flush = Instant::now();
        if result.is_ok() {
            self.dirty_ops = 0;
        }
        result
    }

    fn enforce_limit(&mut self) -> usize {
        if self.entries.len() <= MEDIA_CACHE_MAX_ENTRIES {
            return 0;
        }
        let target = MEDIA_CACHE_MAX_ENTRIES - MEDIA_CACHE_MAX_ENTRIES / 10;
        let mut keys: Vec<(String, SystemTime)> = self
            .entries
            .iter()
            .map(|(key, entry)| (key.clone(), entry.last_seen))
            .collect();
        keys.sort_by_key(|(_, last_seen)| *last_seen);
        let remove = self.entries.len().saturating_sub(target);
        for (key, _) in keys.into_iter().take(remove) {
            self.entries.remove(&key);
        }
        remove
    }

    fn maybe_maintenance(&mut self) {
        let mut removed = 0_usize;
        if self.last_prune.elapsed() >= MEDIA_CACHE_PRUNE_INTERVAL {
            let now = SystemTime::now();
            let before = self.entries.len();
            self.entries.retain(|_, entry| !entry.is_expired(now));
            removed += before - self.entries.len();
            self.last_prune = Instant::now();
        }
        removed += self.enforce_limit();
        if removed > 0 {
            self.dirty_ops = self.dirty_ops.saturating_add(removed);
        }
    }

    fn maybe_flush(&mut self) {
        if self.dirty_ops == 0 {
            return;
        }
        let entries = self.entries.len().max(1);
        let batch_due = self.dirty_ops >= MEDIA_CACHE_FLUSH_OPS
            || (self.dirty_ops >= 32 && self.dirty_ops.saturating_mul(8) >= entries);
        let time_due = self.last_flush.elapsed() >= MEDIA_CACHE_FLUSH_INTERVAL;
        if batch_due || time_due {
            let _ = self.flush();
        }
    }
}

fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(MEDIA_CACHE_FILE);
    let unique = NEXT_TEMP.fetch_add(1, Ordering::Relaxed);
    let temp_path = path.with_file_name(format!("{file_name}.{}.{unique}.tmp", std::process::id()));
    let result = (|| -> io::Result<()> {
        let mut file = File::create(&temp_path)?;
        file.write_all(bytes)?;
        file.flush()?;
        file.sync_all()?;
        Ok(())
    })();
    if let Err(error) = result {
        let _ = fs::remove_file(&temp_path);
        return Err(error);
    }
    if let Err(first_error) = fs::rename(&temp_path, path) {
        if !path.exists() {
            let _ = fs::remove_file(&temp_path);
            return Err(first_error);
        }
        if let Err(error) = fs::remove_file(path) {
            let _ = fs::remove_file(&temp_path);
            return Err(error);
        }
        fs::rename(&temp_path, path)?;
    }
    Ok(())
}

/// Файл кэша в активном каталоге кэша (с учётом portable-режима).
pub fn media_cache_path() -> PathBuf {
    #[cfg(test)]
    if let Some(path) = TEST_MEDIA_CACHE_PATH
        .lock()
        .ok()
        .and_then(|guard| guard.clone())
    {
        return path;
    }
    config::cache_dir().join(MEDIA_CACHE_FILE)
}

static GLOBAL_MEDIA_CACHE: OnceLock<Mutex<MediaCacheStore>> = OnceLock::new();

#[cfg(test)]
static TEST_MEDIA_CACHE_PATH: Mutex<Option<PathBuf>> = Mutex::new(None);

fn with_media_cache<R>(action: impl FnOnce(&mut MediaCacheStore) -> R) -> R {
    let store =
        GLOBAL_MEDIA_CACHE.get_or_init(|| Mutex::new(MediaCacheStore::new(media_cache_path())));
    let mut guard = store
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    guard.retarget(media_cache_path());
    action(&mut guard)
}

/// Читает запись универсального кэша. Ошибки истёкшего/битого файла
/// трактуются как отсутствие записи и не прерывают анализ.
pub fn get_media_cache(path: &Path, size: u64, modified: SystemTime) -> Option<MediaCacheEntry> {
    with_media_cache(|store| store.get(path, size, modified))
}

/// Вставляет или заменяет запись. `last_seen` должен быть заполнен
/// (конструкторы `new`/`from_*` делают это автоматически).
pub fn put_media_cache(entry: impl Borrow<MediaCacheEntry>) {
    with_media_cache(|store| store.put(entry));
}

/// Сохраняет результат анализа, не теряя уже вычисленные BLAKE3-хеши той же
/// записи (их мог успеть записать конвейер точных дубликатов). Если записи
/// ещё нет, она создаётся целиком.
pub fn save_media_cache_entry(entry: impl Borrow<MediaCacheEntry>) {
    let entry = entry.borrow();
    with_media_cache(|store| {
        let updated = store.update(&entry.path, entry.size, entry.modified, |existing| {
            existing.kind = entry.kind;
            existing.photo_dhash = entry.photo_dhash;
            existing.photo_width = entry.photo_width;
            existing.photo_height = entry.photo_height;
            existing.photo_format.clone_from(&entry.photo_format);
            existing.video_dhash.clone_from(&entry.video_dhash);
            existing.video_meta.clone_from(&entry.video_meta);
            existing.audio.clone_from(&entry.audio);
            if entry.partial_blake3.is_some() {
                existing.partial_blake3.clone_from(&entry.partial_blake3);
            }
            if entry.full_blake3.is_some() {
                existing.full_blake3.clone_from(&entry.full_blake3);
            }
        });
        if updated.is_none() {
            store.put(entry);
        }
    });
}

/// Изменяет существующую запись (например, добавляет хеши к уже сохранённым
/// метаданным) и обновляет `last_seen`. `None`, если записи ещё нет.
pub fn update_media_cache<R>(
    path: &Path,
    size: u64,
    modified: SystemTime,
    update: impl FnOnce(&mut MediaCacheEntry) -> R,
) -> Option<R> {
    with_media_cache(|store| store.update(path, size, modified, update))
}

/// Сбрасывает кэш: очищает память и удаляет `media_cache.json`. Ошибки
/// удаления игнорируются (файл мог быть уже удалён).
pub fn clear_media_cache() {
    with_media_cache(|store| {
        let _ = store.clear();
    });
}

/// Удаляет устаревшие записи относительно `now`. Возвращает число удалённых.
pub fn prune_media_cache(now: SystemTime) -> usize {
    with_media_cache(|store| store.prune(now))
}

/// Принудительно сохраняет накопленные изменения кэша на диск.
/// Ошибку можно игнорировать: кэш не является источником истины.
pub fn flush_media_cache() -> io::Result<()> {
    with_media_cache(|store| store.flush())
}

/// Частичный и полный BLAKE3 файла из кэша (для раздела ДОКУМЕНТЫ и точных
/// дубликатов). Возвращает `None`, если записи или хешей ещё нет.
pub fn get_cached_file_hashes(
    path: &Path,
    size: u64,
    modified: SystemTime,
) -> Option<CachedFileHashes> {
    let entry = get_media_cache(path, size, modified)?;
    let hashes = CachedFileHashes {
        partial_blake3: entry.partial_blake3,
        full_blake3: entry.full_blake3,
    };
    if hashes.is_empty() {
        None
    } else {
        Some(hashes)
    }
}

fn inferred_media_kind(path: &Path) -> MediaKind {
    let extension = path
        .extension()
        .and_then(|extension| extension.to_str())
        .unwrap_or_default();
    for kind in MediaKind::DUPLICATE_MENU {
        if kind.supports_extension(extension) {
            return kind;
        }
    }
    MediaKind::Documents
}

/// Сохраняет/дополняет частичный и полный BLAKE3 файла. `None` в аргументе
/// означает «не менять уже сохранённое значение». Прочие поля записи (dHash,
/// аудио/видео метаданные) сохраняются; новая запись получает тип по
/// расширению файла (для документов — `MediaKind::Documents`).
pub fn store_cached_file_hashes(
    path: &Path,
    size: u64,
    modified: SystemTime,
    partial_blake3: Option<&str>,
    full_blake3: Option<&str>,
) {
    if partial_blake3.is_none() && full_blake3.is_none() {
        return;
    }
    with_media_cache(|store| {
        let updated = store.update(path, size, modified, |entry| {
            if let Some(partial) = partial_blake3 {
                entry.partial_blake3 = Some(partial.to_owned());
            }
            if let Some(full) = full_blake3 {
                entry.full_blake3 = Some(full.to_owned());
            }
        });
        if updated.is_none() {
            let mut entry = MediaCacheEntry::new(
                inferred_media_kind(path),
                path.to_path_buf(),
                size,
                modified,
            );
            entry.partial_blake3 = partial_blake3.map(str::to_owned);
            entry.full_blake3 = full_blake3.map(str::to_owned);
            store.put(entry);
        }
    });
}

#[cfg(test)]
mod media_cache_tests {
    use super::*;
    use std::sync::MutexGuard;

    use crate::photo::PhotoMeta;
    use crate::progress::Progress;

    static TEST_CACHE_LOCK: Mutex<()> = Mutex::new(());
    static TEST_NEXT: AtomicU64 = AtomicU64::new(0);

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "vd_media_cache_{tag}_{}_{}",
                std::process::id(),
                TEST_NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }

        fn file(&self) -> PathBuf {
            self.0.join(MEDIA_CACHE_FILE)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    /// Изолирует глобальный кэш временным файлом; другие тесты, которым нужен
    /// глобальный кэш, берут тот же `TEST_CACHE_LOCK`.
    struct GlobalCacheGuard {
        _lock: MutexGuard<'static, ()>,
        dir: TempDir,
    }

    impl GlobalCacheGuard {
        fn new(tag: &str) -> Self {
            let lock = TEST_CACHE_LOCK
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let dir = TempDir::new(tag);
            *TEST_MEDIA_CACHE_PATH
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(dir.file());
            Self { _lock: lock, dir }
        }

        fn path(&self) -> PathBuf {
            self.dir.file()
        }
    }

    impl Drop for GlobalCacheGuard {
        fn drop(&mut self) {
            let _ = flush_media_cache();
            *TEST_MEDIA_CACHE_PATH
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
        }
    }

    fn sample_entry(path: &str) -> MediaCacheEntry {
        let mut entry = MediaCacheEntry::new(
            MediaKind::Video,
            PathBuf::from(path),
            4096,
            UNIX_EPOCH + Duration::from_secs(1_700_000_000),
        );
        entry.partial_blake3 = Some("aa".repeat(32));
        entry.full_blake3 = Some("bb".repeat(32));
        entry.photo_dhash = Some(0x0123_4567_89ab_cdef);
        entry.photo_width = 1920;
        entry.photo_height = 1080;
        entry.photo_format = "PNG".into();
        entry.video_dhash = vec![1, 2, 3, u64::MAX];
        entry.video_meta = Some(VideoMeta {
            duration_sec: 12.5,
            width: 1280,
            height: 720,
            codec: "h264".into(),
            bitrate: 4_000_000,
        });
        entry.audio = Some(CachedAudioMeta {
            duration_sec: 123.456,
            bitrate_kbps: 320,
            sample_rate: 48_000,
            channels: 2,
            artist: "Artist".into(),
            title: "Title".into(),
            album: "Album".into(),
            format: "MP3".into(),
        });
        entry.last_seen = SystemTime::now();
        entry
    }

    fn without_last_seen(mut entry: MediaCacheEntry) -> MediaCacheEntry {
        entry.last_seen = UNIX_EPOCH;
        entry
    }

    #[test]
    fn cache_key_changes_with_path_size_and_mtime() {
        let modified = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        let base = cache_key(Path::new("C:/media/clip.mp4"), 100, modified);
        assert_eq!(base.len(), 64);
        assert_eq!(
            base,
            cache_key(Path::new("C:/media/clip.mp4"), 100, modified)
        );
        assert_ne!(
            base,
            cache_key(Path::new("C:/media/other.mp4"), 100, modified)
        );
        assert_ne!(
            base,
            cache_key(Path::new("C:/media/clip.mp4"), 101, modified)
        );
        assert_ne!(
            base,
            cache_key(
                Path::new("C:/media/clip.mp4"),
                100,
                modified + Duration::from_secs(1)
            )
        );
    }

    #[test]
    fn cache_roundtrips_all_fields() {
        let dir = TempDir::new("roundtrip");
        let path = dir.file();
        let mut store = MediaCacheStore::new(&path);
        let entry = sample_entry("C:/media/clip.mp4");
        store.put(&entry);
        assert_eq!(store.len(), 1);
        store.flush().unwrap();

        let parsed: MediaCache = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(parsed.version, MEDIA_CACHE_VERSION);
        assert_eq!(parsed.entries, vec![entry.clone()]);

        let mut reopened = MediaCacheStore::new(&path);
        let got = reopened
            .get(&entry.path, entry.size, entry.modified)
            .unwrap();
        assert_eq!(
            without_last_seen(got.clone()),
            without_last_seen(entry.clone())
        );
        assert!(got.last_seen >= entry.last_seen);
        assert_eq!(got.key(), entry.key());
    }

    #[test]
    fn expired_entries_are_pruned_and_fresh_ones_kept() {
        let dir = TempDir::new("prune");
        let path = dir.file();
        let now = SystemTime::now();
        let mut stale = sample_entry("C:/media/stale.mp4");
        stale.last_seen = now - MEDIA_CACHE_TTL - Duration::from_secs(60);
        let mut fresh = sample_entry("C:/media/fresh.mp4");
        fresh.last_seen = now;

        let mut store = MediaCacheStore::new(&path);
        store.put(&stale);
        store.put(&fresh);
        store.flush().unwrap();
        assert_eq!(store.len(), 2);
        assert_eq!(store.prune(now), 1);
        assert!(store.get(&stale.path, stale.size, stale.modified).is_none());
        assert!(store.get(&fresh.path, fresh.size, fresh.modified).is_some());

        let mut reopened = MediaCacheStore::new(&path);
        assert!(
            reopened
                .get(&stale.path, stale.size, stale.modified)
                .is_none()
        );
        assert!(
            reopened
                .get(&fresh.path, fresh.size, fresh.modified)
                .is_some()
        );
        assert_eq!(reopened.len(), 1);

        let mut already_expired = sample_entry("C:/media/old.mp4");
        already_expired.last_seen = now - MEDIA_CACHE_TTL - Duration::from_secs(5);
        store.put(&already_expired);
        assert!(
            store
                .get(
                    &already_expired.path,
                    already_expired.size,
                    already_expired.modified
                )
                .is_none()
        );
    }

    #[test]
    fn corrupted_or_foreign_cache_file_does_not_panic() {
        let dir = TempDir::new("corrupt");
        let path = dir.file();
        fs::write(&path, b"{not valid json").unwrap();
        let mut store = MediaCacheStore::new(&path);
        assert!(store.get(Path::new("C:/x.mp4"), 1, UNIX_EPOCH).is_none());
        assert!(store.is_empty());
        let entry = sample_entry("C:/media/recovered.mp4");
        store.put(&entry);
        store.flush().unwrap();
        let mut reopened = MediaCacheStore::new(&path);
        assert!(
            reopened
                .get(&entry.path, entry.size, entry.modified)
                .is_some()
        );

        fs::write(&path, br#"{"version":999,"entries":[]}"#).unwrap();
        let mut foreign = MediaCacheStore::new(&path);
        assert!(
            foreign
                .get(&entry.path, entry.size, entry.modified)
                .is_none()
        );
    }

    #[test]
    fn clear_removes_memory_and_disk_file() {
        let dir = TempDir::new("clear");
        let path = dir.file();
        let mut store = MediaCacheStore::new(&path);
        let entry = sample_entry("C:/media/clear.mp4");
        store.put(&entry);
        store.flush().unwrap();
        assert!(path.exists());
        store.clear().unwrap();
        assert!(!path.exists());
        assert!(store.get(&entry.path, entry.size, entry.modified).is_none());
        let mut reopened = MediaCacheStore::new(&path);
        assert!(reopened.is_empty());
        store.put(&entry);
        store.flush().unwrap();
        let mut again = MediaCacheStore::new(&path);
        assert!(again.get(&entry.path, entry.size, entry.modified).is_some());
    }

    #[test]
    fn duplicate_keys_keep_latest_entry_on_load() {
        let dir = TempDir::new("dupes");
        let path = dir.file();
        let now = SystemTime::now();
        let mut older = sample_entry("C:/media/dup.mp4");
        older.partial_blake3 = Some("11".repeat(32));
        older.last_seen = now - Duration::from_secs(10);
        let mut newer = sample_entry("C:/media/dup.mp4");
        newer.partial_blake3 = Some("22".repeat(32));
        newer.last_seen = now - Duration::from_secs(1);
        let payload = MediaCache {
            version: MEDIA_CACHE_VERSION,
            entries: vec![newer.clone(), older],
        };
        fs::write(&path, serde_json::to_vec(&payload).unwrap()).unwrap();

        let mut store = MediaCacheStore::new(&path);
        assert_eq!(store.len(), 1);
        let got = store.get(&newer.path, newer.size, newer.modified).unwrap();
        assert_eq!(got.partial_blake3, newer.partial_blake3);
    }

    #[test]
    fn file_hashes_roundtrip_and_merge_without_losing_metadata() {
        let cache = GlobalCacheGuard::new("hashes");
        let path = PathBuf::from("D:/definitely/missing/report.pdf");
        let size = 777;
        let modified = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        assert!(get_cached_file_hashes(&path, size, modified).is_none());

        let partial = "ab".repeat(32);
        let full = "cd".repeat(32);
        store_cached_file_hashes(&path, size, modified, Some(&partial), None);
        let first = get_cached_file_hashes(&path, size, modified).unwrap();
        assert_eq!(first.partial_blake3.as_deref(), Some(partial.as_str()));
        assert!(first.full_blake3.is_none());
        store_cached_file_hashes(&path, size, modified, None, Some(&full));
        let hashes = get_cached_file_hashes(&path, size, modified).unwrap();
        assert_eq!(hashes.partial_blake3.as_deref(), Some(partial.as_str()));
        assert_eq!(hashes.full_blake3.as_deref(), Some(full.as_str()));
        assert!(get_cached_file_hashes(&path, size + 1, modified).is_none());
        assert!(get_cached_file_hashes(&path, size, modified + Duration::from_secs(1)).is_none());
        assert_eq!(
            get_media_cache(&path, size, modified).unwrap().kind,
            MediaKind::Documents
        );

        let photo_path = PathBuf::from("D:/definitely/missing/photo.png");
        let photo = FileInfo {
            path: photo_path.clone(),
            size: 50,
            modified,
        };
        let meta = PhotoMeta {
            width: 10,
            height: 20,
            format: "PNG".into(),
            dhash: Some(42),
        };
        save_media_cache_entry(MediaCacheEntry::from_photo(&photo, &meta));
        store_cached_file_hashes(&photo_path, photo.size, modified, Some(&partial), None);
        let got = get_media_cache(&photo_path, photo.size, modified).unwrap();
        assert_eq!(got.photo_dhash, Some(42));
        assert_eq!(got.photo_width, 10);
        assert_eq!(got.photo_height, 20);
        assert_eq!(got.partial_blake3.as_deref(), Some(partial.as_str()));

        // Повторное сохранение результата анализа не должно стирать хеши.
        save_media_cache_entry(MediaCacheEntry::from_photo(&photo, &meta));
        let got = get_media_cache(&photo_path, photo.size, modified).unwrap();
        assert_eq!(got.partial_blake3.as_deref(), Some(partial.as_str()));
        assert_eq!(got.photo_dhash, Some(42));

        flush_media_cache().unwrap();
        assert!(cache.path().exists());
        clear_media_cache();
        assert!(!cache.path().exists());
        assert!(get_cached_file_hashes(&path, size, modified).is_none());
    }

    #[test]
    fn photo_analysis_reuses_cached_dhash_without_decoding() {
        let _cache = GlobalCacheGuard::new("photo");
        let path = PathBuf::from("D:/definitely/missing/photo.png");
        let file = FileInfo {
            path: path.clone(),
            size: 1234,
            modified: UNIX_EPOCH + Duration::from_secs(42),
        };
        let mut entry = MediaCacheEntry::new(MediaKind::Photo, path, file.size, file.modified);
        entry.photo_dhash = Some(0xfeed_face_dead_beef);
        entry.photo_width = 640;
        entry.photo_height = 480;
        entry.photo_format = "PNG".into();
        put_media_cache(&entry);

        let outcome = crate::photo::analyze_photos(
            vec![file.clone(), file.clone()],
            &Progress::new(false),
            8,
        );
        assert_eq!(outcome.analyzed, 2);
        assert_eq!(outcome.failed, 0, "{:?}", outcome.errors);
        assert_eq!(outcome.groups.len(), 1);
        let meta = &outcome.groups[0].files[0].meta;
        assert_eq!(meta.width, 640);
        assert_eq!(meta.height, 480);
        assert_eq!(meta.format, "PNG");
        assert_eq!(meta.dhash, Some(0xfeed_face_dead_beef));
    }

    #[test]
    fn music_analysis_reuses_cached_tags_without_reading_file() {
        let _cache = GlobalCacheGuard::new("music");
        let path = PathBuf::from("D:/definitely/missing/track.mp3");
        let file = FileInfo {
            path: path.clone(),
            size: 4096,
            modified: UNIX_EPOCH + Duration::from_secs(43),
        };
        let mut entry = MediaCacheEntry::new(MediaKind::Music, path, file.size, file.modified);
        entry.audio = Some(CachedAudioMeta {
            duration_sec: 200.0,
            bitrate_kbps: 320,
            sample_rate: 44_100,
            channels: 2,
            artist: "Artist".into(),
            title: "Song".into(),
            album: "Album".into(),
            format: "MP3".into(),
        });
        put_media_cache(&entry);

        let outcome = crate::music::analyze_music(
            vec![file.clone(), file.clone()],
            &Progress::new(false),
            2.0,
        );
        assert_eq!(outcome.analyzed, 2);
        assert_eq!(outcome.failed, 0, "{:?}", outcome.errors);
        assert_eq!(outcome.groups.len(), 1);
        let meta = &outcome.groups[0].files[0].meta;
        assert_eq!(meta.artist, "Artist");
        assert_eq!(meta.title, "Song");
        assert_eq!(meta.album, "Album");
        assert_eq!(meta.sample_rate, 44_100);
        assert!(meta.cover.is_none());
    }

    #[test]
    fn video_analysis_reuses_cached_meta_and_frame_hashes() {
        let _cache = GlobalCacheGuard::new("video");
        let path = PathBuf::from("D:/definitely/missing/clip.mp4");
        let file = FileInfo {
            path: path.clone(),
            size: 8192,
            modified: UNIX_EPOCH + Duration::from_secs(44),
        };
        let meta = VideoMeta {
            duration_sec: 33.3,
            width: 1920,
            height: 1080,
            codec: "h264".into(),
            bitrate: 5_000_000,
        };
        let hashes = vec![11_u64, 22, 33, 44];
        let mut entry =
            MediaCacheEntry::new(MediaKind::Video, path.clone(), file.size, file.modified);
        entry.video_meta = Some(meta.clone());
        entry.video_dhash = hashes.clone();
        put_media_cache(&entry);

        let candidate = crate::similar::analyze_video(None, file.clone()).unwrap();
        assert_eq!(candidate.file.path, path);
        assert_eq!(candidate.meta, meta);
        assert_eq!(candidate.hashes, hashes);
    }
}
