//! Общие сведения о трёх медиаразделах приложения.

use std::fs::Metadata;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::cli::VIDEO_EXTENSIONS;
use crate::music::MUSIC_EXTENSIONS;
use crate::photo::PHOTO_EXTENSIONS;

/// Документы, архивы и установщики — категория точных дубликатов.
pub const DOCUMENT_EXTENSIONS: [&str; 19] = [
    "zip", "rar", "7z", "tar", "gz", "iso", "pdf", "doc", "docx", "xls", "xlsx", "ppt", "pptx",
    "txt", "rtf", "epub", "fb2", "exe", "msi",
];

/// Пресеты фильтров форматов для «Документов и архивов».
pub const DOCUMENT_ARCHIVE_EXTENSIONS: [&str; 6] = ["zip", "rar", "7z", "tar", "gz", "iso"];
pub const DOCUMENT_DOC_EXTENSIONS: [&str; 11] = [
    "pdf", "doc", "docx", "xls", "xlsx", "ppt", "pptx", "txt", "rtf", "epub", "fb2",
];
pub const DOCUMENT_INSTALLER_EXTENSIONS: [&str; 2] = ["exe", "msi"];

pub fn is_document_extension(extension: &str) -> bool {
    DOCUMENT_EXTENSIONS
        .iter()
        .any(|known| extension.eq_ignore_ascii_case(known))
}

/// Верхняя вкладка и одновременно тип содержимого сканирования.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MediaKind {
    Video,
    Photo,
    Music,
    Documents,
}

impl MediaKind {
    pub const ALL: [Self; 3] = [Self::Video, Self::Photo, Self::Music];
    pub const DUPLICATE_MENU: [Self; 4] = [Self::Video, Self::Photo, Self::Music, Self::Documents];

    pub fn label(self) -> &'static str {
        match self {
            Self::Video => "ВИДЕО",
            Self::Photo => "ФОТО",
            Self::Music => "МУЗЫКА",
            Self::Documents => "ДОКУМЕНТЫ",
        }
    }

    pub fn cache_key(self) -> &'static str {
        match self {
            Self::Video => "video",
            Self::Photo => "photo",
            Self::Music => "music",
            Self::Documents => "documents",
        }
    }

    pub fn extensions(self) -> &'static [&'static str] {
        match self {
            Self::Video => &VIDEO_EXTENSIONS,
            Self::Photo => &PHOTO_EXTENSIONS,
            Self::Music => &MUSIC_EXTENSIONS,
            Self::Documents => &DOCUMENT_EXTENSIONS,
        }
    }

    pub fn supports_extension(self, extension: &str) -> bool {
        self.extensions()
            .iter()
            .any(|known| known.eq_ignore_ascii_case(extension))
    }

    /// Подпись счётчика просканированных файлов в интерфейсе.
    pub fn scanned_label(self) -> &'static str {
        match self {
            Self::Video => "ПРОСМОТРЕНО ВИДЕО",
            Self::Photo => "ПРОСМОТРЕНО ФОТО",
            Self::Music => "ПРОСМОТРЕНО ТРЕКОВ",
            Self::Documents => "ПРОСМОТРЕНО ФАЙЛОВ",
        }
    }
}

/// Переводит КиБ из настроек в байты с округлением вверх.
pub fn min_size_kb_bytes(min_size_kb: f64) -> u64 {
    (min_size_kb.max(0.0) * 1024.0).ceil() as u64
}

/// Файл скрыт или защищён от записи средствами файловой системы.
///
/// На Windows учитываются атрибуты `FILE_ATTRIBUTE_HIDDEN` (0x2) и
/// `FILE_ATTRIBUTE_READONLY` (0x1) — именно они выставляются Проводником при
/// включении соответствующих галочек. Вне Windows используется переносимое
/// приближение: имя, начинающееся с точки, либо флаг `readonly` у метаданных.
#[cfg(windows)]
pub fn is_hidden_or_readonly(_path: &Path, metadata: &Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;

    const FILE_ATTRIBUTE_READONLY: u32 = 0x1;
    const FILE_ATTRIBUTE_HIDDEN: u32 = 0x2;
    metadata.file_attributes() & (FILE_ATTRIBUTE_HIDDEN | FILE_ATTRIBUTE_READONLY) != 0
}

/// Скрытый или защищённый от записи файл (переносимая реализация).
#[cfg(not(windows))]
pub fn is_hidden_or_readonly(path: &Path, metadata: &Metadata) -> bool {
    let dot_prefixed = path
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.starts_with('.'));
    dot_prefixed || metadata.permissions().readonly()
}

/// Нужно ли пропустить файл при обходе с учётом флага `include_hidden`:
/// при выключенном флаге отбрасываются и скрытые, и read-only файлы.
pub fn skip_hidden_or_readonly(path: &Path, metadata: &Metadata, include_hidden: bool) -> bool {
    !include_hidden && is_hidden_or_readonly(path, metadata)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tabs_expose_required_extensions_and_default_thresholds() {
        for extension in [
            "jpg", "jpeg", "png", "webp", "bmp", "gif", "tiff", "tif", "heic", "avif", "ico",
        ] {
            assert!(MediaKind::Photo.supports_extension(&extension.to_uppercase()));
        }
        for extension in [
            "mp3", "flac", "wav", "ogg", "opus", "m4a", "aac", "wma", "alac", "aiff",
        ] {
            assert!(MediaKind::Music.supports_extension(extension));
        }
        assert!(!MediaKind::Photo.supports_extension("mp3"));
        assert!(!MediaKind::Music.supports_extension("png"));
    }

    #[test]
    fn config_defaults_match_media_specific_minimums() {
        let config = crate::config::AppConfig::default();
        assert_eq!(config.photo.min_size_kb, 10.0);
        assert_eq!(config.music.min_size_kb, 100.0);
        assert_eq!(config.photo.similarity_threshold, 8);
        assert_eq!(config.music.duration_tolerance_sec, 2.0);
        assert!(config.include_hidden);
        assert!(config.photo.include_hidden);
        assert!(config.music.include_hidden);
        assert!(config.documents.include_hidden);
        assert_eq!(min_size_kb_bytes(10.0), 10_240);
        assert_eq!(min_size_kb_bytes(0.0), 0);
    }

    #[test]
    #[allow(clippy::permissions_set_readonly_false)]
    fn readonly_files_are_skipped_only_when_hidden_scanning_is_off() {
        let dir = std::env::temp_dir().join(format!("vd_media_filter_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let regular = dir.join("regular.bin");
        let readonly = dir.join("readonly.bin");
        std::fs::write(&regular, b"x").unwrap();
        std::fs::write(&readonly, b"x").unwrap();
        let mut permissions = std::fs::metadata(&readonly).unwrap().permissions();
        permissions.set_readonly(true);
        std::fs::set_permissions(&readonly, permissions).unwrap();

        let regular_meta = std::fs::metadata(&regular).unwrap();
        let readonly_meta = std::fs::metadata(&readonly).unwrap();
        assert!(!is_hidden_or_readonly(&regular, &regular_meta));
        assert!(is_hidden_or_readonly(&readonly, &readonly_meta));
        assert!(!skip_hidden_or_readonly(&readonly, &readonly_meta, true));
        assert!(skip_hidden_or_readonly(&readonly, &readonly_meta, false));
        assert!(!skip_hidden_or_readonly(&regular, &regular_meta, false));

        let mut permissions = std::fs::metadata(&readonly).unwrap().permissions();
        permissions.set_readonly(false);
        std::fs::set_permissions(&readonly, permissions).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
