//! Поиск дубликатов изображений: точный BLAKE3-конвейер и перцептивный dHash.
//!
//! Декодирование выполняет чистый Rust-крейт `image`. Для форматов, которые
//! он не открыл (в первую очередь HEIC/AVIF без встроенного кодека), на
//! Windows используется штатный `IShellItemImageFactory`.

use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

use chrono::{Datelike, Timelike};
use image::{DynamicImage, GenericImageView, RgbaImage};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};

use crate::progress::{Progress, Stage};
use crate::scan::FileInfo;
use crate::similar::{dhash_from_gray, hamming_distance};

/// Поддерживаемые расширения вкладки «ФОТО» (в нижнем регистре).
pub const PHOTO_EXTENSIONS: [&str; 11] = [
    "jpg", "jpeg", "png", "webp", "bmp", "gif", "tiff", "tif", "heic", "avif", "ico",
];

/// Проверяет расширение без точки и без учёта регистра.
pub fn is_photo_extension(extension: &str) -> bool {
    PHOTO_EXTENSIONS
        .iter()
        .any(|known| extension.eq_ignore_ascii_case(known))
}

const SHELL_FALLBACK_SIDE: u32 = 512;
const CANVAS_BG: [u8; 4] = [11, 11, 13, 255];

/// Метаданные изображения и его 64-битная dHash-подпись.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PhotoMeta {
    /// Ширина оригинала. `0`, если размер неизвестен (например, Shell-превью HEIC).
    pub width: u32,
    /// Высота оригинала. `0`, если размер неизвестен.
    pub height: u32,
    /// Короткое обозначение формата: JPG, PNG, WEBP, HEIC…
    pub format: String,
    /// dHash, вычисленный по изображению. `None` только у ещё не открытого файла.
    pub dhash: Option<u64>,
}

impl PhotoMeta {
    pub fn pixels(&self) -> u64 {
        u64::from(self.width).saturating_mul(u64::from(self.height))
    }

    pub fn resolution(&self) -> String {
        if self.width == 0 || self.height == 0 {
            "—".to_string()
        } else {
            format!("{} × {}", self.width, self.height)
        }
    }

    /// Лучшее качество: максимум пикселей, затем объём файла.
    pub fn quality_key(&self, file_size: u64) -> (u64, u64) {
        (self.pixels(), file_size)
    }
}

/// Изображение, прошедшее декодирование и dHash.
#[derive(Debug, Clone)]
pub struct PhotoCandidate {
    pub file: FileInfo,
    pub meta: PhotoMeta,
}

/// Группа визуально похожих изображений.
#[derive(Debug, Clone)]
pub struct PhotoGroup {
    pub files: Vec<PhotoCandidate>,
    /// Максимальное попарное расстояние Хэмминга внутри группы (бит).
    pub max_distance: u32,
}

impl PhotoGroup {
    pub fn total_bytes(&self) -> u64 {
        self.files.iter().map(|candidate| candidate.file.size).sum()
    }
}

#[derive(Debug, Default)]
pub struct PhotoOutcome {
    pub groups: Vec<PhotoGroup>,
    pub analyzed: usize,
    pub failed: usize,
    pub errors: Vec<String>,
}

/// Готовое RGBA-превью, вписанное в тёмный холст с сохранением пропорций.
#[derive(Debug, Clone)]
pub struct PhotoPreview {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
    pub meta: PhotoMeta,
}

/// Вычисляет 64-битный dHash: изображение сводится к серому 9×8, затем для
/// каждой строки сравниваются соседние пиксели слева направо.
pub fn photo_dhash(image: &DynamicImage) -> Result<u64, String> {
    let gray = image.to_luma8();
    let small = image::imageops::resize(&gray, 9, 8, image::imageops::FilterType::Triangle);
    dhash_from_gray(small.as_raw())
}

fn format_label(path: &Path) -> String {
    path.extension()
        .and_then(|extension| extension.to_str())
        .map(|extension| extension.to_ascii_uppercase())
        .unwrap_or_else(|| "IMAGE".to_string())
}

fn decode_native(path: &Path) -> Result<DynamicImage, String> {
    let reader = image::ImageReader::open(path)
        .map_err(|error| format!("не удалось открыть изображение: {error}"))?
        .with_guessed_format()
        .map_err(|error| format!("не удалось определить формат изображения: {error}"))?;
    reader
        .decode()
        .map_err(|error| format!("не удалось декодировать изображение: {error}"))
}

#[cfg(windows)]
fn decode_shell(path: &Path, width: u32, height: u32) -> Result<RgbaImage, String> {
    let preview = crate::winmedia::shell_thumbnail(path, width, height)?;
    RgbaImage::from_raw(preview.width, preview.height, preview.rgba)
        .ok_or_else(|| "оболочка Windows вернула некорректный буфер изображения".to_string())
}

#[cfg(not(windows))]
fn decode_shell(_path: &Path, _width: u32, _height: u32) -> Result<RgbaImage, String> {
    Err("системное декодирование изображений доступно только в Windows".to_string())
}

/// Декодирует файл для анализа. При ошибке `image` на Windows остаётся
/// штатный Shell-декодер; его результат уже вписан в квадратный холст.
fn decode_for_analysis(path: &Path) -> Result<(DynamicImage, Option<(u32, u32)>), String> {
    match decode_native(path) {
        Ok(image) => {
            let (width, height) = image.dimensions();
            Ok((image, Some((width, height))))
        }
        Err(native_error) => match decode_shell(path, SHELL_FALLBACK_SIDE, SHELL_FALLBACK_SIDE) {
            Ok(image) => Ok((DynamicImage::ImageRgba8(image), None)),
            Err(shell_error) => Err(format!(
                "{native_error}; системный декодер Windows: {shell_error}"
            )),
        },
    }
}

fn analyze_one(file: &FileInfo) -> Result<PhotoCandidate, String> {
    if let Some(entry) = crate::session::get_media_cache(&file.path, file.size, file.modified) {
        if let Some(dhash) = entry.photo_dhash {
            let format = if entry.photo_format.is_empty() {
                format_label(&file.path)
            } else {
                entry.photo_format
            };
            return Ok(PhotoCandidate {
                file: file.clone(),
                meta: PhotoMeta {
                    width: entry.photo_width,
                    height: entry.photo_height,
                    format,
                    dhash: Some(dhash),
                },
            });
        }
    }
    let (image, dimensions) = decode_for_analysis(&file.path)?;
    let dhash = photo_dhash(&image)?;
    let (width, height) = dimensions.unwrap_or((0, 0));
    let candidate = PhotoCandidate {
        file: file.clone(),
        meta: PhotoMeta {
            width,
            height,
            format: format_label(&file.path),
            dhash: Some(dhash),
        },
    };
    crate::session::save_media_cache_entry(crate::session::MediaCacheEntry::from_photo(
        file,
        &candidate.meta,
    ));
    Ok(candidate)
}

/// Анализирует изображения параллельно и группирует похожие.
///
/// Каждый файл добавляется в первую группу, где его dHash находится в
/// пределах `threshold` бит от **каждого** участника (complete linkage).
/// Это не позволяет цепочке посредственных совпадений склеить визуально
/// разные фотографии. В группу попадают только пары и более крупные наборы.
pub fn analyze_photos(files: Vec<FileInfo>, progress: &Progress, threshold: u32) -> PhotoOutcome {
    if progress.is_cancelled() {
        return PhotoOutcome::default();
    }
    let total_files = files.len() as u64;
    let total_bytes = files
        .iter()
        .fold(0_u64, |sum, file| sum.saturating_add(file.size));
    progress.begin_stage(Stage::Similar, Some(total_files), Some(total_bytes));

    let results: Vec<Result<PhotoCandidate, String>> = files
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
        return PhotoOutcome::default();
    }

    let mut candidates = Vec::new();
    let mut errors = Vec::new();
    let analyzed = results.len();
    let mut failed = 0_usize;
    for result in results {
        match result {
            Ok(candidate) => candidates.push(candidate),
            Err(error) => {
                failed += 1;
                errors.push(error);
            }
        }
    }
    let groups = build_photo_groups(candidates, threshold);
    PhotoOutcome {
        groups,
        analyzed,
        failed,
        errors,
    }
}

/// Собирает группы по dHash. Функция выделена для детерминированных тестов
/// без файловой системы.
pub fn build_photo_groups(mut candidates: Vec<PhotoCandidate>, threshold: u32) -> Vec<PhotoGroup> {
    candidates.retain(|candidate| candidate.meta.dhash.is_some());
    candidates.sort_unstable_by(|left, right| left.file.path.cmp(&right.file.path));

    let mut buckets: Vec<Vec<PhotoCandidate>> = Vec::new();
    for candidate in candidates {
        let hash = candidate.meta.dhash.expect("проверено retain выше");
        let mut placed = false;
        for bucket in &mut buckets {
            let compatible = bucket.iter().all(|member| {
                member
                    .meta
                    .dhash
                    .is_some_and(|other| hamming_distance(hash, other) <= threshold)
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

    let mut groups: Vec<PhotoGroup> = buckets
        .into_iter()
        .filter(|bucket| bucket.len() >= 2)
        .map(|files| {
            let mut max_distance = 0_u32;
            for (index, left) in files.iter().enumerate() {
                for right in files.iter().skip(index + 1) {
                    if let (Some(left_hash), Some(right_hash)) = (left.meta.dhash, right.meta.dhash)
                    {
                        max_distance = max_distance.max(hamming_distance(left_hash, right_hash));
                    }
                }
            }
            PhotoGroup {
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

/// Индекс файла с лучшим качеством: максимум пикселей, затем объём.
pub fn best_photo_quality_index(group: &PhotoGroup) -> Option<usize> {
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

/// Загружает RGBA-превью, сохраняя пропорции и заполняя поля цветом фона.
pub fn load_photo_preview(path: &Path, width: u32, height: u32) -> Result<PhotoPreview, String> {
    if width == 0 || height == 0 {
        return Err("некорректный размер превью".to_string());
    }
    match decode_native(path) {
        Ok(image) => {
            let (source_width, source_height) = image.dimensions();
            let dhash = photo_dhash(&image).ok();
            let rgba = fit_image_on_canvas(&image, width, height);
            Ok(PhotoPreview {
                width,
                height,
                rgba,
                meta: PhotoMeta {
                    width: source_width,
                    height: source_height,
                    format: format_label(path),
                    dhash,
                },
            })
        }
        Err(native_error) => match decode_shell(path, width, height) {
            Ok(image) => {
                let dhash = photo_dhash(&DynamicImage::ImageRgba8(image.clone())).ok();
                Ok(PhotoPreview {
                    width: image.width(),
                    height: image.height(),
                    rgba: image.into_raw(),
                    meta: PhotoMeta {
                        width: 0,
                        height: 0,
                        format: format_label(path),
                        dhash,
                    },
                })
            }
            Err(shell_error) => Err(format!(
                "{native_error}; системный декодер Windows: {shell_error}"
            )),
        },
    }
}

fn fit_image_on_canvas(image: &DynamicImage, canvas_width: u32, canvas_height: u32) -> Vec<u8> {
    let rgba = image.to_rgba8();
    let (source_width, source_height) = rgba.dimensions();
    if source_width == 0 || source_height == 0 {
        return CANVAS_BG
            .iter()
            .copied()
            .cycle()
            .take((canvas_width * canvas_height * 4) as usize)
            .collect();
    }
    let scale = (f64::from(canvas_width) / f64::from(source_width))
        .min(f64::from(canvas_height) / f64::from(source_height));
    let target_width = ((f64::from(source_width) * scale).round() as u32).clamp(1, canvas_width);
    let target_height = ((f64::from(source_height) * scale).round() as u32).clamp(1, canvas_height);
    let resized = image::imageops::resize(
        &rgba,
        target_width,
        target_height,
        image::imageops::FilterType::Triangle,
    );
    let mut canvas = RgbaImage::from_pixel(canvas_width, canvas_height, image::Rgba(CANVAS_BG));
    let offset_x = (canvas_width - target_width) / 2;
    let offset_y = (canvas_height - target_height) / 2;
    image::imageops::overlay(
        &mut canvas,
        &resized,
        i64::from(offset_x),
        i64::from(offset_y),
    );
    canvas.into_raw()
}

// ---------------------------------------------------------------------------
// Дата съёмки: EXIF DateTimeOriginal (JPEG APP1 / PNG eXIf / TIFF) и mtime
// ---------------------------------------------------------------------------

/// Дата и время с точностью до секунды: результат чтения EXIF или mtime.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MediaDate {
    pub year: i32,
    pub month: u32,
    pub day: u32,
    pub hour: u32,
    pub minute: u32,
    pub second: u32,
}

/// Источник даты для раскладки по папкам.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaptureTimeSource {
    /// Тег EXIF DateTimeOriginal (0x9003) из ExifIFD.
    ExifDateTimeOriginal,
    /// Время изменения файла — запасной вариант, если EXIF нет или он битый.
    FileModified,
}

impl CaptureTimeSource {
    pub fn label(self) -> &'static str {
        match self {
            Self::ExifDateTimeOriginal => "EXIF DateTimeOriginal",
            Self::FileModified => "время изменения файла (mtime)",
        }
    }
}

impl MediaDate {
    /// Проверяет календарную дату и время; годы 1..=9999.
    pub fn new(
        year: i32,
        month: u32,
        day: u32,
        hour: u32,
        minute: u32,
        second: u32,
    ) -> Option<Self> {
        if !(1..=9999).contains(&year)
            || !(1..=12).contains(&month)
            || day == 0
            || day > days_in_month(year, month)
            || hour > 23
            || minute > 59
            || second > 59
        {
            return None;
        }
        Some(Self {
            year,
            month,
            day,
            hour,
            minute,
            second,
        })
    }

    pub fn date_label(&self) -> String {
        format!("{:04}-{:02}-{:02}", self.year, self.month, self.day)
    }

    pub fn time_label(&self) -> String {
        format!("{:02}:{:02}:{:02}", self.hour, self.minute, self.second)
    }

    pub fn display(&self) -> String {
        format!("{} {}", self.date_label(), self.time_label())
    }
}

fn is_leap_year(year: i32) -> bool {
    (year % 4 == 0 && year % 100 != 0) || year % 400 == 0
}

fn days_in_month(year: i32, month: u32) -> u32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if is_leap_year(year) => 29,
        2 => 28,
        _ => 0,
    }
}

struct TiffReader<'a> {
    data: &'a [u8],
    big_endian: bool,
}

struct TiffEntry {
    tag: u16,
    field_type: u16,
    count: u32,
    /// Абсолютное смещение 4-байтового поля значения внутри TIFF-блока.
    field_offset: usize,
}

impl<'a> TiffReader<'a> {
    fn new(data: &'a [u8]) -> Option<Self> {
        if data.len() < 8 {
            return None;
        }
        let big_endian = match &data[..2] {
            b"II" => false,
            b"MM" => true,
            _ => return None,
        };
        let reader = Self { data, big_endian };
        if reader.u16(2)? != 42 {
            return None;
        }
        Some(reader)
    }

    fn u16(&self, offset: usize) -> Option<u16> {
        let bytes = self.data.get(offset..offset.checked_add(2)?)?;
        Some(if self.big_endian {
            u16::from_be_bytes([bytes[0], bytes[1]])
        } else {
            u16::from_le_bytes([bytes[0], bytes[1]])
        })
    }

    fn u32(&self, offset: usize) -> Option<u32> {
        let bytes = self.data.get(offset..offset.checked_add(4)?)?;
        let bytes: [u8; 4] = bytes.try_into().ok()?;
        Some(if self.big_endian {
            u32::from_be_bytes(bytes)
        } else {
            u32::from_le_bytes(bytes)
        })
    }

    fn entries(&self, ifd_offset: usize) -> Option<Vec<TiffEntry>> {
        if ifd_offset < 8 {
            return None;
        }
        let count = usize::from(self.u16(ifd_offset)?);
        if count > 512 {
            return None;
        }
        let table_end = ifd_offset.checked_add(2 + count.checked_mul(12)?)?;
        if table_end > self.data.len() {
            return None;
        }
        let mut entries = Vec::with_capacity(count);
        for index in 0..count {
            let entry = ifd_offset + 2 + index * 12;
            entries.push(TiffEntry {
                tag: self.u16(entry)?,
                field_type: self.u16(entry + 2)?,
                count: self.u32(entry + 4)?,
                field_offset: entry + 8,
            });
        }
        Some(entries)
    }

    /// Байты значения записи: до 4 байт лежат в самом поле, длинные — по смещению.
    fn value_bytes(&self, entry: &TiffEntry) -> Option<&'a [u8]> {
        let unit = match entry.field_type {
            1 | 2 | 6 | 7 => 1_usize,
            3 | 8 => 2,
            4 | 9 | 11 | 13 => 4,
            5 | 10 | 12 => 8,
            _ => return None,
        };
        let size = usize::try_from(entry.count).ok()?.checked_mul(unit)?;
        if size == 0 {
            return None;
        }
        if size <= 4 {
            self.data
                .get(entry.field_offset..entry.field_offset.checked_add(size)?)
        } else {
            let offset = usize::try_from(self.u32(entry.field_offset)?).ok()?;
            self.data.get(offset..offset.checked_add(size)?)
        }
    }
}

fn parse_exif_datetime_bytes(raw: &[u8]) -> Option<MediaDate> {
    let text = raw.split(|byte| *byte == 0).next().unwrap_or(&[]);
    let text = text.strip_suffix(b" ").unwrap_or(text);
    if text.len() < 19 {
        return None;
    }
    let bytes = &text[..19];
    let number = |slice: &[u8]| -> Option<u32> {
        slice.iter().try_fold(0_u32, |value, byte| {
            byte.is_ascii_digit()
                .then_some(value * 10 + u32::from(byte - b'0'))
        })
    };
    if bytes[4] != b':' && bytes[4] != b'-' {
        return None;
    }
    let date_separator = bytes[4];
    if bytes[7] != date_separator
        || bytes[10] != b' '
        || bytes[13] != date_separator
        || bytes[16] != date_separator
    {
        return None;
    }
    MediaDate::new(
        i32::try_from(number(&bytes[0..4])?).ok()?,
        number(&bytes[5..7])?,
        number(&bytes[8..10])?,
        number(&bytes[11..13])?,
        number(&bytes[14..16])?,
        number(&bytes[17..19])?,
    )
}

/// Разбирает DateTimeOriginal (0x9003) из TIFF-блока EXIF.
///
/// `bytes` может быть как TIFF-блоком (`II`/`MM`), так и полезной нагрузкой
/// JPEG APP1 с префиксом `Exif\0\0`. Учитываются порядок байт, переход
/// IFD0 → ExifIFD (0x8769) и ASCII-значение; при любой ошибке — `None`.
pub fn parse_exif_datetime_original(bytes: &[u8]) -> Option<MediaDate> {
    let tiff = bytes.strip_prefix(b"Exif\0\0").unwrap_or(bytes);
    let reader = TiffReader::new(tiff)?;
    let ifd0_offset = usize::try_from(reader.u32(4)?).ok()?;
    let ifd0 = reader.entries(ifd0_offset)?;
    let exif_pointer = ifd0.iter().find(|entry| entry.tag == 0x8769)?;
    if !matches!(exif_pointer.field_type, 4 | 13) || exif_pointer.count == 0 {
        return None;
    }
    let pointer = reader.value_bytes(exif_pointer)?;
    let pointer: [u8; 4] = pointer.get(..4)?.try_into().ok()?;
    let exif_ifd_offset = usize::try_from(if reader.big_endian {
        u32::from_be_bytes(pointer)
    } else {
        u32::from_le_bytes(pointer)
    })
    .ok()?;
    let exif_ifd = reader.entries(exif_ifd_offset)?;
    let date_entry = exif_ifd.iter().find(|entry| entry.tag == 0x9003)?;
    if date_entry.field_type != 2 || date_entry.count == 0 || date_entry.count > 64 {
        return None;
    }
    parse_exif_datetime_bytes(reader.value_bytes(date_entry)?)
}

fn exif_datetime_from_jpeg(data: &[u8]) -> Option<MediaDate> {
    if !data.starts_with(&[0xFF, 0xD8]) {
        return None;
    }
    let mut position = 2_usize;
    while position + 1 < data.len() {
        if data[position] != 0xFF {
            return None;
        }
        while position < data.len() && data[position] == 0xFF {
            position += 1;
        }
        let marker = *data.get(position)?;
        position += 1;
        match marker {
            // Заполнители, временные маркеры и повторный SOI не имеют длины.
            0x00 | 0x01 | 0xD0..=0xD8 => continue,
            // Начало сжатых данных или конец изображения — EXIF дальше не ищем.
            0xDA | 0xD9 => return None,
            _ => {}
        }
        let length = usize::from(u16::from_be_bytes([
            *data.get(position)?,
            *data.get(position + 1)?,
        ]));
        if length < 2 {
            return None;
        }
        let end = position.checked_add(length)?;
        if end > data.len() {
            return None;
        }
        if marker == 0xE1 {
            let payload = &data[position + 2..end];
            if let Some(tiff) = payload.strip_prefix(b"Exif\0\0")
                && let Some(date) = parse_exif_datetime_original(tiff)
            {
                return Some(date);
            }
        }
        position = end;
    }
    None
}

const PNG_SIGNATURE: [u8; 8] = [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];

fn exif_datetime_from_png(data: &[u8]) -> Option<MediaDate> {
    if !data.starts_with(&PNG_SIGNATURE) {
        return None;
    }
    let mut position = 8_usize;
    while position + 12 <= data.len() {
        let length =
            u32::from_be_bytes(data.get(position..position + 4)?.try_into().ok()?) as usize;
        let kind = data.get(position + 4..position + 8)?;
        let data_start = position + 8;
        let data_end = data_start.checked_add(length)?;
        let chunk_end = data_end.checked_add(4)?;
        if chunk_end > data.len() {
            return None;
        }
        if kind == b"eXIf" {
            let payload = &data[data_start..data_end];
            let tiff = payload.strip_prefix(b"Exif\0\0").unwrap_or(payload);
            if let Some(date) = parse_exif_datetime_original(tiff) {
                return Some(date);
            }
        }
        if kind == b"IEND" {
            return None;
        }
        position = chunk_end;
    }
    None
}

const EXIF_PREFIX_BYTES: usize = 2 * 1024 * 1024;
const TIFF_FILE_LIMIT_BYTES: u64 = 64 * 1024 * 1024;

fn read_exif_datetime_from_path(path: &Path) -> Option<MediaDate> {
    let mut file = File::open(path).ok()?;
    let length = file.metadata().ok()?.len();
    let prefix_len = usize::try_from(length.min(EXIF_PREFIX_BYTES as u64)).ok()?;
    let mut prefix = vec![0_u8; prefix_len];
    file.read_exact(&mut prefix).ok()?;
    if prefix.starts_with(b"II*\0") || prefix.starts_with(b"MM\0*") {
        if length <= TIFF_FILE_LIMIT_BYTES {
            let mut whole = Vec::with_capacity(prefix_len);
            file.seek(SeekFrom::Start(0)).ok()?;
            file.read_to_end(&mut whole).ok()?;
            return parse_exif_datetime_original(&whole);
        }
        return parse_exif_datetime_original(&prefix);
    }
    if prefix.starts_with(&[0xFF, 0xD8]) {
        return exif_datetime_from_jpeg(&prefix);
    }
    if prefix.starts_with(&PNG_SIGNATURE) {
        return exif_datetime_from_png(&prefix);
    }
    None
}

/// Дата съёмки и её источник: EXIF DateTimeOriginal, иначе mtime файла.
/// Поддерживаются JPEG (APP1 Exif), PNG (eXIf) и TIFF; для остальных
/// форматов (WebP, HEIC, AVIF…) используется mtime.
pub fn read_photo_capture_time_info(path: &Path) -> Option<(MediaDate, CaptureTimeSource)> {
    if let Some(date) = read_exif_datetime_from_path(path) {
        return Some((date, CaptureTimeSource::ExifDateTimeOriginal));
    }
    let modified = std::fs::metadata(path).ok()?.modified().ok()?;
    let local: chrono::DateTime<chrono::Local> = modified.into();
    let date = MediaDate::new(
        local.year(),
        local.month(),
        local.day(),
        local.hour(),
        local.minute(),
        local.second(),
    )?;
    Some((date, CaptureTimeSource::FileModified))
}

/// Дата съёмки: EXIF DateTimeOriginal, а при его отсутствии/ошибке — mtime.
pub fn read_photo_capture_time(path: &Path) -> Option<MediaDate> {
    read_photo_capture_time_info(path).map(|(date, _)| date)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::time::{Duration, UNIX_EPOCH};

    fn candidate(name: &str, size: u64, width: u32, height: u32, hash: u64) -> PhotoCandidate {
        PhotoCandidate {
            file: FileInfo {
                path: PathBuf::from(name),
                size,
                modified: UNIX_EPOCH + Duration::from_secs(1),
            },
            meta: PhotoMeta {
                width,
                height,
                format: "PNG".into(),
                dhash: Some(hash),
            },
        }
    }

    #[test]
    fn dhash_is_stable_for_gradient_and_groups_close_images() {
        let mut image = image::RgbaImage::new(18, 16);
        for (x, _, pixel) in image.enumerate_pixels_mut() {
            let level = if x < 9 { 240 } else { 10 };
            *pixel = image::Rgba([level, level, level, 255]);
        }
        let hash = photo_dhash(&DynamicImage::ImageRgba8(image)).unwrap();
        assert_ne!(hash, 0);

        let groups = build_photo_groups(
            vec![
                candidate("original.png", 1000, 1920, 1080, 0),
                candidate("resized.jpg", 300, 1280, 720, 0b111),
                candidate("other.png", 900, 800, 800, u64::MAX),
                candidate("other-copy.png", 950, 800, 800, u64::MAX),
            ],
            8,
        );
        assert_eq!(groups.len(), 2);
        let best_group = groups.iter().find(|group| group.files.len() == 2).unwrap();
        let best = best_photo_quality_index(best_group);
        assert!(best.is_some());
    }

    #[test]
    fn photo_quality_prefers_resolution_then_size() {
        let group = PhotoGroup {
            files: vec![
                candidate("low.jpg", 5000, 1280, 720, 0),
                candidate("high-small.png", 900, 1920, 1080, 0),
                candidate("high-large.png", 1900, 1920, 1080, 0),
            ],
            max_distance: 0,
        };
        assert_eq!(best_photo_quality_index(&group), Some(2));
    }

    fn put_u16(bytes: &mut [u8], offset: usize, value: u16, big_endian: bool) {
        let encoded = if big_endian {
            value.to_be_bytes()
        } else {
            value.to_le_bytes()
        };
        bytes[offset..offset + 2].copy_from_slice(&encoded);
    }

    fn put_u32(bytes: &mut [u8], offset: usize, value: u32, big_endian: bool) {
        let encoded = if big_endian {
            value.to_be_bytes()
        } else {
            value.to_le_bytes()
        };
        bytes[offset..offset + 4].copy_from_slice(&encoded);
    }

    /// Минимальный TIFF: IFD0 с одной записью, ExifIFD с DateTimeOriginal.
    fn build_tiff(big_endian: bool, with_exif_pointer: bool, date: Option<&str>) -> Vec<u8> {
        let ifd0 = 8_usize;
        let exif_ifd = ifd0 + 18;
        let ascii_offset = exif_ifd + 18;
        let date_bytes = date.unwrap_or("").as_bytes();
        let count = date_bytes.len() + 1;
        let mut data = vec![0_u8; ascii_offset + count];
        data[0..2].copy_from_slice(if big_endian { b"MM" } else { b"II" });
        put_u16(&mut data, 2, 42, big_endian);
        put_u32(&mut data, 4, ifd0 as u32, big_endian);
        put_u16(&mut data, ifd0, 1, big_endian);
        let first = ifd0 + 2;
        if with_exif_pointer {
            put_u16(&mut data, first, 0x8769, big_endian);
            put_u16(&mut data, first + 2, 4, big_endian);
            put_u32(&mut data, first + 4, 1, big_endian);
            put_u32(&mut data, first + 8, exif_ifd as u32, big_endian);
            put_u16(&mut data, exif_ifd, 1, big_endian);
            let entry = exif_ifd + 2;
            put_u16(&mut data, entry, 0x9003, big_endian);
            put_u16(&mut data, entry + 2, 2, big_endian);
            put_u32(&mut data, entry + 4, count as u32, big_endian);
            if count <= 4 {
                data[entry + 8..entry + 8 + count].copy_from_slice(&[0_u8; 4][..count]);
            } else {
                put_u32(&mut data, entry + 8, ascii_offset as u32, big_endian);
                data[ascii_offset..ascii_offset + date_bytes.len()].copy_from_slice(date_bytes);
            }
        } else {
            // В IFD0 только Make (ASCII, 4 байта в поле значения) — ExifIFD нет.
            put_u16(&mut data, first, 0x010F, big_endian);
            put_u16(&mut data, first + 2, 2, big_endian);
            put_u32(&mut data, first + 4, 4, big_endian);
            data[first + 8..first + 12].copy_from_slice(b"AC\0\0");
        }
        data
    }

    fn jpeg_with_exif(tiff: &[u8]) -> Vec<u8> {
        let mut payload = b"Exif\0\0".to_vec();
        payload.extend_from_slice(tiff);
        let mut out = vec![0xFF, 0xD8];
        // APP0-заполнитель: парсер обязан пропустить его и найти следующий APP1.
        out.extend_from_slice(&[0xFF, 0xE0, 0x00, 0x04, 0x00, 0x00]);
        out.push(0xFF);
        out.push(0xE1);
        let length = u16::try_from(payload.len() + 2).unwrap();
        out.extend_from_slice(&length.to_be_bytes());
        out.extend_from_slice(&payload);
        out.extend_from_slice(&[0xFF, 0xDA, 0x00, 0x02]);
        out
    }

    fn png_with_exif(tiff: &[u8]) -> Vec<u8> {
        let mut out = PNG_SIGNATURE.to_vec();
        out.extend_from_slice(&0_u32.to_be_bytes());
        out.extend_from_slice(b"IHDR");
        out.extend_from_slice(&[0_u8; 4]);
        out.extend_from_slice(&(tiff.len() as u32).to_be_bytes());
        out.extend_from_slice(b"eXIf");
        out.extend_from_slice(tiff);
        out.extend_from_slice(&[0_u8; 4]);
        out.extend_from_slice(&0_u32.to_be_bytes());
        out.extend_from_slice(b"IEND");
        out.extend_from_slice(&[0_u8; 4]);
        out
    }

    #[test]
    fn exif_datetime_original_parses_little_and_big_endian_tiff() {
        let expected = MediaDate::new(2024, 5, 6, 7, 8, 9);
        assert!(expected.is_some());
        for big_endian in [false, true] {
            let tiff = build_tiff(big_endian, true, Some("2024:05:06 07:08:09"));
            assert_eq!(parse_exif_datetime_original(&tiff), expected);
            let mut prefixed = b"Exif\0\0".to_vec();
            prefixed.extend_from_slice(&tiff);
            assert_eq!(parse_exif_datetime_original(&prefixed), expected);
            assert_eq!(exif_datetime_from_jpeg(&jpeg_with_exif(&tiff)), expected);
            assert_eq!(exif_datetime_from_png(&png_with_exif(&tiff)), expected);
        }
    }

    #[test]
    fn exif_datetime_original_rejects_wrong_empty_and_missing_exif_ifd() {
        for big_endian in [false, true] {
            for wrong in [
                "2024:13:06 07:08:09",
                "2024:02:30 07:08:09",
                "2024:05:06 25:08:09",
                "2024:05:06 07:60:09",
                "not a date",
            ] {
                assert_eq!(
                    parse_exif_datetime_original(&build_tiff(big_endian, true, Some(wrong))),
                    None,
                    "должна быть отклонена дата {wrong}"
                );
            }
            assert_eq!(
                parse_exif_datetime_original(&build_tiff(big_endian, true, None)),
                None
            );
            assert_eq!(
                parse_exif_datetime_original(&build_tiff(
                    big_endian,
                    false,
                    Some("2024:05:06 07:08:09")
                )),
                None,
                "без ExifIFD дата не принимается"
            );
        }
        assert_eq!(parse_exif_datetime_original(&[]), None);
        assert_eq!(parse_exif_datetime_original(b"II*\0"), None);
        assert_eq!(parse_exif_datetime_original(b"XX\0\0\0\0\0\0"), None);
        let mut truncated = build_tiff(false, true, Some("2024:05:06 07:08:09"));
        truncated.truncate(truncated.len() - 3);
        assert_eq!(parse_exif_datetime_original(&truncated), None);
        let mut bad_offset = build_tiff(false, true, Some("2024:05:06 07:08:09"));
        put_u32(&mut bad_offset, 4, 0xFFFF_FF00, false);
        assert_eq!(parse_exif_datetime_original(&bad_offset), None);
    }

    #[test]
    fn exif_datetime_original_validates_calendar_boundaries() {
        assert_eq!(
            parse_exif_datetime_original(&build_tiff(true, true, Some("2024:02:29 23:59:59"))),
            MediaDate::new(2024, 2, 29, 23, 59, 59)
        );
        assert_eq!(
            parse_exif_datetime_original(&build_tiff(false, true, Some("2023:02:29 12:00:00"))),
            None
        );
        assert_eq!(
            parse_exif_datetime_original(&build_tiff(false, true, Some("0000:00:00 00:00:00"))),
            None
        );
    }
}
