//! Поиск дубликатов музыки: точный BLAKE3 и похожие треки по тегам,
//! очищенному имени файла и длительности.
//!
//! Метаданные, обложки и аудиопараметры читает чистый Rust-крейт `lofty`,
//! а для нестандартных/переименованных файлов используется запасной
//! `IMFSourceReader` из Windows Media Foundation. Внешние декодеры и ffmpeg
//! не нужны.

use std::borrow::Cow;
use std::path::Path;

use lofty::prelude::{Accessor, AudioFile, TaggedFileExt};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};

use crate::progress::{Progress, Stage};
use crate::scan::FileInfo;

/// Поддерживаемые расширения вкладки «МУЗЫКА» (в нижнем регистре).
pub const MUSIC_EXTENSIONS: [&str; 10] = [
    "mp3", "flac", "wav", "ogg", "opus", "m4a", "aac", "wma", "alac", "aiff",
];

/// Проверяет расширение без точки и без учёта регистра.
pub fn is_music_extension(extension: &str) -> bool {
    MUSIC_EXTENSIONS
        .iter()
        .any(|known| extension.eq_ignore_ascii_case(known))
}

const LOSSLESS_EXTENSIONS: [&str; 4] = ["flac", "wav", "alac", "aiff"];
const MAX_COVER_BYTES: usize = 24 * 1024 * 1024;
const CANVAS_BG: [u8; 4] = [11, 11, 13, 255];

/// Аудиометаданные, полученные через `lofty`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MusicMeta {
    pub duration_sec: f64,
    /// Аудиобитрейт в kbps (килобитах в секунду).
    pub bitrate_kbps: u32,
    /// Частота дискретизации, Гц.
    pub sample_rate: u32,
    pub channels: u8,
    pub artist: String,
    pub title: String,
    pub album: String,
    /// Встроенная обложка в исходном формате (JPEG/PNG/…), если она есть.
    pub cover: Option<Vec<u8>>,
    /// Расширение/формат в верхнем регистре: MP3, FLAC, M4A…
    pub format: String,
}

impl MusicMeta {
    pub fn format_upper(path: &Path) -> String {
        path.extension()
            .and_then(|extension| extension.to_str())
            .map(|extension| extension.to_ascii_uppercase())
            .unwrap_or_else(|| "AUDIO".to_string())
    }

    pub fn is_lossless(&self) -> bool {
        LOSSLESS_EXTENSIONS
            .iter()
            .any(|extension| self.format.eq_ignore_ascii_case(extension))
    }

    /// Качество: lossless-формат, затем битрейт, частота дискретизации и объём.
    pub fn quality_key(&self, file_size: u64) -> (u8, u32, u32, u64) {
        (
            u8::from(self.is_lossless()),
            self.bitrate_kbps,
            self.sample_rate,
            file_size,
        )
    }

    pub fn sample_rate_khz(&self) -> String {
        if self.sample_rate == 0 {
            "—".to_string()
        } else if self.sample_rate % 1000 == 0 {
            format!("{} кГц", self.sample_rate / 1000)
        } else {
            format!("{:.1} кГц", f64::from(self.sample_rate) / 1000.0)
        }
    }

    pub fn bitrate_label(&self) -> String {
        if self.bitrate_kbps == 0 {
            "—".to_string()
        } else {
            format!("{} kbps", self.bitrate_kbps)
        }
    }

    pub fn channels_label(&self) -> String {
        if self.channels == 0 {
            "—".to_string()
        } else {
            self.channels.to_string()
        }
    }
}

/// Минимальный набор тегов для раскладки по папкам (без чтения обложки).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MusicTags {
    /// Тег «Исполнитель» (artist).
    pub artist: String,
    /// Тег «Альбом» (album).
    pub album: String,
    pub title: String,
}

/// Читает только текстовые теги исполнителя/альбома/названия — без обложки
/// и аудиопараметров. Возвращает `None`, если контейнер или теги не разобраны
/// (тогда раскладка по метаданным использует запасной вариант — имя файла).
pub fn read_music_tags(path: &Path) -> Option<MusicTags> {
    if MusicMeta::format_upper(path).eq_ignore_ascii_case("WMA")
        && let Ok(meta) = read_wma_meta(path)
    {
        return Some(MusicTags {
            artist: meta.artist,
            album: meta.album,
            title: meta.title,
        });
    }
    let tagged = lofty::read_from_path(path).ok()?;
    let tag = tagged.primary_tag().or_else(|| tagged.first_tag())?;
    let read = |value: Option<Cow<'_, str>>| {
        value
            .map(|text| text.trim().to_string())
            .unwrap_or_default()
    };
    Some(MusicTags {
        artist: read(tag.artist()),
        album: read(tag.album()),
        title: read(tag.title()),
    })
}

/// Трек с вычисленным нормализованным ключом.
#[derive(Debug, Clone)]
pub struct MusicCandidate {
    pub file: FileInfo,
    pub meta: MusicMeta,
    /// `artist + title` из тегов либо очищенное имя файла без номера трека.
    pub identity: String,
}

/// Группа версий одного трека.
#[derive(Debug, Clone)]
pub struct MusicGroup {
    pub files: Vec<MusicCandidate>,
    /// Максимальная разница длительности внутри группы, секунд.
    pub max_distance: f64,
}

impl MusicGroup {
    pub fn total_bytes(&self) -> u64 {
        self.files.iter().map(|candidate| candidate.file.size).sum()
    }
}

#[derive(Debug, Default)]
pub struct MusicOutcome {
    pub groups: Vec<MusicGroup>,
    pub analyzed: usize,
    pub failed: usize,
    pub errors: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct MusicPreview {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
    pub meta: MusicMeta,
}

/// Нормализация текста для сравнения: нижний регистр, `ё → е`, только буквы
/// и цифры, одиночные пробелы. Пунктуация и регистр больше не влияют на ключ.
pub fn normalize_identity(text: &str) -> String {
    let mut normalized = String::with_capacity(text.len());
    let mut pending_space = false;
    for character in text.chars().flat_map(char::to_lowercase) {
        let character = match character {
            'ё' => 'е',
            other => other,
        };
        if character.is_alphanumeric() {
            if pending_space && !normalized.is_empty() {
                normalized.push(' ');
            }
            pending_space = false;
            normalized.push(character);
        } else if character.is_whitespace() || character == '-' || character == '_' {
            pending_space = true;
        } else if character == '\'' || character == '’' || character == '`' {
            // Апострофы не разделяют слово: «Don't» и «Dont» совпадают.
        } else {
            pending_space = true;
        }
    }
    normalized
}

/// Убирает ведущий номер трека: `01. `, `01 - `, `1) `, `[02] `, `(3) `.
/// Само название не обрезается, если после цифр нет разделителя.
pub fn strip_track_prefix(file_stem: &str) -> &str {
    let trimmed = file_stem.trim();
    let mut characters = trimmed.char_indices().peekable();
    let first = characters.peek().map(|(_, character)| *character);

    // Вариант в скобках: [01] Song / (01) Song.
    if matches!(first, Some('[') | Some('(')) {
        let opening = first.expect("проверено выше");
        let closing = if opening == '[' { ']' } else { ')' };
        if let Some(close_offset) = trimmed.find(closing) {
            let inner = &trimmed[opening.len_utf8()..close_offset];
            if !inner.is_empty() && inner.chars().all(|character| character.is_ascii_digit()) {
                let rest = trimmed[close_offset + closing.len_utf8()..]
                    .trim_start_matches([' ', '.', '-', '_', ':', '—', '–']);
                if !rest.is_empty() {
                    return rest.trim();
                }
            }
        }
    }

    let mut digit_end = 0;
    for (offset, character) in trimmed.char_indices() {
        if character.is_ascii_digit() {
            digit_end = offset + character.len_utf8();
        } else {
            break;
        }
    }
    if digit_end == 0 {
        return trimmed;
    }
    let after_digits = &trimmed[digit_end..];
    let rest = after_digits.trim_start_matches([' ', '.', '-', '_', ')', ']', ':', '—', '–']);
    if rest.len() < after_digits.len() && !rest.is_empty() {
        rest.trim()
    } else {
        trimmed
    }
}

/// Ключ сходства: нормализованные `Artist + Title`, а при отсутствии любого
/// из тегов — очищенное от номера трека имя файла без расширения.
pub fn track_identity(meta: &MusicMeta, path: &Path) -> String {
    let artist = normalize_identity(&meta.artist);
    let title = normalize_identity(&meta.title);
    if !artist.is_empty() && !title.is_empty() {
        return format!("tag:{artist}|{title}");
    }
    let stem = path
        .file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or_default();
    let cleaned = normalize_identity(strip_track_prefix(stem));
    if cleaned.is_empty() {
        String::new()
    } else {
        format!("file:{cleaned}")
    }
}

/// Метаданные, восстановленные запасным парсером, когда `lofty` не смог
/// разобрать контейнер или теги. Имя трека берётся из имени файла.
pub fn fallback_music_meta(
    path: &Path,
    duration_sec: f64,
    bitrate_kbps: u32,
    sample_rate: u32,
    channels: u8,
) -> MusicMeta {
    let title = path
        .file_stem()
        .map(|stem| stem.to_string_lossy().trim().to_string())
        .unwrap_or_default();
    MusicMeta {
        duration_sec,
        bitrate_kbps,
        sample_rate,
        channels,
        artist: String::new(),
        title,
        album: String::new(),
        cover: None,
        format: MusicMeta::format_upper(path),
    }
}

/// Читает метаданные, теги и обложку через `lofty`. При ошибке разбора
/// автоматически пробует Windows Media Foundation, а при её недоступности
/// возвращает ошибку только для режима похожих треков: точные дубликаты
/// сравниваются по размеру и BLAKE3 независимо от метаданных.
pub fn read_music_meta(path: &Path) -> Result<MusicMeta, String> {
    read_music_meta_with(path, |reason| {
        #[cfg(windows)]
        {
            let probe = crate::winmedia::probe_audio(path).map_err(|error| {
                format!("{reason}; запасной разбор Media Foundation не удался: {error}")
            })?;
            Ok(fallback_music_meta(
                path,
                probe.duration_sec,
                probe.bitrate_kbps,
                probe.sample_rate,
                probe.channels,
            ))
        }
        #[cfg(not(windows))]
        {
            Err(format!(
                "{reason}; Windows Media Foundation недоступна на этой платформе"
            ))
        }
    })
}

fn read_music_meta_with(
    path: &Path,
    fallback: impl FnOnce(&str) -> Result<MusicMeta, String>,
) -> Result<MusicMeta, String> {
    // `lofty` не разбирает ASF/WMA. Для этого расширения используется
    // небольшой встроенный ASF-парсер: длительность, поток, теги и обложка.
    if MusicMeta::format_upper(path).eq_ignore_ascii_case("WMA") {
        if let Ok(meta) = read_wma_meta(path) {
            return Ok(meta);
        }
    }
    let tagged = match lofty::read_from_path(path) {
        Ok(tagged) => tagged,
        Err(error) => {
            let reason = format!("lofty не смог прочитать аудиофайл: {error}");
            return fallback(&reason);
        }
    };
    let properties = tagged.properties();
    let duration_sec = properties.duration().as_secs_f64();
    let bitrate_kbps = properties
        .audio_bitrate()
        .or_else(|| properties.overall_bitrate())
        .unwrap_or(0);
    let sample_rate = properties.sample_rate().unwrap_or(0);
    let channels = properties.channels().unwrap_or(0);

    let tag = tagged.primary_tag().or_else(|| tagged.first_tag());
    let (artist, title, album, cover) = if let Some(tag) = tag {
        let artist = tag
            .artist()
            .map(|value: Cow<'_, str>| value.trim().to_string())
            .unwrap_or_default();
        let title = tag
            .title()
            .map(|value: Cow<'_, str>| value.trim().to_string())
            .unwrap_or_default();
        let album = tag
            .album()
            .map(|value: Cow<'_, str>| value.trim().to_string())
            .unwrap_or_default();
        let pictures = tag.pictures();
        let picture = pictures
            .iter()
            .find(|picture| picture.pic_type() == lofty::picture::PictureType::CoverFront)
            .or_else(|| pictures.first());
        let cover = picture
            .map(|picture| picture.data())
            .filter(|data| !data.is_empty() && data.len() <= MAX_COVER_BYTES)
            .map(<[u8]>::to_vec);
        (artist, title, album, cover)
    } else {
        (String::new(), String::new(), String::new(), None)
    };

    Ok(MusicMeta {
        duration_sec,
        bitrate_kbps,
        sample_rate,
        channels,
        artist,
        title,
        album,
        cover,
        format: MusicMeta::format_upper(path),
    })
}

const ASF_HEADER_OBJECT: [u8; 16] = [
    0x30, 0x26, 0xB2, 0x75, 0x8E, 0x66, 0xCF, 0x11, 0xA6, 0xD9, 0x00, 0xAA, 0x00, 0x62, 0xCE, 0x6C,
];
const ASF_FILE_PROPERTIES: [u8; 16] = [
    0xA1, 0xDC, 0xAB, 0x8C, 0x47, 0xA9, 0xCF, 0x11, 0x8E, 0xE4, 0x00, 0xC0, 0x0C, 0x20, 0x53, 0x65,
];
const ASF_STREAM_PROPERTIES: [u8; 16] = [
    0x91, 0x07, 0xDC, 0xB7, 0xB7, 0xA9, 0xCF, 0x11, 0x8E, 0xE6, 0x00, 0xC0, 0x0C, 0x20, 0x53, 0x65,
];
const ASF_CONTENT_DESCRIPTION: [u8; 16] = [
    0x33, 0x26, 0xB2, 0x75, 0x8E, 0x66, 0xCF, 0x11, 0xA6, 0xD9, 0x00, 0xAA, 0x00, 0x62, 0xCE, 0x6C,
];
const ASF_EXTENDED_CONTENT_DESCRIPTION: [u8; 16] = [
    0x40, 0xA4, 0xD0, 0xD2, 0x07, 0xE3, 0xD2, 0x11, 0x97, 0xF0, 0x00, 0xA0, 0xC9, 0x5E, 0xA8, 0x50,
];
const ASF_AUDIO_MEDIA: [u8; 16] = [
    0x40, 0x9E, 0x69, 0xF8, 0x4D, 0x5B, 0xCF, 0x11, 0xA8, 0xFD, 0x00, 0x80, 0x5F, 0x5C, 0x44, 0x2B,
];

fn read_u16_le(bytes: &[u8], offset: usize) -> Option<u16> {
    Some(u16::from_le_bytes(
        bytes.get(offset..offset + 2)?.try_into().ok()?,
    ))
}

fn read_u32_le(bytes: &[u8], offset: usize) -> Option<u32> {
    Some(u32::from_le_bytes(
        bytes.get(offset..offset + 4)?.try_into().ok()?,
    ))
}

fn read_u64_le(bytes: &[u8], offset: usize) -> Option<u64> {
    Some(u64::from_le_bytes(
        bytes.get(offset..offset + 8)?.try_into().ok()?,
    ))
}

fn decode_utf16le(bytes: &[u8]) -> String {
    let units: Vec<u16> = bytes
        .chunks_exact(2)
        .map(|chunk| u16::from_le_bytes([chunk[0], chunk[1]]))
        .take_while(|unit| *unit != 0)
        .collect();
    String::from_utf16_lossy(&units).trim().to_string()
}

fn skip_utf16z(bytes: &[u8], mut offset: usize) -> usize {
    while offset + 1 < bytes.len() {
        if bytes[offset] == 0 && bytes[offset + 1] == 0 {
            return offset + 2;
        }
        offset += 2;
    }
    bytes.len()
}

fn parse_wm_picture(data: &[u8]) -> Option<Vec<u8>> {
    // WM_PICTURE: type (1), data length (4), MIME (UTF-16LE, NUL), description
    // (UTF-16LE, NUL), затем двоичные данные изображения.
    let data_length = read_u32_le(data, 1)? as usize;
    let mime_end = skip_utf16z(data, 5);
    let description_end = skip_utf16z(data, mime_end);
    let picture = data.get(description_end..description_end.checked_add(data_length)?)?;
    (!picture.is_empty() && picture.len() <= MAX_COVER_BYTES).then(|| picture.to_vec())
}

#[derive(Default)]
struct WmaFields {
    duration_sec: f64,
    bitrate_kbps: u32,
    sample_rate: u32,
    channels: u8,
    artist: String,
    title: String,
    album: String,
    cover: Option<Vec<u8>>,
}

fn parse_wma_bytes(bytes: &[u8]) -> Result<WmaFields, String> {
    let header_size =
        read_u64_le(bytes, 16).ok_or_else(|| "WMA: файл слишком короткий".to_string())? as usize;
    let object_count =
        read_u32_le(bytes, 24).ok_or_else(|| "WMA: нет заголовка ASF".to_string())?;
    if bytes.get(..16) != Some(ASF_HEADER_OBJECT.as_slice()) || header_size > bytes.len() {
        return Err("WMA: некорректный заголовок ASF".to_string());
    }
    let header_end = header_size;
    let mut offset = 30_usize;
    let mut fields = WmaFields::default();
    let mut play_duration = 0_u64;
    let mut preroll_ms = 0_u64;

    for _ in 0..object_count {
        if offset + 24 > header_end {
            break;
        }
        let guid = &bytes[offset..offset + 16];
        let size = read_u64_le(bytes, offset + 16).unwrap_or(0) as usize;
        if size < 24 || offset.saturating_add(size) > header_end {
            break;
        }
        let payload = &bytes[offset + 24..offset + size];
        if guid == ASF_FILE_PROPERTIES {
            play_duration = read_u64_le(payload, 40).unwrap_or(0);
            preroll_ms = read_u64_le(payload, 56).unwrap_or(0);
            fields.bitrate_kbps = read_u32_le(payload, 76).unwrap_or(0) / 1000;
        } else if guid == ASF_STREAM_PROPERTIES {
            let is_audio = payload.get(..16) == Some(ASF_AUDIO_MEDIA.as_slice());
            let type_length = read_u32_le(payload, 40).unwrap_or(0) as usize;
            if is_audio {
                let type_data = payload.get(54..54usize.saturating_add(type_length));
                if let Some(type_data) = type_data {
                    if fields.channels == 0 {
                        fields.channels = read_u16_le(type_data, 2).unwrap_or(0) as u8;
                        fields.sample_rate = read_u32_le(type_data, 4).unwrap_or(0);
                        let avg_bytes = read_u32_le(type_data, 8).unwrap_or(0);
                        if avg_bytes > 0 {
                            fields.bitrate_kbps = avg_bytes.saturating_mul(8) / 1000;
                        }
                    }
                }
            }
        } else if guid == ASF_CONTENT_DESCRIPTION {
            let lengths: Vec<usize> = (0..5)
                .filter_map(|index| read_u16_le(payload, index * 2).map(usize::from))
                .collect();
            if lengths.len() == 5 {
                let mut position = 10_usize;
                let mut values = Vec::new();
                for length in lengths {
                    let value = payload
                        .get(position..position.saturating_add(length))
                        .map(decode_utf16le)
                        .unwrap_or_default();
                    values.push(value);
                    position = position.saturating_add(length);
                }
                if let Some(title) = values.first().filter(|value| !value.is_empty()) {
                    fields.title = title.clone();
                }
                if let Some(author) = values.get(1).filter(|value| !value.is_empty()) {
                    fields.artist = author.clone();
                }
            }
        } else if guid == ASF_EXTENDED_CONTENT_DESCRIPTION {
            parse_wma_extended(payload, &mut fields);
        }
        offset = offset.saturating_add(size);
    }

    fields.duration_sec =
        (play_duration as f64 / 10_000_000.0 - preroll_ms as f64 / 1000.0).max(0.0);
    if fields.duration_sec <= 0.0 {
        return Err("WMA: не удалось определить длительность".to_string());
    }
    Ok(fields)
}

fn parse_wma_extended(payload: &[u8], fields: &mut WmaFields) {
    let Some(count) = read_u16_le(payload, 0) else {
        return;
    };
    let mut offset = 2_usize;
    for _ in 0..count {
        let Some(name_length) = read_u16_le(payload, offset).map(usize::from) else {
            break;
        };
        offset += 2;
        let Some(name_bytes) = payload.get(offset..offset.saturating_add(name_length)) else {
            break;
        };
        let name = decode_utf16le(name_bytes);
        offset = offset.saturating_add(name_length);
        let Some(value_type) = read_u16_le(payload, offset) else {
            break;
        };
        let Some(value_length) = read_u16_le(payload, offset + 2).map(usize::from) else {
            break;
        };
        offset += 4;
        let Some(value) = payload.get(offset..offset.saturating_add(value_length)) else {
            break;
        };
        offset = offset.saturating_add(value_length);
        let text = || {
            if value_type == 0 {
                decode_utf16le(value)
            } else {
                String::new()
            }
        };
        if name.eq_ignore_ascii_case("WM/AlbumTitle") {
            let album = text();
            if !album.is_empty() {
                fields.album = album;
            }
        } else if name.eq_ignore_ascii_case("WM/AlbumArtist") && fields.artist.is_empty() {
            let artist = text();
            if !artist.is_empty() {
                fields.artist = artist;
            }
        } else if name.eq_ignore_ascii_case("WM/Picture")
            && value_type == 1
            && fields.cover.is_none()
        {
            fields.cover = parse_wm_picture(value);
        }
    }
}

/// Минимальный автономный ASF/WMA-парсер для форматов, которые не покрывает
/// `lofty`. Читает только заголовок файла, не декодируя звук.
pub fn read_wma_meta(path: &Path) -> Result<MusicMeta, String> {
    let bytes = std::fs::read(path).map_err(|error| format!("не удалось открыть WMA: {error}"))?;
    let fields = parse_wma_bytes(&bytes)?;
    Ok(MusicMeta {
        duration_sec: fields.duration_sec,
        bitrate_kbps: fields.bitrate_kbps,
        sample_rate: fields.sample_rate,
        channels: fields.channels,
        artist: fields.artist,
        title: fields.title,
        album: fields.album,
        cover: fields.cover,
        format: "WMA".to_string(),
    })
}

fn analyze_one(file: &FileInfo) -> Result<MusicCandidate, String> {
    let (meta, from_cache) =
        match crate::session::get_media_cache(&file.path, file.size, file.modified)
            .and_then(|entry| entry.audio)
        {
            Some(audio) => (audio.to_music_meta(), true),
            None => (read_music_meta(&file.path)?, false),
        };
    if !meta.duration_sec.is_finite() || meta.duration_sec <= 0.0 {
        return Err("не удалось определить длительность трека".to_string());
    }
    let identity = track_identity(&meta, &file.path);
    if identity.is_empty() {
        return Err("не удалось определить имя трека".to_string());
    }
    if !from_cache {
        crate::session::save_media_cache_entry(crate::session::MediaCacheEntry::from_music(
            file, &meta,
        ));
    }
    Ok(MusicCandidate {
        file: file.clone(),
        meta,
        identity,
    })
}

/// Анализирует аудиофайлы параллельно и собирает похожие треки.
pub fn analyze_music(
    files: Vec<FileInfo>,
    progress: &Progress,
    tolerance_sec: f64,
) -> MusicOutcome {
    if progress.is_cancelled() {
        return MusicOutcome::default();
    }
    let total_files = files.len() as u64;
    let total_bytes = files
        .iter()
        .fold(0_u64, |sum, file| sum.saturating_add(file.size));
    progress.begin_stage(Stage::Similar, Some(total_files), Some(total_bytes));

    let results: Vec<Result<MusicCandidate, String>> = files
        .into_par_iter()
        .map(|file| {
            if progress.is_cancelled() {
                return Err("операция отменена".to_string());
            }
            let result =
                analyze_one(&file).map_err(|error| format!("{}: {error}", file.path.display()));
            progress.add_file();
            progress.add_bytes(file.size);
            result
        })
        .collect();
    let _ = crate::session::flush_media_cache();
    if progress.is_cancelled() {
        return MusicOutcome::default();
    }

    let analyzed = results.len();
    let mut candidates = Vec::new();
    let mut failed = 0_usize;
    let mut errors = Vec::new();
    for result in results {
        match result {
            Ok(candidate) => candidates.push(candidate),
            Err(error) => {
                failed += 1;
                errors.push(error);
            }
        }
    }
    let groups = build_music_groups(candidates, tolerance_sec);
    MusicOutcome {
        groups,
        analyzed,
        failed,
        errors,
    }
}

/// Группирует треки с одинаковым нормализованным ключом и близкой
/// длительностью. Как и для фото, используется complete linkage: новый трек
/// должен уложиться в допуск с каждым участником будущей группы.
pub fn build_music_groups(
    mut candidates: Vec<MusicCandidate>,
    tolerance_sec: f64,
) -> Vec<MusicGroup> {
    let tolerance = tolerance_sec.abs();
    candidates.sort_unstable_by(|left, right| left.file.path.cmp(&right.file.path));

    let mut buckets: Vec<Vec<MusicCandidate>> = Vec::new();
    for candidate in candidates {
        if candidate.identity.is_empty()
            || !candidate.meta.duration_sec.is_finite()
            || candidate.meta.duration_sec <= 0.0
        {
            continue;
        }
        let mut placed = false;
        for bucket in &mut buckets {
            let compatible = bucket.iter().all(|member| {
                member.identity == candidate.identity
                    && (member.meta.duration_sec - candidate.meta.duration_sec).abs()
                        <= tolerance + f64::EPSILON
            });
            if compatible {
                bucket.push(candidate.clone());
                placed = true;
                break;
            }
        }
        if !placed {
            buckets.push(vec![candidate]);
        }
    }

    let mut groups: Vec<MusicGroup> = buckets
        .into_iter()
        .filter(|bucket| bucket.len() >= 2)
        .map(|files| {
            let mut max_distance = 0.0_f64;
            for (index, left) in files.iter().enumerate() {
                for right in files.iter().skip(index + 1) {
                    max_distance =
                        max_distance.max((left.meta.duration_sec - right.meta.duration_sec).abs());
                }
            }
            MusicGroup {
                files,
                max_distance,
            }
        })
        .collect();
    groups.sort_unstable_by(|left, right| {
        right
            .total_bytes()
            .cmp(&left.total_bytes())
            .then_with(|| left.files[0].file.path.cmp(&right.files[0].file.path))
    });
    groups
}

/// Лучшее качество: lossless-формат, затем битрейт, частота и объём.
pub fn best_music_quality_index(group: &MusicGroup) -> Option<usize> {
    group
        .files
        .iter()
        .enumerate()
        .max_by(|(_, left), (_, right)| {
            left.meta
                .quality_key(left.file.size)
                .cmp(&right.meta.quality_key(right.file.size))
                .then_with(|| right.file.path.cmp(&left.file.path))
        })
        .map(|(index, _)| index)
}

/// Загружает обложку трека либо рисует стилизованную оккультную заглушку.
pub fn load_music_preview(path: &Path, width: u32, height: u32) -> Result<MusicPreview, String> {
    if width == 0 || height == 0 {
        return Err("некорректный размер превью".to_string());
    }
    let meta = read_music_meta(path)?;
    let canvas = if let Some(cover) = &meta.cover {
        match decode_cover(cover) {
            Some(image) => fit_cover_on_canvas(&image, width, height),
            None => occult_placeholder(width, height),
        }
    } else {
        occult_placeholder(width, height)
    };
    Ok(MusicPreview {
        width,
        height,
        rgba: canvas.into_raw(),
        meta,
    })
}

fn decode_cover(cover: &[u8]) -> Option<image::DynamicImage> {
    let reader = image::ImageReader::new(std::io::Cursor::new(cover))
        .with_guessed_format()
        .ok()?;
    reader.decode().ok()
}

fn fit_cover_on_canvas(
    image: &image::DynamicImage,
    canvas_width: u32,
    canvas_height: u32,
) -> image::RgbaImage {
    let square = canvas_width.min(canvas_height);
    let rgba = image.to_rgba8();
    let resized =
        image::imageops::resize(&rgba, square, square, image::imageops::FilterType::Triangle);
    let mut canvas =
        image::RgbaImage::from_pixel(canvas_width, canvas_height, image::Rgba(CANVAS_BG));
    image::imageops::overlay(
        &mut canvas,
        &resized,
        i64::from((canvas_width - square) / 2),
        i64::from((canvas_height - square) / 2),
    );
    canvas
}

/// Оккультная заглушка: фон, кольца, пентаграмма и диагональный клинок.
pub fn occult_placeholder(width: u32, height: u32) -> image::RgbaImage {
    let mut canvas = image::RgbaImage::from_pixel(width, height, image::Rgba(CANVAS_BG));
    let side = width.min(height) as f32;
    let center = (width as f32 / 2.0, height as f32 / 2.0);
    let radius = side * 0.34;

    // Едва заметный кровавый ореол вокруг центра.
    for y in 0..height {
        for x in 0..width {
            let distance = ((x as f32 - center.0).powi(2) + (y as f32 - center.1).powi(2)).sqrt();
            let glow = (1.0 - distance / (side * 0.55)).clamp(0.0, 1.0);
            let pixel = image::Rgba([
                11_u8.saturating_add((42.0 * glow * glow) as u8),
                11,
                13_u8.saturating_add((8.0 * glow) as u8),
                255,
            ]);
            canvas.put_pixel(x, y, pixel);
        }
    }

    let mut draw = |x: f32, y: f32, color: [u8; 4]| {
        let px = x.round() as i32;
        let py = y.round() as i32;
        for dy in -1..=1 {
            for dx in -1..=1 {
                let nx = px + dx;
                let ny = py + dy;
                if nx >= 0 && ny >= 0 && nx < width as i32 && ny < height as i32 {
                    let old = *canvas.get_pixel(nx as u32, ny as u32);
                    let alpha = if dx == 0 && dy == 0 { 1.0 } else { 0.35 };
                    canvas.put_pixel(
                        nx as u32,
                        ny as u32,
                        image::Rgba([
                            (f32::from(old[0]) * (1.0 - alpha) + f32::from(color[0]) * alpha) as u8,
                            (f32::from(old[1]) * (1.0 - alpha) + f32::from(color[1]) * alpha) as u8,
                            (f32::from(old[2]) * (1.0 - alpha) + f32::from(color[2]) * alpha) as u8,
                            255,
                        ]),
                    );
                }
            }
        }
    };

    let mut circle = |radius: f32, color: [u8; 4]| {
        let steps = (radius * 8.0) as usize;
        for step in 0..steps {
            let angle = std::f32::consts::TAU * step as f32 / steps as f32;
            draw(
                center.0 + angle.cos() * radius,
                center.1 + angle.sin() * radius,
                color,
            );
        }
    };
    circle(radius * 1.18, [72, 72, 84, 255]);
    circle(radius, [229, 9, 20, 255]);
    circle(radius * 0.88, [104, 22, 27, 255]);

    let mut points = Vec::new();
    for index in 0..5 {
        let angle = -std::f32::consts::FRAC_PI_2 + std::f32::consts::TAU * index as f32 / 5.0;
        points.push((
            center.0 + angle.cos() * radius * 0.88,
            center.1 + angle.sin() * radius * 0.88,
        ));
    }
    for index in 0..5 {
        let start = points[index];
        let end = points[(index + 2) % 5];
        let steps = (side * 0.5) as usize;
        for step in 0..=steps {
            let t = step as f32 / steps as f32;
            draw(
                start.0 + (end.0 - start.0) * t,
                start.1 + (end.1 - start.1) * t,
                [229, 9, 20, 255],
            );
        }
    }

    // Клинок наискось под пентаграммой — фирменный знак интерфейса.
    let blade_start = (center.0 - side * 0.31, center.1 + side * 0.36);
    let blade_end = (center.0 + side * 0.31, center.1 - side * 0.36);
    let steps = (side * 0.9) as usize;
    for step in 0..=steps {
        let t = step as f32 / steps as f32;
        let width_offset = side * 0.023 * (1.0 - t).sqrt();
        for shift in [-width_offset, 0.0, width_offset] {
            draw(
                blade_start.0 + (blade_end.0 - blade_start.0) * t + shift,
                blade_start.1 + (blade_end.1 - blade_start.1) * t - shift * 0.35,
                [238, 238, 244, 255],
            );
        }
    }
    canvas
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::time::{Duration, UNIX_EPOCH};

    #[allow(clippy::too_many_arguments)]
    fn candidate(
        name: &str,
        size: u64,
        format: &str,
        bitrate: u32,
        sample_rate: u32,
        duration: f64,
        artist: &str,
        title: &str,
    ) -> MusicCandidate {
        let path = PathBuf::from(name);
        let meta = MusicMeta {
            duration_sec: duration,
            bitrate_kbps: bitrate,
            sample_rate,
            channels: 2,
            artist: artist.into(),
            title: title.into(),
            album: String::new(),
            cover: None,
            format: format.into(),
        };
        let identity = track_identity(&meta, &path);
        MusicCandidate {
            file: FileInfo {
                path,
                size,
                modified: UNIX_EPOCH + Duration::from_secs(1),
            },
            meta,
            identity,
        }
    }

    #[test]
    fn track_prefix_and_text_are_normalized() {
        assert_eq!(strip_track_prefix("01. Artist - Song"), "Artist - Song");
        assert_eq!(strip_track_prefix("02 - Song"), "Song");
        assert_eq!(strip_track_prefix("[03] Song"), "Song");
        assert_eq!(strip_track_prefix("24K Magic"), "24K Magic");
        assert_eq!(
            normalize_identity("  DON'T  Stop — Ёлка! "),
            "dont stop елка"
        );
    }

    #[test]
    fn tagged_and_filename_versions_find_each_other() {
        let meta = MusicMeta {
            duration_sec: 180.0,
            bitrate_kbps: 320,
            sample_rate: 44_100,
            channels: 2,
            artist: "Artist".into(),
            title: "Song".into(),
            album: String::new(),
            cover: None,
            format: "MP3".into(),
        };
        assert_eq!(
            track_identity(&meta, Path::new("anything.mp3")),
            "tag:artist|song"
        );
        let no_tag = MusicMeta {
            artist: String::new(),
            title: String::new(),
            ..meta
        };
        assert_eq!(
            track_identity(&no_tag, Path::new("07. Artist - Song.mp3")),
            "file:artist song"
        );
    }

    #[test]
    fn similar_music_groups_need_same_identity_and_close_duration() {
        let groups = build_music_groups(
            vec![
                candidate("a.flac", 5000, "FLAC", 900, 44_100, 180.0, "Artist", "Song"),
                candidate("b.mp3", 1000, "MP3", 128, 44_100, 181.5, " artist ", "SONG"),
                candidate("c.mp3", 1000, "MP3", 128, 44_100, 183.0, "Artist", "Song"),
                candidate("d.mp3", 1000, "MP3", 128, 44_100, 180.0, "Other", "Song"),
            ],
            2.0,
        );
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].files.len(), 2);
        assert_eq!(best_music_quality_index(&groups[0]), Some(0));
    }

    #[test]
    fn lossless_quality_beats_higher_bitrate_lossy() {
        let group = MusicGroup {
            files: vec![
                candidate("a.mp3", 9000, "MP3", 320, 48_000, 180.0, "A", "B"),
                candidate("b.flac", 5000, "FLAC", 1500, 96_000, 180.0, "A", "B"),
                candidate("c.wav", 6000, "WAV", 1400, 44_100, 180.0, "A", "B"),
            ],
            max_distance: 0.0,
        };
        assert_eq!(best_music_quality_index(&group), Some(1));
    }

    #[test]
    fn placeholder_has_expected_dimensions_and_visible_ink() {
        let image = occult_placeholder(200, 200);
        assert_eq!(image.dimensions(), (200, 200));
        let bright = image
            .pixels()
            .filter(|pixel| pixel[0] > 180 && pixel[2] > 150)
            .count();
        assert!(
            bright > 20,
            "blade/ink should be visible on the placeholder"
        );
    }

    fn utf16z(text: &str) -> Vec<u8> {
        let mut bytes: Vec<u8> = text.encode_utf16().flat_map(u16::to_le_bytes).collect();
        bytes.extend([0, 0]);
        bytes
    }

    fn asf_object(guid: &[u8; 16], payload: &[u8]) -> Vec<u8> {
        let mut object = Vec::new();
        object.extend(guid);
        object.extend(((payload.len() + 24) as u64).to_le_bytes());
        object.extend(payload);
        object
    }

    #[test]
    fn embedded_wma_parser_reads_duration_stream_tags_album_and_cover() {
        let mut file_properties = vec![0_u8; 80];
        file_properties[40..48].copy_from_slice(&200_000_000_u64.to_le_bytes());
        file_properties[56..64].copy_from_slice(&500_u64.to_le_bytes());
        file_properties[76..80].copy_from_slice(&320_000_u32.to_le_bytes());

        let mut stream_properties = vec![0_u8; 72];
        stream_properties[..16].copy_from_slice(&ASF_AUDIO_MEDIA);
        stream_properties[40..44].copy_from_slice(&18_u32.to_le_bytes());
        let mut wave_format = vec![0_u8; 18];
        wave_format[0..2].copy_from_slice(&0x0161_u16.to_le_bytes());
        wave_format[2..4].copy_from_slice(&2_u16.to_le_bytes());
        wave_format[4..8].copy_from_slice(&44_100_u32.to_le_bytes());
        wave_format[8..12].copy_from_slice(&16_000_u32.to_le_bytes());
        stream_properties[54..72].copy_from_slice(&wave_format);

        let title = utf16z("WMA Song");
        let artist = utf16z("WMA Artist");
        let mut content = Vec::new();
        for length in [title.len(), artist.len(), 0, 0, 0] {
            content.extend((length as u16).to_le_bytes());
        }
        content.extend(&title);
        content.extend(&artist);

        let mut extended = 2_u16.to_le_bytes().to_vec();
        let album_name = utf16z("WM/AlbumTitle");
        let album_value = utf16z("WMA Album");
        extended.extend((album_name.len() as u16).to_le_bytes());
        extended.extend(&album_name);
        extended.extend(0_u16.to_le_bytes()); // Unicode string
        extended.extend((album_value.len() as u16).to_le_bytes());
        extended.extend(&album_value);
        let picture_name = utf16z("WM/Picture");
        let mut picture = vec![3_u8];
        let fake_jpeg = [0xFF_u8, 0xD8, 0xFF, 0xD9];
        picture.extend((fake_jpeg.len() as u32).to_le_bytes());
        picture.extend(utf16z("image/jpeg"));
        picture.extend(utf16z(""));
        picture.extend(fake_jpeg);
        extended.extend((picture_name.len() as u16).to_le_bytes());
        extended.extend(&picture_name);
        extended.extend(1_u16.to_le_bytes()); // byte array
        extended.extend((picture.len() as u16).to_le_bytes());
        extended.extend(&picture);

        let objects = [
            asf_object(&ASF_FILE_PROPERTIES, &file_properties),
            asf_object(&ASF_STREAM_PROPERTIES, &stream_properties),
            asf_object(&ASF_CONTENT_DESCRIPTION, &content),
            asf_object(&ASF_EXTENDED_CONTENT_DESCRIPTION, &extended),
        ];
        let header_size = 30 + objects.iter().map(Vec::len).sum::<usize>();
        let mut bytes = Vec::new();
        bytes.extend(ASF_HEADER_OBJECT);
        bytes.extend((header_size as u64).to_le_bytes());
        bytes.extend((objects.len() as u32).to_le_bytes());
        bytes.extend([1, 2]);
        for object in &objects {
            bytes.extend(object);
        }

        let fields = parse_wma_bytes(&bytes).unwrap();
        assert!((fields.duration_sec - 19.5).abs() < 1e-6);
        assert_eq!(fields.bitrate_kbps, 128);
        assert_eq!(fields.sample_rate, 44_100);
        assert_eq!(fields.channels, 2);
        assert_eq!(fields.title, "WMA Song");
        assert_eq!(fields.artist, "WMA Artist");
        assert_eq!(fields.album, "WMA Album");
        assert_eq!(fields.cover, Some(vec![0xFF, 0xD8, 0xFF, 0xD9]));
    }

    #[test]
    fn lofty_failure_uses_fallback_metadata_with_file_stem_title() {
        let path = Path::new(r"C:\Music\Renamed Radio Edit.mp3");
        let mut fallback_called = false;
        let meta = read_music_meta_with(path, |reason| {
            fallback_called = true;
            assert!(reason.starts_with("lofty не смог прочитать аудиофайл"));
            Ok(fallback_music_meta(path, 187.25, 256, 48_000, 2))
        })
        .unwrap();
        assert!(fallback_called);
        assert_eq!(meta.title, "Renamed Radio Edit");
        assert_eq!(meta.artist, "");
        assert_eq!(meta.format, "MP3");
        assert!((meta.duration_sec - 187.25).abs() < f64::EPSILON);
        assert_eq!(meta.bitrate_kbps, 256);
        assert_eq!(meta.sample_rate, 48_000);
        assert_eq!(meta.channels, 2);
    }

    #[test]
    fn unreadable_audio_still_has_identical_blake3_for_exact_mode() {
        let dir = std::env::temp_dir().join(format!(
            "vc_music_fallback_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let original = dir.join("renamed-original.mp3");
        let copy = dir.join("renamed-copy.mp3");
        // Сигнатура MP4 с расширением .mp3 и без валидных ID3-тегов: lofty
        // завершится ошибкой, но побайтовые копии обязаны совпасть по BLAKE3.
        let bytes = b"\x00\x00\x00\x18ftypmp42\x00\x00\x00\x00mp42isom\xff\xfb\x90\x64broken";
        std::fs::write(&original, bytes).unwrap();
        std::fs::copy(&original, &copy).unwrap();

        let failed = read_music_meta_with(&original, |reason| {
            Err(format!("{reason}; Media Foundation недоступна"))
        });
        assert!(failed.is_err());

        let original_hash = crate::hash::hash_full(&original, bytes.len() as u64).unwrap();
        let copy_hash = crate::hash::hash_full(&copy, bytes.len() as u64).unwrap();
        assert_eq!(original_hash, copy_hash);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(windows)]
    #[test]
    fn windows_media_foundation_fallback_decodes_renamed_pcm_fixture() {
        fn pcm_wav(sample_rate: u32, seconds: u32) -> Vec<u8> {
            let data_len = sample_rate * seconds * 2 * 2;
            let mut wav = Vec::with_capacity(44 + data_len as usize);
            wav.extend(b"RIFF");
            wav.extend((36 + data_len).to_le_bytes());
            wav.extend(b"WAVEfmt ");
            wav.extend(16_u32.to_le_bytes());
            wav.extend(1_u16.to_le_bytes());
            wav.extend(2_u16.to_le_bytes());
            wav.extend(sample_rate.to_le_bytes());
            wav.extend((sample_rate * 4).to_le_bytes());
            wav.extend(4_u16.to_le_bytes());
            wav.extend(16_u16.to_le_bytes());
            wav.extend(b"data");
            wav.extend(data_len.to_le_bytes());
            wav.resize(44 + data_len as usize, 0);
            wav
        }

        let dir = std::env::temp_dir().join(format!(
            "vc_mf_audio_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        // Корректный PCM WAV с расширением .mp3: lofty выбирает MPEG-парсер
        // по расширению и падает, а Media Foundation определяет контейнер по
        // содержимому и читает длительность/поток.
        let path = dir.join("Renamed PCM Track.mp3");
        std::fs::write(&path, pcm_wav(8000, 2)).unwrap();
        let meta = read_music_meta(&path).expect("Media Foundation fallback");
        assert_eq!(meta.title, "Renamed PCM Track");
        assert_eq!(meta.artist, "");
        assert_eq!(meta.format, "MP3");
        assert!((meta.duration_sec - 2.0).abs() < 0.05);
        assert_eq!(meta.sample_rate, 8000);
        assert_eq!(meta.channels, 2);
        assert!(meta.bitrate_kbps > 0);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
