//! Вкладка «СОРТИРОВКА»: генерация вариаций имени целевой папки,
//! поиск кандидатов по границам токенов и безопасный перенос файлов
//! без перезаписи (с журналом для отмены последнего переноса).

use std::collections::{HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};
use walkdir::WalkDir;

use crate::media::MediaKind;

/// Одна целевая папка и дописанные пользователем синонимы.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct OrganizerTarget {
    pub path: PathBuf,
    #[serde(default)]
    pub custom_keywords: Vec<String>,
}

/// Настройки вкладки «СОРТИРОВКА», сохраняемые в `config.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct OrganizerConfig {
    pub targets: Vec<OrganizerTarget>,
    pub sources: Vec<PathBuf>,
    pub include_video: bool,
    pub include_photo: bool,
    pub include_music: bool,
    /// Режим раскладки: по имени/ключевым словам или по метаданным.
    pub mode: OrganizerMode,
    /// Шаблон подпапок для фото в режиме «ФОТО: ДАТА СЪЁМКИ».
    pub photo_layout: PhotoLayout,
    /// Шаблон подпапок для музыки в режиме «МУЗЫКА: ТЕГИ».
    pub music_layout: MusicLayout,
}

impl Default for OrganizerConfig {
    fn default() -> Self {
        Self {
            targets: Vec::new(),
            sources: crate::config::default_folders(),
            include_video: true,
            include_photo: true,
            include_music: true,
            mode: OrganizerMode::Keywords,
            photo_layout: PhotoLayout::YearMonth,
            music_layout: MusicLayout::ArtistAlbum,
        }
    }
}

/// Режим раскладки файлов на вкладке «СОРТИРОВКА».
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum OrganizerMode {
    /// Прежний разбор имени файла по морфологии и синонимам целевой папки.
    #[default]
    Keywords,
    /// Фото раскладываются по дате съёмки (EXIF DateTimeOriginal, fallback mtime).
    PhotoByDate,
    /// Музыка раскладывается по тегам «Исполнитель» и «Альбом».
    MusicByTags,
}

impl OrganizerMode {
    pub const ALL: [Self; 3] = [Self::Keywords, Self::PhotoByDate, Self::MusicByTags];

    pub fn label(self) -> &'static str {
        match self {
            Self::Keywords => "ПО ИМЕНИ / КЛЮЧЕВЫМ СЛОВАМ",
            Self::PhotoByDate => "ФОТО: ДАТА СЪЁМКИ (EXIF / mtime)",
            Self::MusicByTags => "МУЗЫКА: ИСПОЛНИТЕЛЬ / АЛЬБОМ (теги)",
        }
    }

    pub fn is_metadata(self) -> bool {
        !matches!(self, Self::Keywords)
    }

    fn accepts(self, kind: MediaKind) -> bool {
        match self {
            Self::Keywords => true,
            Self::PhotoByDate => kind == MediaKind::Photo,
            Self::MusicByTags => kind == MediaKind::Music,
        }
    }
}

/// Шаблон подпапок для раскладки фото по дате.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum PhotoLayout {
    #[default]
    YearMonth,
    YearMonthDay,
}

impl PhotoLayout {
    pub const ALL: [Self; 2] = [Self::YearMonth, Self::YearMonthDay];

    /// Шаблон с токенами; числовые значения подставляются с ведущими нулями.
    pub fn template(self) -> &'static str {
        match self {
            Self::YearMonth => "{Год}/{Месяц}",
            Self::YearMonthDay => "{Год}/{Год}-{Месяц}-{День}",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::YearMonth => "Год / Месяц",
            Self::YearMonthDay => "Год / Год-Месяц-День",
        }
    }
}

/// Шаблон подпапок для раскладки музыки по тегам.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum MusicLayout {
    #[default]
    ArtistAlbum,
    Artist,
}

impl MusicLayout {
    pub const ALL: [Self; 2] = [Self::ArtistAlbum, Self::Artist];

    pub fn template(self) -> &'static str {
        match self {
            Self::ArtistAlbum => "{Исполнитель}/{Альбом}",
            Self::Artist => "{Исполнитель}",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::ArtistAlbum => "Исполнитель / Альбом",
            Self::Artist => "Только исполнитель",
        }
    }
}

/// Выбранные режим и шаблоны одного прохода сканирования.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct OrganizerLayout {
    pub mode: OrganizerMode,
    pub photo: PhotoLayout,
    pub music: MusicLayout,
}

/// Вычисленное назначение файла внутри выбранной целевой папки.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LayoutDecision {
    /// Относительный путь (компоненты через `/`), включая безопасное имя файла.
    pub relative: String,
    /// Подробное объяснение: источник даты или тегов, fallback.
    pub detail: String,
    /// Короткая подпись источника для колонки кандидата.
    pub source: String,
}

// ---------------------------------------------------------------------------
// Имя папки, токены, морфология и транслитерация
// ---------------------------------------------------------------------------

/// Убирает пробелы и разделители/мусорные символы по краям имени папки.
pub fn normalized_name(name: &str) -> String {
    let trimmed = name
        .trim()
        .trim_matches(|c: char| !c.is_alphanumeric())
        .trim()
        .trim_matches(|c: char| !c.is_alphanumeric())
        .trim();
    trimmed
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

fn is_cyrillic(c: char) -> bool {
    matches!(c as u32, 0x0400..=0x04FF)
}

/// Делит строку на токены: разделители — любые не-буквы/не-цифры
/// (пробел, `_`, `-`, `.`, скобки и т.п.), а также переход буква↔цифра.
pub fn tokenize(text: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut previous_kind = 0_u8;
    let flush = |tokens: &mut Vec<String>, current: &mut String| {
        if !current.is_empty() {
            tokens.push(std::mem::take(current));
        }
    };
    for character in text.chars() {
        let kind = if character.is_alphabetic() {
            1
        } else if character.is_numeric() {
            2
        } else {
            0
        };
        if kind == 0 {
            flush(&mut tokens, &mut current);
            previous_kind = 0;
            continue;
        }
        if previous_kind != 0 && previous_kind != kind {
            flush(&mut tokens, &mut current);
        }
        current.extend(character.to_lowercase());
        previous_kind = kind;
    }
    flush(&mut tokens, &mut current);
    tokens
}

fn token_sequence_matches(tokens: &[String], keyword_tokens: &[String]) -> bool {
    if keyword_tokens.is_empty() || keyword_tokens.len() > tokens.len() {
        return false;
    }
    tokens
        .windows(keyword_tokens.len())
        .any(|window| window == keyword_tokens)
}

/// Совпадает ли ключевое слово с именем файла строго по границам токенов.
/// `ира` совпадёт с `Ира_фото.jpg`, но не с `Ирина.jpg` или `кира.jpg`.
pub fn keyword_matches(file_stem: &str, keyword: &str) -> bool {
    let tokens = tokenize(file_stem);
    let keyword_tokens = tokenize(keyword);
    token_sequence_matches(&tokens, &keyword_tokens)
}

fn push_unique(out: &mut Vec<String>, value: &str) {
    let value = value.trim().to_lowercase();
    if !value.is_empty() && !out.iter().any(|existing| existing == &value) {
        out.push(value);
    }
}

fn ru_to_latin(word: &str) -> String {
    let mut out = String::new();
    for character in word.chars() {
        let piece: &str = match character {
            'а' => "a",
            'б' => "b",
            'в' => "v",
            'г' => "g",
            'д' => "d",
            'е' | 'ё' => "e",
            'ж' => "zh",
            'з' => "z",
            'и' => "i",
            'й' => "y",
            'к' => "k",
            'л' => "l",
            'м' => "m",
            'н' => "n",
            'о' => "o",
            'п' => "p",
            'р' => "r",
            'с' => "s",
            'т' => "t",
            'у' => "u",
            'ф' => "f",
            'х' => "kh",
            'ц' => "ts",
            'ч' => "ch",
            'ш' => "sh",
            'щ' => "shch",
            'ъ' | 'ь' => "",
            'ы' => "y",
            'э' => "e",
            'ю' => "yu",
            'я' => "ya",
            other => {
                out.push(other);
                continue;
            }
        };
        out.push_str(piece);
    }
    out
}

/// Транслитерация латиницы в кириллицу с эвристиками для `y`/`yu`/`ya`.
/// Возвращает несколько допустимых вариантов (например, `Yni` → `юни`, `уни`).
pub fn latin_to_cyrillic_variants(word: &str) -> Vec<String> {
    let lower = word.to_lowercase();
    if !lower.is_ascii() {
        return Vec::new();
    }
    let bytes = lower.as_bytes();
    let mut results = vec![String::new()];
    let mut index = 0;
    let push_options = |results: &mut Vec<String>, options: &[&str]| {
        let mut next = Vec::new();
        for base in results.iter() {
            for option in options {
                let mut value = base.clone();
                value.push_str(option);
                if next.len() < 48 {
                    next.push(value);
                }
            }
        }
        *results = next;
    };
    while index < bytes.len() {
        let remaining = &lower[index..];
        let before = if index == 0 {
            None
        } else {
            lower[..index].chars().next_back()
        };
        let (options, step): (Vec<&str>, usize) = if remaining.starts_with("shch") {
            (vec!["щ"], 4)
        } else if remaining.starts_with("sch") {
            (vec!["щ"], 3)
        } else if remaining.starts_with("sh") {
            (vec!["ш"], 2)
        } else if remaining.starts_with("ch") {
            (vec!["ч"], 2)
        } else if remaining.starts_with("zh") {
            (vec!["ж"], 2)
        } else if remaining.starts_with("kh") {
            (vec!["х"], 2)
        } else if remaining.starts_with("ts") {
            (vec!["ц"], 2)
        } else if remaining.starts_with("ya") {
            (vec!["я"], 2)
        } else if remaining.starts_with("yu") {
            (vec!["ю"], 2)
        } else if remaining.starts_with("yo") {
            (vec!["ё", "е"], 2)
        } else if remaining.starts_with("ye") {
            (vec!["е", "ье"], 2)
        } else {
            let letter = remaining.as_bytes()[0] as char;
            match letter {
                'a' => (vec!["а"], 1),
                'b' => (vec!["б"], 1),
                'c' => (vec!["к", "ц"], 1),
                'd' => (vec!["д"], 1),
                'e' => (vec!["е", "э"], 1),
                'f' => (vec!["ф"], 1),
                'g' => (vec!["г", "дж"], 1),
                'h' => (vec!["х"], 1),
                'i' => (vec!["и", "ай"], 1),
                'j' => (vec!["дж", "й"], 1),
                'k' => (vec!["к"], 1),
                'l' => (vec!["л"], 1),
                'm' => (vec!["м"], 1),
                'n' => (vec!["н"], 1),
                'o' => (vec!["о"], 1),
                'p' => (vec!["п"], 1),
                'q' => (vec!["к"], 1),
                'r' => (vec!["р"], 1),
                's' => (vec!["с"], 1),
                't' => (vec!["т"], 1),
                'u' => (vec!["у"], 1),
                'v' => (vec!["в"], 1),
                'w' => (vec!["в"], 1),
                'x' => (vec!["кс"], 1),
                'y' => {
                    let at_start = before.is_none();
                    let after_vowel =
                        before.is_some_and(|c| matches!(c, 'a' | 'e' | 'i' | 'o' | 'u' | 'y'));
                    if at_start {
                        (vec!["ю", "у", "й", "ы"], 1)
                    } else if after_vowel {
                        (vec!["й", "и", "ы"], 1)
                    } else {
                        (vec!["ы", "и", "й"], 1)
                    }
                }
                'z' => (vec!["з"], 1),
                _ => (vec![""], 1),
            }
        };
        push_options(&mut results, &options);
        index += step;
    }
    let mut seen = HashSet::new();
    results.retain(|value| seen.insert(value.clone()));
    results
}

/// Морфологические вариации одного слова: склонения и уменьшительные формы.
pub fn morph_variants(word: &str) -> Vec<String> {
    let word = word.to_lowercase();
    if word.is_empty() {
        return Vec::new();
    }
    let mut out = vec![word.clone()];
    if word.chars().any(is_cyrillic) {
        let chars: Vec<char> = word.chars().collect();
        let last = chars[chars.len() - 1];
        let stem: String = chars[..chars.len() - 1].iter().collect();
        let previous = if chars.len() >= 2 {
            Some(chars[chars.len() - 2])
        } else {
            None
        };
        let mut forms: Vec<String> = Vec::new();
        match last {
            'а' => {
                let plural = if matches!(previous, Some('г' | 'к' | 'х' | 'ж' | 'ч' | 'ш' | 'щ'))
                {
                    "и"
                } else {
                    "ы"
                };
                for suffix in [
                    plural,
                    "е",
                    "у",
                    "ой",
                    "очка",
                    "очке",
                    "очку",
                    "очкой",
                    "ечка",
                    "ечке",
                    "ечку",
                    "ечкой",
                ] {
                    forms.push(format!("{stem}{suffix}"));
                }
            }
            'я' => {
                let mut suffixes = vec!["и", "е", "ю", "ей", "ею"];
                if previous != Some('и') {
                    suffixes.extend(["ечка", "ечке", "ечку", "ечкой"]);
                }
                for suffix in suffixes {
                    forms.push(format!("{stem}{suffix}"));
                }
            }
            'й' => {
                for suffix in ["я", "ю", "ем", "е", "и"] {
                    forms.push(format!("{stem}{suffix}"));
                }
            }
            'ь' => {
                for suffix in ["я", "ю", "ем", "е", "и"] {
                    forms.push(format!("{stem}{suffix}"));
                }
            }
            'о' | 'е' | 'ё' | 'и' | 'у' | 'ы' | 'э' | 'ю' => {}
            _ => {
                for suffix in ["а", "у", "ом", "е", "и", "ы"] {
                    forms.push(format!("{word}{suffix}"));
                }
            }
        }
        for form in forms {
            push_unique(&mut out, &form);
        }
    } else if word.chars().all(|c| c.is_ascii_alphabetic()) {
        if word.ends_with('s')
            || word.ends_with("sh")
            || word.ends_with("ch")
            || word.ends_with('x')
            || word.ends_with('z')
        {
            out.push(format!("{word}es"));
        } else if word.ends_with('y')
            && word.len() > 1
            && !matches!(
                word.chars().nth(word.len() - 2),
                Some('a' | 'e' | 'i' | 'o' | 'u')
            )
        {
            out.push(format!("{}ies", &word[..word.len() - 1]));
        } else {
            out.push(format!("{word}s"));
        }
    }
    out
}

fn add_word_family(out: &mut Vec<String>, word: &str) {
    let lower = word.to_lowercase();
    let variants = morph_variants(&lower);
    for variant in &variants {
        push_unique(out, variant);
    }
    if lower.chars().any(is_cyrillic) {
        for variant in &variants {
            let latin = ru_to_latin(variant);
            for form in morph_variants(&latin) {
                push_unique(out, &form);
            }
        }
    } else if lower.is_ascii() {
        // Для чисто латинских имён оставляем латинские формы и транслит без
        // русских падежных окончаний («ребел», а не «ребелом / ребелами»).
        for latin_form in latin_to_cyrillic_variants(&lower) {
            push_unique(out, &latin_form);
        }
    }
}

/// Автоматически генерирует все поисковые вариации для имени папки:
/// нижний регистр, склонения/уменьшительные формы, транслитерацию в обе стороны.
pub fn generate_keywords(folder_name: &str) -> Vec<String> {
    let base = normalized_name(folder_name);
    if base.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::new();
    push_unique(&mut out, &base);
    let words: Vec<String> = base
        .split(|c: char| !c.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .map(str::to_lowercase)
        .collect();
    for word in &words {
        add_word_family(&mut out, word);
    }
    out
}

/// Итоговый список ключевых слов цели: автоматические + ручные синонимы.
pub fn target_keywords(target: &OrganizerTarget) -> Vec<String> {
    let name = target
        .path
        .file_name()
        .map(|value| value.to_string_lossy().into_owned())
        .unwrap_or_default();
    let mut out = generate_keywords(&name);
    let mut custom: Vec<String> = Vec::new();
    for keyword in &target.custom_keywords {
        for piece in keyword.split([',', ';', '\n']) {
            let normalized = normalized_name(piece);
            if !normalized.is_empty() {
                custom.push(normalized);
            }
        }
    }
    for keyword in custom {
        push_unique(&mut out, &keyword);
        for word in keyword.split(|c: char| !c.is_alphanumeric()) {
            if !word.is_empty() {
                add_word_family(&mut out, word);
            }
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Раскладка по метаданным: очистка имён, шаблоны и вычисление назначения
// ---------------------------------------------------------------------------

/// Предел длины одного компонента пути в UTF-16 code units (Windows — 255).
const MAX_COMPONENT_UNITS: usize = 120;
const MAX_EXTENSION_UNITS: usize = 24;

fn utf16_units(text: &str) -> usize {
    text.encode_utf16().count()
}

fn truncate_units(text: &str, max_units: usize) -> String {
    let mut out = String::new();
    let mut used = 0;
    for character in text.chars() {
        let width = character.len_utf16();
        if used + width > max_units {
            break;
        }
        out.push(character);
        used += width;
    }
    out
}

/// Заменяет на `_` запрещённые в Windows символы и управляющие коды.
fn clean_forbidden(raw: &str) -> String {
    raw.chars()
        .map(|character| {
            if character.is_control()
                || matches!(
                    character,
                    '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*'
                )
            {
                '_'
            } else {
                character
            }
        })
        .collect()
}

/// Зарезервированное устройство Windows (`CON`, `NUL.txt`, `COM1`…).
fn is_reserved_component(name: &str) -> bool {
    let stem = name
        .split('.')
        .next()
        .unwrap_or(name)
        .trim_end_matches([' ', '.'])
        .to_ascii_uppercase();
    matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || (stem.len() == 4
            && (stem.starts_with("COM") || stem.starts_with("LPT"))
            && matches!(stem.as_bytes()[3], b'1'..=b'9'))
}

/// Очищает компонент, обрезает до `max_units` и при необходимости добавляет
/// `_` перед зарезервированным именем. Пустой результат означает «непригодно».
fn finish_component(raw: &str, max_units: usize) -> String {
    let cleaned = clean_forbidden(raw);
    let trimmed = cleaned.trim().trim_end_matches([' ', '.']).trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let mut out = truncate_units(trimmed, max_units);
    out = out.trim().trim_end_matches([' ', '.']).trim().to_string();
    if out.is_empty() {
        return String::new();
    }
    if is_reserved_component(&out) {
        out.insert(0, '_');
        if utf16_units(&out) > max_units {
            out = truncate_units(&out, max_units);
            out = out.trim().trim_end_matches([' ', '.']).trim().to_string();
        }
    }
    out
}

/// Очищает один компонент пути (папку или имя без расширения):
/// запрещённые `< > : " / \ | ? *` и управляющие символы → `_`;
/// обрезаются хвостовые точки/пробелы; зарезервированные имена получают
/// префикс `_`; слишком длинные компоненты безопасно укорачиваются.
/// Возвращает пустую строку, если пригодного имени не осталось.
pub fn sanitize_component(raw: &str) -> String {
    finish_component(raw, MAX_COMPONENT_UNITS)
}

/// Очищает имя файла, сохраняя расширение. Запрещённые символы (включая
/// разделители пути) заменяются на `_`, поэтому результат — всегда ровно
/// один компонент и не может выйти за пределы выбранной папки.
pub fn sanitize_file_name(raw: &str) -> Option<String> {
    let cleaned = clean_forbidden(raw);
    let trimmed = cleaned.trim().trim_end_matches([' ', '.']).trim();
    if trimmed.is_empty() {
        return None;
    }
    let (stem_raw, extension_raw) = match trimmed.rfind('.') {
        Some(position) if position > 0 && position + 1 < trimmed.len() => {
            (&trimmed[..position], &trimmed[position + 1..])
        }
        _ => (trimmed, ""),
    };
    let extension = truncate_units(
        extension_raw.trim_end_matches([' ', '.']),
        MAX_EXTENSION_UNITS,
    );
    let ext_units = if extension.is_empty() {
        0
    } else {
        utf16_units(&extension) + 1
    };
    let max_stem = MAX_COMPONENT_UNITS.saturating_sub(ext_units).max(16);
    let mut stem = finish_component(stem_raw, max_stem);
    if stem.is_empty() {
        stem = "_".to_string();
    }
    Some(if extension.is_empty() {
        stem
    } else {
        format!("{stem}.{extension}")
    })
}

/// Подставляет токены вида `{Год}` / `{Исполнитель}` в шаблон, очищает каждый
/// компонент и добавляет безопасное исходное имя файла (расширение сохраняется).
///
/// Компонент с отсутствующим или пустым значением токена опускается: так
/// `{Исполнитель}/{Альбом}` при пустом альбоме даёт `Исполнитель/файл`, а при
/// пустом исполнителе — `файл` в корне цели. Неизвестные `{...}` в шаблоне
/// игнорируются целым компонентом. Результат — относительный путь через `/`.
pub fn format_media_destination(
    template: &str,
    tokens: &[(&str, &str)],
    original_file_name: &str,
) -> Option<String> {
    let file_name = sanitize_file_name(original_file_name)?;
    let mut parts: Vec<String> = Vec::new();
    for raw_piece in template.split('/') {
        let piece = raw_piece.trim();
        if piece.is_empty() {
            continue;
        }
        let mut rendered = piece.to_string();
        let mut substituted = false;
        for (key, value) in tokens {
            let placeholder = format!("{{{key}}}");
            if rendered.contains(&placeholder) {
                rendered = rendered.replace(&placeholder, value);
                substituted = true;
            }
        }
        if !substituted || rendered.contains(['{', '}']) {
            continue;
        }
        let safe = sanitize_component(&rendered);
        if !safe.is_empty() {
            parts.push(safe);
        }
    }
    parts.push(file_name);
    Some(parts.join("/"))
}

/// Соединяет целевую папку с уже очищенным относительным назначением и
/// возвращает (папку для переноса, безопасное имя файла). Любой компонент
/// с `..`, лишним разделителем или путём вне `target` отклоняется.
pub fn resolve_destination(target: &Path, relative: &str) -> Option<(PathBuf, String)> {
    let mut pieces = relative.split('/').peekable();
    let mut directory = target.to_path_buf();
    let mut file_name: Option<String> = None;
    while let Some(piece) = pieces.next() {
        if piece.is_empty() || piece == "." || piece == ".." {
            return None;
        }
        if pieces.peek().is_none() {
            if sanitize_file_name(piece).as_deref() != Some(piece) {
                return None;
            }
            file_name = Some(piece.to_string());
        } else {
            if sanitize_component(piece) != piece {
                return None;
            }
            directory.push(piece);
        }
    }
    let file_name = file_name?;
    let destination = directory.join(&file_name);
    crate::system::is_within(target, &destination).then_some((directory, file_name))
}

/// Раскладка фото по дате: токены `Год`, `Месяц`, `День` (с нулевым паддингом).
pub fn plan_photo_layout(
    layout: PhotoLayout,
    date: crate::photo::MediaDate,
    source: crate::photo::CaptureTimeSource,
    file_name: &str,
) -> Option<LayoutDecision> {
    let year = format!("{:04}", date.year);
    let month = format!("{:02}", date.month);
    let day = format!("{:02}", date.day);
    let tokens = [
        ("Год", year.as_str()),
        ("Месяц", month.as_str()),
        ("День", day.as_str()),
    ];
    let relative = format_media_destination(layout.template(), &tokens, file_name)?;
    Some(LayoutDecision {
        relative,
        detail: format!("{}: {}", source.label(), date.display()),
        source: source.label().to_string(),
    })
}

/// Дата съёмки (EXIF DateTimeOriginal, иначе mtime) и вычисленное назначение
/// для фото. Ошибка означает, что дату получить не удалось.
pub fn plan_photo_destination(layout: PhotoLayout, path: &Path) -> Result<LayoutDecision, String> {
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| "не удалось прочитать имя файла".to_string())?;
    let (date, source) = crate::photo::read_photo_capture_time_info(path).ok_or_else(|| {
        "нет ни EXIF DateTimeOriginal, ни доступного времени изменения файла".to_string()
    })?;
    plan_photo_layout(layout, date, source, file_name)
        .ok_or_else(|| "не удалось построить безопасное имя файла".to_string())
}

/// Раскладка музыки по уже прочитанным тегам. При пустом/непригодном
/// исполнителе альбом тоже не используется — файл кладётся в корень цели
/// под исходным (очищенным) именем; при пустом альбоме остаётся папка
/// исполнителя.
pub fn plan_music_layout(
    layout: MusicLayout,
    artist: &str,
    album: &str,
    file_name: &str,
) -> Option<LayoutDecision> {
    let artist = sanitize_component(artist);
    let album = sanitize_component(album);
    if artist.is_empty() {
        let relative = format_media_destination(layout.template(), &[], file_name)?;
        return Some(LayoutDecision {
            relative,
            detail: "теги исполнителя/альбома пусты или непригодны — fallback на имя файла"
                .to_string(),
            source: "fallback: имя файла".to_string(),
        });
    }
    let album_token = match layout {
        MusicLayout::ArtistAlbum => album.as_str(),
        MusicLayout::Artist => "",
    };
    let tokens = [("Исполнитель", artist.as_str()), ("Альбом", album_token)];
    let relative = format_media_destination(layout.template(), &tokens, file_name)?;
    let (detail, source) = match layout {
        MusicLayout::ArtistAlbum if !album.is_empty() => (
            format!("теги: Исполнитель «{artist}», Альбом «{album}»"),
            "теги: исполнитель, альбом".to_string(),
        ),
        MusicLayout::ArtistAlbum => (
            format!("тег: Исполнитель «{artist}»; альбом не указан — файл в папке исполнителя"),
            "теги: только исполнитель".to_string(),
        ),
        MusicLayout::Artist => (
            format!("тег: Исполнитель «{artist}»"),
            "теги: исполнитель".to_string(),
        ),
    };
    Some(LayoutDecision {
        relative,
        detail,
        source,
    })
}

/// Теги «Исполнитель»/«Альбом» (lofty или встроенный ASF-парсер для WMA) и
/// вычисленное назначение. При ошибке чтения тегов используется fallback
/// на имя файла — ошибки здесь нет, кроме непригодного имени файла.
pub fn plan_music_destination(layout: MusicLayout, path: &Path) -> Result<LayoutDecision, String> {
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| "не удалось прочитать имя файла".to_string())?;
    let tags = crate::music::read_music_tags(path);
    let artist = tags.as_ref().map(|tags| tags.artist.as_str()).unwrap_or("");
    let album = tags.as_ref().map(|tags| tags.album.as_str()).unwrap_or("");
    plan_music_layout(layout, artist, album, file_name)
        .ok_or_else(|| "не удалось построить безопасное имя файла".to_string())
}

// ---------------------------------------------------------------------------
// Поиск кандидатов
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct Candidate {
    pub path: PathBuf,
    pub name: String,
    pub size: u64,
    pub kind: MediaKind,
    /// Вариант имени, по которому файл попал в список.
    pub keyword: String,
    /// Индексы целевых папок, под которые подошёл файл (2+ — конфликт).
    pub matched_targets: Vec<usize>,
}

impl Candidate {
    pub fn is_conflict(&self) -> bool {
        self.matched_targets.len() >= 2
    }
}

#[derive(Debug, Clone, Default)]
pub struct OrganizerScan {
    pub candidates: Vec<Candidate>,
    pub scanned: u64,
    pub skipped_inside_target: u64,
    pub errors: u64,
    /// Вычисленные назначения кандидатов в режимах по метаданным (ключ — путь).
    /// В режиме по имени карта пуста.
    pub layouts: HashMap<PathBuf, LayoutDecision>,
    /// Сколько файлов не удалось разложить (например, фото без даты).
    pub skipped_no_layout: u64,
    /// Первые причины пропуска — для понятного сообщения пользователю.
    pub skip_reasons: Vec<String>,
}

/// Живая телеметрия поиска: обновляется из фонового потока и читается
/// GUI-потоком без блокирующих вызовов.
#[derive(Debug, Default)]
pub struct ScanTelemetry {
    /// Сколько файлов подходит под фильтры (оценка до начала обхода).
    pub total: AtomicU64,
    /// Сколько файлов уже проверено.
    pub scanned: AtomicU64,
    /// Сколько совпадений найдено.
    pub found: AtomicU64,
    /// Обход завершён (успешно или по отмене).
    pub done: AtomicBool,
    /// Текущий каталог/статус обхода.
    pub current_dir: Mutex<String>,
}

impl ScanTelemetry {
    pub fn current_dir(&self) -> String {
        self.current_dir
            .lock()
            .map(|value| value.clone())
            .unwrap_or_default()
    }
}

fn same_directory(left: &Path, right: &Path) -> bool {
    let normalize = |path: &Path| {
        path.to_string_lossy()
            .replace('/', "\\")
            .trim_end_matches('\\')
            .to_lowercase()
    };
    normalize(left) == normalize(right)
}

fn inside_target(target: &Path, path: &Path) -> bool {
    same_directory(target, path) || crate::system::is_within(target, path)
}

fn kind_for_extension(extension: &str, kinds: &[MediaKind]) -> Option<MediaKind> {
    kinds
        .iter()
        .copied()
        .find(|kind| kind.supports_extension(extension))
}

/// Обходит источники и возвращает файлы, имя которых совпало с вариациями
/// хотя бы одной целевой папки. Содержимое целевых папок пропускается.
pub fn scan_candidates(
    sources: &[PathBuf],
    targets: &[OrganizerTarget],
    kinds: &[MediaKind],
) -> OrganizerScan {
    scan_candidates_with_cancel(sources, targets, kinds, Arc::new(AtomicBool::new(false)))
}

/// Поиск кандидатов с внешним флагом отмены.
pub fn scan_candidates_with_cancel(
    sources: &[PathBuf],
    targets: &[OrganizerTarget],
    kinds: &[MediaKind],
    cancel: Arc<AtomicBool>,
) -> OrganizerScan {
    scan_candidates_with_layout(sources, targets, kinds, OrganizerLayout::default(), cancel)
}

/// Поиск кандидатов с выбранной раскладкой.
///
/// * `Keywords` — прежний подбор по целым токенам имени и синонимам целей;
/// * `PhotoByDate` / `MusicByTags` — все файлы выбранного типа, для которых
///   удалось вычислить безопасное назначение внутри целевой папки. Для каждого
///   такого файла `matched_targets` содержит все цели (пользователь выбирает
///   одну при конфликте), а `scan.layouts` — относительное назначение.
fn is_protected_system_name(name: &std::ffi::OsStr) -> bool {
    name.to_str().is_some_and(|name| {
        matches!(
            name.to_ascii_lowercase().as_str(),
            "windows"
                | "program files"
                | "program files (x86)"
                | "programdata"
                | "$recycle.bin"
                | "system volume information"
                | "$windows.~bt"
                | "winsxs"
                | "system32"
                | "syswow64"
                | ".git"
                | "desktop.ini"
                | "thumbs.db"
        )
    })
}

pub fn scan_candidates_with_layout(
    sources: &[PathBuf],
    targets: &[OrganizerTarget],
    kinds: &[MediaKind],
    layout: OrganizerLayout,
    cancel: Arc<AtomicBool>,
) -> OrganizerScan {
    scan_candidates_with_layout_progress(
        sources,
        targets,
        kinds,
        layout,
        cancel,
        Arc::new(ScanTelemetry::default()),
    )
}

/// Предварительный подсчёт файлов, которые будут проверены, — нужен для
/// оценки оставшегося времени (ETA).
fn count_scan_files(
    sources: &[PathBuf],
    targets: &[OrganizerTarget],
    kinds: &[MediaKind],
    cancel: &AtomicBool,
) -> u64 {
    let mut total = 0_u64;
    for source in sources {
        if cancel.load(Ordering::Relaxed) || !source.is_dir() {
            continue;
        }
        let walker = WalkDir::new(source)
            .follow_links(false)
            .into_iter()
            .filter_entry(|entry| {
                if entry.depth() == 0 {
                    return true;
                }
                let path = entry.path();
                if entry.file_type().is_symlink() || is_protected_system_name(entry.file_name()) {
                    return false;
                }
                !targets
                    .iter()
                    .any(|target| inside_target(&target.path, path))
            });
        for entry in walker {
            if cancel.load(Ordering::Relaxed) {
                break;
            }
            let Ok(entry) = entry else {
                continue;
            };
            if !entry.file_type().is_file() {
                continue;
            }
            let path = entry.path();
            if targets
                .iter()
                .any(|target| inside_target(&target.path, path))
            {
                continue;
            }
            let Some(extension) = path.extension().and_then(|value| value.to_str()) else {
                continue;
            };
            if kind_for_extension(&extension.to_lowercase(), kinds).is_some() {
                total = total.saturating_add(1);
            }
        }
    }
    total
}

/// Поиск кандидатов с выбранной раскладкой и живой телеметрией.
pub fn scan_candidates_with_layout_progress(
    sources: &[PathBuf],
    targets: &[OrganizerTarget],
    kinds: &[MediaKind],
    layout: OrganizerLayout,
    cancel: Arc<AtomicBool>,
    telemetry: Arc<ScanTelemetry>,
) -> OrganizerScan {
    let mut scan = OrganizerScan::default();
    if targets.is_empty() || kinds.is_empty() {
        telemetry.done.store(true, Ordering::Relaxed);
        return scan;
    }
    let active_kinds: Vec<MediaKind> = kinds
        .iter()
        .copied()
        .filter(|kind| layout.mode.accepts(*kind))
        .collect();
    if active_kinds.is_empty() {
        telemetry.done.store(true, Ordering::Relaxed);
        return scan;
    }
    let estimated_total = count_scan_files(sources, targets, &active_kinds, &cancel);
    telemetry.total.store(estimated_total, Ordering::Relaxed);
    let keyword_mode = layout.mode == OrganizerMode::Keywords;
    let prepared: Vec<(usize, Vec<Vec<String>>)> = if keyword_mode {
        targets
            .iter()
            .enumerate()
            .map(|(index, target)| {
                (
                    index,
                    target_keywords(target)
                        .iter()
                        .map(|keyword| tokenize(keyword))
                        .filter(|tokens| !tokens.is_empty())
                        .collect(),
                )
            })
            .collect()
    } else {
        Vec::new()
    };
    let mut seen: HashSet<String> = HashSet::new();
    for source in sources {
        if cancel.load(Ordering::Relaxed) {
            break;
        }
        if !source.is_dir() {
            scan.errors = scan.errors.saturating_add(1);
            continue;
        }
        let walker = WalkDir::new(source)
            .follow_links(false)
            .into_iter()
            .filter_entry(|entry| {
                if entry.depth() == 0 {
                    return true;
                }
                let path = entry.path();
                if entry.file_type().is_symlink() {
                    return false;
                }
                if is_protected_system_name(entry.file_name()) {
                    return false;
                }
                !targets
                    .iter()
                    .any(|target| inside_target(&target.path, path))
            });
        for entry in walker {
            if cancel.load(Ordering::Relaxed) {
                break;
            }
            let entry = match entry {
                Ok(entry) => entry,
                Err(_) => {
                    scan.errors = scan.errors.saturating_add(1);
                    continue;
                }
            };
            if !entry.file_type().is_file() {
                continue;
            }
            let path = entry.path();
            if targets
                .iter()
                .any(|target| inside_target(&target.path, path))
            {
                scan.skipped_inside_target = scan.skipped_inside_target.saturating_add(1);
                continue;
            }
            let Some(extension) = path.extension().and_then(|value| value.to_str()) else {
                continue;
            };
            let extension = extension.to_lowercase();
            let Some(kind) = kind_for_extension(&extension, &active_kinds) else {
                continue;
            };
            scan.scanned = scan.scanned.saturating_add(1);
            telemetry.scanned.store(scan.scanned, Ordering::Relaxed);
            if let Some(parent) = path.parent() {
                if let Ok(mut current) = telemetry.current_dir.lock() {
                    let text = parent.display().to_string();
                    if *current != text {
                        *current = text;
                    }
                }
            }
            let Some(stem) = path.file_stem().and_then(|value| value.to_str()) else {
                continue;
            };
            let (matched_keyword, matched_targets, decision) = if keyword_mode {
                let tokens = tokenize(stem);
                let mut matched_targets = Vec::new();
                let mut matched_keyword = String::new();
                for (target_index, keyword_list) in &prepared {
                    if let Some(sequence) = keyword_list
                        .iter()
                        .find(|sequence| token_sequence_matches(&tokens, sequence))
                    {
                        matched_targets.push(*target_index);
                        if matched_keyword.is_empty() {
                            matched_keyword = sequence.join(" ");
                        }
                    }
                }
                if matched_targets.is_empty() {
                    continue;
                }
                (matched_keyword, matched_targets, None)
            } else {
                let planned = match layout.mode {
                    OrganizerMode::PhotoByDate => plan_photo_destination(layout.photo, path),
                    OrganizerMode::MusicByTags => plan_music_destination(layout.music, path),
                    OrganizerMode::Keywords => unreachable!("keyword_mode уже исключён"),
                };
                match planned {
                    Ok(decision) => (
                        decision.source.clone(),
                        (0..targets.len()).collect::<Vec<_>>(),
                        Some(decision),
                    ),
                    Err(reason) => {
                        scan.skipped_no_layout = scan.skipped_no_layout.saturating_add(1);
                        if scan.skip_reasons.len() < 20 {
                            let name = path
                                .file_name()
                                .map(|value| value.to_string_lossy().into_owned())
                                .unwrap_or_else(|| path.display().to_string());
                            scan.skip_reasons.push(format!("{name}: {reason}"));
                        }
                        continue;
                    }
                }
            };
            let display_path = path.display().to_string().to_lowercase();
            if !seen.insert(display_path) {
                continue;
            }
            let size = entry.metadata().map(|meta| meta.len()).unwrap_or(0);
            let name = path
                .file_name()
                .map(|value| value.to_string_lossy().into_owned())
                .unwrap_or_default();
            if let Some(decision) = &decision {
                scan.layouts.insert(path.to_path_buf(), decision.clone());
            }
            scan.candidates.push(Candidate {
                path: path.to_path_buf(),
                name,
                size,
                kind,
                keyword: matched_keyword,
                matched_targets,
            });
            telemetry
                .found
                .store(scan.candidates.len() as u64, Ordering::Relaxed);
        }
    }
    if cancel.load(Ordering::Relaxed) {
        telemetry
            .total
            .store(estimated_total.max(scan.scanned), Ordering::Relaxed);
    } else {
        telemetry.total.store(scan.scanned, Ordering::Relaxed);
    }
    telemetry.done.store(true, Ordering::Relaxed);
    scan.candidates.sort_by(|left, right| {
        left.name
            .to_lowercase()
            .cmp(&right.name.to_lowercase())
            .then_with(|| left.path.cmp(&right.path))
    });
    scan
}

// ---------------------------------------------------------------------------
// Безопасный перенос, дубликаты и отмена
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct MoveRequest {
    pub source: PathBuf,
    /// Папка назначения — фактический каталог, куда переносится файл
    /// (для раскладки по метаданным это цель + вычисленные подпапки).
    pub target_dir: PathBuf,
    /// Безопасное имя файла в `target_dir`. `None` — прежнее поведение:
    /// используется исходное имя файла. Значение обязано быть одним
    /// очищенным компонентом (см. `sanitize_file_name`).
    pub target_name: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MoveRecord {
    pub source: PathBuf,
    pub destination: PathBuf,
}

#[derive(Debug, Clone, Default)]
pub struct MoveOutcome {
    pub moved: Vec<MoveRecord>,
    /// (исходный файл, найденный идентичный файл в целевой папке)
    pub duplicates: Vec<(PathBuf, PathBuf)>,
    pub errors: Vec<String>,
    pub renamed: u64,
}

#[derive(Debug, Clone, Default)]
pub struct UndoOutcome {
    pub restored: usize,
    pub errors: Vec<String>,
    /// Записи, которые не удалось вернуть (их можно повторить).
    pub failed_records: Vec<MoveRecord>,
}

/// BLAKE3-хеш файла потоковым чтением.
pub fn blake3_file(path: &Path) -> io::Result<blake3::Hash> {
    let mut file = File::open(path)?;
    let mut hasher = blake3::Hasher::new();
    let mut buffer = [0_u8; 64 * 1024];
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(hasher.finalize())
}

/// Идентичность файлов: сначала размер, затем полный BLAKE3.
pub fn files_identical(left: &Path, right: &Path) -> io::Result<bool> {
    let left_meta = fs::metadata(left)?;
    let right_meta = fs::metadata(right)?;
    if !left_meta.is_file() || !right_meta.is_file() || left_meta.len() != right_meta.len() {
        return Ok(false);
    }
    Ok(blake3_file(left)? == blake3_file(right)?)
}

fn is_cross_device(error: &io::Error) -> bool {
    error.kind() == io::ErrorKind::CrossesDevices || error.raw_os_error() == Some(17)
}

/// Перенос без перезаписи. На Windows `fs::rename` не перезаписывает
/// существующий файл; при переносе между томами выполняется копирование
/// в новый файл (`create_new`) с последующим удалением исходника.
fn move_file_no_overwrite(source: &Path, destination: &Path) -> io::Result<()> {
    crate::removal::clear_readonly_for_removal(source)?;
    match fs::rename(source, destination) {
        Ok(()) => Ok(()),
        Err(error) if is_cross_device(&error) => {
            let mut input = File::open(source)?;
            let mut output = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(destination)?;
            if let Err(error) = io::copy(&mut input, &mut output) {
                drop(output);
                let _ = fs::remove_file(destination);
                return Err(error);
            }
            drop(output);
            if let Err(error) = fs::remove_file(source) {
                let _ = fs::remove_file(destination);
                return Err(error);
            }
            Ok(())
        }
        Err(error) => Err(error),
    }
}

fn suffixed_name(original: &str, index: u32) -> String {
    if index == 0 {
        return original.to_string();
    }
    let path = Path::new(original);
    let stem = path
        .file_stem()
        .map(|value| value.to_string_lossy().into_owned())
        .unwrap_or_else(|| original.to_string());
    match path.extension() {
        Some(extension) => format!("{stem} ({index}).{}", extension.to_string_lossy()),
        None => format!("{stem} ({index})"),
    }
}

/// Переносит файлы в целевые папки. Идентичные файлы пропускаются,
/// одноимённые файлы с другим содержимым получают суффикс ` (1)`, ` (2)`…
/// Ошибка на одном файле не прерывает обработку остальных.
pub fn execute_moves(requests: &[MoveRequest]) -> MoveOutcome {
    let mut outcome = MoveOutcome::default();
    for request in requests {
        if !request.source.is_file() {
            outcome
                .errors
                .push(format!("файл не найден: {}", request.source.display()));
            continue;
        }
        let source_name = request
            .source
            .file_name()
            .map(|value| value.to_string_lossy().into_owned());
        let original_name = match &request.target_name {
            Some(name) => match sanitize_file_name(name) {
                Some(safe) if safe == *name => safe,
                _ => {
                    outcome
                        .errors
                        .push(format!("некорректное имя назначения: {name}"));
                    continue;
                }
            },
            None => {
                let Some(name) = source_name else {
                    outcome
                        .errors
                        .push(format!("некорректное имя: {}", request.source.display()));
                    continue;
                };
                name
            }
        };
        if let Err(error) = fs::create_dir_all(&request.target_dir) {
            outcome
                .errors
                .push(format!("{}: {error}", request.target_dir.display()));
            continue;
        }
        let mut index = 0_u32;
        let placed = loop {
            let name = suffixed_name(&original_name, index);
            let destination = request.target_dir.join(&name);
            if destination.exists() {
                match files_identical(&request.source, &destination) {
                    Ok(true) => {
                        outcome
                            .duplicates
                            .push((request.source.clone(), destination));
                        break None;
                    }
                    Ok(false) => {
                        index += 1;
                        if index > 100_000 {
                            outcome.errors.push(format!(
                                "не удалось подобрать свободное имя для {}",
                                request.source.display()
                            ));
                            break None;
                        }
                        continue;
                    }
                    Err(error) => {
                        outcome
                            .errors
                            .push(format!("{}: {error}", request.source.display()));
                        break None;
                    }
                }
            }
            match move_file_no_overwrite(&request.source, &destination) {
                Ok(()) => {
                    if index > 0 {
                        outcome.renamed = outcome.renamed.saturating_add(1);
                    }
                    break Some(destination);
                }
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                    // Файл появился между проверкой и переносом: ещё раз
                    // проверим содержимое и при необходимости выберем суффикс.
                    index += 1;
                    if index > 100_000 {
                        outcome.errors.push(format!(
                            "не удалось подобрать свободное имя для {}",
                            request.source.display()
                        ));
                        break None;
                    }
                }
                Err(error) => {
                    outcome
                        .errors
                        .push(format!("{}: {error}", request.source.display()));
                    break None;
                }
            }
        };
        if let Some(destination) = placed {
            outcome.moved.push(MoveRecord {
                source: request.source.clone(),
                destination,
            });
        }
    }
    outcome
}

/// Возвращает перенесённые файлы обратно на исходные места (в обратном
/// порядке). Если исходное место занято, файл не перезаписывается.
pub fn undo_moves(records: &[MoveRecord]) -> UndoOutcome {
    let mut outcome = UndoOutcome::default();
    for record in records.iter().rev() {
        if !record.destination.is_file() {
            outcome
                .errors
                .push(format!("нет файла: {}", record.destination.display()));
            outcome.failed_records.push(record.clone());
            continue;
        }
        if record.source.exists() {
            outcome.errors.push(format!(
                "исходное место занято: {}",
                record.source.display()
            ));
            outcome.failed_records.push(record.clone());
            continue;
        }
        if let Some(parent) = record.source.parent() {
            if let Err(error) = fs::create_dir_all(parent) {
                outcome
                    .errors
                    .push(format!("{}: {error}", parent.display()));
                outcome.failed_records.push(record.clone());
                continue;
            }
        }
        match move_file_no_overwrite(&record.destination, &record.source) {
            Ok(()) => outcome.restored += 1,
            Err(error) => {
                outcome
                    .errors
                    .push(format!("{}: {error}", record.destination.display()));
                outcome.failed_records.push(record.clone());
            }
        }
    }
    outcome.failed_records.reverse();
    outcome
}

#[cfg(test)]
mod tests {
    use super::*;

    fn has(keywords: &[String], expected: &str) -> bool {
        keywords.iter().any(|keyword| keyword == expected)
    }

    #[test]
    fn russian_declensions_and_diminutives_are_generated() {
        let ira = generate_keywords("  Ира!  ");
        for expected in [
            "ира",
            "иры",
            "ире",
            "иру",
            "ирой",
            "ирочка",
            "ирочке",
            "ирочку",
            "ирочкой",
            "ирочка",
            "ira",
        ] {
            assert!(has(&ira, expected), "нет вариации {expected}: {ira:?}");
        }
        let ivan = generate_keywords("Иван");
        for expected in ["иван", "ивана", "ивану", "иваном", "иване", "иваны"]
        {
            assert!(has(&ivan, expected), "нет вариации {expected}: {ivan:?}");
        }
        let yuliya = generate_keywords("Юля");
        assert!(has(&yuliya, "юлечка"), "{yuliya:?}");
        assert!(has(&yuliya, "юли"), "{yuliya:?}");
    }

    #[test]
    fn transliteration_works_both_ways() {
        assert!(has(&generate_keywords("Ира"), "ira"));
        let yni = generate_keywords("Yni");
        assert!(has(&yni, "юни"), "{yni:?}");
        assert!(has(&yni, "уни"), "{yni:?}");
        assert!(has(&generate_keywords("Отпуск_2025"), "otpusk"));
        assert!(has(&generate_keywords("Ira"), "ira"));
        assert!(has(&generate_keywords("Ira"), "ире") || has(&generate_keywords("Ira"), "ира"));
    }

    #[test]
    fn manual_synonyms_are_merged_and_deduplicated() {
        let mut target = OrganizerTarget {
            path: PathBuf::from(r"D:\Фото\Ира"),
            custom_keywords: vec!["Ирина, Иришка; ирина".into()],
        };
        let keywords = target_keywords(&target);
        assert!(has(&keywords, "ирина"));
        assert!(has(&keywords, "иришка"));
        assert!(has(&keywords, "ира"));
        target.custom_keywords.clear();
        assert!(!has(&target_keywords(&target), "ирина"));
    }

    #[test]
    fn tokenizer_splits_on_separators_and_letter_digit_boundaries() {
        assert_eq!(
            tokenize("Ира_фото-2025 (море).jpg"),
            vec!["ира", "фото", "2025", "море", "jpg"]
        );
        assert_eq!(tokenize("Отпуск2025Финал"), vec!["отпуск", "2025", "финал"]);
        assert_eq!(tokenize("  ...  "), Vec::<String>::new());
    }

    #[test]
    fn keyword_matches_only_on_token_boundaries() {
        assert!(keyword_matches("Ира_море_2025", "ира"));
        assert!(keyword_matches("фото Иры", "иры"));
        assert!(keyword_matches("ira_photo", "ira"));
        assert!(!keyword_matches("Ирина_фото", "ира"));
        assert!(!keyword_matches("кира_фото", "ира"));
        assert!(!keyword_matches("irakli_photo", "ira"));
        assert!(!keyword_matches("Ира", "ирина"));
        assert!(keyword_matches("Отпуск-2025-море", "отпуск 2025"));
        assert!(!keyword_matches("отпуск2026", "отпуск 2025"));
    }

    #[test]
    fn scan_respects_targets_conflicts_and_target_subtrees() {
        let root = std::env::temp_dir().join(format!("vd_org_scan_{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let source = root.join("source");
        let ira = root.join("Ира");
        let olya = root.join("Оля");
        fs::create_dir_all(source.join("nested")).unwrap();
        fs::create_dir_all(&ira).unwrap();
        fs::create_dir_all(&olya).unwrap();
        fs::write(source.join("Ира_море.jpg"), b"a").unwrap();
        fs::write(source.join("отпуск_общий.jpg"), b"b").unwrap();
        fs::write(source.join("Ирина_портрет.jpg"), b"c").unwrap();
        fs::write(source.join("nested/Оля2025.mp4"), b"d").unwrap();
        fs::write(source.join("notes.txt"), b"e").unwrap();
        fs::write(ira.join("Ира_копия.jpg"), b"f").unwrap();
        let targets = vec![
            OrganizerTarget {
                path: ira.clone(),
                custom_keywords: vec!["отпуск".into()],
            },
            OrganizerTarget {
                path: olya.clone(),
                custom_keywords: vec!["отпуск".into()],
            },
        ];
        let scan = scan_candidates(std::slice::from_ref(&source), &targets, &MediaKind::ALL);
        let names: Vec<&str> = scan.candidates.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(
            names,
            vec!["Ира_море.jpg", "Оля2025.mp4", "отпуск_общий.jpg"]
        );
        let ira_file = scan
            .candidates
            .iter()
            .find(|c| c.name == "Ира_море.jpg")
            .unwrap();
        assert_eq!(ira_file.matched_targets, vec![0]);
        assert!(!ira_file.is_conflict());
        let conflict = scan
            .candidates
            .iter()
            .find(|c| c.name == "отпуск_общий.jpg")
            .unwrap();
        assert_eq!(conflict.matched_targets, vec![0, 1]);
        assert!(conflict.is_conflict());
        assert!(
            !names.contains(&"Ира_копия.jpg"),
            "файл внутри целевой папки не должен попадать в кандидаты"
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn moves_skip_identical_and_rename_different_without_overwrite() {
        let root = std::env::temp_dir().join(format!("vd_org_move_{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let source = root.join("source");
        let target = root.join("target");
        fs::create_dir_all(&source).unwrap();
        fs::create_dir_all(&target).unwrap();
        let same = source.join("Ира_дубликат.jpg");
        fs::write(&same, b"same-content").unwrap();
        fs::write(target.join("Ира_дубликат.jpg"), b"same-content").unwrap();
        let different = source.join("Ира_новое.jpg");
        fs::write(&different, b"new-content").unwrap();
        fs::write(target.join("Ира_новое.jpg"), b"old-content").unwrap();
        let requests = vec![
            MoveRequest {
                source: same.clone(),
                target_dir: target.clone(),
                target_name: None,
            },
            MoveRequest {
                source: different.clone(),
                target_dir: target.clone(),
                target_name: None,
            },
        ];
        let outcome = execute_moves(&requests);
        assert_eq!(outcome.moved.len(), 1);
        assert_eq!(outcome.duplicates.len(), 1);
        assert_eq!(outcome.renamed, 1);
        assert!(outcome.errors.is_empty(), "{:?}", outcome.errors);
        assert!(same.exists(), "дубликат должен остаться на месте");
        assert_eq!(
            fs::read(target.join("Ира_новое.jpg")).unwrap(),
            b"old-content"
        );
        let renamed = target.join("Ира_новое (1).jpg");
        assert_eq!(fs::read(&renamed).unwrap(), b"new-content");
        assert!(!different.exists());

        let undo = undo_moves(&outcome.moved);
        assert_eq!(undo.restored, 1);
        assert!(undo.errors.is_empty());
        assert_eq!(fs::read(&different).unwrap(), b"new-content");
        assert!(!renamed.exists());
        assert_eq!(
            fs::read(target.join("Ира_новое.jpg")).unwrap(),
            b"old-content"
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn undo_does_not_overwrite_occupied_source() {
        let root = std::env::temp_dir().join(format!("vd_org_undo_{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let source = root.join("file.jpg");
        let destination = root.join("moved.jpg");
        fs::write(&destination, b"moved").unwrap();
        fs::write(&source, b"new-occupant").unwrap();
        let undo = undo_moves(&[MoveRecord {
            source: source.clone(),
            destination: destination.clone(),
        }]);
        assert_eq!(undo.restored, 0);
        assert_eq!(undo.failed_records.len(), 1);
        assert_eq!(fs::read(&source).unwrap(), b"new-occupant");
        assert_eq!(fs::read(&destination).unwrap(), b"moved");
        let _ = fs::remove_dir_all(&root);
    }

    // -----------------------------------------------------------------------
    // Раскладка по метаданным
    // -----------------------------------------------------------------------

    fn metadata_test_root(tag: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!(
            "vd_org_{tag}_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|duration| duration.as_nanos())
                .unwrap_or(0)
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        root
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

    /// Минимальный JPEG с APP1 Exif (IFD0 → ExifIFD → DateTimeOriginal).
    fn exif_jpeg(date_time: &str, big_endian: bool) -> Vec<u8> {
        let ifd0 = 8_usize;
        let exif_ifd = ifd0 + 18;
        let ascii_offset = exif_ifd + 18;
        let count = date_time.len() + 1;
        let mut tiff = vec![0_u8; ascii_offset + count];
        tiff[0..2].copy_from_slice(if big_endian { b"MM" } else { b"II" });
        put_u16(&mut tiff, 2, 42, big_endian);
        put_u32(&mut tiff, 4, ifd0 as u32, big_endian);
        put_u16(&mut tiff, ifd0, 1, big_endian);
        let first = ifd0 + 2;
        put_u16(&mut tiff, first, 0x8769, big_endian);
        put_u16(&mut tiff, first + 2, 4, big_endian);
        put_u32(&mut tiff, first + 4, 1, big_endian);
        put_u32(&mut tiff, first + 8, exif_ifd as u32, big_endian);
        put_u16(&mut tiff, exif_ifd, 1, big_endian);
        let entry = exif_ifd + 2;
        put_u16(&mut tiff, entry, 0x9003, big_endian);
        put_u16(&mut tiff, entry + 2, 2, big_endian);
        put_u32(&mut tiff, entry + 4, count as u32, big_endian);
        put_u32(&mut tiff, entry + 8, ascii_offset as u32, big_endian);
        tiff[ascii_offset..ascii_offset + date_time.len()].copy_from_slice(date_time.as_bytes());

        let mut payload = b"Exif\0\0".to_vec();
        payload.extend_from_slice(&tiff);
        let mut jpeg = vec![0xFF, 0xD8, 0xFF, 0xE1];
        jpeg.extend_from_slice(&u16::try_from(payload.len() + 2).unwrap().to_be_bytes());
        jpeg.extend_from_slice(&payload);
        jpeg.extend_from_slice(&[0xFF, 0xDA, 0x00, 0x02]);
        jpeg
    }

    fn riff_chunk(id: &[u8; 4], payload: &[u8]) -> Vec<u8> {
        let mut chunk = id.to_vec();
        chunk.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        chunk.extend_from_slice(payload);
        if payload.len() % 2 == 1 {
            chunk.push(0);
        }
        chunk
    }

    /// WAV PCM с RIFF INFO-тегами IART (исполнитель) и IPRD (альбом).
    fn tagged_wav(artist: &str, album: &str) -> Vec<u8> {
        let mut fmt = Vec::new();
        fmt.extend_from_slice(&1_u16.to_le_bytes());
        fmt.extend_from_slice(&1_u16.to_le_bytes());
        fmt.extend_from_slice(&8000_u32.to_le_bytes());
        fmt.extend_from_slice(&8000_u32.to_le_bytes());
        fmt.extend_from_slice(&1_u16.to_le_bytes());
        fmt.extend_from_slice(&8_u16.to_le_bytes());

        let mut info = b"INFO".to_vec();
        for (id, value) in [(b"IART", artist), (b"IPRD", album)] {
            let mut value = value.as_bytes().to_vec();
            value.push(0);
            if value.len() % 2 == 1 {
                value.push(0);
            }
            info.extend_from_slice(id);
            info.extend_from_slice(&(value.len() as u32).to_le_bytes());
            info.extend_from_slice(&value);
        }
        let mut body = b"WAVE".to_vec();
        body.extend_from_slice(&riff_chunk(b"fmt ", &fmt));
        body.extend_from_slice(&riff_chunk(b"LIST", &info));
        body.extend_from_slice(&riff_chunk(b"data", &[0_u8; 16]));
        let mut wav = b"RIFF".to_vec();
        wav.extend_from_slice(&(body.len() as u32).to_le_bytes());
        wav.extend_from_slice(&body);
        wav
    }

    #[test]
    fn sanitization_rejects_invalid_reserved_traversal_and_long_names() {
        assert_eq!(
            sanitize_component(r#"AC/DC: "Live" <2024>?*|"#),
            "AC_DC_ _Live_ _2024____"
        );
        assert_eq!(sanitize_component("  Album...  "), "Album");
        assert_eq!(sanitize_component("CON"), "_CON");
        assert_eq!(sanitize_component("nul.txt"), "_nul.txt");
        assert_eq!(sanitize_component("COM1"), "_COM1");
        assert_eq!(sanitize_component("lpt9"), "_lpt9");
        assert_eq!(sanitize_component("COM0"), "COM0");
        assert_eq!(sanitize_component(".."), "");
        assert_eq!(sanitize_component("..."), "");
        assert_eq!(sanitize_component("..\\..\\evil"), ".._.._evil");
        assert!(!sanitize_component("..\\..\\evil").contains(['/', '\\']));
        assert_eq!(sanitize_component("a\u{0007}b\nc"), "a_b_c");
        let long = "Ж".repeat(300);
        let cleaned = sanitize_component(&long);
        assert_eq!(utf16_units(&cleaned), MAX_COMPONENT_UNITS);
        assert!(cleaned.chars().all(|c| c == 'Ж'));

        assert_eq!(
            sanitize_file_name("track.mp3").as_deref(),
            Some("track.mp3")
        );
        assert_eq!(sanitize_file_name("CON.txt").as_deref(), Some("_CON.txt"));
        assert_eq!(
            sanitize_file_name("..\\..\\evil.mp3").as_deref(),
            Some(".._.._evil.mp3")
        );
        assert_eq!(sanitize_file_name("  ...  "), None);
        let long_file = format!("{}.mp3", "A".repeat(300));
        let safe_file = sanitize_file_name(&long_file).unwrap();
        assert!(safe_file.ends_with(".mp3"));
        assert!(utf16_units(&safe_file) <= MAX_COMPONENT_UNITS);
    }

    #[test]
    fn photo_templates_fill_padded_tokens_deterministically() {
        let date = crate::photo::MediaDate::new(2024, 5, 6, 7, 8, 9).unwrap();
        let source = crate::photo::CaptureTimeSource::ExifDateTimeOriginal;
        let by_month =
            plan_photo_layout(PhotoLayout::YearMonth, date, source, "IMG_1.JPG").unwrap();
        assert_eq!(by_month.relative, "2024/05/IMG_1.JPG");
        assert!(by_month.detail.contains("EXIF DateTimeOriginal"));
        assert!(by_month.detail.contains("2024-05-06 07:08:09"));

        let by_day =
            plan_photo_layout(PhotoLayout::YearMonthDay, date, source, "IMG_1.JPG").unwrap();
        assert_eq!(by_day.relative, "2024/2024-05-06/IMG_1.JPG");

        let fallback = plan_photo_layout(
            PhotoLayout::YearMonth,
            date,
            crate::photo::CaptureTimeSource::FileModified,
            "x.png",
        )
        .unwrap();
        assert_eq!(fallback.relative, "2024/05/x.png");
        assert!(fallback.detail.contains("mtime"));
    }

    #[test]
    fn music_templates_substitute_tags_and_fall_back_to_file_name() {
        let both = plan_music_layout(
            MusicLayout::ArtistAlbum,
            "AC/DC",
            "Back: In Black",
            "01 Track.mp3",
        )
        .unwrap();
        assert_eq!(both.relative, "AC_DC/Back_ In Black/01 Track.mp3");
        let artist_only =
            plan_music_layout(MusicLayout::Artist, "Кино", "Группа крови", "track.flac").unwrap();
        assert_eq!(artist_only.relative, "Кино/track.flac");
        let no_album =
            plan_music_layout(MusicLayout::ArtistAlbum, "Кино", "", "track.flac").unwrap();
        assert_eq!(no_album.relative, "Кино/track.flac");
        let no_artist =
            plan_music_layout(MusicLayout::ArtistAlbum, "", "Альбом", "track.flac").unwrap();
        assert_eq!(no_artist.relative, "track.flac");
        assert!(no_artist.detail.contains("fallback"));
        let no_tags = plan_music_layout(MusicLayout::Artist, "", "", "CON.mp3").unwrap();
        assert_eq!(no_tags.relative, "_CON.mp3");
        let invalid_tags =
            plan_music_layout(MusicLayout::ArtistAlbum, "..", "CON", "track.flac").unwrap();
        assert_eq!(invalid_tags.relative, "track.flac");
    }

    #[test]
    fn format_media_destination_never_escapes_target() {
        let relative = format_media_destination(
            "{Исполнитель}/{Альбом}",
            &[("Исполнитель", "..\\..\\evil"), ("Альбом", "..")],
            "song.mp3",
        )
        .unwrap();
        assert_eq!(relative, ".._.._evil/song.mp3");
        assert!(!relative.contains("..\\"));
        let target = PathBuf::from(r"C:\Safe\Target");
        let (directory, file_name) = resolve_destination(&target, &relative).unwrap();
        assert_eq!(directory, target.join(".._.._evil"));
        assert_eq!(file_name, "song.mp3");
        assert!(crate::system::is_within(
            &target,
            &directory.join(&file_name)
        ));

        assert!(resolve_destination(&target, "../outside/song.mp3").is_none());
        assert!(resolve_destination(&target, "ok/../../song.mp3").is_none());
        assert!(resolve_destination(&target, r"ok\song.mp3").is_none());
        assert!(resolve_destination(&target, "ok/CON").is_none());
        assert!(resolve_destination(&target, "").is_none());
        assert!(format_media_destination("", &[], "   ").is_none());
    }

    #[test]
    fn metadata_scan_move_and_undo_preserve_overwrite_protection() {
        let root = metadata_test_root("meta_move");
        let source = root.join("source");
        let target = root.join("target");
        fs::create_dir_all(source.join("nested")).unwrap();
        fs::create_dir_all(target.join("2024").join("05")).unwrap();

        let jpeg_a = exif_jpeg("2024:05:06 07:08:09", true);
        let jpeg_b = exif_jpeg("2024:05:06 10:11:12", false);
        let jpeg_c = exif_jpeg("2024:05:06 12:13:14", true);
        let a = source.join("a.jpg");
        let b = source.join("nested").join("b.jpg");
        let c = source.join("c.jpg");
        fs::write(&a, &jpeg_a).unwrap();
        fs::write(&b, &jpeg_b).unwrap();
        // Этот файл уже есть в цели с тем же содержимым — дубликат не переносится.
        fs::write(&c, &jpeg_c).unwrap();
        fs::write(target.join("2024").join("05").join("a.jpg"), b"old-a").unwrap();
        fs::write(target.join("2024").join("05").join("b.jpg"), b"old-b").unwrap();
        fs::write(target.join("2024").join("05").join("c.jpg"), &jpeg_c).unwrap();

        let targets = vec![OrganizerTarget {
            path: target.clone(),
            custom_keywords: Vec::new(),
        }];
        let layout = OrganizerLayout {
            mode: OrganizerMode::PhotoByDate,
            photo: PhotoLayout::YearMonth,
            music: MusicLayout::ArtistAlbum,
        };
        let scan = scan_candidates_with_layout(
            std::slice::from_ref(&source),
            &targets,
            &MediaKind::ALL,
            layout,
            Arc::new(AtomicBool::new(false)),
        );
        assert_eq!(
            scan.scanned, 3,
            "все фото активного типа должны быть просмотрены"
        );
        assert_eq!(scan.errors, 0);
        assert_eq!(scan.skipped_no_layout, 0, "{:?}", scan.skip_reasons);
        assert_eq!(scan.candidates.len(), 3);
        for candidate in &scan.candidates {
            assert_eq!(candidate.matched_targets, vec![0]);
            let decision = scan.layouts.get(&candidate.path).unwrap();
            assert_eq!(decision.relative, format!("2024/05/{}", candidate.name));
            assert!(decision.detail.contains("EXIF DateTimeOriginal"));
        }

        let mut requests = Vec::new();
        for candidate in &scan.candidates {
            let decision = scan.layouts.get(&candidate.path).unwrap();
            let (directory, file_name) = resolve_destination(&target, &decision.relative).unwrap();
            requests.push(MoveRequest {
                source: candidate.path.clone(),
                target_dir: directory,
                target_name: Some(file_name),
            });
        }
        let outcome = execute_moves(&requests);
        assert!(outcome.errors.is_empty(), "{:?}", outcome.errors);
        assert_eq!(outcome.moved.len(), 2);
        assert_eq!(outcome.duplicates.len(), 1);
        assert_eq!(outcome.renamed, 2);
        assert_eq!(
            fs::read(target.join("2024").join("05").join("a.jpg")).unwrap(),
            b"old-a",
            "существующее назначение не перезаписано"
        );
        assert_eq!(
            fs::read(target.join("2024").join("05").join("a (1).jpg")).unwrap(),
            jpeg_a
        );
        assert_eq!(
            fs::read(target.join("2024").join("05").join("b (1).jpg")).unwrap(),
            jpeg_b
        );
        assert!(!a.exists() && !b.exists());
        assert!(c.exists(), "дубликат остаётся на месте");

        let undo = undo_moves(&outcome.moved);
        assert_eq!(undo.restored, 2);
        assert!(undo.errors.is_empty(), "{:?}", undo.errors);
        assert_eq!(fs::read(&a).unwrap(), jpeg_a);
        assert_eq!(fs::read(&b).unwrap(), jpeg_b);
        assert!(!target.join("2024").join("05").join("a (1).jpg").exists());
        assert!(!target.join("2024").join("05").join("b (1).jpg").exists());
        assert_eq!(
            fs::read(target.join("2024").join("05").join("a.jpg")).unwrap(),
            b"old-a"
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn photo_scan_uses_mtime_when_exif_is_missing_or_broken() {
        use chrono::TimeZone;
        let root = metadata_test_root("photo_mtime");
        let source = root.join("source");
        let target = root.join("target");
        fs::create_dir_all(&source).unwrap();
        fs::create_dir_all(&target).unwrap();
        let plain = source.join("plain.jpg");
        fs::write(&plain, b"not a jpeg at all").unwrap();
        let local = chrono::Local
            .with_ymd_and_hms(2023, 7, 9, 15, 30, 0)
            .single()
            .unwrap();
        File::options()
            .write(true)
            .open(&plain)
            .unwrap()
            .set_modified(local.with_timezone(&chrono::Utc).into())
            .unwrap();

        let (date, source_kind) = crate::photo::read_photo_capture_time_info(&plain).unwrap();
        assert_eq!(source_kind, crate::photo::CaptureTimeSource::FileModified);
        assert_eq!((date.year, date.month, date.day), (2023, 7, 9));
        assert_eq!((date.hour, date.minute), (15, 30));

        let decision = plan_photo_destination(PhotoLayout::YearMonthDay, &plain).unwrap();
        assert_eq!(decision.relative, "2023/2023-07-09/plain.jpg");
        assert!(decision.detail.contains("mtime"));
        let missing = plan_photo_destination(PhotoLayout::YearMonth, &root.join("absent.jpg"));
        assert!(missing.is_err());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn music_scan_reads_real_tags_and_falls_back_without_them() {
        let root = metadata_test_root("music_scan");
        let source = root.join("source");
        let target = root.join("target");
        fs::create_dir_all(&source).unwrap();
        fs::create_dir_all(&target).unwrap();
        let tagged = source.join("tagged.wav");
        fs::write(&tagged, tagged_wav("Кино", "Группа крови")).unwrap();
        let untagged = source.join("untagged.mp3");
        fs::write(&untagged, b"definitely not an mp3 file").unwrap();

        let tags = crate::music::read_music_tags(&tagged);
        assert_eq!(
            tags.as_ref()
                .map(|tags| (tags.artist.as_str(), tags.album.as_str())),
            Some(("Кино", "Группа крови")),
            "RIFF INFO теги должны читаться через lofty: {tags:?}"
        );
        let decision = plan_music_destination(MusicLayout::ArtistAlbum, &tagged).unwrap();
        assert_eq!(decision.relative, "Кино/Группа крови/tagged.wav");

        let fallback = plan_music_destination(MusicLayout::ArtistAlbum, &untagged).unwrap();
        assert_eq!(fallback.relative, "untagged.mp3");
        assert!(fallback.detail.contains("fallback"));

        let targets = vec![OrganizerTarget {
            path: target.clone(),
            custom_keywords: Vec::new(),
        }];
        let scan = scan_candidates_with_layout(
            std::slice::from_ref(&source),
            &targets,
            &MediaKind::ALL,
            OrganizerLayout {
                mode: OrganizerMode::MusicByTags,
                photo: PhotoLayout::YearMonth,
                music: MusicLayout::ArtistAlbum,
            },
            Arc::new(AtomicBool::new(false)),
        );
        assert_eq!(scan.candidates.len(), 2, "{:?}", scan.skip_reasons);
        assert_eq!(
            scan.layouts.get(&tagged).map(|d| d.relative.as_str()),
            Some("Кино/Группа крови/tagged.wav")
        );
        assert_eq!(
            scan.layouts.get(&untagged).map(|d| d.relative.as_str()),
            Some("untagged.mp3")
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn keyword_scan_still_ignores_metadata_candidates_and_has_no_layouts() {
        let root = metadata_test_root("keyword_compat");
        let source = root.join("source");
        fs::create_dir_all(&source).unwrap();
        fs::write(source.join("Ира_море.jpg"), b"a").unwrap();
        fs::write(source.join("random_photo.jpg"), b"b").unwrap();
        let targets = vec![OrganizerTarget {
            path: root.join("Ира"),
            custom_keywords: Vec::new(),
        }];
        let scan = scan_candidates_with_cancel(
            std::slice::from_ref(&source),
            &targets,
            &MediaKind::ALL,
            Arc::new(AtomicBool::new(false)),
        );
        assert_eq!(scan.candidates.len(), 1);
        assert_eq!(scan.candidates[0].name, "Ира_море.jpg");
        assert!(scan.layouts.is_empty());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn legacy_config_json_defaults_to_keyword_layout() {
        // Так выглядит старый config.json без новых полей раскладки.
        let json = r#"{"targets":[],"sources":[],"include_video":true,"include_photo":true,"include_music":true}"#;
        let config: OrganizerConfig = serde_json::from_str(json).unwrap();
        assert_eq!(config.mode, OrganizerMode::Keywords);
        assert_eq!(config.photo_layout, PhotoLayout::YearMonth);
        assert_eq!(config.music_layout, MusicLayout::ArtistAlbum);
        // Новые поля переживают сериализацию.
        let mut changed = config.clone();
        changed.mode = OrganizerMode::PhotoByDate;
        changed.photo_layout = PhotoLayout::YearMonthDay;
        changed.music_layout = MusicLayout::Artist;
        let restored: OrganizerConfig =
            serde_json::from_str(&serde_json::to_string(&changed).unwrap()).unwrap();
        assert_eq!(restored, changed);
    }

    #[test]
    fn execute_moves_rejects_unsafe_target_name() {
        let root = metadata_test_root("unsafe_name");
        let source = root.join("source");
        let target = root.join("target");
        fs::create_dir_all(&source).unwrap();
        fs::create_dir_all(&target).unwrap();
        let input = source.join("x.jpg");
        fs::write(&input, b"x").unwrap();
        let outcome = execute_moves(&[MoveRequest {
            source: input.clone(),
            target_dir: target.clone(),
            target_name: Some("../x.jpg".to_string()),
        }]);
        assert!(outcome.moved.is_empty());
        assert_eq!(outcome.errors.len(), 1);
        assert!(input.exists(), "исходник не должен пропасть");
        assert!(!root.join("x.jpg").exists());
        assert!(!target.join("x.jpg").exists());
        let _ = fs::remove_dir_all(&root);
    }
}
