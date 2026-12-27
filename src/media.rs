//! Общие сведения о трёх медиаразделах приложения.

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
        assert_eq!(min_size_kb_bytes(10.0), 10_240);
        assert_eq!(min_size_kb_bytes(0.0), 0);
    }
}
