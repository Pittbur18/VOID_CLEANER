//! Тёмный десктопный интерфейс VIDEO_DUPES на eframe/egui.

mod ambient_bg;
mod batch_rename_gui;
mod broken_files_gui;
mod charts;
mod inspector;
mod media_gui;
mod onboarding_gui;
mod organizer_targets_gui;
mod review;
mod screens;
mod smart_organizer_gui;
mod system_gui;
mod tools_gui;
mod video_gui;

use std::cell::RefCell;
use std::collections::{HashMap, HashSet, VecDeque};
use std::fs;
use std::ops::RangeInclusive;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::time::{Duration, Instant};

use crate::cli::min_size_bytes;
use crate::config::{self, AnimationMode, AppConfig, SearchMode, TabConfig, WindowBorderMode};
use crate::duplicates::{
    DuplicateGroup, HashStats, KeepStrategy, best_name_index, keep_index,
    reclaimable_bytes_for_selection,
};
use crate::fx::{
    self, FREED_BANNER_SECONDS, REVIEW_FINISH_SECONDS, SCAN_CUT_SECONDS, SCAN_INTRO_SECONDS,
};
use crate::media::MediaKind;
use crate::progress::{Progress, Stage};
use crate::removal::{
    DeleteStats, RemovalFailureKind, RemovalMode, remove_scanned_file_detailed, validate_unchanged,
};
use crate::scan::{
    FileInfo, ScanStats, cached_hard_link_flag, scan_directory_with_exclusions_and_hidden,
};
use crate::session;
use crate::similar::{self, MediaTools, PreviewImage, SimilarOutcome, VideoMeta};
use crate::sound::{self, SoundEvent};
use egui::{
    Align, Align2, Color32, CornerRadius, FontData, FontDefinitions, FontFamily, FontId, Frame,
    LayerId, Layout, Margin, Order, Rect, RichText, Sense, Shape, Stroke, TextStyle, Ui, Vec2,
    pos2, vec2,
};

use inspector::winning_side;
use video_gui::video_cache_present;

/// Встроенный фоновый трек и собственный Windows-плеер (`waveOut`).
/// Цикл воспроизведения организует сам драйвер (`WHDR_BEGINLOOP | WHDR_ENDLOOP`),
/// поэтому отдельный программный цикл не нужен. Громкость задаёт `waveOutSetVolume`.
#[cfg(target_os = "windows")]
mod bg_music {
    use std::mem::size_of;
    use std::sync::Mutex;
    use std::time::Duration;
    use windows_sys::Win32::Media::Audio::{
        HWAVEOUT, WAVE_FORMAT_PCM, WAVEFORMATEX, WAVEHDR, WHDR_BEGINLOOP, WHDR_ENDLOOP,
        waveOutClose, waveOutOpen, waveOutPause, waveOutPrepareHeader, waveOutReset,
        waveOutRestart, waveOutSetVolume, waveOutUnprepareHeader, waveOutWrite,
    };

    static BG_MUSIC_RAW_WAV: &[u8] = include_bytes!("../assets/bg_music.wav");
    /// `WAVERR_STILLPLAYING`: заголовок ещё используется драйвером.
    const WAVERR_STILLPLAYING: u32 = 33;
    /// `WAVE_MAPPER`: устройство вывода по умолчанию.
    const WAVE_MAPPER: u32 = u32::MAX;

    /// Формат 16-битного PCM из `fmt `-чанка встроенного WAV.
    struct PcmFormat {
        channels: u16,
        sample_rate: u32,
        avg_bytes_per_sec: u32,
        block_align: u16,
    }

    /// Ресурсы открытого устройства `waveOut`. Доступ сериализован мьютексом:
    /// ими пользуются UI-поток (пауза/громкость), drop и WinAPI.
    struct Shared {
        device: HWAVEOUT,
        header: Box<WAVEHDR>,
        /// Владеет памятью, на которую указывает `header.lpData`.
        _buffer: Vec<u8>,
    }

    // SAFETY: доступ к `Shared` сериализован мьютексом; WinAPI `waveOut`
    // допускает вызовы из любого потока, а буфер и заголовок живут ровно
    // столько же, сколько сам Player, и не покидают его.
    unsafe impl Send for Shared {}

    /// Активное устройство `waveOut`: зацикленный заголовок и буфер PCM.
    /// Цикл воспроизведения выполняет сам драйвер, фоновый поток не создаётся.
    struct Player {
        shared: Mutex<Shared>,
        volume: u8,
        paused: bool,
    }

    /// Единственный фоновый плеер. `PlaySoundW` UI-звуков его не трогает.
    static PLAYER: Mutex<Option<Player>> = Mutex::new(None);

    fn lock_player() -> std::sync::MutexGuard<'static, Option<Player>> {
        PLAYER
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Находит `data`-чанк 16-битного PCM WAV: `(начало данных, конец данных)`.
    fn pcm16_data_range(raw: &[u8]) -> Option<(usize, usize)> {
        if raw.len() < 12 || &raw[..4] != b"RIFF" || &raw[8..12] != b"WAVE" {
            return None;
        }
        let mut offset = 12usize;
        let mut is_pcm16 = false;
        while offset + 8 <= raw.len() {
            let chunk_id = &raw[offset..offset + 4];
            let chunk_size = u32::from_le_bytes([
                raw[offset + 4],
                raw[offset + 5],
                raw[offset + 6],
                raw[offset + 7],
            ]) as usize;
            let body = offset + 8;
            let end = body.saturating_add(chunk_size).min(raw.len());
            if chunk_id == b"fmt " && end.saturating_sub(body) >= 16 {
                let format_tag = u16::from_le_bytes([raw[body], raw[body + 1]]);
                let bits_per_sample = u16::from_le_bytes([raw[body + 14], raw[body + 15]]);
                is_pcm16 = format_tag == 1 && bits_per_sample == 16;
            } else if chunk_id == b"data" {
                return (is_pcm16 && end > body).then_some((body, end));
            }
            let next = body
                .saturating_add(chunk_size)
                .saturating_add(chunk_size & 1);
            if next <= offset || next > raw.len() {
                break;
            }
            offset = next;
        }
        None
    }

    /// Разбирает `fmt `-чанк и возвращает параметры 16-битного PCM.
    fn pcm16_format(raw: &[u8]) -> Option<PcmFormat> {
        if raw.len() < 12 || &raw[..4] != b"RIFF" || &raw[8..12] != b"WAVE" {
            return None;
        }
        let mut offset = 12usize;
        while offset + 8 <= raw.len() {
            let chunk_id = &raw[offset..offset + 4];
            let chunk_size = u32::from_le_bytes([
                raw[offset + 4],
                raw[offset + 5],
                raw[offset + 6],
                raw[offset + 7],
            ]) as usize;
            let body = offset + 8;
            let end = body.saturating_add(chunk_size).min(raw.len());
            if chunk_id == b"fmt " && end.saturating_sub(body) >= 16 {
                let format_tag = u16::from_le_bytes([raw[body], raw[body + 1]]);
                let channels = u16::from_le_bytes([raw[body + 2], raw[body + 3]]);
                let sample_rate = u32::from_le_bytes([
                    raw[body + 4],
                    raw[body + 5],
                    raw[body + 6],
                    raw[body + 7],
                ]);
                let avg_bytes_per_sec = u32::from_le_bytes([
                    raw[body + 8],
                    raw[body + 9],
                    raw[body + 10],
                    raw[body + 11],
                ]);
                let block_align = u16::from_le_bytes([raw[body + 12], raw[body + 13]]);
                let bits_per_sample = u16::from_le_bytes([raw[body + 14], raw[body + 15]]);
                if format_tag == 1
                    && bits_per_sample == 16
                    && channels > 0
                    && sample_rate > 0
                    && block_align > 0
                {
                    return Some(PcmFormat {
                        channels,
                        sample_rate,
                        avg_bytes_per_sec,
                        block_align,
                    });
                }
                return None;
            }
            let next = body
                .saturating_add(chunk_size)
                .saturating_add(chunk_size & 1);
            if next <= offset || next > raw.len() {
                break;
            }
            offset = next;
        }
        None
    }

    /// Линейная шкала `0..=100` → 16-битная громкость канала.
    /// При 100% возвращается `u16::MAX`, при 0% — тишина.
    fn volume_scalar(volume: u8) -> u16 {
        (u32::from(volume.min(100)) * u32::from(u16::MAX) / 100) as u16
    }

    /// Упаковывает одинаковую громкость левого и правого каналов для
    /// `waveOutSetVolume`: старшее слово — левый канал, младшее — правый.
    fn device_volume(volume: u8) -> u32 {
        let channel = u32::from(volume_scalar(volume));
        (channel << 16) | channel
    }

    impl Player {
        /// Открывает отдельное устройство `waveOut` и запускает PCM по кругу.
        fn new(volume: u8) -> Option<Self> {
            // PCM всегда остаётся на unity gain: громкость задаёт устройство
            // через `waveOutSetVolume`, поэтому слайдер реагирует мгновенно
            // без пересоздания потока и без щелчков.
            let wav = BG_MUSIC_RAW_WAV;
            let format = pcm16_format(wav)?;
            let (start, end) = pcm16_data_range(wav)?;
            let end = start + ((end - start) / 2) * 2;
            if end <= start {
                return None;
            }
            let mut pcm = wav[start..end].to_vec();
            let wave_format = WAVEFORMATEX {
                wFormatTag: WAVE_FORMAT_PCM as u16,
                nChannels: format.channels,
                nSamplesPerSec: format.sample_rate,
                nAvgBytesPerSec: format.avg_bytes_per_sec,
                nBlockAlign: format.block_align,
                wBitsPerSample: 16,
                cbSize: 0,
            };
            let mut device: HWAVEOUT = std::ptr::null_mut();
            // SAFETY: `wave_format` валиден на время вызова, callback не нужен
            // (`fdwOpen = 0`), поэтому устройство только заполняет `device`.
            let opened = unsafe { waveOutOpen(&mut device, WAVE_MAPPER, &wave_format, 0, 0, 0) };
            if opened != 0 || device.is_null() {
                return None;
            }
            // SAFETY: WAVEHDR — структура POD; все поля инициализируются ниже
            // либо остаются нулевыми, как требует WinAPI.
            let mut header: Box<WAVEHDR> = Box::new(unsafe { std::mem::zeroed() });
            header.lpData = pcm.as_mut_ptr().cast();
            header.dwBufferLength = pcm.len() as u32;
            header.dwFlags = WHDR_BEGINLOOP | WHDR_ENDLOOP;
            header.dwLoops = u32::MAX;
            let header_bytes = size_of::<WAVEHDR>() as u32;
            // SAFETY: `device` открыт, `header` живёт в Box до конца Player.
            let prepared = unsafe { waveOutPrepareHeader(device, header.as_mut(), header_bytes) };
            if prepared != 0 {
                // SAFETY: устройство открыто и больше не используется.
                unsafe { waveOutClose(device) };
                return None;
            }
            // SAFETY: заголовок подготовлен, буфер принадлежит `pcm` и
            // остаётся на месте при перемещении Vec (данные лежат в куче).
            let written = unsafe { waveOutWrite(device, header.as_mut(), header_bytes) };
            if written != 0 {
                // SAFETY: освобождаем подготовленный заголовок и устройство.
                unsafe {
                    waveOutReset(device);
                    waveOutUnprepareHeader(device, header.as_mut(), header_bytes);
                    waveOutClose(device);
                }
                return None;
            }
            let player = Self {
                shared: Mutex::new(Shared {
                    device,
                    header,
                    _buffer: pcm,
                }),
                volume,
                paused: false,
            };
            player.apply_volume(volume);
            Some(player)
        }

        fn resources(&self) -> std::sync::MutexGuard<'_, Shared> {
            self.shared
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
        }

        /// Немедленно применяет громкость к открытому устройству.
        fn apply_volume(&self, volume: u8) {
            let resources = self.resources();
            // SAFETY: устройство открыто, пока жив Player.
            unsafe {
                waveOutSetVolume(resources.device, device_volume(volume));
            }
        }

        fn pause(&mut self) {
            if !self.paused {
                // SAFETY: `device` открыт, пока существует Player.
                let paused = {
                    let resources = self.resources();
                    unsafe { waveOutPause(resources.device) == 0 }
                };
                if paused {
                    self.paused = true;
                }
            }
        }

        fn resume(&mut self) {
            if self.paused {
                // SAFETY: `device` открыт, пока существует Player.
                let resumed = {
                    let resources = self.resources();
                    unsafe { waveOutRestart(resources.device) == 0 }
                };
                if resumed {
                    self.paused = false;
                }
            }
        }
    }

    impl Drop for Player {
        fn drop(&mut self) {
            let header_bytes = size_of::<WAVEHDR>() as u32;
            let resources = self.resources();
            let device = resources.device;
            // SAFETY: поле `header` и `_buffer` ещё живы; сначала останавливаем
            // устройство, дожидаемся освобождения заголовка и закрываем его.
            // После `waveOutClose` буфер можно освобождать.
            unsafe {
                waveOutReset(device);
                for _ in 0..100 {
                    let header_ptr = &*resources.header as *const WAVEHDR as *mut WAVEHDR;
                    let unprepared = waveOutUnprepareHeader(device, header_ptr, header_bytes);
                    if unprepared != WAVERR_STILLPLAYING {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(1));
                }
                waveOutClose(device);
            }
        }
    }

    /// Запускает трек по кругу с громкостью `0..=100`; `0` — тишина.
    pub fn start(volume: u8) {
        let volume = volume.min(100);
        let mut player = lock_player();
        if volume == 0 {
            if let Some(current) = player.as_mut() {
                if current.volume != 0 {
                    current.volume = 0;
                    current.apply_volume(0);
                }
                current.pause();
            }
            return;
        }
        if let Some(current) = player.as_mut() {
            if current.volume != volume {
                current.volume = volume;
                current.apply_volume(volume);
            }
            current.resume();
            return;
        }
        // Устройство ещё не открыто (первый запуск или прошлая попытка не
        // удалась) — открываем его с полной громкостью PCM и сразу выставляем
        // громкость устройства. UI-звуки на `PlaySoundW` это не затрагивает.
        *player = Player::new(volume);
    }

    /// Временно приостанавливает музыку (мьют, нулевая громкость, трей).
    pub fn pause() {
        let mut player = lock_player();
        if let Some(current) = player.as_mut() {
            current.pause();
        }
    }

    /// Немедленно останавливает воспроизведение и освобождает ресурсы.
    pub fn stop() {
        *lock_player() = None;
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn volume_scalar_has_unity_at_100_and_silence_at_0() {
            assert_eq!(volume_scalar(100), u16::MAX);
            assert_eq!(device_volume(100), u32::MAX);
            assert_eq!(volume_scalar(0), 0);
            assert_eq!(device_volume(0), 0);
            assert!(volume_scalar(50) > volume_scalar(10));
            assert_eq!(
                volume_scalar(250),
                u16::MAX,
                "значения выше 100% обрезаются"
            );
        }

        #[test]
        fn embedded_wav_has_pcm16_format_and_data() {
            let format = pcm16_format(BG_MUSIC_RAW_WAV).expect("fmt-чанк 16-битного PCM");
            assert!(format.channels > 0);
            assert!(format.sample_rate > 0);
            assert!(format.block_align > 0);
            let (start, end) = pcm16_data_range(BG_MUSIC_RAW_WAV).expect("data-чанк");
            assert!(end > start);
        }
    }
}

#[cfg(not(target_os = "windows"))]
mod bg_music {
    pub fn start(_volume: u8) {}
    pub fn pause() {}
    pub fn stop() {}
}

const BG: Color32 = Color32::from_rgb(11, 11, 13);
/// Непрозрачный обсидиановый фон главной шапки `#0A0C12`.
const HEADER_BG: Color32 = Color32::from_rgb(10, 12, 18);
/// Непрозрачный фон полосы подвкладок `#07080C`: под ней не просвечивает
/// прокручиваемое содержимое центральной панели.
const SUBTAB_BAR_BG: Color32 = Color32::from_rgb(7, 8, 12);
const CARD: Color32 = Color32::from_rgb(18, 18, 22);
const CARD_ALT: Color32 = Color32::from_rgb(23, 23, 28);
const CARD_BORDER: Color32 = Color32::from_rgb(34, 34, 40);
const TACTICAL_FILL: Color32 = Color32::from_rgb(17, 17, 21);
const ROW_ALT: Color32 = Color32::from_rgb(23, 23, 28);
const BORDER: Color32 = Color32::from_rgb(52, 52, 62);
const ACCENT: Color32 = Color32::from_rgb(184, 29, 36);
const ACCENT_BRIGHT: Color32 = Color32::from_rgb(229, 9, 20);
const TEXT: Color32 = Color32::from_rgb(226, 226, 230);
const MUTED: Color32 = Color32::from_rgb(136, 136, 148);
const WHITE: Color32 = Color32::from_rgb(248, 248, 250);
/// Подписи и значения правого инспектора: светлее общего MUTED.
pub(super) const INSPECTOR_LABEL: Color32 = Color32::from_rgb(184, 184, 196);
pub(super) const INSPECTOR_VALUE: Color32 = Color32::from_rgb(242, 242, 247);
/// Единая ширина левой панели настроек для всех разделов и подвкладок.
pub const LEFT_SIDEBAR_WIDTH: f32 = 288.0;
/// Единая ширина правого инспектора для всех разделов и подвкладок.
pub const RIGHT_INSPECTOR_WIDTH: f32 = 344.0;
/// Варианты масштаба интерфейса: `0` — «Авто (умный)», остальные —
/// точный ручной процент.
const UI_SCALE_OPTIONS: [(u16, &str); 5] = [
    (0, "Авто"),
    (90, "90%"),
    (100, "100%"),
    (110, "110%"),
    (120, "120%"),
];
/// Безопасный диапазон эффективного `pixels_per_point`.
const MIN_EFFECTIVE_PPP: f32 = 0.85;
const MAX_EFFECTIVE_PPP: f32 = 1.65;
/// Минимальный логический размер окна. Ширины панелей заданы в points:
/// 288 (левая) + 344 (правый инспектор) + 588 (центральная область) = 1220.
/// Минимум остаётся в points, поэтому запас между панелями не зависит от
/// масштаба, а физический размер окна следует за `effective_ppp`.
const MIN_WINDOW_WIDTH: f32 = LEFT_SIDEBAR_WIDTH + RIGHT_INSPECTOR_WIDTH + 588.0;
const MIN_WINDOW_HEIGHT: f32 = 720.0;
/// Отображаемая версия приложения.
const APP_VERSION: &str = concat!("v", env!("CARGO_PKG_VERSION"));
/// Зафиксированные габариты верхней части «ИНСПЕКТОРА» и видоискателя
/// «СИСТЕМНЫЙ МОНИТОР»: не зависят от вкладки и от ширины инспектора.
const INSPECTOR_HEADER_HEIGHT: f32 = 24.0;
/// Правый отступ шапки Инспектора под узкий скроллбар: статус не должен
/// уходить под ползунок.
const INSPECTOR_HEADER_RIGHT_CLEARANCE: f32 = 14.0;
const MONITOR_CARD_HEIGHT: f32 = 210.0;
const MONITOR_RADAR_RADIUS: f32 = 84.0;
const ACTIVE_TAB_SCANNING_ID: &str = "vd_active_tab_scanning";
const ABOUT_CARD_WIDTH: f32 = 430.0;
const ABOUT_CARD_HEIGHT: f32 = 600.0;
const ABOUT_CARD_PADDING: f32 = 26.0;
/// Верхняя граница блока обновлений внутри модалки «О ПРОЕКТЕ».
const ABOUT_UPDATER_TOP: f32 = 258.0;
const ABOUT_SHIMMER_SECONDS: f32 = 3.2;
/// Отступ полноэкранной модалки настроек от периметра окна.
const SETTINGS_MODAL_MARGIN: f32 = 16.0;
/// Длительность плавного открытия/закрытия модалки настроек, секунд.
const SETTINGS_MODAL_ANIMATION_SECONDS: f32 = 0.18;
/// Сколько секунд держится строка подтверждения под ссылками «О ПРОЕКТЕ».
const ABOUT_URL_FEEDBACK_SECONDS: f64 = 4.0;
/// Состояние фоновой попытки открыть ссылку из модалки «О ПРОЕКТЕ»:
/// 1 — браузер запущен, 2 — COM не сработал при повышенных привилегиях
/// и ссылку нужно скопировать в буфер обмена.
const URL_LAUNCH_OK: u8 = 1;
const URL_LAUNCH_NEEDS_CLIPBOARD: u8 = 2;
/// Канал (через `ctx.data`) для события «пользователь выбрал папку».
const FOLDER_PICK_EVENT_ID: &str = "vd_folder_pick_event";
const SCAN_TOAST_SECONDS: f64 = 7.0;
const THUMB_WIDTH: u32 = 160;
const THUMB_HEIGHT: u32 = 90;
const PREVIEW_WORKERS: usize = 4;

/// Пресеты минимального размера в левой панели (МБ для видео, КБ для фото/музыки).
const VIDEO_MIN_PRESETS: [(&str, f64); 4] = [
    ("1 МБ", 1.0),
    ("50 МБ", 50.0),
    ("100 МБ", 100.0),
    ("500 МБ", 500.0),
];
const PHOTO_MIN_PRESETS: [(&str, f64); 3] = [("10 КБ", 10.0), ("500 КБ", 500.0), ("2 МБ", 2048.0)];
const MUSIC_MIN_PRESETS: [(&str, f64); 3] = [("100 КБ", 100.0), ("1 МБ", 1024.0), ("5 МБ", 5120.0)];
/// Пресеты расширений: (подпись чипа, текст для поля, список расширений).
const VIDEO_FORMAT_PRESETS: [(&str, &str, &[&str]); 2] =
    [("ВСЕ", "", &[]), ("MP4/MKV", "mp4, mkv", &["mp4", "mkv"])];
const PHOTO_FORMAT_PRESETS: [(&str, &str, &[&str]); 3] = [
    ("ВСЕ", "", &[]),
    ("JPG/PNG", "jpg, png", &["jpg", "png"]),
    ("HEIC/AVIF", "heic, avif", &["heic", "avif"]),
];
const MUSIC_FORMAT_PRESETS: [(&str, &str, &[&str]); 3] = [
    ("ВСЕ", "", &[]),
    ("FLAC/WAV", "flac, wav", &["flac", "wav"]),
    ("MP3", "mp3", &["mp3"]),
];
const DOCUMENTS_MIN_PRESETS: [(&str, f64); 4] = [
    ("10 КБ", 10.0),
    ("1 МБ", 1024.0),
    ("10 МБ", 10240.0),
    ("100 МБ", 102400.0),
];
const DOCUMENTS_FORMAT_PRESETS: [(&str, &str, &[&str]); 4] = [
    ("ВСЕ", "", &[]),
    (
        "АРХИВЫ",
        "zip, rar, 7z, tar, gz, iso",
        &["zip", "rar", "7z", "tar", "gz", "iso"],
    ),
    (
        "ДОКУМЕНТЫ",
        "pdf, doc, docx, xls, xlsx, ppt, pptx, txt, rtf, epub, fb2",
        &[
            "pdf", "doc", "docx", "xls", "xlsx", "ppt", "pptx", "txt", "rtf", "epub", "fb2",
        ],
    ),
    ("УСТАНОВЩИКИ", "exe, msi", &["exe", "msi"]),
];

fn window_icon() -> Option<egui::IconData> {
    const ICO: &[u8] = include_bytes!("../assets/video_dupes.ico");
    let count = usize::from(u16::from_le_bytes(ICO.get(4..6)?.try_into().ok()?));
    let mut largest_png: Option<(u32, usize, usize)> = None;

    for index in 0..count {
        let entry = ICO.get(6 + index * 16..6 + (index + 1) * 16)?;
        let side = if entry[0] == 0 {
            256
        } else {
            u32::from(entry[0])
        };
        let length = u32::from_le_bytes(entry[8..12].try_into().ok()?) as usize;
        let start = u32::from_le_bytes(entry[12..16].try_into().ok()?) as usize;
        let end = start.checked_add(length)?;
        let embedded = ICO.get(start..end)?;
        if embedded.starts_with(b"\x89PNG\r\n\x1a\n")
            && largest_png.is_none_or(|(largest, _, _)| side > largest)
        {
            largest_png = Some((side, start, end));
        }
    }

    let (_, start, end) = largest_png?;
    let mut reader = png::Decoder::new(std::io::Cursor::new(&ICO[start..end]))
        .read_info()
        .ok()?;
    let mut rgba = vec![0; reader.output_buffer_size()?];
    let frame = reader.next_frame(&mut rgba).ok()?;
    if frame.color_type != png::ColorType::Rgba
        || frame.bit_depth != png::BitDepth::Eight
        || frame.width != frame.height
    {
        return None;
    }
    rgba.truncate(frame.buffer_size());
    Some(egui::IconData {
        rgba,
        width: frame.width,
        height: frame.height,
    })
}

pub fn run() -> eframe::Result<()> {
    run_with_options(false, None)
}

/// Запуск GUI сразу в системном трее (флаг `--minimized`).
pub fn run_minimized() -> eframe::Result<()> {
    run_with_options(true, None)
}

/// Запуск GUI с предварительно выбранной папкой-источником
/// (`VOID_CLEANER.exe "<папка>"` из контекстного меню Проводника).
pub fn run_with_folder(folder: PathBuf) -> eframe::Result<()> {
    run_with_options(false, Some(folder))
}

/// Запуск свёрнутого в трей GUI с предварительно выбранной папкой.
pub fn run_minimized_with_folder(folder: PathBuf) -> eframe::Result<()> {
    run_with_options(true, Some(folder))
}

fn run_with_options(minimized: bool, initial_folder: Option<PathBuf>) -> eframe::Result<()> {
    // GUI — единственный режим, где звук должен работать: снимаем возможную
    // CLI-блокировку до запуска окна и прогреваем audio-поток.
    crate::sound::enable_for_gui();
    // Лёгкий фоновый таймер ежедневной автосортировки живёт и в трее.
    crate::smart_organizer::spawn_auto_sort_timer();
    let viewport = egui::ViewportBuilder::default()
        .with_inner_size([1540.0, 930.0])
        .with_min_inner_size([MIN_WINDOW_WIDTH, MIN_WINDOW_HEIGHT])
        .with_clamp_size_to_monitor_size(true)
        .with_decorations(false)
        .with_transparent(false)
        .with_title(crate::smart_organizer::MAIN_WINDOW_TITLE);
    let viewport = match window_icon() {
        Some(icon) => viewport.with_icon(icon),
        None => viewport,
    };
    let options = eframe::NativeOptions {
        viewport,
        ..Default::default()
    };
    eframe::run_native(
        crate::smart_organizer::MAIN_WINDOW_TITLE,
        options,
        Box::new(move |cc| {
            let mut app = VideoDupesApp::new(cc);
            if let Some(folder) = initial_folder {
                app.select_initial_folder(folder);
            }
            app.start_minimized = minimized;
            if !minimized {
                app.apply_bg_music_state();
            }
            Ok(Box::new(app))
        }),
    )
}

impl VideoDupesApp {
    /// Делает переданную из командной строки папку единственным активным
    /// источником вкладки «ПОИСК ДУБЛИКАТОВ ФАЙЛОВ»: выбранные плитки дисков
    /// снимаются, а сканирование пойдёт строго по этой папке.
    fn select_initial_folder(&mut self, folder: PathBuf) {
        if !folder.is_dir() {
            return;
        }
        let absolute = std::path::absolute(&folder).unwrap_or(folder);
        self.config.folders = vec![absolute];
        normalize_folders(&mut self.config.folders);
        self.active_tab = AppTab::Video;
        self.last_dup_tab = AppTab::Video;
        self.last_active_tab = Some(AppTab::Video);
        self.config_dirty = true;
    }
}

/// Рендерит ключевые экраны приложения без окна, GPU и дисплея и сохраняет
/// их в `directory` как PNG. Используется скрытым флагом `--dump-ui-screens`.
pub fn dump_ui_screens(directory: &Path) -> Result<Vec<PathBuf>, String> {
    crate::sound::disable_for_cli();
    screens::dump_all(directory)
}

/// Состояние приложения для headless-рендера и тестов: без чтения
/// пользовательского конфига, дисков, сети и без запуска фоновых задач.
fn demo_app() -> VideoDupesApp {
    let (tx, rx) = mpsc::channel();
    let config = AppConfig {
        system_cleanup: Default::default(),
        folders: Vec::new(),
        exclusions: Vec::new(),
        min_size_mb: 1.0,
        extensions: Vec::new(),
        mode: SearchMode::Similar,
        similarity_threshold: 10,
        duration_tolerance: 1.5,
        notifications_enabled: false,
        sound_enabled: false,
        sound_tab_slash: false,
        sound_volume: sound::DEFAULT_SOUND_VOLUME,
        bg_music_enabled: true,
        bg_music_volume: 100,
        include_hidden: true,
        fast_scan_mode: false,
        hidden_files_notice_acknowledged: true,
        photo: TabConfig::photo_defaults(),
        music: TabConfig::music_defaults(),
        documents: TabConfig::documents_defaults(),
        portable: false,
        animations: AnimationMode::Full,
        window_border_mode: WindowBorderMode::Pulse,
        screen_shake_enabled: true,
        organizer: crate::organizer_targets::OrganizerConfig::default(),
        smart_organizer: crate::smart_organizer::SmartOrganizerConfig::default(),
        tools: config::ToolsConfig::default(),
        ui_scale_percent: 0,
    };
    let photo_tab = media_gui::MediaTabState::new(MediaKind::Photo, config.photo.clone());
    let music_tab = media_gui::MediaTabState::new(MediaKind::Music, config.music.clone());
    let docs_tab = media_gui::MediaTabState::new(MediaKind::Documents, config.documents.clone());
    let organizer = organizer_targets_gui::OrganizerTabState::new(&config.organizer);
    // Headless-рендер детерминирован: не зависит от реального журнала/Startup.
    let mut smart_organizer =
        smart_organizer_gui::SmartOrganizerTabState::new(&config.smart_organizer);
    smart_organizer.undo_available = false;
    smart_organizer.autostart_enabled = false;
    let mut batch_rename = batch_rename_gui::BatchRenameTabState::new();
    batch_rename.undo_available = false;
    let tools = tools_gui::ToolsState::new(&config.tools);
    let mut broken_files = broken_files_gui::BrokenFilesState::new(&[]);
    broken_files.undo_available = false;
    let steps_guide_anim_start = (config.animations == AnimationMode::Full).then(Instant::now);
    VideoDupesApp {
        extensions_input: config.extensions.join(", "),
        config,
        config_dirty: false,
        config_error: None,
        config_writes_enabled: false,
        applied_ui_scale: None,
        reposition_frames: 0,
        extensions_error: None,
        drives: Vec::new(),
        last_clicked_drive: None,
        media_tools: None,
        tx,
        rx,
        result: None,
        scanning: false,
        scan_intro_started: None,
        scan_progress: None,
        next_scan_id: 0,
        active_scan_id: 0,
        selected_file: None,
        groups_shown: 40,
        previews: HashMap::new(),
        thumbs: HashMap::new(),
        row_thumbs: RowThumbCache::default(),
        preview_queue: VecDeque::new(),
        preview_in_flight: 0,
        video_analysis_errors_open: false,
        review_open: false,
        compare_mode: true,
        review_finish: None,
        pending_delete_report: None,
        pending_hidden_notice_scan: None,
        freed_animation: None,
        folder_pick_animation: None,
        folder_showcase: FolderShowcaseState::default(),
        center_rect: None,
        removal_choice: RemovalChoice::Trash,
        deleting: false,
        hardlinking: false,
        delete_progress: None,
        status: None,
        last_delete_messages: Vec::new(),
        active_tab: AppTab::Video,
        scan_cut_seed: 0x51A7_C0DE,
        tab_cut_seed: 0x0B10_0D77,
        tab_blade_started: None,
        tab_transition_counter: 0,
        last_active_tab: None,
        last_tab_switch_time: f64::NEG_INFINITY,
        last_navigation_signature: None,
        // Легаси-состояние разреза экрана: внешние модули ещё присваивают
        // эти поля, но рендерер удалён и они больше нигде не читаются.
        system_cut_started: None,
        system_cut_seed: 0x5EED_5EED,
        system: system_gui::SystemTabState::new(),
        broken_files,
        organizer,
        smart_organizer,
        batch_rename,
        batch_rename_active: false,
        audit_log: crate::audit_log::AuditLog::default(),
        photo_tab,
        music_tab,
        docs_tab,
        tools,
        last_dup_tab: AppTab::Video,
        last_sys_tab: AppTab::Tails,
        last_sort_tab: AppTab::SortTargets,
        analysis_trash_confirm: None,
        copy_feedback: None,
        general_settings_open: false,
        settings_visibility: 0.0,
        settings_animation: None,
        about_open: false,
        about_visibility: 0.0,
        about_animation: None,
        about_last_opened_url: None,
        about_link_copied: false,
        about_fallback_copy: false,
        about_url_launch: None,
        updates: UpdateUiState::Idle,
        exit_for_update: false,
        startup_splash: StartupSplash::new(),
        steps_guide_anim_start,
        onboarding: onboarding_gui::OnboardingState::default(),
        onboarding_zones: onboarding_gui::OnboardingZones::default(),
        settings_tab: onboarding_gui::SettingsTab::General,
        settings_audit_active: false,
        cache_usage: config::CacheUsage::default(),
        result_search: String::new(),
        reference_folder: None,
        video_charts: charts::ChartsState::default(),
        video_chart_group: None,
        video_chart_extension: None,
        video_chart_scroll_to: None,
        start_minimized: false,
        in_tray: false,
        scan_toasts: VecDeque::new(),
        active_scan_toast: None,
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum GroupKind {
    Exact,
    Similar,
}

/// Внутренние разделы приложения. В шапке они сгруппированы в три главные
/// вкладки: «ПОИСК ДУБЛИКАТОВ ФАЙЛОВ», «ОЧИСТКА СИСТЕМЫ» и «СОРТИРОВКА»
/// (два независимых раздела: «ПО ЦЕЛЕВЫМ ПАПКАМ» и «УМНАЯ РАСКЛАДКА»).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum AppTab {
    Video,
    Photo,
    Music,
    Documents,
    System,
    BrokenFiles,
    Space,
    Tails,
    SortTargets,
    SortSmart,
}

impl AppTab {
    #[cfg(test)]
    fn from_media(kind: MediaKind) -> Self {
        match kind {
            MediaKind::Video => Self::Video,
            MediaKind::Photo => Self::Photo,
            MediaKind::Music => Self::Music,
            MediaKind::Documents => Self::Documents,
        }
    }

    fn is_duplicates(self) -> bool {
        matches!(
            self,
            Self::Video | Self::Photo | Self::Music | Self::Documents
        )
    }

    fn is_system(self) -> bool {
        matches!(
            self,
            Self::System | Self::BrokenFiles | Self::Space | Self::Tails
        )
    }

    fn is_sort(self) -> bool {
        matches!(self, Self::SortTargets | Self::SortSmart)
    }

    /// Раздел для тематического фонового водяного знака рабочей области.
    fn tab_kind(self) -> fx::TabKind {
        match self {
            Self::Video => fx::TabKind::Video,
            Self::Photo => fx::TabKind::Photo,
            Self::Music => fx::TabKind::Music,
            Self::Documents => fx::TabKind::Documents,
            Self::System => fx::TabKind::System,
            Self::BrokenFiles => fx::TabKind::BrokenFiles,
            Self::Space => fx::TabKind::Space,
            Self::Tails => fx::TabKind::Tails,
            Self::SortTargets => fx::TabKind::SortTargets,
            Self::SortSmart => fx::TabKind::SortSmart,
        }
    }

    /// Числовой ID раздела для смешивания в seed перехода вкладок.
    fn id(self) -> u32 {
        self as u32
    }
}

#[derive(Clone)]
struct GuiFile {
    info: FileInfo,
    meta: Option<VideoMeta>,
}

#[derive(Clone)]
struct GuiGroup {
    kind: GroupKind,
    files: Vec<GuiFile>,
    selected: HashSet<usize>,
    oldest: usize,
    newest: usize,
    best_name: usize,
    best_quality: Option<usize>,
    max_distance: Option<f64>,
    potential_reclaim: u64,
}

impl GuiGroup {
    fn from_files(kind: GroupKind, files: Vec<GuiFile>, max_distance: Option<f64>) -> Self {
        let infos: Vec<FileInfo> = files.iter().map(|file| file.info.clone()).collect();
        let mut reclaim_selected = vec![true; files.len()];
        if let Some((kept, _)) = files
            .iter()
            .enumerate()
            .max_by_key(|(_, file)| file.info.size)
        {
            reclaim_selected[kept] = false;
        }
        let potential_reclaim = reclaimable_bytes_for_selection(&infos, &reclaim_selected);
        let oldest = keep_index(&infos, KeepStrategy::Oldest);
        let newest = keep_index(&infos, KeepStrategy::Newest);
        let best_name = best_name_index(&infos);
        let best_quality = if kind == GroupKind::Similar {
            files
                .iter()
                .enumerate()
                .filter_map(|(index, file)| {
                    file.meta.as_ref().map(|meta| (index, meta.quality_key()))
                })
                .max_by(|(_, left), (_, right)| left.cmp(right))
                .map(|(index, _)| index)
        } else {
            None
        };
        Self {
            kind,
            files,
            selected: HashSet::new(),
            oldest,
            newest,
            best_name,
            best_quality,
            max_distance,
            potential_reclaim,
        }
    }

    fn total_bytes(&self) -> u64 {
        self.files.iter().map(|file| file.info.size).sum()
    }

    fn selected_bytes(&self) -> u64 {
        self.selected
            .iter()
            .filter_map(|index| self.files.get(*index))
            .map(|file| file.info.size)
            .sum()
    }

    fn potential_reclaim(&self) -> u64 {
        self.potential_reclaim
    }
}

#[derive(Clone)]
struct ScanModel {
    mode: SearchMode,
    groups: Vec<GuiGroup>,
    scanned_videos: u64,
    failed_analysis: usize,
    analysis_errors: Vec<String>,
    notice: Option<String>,
}

impl ScanModel {
    fn from_exact(groups: Vec<DuplicateGroup>, scan: ScanStats, notice: Option<String>) -> Self {
        let groups = groups
            .into_iter()
            .map(|group| {
                let files = group
                    .files
                    .into_iter()
                    .map(|info| GuiFile { info, meta: None })
                    .collect();
                GuiGroup::from_files(GroupKind::Exact, files, None)
            })
            .collect();
        Self {
            mode: SearchMode::Exact,
            groups,
            scanned_videos: scan.scanned_videos,
            failed_analysis: 0,
            analysis_errors: Vec::new(),
            notice,
        }
    }

    fn from_similar(outcome: SimilarOutcome, scan: ScanStats) -> Self {
        let groups = outcome
            .groups
            .into_iter()
            .map(|group| {
                let max_distance = Some(group.max_distance);
                let files = group
                    .files
                    .into_iter()
                    .map(|candidate| GuiFile {
                        info: candidate.file,
                        meta: Some(candidate.meta),
                    })
                    .collect();
                GuiGroup::from_files(GroupKind::Similar, files, max_distance)
            })
            .collect();
        Self {
            mode: SearchMode::Similar,
            groups,
            scanned_videos: scan.scanned_videos,
            failed_analysis: outcome.failed,
            analysis_errors: outcome.errors,
            notice: None,
        }
    }

    fn total_files(&self) -> usize {
        self.groups.iter().map(|group| group.files.len()).sum()
    }

    fn selected_count(&self) -> usize {
        self.groups.iter().map(|group| group.selected.len()).sum()
    }

    fn selected_bytes(&self) -> u64 {
        self.groups.iter().map(GuiGroup::selected_bytes).sum()
    }

    fn reclaimable_bytes(&self) -> u64 {
        self.groups.iter().map(GuiGroup::potential_reclaim).sum()
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RemovalChoice {
    Trash,
    Permanent,
}

impl RemovalChoice {
    fn as_mode(self) -> RemovalMode {
        match self {
            Self::Trash => RemovalMode::Trash,
            Self::Permanent => RemovalMode::Permanent,
        }
    }
}

struct PreviewJob {
    path: PathBuf,
    thumbnail: bool,
}

pub(super) const ROW_THUMB_WIDTH: u32 = 64;
pub(super) const ROW_THUMB_HEIGHT: u32 = 48;
const ROW_THUMB_CAPACITY: usize = 200;
const ROW_THUMB_WORKERS: usize = 2;

pub(super) struct RowThumbImage {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

enum RowThumbState {
    Loading,
    Ready(egui::TextureHandle),
    Failed,
}

/// Ограниченный LRU-кэш миниатюр строк. В очереди и в работе путь
/// встречается не более одного раза; кэш хранит до 200 текстур на вкладку.
#[derive(Default)]
pub(super) struct RowThumbCache {
    entries: HashMap<PathBuf, RowThumbState>,
    lru: VecDeque<PathBuf>,
    queue: VecDeque<PathBuf>,
    queued: HashSet<PathBuf>,
    in_flight: usize,
}

impl RowThumbCache {
    fn touch(&mut self, path: &Path) {
        if let Some(index) = self.lru.iter().position(|known| known == path) {
            if let Some(known) = self.lru.remove(index) {
                self.lru.push_back(known);
            }
        }
    }

    fn ensure(&mut self, path: &Path) {
        if self.entries.contains_key(path) {
            self.touch(path);
            return;
        }
        if self.queued.insert(path.to_path_buf()) {
            self.entries
                .insert(path.to_path_buf(), RowThumbState::Loading);
            self.lru.push_back(path.to_path_buf());
            self.queue.push_back(path.to_path_buf());
            self.evict();
        }
    }

    fn evict(&mut self) {
        let mut attempts = self.lru.len();
        while self.entries.len() > ROW_THUMB_CAPACITY && attempts > 0 {
            attempts -= 1;
            let Some(oldest) = self.lru.pop_front() else {
                break;
            };
            if self.queued.contains(&oldest) {
                self.lru.push_back(oldest);
                continue;
            }
            self.entries.remove(&oldest);
        }
    }

    fn complete(
        &mut self,
        ctx: &egui::Context,
        tab: MediaKind,
        path: PathBuf,
        result: Result<RowThumbImage, String>,
    ) {
        self.in_flight = self.in_flight.saturating_sub(1);
        self.queued.remove(&path);
        if !self.entries.contains_key(&path) {
            return;
        }
        let state = match result {
            Ok(image) => {
                let color = egui::ColorImage::from_rgba_unmultiplied(
                    [image.width as usize, image.height as usize],
                    &image.rgba,
                );
                let name = format!("row-thumb:{}:{}", tab.cache_key(), path.display());
                RowThumbState::Ready(ctx.load_texture(name, color, egui::TextureOptions::LINEAR))
            }
            Err(_) => RowThumbState::Failed,
        };
        self.entries.insert(path.clone(), state);
        self.touch(&path);
        self.evict();
    }
}

enum PreviewState {
    Loading,
    Ready {
        texture: egui::TextureHandle,
        meta: Option<VideoMeta>,
    },
    Failed(String),
}

#[derive(Clone, Copy)]
struct ReviewFinishAnimation {
    started: f64,
    total_cards: usize,
}

#[derive(Clone, Copy)]
struct FreedAnimation {
    started: f64,
    bytes: u64,
    files: u64,
    trashed_bytes: u64,
    freed_bytes: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MetricSide {
    Left,
    Right,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct CompareWinners {
    resolution: Option<MetricSide>,
    bitrate: Option<MetricSide>,
    size: Option<MetricSide>,
}

enum UiMessage {
    ScanFinished {
        id: u64,
        outcome: Result<ScanModel, String>,
        cancelled: bool,
    },
    PreviewReady {
        path: PathBuf,
        thumbnail: bool,
        result: Result<PreviewImage, String>,
    },
    DeleteFinished(DeleteReport),
    MediaScanFinished {
        tab: MediaKind,
        id: u64,
        outcome: Result<media_gui::MediaScanModel, String>,
        cancelled: bool,
    },
    MediaPreviewReady {
        tab: MediaKind,
        path: PathBuf,
        thumbnail: bool,
        result: Result<media_gui::MediaPreviewImage, String>,
    },
    RowThumbReady {
        tab: MediaKind,
        path: PathBuf,
        result: Result<RowThumbImage, String>,
    },
    MediaDeleteFinished {
        tab: MediaKind,
        report: DeleteReport,
    },
    SystemScanFinished(Box<crate::system::SystemScan>),
    SystemCleanFinished(Box<crate::system::CleanReport>),
    AppDataScanProgress {
        done: usize,
        total: usize,
    },
    AppDataQuarantineProgress {
        processed: usize,
        moved: usize,
        total: usize,
        current: String,
    },
    AppDataScanFinished(Box<crate::system::AppDataScan>),
    AppDataQuarantineFinished(Box<crate::system::AppDataQuarantineReport>),
    AppDataUndoFinished(Box<crate::system::AppDataUndoReport>),
    AppDataCleanupFinished(Box<crate::system::AppDataQuarantineCleanReport>),
    ToolsSpaceFinished(Box<crate::space::SpaceScan>),
    ToolsTailsFinished(Box<crate::tails::TailScan>),
    ToolsDeleteFinished(tools_gui::TailDeleteReport),
    OrganizerScanFinished {
        id: u64,
        scan: Box<crate::organizer_targets::OrganizerScan>,
    },
    OrganizerPreviewReady {
        path: PathBuf,
        thumbnail: bool,
        result: Result<PreviewImage, String>,
    },
    OrganizerMoveFinished(Box<crate::organizer_targets::MoveOutcome>),
    OrganizerUndoFinished(Box<crate::organizer_targets::UndoOutcome>),
    SmartOrganizerMoveFinished(Box<crate::smart_organizer::SmartMoveOutcome>),
    SmartOrganizerDuplicatesFinished {
        trashed: usize,
        errors: Vec<String>,
    },
    SmartOrganizerUndoFinished {
        outcome: Box<crate::smart_organizer::UndoOutcome>,
        had_transaction: bool,
    },
    BatchRenamePreviewReady {
        id: u64,
        plan: Box<crate::batch_rename::RenamePlan>,
    },
    BatchRenameApplyFinished(Box<crate::batch_rename::RenameOutcome>),
    BatchRenameUndoFinished(Box<crate::batch_rename::RenameUndoOutcome>),
    BrokenScanFinished(Box<crate::broken_files::BrokenScanOutcome>),
    BrokenMoveFinished(Box<crate::broken_files::QuarantineOutcome>),
    BrokenUndoFinished(Box<crate::broken_files::QuarantineUndoOutcome>),
    HardlinkFinished(Box<HardlinkUiReport>),
    AnalysisTrashFinished {
        path: PathBuf,
        result: Result<(), String>,
    },
    UpdateCheckFinished(crate::updater::UpdateCheckResult),
    UpdateDownloadProgress(crate::updater::DownloadProgress),
    UpdateDownloadFinished(Result<crate::updater::DownloadedUpdate, String>),
}

struct HardlinkUiReport {
    converted: usize,
    already_linked: usize,
    failed: usize,
    freed_bytes: u64,
    errors: Vec<String>,
}

struct DeleteReport {
    removed: HashSet<PathBuf>,
    stats: DeleteStats,
    messages: Vec<String>,
}

struct StatusMessage {
    text: String,
    error: bool,
}

/// Состояние блока «ОБНОВЛЕНИЯ (GITHUB)» в настройках и «О ПРОЕКТЕ».
#[derive(Clone, Default)]
enum UpdateUiState {
    #[default]
    Idle,
    Checking,
    UpToDate {
        version: String,
    },
    Available(crate::updater::UpdateInfo),
    Downloading {
        info: crate::updater::UpdateInfo,
        downloaded: u64,
        total: Option<u64>,
    },
    Downloaded(crate::updater::DownloadedUpdate),
    Installing {
        version: String,
    },
    Error {
        message: String,
        /// Сведения о релизе сохраняются при ошибке загрузки, чтобы можно было
        /// повторить скачивание без повторного запроса к GitHub.
        info: Option<crate::updater::UpdateInfo>,
    },
}

impl UpdateUiState {
    /// Версия, о которой стоит напомнить точкой на кнопке «НАСТРОЙКИ».
    fn available_version(&self) -> Option<&str> {
        match self {
            Self::Available(info)
            | Self::Downloading { info, .. }
            | Self::Error {
                info: Some(info), ..
            } => Some(info.latest_version.as_str()),
            Self::Downloaded(downloaded) => Some(downloaded.version.as_str()),
            Self::Installing { version } => Some(version.as_str()),
            Self::Idle
            | Self::Checking
            | Self::UpToDate { .. }
            | Self::Error { info: None, .. } => None,
        }
    }

    fn is_busy(&self) -> bool {
        matches!(
            self,
            Self::Checking | Self::Downloading { .. } | Self::Installing { .. }
        )
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum UpdateUiAction {
    Check,
    Download,
    Install,
}

#[derive(Clone)]
struct ScanToast {
    target: AppTab,
    title: String,
    body: String,
    started: f64,
}

#[derive(Clone, Copy)]
enum WindowControlAction {
    Tray,
    Minimize,
    ToggleMaximize,
    Close,
}

#[derive(Clone, Copy)]
enum Preset {
    Oldest,
    Newest,
    BestName,
    BestQuality,
    Clear,
}

/// Отложенный запуск сканирования, ожидающий ответа пользователя в
/// предупреждении о скрытых файлах.
type PendingScanAction = Box<dyn FnOnce(&mut VideoDupesApp, &egui::Context)>;

pub(crate) struct VideoDupesApp {
    config: AppConfig,
    config_dirty: bool,
    config_error: Option<String>,
    /// Разрешена ли запись `config.json` из UI. В headless-тестах и
    /// детерминированном рендере отключена, чтобы не менять пользовательский
    /// профиль; на запуск сканирования это не влияет.
    config_writes_enabled: bool,
    /// Последний применённый `(native_ppp.to_bits(), ui_scale_percent)`.
    /// Пока пара не изменилась, масштаб и минимальный размер окна не трогаем.
    applied_ui_scale: Option<(u32, u16)>,
    reposition_frames: u8,
    extensions_input: String,
    extensions_error: Option<String>,
    drives: Vec<PathBuf>,
    /// Последний диск, по карточке которого щёлкнули в любой вкладке.
    last_clicked_drive: Option<PathBuf>,
    media_tools: Option<MediaTools>,
    tx: Sender<UiMessage>,
    rx: Receiver<UiMessage>,
    result: Option<ScanModel>,
    scanning: bool,
    scan_intro_started: Option<f64>,
    scan_progress: Option<Arc<Progress>>,
    next_scan_id: u64,
    active_scan_id: u64,
    selected_file: Option<(usize, usize)>,
    groups_shown: usize,
    previews: HashMap<PathBuf, PreviewState>,
    thumbs: HashMap<PathBuf, PreviewState>,
    row_thumbs: RowThumbCache,
    preview_queue: VecDeque<PreviewJob>,
    preview_in_flight: usize,
    video_analysis_errors_open: bool,
    review_open: bool,
    compare_mode: bool,
    review_finish: Option<ReviewFinishAnimation>,
    pending_delete_report: Option<DeleteReport>,
    /// Отложенный запуск сканирования, ожидающий ответа пользователя в
    /// предупреждении о скрытых файлах. При старте приложения — `None`.
    pending_hidden_notice_scan: Option<PendingScanAction>,
    freed_animation: Option<FreedAnimation>,
    /// Оверлей «ВЫБРАНА ПАПКА ДЛЯ СКАНИРОВАНИЯ» после выбора папки.
    folder_pick_animation: Option<fx::FolderPickAnimation>,
    /// Анимация карточек выбранных папок в центре рабочей области.
    folder_showcase: FolderShowcaseState,
    center_rect: Option<Rect>,
    removal_choice: RemovalChoice,
    deleting: bool,
    hardlinking: bool,
    delete_progress: Option<Arc<Progress>>,
    status: Option<StatusMessage>,
    last_delete_messages: Vec<String>,
    active_tab: AppTab,
    scan_cut_seed: u32,
    tab_cut_seed: u32,
    tab_blade_started: Option<f64>,
    /// Сквозной счётчик переходов вкладок: входит в seed каждого разреза.
    tab_transition_counter: u64,
    /// Последняя вкладка, для которой уже запускался (или учитывался) переход.
    last_active_tab: Option<AppTab>,
    /// Время (часы egui) последней смены главной вкладки или подвкладки:
    /// от него отсчитывается мягкое obsidian-затемнение рабочей области.
    last_tab_switch_time: f64,
    /// Подпись активной навигации `(главная вкладка, appdata, monitor, batch)`.
    last_navigation_signature: Option<(AppTab, bool, bool, bool)>,
    /// Легаси-состояние разреза экрана: другие модули ещё пишут сюда, но
    /// рендерер удалён и эти поля больше не влияют на отрисовку.
    #[allow(dead_code)]
    system_cut_started: Option<f64>,
    #[allow(dead_code)]
    system_cut_seed: u32,
    system: system_gui::SystemTabState,
    broken_files: broken_files_gui::BrokenFilesState,
    organizer: organizer_targets_gui::OrganizerTabState,
    smart_organizer: smart_organizer_gui::SmartOrganizerTabState,
    batch_rename: batch_rename_gui::BatchRenameTabState,
    /// Открыта ли подвкладка «ПАКЕТНЫЙ РЕНЕЙМЕР» внутри «СОРТИРОВКИ».
    batch_rename_active: bool,
    /// Постоянный аудит операций и счётчик освобождённого места за всё время.
    audit_log: crate::audit_log::AuditLog,
    photo_tab: media_gui::MediaTabState,
    music_tab: media_gui::MediaTabState,
    docs_tab: media_gui::MediaTabState,
    tools: tools_gui::ToolsState,
    last_dup_tab: AppTab,
    last_sys_tab: AppTab,
    last_sort_tab: AppTab,
    /// Файл из списка ошибок анализа, ожидающий подтверждения Корзины.
    analysis_trash_confirm: Option<PathBuf>,
    /// Путь, который только что скопирован, и момент, до которого держим отклик.
    copy_feedback: Option<(String, f64)>,
    general_settings_open: bool,
    /// Текущая видимость полноэкранной модалки настроек (0…1):
    /// управляет масштабом и прозрачностью анимации открытия/закрытия.
    settings_visibility: f32,
    /// Активная анимация настроек: `(монотонное время старта, from, to)`.
    settings_animation: Option<(f64, f32, f32)>,
    /// Целевое состояние модалки «О ПРОЕКТЕ».
    about_open: bool,
    /// Текущая видимость модалки (0…1), управляет масштабом и прозрачностью.
    about_visibility: f32,
    /// Активная анимация: `(монотонное время старта, from, to)`.
    about_animation: Option<(f64, f32, f32)>,
    /// Последняя ссылка, переданная в браузер из «О ПРОЕКТЕ», и время клика.
    about_last_opened_url: Option<(String, Instant)>,
    /// Показывать ли в строке подтверждения «Ссылка скопирована!».
    about_link_copied: bool,
    /// COM-диспетчер оболочки недоступен при повышенных правах: ссылка
    /// автоматически скопирована и в строке нужно показать подсказку.
    about_fallback_copy: bool,
    /// Флаг завершения фоновой попытки открыть последнюю ссылку.
    about_url_launch: Option<Arc<AtomicU8>>,
    /// Состояние проверки обновлений GitHub.
    updates: UpdateUiState,
    /// Закрытие инициировано установщиком: выйти полностью, даже если активен
    /// фоновый агент трея (он не должен перехватывать закрытие окна).
    exit_for_update: bool,
    /// Стартовая заставка «ТАКТИЧЕСКИЙ РАДАР» (один раз за запуск).
    startup_splash: StartupSplash,
    /// Старт каскадного появления карточки «ПОРЯДОК ДЕЙСТВИЙ» на пустых
    /// экранах поиска дубликатов; `None` — показывать без анимации.
    steps_guide_anim_start: Option<Instant>,
    /// Рантайм-состояние подсказок: открываются только кнопкой в настройках.
    onboarding: onboarding_gui::OnboardingState,
    /// Прямоугольники реальных зон интерфейса для подсветки шагов тура.
    onboarding_zones: onboarding_gui::OnboardingZones,
    /// Активная вкладка окна «⚙ НАСТРОЙКИ».
    settings_tab: onboarding_gui::SettingsTab,
    /// Открыта ли третья вкладка «ЖУРНАЛ ОПЕРАЦИЙ» окна настроек.
    settings_audit_active: bool,
    cache_usage: config::CacheUsage,
    result_search: String,
    reference_folder: Option<PathBuf>,
    video_charts: charts::ChartsState,
    video_chart_group: Option<usize>,
    video_chart_extension: Option<String>,
    video_chart_scroll_to: Option<usize>,
    /// При запуске с `--minimized` — сразу скрыть окно и показать трей.
    start_minimized: bool,
    /// Окно скрыто в трей; опрашиваем запрос на восстановление.
    in_tray: bool,
    scan_toasts: VecDeque<ScanToast>,
    active_scan_toast: Option<ScanToast>,
}

/// Радиус внешнего контура окна: 8 px в оконном режиме и 0 у развёрнутого.
/// Совпадает с нативным скруглением DWM, поэтому углы не дают острых выступов.
const WINDOW_FRAME_RADIUS_PX: f32 = 8.0;

fn window_frame_radius_px(is_maximized: bool) -> f32 {
    if is_maximized {
        0.0
    } else {
        WINDOW_FRAME_RADIUS_PX
    }
}

/// Внешний кант рамки.
const BORDER_RIM_WIDTH: f32 = 2.2;
/// Ширина каждого из четырёх внутренних слоёв свечения.
const BORDER_GLOW_WIDTH: f32 = 2.4;
/// Число слоёв, затухающих внутрь окна.
const BORDER_GLOW_LAYERS: usize = 4;
/// Альфа слоёв свечения на пике яркости (снаружи внутрь).
const BORDER_GLOW_ALPHA: [f32; BORDER_GLOW_LAYERS] = [150.0, 110.0, 72.0, 40.0];
/// Затемнение RGB каждого следующего слоя свечения.
const BORDER_GLOW_DIM: [f32; BORDER_GLOW_LAYERS] = [0.88, 0.74, 0.56, 0.38];
/// Базовый тёмно-багровый цвет рамки.
const BORDER_CRIMSON: [u8; 3] = [155, 14, 26];
/// Период лёгкого дыхания бегающих сегментов.
const BORDER_ORBIT_PULSE_SECONDS: f64 = 1.8;

fn border_alpha(rgb: [u8; 3], alpha: f32) -> Color32 {
    Color32::from_rgba_unmultiplied(rgb[0], rgb[1], rgb[2], alpha.clamp(0.0, 255.0) as u8)
}

fn dim_border_rgb(rgb: [u8; 3], factor: f32) -> [u8; 3] {
    [
        (rgb[0] as f32 * factor).round() as u8,
        (rgb[1] as f32 * factor).round() as u8,
        (rgb[2] as f32 * factor).round() as u8,
    ]
}

fn inset_radius(radius: f32, inset: f32) -> CornerRadius {
    CornerRadius::same((radius - inset).max(0.0).round() as u8)
}

/// Один слой рамки: наружный отступ, толщина, цвет и альфа.
#[derive(Clone, Copy)]
struct BorderLayer {
    inset: f32,
    width: f32,
    rgb: [u8; 3],
    alpha: f32,
}

/// Внешний кант и четыре затухающих внутрь слоя свечения.
fn border_layers(
    rim_rgb: [u8; 3],
    rim_alpha: f32,
    glow_strength: f32,
) -> [BorderLayer; BORDER_GLOW_LAYERS + 1] {
    let rim = BorderLayer {
        inset: 0.0,
        width: BORDER_RIM_WIDTH,
        rgb: rim_rgb,
        alpha: rim_alpha.clamp(0.0, 255.0),
    };
    let mut layers = [rim; BORDER_GLOW_LAYERS + 1];
    for (index, (dim, alpha)) in BORDER_GLOW_DIM.iter().zip(BORDER_GLOW_ALPHA).enumerate() {
        layers[index + 1] = BorderLayer {
            inset: BORDER_RIM_WIDTH + BORDER_GLOW_WIDTH * index as f32,
            width: BORDER_GLOW_WIDTH,
            rgb: dim_border_rgb(rim_rgb, *dim),
            alpha: (alpha * glow_strength).clamp(0.0, 255.0),
        };
    }
    layers
}

/// Точка на контуре скруглённого прямоугольника, `t ∈ [0, 1)` по часовой
/// стрелке от конца верхней левой дуги.
fn rounded_rect_point(rect: Rect, radius: f32, t: f32) -> egui::Pos2 {
    let width = rect.width().max(0.0);
    let height = rect.height().max(0.0);
    if width <= 0.0 || height <= 0.0 {
        return rect.center();
    }
    let radius = radius.max(0.0).min(width.min(height) * 0.5);
    let straight_w = (width - 2.0 * radius).max(0.0);
    let straight_h = (height - 2.0 * radius).max(0.0);
    let arc = std::f32::consts::FRAC_PI_2 * radius;
    let total = 2.0 * straight_w + 2.0 * straight_h + 4.0 * arc;
    if total <= f32::EPSILON {
        return rect.center();
    }
    let left = rect.left();
    let right = rect.right();
    let top = rect.top();
    let bottom = rect.bottom();
    let mut distance = t.rem_euclid(1.0) * total;
    // Верхняя сторона слева направо.
    if distance <= straight_w {
        return egui::pos2(left + radius + distance, top);
    }
    distance -= straight_w;
    // Дуга верхнего правого угла: от верхней точки к правой.
    if distance <= arc {
        let angle = -std::f32::consts::FRAC_PI_2
            + (distance / arc.max(f32::EPSILON)) * std::f32::consts::FRAC_PI_2;
        return egui::pos2(
            right - radius + radius * angle.cos(),
            top + radius + radius * angle.sin(),
        );
    }
    distance -= arc;
    // Правая сторона сверху вниз.
    if distance <= straight_h {
        return egui::pos2(right, top + radius + distance);
    }
    distance -= straight_h;
    // Дуга нижнего правого угла.
    if distance <= arc {
        let angle = (distance / arc.max(f32::EPSILON)) * std::f32::consts::FRAC_PI_2;
        return egui::pos2(
            right - radius + radius * angle.cos(),
            bottom - radius + radius * angle.sin(),
        );
    }
    distance -= arc;
    // Нижняя сторона справа налево.
    if distance <= straight_w {
        return egui::pos2(right - radius - distance, bottom);
    }
    distance -= straight_w;
    // Дуга нижнего левого угла.
    if distance <= arc {
        let angle = std::f32::consts::FRAC_PI_2
            + (distance / arc.max(f32::EPSILON)) * std::f32::consts::FRAC_PI_2;
        return egui::pos2(
            left + radius + radius * angle.cos(),
            bottom - radius + radius * angle.sin(),
        );
    }
    distance -= arc;
    // Левая сторона снизу вверх.
    if distance <= straight_h {
        return egui::pos2(left, bottom - radius - distance);
    }
    distance -= straight_h;
    // Дуга верхнего левого угла.
    let angle =
        std::f32::consts::PI + (distance / arc.max(f32::EPSILON)) * std::f32::consts::FRAC_PI_2;
    egui::pos2(
        left + radius + radius * angle.cos(),
        top + radius + radius * angle.sin(),
    )
}

/// Четыре пары `(центр, полуширина)` в долях периметра: угловые скобки с
/// плечом `arm` пикселей по обе стороны от каждой скруглённой дуги.
fn corner_ranges(rect: Rect, radius: f32, arm: f32) -> [(f32, f32); 4] {
    let width = rect.width().max(0.0);
    let height = rect.height().max(0.0);
    let radius = radius.max(0.0).min(width.min(height) * 0.5);
    let straight_w = (width - 2.0 * radius).max(0.0);
    let straight_h = (height - 2.0 * radius).max(0.0);
    let arc = std::f32::consts::FRAC_PI_2 * radius;
    let total = 2.0 * straight_w + 2.0 * straight_h + 4.0 * arc;
    if total <= f32::EPSILON {
        return [(0.0, 0.0); 4];
    }
    let half = ((arc * 0.5 + arm) / total).min(0.25);
    let centers = [
        (total - arc * 0.5) / total,
        (straight_w + arc * 0.5) / total,
        (straight_w + arc + straight_h + arc * 0.5) / total,
        (straight_w + arc + straight_h + arc + straight_w + arc * 0.5) / total,
    ];
    centers.map(|center| (center, half))
}

/// Полное кольцо: внешний кант и четыре затухающих внутрь слоя свечения.
fn paint_border_ring(
    painter: &egui::Painter,
    rect: Rect,
    radius: f32,
    rim_rgb: [u8; 3],
    rim_alpha: f32,
    glow_strength: f32,
) {
    for layer in border_layers(rim_rgb, rim_alpha, glow_strength) {
        if layer.alpha < 0.5 {
            continue;
        }
        painter.rect_stroke(
            rect.shrink(layer.inset),
            inset_radius(radius, layer.inset),
            Stroke::new(layer.width, border_alpha(layer.rgb, layer.alpha)),
            egui::StrokeKind::Inside,
        );
    }
}

/// Тонкая статичная направляющая под бегающим сегментом.
fn paint_border_track(painter: &egui::Painter, rect: Rect, radius: f32) {
    const TRACK_WIDTH: f32 = 1.5;
    const TRACK_INSET: f32 = 0.75;
    painter.rect_stroke(
        rect.shrink(TRACK_INSET),
        inset_radius(radius, TRACK_INSET),
        Stroke::new(TRACK_WIDTH, border_alpha([110, 26, 36], 40.0)),
        egui::StrokeKind::Inside,
    );
}

/// Сегмент периметра из пяти слоёв: кант и затухающее внутрь свечение.
/// `tapered` плавно усиливает яркость от хвоста к голове.
#[allow(clippy::too_many_arguments)]
fn paint_border_band(
    painter: &egui::Painter,
    rect: Rect,
    radius: f32,
    start: f32,
    fraction: f32,
    rim_rgb: [u8; 3],
    rim_alpha: f32,
    glow_strength: f32,
    tapered: bool,
) {
    const SAMPLES: usize = 40;
    for layer in border_layers(rim_rgb, rim_alpha, glow_strength) {
        if layer.alpha < 0.5 {
            continue;
        }
        let outer_rect = rect.shrink(layer.inset);
        let inner_rect = rect.shrink(layer.inset + layer.width);
        let outer_radius = (radius - layer.inset).max(0.0);
        let inner_radius = (radius - layer.inset - layer.width).max(0.0);
        let mut mesh = egui::epaint::Mesh::default();
        for sample in 0..=SAMPLES {
            let u = sample as f32 / SAMPLES as f32;
            let t = start + fraction * u;
            let taper = if tapered { u.powf(1.6) } else { 1.0 };
            let color = border_alpha(layer.rgb, layer.alpha * taper);
            mesh.colored_vertex(rounded_rect_point(outer_rect, outer_radius, t), color);
            mesh.colored_vertex(rounded_rect_point(inner_rect, inner_radius, t), color);
        }
        for sample in 0..SAMPLES {
            let first = (sample * 2) as u32;
            mesh.add_triangle(first, first + 1, first + 2);
            mesh.add_triangle(first + 2, first + 1, first + 3);
        }
        painter.add(Shape::mesh(mesh));
    }
}

/// Четыре угловые скобки: плечи идут по скруглённому контуру и не заходят
/// на середины сторон.
fn paint_border_corners(
    painter: &egui::Painter,
    rect: Rect,
    radius: f32,
    rim_rgb: [u8; 3],
    rim_alpha: f32,
    glow_strength: f32,
) {
    const ARM: f32 = 56.0;
    const SAMPLES: usize = 20;
    for layer in border_layers(rim_rgb, rim_alpha, glow_strength) {
        if layer.alpha < 0.5 {
            continue;
        }
        let outer_rect = rect.shrink(layer.inset);
        let inner_rect = rect.shrink(layer.inset + layer.width);
        let outer_radius = (radius - layer.inset).max(0.0);
        let inner_radius = (radius - layer.inset - layer.width).max(0.0);
        let ranges = corner_ranges(outer_rect, outer_radius, ARM);
        let color = border_alpha(layer.rgb, layer.alpha);
        let mut mesh = egui::epaint::Mesh::default();
        for (center, half) in ranges {
            for sample in 0..=SAMPLES {
                let u = sample as f32 / SAMPLES as f32;
                let t = center - half + 2.0 * half * u;
                mesh.colored_vertex(rounded_rect_point(outer_rect, outer_radius, t), color);
                mesh.colored_vertex(rounded_rect_point(inner_rect, inner_radius, t), color);
            }
        }
        for corner in 0..4 {
            let base = (corner * (SAMPLES + 1) * 2) as u32;
            for sample in 0..SAMPLES {
                let first = base + (sample * 2) as u32;
                mesh.add_triangle(first, first + 1, first + 2);
                mesh.add_triangle(first + 2, first + 1, first + 3);
            }
        }
        painter.add(Shape::mesh(mesh));
    }
}

/// Рисует толстую слоистую тёмно-багровую рамку поверх интерфейса.
/// Слой `Foreground` неинтерактивен и не перехватывает ввод.
fn paint_window_frame(
    ctx: &egui::Context,
    is_maximized: bool,
    mode: WindowBorderMode,
    is_scanning: bool,
) {
    let rect = ctx.screen_rect();
    let radius = window_frame_radius_px(is_maximized);
    let layer = LayerId::new(Order::Foreground, egui::Id::new("vd_window_frame"));
    let painter = ctx.layer_painter(layer).with_clip_rect(rect);
    if mode == WindowBorderMode::Off {
        // Статичная тонкая линия: ни одного периодического перерисовывания.
        painter.rect_stroke(
            rect,
            CornerRadius::same(radius as u8),
            Stroke::new(1.0_f32, Color32::from_rgb(55, 14, 20)),
            egui::StrokeKind::Inside,
        );
        return;
    }
    let now = ctx.input(|input| input.time);
    match mode {
        WindowBorderMode::Pulse => {
            let phase = ((now * std::f64::consts::TAU / 4.4).sin() * 0.5 + 0.5).powf(1.5) as f32;
            paint_border_ring(
                &painter,
                rect,
                radius,
                BORDER_CRIMSON,
                6.0 + 249.0 * phase,
                phase,
            );
        }
        WindowBorderMode::Orbit => {
            let phase = (now / 4.5).fract() as f32;
            let pulse =
                0.8 + 0.2 * (now * std::f64::consts::TAU / BORDER_ORBIT_PULSE_SECONDS).sin() as f32;
            paint_border_track(&painter, rect, radius);
            paint_border_band(
                &painter,
                rect,
                radius,
                phase,
                0.22,
                BORDER_CRIMSON,
                235.0 * pulse,
                0.9 * pulse,
                true,
            );
        }
        WindowBorderMode::DualOrbit => {
            let phase = (now / 4.0).fract() as f32;
            let pulse = 0.82 + 0.18 * (now * std::f64::consts::TAU / 1.6).sin() as f32;
            for offset in [0.0_f32, 0.5] {
                paint_border_band(
                    &painter,
                    rect,
                    radius,
                    phase + offset,
                    0.16,
                    BORDER_CRIMSON,
                    225.0 * pulse,
                    0.85 * pulse,
                    true,
                );
            }
        }
        WindowBorderMode::Corners => {
            let phase = ((now * std::f64::consts::TAU / 3.8).sin() * 0.5 + 0.5) as f32;
            paint_border_corners(
                &painter,
                rect,
                radius,
                BORDER_CRIMSON,
                80.0 + 170.0 * phase,
                0.35 + 0.65 * phase,
            );
        }
        WindowBorderMode::ScannerEcho => {
            if is_scanning {
                let phase =
                    ((now * std::f64::consts::TAU / 1.3).sin() * 0.5 + 0.5).powf(1.2) as f32;
                paint_border_ring(
                    &painter,
                    rect,
                    radius,
                    [220, 24, 42],
                    90.0 + 165.0 * phase,
                    0.35 + 0.65 * phase,
                );
            } else {
                let phase = ((now * std::f64::consts::TAU / 6.0).sin() * 0.5 + 0.5) as f32;
                paint_border_ring(
                    &painter,
                    rect,
                    radius,
                    [120, 18, 32],
                    12.0 + 33.0 * phase,
                    0.3 * phase,
                );
            }
        }
        WindowBorderMode::Off => {}
    }
    ctx.request_repaint_after(Duration::from_millis(25));
}

/// Сообщает DWM желаемое скругление внешних углов безрамочного окна:
/// `DWMWCP_ROUND` в оконном режиме и `DWMWCP_DONOTROUND` у развёрнутого.
/// Атрибут обновляется только при смене состояния, не каждый кадр.
#[cfg(target_os = "windows")]
fn sync_native_window_corners(is_maximized: bool) {
    use std::sync::atomic::{AtomicU8, Ordering};
    use windows_sys::Win32::Graphics::Dwm::{
        DWMWA_WINDOW_CORNER_PREFERENCE, DwmSetWindowAttribute,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::FindWindowW;

    const DO_NOT_ROUND: u8 = 1;
    const ROUND: u8 = 2;
    const UNKNOWN: u8 = u8::MAX;
    static APPLIED: AtomicU8 = AtomicU8::new(UNKNOWN);

    let preference = if is_maximized { DO_NOT_ROUND } else { ROUND };
    if APPLIED.load(Ordering::Relaxed) == preference {
        return;
    }
    let title: Vec<u16> = crate::smart_organizer::MAIN_WINDOW_TITLE
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    // SAFETY: заголовок NUL-терминирован, HWND используется только для
    // синхронного вызова DWM, указатель на значение живёт до конца вызова.
    unsafe {
        let hwnd = FindWindowW(std::ptr::null(), title.as_ptr());
        if hwnd.is_null() {
            return;
        }
        let value = u32::from(preference);
        let result = DwmSetWindowAttribute(
            hwnd,
            DWMWA_WINDOW_CORNER_PREFERENCE as u32,
            std::ptr::from_ref(&value).cast(),
            std::mem::size_of::<u32>() as u32,
        );
        if result >= 0 {
            APPLIED.store(preference, Ordering::Relaxed);
        }
    }
}

#[cfg(not(target_os = "windows"))]
fn sync_native_window_corners(_is_maximized: bool) {}

/// Единая компактная карточка-заглушка диаграмм для всех разделов.
/// Показывается вместо панели диаграмм, пока для неё нет данных.
pub(super) fn render_charts_empty_state(ui: &mut egui::Ui, section_title: &str) {
    Frame::new()
        .fill(Color32::from_rgb(15, 20, 29))
        .stroke(Stroke::new(1.0_f32, Color32::from_rgb(128, 26, 36)))
        .corner_radius(CornerRadius::same(6))
        .inner_margin(Margin::symmetric(12, 11))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                let (bar, _) = ui.allocate_exact_size(vec2(3.0, 44.0), Sense::hover());
                ui.painter()
                    .rect_filled(bar, CornerRadius::same(1), ACCENT_BRIGHT);
                ui.add_space(7.0);
                ui.vertical(|ui| {
                    ui.spacing_mut().item_spacing = vec2(0.0, 2.0);
                    ui.label(
                        RichText::new(format!("ДИАГРАММЫ // {section_title}"))
                            .size(11.0)
                            .color(Color32::from_rgb(255, 104, 112))
                            .strong(),
                    );
                    ui.label(
                        RichText::new(
                            "Нет данных для построения диаграмм — запустите проверку, чтобы увидеть распределение.",
                        )
                        .size(11.5)
                        .color(MUTED),
                    );
                });
            });
        });
}

/// Резервирует фиксированный верхний слот 108 px под карточку диаграмм.
/// Благодаря этому блок «СКАНИРОВАНИЕ НЕ ЗАПУЩЕНО» / превью папки всегда
/// начинается на одной и той же высоте и не сдвигается при включении диаграмм.
pub(super) fn reserve_idle_charts_slot(
    ui: &mut egui::Ui,
    charts_visible: bool,
    section_title: &str,
) {
    let width = ui.available_width();
    ui.allocate_ui_with_layout(vec2(width, 108.0), Layout::top_down(Align::LEFT), |ui| {
        ui.set_width(width);
        ui.set_min_height(108.0);
        if charts_visible {
            render_charts_empty_state(ui, section_title);
        }
    });
}

/// Папки, добавленные пользователем вручную или перетаскиванием.
/// Корневые диски в эту выборку не попадают: для них остаётся обычный idle-экран.
pub(super) fn custom_source_folders(folders: &[PathBuf]) -> Vec<PathBuf> {
    folders
        .iter()
        .filter(|folder| !config::is_drive_root(folder))
        .cloned()
        .collect()
}

/// Анимационное состояние одной папки в центре рабочей области.
#[derive(Clone, Copy)]
struct FolderCardAnim {
    cur_x: f32,
    cur_y: f32,
    scale: f32,
}

/// Хранит текущие координаты и масштаб карточек по пути папки. Состояние
/// живёт в `VideoDupesApp`, поэтому переживает перерисовки и смену вкладок.
#[derive(Default)]
pub struct FolderShowcaseState {
    cards: HashMap<PathBuf, FolderCardAnim>,
}

/// Общий центрированный showcase выбранных/перетащенных папок. Карточки
/// перестраиваются в сбалансированную сетку, плавно переезжают при добавлении
/// или удалении папок и запрашивают кадры только пока анимация не завершена.
pub fn render_selected_folders_showcase(
    ui: &mut egui::Ui,
    folders: &[PathBuf],
    state: &mut FolderShowcaseState,
) {
    if folders.is_empty() {
        state.cards.clear();
        return;
    }
    const CARD_W: f32 = 156.0;
    const CARD_H: f32 = 108.0;
    const GAP: f32 = 18.0;
    const STATUS_GAP: f32 = 18.0;
    let available_width = ui.available_width().max(CARD_W);
    let columns = (((available_width + GAP) / (CARD_W + GAP)).floor() as usize).clamp(1, 4);
    let rows = folders.len().div_ceil(columns);
    let grid_height = rows as f32 * CARD_H + rows.saturating_sub(1) as f32 * GAP;

    let mut targets: HashMap<PathBuf, (f32, f32)> = HashMap::with_capacity(folders.len());
    for (index, folder) in folders.iter().enumerate() {
        let row = index / columns;
        let column = index % columns;
        let items_in_row = (folders.len() - row * columns).min(columns);
        let row_width = items_in_row as f32 * CARD_W + items_in_row.saturating_sub(1) as f32 * GAP;
        let row_left = (available_width - row_width) * 0.5;
        let x = row_left + column as f32 * (CARD_W + GAP);
        let y = row as f32 * (CARD_H + GAP);
        targets.insert(folder.clone(), (x, y));
    }

    let dt = ui.ctx().input(|input| input.stable_dt).clamp(0.0, 0.1);
    // Полный переход позиции/масштаба занимает ровно 0.22 с при плавном lerp.
    let ease = (dt / 0.22).clamp(0.0, 1.0);
    state.cards.retain(|path, _| targets.contains_key(path));
    for (path, (target_x, target_y)) in &targets {
        if let Some(card) = state.cards.get_mut(path) {
            card.cur_x = lerp(card.cur_x, *target_x, ease);
            card.cur_y = lerp(card.cur_y, *target_y, ease);
            card.scale = lerp(card.scale, 1.0, ease);
        } else {
            state.cards.insert(
                path.clone(),
                FolderCardAnim {
                    cur_x: *target_x,
                    cur_y: *target_y,
                    scale: 0.86,
                },
            );
        }
    }

    let painter = ui.painter().clone();
    let status_color = Color32::from_rgb(255, 104, 112);
    let status_galley = painter.layout(
        "ГОТОВО К СКАНИРОВАНИЮ // НАЖМИТЕ «ЗАПУСТИТЬ СКАНИРОВАНИЕ» СЛЕВА".to_owned(),
        FontId::proportional(10.5),
        status_color,
        (available_width - 28.0).max(80.0),
    );
    let pill_height = status_galley.size().y + 12.0;
    let total_height = grid_height + STATUS_GAP + pill_height + 4.0;
    let (_, area) = ui.allocate_space(vec2(available_width, total_height));
    let origin = area.min;

    let mut animating = false;
    for folder in folders {
        let Some(&(target_x, target_y)) = targets.get(folder) else {
            continue;
        };
        let Some(card) = state.cards.get(folder) else {
            continue;
        };
        let delta = (card.cur_x - target_x)
            .abs()
            .max((card.cur_y - target_y).abs());
        if delta > 0.35 || (card.scale - 1.0).abs() > 0.004 {
            animating = true;
        }
        let base_rect = Rect::from_min_size(
            pos2(origin.x + card.cur_x, origin.y + card.cur_y),
            vec2(CARD_W, CARD_H),
        );
        let rect = Rect::from_center_size(
            base_rect.center(),
            vec2(CARD_W * card.scale, CARD_H * card.scale),
        );
        let response = ui.interact(
            rect,
            ui.id().with(("vd_folder_showcase", folder)),
            Sense::hover(),
        );
        let opacity = ((card.scale - 0.86) / 0.14).clamp(0.0, 1.0);
        paint_showcase_folder(&painter, rect, folder, response.hovered(), opacity);
    }
    if animating {
        ui.ctx().request_repaint();
    }

    let pill_width = (status_galley.size().x + 24.0).min(available_width - 4.0);
    let pill_rect = Rect::from_center_size(
        pos2(
            origin.x + available_width * 0.5,
            origin.y + grid_height + STATUS_GAP + pill_height * 0.5,
        ),
        vec2(pill_width, pill_height),
    );
    painter.rect_filled(
        pill_rect,
        CornerRadius::same(2),
        Color32::from_rgb(34, 12, 18),
    );
    painter.rect_stroke(
        pill_rect,
        CornerRadius::same(2),
        Stroke::new(1.0_f32, Color32::from_rgb(128, 26, 36)),
        egui::StrokeKind::Inside,
    );
    painter.galley(
        pos2(
            pill_rect.center().x - status_galley.size().x * 0.5,
            pill_rect.center().y - status_galley.size().y * 0.5,
        ),
        status_galley,
        status_color,
    );
}

fn paint_showcase_folder(
    painter: &egui::Painter,
    rect: Rect,
    folder: &Path,
    hovered: bool,
    opacity: f32,
) {
    let fade = opacity.clamp(0.0, 1.0);
    let faded = |color: Color32, factor: f32| {
        Color32::from_rgba_unmultiplied(
            color.r(),
            color.g(),
            color.b(),
            (f32::from(color.a()) * factor * fade).round() as u8,
        )
    };
    let x = rect.left();
    let y = rect.top();
    let w = rect.width();
    let h = rect.height();
    let body_left = x + 4.0;
    let body_right = x + w - 4.0;
    let body_top = y + 0.28 * h;
    let body_bottom = y + h - 8.0;
    let tab_left = x + 4.0;
    let tab_right = x + 0.37 * w;
    let tab_top = y + 0.18 * h;
    let fill = faded(
        if hovered {
            Color32::from_rgb(40, 10, 16)
        } else {
            Color32::from_rgb(13, 15, 20)
        },
        1.0,
    );
    painter.rect_filled(
        Rect::from_min_max(pos2(tab_left, tab_top), pos2(tab_right, body_top)),
        CornerRadius::ZERO,
        fill,
    );
    painter.rect_filled(
        Rect::from_min_max(pos2(body_left, body_top), pos2(body_right, body_bottom)),
        CornerRadius::ZERO,
        fill,
    );
    let wire = faded(Color32::from_rgb(205, 28, 44), 1.0);
    painter.add(egui::Shape::line(
        vec![
            pos2(body_left, body_bottom),
            pos2(body_left, tab_top),
            pos2(tab_right, tab_top),
            pos2(tab_right + 0.07 * w, body_top),
            pos2(body_right, body_top),
            pos2(body_right, body_bottom),
            pos2(body_left, body_bottom),
        ],
        Stroke::new(1.2_f32, wire),
    ));
    painter.line_segment(
        [
            pos2(body_left + 8.0, body_top + 7.0),
            pos2(body_right - 8.0, body_top + 7.0),
        ],
        Stroke::new(0.9_f32, faded(Color32::from_rgb(150, 30, 42), 0.9)),
    );
    let tick_stroke = Stroke::new(1.0_f32, faded(Color32::from_rgb(150, 24, 36), 0.9));
    for (corner, dx, dy) in [
        (pos2(body_left, body_top), 1.0, 1.0),
        (pos2(body_right, body_top), -1.0, 1.0),
        (pos2(body_left, body_bottom), 1.0, -1.0),
        (pos2(body_right, body_bottom), -1.0, -1.0),
    ] {
        painter.line_segment([corner, pos2(corner.x + dx * 4.0, corner.y)], tick_stroke);
        painter.line_segment([corner, pos2(corner.x, corner.y + dy * 4.0)], tick_stroke);
    }

    let name = folder
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| folder.display().to_string());
    let path = folder.display().to_string();
    let max_text_width = (w - 22.0).max(18.0);
    let name_color = faded(Color32::from_rgb(242, 242, 247), 1.0);
    let path_color = faded(Color32::from_rgb(140, 144, 160), 1.0);
    let name_galley = fitted_galley(
        painter,
        &name,
        FontId::proportional(12.5),
        name_color,
        max_text_width,
    );
    let path_galley = fitted_galley(
        painter,
        &path,
        FontId::proportional(10.0),
        path_color,
        max_text_width,
    );
    let center_x = (body_left + body_right) * 0.5;
    let body_height = (body_bottom - body_top).max(1.0);
    let name_y = body_top + body_height * 0.42;
    let path_y = body_top + body_height * 0.67;
    painter.galley(
        pos2(
            center_x - name_galley.size().x * 0.5,
            name_y - name_galley.size().y * 0.5,
        ),
        name_galley,
        name_color,
    );
    painter.galley(
        pos2(
            center_x - path_galley.size().x * 0.5,
            path_y - path_galley.size().y * 0.5,
        ),
        path_galley,
        path_color,
    );
}

/// Возвращает признак развёрнутого окна и запускает resize у внешних 8 px.
fn handle_window_edge_resize(ctx: &egui::Context) -> bool {
    let (pointer_pos, primary_pressed, is_maximized) = ctx.input(|input| {
        (
            input.pointer.hover_pos(),
            input.pointer.primary_pressed(),
            input.viewport().maximized.unwrap_or(false),
        )
    });
    if is_maximized {
        return true;
    }
    let Some(pos) = pointer_pos else {
        return false;
    };
    let rect = ctx.screen_rect();
    if pos.x < rect.left() || pos.x > rect.right() || pos.y < rect.top() || pos.y > rect.bottom() {
        return false;
    }
    const EDGE: f32 = 8.0;
    let left = pos.x <= rect.left() + EDGE;
    let right = pos.x >= rect.right() - EDGE;
    let top = pos.y <= rect.top() + EDGE;
    let bottom = pos.y >= rect.bottom() - EDGE;
    let (direction, cursor) = match (top, bottom, left, right) {
        (true, _, true, _) => (
            egui::ResizeDirection::NorthWest,
            egui::CursorIcon::ResizeNwSe,
        ),
        (true, _, _, true) => (
            egui::ResizeDirection::NorthEast,
            egui::CursorIcon::ResizeNeSw,
        ),
        (_, true, true, _) => (
            egui::ResizeDirection::SouthWest,
            egui::CursorIcon::ResizeNeSw,
        ),
        (_, true, _, true) => (
            egui::ResizeDirection::SouthEast,
            egui::CursorIcon::ResizeNwSe,
        ),
        (true, _, _, _) => (
            egui::ResizeDirection::North,
            egui::CursorIcon::ResizeVertical,
        ),
        (_, true, _, _) => (
            egui::ResizeDirection::South,
            egui::CursorIcon::ResizeVertical,
        ),
        (_, _, true, _) => (
            egui::ResizeDirection::West,
            egui::CursorIcon::ResizeHorizontal,
        ),
        (_, _, _, true) => (
            egui::ResizeDirection::East,
            egui::CursorIcon::ResizeHorizontal,
        ),
        _ => return false,
    };
    if primary_pressed {
        ctx.send_viewport_cmd(egui::ViewportCommand::BeginResize(direction));
    }
    ctx.set_cursor_icon(cursor);
    false
}

// Единая геометрия правого кластера шапки: все элементы выровнены по одной
// вертикальной оси и имеют высоту 28 px.
const HEADER_TOOL_HEIGHT: f32 = 28.0;
const HEADER_TOOL_RADIUS: u8 = 6;
const HEADER_STATUS_WIDTH: f32 = 84.0;
const HEADER_MUSIC_WIDTH: f32 = 28.0;
const HEADER_WINDOW_WIDTH: f32 = 30.0;
const HEADER_WINDOW_RADIUS: u8 = 5;
const HEADER_WINDOW_GAP: f32 = 1.0;
const HEADER_DIVIDER_HEIGHT: f32 = 18.0;
const HEADER_DIVIDER_MARGIN: f32 = 8.0;
const HEADER_ACTION_PAD_X: f32 = 8.0;
const HEADER_ACTION_MIN_WIDTH: f32 = 40.0;
const HEADER_GLYPH_REACH: f32 = 4.55;
const HEADER_GLYPH_BOX_HALF: f32 = 5.25;
const HEADER_TOOL_FILL: Color32 = Color32::from_rgb(0x11, 0x13, 0x19);
const HEADER_TOOL_STROKE: Color32 = Color32::from_rgb(0x26, 0x2B, 0x38);
const HEADER_TOOL_HOVER_FILL: Color32 = Color32::from_rgb(0x1B, 0x10, 0x14);
const HEADER_TOOL_HOVER_STROKE: Color32 = Color32::from_rgb(0x8E, 0x18, 0x24);
const HEADER_STATUS_STROKE: Color32 = Color32::from_rgb(0x23, 0x27, 0x33);
const HEADER_STATUS_TEXT: Color32 = Color32::from_rgb(0xD4, 0xD8, 0xE2);
const HEADER_DIVIDER_COLOR: Color32 = Color32::from_rgb(0x23, 0x27, 0x33);
const HEADER_GLYPH_COLOR: Color32 = Color32::from_rgb(0xD9, 0x38, 0x48);
const HEADER_WINDOW_HOVER_FILL: Color32 = Color32::from_rgb(0x24, 0x11, 0x16);
const HEADER_CLOSE_HOVER_FILL: Color32 = Color32::from_rgb(0xC8, 0x10, 0x20);
// Шапка рисует собственные глифы 10.5 px / 1.4 px; эта type-check ссылка
// сохраняет прежний помощник `fx.rs` достижимым и не меняет отрисовку.
const _: fn(&egui::Painter, Rect, fx::WindowGlyph, Color32) = fx::paint_window_glyph;

/// Тактическая статус-пилюля фиксированного размера 84×28 px.
fn header_status_pill(
    ui: &mut Ui,
    status_busy: bool,
    status_text: &str,
    status_detail: &str,
    now: f64,
) -> egui::Response {
    let (rect, response) = ui.allocate_exact_size(
        vec2(HEADER_STATUS_WIDTH, HEADER_TOOL_HEIGHT),
        Sense::hover(),
    );
    let painter = ui.painter();
    painter.rect_filled(
        rect,
        CornerRadius::same(HEADER_TOOL_RADIUS),
        HEADER_TOOL_FILL,
    );
    painter.rect_stroke(
        rect,
        CornerRadius::same(HEADER_TOOL_RADIUS),
        Stroke::new(1.0_f32, HEADER_STATUS_STROKE),
        egui::StrokeKind::Inside,
    );
    let (dot_color, halo_color) = if status_busy {
        let pulse = 0.35 + 0.65 * (0.5 + 0.5 * (now as f32 * 4.4).sin());
        (
            Color32::from_rgb(0xE5, 0x09, 0x14),
            Color32::from_rgba_unmultiplied(0xE5, 0x09, 0x14, (110.0 * pulse) as u8),
        )
    } else {
        (
            Color32::from_rgb(0x22, 0xC5, 0x5E),
            Color32::from_rgba_unmultiplied(0x22, 0xC5, 0x5E, 80),
        )
    };
    let dot_center = pos2(rect.left() + 12.0, rect.center().y);
    painter.circle_filled(dot_center, 5.0, halo_color);
    painter.circle_filled(dot_center, 3.0, dot_color);
    let galley = painter.layout_no_wrap(
        status_text.to_owned(),
        FontId::proportional(11.5),
        HEADER_STATUS_TEXT,
    );
    painter.galley(
        pos2(
            rect.center().x - galley.size().x / 2.0,
            rect.center().y - galley.size().y / 2.0,
        ),
        galley,
        HEADER_STATUS_TEXT,
    );
    response.on_hover_text(format!("СТАТУС: {status_detail}"))
}

/// Ширина кнопки действия шапки: общий расчёт для резерва правого кластера
/// и для самой отрисовки, чтобы центральные вкладки не перекрывались.
fn header_action_button_width(painter: &egui::Painter, label: &str) -> f32 {
    let galley = painter.layout_no_wrap(
        label.to_owned(),
        FontId::proportional(12.0),
        HEADER_STATUS_TEXT,
    );
    (galley.size().x + HEADER_ACTION_PAD_X * 2.0).max(HEADER_ACTION_MIN_WIDTH)
}

/// Кнопка действия шапки с единственной чистой внешней рамкой (без внутренней
/// вертикальной черты), высотой 28 px и радиусом 6 px.
fn header_action_button(ui: &mut Ui, label: &str) -> egui::Response {
    let width = header_action_button_width(ui.painter(), label);
    let (rect, response) = ui.allocate_exact_size(vec2(width, HEADER_TOOL_HEIGHT), Sense::click());
    let hovered = response.hovered();
    let (fill, stroke) = if hovered {
        (HEADER_TOOL_HOVER_FILL, HEADER_TOOL_HOVER_STROKE)
    } else {
        (HEADER_TOOL_FILL, HEADER_TOOL_STROKE)
    };
    let color = if hovered { WHITE } else { HEADER_STATUS_TEXT };
    let painter = ui.painter();
    painter.rect_filled(rect, CornerRadius::same(HEADER_TOOL_RADIUS), fill);
    painter.rect_stroke(
        rect,
        CornerRadius::same(HEADER_TOOL_RADIUS),
        Stroke::new(1.0_f32, stroke),
        egui::StrokeKind::Inside,
    );
    let galley = painter.layout_no_wrap(label.to_owned(), FontId::proportional(12.0), color);
    painter.galley(rect.center() - galley.size() / 2.0, galley, color);
    if hovered {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    response
}

/// Кнопка «НАСТРОЙКИ» шапки с маленькой алой точкой, если найден новый релиз.
fn header_action_button_with_update_dot(
    ui: &mut Ui,
    label: &str,
    update_version: Option<&str>,
) -> egui::Response {
    let response = header_action_button(ui, label);
    if let Some(version) = update_version {
        let center = pos2(response.rect.right() - 8.0, response.rect.top() + 8.0);
        let painter = ui.painter();
        painter.circle_filled(center, 3.2, Color32::from_rgb(38, 11, 16));
        painter.circle_filled(center, 2.0, Color32::from_rgb(255, 66, 84));
        response.on_hover_text(format!(
            "Доступно обновление v{version} — откройте настройки"
        ))
    } else {
        response
    }
}

/// Оконный контрол 30×28 px с единым оптическим боксом иконки 10.5×10.5 px.
fn window_control_button(ui: &mut Ui, glyph: fx::WindowGlyph, is_close: bool) -> egui::Response {
    let (rect, response) = ui.allocate_exact_size(
        vec2(HEADER_WINDOW_WIDTH, HEADER_TOOL_HEIGHT),
        Sense::click(),
    );
    let hovered = response.hovered();
    let fill = if hovered {
        if is_close {
            HEADER_CLOSE_HOVER_FILL
        } else {
            HEADER_WINDOW_HOVER_FILL
        }
    } else {
        Color32::TRANSPARENT
    };
    let color = if hovered { WHITE } else { HEADER_GLYPH_COLOR };
    let backdrop = if hovered { fill } else { HEADER_BG };
    let painter = ui.painter();
    painter.rect_filled(rect, CornerRadius::same(HEADER_WINDOW_RADIUS), fill);
    paint_header_window_glyph(painter, rect.center(), glyph, color, backdrop);
    if hovered {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    response
}

/// Векторные иконки оконных кнопок: одинаковый штрих 1.4 px и оптический
/// бокс 10.5×10.5 px (с учётом половины толщины линии).
fn paint_header_window_glyph(
    painter: &egui::Painter,
    center: egui::Pos2,
    glyph: fx::WindowGlyph,
    color: Color32,
    backdrop: Color32,
) {
    let stroke = Stroke::new(1.4_f32, color);
    let reach = HEADER_GLYPH_REACH;
    match glyph {
        fx::WindowGlyph::Tray => {
            // Открытый лоток и стрелка вниз.
            painter.line_segment(
                [
                    pos2(center.x - reach, center.y + 1.6),
                    pos2(center.x - reach, center.y + reach),
                ],
                stroke,
            );
            painter.line_segment(
                [
                    pos2(center.x - reach, center.y + reach),
                    pos2(center.x + reach, center.y + reach),
                ],
                stroke,
            );
            painter.line_segment(
                [
                    pos2(center.x + reach, center.y + reach),
                    pos2(center.x + reach, center.y + 1.6),
                ],
                stroke,
            );
            painter.line_segment(
                [
                    pos2(center.x, center.y - reach),
                    pos2(center.x, center.y + 1.2),
                ],
                stroke,
            );
            painter.line_segment(
                [
                    pos2(center.x - 2.9, center.y - 1.6),
                    pos2(center.x, center.y + 1.2),
                ],
                stroke,
            );
            painter.line_segment(
                [
                    pos2(center.x + 2.9, center.y - 1.6),
                    pos2(center.x, center.y + 1.2),
                ],
                stroke,
            );
        }
        fx::WindowGlyph::Minimize => {
            painter.line_segment(
                [
                    pos2(center.x - reach, center.y),
                    pos2(center.x + reach, center.y),
                ],
                stroke,
            );
        }
        fx::WindowGlyph::Maximize => {
            painter.rect_stroke(
                Rect::from_center_size(center, Vec2::splat(HEADER_GLYPH_BOX_HALF * 2.0)),
                CornerRadius::ZERO,
                stroke,
                egui::StrokeKind::Inside,
            );
        }
        fx::WindowGlyph::Restore => {
            let back = Rect::from_min_max(
                pos2(center.x - 1.2, center.y - HEADER_GLYPH_BOX_HALF),
                pos2(center.x + HEADER_GLYPH_BOX_HALF, center.y + 1.2),
            );
            let front = Rect::from_min_max(
                pos2(center.x - HEADER_GLYPH_BOX_HALF, center.y - 1.2),
                pos2(center.x + 1.2, center.y + HEADER_GLYPH_BOX_HALF),
            );
            painter.rect_stroke(back, CornerRadius::ZERO, stroke, egui::StrokeKind::Inside);
            painter.rect_filled(front, CornerRadius::ZERO, backdrop);
            painter.rect_stroke(front, CornerRadius::ZERO, stroke, egui::StrokeKind::Inside);
        }
        fx::WindowGlyph::Close => {
            painter.line_segment(
                [
                    pos2(center.x - reach, center.y - reach),
                    pos2(center.x + reach, center.y + reach),
                ],
                stroke,
            );
            painter.line_segment(
                [
                    pos2(center.x + reach, center.y - reach),
                    pos2(center.x - reach, center.y + reach),
                ],
                stroke,
            );
        }
    }
}

/// Кнопка-динамик 28×28 px в общей палитре тулбара: алый динамик с волнами у
/// включённой музыки и приглушённый динамик с диагональной чертой у выключенной.
fn bg_music_button(ui: &mut Ui, active: bool) -> egui::Response {
    let (rect, response) =
        ui.allocate_exact_size(vec2(HEADER_MUSIC_WIDTH, HEADER_TOOL_HEIGHT), Sense::click());
    let hovered = response.hovered();
    let (fill, stroke) = if hovered {
        (HEADER_TOOL_HOVER_FILL, HEADER_TOOL_HOVER_STROKE)
    } else {
        (HEADER_TOOL_FILL, HEADER_TOOL_STROKE)
    };
    let painter = ui.painter();
    painter.rect_filled(rect, CornerRadius::same(HEADER_TOOL_RADIUS), fill);
    painter.rect_stroke(
        rect,
        CornerRadius::same(HEADER_TOOL_RADIUS),
        Stroke::new(1.0_f32, stroke),
        egui::StrokeKind::Inside,
    );
    let color = if active {
        Color32::from_rgb(0xE5, 0x09, 0x14)
    } else {
        Color32::from_rgb(0x6E, 0x74, 0x85)
    };
    let center = rect.center();
    // Корпус динамика и раструб-трапеция (обе фигуры выпуклые).
    painter.rect_filled(
        Rect::from_min_max(
            pos2(center.x - 7.2, center.y - 2.6),
            pos2(center.x - 4.2, center.y + 2.6),
        ),
        CornerRadius::same(1),
        color,
    );
    painter.add(Shape::convex_polygon(
        vec![
            pos2(center.x - 4.2, center.y - 2.6),
            pos2(center.x - 1.0, center.y - 5.8),
            pos2(center.x - 1.0, center.y + 5.8),
            pos2(center.x - 4.2, center.y + 2.6),
        ],
        color,
        Stroke::NONE,
    ));
    if active {
        let arc_center = pos2(center.x - 1.0, center.y);
        for (radius, width) in [(3.8_f32, 1.3_f32), (6.4, 1.2)] {
            let points: Vec<egui::Pos2> = (0..=10)
                .map(|step| {
                    let t = -0.75 + 1.5 * (step as f32 / 10.0);
                    pos2(
                        arc_center.x + radius * t.cos(),
                        arc_center.y + radius * t.sin(),
                    )
                })
                .collect();
            painter.add(Shape::line(points, Stroke::new(width, color)));
        }
    } else {
        painter.line_segment(
            [
                pos2(center.x - 6.0, center.y - 5.6),
                pos2(center.x + 5.6, center.y + 5.6),
            ],
            Stroke::new(1.6_f32, color),
        );
    }
    if hovered {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    response
}

#[cfg(windows)]
fn windows_toast_context_ok() -> bool {
    use windows_sys::Win32::UI::Shell::{QUNS_ACCEPTS_NOTIFICATIONS, SHQueryUserNotificationState};
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GetForegroundWindow, GetWindowThreadProcessId,
    };
    unsafe {
        let mut state = 0;
        if SHQueryUserNotificationState(&mut state) != 0 || state != QUNS_ACCEPTS_NOTIFICATIONS {
            return false;
        }
        let hwnd = GetForegroundWindow();
        if hwnd.is_null() {
            return false;
        }
        let mut process_id = 0_u32;
        GetWindowThreadProcessId(hwnd, &mut process_id);
        process_id == std::process::id()
    }
}

#[cfg(not(windows))]
fn windows_toast_context_ok() -> bool {
    true
}

fn show_in_app_toast(ctx: &egui::Context, in_tray: bool) -> bool {
    if in_tray {
        return false;
    }
    let (focused, minimized) = ctx.input(|input| {
        let viewport = input.viewport();
        (
            viewport.focused.unwrap_or(true),
            viewport.minimized.unwrap_or(false),
        )
    });
    focused && !minimized && windows_toast_context_ok()
}

/// Рисует карточку уведомления и возвращает (клик по карточке, клик по ✕).
fn draw_scan_toast(ctx: &egui::Context, toast: &ScanToast, elapsed: f64, now: f64) -> (bool, bool) {
    const WIDTH: f32 = 320.0;
    const HEIGHT: f32 = 82.0;
    let appear = fx::ease_out_cubic((elapsed / 0.24).clamp(0.0, 1.0) as f32);
    let fade = ((SCAN_TOAST_SECONDS - elapsed) / 0.35).clamp(0.0, 1.0) as f32;
    let alpha = appear * fade;
    let screen = ctx.screen_rect();
    let top_left = pos2(
        screen.right() - 16.0 - WIDTH + (1.0 - appear) * 24.0,
        screen.bottom() - 16.0 - HEIGHT,
    );
    let mut card_clicked = false;
    let mut close_clicked = false;
    egui::Area::new(egui::Id::new("vd_scan_toast"))
        .order(Order::Foreground)
        .fixed_pos(top_left)
        .show(ctx, |ui| {
            let (rect, response) = ui.allocate_exact_size(vec2(WIDTH, HEIGHT), Sense::click());
            let close_rect = Rect::from_min_size(
                pos2(rect.right() - 28.0, rect.top() + 8.0),
                vec2(20.0, 20.0),
            );
            let close_response = ui.interact(
                close_rect,
                ui.make_persistent_id("vd_scan_toast_close"),
                Sense::click(),
            );
            let painter = ui.painter();
            // Мягкий красный ореол и тёмная непрозрачная подложка карточки.
            painter.rect_filled(
                rect.expand(3.0),
                CornerRadius::same(8),
                Color32::from_rgba_unmultiplied(229, 9, 20, (20.0 * alpha) as u8),
            );
            painter.rect_filled(
                rect,
                CornerRadius::same(6),
                fx::fade(Color32::from_rgb(16, 18, 24), alpha),
            );
            painter.rect_stroke(
                rect,
                CornerRadius::same(6),
                Stroke::new(1.2_f32, fx::fade(ACCENT_BRIGHT, alpha * 0.92)),
                egui::StrokeKind::Inside,
            );
            let dot = pos2(rect.left() + 17.0, rect.top() + 23.0);
            let pulse = 0.5 + 0.5 * (now as f32 * 3.6).sin();
            painter.circle_filled(
                dot,
                8.0,
                fx::fade(
                    Color32::from_rgb(229, 9, 20),
                    0.10 * alpha * (0.6 + 0.4 * pulse),
                ),
            );
            painter.circle_filled(dot, 3.8, fx::fade(Color32::from_rgb(235, 65, 75), alpha));
            let title_clip = Rect::from_min_max(
                pos2(rect.left() + 29.0, rect.top() + 9.0),
                pos2(rect.right() - 32.0, rect.top() + 33.0),
            );
            painter.with_clip_rect(title_clip).text(
                pos2(rect.left() + 29.0, rect.top() + 12.0),
                Align2::LEFT_TOP,
                &toast.title,
                FontId::proportional(13.0),
                fx::fade(WHITE, alpha),
            );
            let body_clip = Rect::from_min_max(
                pos2(rect.left() + 29.0, rect.top() + 35.0),
                pos2(rect.right() - 12.0, rect.bottom() - 9.0),
            );
            painter.with_clip_rect(body_clip).text(
                pos2(rect.left() + 29.0, rect.top() + 37.0),
                Align2::LEFT_TOP,
                &toast.body,
                FontId::proportional(11.5),
                fx::fade(INSPECTOR_LABEL, alpha),
            );
            if close_response.hovered() {
                painter.rect_filled(
                    close_rect,
                    CornerRadius::same(4),
                    fx::fade(Color32::from_rgb(55, 16, 22), alpha),
                );
            }
            let center = close_rect.center();
            let close_stroke =
                Stroke::new(1.3_f32, fx::fade(Color32::from_rgb(235, 65, 75), alpha));
            painter.line_segment(
                [center + vec2(-4.0, -4.0), center + vec2(4.0, 4.0)],
                close_stroke,
            );
            painter.line_segment(
                [center + vec2(4.0, -4.0), center + vec2(-4.0, 4.0)],
                close_stroke,
            );
            let track = Rect::from_min_max(
                pos2(rect.left() + 2.0, rect.bottom() - 4.0),
                pos2(rect.right() - 2.0, rect.bottom() - 1.5),
            );
            painter.rect_filled(
                track,
                CornerRadius::same(1),
                fx::fade(Color32::from_rgb(40, 31, 38), alpha),
            );
            let remaining = (1.0 - elapsed / SCAN_TOAST_SECONDS).clamp(0.0, 1.0) as f32;
            painter.rect_filled(
                Rect::from_min_max(
                    track.min,
                    pos2(track.left() + track.width() * remaining, track.max.y),
                ),
                CornerRadius::same(1),
                fx::fade(ACCENT_BRIGHT, alpha),
            );
            if close_response.hovered() || response.hovered() {
                ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
            }
            close_clicked = close_response.clicked();
            card_clicked = response.clicked() && !close_clicked;
        });
    (card_clicked, close_clicked)
}

impl VideoDupesApp {
    fn new(cc: &eframe::CreationContext<'_>) -> Self {
        install_fonts(&cc.egui_ctx);
        apply_theme(&cc.egui_ctx);
        let mut config = config::load();
        normalize_config(&mut config);
        // Первый кадр сразу рисуется в «умном» масштабе, без вспышки
        // нативного (избыточно крупного на 125–175% дисплеях) интерфейса.
        let native_ppp = cc.egui_ctx.native_pixels_per_point().unwrap_or(1.0);
        cc.egui_ctx
            .set_zoom_factor(smart_ui_zoom_factor(native_ppp, config.ui_scale_percent));
        cc.egui_ctx.set_pixels_per_point(smart_ui_pixels_per_point(
            native_ppp,
            config.ui_scale_percent,
        ));
        let (tx, rx) = mpsc::channel();
        let photo_tab = media_gui::MediaTabState::new(MediaKind::Photo, config.photo.clone());
        let music_tab = media_gui::MediaTabState::new(MediaKind::Music, config.music.clone());
        let docs_tab =
            media_gui::MediaTabState::new(MediaKind::Documents, config.documents.clone());
        let organizer = organizer_targets_gui::OrganizerTabState::new(&config.organizer);
        let smart_organizer =
            smart_organizer_gui::SmartOrganizerTabState::new(&config.smart_organizer);
        let batch_rename = batch_rename_gui::BatchRenameTabState::new();
        let tools = tools_gui::ToolsState::new(&config.tools);
        let drives = config::detect_drives();
        let broken_files = broken_files_gui::BrokenFilesState::new(&drives);
        let extensions_input = config.extensions.join(", ");
        let steps_guide_anim_start = (config.animations == AnimationMode::Full).then(Instant::now);
        Self {
            extensions_input,
            config,
            config_dirty: false,
            config_error: None,
            config_writes_enabled: true,
            applied_ui_scale: None,
            reposition_frames: 12,
            extensions_error: None,
            drives,
            last_clicked_drive: None,
            media_tools: similar::locate_tools(),
            tx,
            rx,
            result: None,
            scanning: false,
            scan_intro_started: None,
            scan_progress: None,
            next_scan_id: 0,
            active_scan_id: 0,
            selected_file: None,
            groups_shown: 40,
            previews: HashMap::new(),
            thumbs: HashMap::new(),
            row_thumbs: RowThumbCache::default(),
            preview_queue: VecDeque::new(),
            preview_in_flight: 0,
            video_analysis_errors_open: false,
            review_open: false,
            compare_mode: true,
            review_finish: None,
            pending_delete_report: None,
            pending_hidden_notice_scan: None,
            freed_animation: None,
            folder_pick_animation: None,
            folder_showcase: FolderShowcaseState::default(),
            center_rect: None,
            removal_choice: RemovalChoice::Trash,
            deleting: false,
            hardlinking: false,
            delete_progress: None,
            status: None,
            last_delete_messages: Vec::new(),
            active_tab: AppTab::Video,
            scan_cut_seed: 0,
            tab_cut_seed: 0,
            tab_blade_started: None,
            tab_transition_counter: 0,
            last_active_tab: None,
            last_tab_switch_time: f64::NEG_INFINITY,
            last_navigation_signature: None,
            system_cut_started: None,
            system_cut_seed: 0,
            system: system_gui::SystemTabState::new(),
            broken_files,
            organizer,
            smart_organizer,
            batch_rename,
            batch_rename_active: false,
            audit_log: crate::audit_log::load(),
            photo_tab,
            music_tab,
            docs_tab,
            tools,
            last_dup_tab: AppTab::Video,
            last_sys_tab: AppTab::Tails,
            last_sort_tab: AppTab::SortTargets,
            analysis_trash_confirm: None,
            copy_feedback: None,
            general_settings_open: false,
            settings_visibility: 0.0,
            settings_animation: None,
            about_open: false,
            about_visibility: 0.0,
            about_animation: None,
            about_last_opened_url: None,
            about_link_copied: false,
            about_fallback_copy: false,
            about_url_launch: None,
            updates: UpdateUiState::Idle,
            exit_for_update: false,
            startup_splash: StartupSplash::new(),
            steps_guide_anim_start,
            onboarding: onboarding_gui::OnboardingState::default(),
            onboarding_zones: onboarding_gui::OnboardingZones::default(),
            settings_tab: onboarding_gui::SettingsTab::General,
            settings_audit_active: false,
            cache_usage: config::CacheUsage::default(),
            result_search: String::new(),
            reference_folder: None,
            video_charts: charts::ChartsState::default(),
            video_chart_group: None,
            video_chart_extension: None,
            video_chart_scroll_to: None,
            start_minimized: false,
            in_tray: false,
            scan_toasts: VecDeque::new(),
            active_scan_toast: None,
        }
    }

    /// Свернуть окно в трей: скрыть окно и очистить кэши UI-текстур/превью,
    /// оставив лёгкий фоновый таймер автосортировки.
    fn enter_tray(&mut self, ctx: &egui::Context) {
        self.in_tray = true;
        bg_music::pause();
        self.previews.clear();
        self.thumbs.clear();
        self.preview_queue.clear();
        self.row_thumbs = RowThumbCache::default();
        self.organizer.previews.clear();
        self.organizer.thumbs.clear();
        self.organizer.preview_queue.clear();
        crate::smart_organizer::enter_tray();
        ctx.request_repaint_after(Duration::from_millis(500));
    }

    /// Включён ли фоновый агент в трее (ежедневная тихая автосортировка).
    fn background_tray_enabled(&self) -> bool {
        self.config.smart_organizer.auto_sort_enabled
    }

    /// Приводит фоновую музыку к текущим настройкам и состоянию окна:
    /// в трее и при выключенной музыке (или нулевой громкости) — тишина.
    fn apply_bg_music_state(&mut self) {
        if self.in_tray || !self.config.bg_music_enabled || self.config.bg_music_volume == 0 {
            bg_music::pause();
        } else {
            bg_music::start(self.config.bg_music_volume);
        }
    }

    /// Применяет настройку фоновой музыки и сразу сохраняет `config.json`.
    fn commit_bg_music(&mut self) {
        self.config_dirty = true;
        self.apply_bg_music_state();
        self.persist_config();
    }

    /// Полное завершение: сохранить конфигурацию, убрать значок трея и выйти.
    fn exit_completely(&mut self) -> ! {
        bg_music::stop();
        self.sync_tab_configs();
        let _ = config::save(&self.config);
        crate::smart_organizer::remove_tray_icon_now();
        std::process::exit(0);
    }

    fn set_status(&mut self, text: impl Into<String>, error: bool) {
        self.status = Some(StatusMessage {
            text: text.into(),
            error,
        });
    }

    fn handle_update_action(&mut self, action: UpdateUiAction, ctx: &egui::Context) {
        match action {
            UpdateUiAction::Check => self.start_update_check(ctx),
            UpdateUiAction::Download => {
                let info = match &self.updates {
                    UpdateUiState::Available(info)
                    | UpdateUiState::Error {
                        info: Some(info), ..
                    } => Some(info.clone()),
                    _ => None,
                };
                if let Some(info) = info {
                    self.start_update_download(info, ctx);
                }
            }
            UpdateUiAction::Install => {
                let downloaded = match &self.updates {
                    UpdateUiState::Downloaded(downloaded) => Some(downloaded.clone()),
                    _ => None,
                };
                if let Some(downloaded) = downloaded {
                    self.install_downloaded_update(downloaded, ctx);
                }
            }
        }
    }

    fn start_update_check(&mut self, ctx: &egui::Context) {
        if self.updates.is_busy() || matches!(&self.updates, UpdateUiState::Downloaded(_)) {
            return;
        }
        self.updates = UpdateUiState::Checking;
        let tx = self.tx.clone();
        let repaint_ctx = ctx.clone();
        crate::updater::check_for_updates_async(move |result| {
            let _ = tx.send(UiMessage::UpdateCheckFinished(result));
            repaint_ctx.request_repaint();
        });
        ctx.request_repaint();
    }

    fn start_update_download(&mut self, info: crate::updater::UpdateInfo, ctx: &egui::Context) {
        if self.updates.is_busy() {
            return;
        }
        let total = (info.size > 0).then_some(info.size);
        self.updates = UpdateUiState::Downloading {
            info: info.clone(),
            downloaded: 0,
            total,
        };
        let tx_progress = self.tx.clone();
        let ctx_progress = ctx.clone();
        let tx_done = self.tx.clone();
        let ctx_done = ctx.clone();
        crate::updater::download_and_apply_update_async(
            info,
            move |progress| {
                let _ = tx_progress.send(UiMessage::UpdateDownloadProgress(progress));
                ctx_progress.request_repaint();
            },
            move |result| {
                let _ = tx_done.send(UiMessage::UpdateDownloadFinished(result));
                ctx_done.request_repaint();
            },
        );
        ctx.request_repaint();
    }

    fn install_downloaded_update(
        &mut self,
        downloaded: crate::updater::DownloadedUpdate,
        ctx: &egui::Context,
    ) {
        let version = downloaded.version.clone();
        match crate::updater::apply_downloaded_update(&downloaded) {
            Ok(()) => {
                self.updates = UpdateUiState::Installing { version };
                self.exit_for_update = true;
                self.set_status("Установка обновления: перезапуск приложения…", false);
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            }
            Err(error) => {
                self.updates = UpdateUiState::Error {
                    message: error.clone(),
                    info: None,
                };
                self.set_status(format!("Не удалось установить обновление: {error}"), true);
            }
        }
        ctx.request_repaint();
    }

    fn active_tab_scanning(&self) -> bool {
        match self.active_tab {
            AppTab::Video => self.scanning,
            AppTab::Photo => self.photo_tab.scanning,
            AppTab::Music => self.music_tab.scanning,
            AppTab::Documents => self.docs_tab.scanning,
            AppTab::System => {
                if self.system.monitor_active {
                    false
                } else if self.system.appdata_active {
                    self.system.appdata_scanning
                } else {
                    self.system.scanning
                }
            }
            AppTab::BrokenFiles => self.broken_files.scanning,
            AppTab::Space => self.tools.space_scanning(),
            AppTab::Tails => self.tools.tails_scanning(),
            AppTab::SortTargets => self.organizer.scanning,
            AppTab::SortSmart => {
                self.smart_organizer.scanning
                    || (self.batch_rename_active && self.batch_rename.scanning)
            }
        }
    }

    /// Идёт ли фоновая операция хотя бы в одной вкладке: сканирование,
    /// очистка, сортировка, удаление или создание жёстких ссылок.
    fn any_background_activity(&self) -> bool {
        self.scanning
            || self.deleting
            || self.hardlinking
            || self.photo_tab.scanning
            || self.photo_tab.deleting
            || self.music_tab.scanning
            || self.music_tab.deleting
            || self.docs_tab.scanning
            || self.docs_tab.deleting
            || self.system.is_busy()
            || self.broken_files.is_busy()
            || self.tools.is_busy()
            || self.organizer.is_busy()
            || self.smart_organizer.is_busy()
    }

    fn queue_scan_toast(
        &mut self,
        ctx: &egui::Context,
        target: AppTab,
        title: impl Into<String>,
        body: impl Into<String>,
    ) {
        if !show_in_app_toast(ctx, self.in_tray) {
            return;
        }
        if self.scan_toasts.len() >= 3 {
            self.scan_toasts.pop_front();
        }
        self.scan_toasts.push_back(ScanToast {
            target,
            title: title.into(),
            body: body.into(),
            started: 0.0,
        });
        ctx.request_repaint();
    }

    fn show_scan_toast(&mut self, ctx: &egui::Context, now: f64) {
        if self.active_scan_toast.is_none() && self.scan_toasts.is_empty() {
            return;
        }
        if !show_in_app_toast(ctx, self.in_tray) {
            self.active_scan_toast = None;
            self.scan_toasts.clear();
            return;
        }
        if self.active_scan_toast.is_none() {
            let Some(mut toast) = self.scan_toasts.pop_front() else {
                return;
            };
            toast.started = now;
            self.active_scan_toast = Some(toast);
        }
        let elapsed = self
            .active_scan_toast
            .as_ref()
            .map_or(0.0, |toast| now - toast.started);
        if elapsed >= SCAN_TOAST_SECONDS {
            self.active_scan_toast = None;
            ctx.request_repaint();
            return;
        }
        let Some(toast) = self.active_scan_toast.clone() else {
            return;
        };
        let (card_clicked, close_clicked) = draw_scan_toast(ctx, &toast, elapsed, now);
        if close_clicked {
            self.active_scan_toast = None;
            ctx.request_repaint();
        } else if card_clicked {
            self.active_scan_toast = None;
            self.activate_tab(ctx, toast.target);
            ctx.request_repaint();
        } else {
            ctx.request_repaint_after(Duration::from_millis(16));
        }
    }

    /// Воспроизводит звуковой эффект с учётом настроек и CLI-режима.
    pub(super) fn play_sound(&self, event: SoundEvent) {
        sound::play(event, &self.config);
    }

    /// Применяет «умный» масштаб, когда меняется системный DPI или выбранный
    /// пользователем `ui_scale_percent`. Результат всегда попадает в
    /// безопасный диапазон `0.85..=1.65`.
    fn apply_smart_ui_scale(&mut self, ctx: &egui::Context) {
        let native_ppp = ctx.native_pixels_per_point().unwrap_or(1.0);
        let percent = self.config.ui_scale_percent;
        let signature = (native_ppp.to_bits(), percent);
        if self.applied_ui_scale == Some(signature) {
            return;
        }
        let effective = smart_ui_pixels_per_point(native_ppp, percent);
        // Бэкенд/egui пересчитывает pixels_per_point как
        // `native_pixels_per_point * zoom_factor`, поэтому фиксируем
        // отношение в zoom_factor: значение сохраняется между кадрами, а
        // прямой вызов ниже сразу применяет его к текущему кадру.
        ctx.set_zoom_factor(smart_ui_zoom_factor(native_ppp, percent));
        ctx.set_pixels_per_point(effective);
        // Минимум задан в points и пересчитывается бэкендом через актуальный
        // effective_ppp: физический размер следует за масштабом, а логический
        // запас 288 + 344 + 588 points сохраняется на любом DPI.
        ctx.send_viewport_cmd(egui::ViewportCommand::MinInnerSize(vec2(
            MIN_WINDOW_WIDTH,
            MIN_WINDOW_HEIGHT,
        )));
        self.applied_ui_scale = Some(signature);
        ctx.request_repaint();
    }

    fn persist_config(&mut self) {
        if !self.config_dirty {
            return;
        }
        self.sync_tab_configs();
        self.config_dirty = false;
        match config::save(&self.config) {
            Ok(()) => self.config_error = None,
            Err(error) => self.config_error = Some(error),
        }
    }

    /// Тихо сохраняет настройки перед стартом сканирования: последние
    /// выбранные диски и фильтры уже применены, а ошибка фоновой записи
    /// (например, `os error 5` на Windows) не должна показываться красным
    /// баннером поверх идущего сканирования.
    fn save_config_silently(&mut self) {
        self.config_dirty = false;
        self.config_error = None;
        if !self.config_writes_enabled {
            return;
        }
        let _ = config::save(&self.config);
    }

    fn sync_tab_configs(&mut self) {
        self.config.photo = self.photo_tab.config.clone();
        self.config.music = self.music_tab.config.clone();
        self.config.documents = self.docs_tab.config.clone();
        self.config.tools = self.tools.to_config();
        self.organizer.apply_keyword_edits();
        self.config.organizer = self.organizer.to_config();
        self.config.smart_organizer = self.smart_organizer.to_config();
    }

    fn receive_messages(&mut self, ctx: &egui::Context) {
        // Dry-Run «Умной раскладки» живёт в отдельном канале: опрашиваем его
        // в каждом кадре, даже если открыта другая вкладка.
        smart_organizer_gui::poll_smart_scan(self, ctx);
        loop {
            match self.rx.try_recv() {
                Ok(UiMessage::ScanFinished {
                    id,
                    outcome,
                    cancelled,
                }) => {
                    if id != self.active_scan_id {
                        continue;
                    }
                    self.scanning = false;
                    self.scan_progress = None;
                    match outcome {
                        Ok(model) => {
                            let group_count = model.groups.len();
                            let file_count = model.total_files();
                            let reclaimable = model.reclaimable_bytes();
                            let failed = model.failed_analysis;
                            self.result = Some(model);
                            self.selected_file = None;
                            self.groups_shown = 40;
                            self.video_chart_group = None;
                            self.video_chart_extension = None;
                            self.video_chart_scroll_to = None;
                            self.review_open = false;
                            if group_count == 0 {
                                self.set_status(
                                    if failed > 0 {
                                        format!("Подходящих групп не найдено; не удалось проанализировать файлов: {failed}.")
                                    } else {
                                        "Дубликаты не найдены. Файлы не изменялись.".into()
                                    },
                                    failed > 0,
                                );
                            } else {
                                self.set_status(
                                    format!(
                                        "Сканирование завершено: групп {group_count}, файлов {file_count}{}.",
                                        if failed > 0 {
                                            format!("; ошибок анализа: {failed}")
                                        } else {
                                            String::new()
                                        }
                                    ),
                                    false,
                                );
                            }
                            let body = if group_count == 0 {
                                "Дубликаты не найдены.".to_string()
                            } else {
                                format!(
                                    "Групп: {group_count}; файлов: {file_count}. Можно открыть список на удаление."
                                )
                            };
                            send_scan_notification(body, self.config.notifications_enabled);
                            self.queue_scan_toast(
                                ctx,
                                AppTab::Video,
                                "ПОИСК ВИДЕО ЗАВЕРШЁН",
                                format!(
                                    "Найдено: {group_count} групп · {}",
                                    format_size(reclaimable)
                                ),
                            );
                            self.play_sound(SoundEvent::ScanComplete);
                        }
                        Err(error) => {
                            if cancelled {
                                self.set_status(
                                    "Сканирование отменено. Файлы не изменялись.",
                                    false,
                                );
                            } else {
                                self.set_status(format!("Ошибка сканирования: {error}"), true);
                                self.play_sound(SoundEvent::Warning);
                            }
                        }
                    }
                }
                Ok(UiMessage::PreviewReady {
                    path,
                    thumbnail,
                    result,
                }) => {
                    self.preview_in_flight = self.preview_in_flight.saturating_sub(1);
                    let state = match result {
                        Ok(image) => {
                            let PreviewImage {
                                width,
                                height,
                                rgba,
                                meta,
                            } = image;
                            let image = egui::ColorImage::from_rgba_unmultiplied(
                                [width as usize, height as usize],
                                &rgba,
                            );
                            let name = format!("preview:{}:{thumbnail}", path.display());
                            let texture =
                                ctx.load_texture(name, image, egui::TextureOptions::LINEAR);
                            PreviewState::Ready { texture, meta }
                        }
                        Err(error) => PreviewState::Failed(error),
                    };
                    let target = if thumbnail {
                        &mut self.thumbs
                    } else {
                        &mut self.previews
                    };
                    if target.contains_key(&path) {
                        target.insert(path, state);
                    }
                }
                Ok(UiMessage::DeleteFinished(report)) => {
                    record_duplicate_deletion(self, "ВИДЕО", &report);
                    if self.review_finish.is_some() {
                        // Работа уже выполнена, но церемония с клинком ещё
                        // идёт: покажем итог и счётчик после её завершения.
                        self.pending_delete_report = Some(report);
                    } else {
                        let now = ctx.input(|input| input.time);
                        self.finish_delete(report, now);
                    }
                }
                Ok(UiMessage::MediaScanFinished {
                    tab,
                    id,
                    outcome,
                    cancelled,
                }) => {
                    media_gui::handle_scan_finished(self, tab, id, outcome, cancelled, ctx);
                }
                Ok(UiMessage::MediaPreviewReady {
                    tab,
                    path,
                    thumbnail,
                    result,
                }) => {
                    self.preview_in_flight = self.preview_in_flight.saturating_sub(1);
                    media_gui::handle_preview_ready(self, tab, path, thumbnail, result, ctx);
                }
                Ok(UiMessage::RowThumbReady { tab, path, result }) => {
                    let cache = match tab {
                        MediaKind::Video => &mut self.row_thumbs,
                        MediaKind::Photo => &mut self.photo_tab.row_thumbs,
                        _ => continue,
                    };
                    cache.complete(ctx, tab, path, result);
                    ctx.request_repaint();
                }
                Ok(UiMessage::MediaDeleteFinished { tab, report }) => {
                    let section = match tab {
                        MediaKind::Video => "ДУБЛИКАТЫ · ВИДЕО",
                        MediaKind::Photo => "ДУБЛИКАТЫ · ФОТО",
                        MediaKind::Music => "ДУБЛИКАТЫ · МУЗЫКА",
                        MediaKind::Documents => "ДУБЛИКАТЫ · ДОКУМЕНТЫ",
                    };
                    record_duplicate_deletion(self, section, &report);
                    let now = ctx.input(|input| input.time);
                    media_gui::handle_delete_finished(self, tab, report, now);
                }
                Ok(UiMessage::SystemScanFinished(scan)) => {
                    let files = scan.total_files();
                    let bytes = scan.total_bytes();
                    if system_gui::handle_scan_finished(self, *scan) {
                        self.queue_scan_toast(
                            ctx,
                            AppTab::System,
                            "АНАЛИЗ СИСТЕМЫ ЗАВЕРШЁН",
                            format!("Элементов: {files} · {}", format_size(bytes)),
                        );
                    }
                }
                Ok(UiMessage::SystemCleanFinished(report)) => {
                    system_gui::handle_clean_finished(self, *report, ctx);
                }
                Ok(UiMessage::AppDataScanProgress { done, total }) => {
                    self.system.appdata_progress = (done, total);
                    ctx.request_repaint();
                }
                Ok(UiMessage::AppDataQuarantineProgress {
                    processed,
                    moved,
                    total,
                    current,
                }) => {
                    self.system.appdata_move_processed = processed;
                    self.system.appdata_move_moved = moved;
                    self.system.appdata_move_total = total;
                    self.system.appdata_move_current = current;
                    ctx.request_repaint();
                }
                Ok(UiMessage::AppDataScanFinished(scan)) => {
                    let found = scan.folders.len();
                    let bytes = scan.total_bytes();
                    if system_gui::handle_appdata_scan_finished(self, *scan) {
                        self.queue_scan_toast(
                            ctx,
                            AppTab::System,
                            "СКАНИРОВАНИЕ APPDATA ЗАВЕРШЕНО",
                            format!("Найдено папок: {found} · {}", format_size(bytes)),
                        );
                    }
                }
                Ok(UiMessage::AppDataQuarantineFinished(report)) => {
                    system_gui::handle_appdata_quarantine_finished(self, *report, ctx);
                }
                Ok(UiMessage::AppDataUndoFinished(report)) => {
                    system_gui::handle_appdata_undo_finished(self, *report, ctx);
                }
                Ok(UiMessage::AppDataCleanupFinished(report)) => {
                    system_gui::handle_appdata_cleanup_finished(self, *report, ctx);
                }
                Ok(UiMessage::ToolsSpaceFinished(scan)) => {
                    let body = format!(
                        "Объём: {} · папок: {} · файлов: {}",
                        format_size(scan.total_bytes),
                        scan.folders.len(),
                        scan.files.len()
                    );
                    if tools_gui::handle_space_finished(self, *scan) {
                        self.queue_scan_toast(ctx, AppTab::Space, "АНАЛИЗ МЕСТА ЗАВЕРШЁН", body);
                    }
                }
                Ok(UiMessage::ToolsTailsFinished(scan)) => {
                    let total_bytes: u64 = scan.items.iter().map(|item| item.bytes).sum();
                    let body = format!(
                        "Найдено: {} элементов · {}",
                        scan.items.len(),
                        format_size(total_bytes)
                    );
                    if tools_gui::handle_tails_finished(self, *scan) {
                        self.queue_scan_toast(ctx, AppTab::Tails, "ПОИСК ХВОСТОВ ЗАВЕРШЁН", body);
                    }
                }
                Ok(UiMessage::ToolsDeleteFinished(report)) => {
                    tools_gui::handle_delete_finished(self, report, ctx);
                }
                Ok(UiMessage::OrganizerScanFinished { id, scan }) => {
                    organizer_targets_gui::handle_scan_finished(self, id, *scan, ctx);
                }
                Ok(UiMessage::OrganizerPreviewReady {
                    path,
                    thumbnail,
                    result,
                }) => {
                    organizer_targets_gui::handle_preview_ready(self, path, thumbnail, result, ctx);
                }
                Ok(UiMessage::OrganizerMoveFinished(outcome)) => {
                    organizer_targets_gui::handle_move_finished(self, *outcome, ctx);
                }
                Ok(UiMessage::OrganizerUndoFinished(outcome)) => {
                    organizer_targets_gui::handle_undo_finished(self, *outcome, ctx);
                }
                Ok(UiMessage::SmartOrganizerMoveFinished(outcome)) => {
                    smart_organizer_gui::handle_smart_move_finished(self, *outcome, ctx);
                }
                Ok(UiMessage::SmartOrganizerDuplicatesFinished { trashed, errors }) => {
                    smart_organizer_gui::handle_smart_duplicates_finished(
                        self, trashed, errors, ctx,
                    );
                }
                Ok(UiMessage::SmartOrganizerUndoFinished {
                    outcome,
                    had_transaction,
                }) => {
                    smart_organizer_gui::handle_smart_undo_finished(
                        self,
                        *outcome,
                        had_transaction,
                        ctx,
                    );
                }
                Ok(UiMessage::BatchRenamePreviewReady { id, plan }) => {
                    batch_rename_gui::handle_preview_finished(self, id, *plan, ctx);
                }
                Ok(UiMessage::BatchRenameApplyFinished(outcome)) => {
                    batch_rename_gui::handle_apply_finished(self, *outcome, ctx);
                }
                Ok(UiMessage::BatchRenameUndoFinished(outcome)) => {
                    batch_rename_gui::handle_undo_finished(self, *outcome, ctx);
                }
                Ok(UiMessage::BrokenScanFinished(outcome)) => {
                    broken_files_gui::handle_scan_finished(self, *outcome, ctx);
                }
                Ok(UiMessage::BrokenMoveFinished(outcome)) => {
                    broken_files_gui::handle_move_finished(self, *outcome, ctx);
                }
                Ok(UiMessage::BrokenUndoFinished(outcome)) => {
                    broken_files_gui::handle_undo_finished(self, *outcome, ctx);
                }
                Ok(UiMessage::HardlinkFinished(report)) => {
                    self.hardlinking = false;
                    self.delete_progress = None;
                    if report.converted > 0 || report.already_linked > 0 {
                        if let Some(model) = &mut self.result {
                            for group in &mut model.groups {
                                group.selected.clear();
                            }
                        }
                    }
                    self.last_delete_messages = report.errors.clone();
                    let failed_suffix = if report.failed > 0 {
                        format!(" Не заменено файлов: {}.", report.failed)
                    } else {
                        String::new()
                    };
                    self.set_status(
                        format!(
                            "Жёсткие ссылки: заменено {}, уже были ссылками {}, освобождено {}.{}",
                            report.converted,
                            report.already_linked,
                            format_size(report.freed_bytes),
                            failed_suffix
                        ),
                        report.failed > 0,
                    );
                    ctx.request_repaint();
                }
                Ok(UiMessage::AnalysisTrashFinished { path, result }) => {
                    match result {
                        Ok(()) => {
                            self.remove_failed_analysis_path(&path);
                            self.set_status(
                                format!("Файл перемещён в Корзину: {}", path.display()),
                                false,
                            );
                        }
                        Err(error) => {
                            self.set_status(
                                format!("Не удалось отправить в Корзину: {error}"),
                                true,
                            );
                        }
                    }
                    ctx.request_repaint();
                }
                Ok(UiMessage::UpdateCheckFinished(result)) => {
                    self.updates = match result {
                        crate::updater::UpdateCheckResult::UpdateAvailable(info) => {
                            UpdateUiState::Available(info)
                        }
                        crate::updater::UpdateCheckResult::UpToDate { current_version } => {
                            UpdateUiState::UpToDate {
                                version: current_version,
                            }
                        }
                        crate::updater::UpdateCheckResult::Error(message) => UpdateUiState::Error {
                            message,
                            info: None,
                        },
                    };
                    ctx.request_repaint();
                }
                Ok(UiMessage::UpdateDownloadProgress(progress)) => {
                    if let UpdateUiState::Downloading {
                        downloaded, total, ..
                    } = &mut self.updates
                    {
                        *downloaded = progress.downloaded;
                        if progress.total.is_some() {
                            *total = progress.total;
                        }
                    }
                    ctx.request_repaint();
                }
                Ok(UiMessage::UpdateDownloadFinished(result)) => {
                    let info = match &self.updates {
                        UpdateUiState::Downloading { info, .. } => Some(info.clone()),
                        _ => None,
                    };
                    self.updates = match result {
                        Ok(downloaded) => UpdateUiState::Downloaded(downloaded),
                        Err(message) => UpdateUiState::Error { message, info },
                    };
                    ctx.request_repaint();
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => break,
            }
        }
    }

    fn ensure_preview(&mut self, path: &Path, thumbnail: bool) {
        let exists = if thumbnail {
            self.thumbs.contains_key(path)
        } else {
            self.previews.contains_key(path)
        };
        if exists {
            return;
        }
        let target = if thumbnail {
            &mut self.thumbs
        } else {
            &mut self.previews
        };
        target.insert(path.to_path_buf(), PreviewState::Loading);
        self.preview_queue.push_back(PreviewJob {
            path: path.to_path_buf(),
            thumbnail,
        });
    }

    fn pump_previews(&mut self, ctx: &egui::Context) {
        let tools = self.media_tools.clone();
        while self.preview_in_flight < PREVIEW_WORKERS {
            let Some(job) = self.preview_queue.pop_front() else {
                break;
            };
            self.preview_in_flight += 1;
            let tx = self.tx.clone();
            let ctx = ctx.clone();
            let tools = tools.clone();
            std::thread::spawn(move || {
                let (width, height) = if job.thumbnail {
                    (THUMB_WIDTH, THUMB_HEIGHT)
                } else {
                    (similar::PREVIEW_WIDTH, similar::PREVIEW_HEIGHT)
                };
                let result = similar::load_preview_sized(tools.as_ref(), &job.path, width, height);
                let _ = tx.send(UiMessage::PreviewReady {
                    path: job.path,
                    thumbnail: job.thumbnail,
                    result,
                });
                ctx.request_repaint();
            });
        }
        self.pump_media_previews(ctx);
        match self.active_tab {
            AppTab::Video if !self.scanning && !self.deleting => {
                pump_row_thumb_queue(ctx, &self.tx, MediaKind::Video, &mut self.row_thumbs)
            }
            AppTab::Photo if !self.photo_tab.scanning && !self.photo_tab.deleting => {
                pump_row_thumb_queue(
                    ctx,
                    &self.tx,
                    MediaKind::Photo,
                    &mut self.photo_tab.row_thumbs,
                )
            }
            _ => {}
        }
    }

    /// Продвигает тайминги после отрисовки кадра: закрывает ревью, когда
    /// клинок закончил работу, и запускает счётчик освобождённого места.
    fn advance_animations(&mut self, now: f64) {
        if let Some(animation) = self.review_finish {
            if (now - animation.started) >= f64::from(REVIEW_FINISH_SECONDS) {
                self.review_finish = None;
                self.review_open = false;
                if let Some(report) = self.pending_delete_report.take() {
                    self.finish_delete(report, now);
                }
            }
        }
        if let Some(animation) = self.freed_animation {
            if (now - animation.started) >= f64::from(FREED_BANNER_SECONDS) {
                self.freed_animation = None;
            }
        }
    }

    /// Запускает стартовую заставку в первом кадре, продвигает её по времени
    /// и завершает досрочно по любому клику мыши или нажатию клавиши.
    fn update_startup_splash(&mut self, ctx: &egui::Context, now: f64) {
        if self.config.animations == AnimationMode::Off {
            self.startup_splash.skip();
            return;
        }
        if self.startup_splash.is_pending() {
            self.startup_splash.start(now);
        }
        let was_running = self.startup_splash.is_active();
        let dismiss = was_running
            && ctx.input(|input| {
                input.events.iter().any(|event| {
                    matches!(
                        event,
                        egui::Event::PointerButton { pressed: true, .. }
                            | egui::Event::Key { pressed: true, .. }
                    )
                })
            });
        if dismiss {
            self.startup_splash.skip();
        }
        self.startup_splash.advance(now);
        if was_running
            && self.startup_splash.is_done()
            && self.config.animations == AnimationMode::Full
        {
            // Заставка закрыла пустой экран — запускаем каскад карточки
            // «ПОРЯДОК ДЕЙСТВИЙ» сразу после её исчезновения.
            self.steps_guide_anim_start = Some(Instant::now());
        }
        if was_running {
            // Невидимая полноэкранная область выше панелей принимает клик,
            // закрывающий заставку, и не даёт ему нажать элемент под ней.
            let screen = ctx.screen_rect();
            let _ = egui::Area::new(egui::Id::new("vd_startup_splash_blocker"))
                .order(Order::Foreground)
                .fixed_pos(screen.min)
                .show(ctx, |ui| {
                    let _ = ui.allocate_exact_size(screen.size(), Sense::click());
                });
        }
    }

    fn paint_startup_splash(&self, ctx: &egui::Context, now: f64) {
        let rect = ctx.screen_rect();
        let layer = LayerId::new(Order::Foreground, egui::Id::new("vd_startup_splash"));
        let painter = ctx.layer_painter(layer).with_clip_rect(rect);
        self.startup_splash.paint(&painter, rect, now);
    }

    fn has_active_animation(&self, now: f64) -> bool {
        if self.startup_splash.is_active() {
            return true;
        }
        if self.folder_pick_animation.is_some() {
            return true;
        }
        if self.any_background_activity() {
            return true;
        }
        if self.config.animations != AnimationMode::Full {
            return false;
        }
        self.review_finish.is_some()
            || self.scan_intro_active(now)
            || self.freed_animation.is_some()
            || self
                .tab_blade_started
                .is_some_and(|started| (now - started) < f64::from(fx::SCANNER_SWEEP_SECONDS))
            || self.about_open
            || self.about_visibility > 0.001
            || self.settings_animation.is_some()
            || self.photo_tab.is_animating(now)
            || self.music_tab.is_animating(now)
            || self.docs_tab.is_animating(now)
            || self.tools.is_animating(now)
            || self.organizer.is_animating(now)
            // «Матрица» итогов системы крутится, пока не сменится графиками.
            || (self.active_tab == AppTab::System
                && self.system.outcome.is_some()
                && !self.system.show_dashboard)
    }

    fn ambient_active(&self) -> bool {
        self.active_tab == AppTab::Video
            && self.result.is_none()
            && !self.scanning
            && !self.deleting
            && !self.general_settings_open
            && self.config.animations != AnimationMode::Off
    }

    /// Подпись активной навигации: главная вкладка плюс активные флаги её
    /// подвкладок. Нужна, чтобы fade запускался и при программной смене.
    fn active_navigation_signature(&self) -> (AppTab, bool, bool, bool) {
        let (appdata, monitor, batch) = match self.active_tab {
            AppTab::System => (
                self.system.appdata_active,
                self.system.monitor_active,
                false,
            ),
            AppTab::SortSmart => (false, false, self.batch_rename_active),
            _ => (false, false, false),
        };
        (self.active_tab, appdata, monitor, batch)
    }

    /// Запоминает время смены вкладки для 0.16-секундного fade рабочей области.
    /// В `AnimationMode::Off` и `BackgroundOnly` декоративный переход выключен.
    fn record_tab_switch_time(&mut self, now: f64) {
        if self.config.animations == AnimationMode::Full {
            self.last_tab_switch_time = now;
        }
    }

    /// Лёгкий obsidian-оверлей `#07080C` поверх центральной рабочей области:
    /// alpha 115 → 0 за 0.16 с по `ease_out_cubic`. Не блокирует ввод и не
    /// трогает ни один виджет внутри вкладки.
    fn paint_tab_switch_fade(&self, ctx: &egui::Context, now: f64) {
        const TAB_SWITCH_FADE_SECONDS: f64 = 0.16;
        if self.config.animations != AnimationMode::Full {
            return;
        }
        let elapsed = now - self.last_tab_switch_time;
        if !(0.0..TAB_SWITCH_FADE_SECONDS).contains(&elapsed) {
            return;
        }
        let progress = (elapsed / TAB_SWITCH_FADE_SECONDS).clamp(0.0, 1.0) as f32;
        let ease_out = 1.0 - (1.0 - progress).powi(3);
        let alpha = (115.0 * (1.0 - ease_out)).round().clamp(0.0, 255.0) as u8;
        if alpha == 0 {
            return;
        }
        let rect = self
            .center_rect
            .unwrap_or_else(|| ctx.screen_rect())
            .intersect(ctx.screen_rect());
        if rect.width() <= 0.0 || rect.height() <= 0.0 {
            return;
        }
        let layer = LayerId::new(Order::Foreground, egui::Id::new("vd_tab_switch_fade"));
        ctx.layer_painter(layer).with_clip_rect(rect).rect_filled(
            rect,
            CornerRadius::ZERO,
            Color32::from_rgba_unmultiplied(0x07, 0x08, 0x0C, alpha),
        );
        ctx.request_repaint();
    }

    fn paint_tab_transition(&self, ctx: &egui::Context, now: f64) {
        let Some(started) = self.tab_blade_started else {
            return;
        };
        let elapsed = (now - started) as f32;
        // Cyber-Scanner живёт ровно 0.18 с: за пределами окна ни эффекта,
        // ни запроса перерисовки — вкладка не создаёт idle-нагрузку.
        if elapsed < 0.0 || elapsed >= fx::SCANNER_SWEEP_SECONDS {
            return;
        }
        // Сканер рисуется только в пределах рабочей области CentralPanel.
        let rect = self
            .center_rect
            .unwrap_or_else(|| ctx.screen_rect())
            .intersect(ctx.screen_rect());
        if rect.width() <= 4.0 || rect.height() <= 4.0 {
            return;
        }
        if self.config.screen_shake_enabled {
            if let Some(central) = self.center_rect {
                fx::apply_tab_content_shake(ctx, central, elapsed, self.tab_cut_seed);
            }
        }
        let layer = LayerId::new(Order::Foreground, egui::Id::new("vd_tab_cut"));
        let painter = ctx.layer_painter(layer).with_clip_rect(rect);
        // Кадры запрашиваются строго пока сканер активен (elapsed < 0.18 с).
        ctx.request_repaint();
        fx::paint_cyber_scanner(&painter, rect, elapsed);
    }

    /// Обрабатывает папки, брошенные в окно из Проводника: маршрутизирует их
    /// в активный раздел и запускает ту же flash-анимацию, что и диалог выбора.
    fn handle_dropped_folders(&mut self, ctx: &egui::Context) {
        let dropped = ctx.input(|input| input.raw.dropped_files.clone());
        if dropped.is_empty() {
            return;
        }
        let mut folders: Vec<PathBuf> = Vec::new();
        for file in dropped {
            let Some(path) = file.path else {
                continue;
            };
            // Брошенный обычный файл трактуем как его родительскую папку.
            let directory = if path.is_dir() {
                path
            } else {
                match path.parent() {
                    Some(parent) if parent.is_dir() => parent.to_path_buf(),
                    _ => continue,
                }
            };
            let absolute = std::path::absolute(&directory).unwrap_or(directory);
            if !folders.iter().any(|known| same_path(known, &absolute)) {
                folders.push(absolute);
            }
        }
        if folders.is_empty() {
            return;
        }
        normalize_folders(&mut folders);
        if folders.is_empty() || !self.route_dropped_folders(&folders) {
            return;
        }
        // Для нескольких папок сохраняем имя первой и добавляем «(+N)».
        let first = &folders[0];
        let flash_folder = if folders.len() > 1 {
            let name = first
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_else(|| first.display().to_string());
            let mut labeled = first.clone();
            labeled.set_file_name(format!("{name} (+{})", folders.len() - 1));
            labeled
        } else {
            first.clone()
        };
        announce_folder_picked(ctx, &flash_folder);
    }

    /// Возвращает `true`, если активный раздел принимает папки-источники.
    fn route_dropped_folders(&mut self, folders: &[PathBuf]) -> bool {
        let first = folders[0].clone();
        match self.active_tab {
            AppTab::Video => {
                append_source_folders(&mut self.config.folders, folders);
                self.config_dirty = true;
                true
            }
            AppTab::Photo => {
                append_source_folders(&mut self.photo_tab.config.folders, folders);
                self.config_dirty = true;
                true
            }
            AppTab::Music => {
                append_source_folders(&mut self.music_tab.config.folders, folders);
                self.config_dirty = true;
                true
            }
            AppTab::Documents => {
                append_source_folders(&mut self.docs_tab.config.folders, folders);
                self.config_dirty = true;
                true
            }
            AppTab::BrokenFiles => {
                append_source_folders(&mut self.broken_files.roots, folders);
                self.config_dirty = true;
                true
            }
            AppTab::Space => {
                self.tools.adopt_space_dropped_folder(first);
                self.config_dirty = true;
                true
            }
            AppTab::Tails => {
                self.tools.adopt_tails_dropped_folder(first);
                self.config_dirty = true;
                true
            }
            AppTab::SortTargets => {
                append_source_folders(&mut self.organizer.sources, folders);
                self.config_dirty = true;
                true
            }
            AppTab::SortSmart => {
                let accepted = self.smart_organizer.adopt_dropped_folder(first);
                if accepted {
                    self.config_dirty = true;
                }
                accepted
            }
            // «Очистка мусора» и «Призраки AppData» работают по белым спискам
            // системы и не принимают произвольные папки-источники.
            AppTab::System => false,
        }
    }

    /// Полноэкранная метка зоны сброса: пока Проводник тащит файлы над
    /// окном, поверх интерфейса рисуется затемнённая подложка с crimson-рамкой.
    fn paint_drop_overlay(&self, ctx: &egui::Context) {
        if !ctx.input(|input| !input.raw.hovered_files.is_empty()) || self.in_tray {
            return;
        }
        let screen = ctx.screen_rect();
        let layer = LayerId::new(Order::Foreground, egui::Id::new("vd_drop_overlay"));
        let painter = ctx.layer_painter(layer).with_clip_rect(screen);
        painter.rect_filled(
            screen,
            CornerRadius::ZERO,
            Color32::from_rgba_unmultiplied(8, 9, 13, 195),
        );
        painter.rect_stroke(
            screen.shrink(12.0),
            CornerRadius::same(8),
            Stroke::new(1.8_f32, ACCENT_BRIGHT),
            egui::StrokeKind::Inside,
        );
        let badge = Rect::from_center_size(
            screen.center(),
            vec2((screen.width() - 160.0).clamp(360.0, 640.0), 132.0),
        );
        painter.rect_filled(
            badge,
            CornerRadius::same(14),
            Color32::from_rgba_unmultiplied(18, 11, 15, 236),
        );
        painter.rect_stroke(
            badge,
            CornerRadius::same(14),
            Stroke::new(1.2_f32, Color32::from_rgba_unmultiplied(229, 9, 20, 190)),
            egui::StrokeKind::Inside,
        );
        // Векторная папка: тонкий crimson-контур и лёгкая заливка.
        let icon = Rect::from_center_size(
            pos2(badge.left() + 54.0, badge.center().y),
            vec2(48.0, 42.0),
        );
        let tab = Rect::from_min_max(
            pos2(icon.left() + 1.0, icon.top() + icon.height() * 0.12),
            pos2(
                icon.left() + icon.width() * 0.48,
                icon.top() + icon.height() * 0.36,
            ),
        );
        let body = Rect::from_min_max(
            pos2(icon.left() + 1.0, icon.top() + icon.height() * 0.28),
            pos2(icon.right() - 1.0, icon.bottom() - 1.0),
        );
        painter.rect_filled(tab, CornerRadius::same(3), fx::fade(ACCENT_BRIGHT, 0.16));
        painter.rect_filled(body, CornerRadius::same(4), fx::fade(ACCENT_BRIGHT, 0.16));
        painter.rect_stroke(
            body,
            CornerRadius::same(4),
            Stroke::new(1.7_f32, ACCENT_BRIGHT),
            egui::StrokeKind::Inside,
        );
        let tab_stroke = Stroke::new(1.7_f32, ACCENT_BRIGHT);
        painter.line_segment(
            [
                pos2(tab.left() + 0.5, body.top()),
                pos2(tab.left() + 0.5, tab.top()),
            ],
            tab_stroke,
        );
        painter.line_segment(
            [
                pos2(tab.left() + 0.5, tab.top()),
                pos2(tab.right() - 0.5, tab.top()),
            ],
            tab_stroke,
        );
        painter.line_segment(
            [
                pos2(tab.right() - 0.5, tab.top()),
                pos2(tab.right() - 0.5, body.top()),
            ],
            tab_stroke,
        );
        let text_left = icon.right() + 22.0;
        let title = "ПЕРЕТАЩИТЕ ПАПКУ СЮДА";
        let title_font = FontId::proportional(16.0);
        let title_pos = pos2(text_left, badge.center().y - 15.0);
        // Двойная отрисовка с микро-смещением имитирует bold без отдельного шрифта.
        for offset in [0.0_f32, 0.55] {
            painter.text(
                title_pos + vec2(offset, 0.0),
                Align2::LEFT_CENTER,
                title,
                title_font.clone(),
                WHITE,
            );
        }
        painter.text(
            pos2(text_left, badge.center().y + 17.0),
            Align2::LEFT_CENTER,
            "Отпустите, чтобы добавить в источники активного раздела",
            FontId::proportional(12.0),
            Color32::from_rgb(168, 176, 194),
        );
        ctx.request_repaint();
    }

    /// Забирает событие выбора папки (его пишет общий пикер источников и
    /// «УБОРКА») и запускает 0.85-секундный оверлей подтверждения.
    fn collect_folder_pick_animation(&mut self, ctx: &egui::Context) {
        let picked = ctx.data_mut(|data| {
            data.get_temp::<Option<(PathBuf, Instant)>>(egui::Id::new(FOLDER_PICK_EVENT_ID))
                .flatten()
        });
        let Some((folder, started)) = picked else {
            return;
        };
        ctx.data_mut(|data| {
            data.insert_temp(
                egui::Id::new(FOLDER_PICK_EVENT_ID),
                Option::<(PathBuf, Instant)>::None,
            );
        });
        if self.config.animations != AnimationMode::Off {
            self.folder_pick_animation = Some(fx::FolderPickAnimation::new(folder, started));
        }
    }

    /// Рисует неинтерактивный `Area` строго по центру рабочей области и
    /// запрашивает кадры только пока анимация активна (после 0.85 с — ноль
    /// фоновой нагрузки). Клики проходят сквозь оверлей сразу.
    fn paint_folder_pick_animation(&mut self, ctx: &egui::Context) {
        if self.config.animations == AnimationMode::Off {
            self.folder_pick_animation = None;
            return;
        }
        let Some(anim) = self.folder_pick_animation.clone() else {
            return;
        };
        if !anim.is_active() {
            self.folder_pick_animation = None;
            return;
        }
        let workspace = self
            .center_rect
            .unwrap_or_else(|| ctx.screen_rect())
            .intersect(ctx.screen_rect());
        if workspace.width() > 4.0 && workspace.height() > 4.0 {
            let panel_size = fx::FolderPickAnimation::panel_size(workspace);
            let panel_rect = Rect::from_center_size(workspace.center(), panel_size);
            egui::Area::new(egui::Id::new("vd_folder_pick"))
                .order(Order::Foreground)
                .interactable(false)
                .fixed_pos(panel_rect.min)
                .show(ctx, |ui| {
                    let (rect, _) = ui.allocate_exact_size(panel_rect.size(), Sense::hover());
                    anim.paint(ui.painter(), rect);
                });
        }
        ctx.request_repaint();
    }

    fn show_header(&mut self, ctx: &egui::Context) {
        let mut switch_to: Option<AppTab> = None;
        let mut open_general_settings = false;
        let mut open_about = false;
        let mut window_action: Option<WindowControlAction> = None;
        let now = ctx.input(|input| input.time);
        let is_maximized = ctx.input(|input| input.viewport().maximized.unwrap_or(false));
        let (scanning, deleting) = match self.active_tab {
            AppTab::Video => (self.scanning, self.deleting || self.hardlinking),
            AppTab::Photo => (self.photo_tab.scanning, self.photo_tab.deleting),
            AppTab::Music => (self.music_tab.scanning, self.music_tab.deleting),
            AppTab::Documents => (self.docs_tab.scanning, self.docs_tab.deleting),
            AppTab::System => {
                if self.system.monitor_active {
                    (false, false)
                } else if self.system.appdata_active {
                    (
                        self.system.appdata_scanning,
                        self.system.appdata_moving
                            || self.system.appdata_undoing
                            || self.system.appdata_cleaning,
                    )
                } else {
                    (self.system.scanning, self.system.cleaning)
                }
            }
            AppTab::BrokenFiles => (
                self.broken_files.scanning,
                self.broken_files.moving || self.broken_files.undoing,
            ),
            AppTab::Space | AppTab::Tails => (self.tools.is_busy(), false),
            AppTab::SortTargets => (self.organizer.scanning, self.organizer.moving),
            AppTab::SortSmart => {
                if self.batch_rename_active {
                    (
                        self.batch_rename.scanning,
                        self.batch_rename.applying || self.batch_rename.undo_busy,
                    )
                } else {
                    (
                        self.smart_organizer.scanning,
                        self.smart_organizer.moving
                            || self.smart_organizer.trash_busy
                            || self.smart_organizer.undo_busy,
                    )
                }
            }
        };
        let status_text = if scanning {
            if self.active_tab == AppTab::System && self.system.appdata_active {
                "ИДЁТ СКАНИРОВАНИЕ APPDATA"
            } else if self.active_tab == AppTab::System {
                "ИДЁТ АНАЛИЗ СИСТЕМЫ"
            } else if self.active_tab == AppTab::BrokenFiles {
                "ИДЁТ ПОИСК БИТЫХ ФАЙЛОВ"
            } else if self.active_tab == AppTab::Space {
                "ИДЁТ АНАЛИЗ МЕСТА"
            } else if self.active_tab == AppTab::Tails {
                "ИДЁТ ПОИСК ХВОСТОВ"
            } else if self.active_tab == AppTab::SortTargets {
                "ИДЁТ ПОИСК ПО ВАРИАЦИЯМ"
            } else if self.active_tab == AppTab::SortSmart {
                "ИДЁТ DRY-RUN АНАЛИЗ"
            } else {
                "ИДЁТ СКАНИРОВАНИЕ"
            }
        } else if deleting {
            if self.active_tab == AppTab::Video && self.hardlinking {
                "ИДЁТ ЗАМЕНА ССЫЛКАМИ"
            } else if self.active_tab == AppTab::System && self.system.appdata_active {
                if self.system.appdata_undoing {
                    "ИДЁТ ВОССТАНОВЛЕНИЕ APPDATA"
                } else if self.system.appdata_cleaning {
                    "ИДЁТ ОЧИСТКА КАРАНТИНА"
                } else {
                    "ИДЁТ ПЕРЕНОС В КАРАНТИН"
                }
            } else if self.active_tab == AppTab::System {
                "ИДЁТ ОЧИСТКА СИСТЕМЫ"
            } else if self.active_tab == AppTab::BrokenFiles {
                "ИДЁТ ПЕРЕНОС В КАРАНТИН"
            } else if self.active_tab == AppTab::Tails {
                "ИДЁТ УБОРКА ХВОСТОВ"
            } else if self.active_tab.is_sort() {
                "ИДЁТ ПЕРЕНОС ФАЙЛОВ"
            } else {
                "ИДЁТ УДАЛЕНИЕ"
            }
        } else {
            "ГОТОВ"
        };
        let status_busy = scanning || deleting;
        // В шапке живёт только компактный фиксированный индикатор: длинные
        // подписи вроде «ИДЁТ ПЕРЕНОС В КАРАНТИН» больше не меняют ширину
        // правого кластера и не сдвигают центральные вкладки.
        let status_detail = status_text;
        let status_text = if status_busy {
            "РАБОТА"
        } else {
            "ГОТОВ"
        };
        // Пентаграмма в шапке: один спокойный оборот за 20 секунд.
        let logo_angle = if self.config.animations != AnimationMode::Off {
            (now * std::f64::consts::TAU / 20.0) as f32
        } else {
            0.0
        };
        let active_mode = if self.active_tab.is_duplicates() {
            0
        } else if self.active_tab.is_system() {
            1
        } else {
            2
        };
        let transitions_enabled = self.config.animations == AnimationMode::Full;
        let main_modes: [(&str, AppTab); 3] = [
            ("ПОИСК ДУБЛИКАТОВ ФАЙЛОВ", self.last_dup_tab),
            ("ОЧИСТКА СИСТЕМЫ", self.last_sys_tab),
            ("СОРТИРОВКА", self.last_sort_tab),
        ];
        let header_panel = egui::TopBottomPanel::top("main_top_header")
            .exact_height(74.0)
            .show_separator_line(false)
            .frame(
                Frame::new()
                    .fill(HEADER_BG)
                    .inner_margin(Margin::symmetric(14, 8)),
            )
            .show(ctx, |ui| {
                // Фон шапки — область перетаскивания окна. Кнопки, вкладки и
                // элементы управления регистрируются позже и получают приоритет
                // в hit-testing, поэтому их клики не перехватываются.
                let header_drag = ui.interact(
                    ui.max_rect(),
                    ui.id().with("vd_header_drag_bg"),
                    Sense::click_and_drag(),
                );
                ui.horizontal(|ui| {
                    let (icon_rect, _) = ui.allocate_exact_size(vec2(46.0, 46.0), Sense::hover());
                    paint_pentagram_rotating(
                        ui.painter(),
                        icon_rect.shrink(3.0),
                        ACCENT_BRIGHT,
                        logo_angle,
                    );
                    ui.add_space(6.0);
                    ui.vertical(|ui| {
                        ui.label(
                            RichText::new("VOID_CLEANER")
                                .size(25.0)
                                .color(TEXT)
                                .strong(),
                        );
                        ui.label(
                            RichText::new("ОЧИСТКА, СОРТИРОВКА И КОНТРОЛЬ МЕДИА // SYSTEM")
                                .size(11.5)
                                .color(MUTED),
                        );
                    });
                    ui.add_space(10.0);
                    // Ровно три равные прямоугольные вкладки главных режимов.
                    let remaining = ui.available_width();
                    let settings_probe = header_action_button_width(ui.painter(), "⚙ НАСТРОЙКИ");
                    let about_probe = header_action_button_width(ui.painter(), "О ПРОЕКТЕ");
                    // Справа в одной строке живут 4 оконные кнопки, разделитель,
                    // музыка, «НАСТРОЙКИ», «О ПРОЕКТЕ» и статус-пилюля — резервируем
                    // всю строку целиком, включая явные промежутки между ними.
                    let window_controls_w = 4.0 * HEADER_WINDOW_WIDTH + 3.0 * HEADER_WINDOW_GAP;
                    let divider_group_w = HEADER_DIVIDER_MARGIN * 2.0 + 1.0;
                    let right_reserve = window_controls_w
                        + divider_group_w
                        + HEADER_MUSIC_WIDTH
                        + 6.0
                        + settings_probe
                        + 6.0
                        + about_probe
                        + 8.0
                        + HEADER_STATUS_WIDTH;
                    let center_w = (remaining - right_reserve).max(320.0);
                    let (center_rect, center_response) =
                        ui.allocate_exact_size(vec2(center_w, 46.0), Sense::click_and_drag());
                    let gap = 6.0_f32;
                    let tab_w = ((center_rect.width() - gap * 2.0) / 3.0).clamp(118.0, 230.0);
                    let total_w = tab_w * 3.0 + gap * 2.0;
                    let start_x = center_rect.center().x - total_w / 2.0;
                    let tab_height = 34.0_f32;
                    let tab_top = center_rect.center().y - tab_height / 2.0;
                    let mut tab_rects = Vec::with_capacity(main_modes.len());
                    let mut tab_responses = Vec::with_capacity(main_modes.len());
                    for index in 0..main_modes.len() {
                        let rect = Rect::from_min_size(
                            pos2(start_x + index as f32 * (tab_w + gap), tab_top),
                            vec2(tab_w, tab_height),
                        );
                        tab_rects.push(rect);
                        let response = ui.interact(
                            rect,
                            ui.id().with(("vd_main_mode", index)),
                            Sense::click(),
                        );
                        tab_responses.push((rect, response));
                    }
                    if let (Some(first), Some(last)) = (tab_rects.first(), tab_rects.last()) {
                        self.onboarding_zones.main_tabs_rect =
                            Some(Rect::from_min_max(first.min, last.max));
                    }
                    // Неактивные вкладки получают плавно проявляющийся hover-тон
                    // и рамку; они рисуются под капсулой, чтобы не перекрывать её.
                    let mut hover_amounts = Vec::with_capacity(tab_responses.len());
                    for (index, (rect, response)) in tab_responses.iter().enumerate() {
                        let hovered = active_mode != index && response.hovered();
                        let amount = if transitions_enabled {
                            ui.ctx().animate_bool_with_time(
                                egui::Id::new(("vd_main_tab_hover", index)),
                                hovered,
                                0.14,
                            )
                        } else if hovered {
                            1.0
                        } else {
                            0.0
                        };
                        hover_amounts.push(amount);
                        if amount > 0.001 {
                            ui.painter().rect_filled(
                                *rect,
                                CornerRadius::same(5),
                                Color32::from_rgba_unmultiplied(
                                    40,
                                    8,
                                    12,
                                    (95.0 * amount).round() as u8,
                                ),
                            );
                            ui.painter().rect_stroke(
                                *rect,
                                CornerRadius::same(5),
                                Stroke::new(
                                    1.0_f32,
                                    Color32::from_rgba_unmultiplied(
                                        135,
                                        22,
                                        34,
                                        (110.0 * amount).round() as u8,
                                    ),
                                ),
                                egui::StrokeKind::Inside,
                            );
                        }
                    }
                    // Капсула активной вкладки: единый экспоненциальный аниматор
                    // с непрерывным запросом кадров и мягким motion-glow.
                    smooth_tab_capsule(
                        ui,
                        egui::Id::new("vd_main_tab_capsule"),
                        tab_rects[active_mode],
                        transitions_enabled,
                        TabCapsuleStyle::main(),
                    );
                    for (index, ((label, target), (rect, response))) in
                        main_modes.iter().zip(tab_responses.iter()).enumerate()
                    {
                        let active = active_mode == index;
                        let hovered = response.hovered();
                        let text_color = if active {
                            INSPECTOR_VALUE
                        } else {
                            blend_color(INSPECTOR_LABEL, INSPECTOR_VALUE, hover_amounts[index])
                        };
                        let galley = ui.painter().layout_no_wrap(
                            (*label).to_owned(),
                            FontId::proportional(13.5),
                            text_color,
                        );
                        ui.painter().galley(
                            pos2(
                                rect.center().x - galley.size().x / 2.0,
                                rect.center().y - galley.size().y / 2.0,
                            ),
                            galley,
                            text_color,
                        );
                        if hovered {
                            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                        }
                        if response.clicked() && !active {
                            switch_to = Some(*target);
                        }
                    }
                    let pressed_on_tab = ui
                        .input(|input| input.pointer.press_origin())
                        .is_some_and(|pos| tab_rects.iter().any(|rect| rect.contains(pos)));
                    if !pressed_on_tab {
                        if center_response.drag_started() {
                            ui.ctx().send_viewport_cmd(egui::ViewportCommand::StartDrag);
                        }
                        if center_response.double_clicked() {
                            ui.ctx()
                                .send_viewport_cmd(egui::ViewportCommand::Maximized(!is_maximized));
                        }
                    }
                    ui.allocate_ui_with_layout(
                        vec2(ui.available_width(), 58.0),
                        Layout::right_to_left(Align::Center),
                        |ui| {
                            // Весь правый кластер шапки: статус, «О ПРОЕКТЕ»,
                            // «НАСТРОЙКИ», музыка, разделитель и оконные кнопки.
                            self.onboarding_zones.header_tools_rect = Some(ui.max_rect());
                            // Все элементы имеют высоту 28 px и центрируются по
                            // одной оси; промежутки задаём явно, без скрытых
                            // межвиджетных отступов.
                            ui.spacing_mut().item_spacing = vec2(0.0, 0.0);
                            let close = window_control_button(ui, fx::WindowGlyph::Close, true);
                            if close.on_hover_text("Закрыть").clicked() {
                                window_action = Some(WindowControlAction::Close);
                            }
                            ui.add_space(HEADER_WINDOW_GAP);
                            let toggle = window_control_button(
                                ui,
                                if is_maximized {
                                    fx::WindowGlyph::Restore
                                } else {
                                    fx::WindowGlyph::Maximize
                                },
                                false,
                            );
                            if toggle
                                .on_hover_text(if is_maximized {
                                    "Свернуть в окно"
                                } else {
                                    "Развернуть"
                                })
                                .clicked()
                            {
                                window_action = Some(WindowControlAction::ToggleMaximize);
                            }
                            ui.add_space(HEADER_WINDOW_GAP);
                            let minimize =
                                window_control_button(ui, fx::WindowGlyph::Minimize, false);
                            if minimize.on_hover_text("Свернуть").clicked() {
                                window_action = Some(WindowControlAction::Minimize);
                            }
                            ui.add_space(HEADER_WINDOW_GAP);
                            let tray = window_control_button(ui, fx::WindowGlyph::Tray, false);
                            if tray.on_hover_text("Свернуть в трей").clicked() {
                                window_action = Some(WindowControlAction::Tray);
                            }
                            // Тонкий разделитель 1×18 px с полями 8 px отделяет
                            // оконные контролы от кнопки музыки.
                            ui.add_space(HEADER_DIVIDER_MARGIN);
                            let (divider, _) = ui.allocate_exact_size(
                                vec2(1.0, HEADER_DIVIDER_HEIGHT),
                                Sense::hover(),
                            );
                            ui.painter().rect_filled(
                                divider,
                                CornerRadius::ZERO,
                                HEADER_DIVIDER_COLOR,
                            );
                            ui.add_space(HEADER_DIVIDER_MARGIN);
                            let music_on =
                                self.config.bg_music_enabled && self.config.bg_music_volume > 0;
                            if bg_music_button(ui, music_on)
                                .on_hover_text("Фоновая музыка: ВКЛ / ВЫКЛ")
                                .clicked()
                            {
                                self.config.bg_music_enabled = !self.config.bg_music_enabled;
                                self.commit_bg_music();
                            }
                            ui.add_space(6.0);
                            let update_version =
                                self.updates.available_version().map(str::to_owned);
                            let settings_button = header_action_button_with_update_dot(
                                ui,
                                "⚙ НАСТРОЙКИ",
                                update_version.as_deref(),
                            );
                            let settings_button = if update_version.is_some() {
                                settings_button
                            } else {
                                settings_button
                                    .on_hover_text("Общие настройки хранения, анимаций и кэша")
                            };
                            if settings_button.clicked() {
                                open_general_settings = true;
                            }
                            ui.add_space(6.0);
                            if header_action_button(ui, "О ПРОЕКТЕ")
                                .on_hover_text("Сведения о проекте и ссылки на сообщество")
                                .clicked()
                            {
                                open_about = true;
                            }
                            ui.add_space(8.0);
                            let _ = header_status_pill(
                                ui,
                                status_busy,
                                status_text,
                                status_detail,
                                now,
                            );
                        },
                    );
                });
                if header_drag.drag_started() {
                    ui.ctx().send_viewport_cmd(egui::ViewportCommand::StartDrag);
                } else if header_drag.double_clicked() {
                    ui.ctx()
                        .send_viewport_cmd(egui::ViewportCommand::Maximized(!is_maximized));
                }
            });
        {
            let rect = header_panel.response.rect;
            ctx.layer_painter(LayerId::new(
                Order::Foreground,
                egui::Id::new("vd_header_border"),
            ))
            .with_clip_rect(rect)
            .line_segment(
                [
                    pos2(rect.left(), rect.bottom() - 0.5),
                    pos2(rect.right(), rect.bottom() - 0.5),
                ],
                Stroke::new(1.0_f32, Color32::from_rgb(95, 24, 32)),
            );
        }
        if let Some(kind) = switch_to {
            self.activate_tab(ctx, kind);
        }
        match window_action {
            Some(WindowControlAction::Tray) => self.enter_tray(ctx),
            Some(WindowControlAction::Minimize) => {
                ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(true));
            }
            Some(WindowControlAction::ToggleMaximize) => {
                ctx.send_viewport_cmd(egui::ViewportCommand::Maximized(!is_maximized));
            }
            Some(WindowControlAction::Close) => {
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            }
            None => {}
        }
        if self.config.animations != AnimationMode::Off {
            // Вращение логотипа требует кадров, даже когда фон и списки статичны.
            ctx.request_repaint_after(Duration::from_millis(16));
        }
        if open_general_settings {
            self.set_general_settings_open(ctx, now, true);
            self.cache_usage = config::cache_usage();
        }
        if open_about {
            self.set_about_open(ctx, now, true);
        }
    }

    /// Запускает или сворачивает модалку «О ПРОЕКТЕ» с 0.18-секундной
    /// ease-out_cubic анимацией; при AnimationMode::Off переключает мгновенно.
    fn set_about_open(&mut self, ctx: &egui::Context, now: f64, open: bool) {
        self.about_open = open;
        let target = if open { 1.0 } else { 0.0 };
        if self.config.animations == AnimationMode::Off {
            self.about_visibility = target;
            self.about_animation = None;
        } else {
            self.about_animation = Some((now, self.about_visibility, target));
        }
        ctx.request_repaint();
    }

    fn advance_about_animation(&mut self, now: f64) {
        let Some((started, from, to)) = self.about_animation else {
            return;
        };
        let t = ((now - started) / f64::from(fx::SCANNER_SWEEP_SECONDS)).clamp(0.0, 1.0) as f32;
        self.about_visibility = from + (to - from) * fx::ease_out_cubic(t);
        if t >= 1.0 {
            self.about_visibility = to;
            self.about_animation = None;
        }
    }

    /// Собирает актуальные прямоугольники зон интерфейса для подсветки тура.
    ///
    /// Главные вкладки, полоса подвкладок и правый кластер шапки сняты с
    /// реальных виджетов в этом же кадре. Боковые панели и центр считаются из
    /// точных размеров раскладки: 288 px слева, 344 px справа, шапка 74 px,
    /// нижняя полоса 68 px у разделов с очередью удаления/действиями.
    fn onboarding_zones(&self, ctx: &egui::Context) -> onboarding_gui::OnboardingZones {
        let screen = ctx.screen_rect();
        let header_bottom = (screen.top() + 74.0).min(screen.bottom());
        let bottom_bar = match self.active_tab {
            AppTab::Video | AppTab::Photo | AppTab::Music | AppTab::Documents => 68.0,
            _ => 0.0,
        };
        let center_left = (screen.left() + LEFT_SIDEBAR_WIDTH).min(screen.right());
        let center_right = (screen.right() - RIGHT_INSPECTOR_WIDTH).max(center_left);
        let center_bottom = (screen.bottom() - bottom_bar).max(header_bottom);
        let left_sidebar_rect = Rect::from_min_max(
            pos2(screen.left(), header_bottom),
            pos2(center_left, screen.bottom()),
        );
        let right_inspector_rect = Rect::from_min_max(
            pos2(center_right, header_bottom),
            pos2(screen.right(), screen.bottom()),
        );
        let center_workspace_rect = Rect::from_min_max(
            pos2(center_left, header_bottom),
            pos2(center_right, center_bottom),
        );
        let bottom_action_bar_rect = (bottom_bar > 0.0).then(|| {
            Rect::from_min_max(
                pos2(center_left, center_bottom),
                pos2(center_right, screen.bottom()),
            )
        });
        onboarding_gui::OnboardingZones {
            left_sidebar_rect: Some(left_sidebar_rect),
            center_workspace_rect: Some(center_workspace_rect),
            right_inspector_rect: Some(right_inspector_rect),
            bottom_action_bar_rect,
            ..self.onboarding_zones
        }
    }

    /// Запускает или сворачивает полноэкранную модалку настроек с
    /// 0.18-секундной ease-out анимацией масштаба и прозрачности; при
    /// `AnimationMode::Off` переключает мгновенно.
    fn set_general_settings_open(&mut self, ctx: &egui::Context, now: f64, open: bool) {
        if open {
            // Каждое открытие начинается с основных настроек, а не с
            // ранее просмотренной справки или журнала операций.
            self.settings_tab = onboarding_gui::SettingsTab::General;
            self.settings_audit_active = false;
        }
        self.general_settings_open = open;
        let target = if open { 1.0 } else { 0.0 };
        if self.config.animations == AnimationMode::Off {
            self.settings_visibility = target;
            self.settings_animation = None;
        } else {
            self.settings_animation = Some((now, self.settings_visibility, target));
        }
        ctx.request_repaint();
    }

    fn advance_general_settings_animation(&mut self, now: f64) {
        let Some((started, from, to)) = self.settings_animation else {
            return;
        };
        let t =
            ((now - started) / f64::from(SETTINGS_MODAL_ANIMATION_SECONDS)).clamp(0.0, 1.0) as f32;
        self.settings_visibility = from + (to - from) * fx::ease_out_cubic(t);
        if t >= 1.0 {
            self.settings_visibility = to;
            self.settings_animation = None;
        }
    }

    /// Включён ли фильтр скрытых и read-only файлов на активной вкладке.
    fn active_include_hidden(&self) -> bool {
        match self.active_tab {
            AppTab::Photo => self.photo_tab.config.include_hidden,
            AppTab::Music => self.music_tab.config.include_hidden,
            AppTab::Documents => self.docs_tab.config.include_hidden,
            AppTab::Video
            | AppTab::System
            | AppTab::BrokenFiles
            | AppTab::Space
            | AppTab::Tails
            | AppTab::SortTargets
            | AppTab::SortSmart => self.config.include_hidden,
        }
    }

    /// Переключает фильтр скрытых и read-only файлов на активной вкладке.
    fn set_active_include_hidden(&mut self, enabled: bool) {
        match self.active_tab {
            AppTab::Photo => self.photo_tab.config.include_hidden = enabled,
            AppTab::Music => self.music_tab.config.include_hidden = enabled,
            AppTab::Documents => self.docs_tab.config.include_hidden = enabled,
            AppTab::Video
            | AppTab::System
            | AppTab::BrokenFiles
            | AppTab::Space
            | AppTab::Tails
            | AppTab::SortTargets
            | AppTab::SortSmart => self.config.include_hidden = enabled,
        }
    }

    /// Запускает сканирование сразу либо откладывает его до ответа в
    /// предупреждении о скрытых файлах. Вызывается только из явных
    /// обработчиков кнопок запуска сканирования.
    fn request_scan(
        &mut self,
        ctx: &egui::Context,
        start: impl FnOnce(&mut Self, &egui::Context) + 'static,
    ) {
        if self.pending_hidden_notice_scan.is_some() {
            return;
        }
        if self.active_include_hidden() && !self.config.hidden_files_notice_acknowledged {
            self.pending_hidden_notice_scan = Some(Box::new(start));
        } else {
            start(self, ctx);
        }
    }

    /// Применяет выбор пользователя в предупреждении о скрытых файлах:
    /// фиксирует согласие, при отказе снимает фильтр на активной вкладке и
    /// сразу сохраняет `config.json`.
    fn acknowledge_hidden_files_notice(&mut self, include_hidden: bool) {
        self.set_active_include_hidden(include_hidden);
        self.config.hidden_files_notice_acknowledged = true;
        self.sync_tab_configs();
        self.config_dirty = false;
        self.config_error = None;
        if let Err(error) = config::save(&self.config) {
            self.config_error = Some(error);
        }
    }

    /// Однократное предупреждение о сканировании скрытых и защищённых от
    /// записи файлов. Показывается только при наличии отложенного запуска,
    /// то есть после явного нажатия кнопки сканирования, и никогда — при
    /// старте приложения или переключении вкладок.
    fn show_hidden_files_notice(&mut self, ctx: &egui::Context) {
        if self.pending_hidden_notice_scan.is_none() || !self.startup_splash.is_done() {
            return;
        }
        const TITLE: &str = "ВНИМАНИЕ // СКРЫТЫЕ И ЗАЩИЩЁННЫЕ ФАЙЛЫ";
        const MESSAGE: &str = "При проверке будут также просканированы скрытые файлы и файлы с атрибутом «Только для чтения». Продолжить сканирование с их учётом?";
        let mut decision: Option<bool> = None;
        let modal = egui::Modal::new(egui::Id::new("vd_hidden_files_notice")).frame(
            Frame::new()
                .fill(Color32::from_rgb(9, 10, 13))
                .stroke(Stroke::new(1.2_f32, Color32::from_rgb(184, 29, 36)))
                .corner_radius(CornerRadius::same(8))
                .inner_margin(Margin::symmetric(22, 20)),
        );
        let _ = modal.show(ctx, |ui| {
            // 386 px контента + поля 22×2 ≈ 430 px ширины карточки.
            ui.set_width(386.0);
            ui.horizontal(|ui| {
                let (bar, _) = ui.allocate_exact_size(vec2(4.0, 38.0), Sense::hover());
                ui.painter()
                    .rect_filled(bar, CornerRadius::same(1), ACCENT_BRIGHT);
                ui.add_space(7.0);
                ui.label(
                    RichText::new(TITLE)
                        .size(14.5)
                        .color(Color32::from_rgb(255, 104, 112))
                        .strong(),
                );
            });
            ui.add_space(14.0);
            ui.add(
                egui::Label::new(RichText::new(MESSAGE).size(13.0).color(INSPECTOR_VALUE)).wrap(),
            );
            ui.add_space(16.0);
            draw_hrule(ui);
            ui.add_space(14.0);
            ui.horizontal(|ui| {
                let gap = 10.0_f32;
                let button_width = (ui.available_width() - gap).max(120.0) / 2.0;
                if cut_button_sized(
                    ui,
                    "Не согласен",
                    Some(button_width),
                    CARD_ALT,
                    INSPECTOR_VALUE,
                    false,
                    true,
                )
                .clicked()
                {
                    decision = Some(false);
                }
                ui.add_space(gap);
                if cut_button_sized(
                    ui,
                    "Согласен",
                    Some(button_width),
                    ACCENT,
                    WHITE,
                    true,
                    true,
                )
                .clicked()
                {
                    decision = Some(true);
                }
            });
        });
        match decision {
            Some(include_hidden) => {
                self.acknowledge_hidden_files_notice(include_hidden);
                if let Some(start) = self.pending_hidden_notice_scan.take() {
                    start(self, ctx);
                }
                ctx.request_repaint();
            }
            None => {
                ctx.request_repaint();
            }
        }
    }

    /// Центрированная модалка «О ПРОЕКТЕ»: затемнение фона, масштаб 0.94→1.0,
    /// пульсирующая алая типографика и две shimmer-кнопки GitHub / Telegram.
    /// Пока окно закрыто и анимация завершена, метод не рисует и не просит кадры.
    fn show_about_modal(&mut self, ctx: &egui::Context, now: f64) {
        self.advance_about_animation(now);
        let launch_state = self
            .about_url_launch
            .as_ref()
            .map(|state| state.load(Ordering::Acquire));
        match launch_state {
            Some(URL_LAUNCH_OK) => self.about_url_launch = None,
            Some(URL_LAUNCH_NEEDS_CLIPBOARD) => {
                if let Some((url, opened_at)) = self.about_last_opened_url.as_mut() {
                    ctx.copy_text(url.clone());
                    *opened_at = Instant::now();
                }
                self.about_fallback_copy = true;
                self.about_url_launch = None;
            }
            _ => {}
        }
        let opacity = self.about_visibility.clamp(0.0, 1.0);
        if opacity <= 0.001 {
            if self.about_animation.is_some() {
                ctx.request_repaint();
            }
            return;
        }
        let screen = ctx.screen_rect();
        let scale = 0.94 + 0.06 * opacity;
        let card_size = vec2(ABOUT_CARD_WIDTH, ABOUT_CARD_HEIGHT) * scale;
        let card_rect = Rect::from_center_size(screen.center(), card_size);
        let pointer_in_card = ctx
            .input(|input| input.pointer.interact_pos())
            .is_some_and(|pos| card_rect.contains(pos));
        let mut close_requested = ctx.input(|input| input.key_pressed(egui::Key::Escape));

        let scrim_clicked = egui::Area::new(egui::Id::new("vd_about_scrim"))
            .order(Order::Foreground)
            .fixed_pos(screen.min)
            .show(ctx, |ui| {
                let (rect, response) = ui.allocate_exact_size(screen.size(), Sense::click());
                ui.painter().rect_filled(
                    rect,
                    CornerRadius::ZERO,
                    Color32::from_black_alpha((176.0 * opacity).round() as u8),
                );
                response.clicked()
            })
            .inner;
        if scrim_clicked && !pointer_in_card {
            close_requested = true;
        }

        let mut github_clicked = false;
        let mut telegram_clicked = false;
        let mut copy_link_clicked = false;
        let updates_snapshot = self.updates.clone();
        let mut update_action: Option<UpdateUiAction> = None;
        let last_opened_url = self
            .about_last_opened_url
            .as_ref()
            .and_then(|(url, opened_at)| {
                (opened_at.elapsed().as_secs_f64() < ABOUT_URL_FEEDBACK_SECONDS)
                    .then(|| url.clone())
            });
        let link_copied = self.about_link_copied;
        let link_fallback = self.about_fallback_copy;
        let _ = egui::Area::new(egui::Id::new("vd_about_card"))
            .order(Order::Tooltip)
            .fixed_pos(card_rect.min)
            .show(ctx, |ui| {
                let (rect, _) = ui.allocate_exact_size(card_size, Sense::hover());
                let painter = ui.painter();
                let s = scale;
                let at = |x: f32, y: f32| pos2(rect.left() + x * s, rect.top() + y * s);
                let radius = CornerRadius::same(8);
                painter.rect_filled(
                    rect.expand(9.0 * s),
                    CornerRadius::same(12),
                    Color32::from_black_alpha((72.0 * opacity).round() as u8),
                );
                painter.rect_filled(
                    rect,
                    radius,
                    fx::fade(Color32::from_rgb(9, 10, 13), opacity),
                );
                painter.rect_stroke(
                    rect,
                    radius,
                    Stroke::new(
                        1.2_f32 * s,
                        fx::fade(Color32::from_rgb(166, 27, 40), opacity * 0.95),
                    ),
                    egui::StrokeKind::Inside,
                );

                let pulse = (((now as f32) * std::f32::consts::TAU / 2.8).sin() * 0.5 + 0.5)
                    .clamp(0.0, 1.0);
                let pulse_color = blend_color(
                    Color32::from_rgb(165, 18, 30),
                    Color32::from_rgb(250, 44, 62),
                    pulse,
                );
                let red = fx::fade(pulse_color, opacity);
                // Каждая строка рисуется по общей оси X карточки: никакой
                // перенос или разная длина строки не сдвигает её влево.
                let center_x = rect.center().x;
                painter.text(
                    pos2(center_x, rect.top() + 36.0 * s),
                    Align2::CENTER_CENTER,
                    "VOID_CLEANER // О ПРОЕКТЕ",
                    FontId::proportional(15.0 * s),
                    red,
                );
                // Версия приложения — отдельной строкой под заголовком.
                painter.text(
                    pos2(center_x, rect.top() + 51.0 * s),
                    Align2::CENTER_CENTER,
                    APP_VERSION,
                    FontId::proportional(11.5 * s),
                    fx::fade(Color32::from_rgb(255, 104, 112), opacity),
                );
                painter.text(
                    pos2(center_x, rect.top() + 68.0 * s),
                    Align2::CENTER_CENTER,
                    "Задумка и проектировка: pittbur",
                    FontId::proportional(13.5 * s),
                    red,
                );
                // Тэглайн — чистое центрированное двухстрочное разбиение.
                for (line, y) in [
                    ("«Разработано по брейндед системе", 89.0),
                    ("в обнимку с ИИ-ассистентами.»", 105.0),
                ] {
                    painter.text(
                        pos2(center_x, rect.top() + y * s),
                        Align2::CENTER_CENTER,
                        line,
                        FontId::proportional(12.5 * s),
                        red,
                    );
                }

                let badge_text =
                    "Портативная утилита · Без записи в реестр · Удаление только в Корзину";
                let badge_color = fx::fade(Color32::from_rgb(126, 134, 150), opacity);
                let max_badge_w = (ABOUT_CARD_WIDTH - 2.0 * ABOUT_CARD_PADDING) * s;
                let mut badge_font = FontId::proportional(11.0 * s);
                let mut badge_galley =
                    painter.layout_no_wrap(badge_text.to_owned(), badge_font.clone(), badge_color);
                if badge_galley.size().x > max_badge_w {
                    badge_font.size *= max_badge_w / badge_galley.size().x;
                    badge_galley =
                        painter.layout_no_wrap(badge_text.to_owned(), badge_font, badge_color);
                }
                painter.galley(
                    pos2(
                        center_x - badge_galley.size().x / 2.0,
                        rect.top() + 132.0 * s - badge_galley.size().y / 2.0,
                    ),
                    badge_galley,
                    badge_color,
                );
                painter.line_segment(
                    [
                        at(ABOUT_CARD_PADDING, 152.0),
                        at(ABOUT_CARD_WIDTH - ABOUT_CARD_PADDING, 152.0),
                    ],
                    Stroke::new(
                        1.0_f32,
                        fx::fade(Color32::from_rgb(76, 20, 28), opacity * 0.8),
                    ),
                );

                let close_center = at(ABOUT_CARD_WIDTH - 26.0, 26.0);
                let close_rect = Rect::from_center_size(close_center, vec2(26.0, 26.0) * s);
                let close_response =
                    ui.interact(close_rect, ui.id().with("vd_about_close"), Sense::click());
                if close_response.hovered() {
                    painter.circle_filled(
                        close_center,
                        12.0 * s,
                        fx::fade(Color32::from_rgb(48, 18, 24), opacity),
                    );
                    ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                }
                let cross_color = if close_response.hovered() {
                    fx::fade(Color32::from_rgb(250, 44, 62), opacity)
                } else {
                    fx::fade(Color32::from_rgb(176, 172, 182), opacity)
                };
                let cross = 5.0 * s;
                let cross_stroke = Stroke::new(1.5_f32 * s, cross_color);
                painter.line_segment(
                    [
                        close_center + vec2(-cross, -cross),
                        close_center + vec2(cross, cross),
                    ],
                    cross_stroke,
                );
                painter.line_segment(
                    [
                        close_center + vec2(cross, -cross),
                        close_center + vec2(-cross, cross),
                    ],
                    cross_stroke,
                );
                if close_response.clicked() {
                    close_requested = true;
                }

                let link_gap = 10.0 * s;
                let link_w = ((ABOUT_CARD_WIDTH - 2.0 * ABOUT_CARD_PADDING) * s - link_gap) / 2.0;
                let link_y = rect.top() + 166.0 * s;
                let github_rect = Rect::from_min_size(
                    pos2(rect.left() + ABOUT_CARD_PADDING * s, link_y),
                    vec2(link_w, 38.0 * s),
                );
                let telegram_rect = Rect::from_min_size(
                    pos2(github_rect.right() + link_gap, link_y),
                    vec2(link_w, 38.0 * s),
                );
                let github = paint_about_link(
                    ui,
                    github_rect,
                    ui.id().with("vd_about_github"),
                    "GitHub",
                    AboutLinkIcon::GitHub,
                    now,
                    opacity,
                );
                let telegram = paint_about_link(
                    ui,
                    telegram_rect,
                    ui.id().with("vd_about_telegram"),
                    "Telegram",
                    AboutLinkIcon::Telegram,
                    now,
                    opacity,
                );
                github_clicked = github.clicked();
                telegram_clicked = telegram.clicked();

                if last_opened_url.is_some() {
                    let painter = ui.painter();
                    let feedback_rect = Rect::from_min_size(
                        pos2(rect.left() + ABOUT_CARD_PADDING * s, rect.top() + 214.0 * s),
                        vec2((ABOUT_CARD_WIDTH - 2.0 * ABOUT_CARD_PADDING) * s, 26.0 * s),
                    );
                    painter.rect_filled(
                        feedback_rect,
                        CornerRadius::same(5),
                        fx::fade(Color32::from_rgb(38, 14, 20), opacity),
                    );
                    painter.rect_stroke(
                        feedback_rect,
                        CornerRadius::same(5),
                        Stroke::new(
                            1.0_f32,
                            fx::fade(Color32::from_rgb(104, 24, 34), opacity * 0.9),
                        ),
                        egui::StrokeKind::Inside,
                    );
                    if link_fallback {
                        let message = "Ссылка скопирована — вставьте в браузер";
                        let color = fx::fade(Color32::from_rgb(255, 190, 196), opacity);
                        let galley = painter.layout_no_wrap(
                            message.to_owned(),
                            FontId::proportional(11.5 * s),
                            color,
                        );
                        painter.galley(
                            pos2(
                                feedback_rect.center().x - galley.size().x / 2.0,
                                feedback_rect.center().y - galley.size().y / 2.0,
                            ),
                            galley,
                            color,
                        );
                    } else {
                        let prefix = "Передано в браузер · ";
                        let action_label = if link_copied {
                            "Ссылка скопирована!"
                        } else {
                            "Скопировать ссылку"
                        };
                        let font = FontId::proportional(11.5 * s);
                        let prefix_color = fx::fade(Color32::from_rgb(214, 134, 144), opacity);
                        let prefix_galley =
                            painter.layout_no_wrap(prefix.to_owned(), font.clone(), prefix_color);
                        let action_color = fx::fade(
                            if link_copied {
                                Color32::from_rgb(255, 190, 196)
                            } else {
                                Color32::from_rgb(255, 104, 112)
                            },
                            opacity,
                        );
                        let action_galley =
                            painter.layout_no_wrap(action_label.to_owned(), font, action_color);
                        let gap = 4.0 * s;
                        let total = prefix_galley.size().x + gap + action_galley.size().x;
                        let start_x = feedback_rect.center().x - total / 2.0;
                        let text_y = feedback_rect.center().y - prefix_galley.size().y / 2.0;
                        painter.galley(pos2(start_x, text_y), prefix_galley.clone(), prefix_color);
                        let action_x = start_x + prefix_galley.size().x + gap;
                        let action_rect = Rect::from_min_size(
                            pos2(action_x - 4.0 * s, feedback_rect.top()),
                            vec2(action_galley.size().x + 8.0 * s, feedback_rect.height()),
                        );
                        let action_response = ui.interact(
                            action_rect,
                            ui.id().with("vd_about_copy_link"),
                            Sense::click(),
                        );
                        if action_response.hovered() {
                            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                            painter.rect_filled(
                                action_rect,
                                CornerRadius::same(4),
                                fx::fade(Color32::from_rgb(86, 22, 30), opacity),
                            );
                            painter.line_segment(
                                [
                                    pos2(action_x, text_y + action_galley.size().y),
                                    pos2(
                                        action_x + action_galley.size().x,
                                        text_y + action_galley.size().y,
                                    ),
                                ],
                                Stroke::new(1.0_f32 * s, action_color),
                            );
                        }
                        painter.galley(pos2(action_x, text_y), action_galley, action_color);
                        if action_response.clicked() {
                            copy_link_clicked = true;
                        }
                    }
                }

                let separator_y = rect.top() + 248.0 * s;
                ui.painter().line_segment(
                    [
                        pos2(rect.left() + ABOUT_CARD_PADDING * s, separator_y),
                        pos2(rect.right() - ABOUT_CARD_PADDING * s, separator_y),
                    ],
                    Stroke::new(
                        1.0_f32,
                        fx::fade(Color32::from_rgb(76, 20, 28), opacity * 0.8),
                    ),
                );
                let updater_rect = Rect::from_min_size(
                    pos2(
                        rect.left() + ABOUT_CARD_PADDING * s,
                        rect.top() + ABOUT_UPDATER_TOP * s,
                    ),
                    vec2(
                        (ABOUT_CARD_WIDTH - 2.0 * ABOUT_CARD_PADDING) * s,
                        (ABOUT_CARD_HEIGHT - ABOUT_UPDATER_TOP - 14.0) * s,
                    ),
                );
                ui.scope_builder(
                    egui::UiBuilder::new()
                        .max_rect(updater_rect)
                        .layout(Layout::top_down(Align::Min)),
                    |ui| {
                        ui.set_clip_rect(updater_rect);
                        ui.set_width(updater_rect.width());
                        ui.set_opacity(opacity);
                        ui.spacing_mut().item_spacing = vec2(4.0, 4.0);
                        ui.label(
                            RichText::new("ОБНОВЛЕНИЯ (GITHUB)")
                                .size(13.5)
                                .color(TEXT)
                                .strong(),
                        );
                        ui.label(
                            RichText::new("Pittbur18/VOID_CLEANER  //  GitHub Releases")
                                .size(10.5)
                                .color(MUTED),
                        );
                        ui.add_space(2.0);
                        update_action = show_update_controls(ui, &updates_snapshot);
                    },
                );
            });

        if github_clicked {
            let url = "https://github.com/Pittbur18";
            self.about_url_launch = open_url_in_default_browser(ctx, url);
            self.about_last_opened_url = Some((url.to_owned(), Instant::now()));
            self.about_link_copied = false;
            self.about_fallback_copy = false;
        }
        if telegram_clicked {
            let url = "https://t.me/uselessexe";
            self.about_url_launch = open_url_in_default_browser(ctx, url);
            self.about_last_opened_url = Some((url.to_owned(), Instant::now()));
            self.about_link_copied = false;
            self.about_fallback_copy = false;
        }
        if copy_link_clicked {
            if let Some((url, _)) = &self.about_last_opened_url {
                ctx.copy_text(url.clone());
                self.about_link_copied = true;
            }
        }
        if self.about_url_launch.is_none()
            && self
                .about_last_opened_url
                .as_ref()
                .is_some_and(|(_, at)| at.elapsed().as_secs_f64() >= ABOUT_URL_FEEDBACK_SECONDS)
        {
            self.about_last_opened_url = None;
            self.about_link_copied = false;
            self.about_fallback_copy = false;
        }
        if let Some(action) = update_action {
            self.handle_update_action(action, ctx);
        }
        if close_requested {
            self.set_about_open(ctx, now, false);
        }
        if self.about_visibility > 0.001 {
            ctx.request_repaint_after(Duration::from_millis(16));
        }
    }

    fn activate_tab(&mut self, ctx: &egui::Context, kind: AppTab) {
        if kind == self.active_tab {
            return;
        }
        let previous = self.active_tab;
        self.active_tab = kind;
        self.last_active_tab = Some(kind);
        self.last_navigation_signature = Some(self.active_navigation_signature());
        self.record_tab_switch_time(ctx.input(|input| input.time));
        if kind.is_duplicates() {
            self.last_dup_tab = kind;
            // Каскад карточки «ПОРЯДОК ДЕЙСТВИЙ» стартует заново при входе
            // в раздел и при переключении между его четырьмя подвкладками.
            self.steps_guide_anim_start =
                (self.config.animations == AnimationMode::Full).then(Instant::now);
        } else if kind.is_system() {
            self.last_sys_tab = kind;
        } else {
            self.last_sort_tab = kind;
        }
        if kind == AppTab::BrokenFiles {
            self.broken_files.refresh_undo_available();
        }
        self.start_tab_transition(ctx, previous, kind);
        // Звук рассечения следует настройке sound_tab_slash и не привязан к
        // полной анимации: в BackgroundOnly лезвия нет, а звук остаётся.
        self.play_sound(SoundEvent::TabSlash);
        ctx.request_repaint();
    }

    /// Запускает 0.18-секундный Cyber-Scanner при смене главной вкладки или подвкладки.
    /// Seed смешивает счётчик переходов, ID обеих вкладок и текущее время.
    fn start_tab_transition(&mut self, ctx: &egui::Context, from: AppTab, to: AppTab) {
        self.tab_transition_counter = self.tab_transition_counter.wrapping_add(1);
        self.tab_cut_seed = fx::next_tab_cut_seed(self.tab_transition_counter, from.id(), to.id());
        self.tab_blade_started =
            (self.config.animations == AnimationMode::Full).then(|| ctx.input(|input| input.time));
        if self.tab_blade_started.is_some() {
            ctx.request_repaint();
        }
    }

    /// Второй уровень навигации внутри центральной панели. Слева — подвкладки
    /// выбранного главного режима, справа — «📊 ДИАГРАММЫ» активного раздела.
    /// Для сортировки под полосой остаётся пояснение выбранного способа.
    fn show_workspace_tabs(&mut self, ui: &mut Ui, ctx: &egui::Context) {
        let active_tab = self.active_tab;
        // Прямоугольник CentralPanel: им клипуется луч сканера вкладок.
        self.center_rect = Some(ui.max_rect());
        // Подхватываем смену вкладки, даже если она произошла не через клик
        // (тост, горячая клавиша, программный переход).
        if self.last_active_tab != Some(active_tab) {
            if let Some(previous) = self.last_active_tab {
                self.start_tab_transition(ctx, previous, active_tab);
            }
            self.last_active_tab = Some(active_tab);
        }
        // Тематический ambient-фон рисуется на фоне рабочей области до
        // остальных виджетов: карточки и панели перекрывают его.
        ambient_bg::draw(ui, active_tab.tab_kind(), self.config.animations);
        // Полоса подвкладок имеет собственную непрозрачную заливку поверх
        // водяного знака: прокручиваемый контент не просвечивает сквозь неё.
        // У всех подвкладок, включая «МОНИТОР СИСТЕМЫ», есть собственная левая
        // колонка 288 px, поэтому полоса подвкладок всегда начинается от левого
        // края центральной панели — без дополнительного сдвига.
        let bar_rect = Rect::from_min_max(
            ui.max_rect().left_top(),
            pos2(
                ui.max_rect().right(),
                ui.max_rect().top() + CENTER_SUBTAB_TOP_SPACER + CENTER_SUBTAB_ROW_HEIGHT + 12.0,
            ),
        );
        ui.painter()
            .rect_filled(bar_rect, CornerRadius::ZERO, SUBTAB_BAR_BG);
        // Фиксированный верхний отступ — единственный источник вертикальной
        // позиции полосы подвкладок во всех разделах.
        ui.add_space(CENTER_SUBTAB_TOP_SPACER);
        let switch_to = self.workspace_tabs_content(ui, ctx, active_tab);
        if let Some(tab) = switch_to {
            self.activate_tab(ctx, tab);
        }
    }

    fn workspace_tabs_content(
        &mut self,
        ui: &mut Ui,
        ctx: &egui::Context,
        active_tab: AppTab,
    ) -> Option<AppTab> {
        let mut switch_to: Option<AppTab> = None;
        let mut system_subtab_click: Option<(bool, bool)> = None;
        let mut batch_rename_click: Option<bool> = None;
        let now = ui.input(|input| input.time);
        let animate = self.config.animations == AnimationMode::Full;
        let tabs = workspace_subtabs(active_tab);
        let mut active_subtab_rect: Option<Rect> = None;
        // Справа всегда резервируется слот «ДИАГРАММЫ» (даже когда кнопка
        // скрыта на мониторе): геометрия полосы подвкладок не меняется при
        // переключении режима, и шесть подписей не наезжают на кнопку.
        let charts_width = charts_button_width(ui.painter());
        let charts_reserve = charts_width + 12.0;
        let label_area = (ui.available_width() - charts_reserve).max(80.0);
        // Шесть подвкладок «ОЧИСТКИ СИСТЕМЫ» имеют единые фиксированные
        // кегль и отступы, поэтому ширина кнопок и их позиции не зависят от
        // ширины центральной панели конкретной подвкладки.
        let system_strip = active_tab.is_system();
        let (subtab_font, subtab_pad) = if system_strip {
            (SYSTEM_SUBTAB_FONT_SIZE, SUBTAB_BUTTON_PADDING)
        } else {
            let (font, horizontal_pad) = fit_subtab_metrics(ui.painter(), tabs, label_area);
            (font, Vec2::new(horizontal_pad, SUBTAB_BUTTON_PADDING.y))
        };
        let show_charts = !(active_tab == AppTab::System && self.system.monitor_active);
        // Пустая часть полосы подвкладок (и её неинтерактивные подписи) —
        // область перетаскивания окна. Кнопки подвкладок и «ДИАГРАММЫ»
        // регистрируются позже и получают приоритет в hit-testing.
        let strip_rect = Rect::from_min_size(
            ui.cursor().min,
            vec2(ui.available_width(), CENTER_SUBTAB_ROW_HEIGHT),
        );
        self.onboarding_zones.subtabs_rect = Some(strip_rect);
        let strip_drag = ui.interact(
            strip_rect,
            ui.id().with("vd_subtab_drag_bg"),
            Sense::click_and_drag(),
        );
        // Подписи подвкладок рисуются после капсулы, чтобы она всегда
        // оставалась позади текста и плавно скользила под ним.
        let mut subtab_labels: Vec<(Rect, &'static str, bool, f32)> =
            Vec::with_capacity(tabs.len());
        let strip = ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing = vec2(CENTER_SUBTAB_SPACING, 0.0);
            ui.allocate_ui_with_layout(
                vec2(label_area, CENTER_SUBTAB_ROW_HEIGHT),
                Layout::left_to_right(Align::Center),
                |ui| {
                    ui.set_clip_rect(ui.max_rect());
                    ui.spacing_mut().item_spacing = vec2(CENTER_SUBTAB_SPACING, 0.0);
                    for (label, tab, is_appdata, is_monitor) in tabs {
                        let selected = *tab == active_tab
                            && if active_tab == AppTab::System {
                                self.system.appdata_active == *is_appdata
                                    && self.system.monitor_active == *is_monitor
                            } else if active_tab == AppTab::SortSmart {
                                self.batch_rename_active == *is_appdata
                            } else {
                                true
                            };
                        let (response, hover) =
                            subtab_button(ui, label, selected, subtab_font, subtab_pad, animate);
                        subtab_labels.push((response.rect, label, selected, hover));
                        if selected {
                            active_subtab_rect = Some(response.rect);
                        }
                        if response.clicked() {
                            // Подвкладки «Очистка мусора» / «Призраки AppData» /
                            // «Монитор системы» живут в общей системной полосе.
                            // Клик по ним должен менять режим даже тогда, когда
                            // открыта другая системная подвкладка.
                            if *tab == AppTab::System {
                                system_subtab_click = Some((*is_appdata, *is_monitor));
                            } else if *tab == AppTab::SortSmart {
                                batch_rename_click = Some(*is_appdata);
                            }
                            switch_to = Some(*tab);
                        }
                    }
                },
            );
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if show_charts {
                    self.charts_toggle_for_active(ui, now, animate);
                }
            });
        });
        if strip_drag.drag_started() {
            ctx.send_viewport_cmd(egui::ViewportCommand::StartDrag);
        } else if strip_drag.double_clicked() {
            let is_maximized = ctx.input(|input| input.viewport().maximized.unwrap_or(false));
            ctx.send_viewport_cmd(egui::ViewportCommand::Maximized(!is_maximized));
        }
        if let Some((appdata, monitor)) = system_subtab_click {
            if self.system.appdata_active != appdata || self.system.monitor_active != monitor {
                self.system.appdata_active = appdata;
                self.system.monitor_active = monitor;
                self.last_sys_tab = AppTab::System;
                if active_tab == AppTab::System {
                    self.last_navigation_signature = Some(self.active_navigation_signature());
                    self.record_tab_switch_time(now);
                    self.start_tab_transition(ctx, AppTab::System, AppTab::System);
                    self.play_sound(SoundEvent::TabSlash);
                    ctx.request_repaint();
                }
            }
        }
        if let Some(batch) = batch_rename_click {
            if self.batch_rename_active != batch {
                self.batch_rename_active = batch;
                self.last_sort_tab = AppTab::SortSmart;
                if active_tab == AppTab::SortSmart {
                    self.last_navigation_signature = Some(self.active_navigation_signature());
                    self.record_tab_switch_time(now);
                    self.start_tab_transition(ctx, AppTab::SortSmart, AppTab::SortSmart);
                    self.play_sound(SoundEvent::TabSlash);
                    ctx.request_repaint();
                }
            }
        }
        // Единая скользящая капсула подвкладок: тот же экспоненциальный
        // аниматор, что и у главных вкладок, плюс плавное затухание hover.
        if let Some(target) = active_subtab_rect {
            smooth_tab_capsule(
                ui,
                egui::Id::new("vd_subtab_capsule"),
                target,
                animate,
                TabCapsuleStyle::subtab(),
            );
        }
        for (rect, label, selected, hover) in subtab_labels {
            paint_subtab_label(ui.painter(), rect, label, subtab_font, selected, hover);
        }
        let separator_y = (strip.response.rect.bottom() + 4.0).min(ui.max_rect().bottom());
        ui.painter().line_segment(
            [
                pos2(ui.max_rect().left(), separator_y),
                pos2(ui.max_rect().right(), separator_y),
            ],
            Stroke::new(1.0_f32, ACCENT),
        );
        ui.add_space(6.0);
        let hint = if active_tab == AppTab::SortSmart && self.batch_rename_active {
            Some(
                "Пакетно переименовывает файлы выбранной папки по комбинируемым правилам. Живой предпросмотр «Было → Стало», защита от коллизий и откат через Undo.",
            )
        } else {
            sort_mode_hint(active_tab)
        };
        if let Some(hint) = hint {
            let frame = Frame::new()
                .fill(Color32::from_rgb(0x15, 0x15, 0x1C))
                .corner_radius(CornerRadius::same(2))
                .inner_margin(Margin {
                    left: 14,
                    right: 10,
                    top: 8,
                    bottom: 8,
                })
                .show(ui, |ui| {
                    ui.set_width((ui.available_width() - 2.0).max(80.0));
                    ui.add(
                        egui::Label::new(
                            RichText::new(hint)
                                .size(14.0)
                                .color(Color32::from_rgb(0xD0, 0xD0, 0xDC)),
                        )
                        .wrap(),
                    );
                });
            ui.painter().rect_filled(
                Rect::from_min_size(
                    frame.response.rect.min,
                    vec2(3.0, frame.response.rect.height()),
                ),
                CornerRadius::ZERO,
                ACCENT,
            );
            ui.add_space(10.0);
        }
        switch_to
    }

    /// Кнопка «📊 ДИАГРАММЫ» активной подвкладки в строке второго уровня.
    fn charts_toggle_for_active(&mut self, ui: &mut Ui, now: f64, animate: bool) {
        match self.active_tab {
            AppTab::Video => {
                // Кнопка всегда кликабельна; до проверки она открывает
                // компактную карточку-заглушку вместо пустой панели.
                charts::toggle_button(ui, &mut self.video_charts, now, animate);
            }
            AppTab::Photo | AppTab::Music | AppTab::Documents => {
                let state = match self.active_tab {
                    AppTab::Photo => &mut self.photo_tab,
                    AppTab::Music => &mut self.music_tab,
                    _ => &mut self.docs_tab,
                };
                // Кнопка всегда активна: до сканирования она открывает
                // такую же карточку-заглушку, как и во вкладке «ВИДЕО».
                charts::toggle_button_enabled(ui, &mut state.charts, now, animate, true);
            }
            AppTab::System => {
                if self.system.appdata_active {
                    charts::toggle_button(ui, &mut self.system.appdata_charts, now, animate);
                } else if self.system.monitor_active {
                    // У монитора собственные HUD-датчики и спарклайны; общая
                    // кнопка «ДИАГРАММЫ» на этой подвкладке скрыта.
                } else {
                    charts::toggle_button(ui, &mut self.system.charts, now, animate);
                }
            }
            AppTab::BrokenFiles => {
                // Диаграммы для битых файлов пока не строятся, но кнопка
                // остаётся на том же месте и в той же геометрии, что и в
                // остальных подвкладках «ОЧИСТКИ СИСТЕМЫ».
                let mut unavailable = charts::ChartsState::default();
                charts::toggle_button_enabled(ui, &mut unavailable, now, animate, false);
            }
            AppTab::Space => {
                charts::toggle_button(ui, &mut self.tools.space.charts, now, animate);
            }
            AppTab::Tails => {
                charts::toggle_button(ui, &mut self.tools.tails.charts, now, animate);
            }
            AppTab::SortTargets => {
                charts::toggle_button(ui, &mut self.organizer.charts, now, animate);
            }
            AppTab::SortSmart => {
                if self.batch_rename_active {
                    let mut unavailable = charts::ChartsState::default();
                    charts::toggle_button_enabled(ui, &mut unavailable, now, animate, false);
                } else {
                    charts::toggle_button(ui, &mut self.smart_organizer.charts, now, animate);
                }
            }
        }
    }
    /// Вкладка «ЖУРНАЛ ОПЕРАЦИЙ»: сводка за всё время и прокручиваемая
    /// история операций на всю доступную высоту окна настроек.
    fn show_audit_log_tab(&mut self, ui: &mut Ui, footer_height: f32) {
        let log = &self.audit_log;
        let mut clear_requested = false;
        Frame::new()
            .fill(Color32::from_rgb(0x2A, 0x0B, 0x10))
            .stroke(Stroke::new(1.2_f32, ACCENT_BRIGHT))
            .corner_radius(CornerRadius::same(6))
            .inner_margin(Margin::symmetric(16, 10))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.spacing_mut().item_spacing = vec2(8.0, 4.0);
                ui.horizontal(|ui| {
                    let (bar, _) = ui.allocate_exact_size(vec2(4.0, 26.0), Sense::hover());
                    ui.painter()
                        .rect_filled(bar, CornerRadius::same(2), ACCENT_BRIGHT);
                    ui.add_space(2.0);
                    ui.label(
                        RichText::new(format!(
                            "ВСЕГО ОСВОБОЖДЕНО МЕСТА: {:.2} ГБ",
                            log.total_freed_bytes as f64 / (1024.0 * 1024.0 * 1024.0)
                        ))
                        .size(20.0)
                        .color(WHITE)
                        .strong(),
                    );
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if outline_button(ui, "ОЧИСТИТЬ ИСТОРИЮ").clicked() {
                            clear_requested = true;
                        }
                    });
                });
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new(format!("Очищено файлов: {}", log.total_files_cleaned))
                            .size(12.5)
                            .color(TEXT)
                            .strong(),
                    );
                    ui.label(RichText::new("//").size(12.0).color(ACCENT_BRIGHT).strong());
                    ui.label(
                        RichText::new(format!("Рассортировано файлов: {}", log.total_files_sorted))
                            .size(12.5)
                            .color(TEXT)
                            .strong(),
                    );
                });
            });
        ui.add_space(8.0);

        if log.entries.is_empty() {
            Frame::new()
                .fill(BG)
                .stroke(Stroke::new(1.0_f32, CARD_BORDER))
                .corner_radius(CornerRadius::same(3))
                .inner_margin(Margin::symmetric(14, 12))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.label(
                        RichText::new("История операций пока пуста.")
                            .size(11.5)
                            .color(MUTED),
                    );
                });
        } else {
            let list_height = (ui.available_height() - footer_height - 4.0).max(120.0);
            style_thin_scroll(ui);
            egui::ScrollArea::vertical()
                .id_salt("vd_audit_log_feed")
                .max_height(list_height)
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    for entry in log.entries.iter().rev() {
                        Frame::new()
                            .fill(BG)
                            .stroke(Stroke::new(1.0_f32, CARD_BORDER))
                            .corner_radius(CornerRadius::same(3))
                            .inner_margin(Margin::symmetric(12, 7))
                            .show(ui, |ui| {
                                ui.set_width(ui.available_width());
                                ui.horizontal(|ui| {
                                    ui.label(
                                        RichText::new(&entry.timestamp)
                                            .size(11.0)
                                            .color(MUTED)
                                            .monospace(),
                                    );
                                    ui.label(RichText::new("·").size(11.0).color(ACCENT_BRIGHT));
                                    ui.label(
                                        RichText::new(&entry.section)
                                            .size(11.0)
                                            .color(ACCENT_BRIGHT)
                                            .strong(),
                                    );
                                    ui.label(RichText::new("·").size(11.0).color(ACCENT_BRIGHT));
                                    ui.add(
                                        egui::Label::new(
                                            RichText::new(&entry.action_summary)
                                                .size(11.0)
                                                .color(TEXT),
                                        )
                                        .truncate(),
                                    );
                                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                        ui.label(
                                            RichText::new(format_size(entry.bytes_affected))
                                                .size(11.0)
                                                .color(WHITE)
                                                .strong(),
                                        );
                                        if entry.items_count > 0 {
                                            ui.label(
                                                RichText::new(format!("{} шт.", entry.items_count))
                                                    .size(10.5)
                                                    .color(MUTED),
                                            );
                                        }
                                    });
                                });
                            });
                        ui.add_space(4.0);
                    }
                });
        }
        if clear_requested {
            self.audit_log = crate::audit_log::clear_history();
            self.set_status(
                "История операций аудита очищена. Счётчики за всё время сохранены.",
                false,
            );
        }
    }

    fn show_general_settings(&mut self, ctx: &egui::Context) {
        let now = ctx.input(|input| input.time);
        self.advance_general_settings_animation(now);
        if self.settings_animation.is_some() {
            // Анимация открытия/закрытия сама запрашивает кадры; после её
            // завершения модалка больше не создаёт нагрузку на отрисовку.
            ctx.request_repaint();
        }
        let opacity = self.settings_visibility.clamp(0.0, 1.0);
        if opacity <= 0.001 {
            // Закрытая модалка не рисует и не просит кадры: анимация
            // запрашивает перерисовку только пока реально идёт.
            if self.settings_animation.is_some() {
                ctx.request_repaint();
            }
            return;
        }
        let portable = self.config.portable;
        let animations = self.config.animations;
        let busy = self.scanning
            || self.deleting
            || self.photo_tab.scanning
            || self.photo_tab.deleting
            || self.music_tab.scanning
            || self.music_tab.deleting;
        let usage = config::cache_usage();
        self.cache_usage = usage;
        let mut chosen_portable: Option<bool> = None;
        let mut chosen_animations: Option<AnimationMode> = None;
        let mut clear_cache = false;
        let mut test_sound = false;
        let mut music_volume_committed = false;
        let mut music_enabled_toggled = false;
        let mut settings_tab = self.settings_tab;
        let mut settings_audit_active = self.settings_audit_active;
        let audit_tab_label = if self.audit_log.total_freed_bytes > 0 {
            format!(
                "🧾 ЖУРНАЛ ОПЕРАЦИЙ ({:.2} ГБ)",
                self.audit_log.total_freed_bytes as f64 / GIB_F64
            )
        } else {
            "🧾 ЖУРНАЛ ОПЕРАЦИЙ".to_string()
        };
        let mut restart_onboarding = false;
        // Живое состояние реестра: чекбокс всегда отражает реальность.
        let mut explorer_menu_enabled = config::is_explorer_context_menu_enabled();
        let mut explorer_menu_toggle: Option<bool> = None;
        let updates_snapshot = self.updates.clone();
        let mut update_action: Option<UpdateUiAction> = None;

        let screen = ctx.screen_rect();
        // Полноэкранная панель с отступом 16 px внутри периметральной рамки.
        let panel_rect = screen.shrink(SETTINGS_MODAL_MARGIN);
        let scale = 0.955 + 0.045 * opacity;
        let center = panel_rect.center();
        // Масштабирование вокруг центра панели: TSTransform применяет
        // `pos * scaling + translation`, поэтому компенсируем сдвиг центра.
        let translation = center.to_vec2() * (1.0 - scale);
        let layer_id = LayerId::new(Order::Tooltip, egui::Id::new("vd_general_settings_panel"));
        ctx.set_transform_layer(layer_id, egui::emath::TSTransform::new(translation, scale));

        let pointer_in_panel = ctx
            .input(|input| input.pointer.hover_pos())
            .is_some_and(|pos| panel_rect.contains(pos));
        let mut close =
            self.general_settings_open && ctx.input(|input| input.key_pressed(egui::Key::Escape));

        // Затемняющий фон перехватывает клики, чтобы под модалкой ничего
        // не нажималось; клик вне панели закрывает её.
        let scrim_clicked = egui::Area::new(egui::Id::new("vd_general_settings_scrim"))
            .order(Order::Foreground)
            .fixed_pos(screen.min)
            .show(ctx, |ui| {
                let (rect, response) = ui.allocate_exact_size(screen.size(), Sense::click());
                ui.painter().rect_filled(
                    rect,
                    CornerRadius::ZERO,
                    Color32::from_black_alpha((205.0 * opacity).round() as u8),
                );
                response.clicked()
            })
            .inner;
        if scrim_clicked && !pointer_in_panel && self.general_settings_open {
            close = true;
        }

        let _ = egui::Area::new(egui::Id::new("vd_general_settings_panel"))
            .order(Order::Tooltip)
            .fixed_pos(panel_rect.min)
            .show(ctx, |ui| {
                let (rect, _) = ui.allocate_exact_size(panel_rect.size(), Sense::hover());
                let painter = ui.painter();
                painter.rect_filled(
                    rect.expand(8.0),
                    CornerRadius::same(14),
                    Color32::from_black_alpha((80.0 * opacity).round() as u8),
                );
                painter.rect_filled(rect, CornerRadius::same(8), fx::fade(CARD, opacity));
                painter.rect_stroke(
                    rect,
                    CornerRadius::same(8),
                    Stroke::new(
                        1.2_f32,
                        fx::fade(Color32::from_rgb(105, 30, 38), opacity),
                    ),
                    egui::StrokeKind::Inside,
                );
                let inner_rect = rect.shrink2(vec2(28.0, 20.0));
                ui.scope_builder(
                    egui::UiBuilder::new()
                        .max_rect(inner_rect)
                        .layout(Layout::top_down(Align::Min)),
                    |ui| {
                        ui.set_clip_rect(inner_rect);
                        ui.set_width(inner_rect.width());
                        ui.set_opacity(opacity);
                        if !self.general_settings_open {
                            ui.disable();
                        }
                        ui.spacing_mut().item_spacing = vec2(8.0, 8.0);

                        // Шапка: заголовок, подзаголовок и закрытие.
                        ui.horizontal(|ui| {
                            let (bar, _) =
                                ui.allocate_exact_size(vec2(4.0, 42.0), Sense::hover());
                            ui.painter().rect_filled(
                                bar,
                                CornerRadius::same(2),
                                ACCENT_BRIGHT,
                            );
                            ui.add_space(10.0);
                            ui.vertical(|ui| {
                                ui.spacing_mut().item_spacing = vec2(0.0, 2.0);
                                ui.label(
                                    RichText::new("⚙  ОБЩИЕ НАСТРОЙКИ")
                                        .size(22.0)
                                        .color(WHITE)
                                        .strong(),
                                );
                                ui.label(
                                    RichText::new(
                                        "ХРАНЕНИЕ  //  АНИМАЦИИ  //  ЗВУК  //  ПРОВОДНИК  //  КЭШ  //  ОБНОВЛЕНИЯ",
                                    )
                                    .size(11.5)
                                    .color(MUTED),
                                );
                            });
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                if outline_button(ui, "ЗАКРЫТЬ").clicked() {
                                    close = true;
                                }
                            });
                        });
                        ui.add_space(2.0);
                        ui.horizontal(|ui| {
                            if onboarding_gui::settings_tab_button(
                                ui,
                                !settings_audit_active
                                    && settings_tab == onboarding_gui::SettingsTab::General,
                                "⚙ НАСТРОЙКИ",
                            ) {
                                settings_tab = onboarding_gui::SettingsTab::General;
                                settings_audit_active = false;
                            }
                            ui.add_space(4.0);
                            if onboarding_gui::settings_tab_button(
                                ui,
                                !settings_audit_active
                                    && settings_tab == onboarding_gui::SettingsTab::Help,
                                "📖 СПРАВКА И РУКОВОДСТВО",
                            ) {
                                settings_tab = onboarding_gui::SettingsTab::Help;
                                settings_audit_active = false;
                            }
                            ui.add_space(4.0);
                            if onboarding_gui::settings_tab_button(
                                ui,
                                settings_audit_active,
                                audit_tab_label.as_str(),
                            ) {
                                settings_tab = onboarding_gui::SettingsTab::General;
                                settings_audit_active = true;
                            }
                        });
                        ui.add_space(2.0);
                        draw_hrule(ui);
                        ui.add_space(8.0);

                        // Основные настройки и справка прокручиваются двумя
                        // колонками; журнал операций занимает всю высоту.
                        let footer_height = 38.0;
                        if settings_audit_active {
                            self.show_audit_log_tab(ui, footer_height);
                        } else {
                            let scroll_height =
                                (ui.available_height() - footer_height).max(160.0);
                            egui::ScrollArea::vertical()
                                .id_salt("vd_general_settings_scroll")
                                .auto_shrink([false, false])
                                .max_height(scroll_height)
                                .show(ui, |ui| {
                                // Резерв под полосу прокрутки, чтобы правые
                                // колонки не прижимались к её ползунку.
                                let content_width = (ui.available_width() - 12.0).max(320.0);
                                ui.set_width(content_width);
                                ui.spacing_mut().item_spacing = vec2(8.0, 8.0);
                                if settings_tab == onboarding_gui::SettingsTab::Help {
                                    restart_onboarding = onboarding_gui::show_help(ui);
                                } else {
                                    ui.columns(2, |columns| {
                                        let (left_slice, right_slice) = columns.split_at_mut(1);
                                        let left = &mut left_slice[0];
                                        let right = &mut right_slice[0];

                                        // ---------------- Левая колонка ----------------
                                        settings_section_heading(
                                            left,
                                            "01",
                                            "ПОРТАТИВНЫЙ РЕЖИМ",
                                        );
                                        left.label(
                                            RichText::new(
                                                "Где хранить config.json и кэш сканирования",
                                            )
                                            .size(12.0)
                                            .color(MUTED),
                                        );
                                        left.add_space(4.0);
                                        if general_choice_card(
                                            left,
                                            portable,
                                            "Рядом с .exe",
                                            "config.json и кэш — в папке программы; удобно для переноса на другой ПК",
                                            !busy,
                                        ) {
                                            chosen_portable = Some(true);
                                        }
                                        left.add_space(4.0);
                                        if general_choice_card(
                                            left,
                                            !portable,
                                            "В системной папке %LOCALAPPDATA%",
                                            "config.json и кэш — в %LOCALAPPDATA%\\video_dupes; рекомендуется по умолчанию",
                                            !busy,
                                        ) {
                                            chosen_portable = Some(false);
                                        }
                                        left.add_space(4.0);
                                        left.label(
                                            RichText::new(format!(
                                                "Конфиг: {}",
                                                config::config_path().display()
                                            ))
                                            .size(11.0)
                                            .color(Color32::from_rgb(112, 112, 128)),
                                        );
                                        if busy {
                                            left.label(
                                                RichText::new(
                                                    "Переключение режима доступно после завершения текущей операции.",
                                                )
                                                .size(11.5)
                                                .color(ACCENT_BRIGHT),
                                            );
                                        }

                                        left.add_space(14.0);
                                        settings_section_heading(
                                            left,
                                            "02",
                                            "АНИМАЦИИ ИНТЕРФЕЙСА",
                                        );
                                        left.add_space(4.0);
                                        if general_choice_card(
                                            left,
                                            animations == AnimationMode::Full,
                                            "Полные",
                                            "Переходы, эффекты и лёгкий ambient-фон ожидания",
                                            true,
                                        ) {
                                            chosen_animations = Some(AnimationMode::Full);
                                        }
                                        left.add_space(4.0);
                                        if general_choice_card(
                                            left,
                                            animations == AnimationMode::BackgroundOnly,
                                            "Только фоновые",
                                            "Спокойный фон ожидания; без декоративных переходов",
                                            true,
                                        ) {
                                            chosen_animations =
                                                Some(AnimationMode::BackgroundOnly);
                                        }
                                        left.add_space(4.0);
                                        if general_choice_card(
                                            left,
                                            animations == AnimationMode::Off,
                                            "Отключить",
                                            "Без анимаций; интерфейс обновляется по действиям и прогрессу",
                                            true,
                                        ) {
                                            chosen_animations = Some(AnimationMode::Off);
                                        }
                                        left.add_space(6.0);
                                        Frame::new()
                                            .fill(BG)
                                            .stroke(Stroke::new(1.0_f32, CARD_BORDER))
                                            .corner_radius(CornerRadius::same(3))
                                            .inner_margin(Margin::symmetric(12, 8))
                                            .show(left, |ui| {
                                                let mut changed = false;
                                                let shake_available =
                                                    chosen_animations.unwrap_or(animations)
                                                        == AnimationMode::Full;
                                                ui.add_enabled_ui(shake_available, |ui| {
                                                    if tactical_checkbox(
                                                        ui,
                                                        &mut self.config.screen_shake_enabled,
                                                        "Дрожание экрана при переключении вкладок (микро-импульс разреза)",
                                                    )
                                                    .changed()
                                                    {
                                                        changed = true;
                                                    }
                                                });
                                                if !shake_available {
                                                    ui.label(
                                                        RichText::new(
                                                            "Доступно только в режиме анимаций «Полные».",
                                                        )
                                                        .size(11.0)
                                                        .color(MUTED),
                                                    );
                                                }
                                                if changed {
                                                    self.config_dirty = true;
                                                }
                                            });
                                        left.add_space(6.0);
                                        Frame::new()
                                            .fill(BG)
                                            .stroke(Stroke::new(1.0_f32, CARD_BORDER))
                                            .corner_radius(CornerRadius::same(3))
                                            .inner_margin(Margin::symmetric(12, 8))
                                            .show(left, |ui| {
                                                ui.horizontal_wrapped(|ui| {
                                                    ui.label(
                                                        RichText::new("Подсветка рамки окна:")
                                                            .size(12.5)
                                                            .color(TEXT)
                                                            .strong(),
                                                    );
                                                    ui.add_space(2.0);
                                                    ui.spacing_mut().item_spacing =
                                                        vec2(5.0, 5.0);
                                                    for mode in WindowBorderMode::ALL {
                                                        let active =
                                                            self.config.window_border_mode
                                                                == mode;
                                                        if preset_chip(
                                                            ui,
                                                            mode.label(),
                                                            active,
                                                        )
                                                        .clicked()
                                                            && !active
                                                        {
                                                            self.config.window_border_mode =
                                                                mode;
                                                            self.config_dirty = true;
                                                        }
                                                    }
                                                });
                                                ui.label(
                                                    RichText::new(
                                                        "Толстая тёмно-багровая рамка с затухающим внутрь свечением. «Выкл» — статичная тонкая линия без анимации.",
                                                    )
                                                    .size(11.0)
                                                    .color(Color32::from_rgb(112, 112, 128)),
                                                );
                                            });

                                        left.add_space(14.0);
                                        settings_section_heading(
                                            left,
                                            "03",
                                            "МАСШТАБ ИНТЕРФЕЙСА",
                                        );
                                        left.add_space(4.0);
                                        Frame::new()
                                            .fill(BG)
                                            .stroke(Stroke::new(1.0_f32, CARD_BORDER))
                                            .corner_radius(CornerRadius::same(3))
                                            .inner_margin(Margin::symmetric(12, 8))
                                            .show(left, |ui| {
                                                ui.horizontal_wrapped(|ui| {
                                                    ui.label(
                                                        RichText::new("Масштаб интерфейса:")
                                                            .size(12.5)
                                                            .color(TEXT)
                                                            .strong(),
                                                    );
                                                    ui.add_space(2.0);
                                                    ui.spacing_mut().item_spacing =
                                                        vec2(5.0, 5.0);
                                                    for (value, label) in UI_SCALE_OPTIONS {
                                                        let active =
                                                            self.config.ui_scale_percent
                                                                == value;
                                                        if preset_chip(ui, label, active)
                                                            .clicked()
                                                            && !active
                                                        {
                                                            self.config.ui_scale_percent =
                                                                value;
                                                            self.config_dirty = true;
                                                        }
                                                    }
                                                });
                                                ui.label(
                                                    RichText::new(
                                                        "Авто — умная нормализация системного DPI (125–175%): текст и карточки остаются компактными. Ручной режим задаёт точный масштаб.",
                                                    )
                                                    .size(11.0)
                                                    .color(Color32::from_rgb(112, 112, 128)),
                                                );
                                            });

                                        // ---------------- Правая колонка ----------------
                                        settings_section_heading(
                                            right,
                                            "04",
                                            "ЗВУКОВОЕ СОПРОВОЖДЕНИЕ",
                                        );
                                        right.add_space(4.0);
                                        Frame::new()
                                            .fill(BG)
                                            .stroke(Stroke::new(1.0_f32, CARD_BORDER))
                                            .corner_radius(CornerRadius::same(3))
                                            .inner_margin(Margin::symmetric(12, 8))
                                            .show(right, |ui| {
                                                let mut changed = false;
                                                if tactical_checkbox(
                                                    ui,
                                                    &mut self.config.sound_enabled,
                                                    "Звуковые сигналы событий (завершение сканирования, очистка, сортировка)",
                                                )
                                                .changed()
                                                {
                                                    changed = true;
                                                }
                                                if tactical_checkbox(
                                                    ui,
                                                    &mut self.config.sound_tab_slash,
                                                    "Звук рассечения при переключении вкладок",
                                                )
                                                .changed()
                                                {
                                                    changed = true;
                                                }
                                                ui.add_space(2.0);
                                                let mut percent =
                                                    (self.config.sound_volume * 100.0)
                                                        .round()
                                                        .clamp(0.0, 100.0)
                                                        as u8;
                                                if volume_slider(
                                                    ui,
                                                    "ГРОМКОСТЬ ЗВУКОВЫХ ЭФФЕКТОВ",
                                                    &mut percent,
                                                    "Громкость WAV-буферов, синтезированных в памяти (0–100%)",
                                                ) {
                                                    self.config.sound_volume =
                                                        sound::clamp_volume(
                                                            f32::from(percent) / 100.0,
                                                        );
                                                    sound::set_volume(
                                                        self.config.sound_volume,
                                                    );
                                                    changed = true;
                                                }
                                                ui.horizontal(|ui| {
                                                    // Проверочный сигнал звучит
                                                    // напрямую и не зависит от
                                                    // флагов событий и анимаций.
                                                    if cut_button(
                                                        ui,
                                                        "🔊 ПРОВЕРИТЬ ЗВУК",
                                                        ACCENT,
                                                        WHITE,
                                                        true,
                                                        true,
                                                    )
                                                    .on_hover_text(
                                                        "Короткий проверочный сигнал текущей громкости",
                                                    )
                                                    .clicked()
                                                    {
                                                        test_sound = true;
                                                    }
                                                    ui.label(
                                                        RichText::new(
                                                            "16-бит PCM  //  только в памяти",
                                                        )
                                                        .size(11.0)
                                                        .color(Color32::from_rgb(
                                                            112, 112, 128,
                                                        )),
                                                    );
                                                });
                                                if self.config.animations
                                                    == AnimationMode::Off
                                                {
                                                    ui.label(
                                                        RichText::new(
                                                            "При режиме анимаций «Отключить» сигналы событий беззвучны; проверочный сигнал звучит всегда.",
                                                        )
                                                        .size(11.0)
                                                        .color(ACCENT_BRIGHT),
                                                    );
                                                }
                                                if changed {
                                                    self.config_dirty = true;
                                                }
                                            });

                                        right.add_space(14.0);
                                        settings_section_heading(
                                            right,
                                            "05",
                                            "ФОНОВАЯ МУЗЫКА",
                                        );
                                        right.add_space(4.0);
                                        Frame::new()
                                            .fill(BG)
                                            .stroke(Stroke::new(1.0_f32, CARD_BORDER))
                                            .corner_radius(CornerRadius::same(3))
                                            .inner_margin(Margin::symmetric(12, 8))
                                            .show(right, |ui| {
                                                let mut changed = false;
                                                if tactical_checkbox(
                                                    ui,
                                                    &mut self.config.bg_music_enabled,
                                                    "Фоновая музыка (встроенный WAV-трек, зацикленный)",
                                                )
                                                .changed()
                                                {
                                                    music_enabled_toggled = true;
                                                    changed = true;
                                                }
                                                ui.add_space(2.0);
                                                let mut percent =
                                                    self.config.bg_music_volume.min(100);
                                                if volume_slider(
                                                    ui,
                                                    "ГРОМКОСТЬ ФОНОВОЙ МУЗЫКИ",
                                                    &mut percent,
                                                    "Громкость фоновой музыки (0–100%)",
                                                ) {
                                                    self.config.bg_music_volume =
                                                        percent.min(100);
                                                    // Коммит сразу применяет
                                                    // громкость к открытому
                                                    // waveOut-устройству.
                                                    music_volume_committed = true;
                                                    changed = true;
                                                }
                                                ui.label(
                                                    RichText::new(
                                                        "0% — тишина, 100% — полная громкость. Громкость задаётся устройству waveOut мгновенно, без перезапуска трека; шаг 1%.",
                                                    )
                                                    .size(11.0)
                                                    .color(Color32::from_rgb(112, 112, 128)),
                                                );
                                                if changed {
                                                    self.config_dirty = true;
                                                }
                                            });

                                        right.add_space(14.0);
                                        settings_section_heading(
                                            right,
                                            "06",
                                            "ПРОВОДНИК WINDOWS",
                                        );
                                        right.add_space(4.0);
                                        Frame::new()
                                            .fill(BG)
                                            .stroke(Stroke::new(1.0_f32, CARD_BORDER))
                                            .corner_radius(CornerRadius::same(3))
                                            .inner_margin(Margin::symmetric(12, 8))
                                            .show(right, |ui| {
                                                if tactical_checkbox(
                                                    ui,
                                                    &mut explorer_menu_enabled,
                                                    "Добавить пункт «Проверить в VOID_CLEANER» в меню Проводника (ПКМ по папке)",
                                                )
                                                .changed()
                                                {
                                                    explorer_menu_toggle =
                                                        Some(explorer_menu_enabled);
                                                }
                                                ui.label(
                                                    RichText::new(
                                                        "Пункт добавляется в контекстное меню папки и фона папки. Хранится в реестре текущего пользователя (HKCU) — права администратора не требуются.",
                                                    )
                                                    .size(11.0)
                                                    .color(Color32::from_rgb(112, 112, 128)),
                                                );
                                            });

                                        right.add_space(14.0);
                                        settings_section_heading(
                                            right,
                                            "07",
                                            "УПРАВЛЕНИЕ КЭШЕМ",
                                        );
                                        right.add_space(4.0);
                                        Frame::new()
                                            .fill(BG)
                                            .stroke(Stroke::new(1.0_f32, CARD_BORDER))
                                            .corner_radius(CornerRadius::same(3))
                                            .inner_margin(Margin::symmetric(12, 10))
                                            .show(right, |ui| {
                                                ui.horizontal(|ui| {
                                                    ui.vertical(|ui| {
                                                        ui.label(
                                                            RichText::new(
                                                                "КЭШ СКАНИРОВАНИЯ НА ДИСКЕ",
                                                            )
                                                            .size(12.0)
                                                            .color(TEXT)
                                                            .strong(),
                                                        );
                                                        ui.label(
                                                            RichText::new(format!(
                                                                "Файлов: {}  //  Общий размер: {}",
                                                                usage.files,
                                                                format_size(usage.bytes)
                                                            ))
                                                            .size(14.0)
                                                            .color(if usage.bytes > 0 {
                                                                TEXT
                                                            } else {
                                                                MUTED
                                                            }),
                                                        );
                                                    });
                                                    ui.with_layout(
                                                        Layout::right_to_left(Align::Center),
                                                        |ui| {
                                                            let can_clear =
                                                                usage.files > 0 && !busy;
                                                            if cut_button(
                                                                ui,
                                                                "ОЧИСТИТЬ ВЕСЬ КЭШ",
                                                                ACCENT,
                                                                WHITE,
                                                                true,
                                                                can_clear,
                                                            )
                                                            .clicked()
                                                            {
                                                                clear_cache = true;
                                                            }
                                                        },
                                                    );
                                                });
                                                ui.add_space(4.0);
                                                ui.label(
                                                    RichText::new(format!(
                                                        "Будут удалены оба хранилища: {} и {}",
                                                        config::cache_dir_for(true)
                                                            .map(|path| path
                                                                .display()
                                                                .to_string())
                                                            .unwrap_or_else(|| {
                                                                "рядом с .exe".to_string()
                                                            }),
                                                        config::cache_dir_for(false)
                                                            .map(|path| path
                                                                .display()
                                                                .to_string())
                                                            .unwrap_or_else(|| {
                                                                "%LOCALAPPDATA%".to_string()
                                                            })
                                                    ))
                                                    .size(11.0)
                                                    .color(Color32::from_rgb(112, 112, 128)),
                                                );
                                                if busy {
                                                    ui.label(
                                                        RichText::new(
                                                            "Очистка недоступна во время сканирования или удаления.",
                                                        )
                                                        .size(11.5)
                                                        .color(ACCENT_BRIGHT),
                                                    );
                                                }
                                            });

                                        right.add_space(14.0);
                                        settings_section_heading(
                                            right,
                                            "08",
                                            "ОБНОВЛЕНИЯ (GITHUB)",
                                        );
                                        right.add_space(4.0);
                                        Frame::new()
                                            .fill(BG)
                                            .stroke(Stroke::new(1.0_f32, CARD_BORDER))
                                            .corner_radius(CornerRadius::same(3))
                                            .inner_margin(Margin::symmetric(12, 10))
                                            .show(right, |ui| {
                                                if let Some(action) = show_update_controls(
                                                    ui,
                                                    &updates_snapshot,
                                                ) {
                                                    update_action = Some(action);
                                                }
                                            });
                                    });
                                }
                            });
                        }

                        ui.add_space(4.0);
                        draw_hrule(ui);
                        ui.add_space(6.0);
                        ui.horizontal(|ui| {
                            ui.label(
                                RichText::new("Изменения сохраняются автоматически.")
                                    .size(11.5)
                                    .color(MUTED),
                            );
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                if cut_button(ui, "ЗАКРЫТЬ", ACCENT, WHITE, true, true)
                                    .clicked()
                                {
                                    close = true;
                                }
                            });
                        });
                    },
                );
            });

        self.settings_tab = settings_tab;
        self.settings_audit_active = settings_audit_active;
        if let Some(enabled) = explorer_menu_toggle {
            match config::set_explorer_context_menu_enabled(enabled) {
                Ok(()) => {
                    self.set_status(
                        if enabled {
                            "Пункт «Проверить в VOID_CLEANER» добавлен в контекстное меню Проводника."
                        } else {
                            "Пункт «Проверить в VOID_CLEANER» удалён из контекстного меню Проводника."
                        },
                        false,
                    );
                }
                Err(error) => {
                    self.set_status(
                        format!("Не удалось изменить контекстное меню Проводника: {error}"),
                        true,
                    );
                }
            }
            ctx.request_repaint();
        }
        if let Some(mode) = chosen_animations {
            if self.config.animations != mode {
                self.config.animations = mode;
                self.config_dirty = true;
                if mode != AnimationMode::Full {
                    self.scan_intro_started = None;
                    self.tab_blade_started = None;
                    self.freed_animation = None;
                }
            }
        }
        if test_sound {
            sound::preview(&self.config);
        }
        if music_volume_committed || music_enabled_toggled {
            self.commit_bg_music();
        }
        if let Some(wanted) = chosen_portable {
            if wanted != self.config.portable {
                self.sync_tab_configs();
                match config::switch_portable(wanted, &mut self.config) {
                    Ok(()) => {
                        self.config_dirty = false;
                        self.config_error = None;
                        self.set_status(
                            if wanted {
                                "Портативный режим включён: config.json и кэш хранятся рядом с .exe."
                            } else {
                                "Портативный режим выключен: config.json и кэш хранятся в %LOCALAPPDATA%."
                            },
                            false,
                        );
                    }
                    Err(error) => {
                        self.config_error = Some(error.clone());
                        self.set_status(error, true);
                    }
                }
            }
        }
        if clear_cache {
            match config::clear_all_caches() {
                Ok(()) => {
                    self.cache_usage = config::cache_usage();
                    self.set_status("Весь кэш сканирования очищен.", false);
                }
                Err(error) => {
                    self.cache_usage = config::cache_usage();
                    self.set_status(error, true);
                }
            }
        }
        if restart_onboarding {
            // Подсказки запускаются только вручную и не сохраняют состояние
            // автопоказа: после закрытия в конфиг ничего не записывается.
            self.onboarding.start();
            if self.general_settings_open {
                self.set_general_settings_open(ctx, now, false);
            }
            self.set_status("Интерактивный тур по интерфейсу запущен: шаг 1/7.", false);
        } else if close && self.general_settings_open {
            self.set_general_settings_open(ctx, now, false);
        }
        if let Some(action) = update_action {
            self.handle_update_action(action, ctx);
        }
    }

    /// Ошибки анализа активной вкладки и признак открытого списка.
    fn active_analysis_errors(&self) -> (usize, Vec<String>, bool) {
        match self.active_tab {
            AppTab::Video => match &self.result {
                Some(model) => (
                    model.failed_analysis,
                    model.analysis_errors.clone(),
                    self.video_analysis_errors_open,
                ),
                None => (0, Vec::new(), self.video_analysis_errors_open),
            },
            AppTab::Photo => match &self.photo_tab.result {
                Some(model) => (
                    model.failed_analysis,
                    model.analysis_errors.clone(),
                    self.photo_tab.analysis_errors_open,
                ),
                None => (0, Vec::new(), self.photo_tab.analysis_errors_open),
            },
            AppTab::Music => match &self.music_tab.result {
                Some(model) => (
                    model.failed_analysis,
                    model.analysis_errors.clone(),
                    self.music_tab.analysis_errors_open,
                ),
                None => (0, Vec::new(), self.music_tab.analysis_errors_open),
            },
            AppTab::Documents => match &self.docs_tab.result {
                Some(model) => (
                    model.failed_analysis,
                    model.analysis_errors.clone(),
                    self.docs_tab.analysis_errors_open,
                ),
                None => (0, Vec::new(), self.docs_tab.analysis_errors_open),
            },
            _ => (0, Vec::new(), false),
        }
    }

    fn set_analysis_errors_open(&mut self, open: bool) {
        match self.active_tab {
            AppTab::Video => self.video_analysis_errors_open = open,
            AppTab::Photo => self.photo_tab.analysis_errors_open = open,
            AppTab::Music => self.music_tab.analysis_errors_open = open,
            AppTab::Documents => self.docs_tab.analysis_errors_open = open,
            _ => {}
        }
    }

    /// Убирает из списков ошибок запись об успешно отправленном в Корзину файле.
    fn remove_failed_analysis_path(&mut self, path: &Path) {
        let update = |errors: &mut Vec<String>, failed: &mut usize| {
            let before = errors.len();
            errors.retain(|raw| {
                let matches = match split_analysis_error(raw) {
                    Some((candidate, _)) => same_path(Path::new(candidate.trim()), path),
                    None => raw
                        .to_lowercase()
                        .starts_with(&path.to_string_lossy().to_lowercase()),
                };
                !matches
            });
            let removed = before.saturating_sub(errors.len());
            if removed > 0 {
                *failed = failed.saturating_sub(removed);
            }
        };
        if let Some(model) = self.result.as_mut() {
            update(&mut model.analysis_errors, &mut model.failed_analysis);
        }
        for tab in [&mut self.photo_tab, &mut self.music_tab, &mut self.docs_tab] {
            if let Some(model) = tab.result.as_mut() {
                update(&mut model.analysis_errors, &mut model.failed_analysis);
            }
        }
    }

    /// Общее модальное окно непрочитанных / битых файлов: путь, причина,
    /// «Открыть в проводнике» и «В корзину» через подтверждение и штатный removal.
    fn show_analysis_errors_modal(&mut self, ctx: &egui::Context) {
        let (failed, errors, open) = self.active_analysis_errors();
        if !open && self.analysis_trash_confirm.is_none() {
            return;
        }
        let mut close = false;
        let mut reveal_raw: Option<String> = None;
        let mut trash_raw: Option<String> = None;
        if open {
            let modal = egui::Modal::new(egui::Id::new("vd_analysis_errors_modal")).frame(
                Frame::new()
                    .fill(CARD)
                    .stroke(Stroke::new(1.0_f32, Color32::from_rgb(105, 30, 38)))
                    .corner_radius(CornerRadius::same(4))
                    .inner_margin(Margin::symmetric(20, 16)),
            );
            let response = modal.show(ctx, |ui| {
                ui.set_width(820.0);
                ui.horizontal(|ui| {
                    let (bar, _) = ui.allocate_exact_size(vec2(4.0, 34.0), Sense::hover());
                    ui.painter()
                        .rect_filled(bar, CornerRadius::same(1), ACCENT_BRIGHT);
                    ui.add_space(6.0);
                    ui.vertical(|ui| {
                        ui.label(
                            RichText::new(format!(
                                "⚠ НЕ УДАЛОСЬ ПРОАНАЛИЗИРОВАТЬ ФАЙЛОВ: {}",
                                failed.max(errors.len())
                            ))
                            .size(16.0)
                            .color(INSPECTOR_VALUE)
                            .strong(),
                        );
                        ui.label(
                            RichText::new(
                                "Эти файлы не попали в группы. Можно открыть их расположение или отправить в Корзину Windows.",
                            )
                            .size(12.0)
                            .color(INSPECTOR_LABEL),
                        );
                    });
                });
                ui.add_space(8.0);
                draw_hrule(ui);
                ui.add_space(8.0);
                egui::ScrollArea::vertical()
                    .id_salt("vd_analysis_errors_scroll")
                    .max_height(420.0)
                    .auto_shrink([false, true])
                    .show(ui, |ui| {
                        if errors.is_empty() {
                            ui.label(
                                RichText::new(
                                    "Причины ошибок не сохранены — попробуйте повторить сканирование.",
                                )
                                .size(12.8)
                                .color(INSPECTOR_LABEL),
                            );
                        }
                        for raw in &errors {
                            let (path_text, reason) = match split_analysis_error(raw) {
                                Some((path, reason)) => (path, reason.to_string()),
                                None => (raw.as_str(), String::new()),
                            };
                            Frame::new()
                                .fill(CARD_ALT)
                                .stroke(Stroke::new(1.0_f32, CARD_BORDER))
                                .corner_radius(CornerRadius::same(3))
                                .inner_margin(Margin::symmetric(10, 8))
                                .show(ui, |ui| {
                                    ui.set_min_width(ui.available_width());
                                    ui.add(
                                        egui::Label::new(
                                            RichText::new(path_text)
                                                .size(12.8)
                                                .color(INSPECTOR_VALUE)
                                                .strong(),
                                        )
                                        .wrap(),
                                    );
                                    if !reason.is_empty() {
                                        ui.add(
                                            egui::Label::new(
                                                RichText::new(reason).size(12.0).color(INSPECTOR_LABEL),
                                            )
                                            .wrap(),
                                        );
                                    }
                                    ui.add_space(3.0);
                                    ui.horizontal(|ui| {
                                        if outline_button(ui, "ОТКРЫТЬ В ПРОВОДНИКЕ").clicked() {
                                            reveal_raw = Some(raw.clone());
                                        }
                                        if outline_button(ui, "В КОРЗИНУ").clicked() {
                                            trash_raw = Some(raw.clone());
                                        }
                                    });
                                });
                            ui.add_space(5.0);
                        }
                    });
                ui.add_space(6.0);
                draw_hrule(ui);
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new("Удаление — только в Корзину Windows, после подтверждения.")
                            .size(11.5)
                            .color(INSPECTOR_LABEL),
                    );
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if outline_button(ui, "ЗАКРЫТЬ").clicked() {
                            close = true;
                        }
                    });
                });
            });
            if response.should_close() {
                close = true;
            }
        }
        if let Some(raw) = reveal_raw {
            match resolve_analysis_error_path(&raw) {
                Some(path) => match reveal_in_explorer(&path) {
                    Ok(()) => {}
                    Err(error) => self.set_status(error, true),
                },
                None => self.set_status("Файл не найден на диске.", true),
            }
        }
        if let Some(raw) = trash_raw {
            match resolve_analysis_error_path(&raw) {
                Some(path) => {
                    close = true;
                    self.analysis_trash_confirm = Some(path);
                }
                None => self.set_status("Файл не найден на диске.", true),
            }
        }
        if close {
            self.set_analysis_errors_open(false);
        }
        if let Some(path) = self.analysis_trash_confirm.clone() {
            let mut confirmed = false;
            let mut cancelled = false;
            let modal = egui::Modal::new(egui::Id::new("vd_analysis_trash_confirm")).frame(
                Frame::new()
                    .fill(CARD)
                    .stroke(Stroke::new(1.0_f32, Color32::from_rgb(150, 40, 50)))
                    .corner_radius(CornerRadius::same(4))
                    .inner_margin(Margin::symmetric(20, 16)),
            );
            let response = modal.show(ctx, |ui| {
                ui.set_width(560.0);
                ui.label(
                    RichText::new("ОТПРАВИТЬ ФАЙЛ В КОРЗИНУ?")
                        .size(15.0)
                        .color(INSPECTOR_VALUE)
                        .strong(),
                );
                ui.add_space(5.0);
                ui.add(
                    egui::Label::new(
                        RichText::new(path.display().to_string())
                            .size(12.8)
                            .color(INSPECTOR_VALUE),
                    )
                    .wrap(),
                );
                ui.add_space(4.0);
                ui.label(
                    RichText::new(
                        "Файл будет перемещён в Корзину Windows и останется доступен для восстановления.",
                    )
                    .size(12.0)
                    .color(INSPECTOR_LABEL),
                );
                ui.add_space(10.0);
                ui.horizontal(|ui| {
                    if outline_button(ui, "ОТМЕНА").clicked() {
                        cancelled = true;
                    }
                    if cut_button(ui, "В КОРЗИНУ", ACCENT, WHITE, true, true).clicked() {
                        confirmed = true;
                    }
                });
            });
            if response.should_close() {
                cancelled = true;
            }
            if confirmed {
                self.analysis_trash_confirm = None;
                self.start_trash_failed_file(ctx, path);
            } else if cancelled {
                self.analysis_trash_confirm = None;
            }
        }
    }

    /// Отправляет непрочитанный файл в Корзину в фоновом потоке через штатный
    /// `removal`, с повторной проверкой актуальных метаданных.
    fn start_trash_failed_file(&mut self, ctx: &egui::Context, path: PathBuf) {
        self.set_status(format!("Отправка в Корзину: {}", path.display()), false);
        let tx = self.tx.clone();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let result = (|| -> Result<(), String> {
                let metadata = std::fs::symlink_metadata(&path)
                    .map_err(|error| format!("файл недоступен: {error}"))?;
                if metadata.file_type().is_symlink() {
                    return Err("ссылки не отправляются в Корзину".to_string());
                }
                let modified = metadata
                    .modified()
                    .map_err(|error| format!("время изменения недоступно: {error}"))?;
                let info = FileInfo {
                    path: path.clone(),
                    size: metadata.len(),
                    modified,
                };
                remove_scanned_file_detailed(&info, RemovalMode::Trash, false)
                    .map(|_| ())
                    .map_err(|failure| failure.message)
            })();
            let _ = tx.send(UiMessage::AnalysisTrashFinished { path, result });
            ctx.request_repaint();
        });
    }
}

impl eframe::App for VideoDupesApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.apply_smart_ui_scale(ctx);
        let window_is_maximized = handle_window_edge_resize(ctx);
        sync_native_window_corners(window_is_maximized);
        let tray_enabled = self.background_tray_enabled();
        // Крестик окна и Alt+F4. Без фонового агента закрытие полностью
        // завершает процесс; с включённым агентом окно уходит в трей.
        if ctx.input(|input| input.viewport().close_requested()) {
            if self.exit_for_update {
                // Установщик уже ждёт освобождения .exe: выходим полностью,
                // не сворачивая окно в трей.
                self.exit_completely();
            } else if tray_enabled && !self.in_tray {
                ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
                self.enter_tray(ctx);
            } else {
                self.exit_completely();
            }
        }
        // Трей: запуск с `--minimized`, свёртывание окна, восстановление по ЛКМ.
        if self.start_minimized {
            self.start_minimized = false;
            // Без фонового режима не создаём значок и показываем окно как обычно.
            if tray_enabled {
                self.enter_tray(ctx);
            }
        } else if tray_enabled && !self.in_tray && crate::smart_organizer::main_window_minimized() {
            self.enter_tray(ctx);
        }
        if self.in_tray {
            if crate::smart_organizer::take_tray_restore_request() {
                self.in_tray = false;
                crate::smart_organizer::leave_tray();
                self.apply_bg_music_state();
            }
            // Лёгкий опрос: окно скрыто, но app продолжает получать тики таймера.
            ctx.request_repaint_after(Duration::from_millis(500));
        }
        let now = ctx.input(|input| input.time);
        // Отслеживаем смену главной вкладки и её подвкладок централизованно:
        // так fade срабатывает и при клике, и при программном переходе.
        let navigation = self.active_navigation_signature();
        if self
            .last_navigation_signature
            .is_some_and(|previous| previous != navigation)
        {
            self.record_tab_switch_time(now);
        }
        self.last_navigation_signature = Some(navigation);
        self.update_startup_splash(ctx, now);
        if self.reposition_frames > 0 {
            // На конфигурациях с несколькими мониторами Windows может
            // каскадировать новое окно далеко за пределы основного экрана.
            // Несколько первых кадров явно удерживаем окно в видимой области.
            ctx.send_viewport_cmd(egui::ViewportCommand::OuterPosition(pos2(90.0, 50.0)));
            self.reposition_frames -= 1;
            ctx.request_repaint();
        }
        self.receive_messages(ctx);
        if self.smart_organizer.scanning {
            // Пока строится Dry-Run план, гарантированно запрашиваем кадр:
            // так живой прогресс и завершение видны даже при AnimationMode::Off.
            ctx.request_repaint();
        }
        self.pump_previews(ctx);
        organizer_targets_gui::pump_previews(self, ctx);
        ctx.data_mut(|data| {
            data.insert_temp(
                egui::Id::new(ACTIVE_TAB_SCANNING_ID),
                self.active_tab_scanning(),
            );
        });
        self.handle_dropped_folders(ctx);
        // Тур сам открывает раздел, соответствующий шагу: подсвеченная зона
        // всегда принадлежит видимому сейчас экрану, а не скрытой вкладке.
        if self.onboarding.is_active() {
            let target = match self.onboarding.requested_page() {
                onboarding_gui::TourPage::Duplicates => AppTab::Video,
                onboarding_gui::TourPage::System => AppTab::Tails,
                onboarding_gui::TourPage::Sort => AppTab::SortTargets,
            };
            if target != self.active_tab {
                self.activate_tab(ctx, target);
            }
        }
        self.show_header(ctx);
        match self.active_tab {
            AppTab::Video => {
                self.show_settings(ctx);
                if self.selected_file.is_some() {
                    self.show_inspector(ctx);
                } else {
                    video_gui::show_video_empty_inspector(self, ctx);
                }
                self.show_center(ctx);
                self.show_bottom_bar(ctx);
                self.show_review(ctx);
            }
            AppTab::Photo => media_gui::show_media_workspace(self, ctx, MediaKind::Photo),
            AppTab::Music => media_gui::show_media_workspace(self, ctx, MediaKind::Music),
            AppTab::Documents => media_gui::show_media_workspace(self, ctx, MediaKind::Documents),
            AppTab::System => {
                if self.system.appdata_active {
                    system_gui::show_appdata_workspace(self, ctx);
                } else if self.system.monitor_active {
                    system_gui::show_monitor_workspace(self, ctx);
                } else {
                    system_gui::show_system_workspace(self, ctx);
                }
            }
            AppTab::BrokenFiles => broken_files_gui::show_broken_files_workspace(self, ctx),
            AppTab::Space => tools_gui::show_space_workspace(self, ctx),
            AppTab::Tails => tools_gui::show_tails_workspace(self, ctx),
            AppTab::SortTargets => organizer_targets_gui::show_organizer_workspace(self, ctx),
            AppTab::SortSmart => {
                if self.batch_rename_active {
                    batch_rename_gui::show_batch_rename_workspace(self, ctx);
                } else {
                    smart_organizer_gui::show_smart_workspace(self, ctx);
                }
            }
        }
        // Fade рисуется поверх рабочей области, но до модальных окон, чтобы
        // настройки и «О проекте» оставались полностью читаемыми.
        self.paint_tab_switch_fade(ctx, now);
        self.collect_folder_pick_animation(ctx);
        self.show_analysis_errors_modal(ctx);
        self.show_general_settings(ctx);
        self.show_about_modal(ctx, now);
        self.show_hidden_files_notice(ctx);
        // Подсказки никогда не открываются автоматически при запуске:
        // оверлей показывается только после нажатия кнопки в настройках.
        if self.onboarding.is_active() {
            let zones = self.onboarding_zones(ctx);
            onboarding_gui::show_onboarding(ctx, &mut self.onboarding, &zones);
        }
        self.advance_animations(now);
        self.persist_config();
        self.paint_scan_transition(ctx, now);
        self.paint_tab_transition(ctx, now);
        organizer_targets_gui::paint_cut(ctx, self);
        self.paint_folder_pick_animation(ctx);
        if !self.startup_splash.is_done() {
            self.paint_startup_splash(ctx, now);
        }
        let border_activity = self.any_background_activity();
        paint_window_frame(
            ctx,
            window_is_maximized,
            self.config.window_border_mode,
            border_activity,
        );
        self.show_scan_toast(ctx, now);
        self.paint_drop_overlay(ctx);
        if self.has_active_animation(now) {
            // Активные фазы анимируются на каждом кадре (обычно 60 FPS).
            ctx.request_repaint();
        }
        if self.ambient_active() {
            // Ambient-фон ожидания обновляется 60 раз в секунду.
            ctx.request_repaint_after(Duration::from_millis(16));
        }
        // Лёгкий секундный тик: позволяет заметить сворачивание окна и
        // перевести его в трей даже без пользовательских событий.
        ctx.request_repaint_after(Duration::from_secs(1));
    }

    fn clear_color(&self, _visuals: &egui::Visuals) -> [f32; 4] {
        // Непрозрачная тёмная подложка: рабочий стол не просвечивает сквозь шапку.
        [11.0 / 255.0, 11.0 / 255.0, 13.0 / 255.0, 1.0]
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        bg_music::stop();
        self.sync_tab_configs();
        let _ = config::save(&self.config);
    }
}

/// Общий исполнитель удаления для всех вкладок. В план попадают только
/// снимки `FileInfo` и индексы отмеченных файлов; UI-модели могут быть любыми.
/// Фиксирует завершённое удаление дубликатов в портативном аудите.
/// В корзину или безвозвратно — в обоих случаях место считается
/// освобождённым, как и в отчётах остальных разделов очистки.
fn record_duplicate_deletion(app: &mut VideoDupesApp, section: &str, report: &DeleteReport) {
    let items = report.stats.deleted_files;
    if items == 0 {
        return;
    }
    let bytes = report
        .stats
        .freed_bytes
        .saturating_add(report.stats.trashed_bytes);
    app.audit_log = crate::audit_log::record(
        crate::audit_log::AuditKind::Freed,
        section,
        "Удаление выбранных дубликатов",
        items,
        bytes,
    );
}

fn run_delete_plan(
    plans: Vec<(Vec<FileInfo>, HashSet<usize>)>,
    mode: RemovalMode,
    progress: &Progress,
) -> DeleteReport {
    let mut stats = DeleteStats::default();
    let mut removed = HashSet::new();
    let mut messages = Vec::new();
    'groups: for (group_index, (files, selected)) in plans.iter().enumerate() {
        if selected.is_empty() {
            continue;
        }
        if selected.len() >= files.len() {
            stats.record_skipped_group();
            messages.push(format!(
                "Группа {}: нельзя удалить все копии — минимум одна должна остаться.",
                group_index + 1
            ));
            continue;
        }
        let mut survivors_valid = true;
        for (file_index, info) in files.iter().enumerate() {
            if selected.contains(&file_index) {
                continue;
            }
            if let Err(error) = validate_unchanged(info) {
                survivors_valid = false;
                stats.record_skipped_group();
                messages.push(format!(
                    "Группа {}: оставляемый файл {} — {error}; группа пропущена.",
                    group_index + 1,
                    info.path.display()
                ));
                break;
            }
        }
        if !survivors_valid {
            continue;
        }
        let mut indices: Vec<usize> = selected.iter().copied().collect();
        indices.sort_unstable();
        for file_index in indices {
            let Some(info) = files.get(file_index) else {
                continue;
            };
            match remove_scanned_file_detailed(info, mode, false) {
                Ok(outcome) => {
                    stats.record(outcome);
                    progress.add_file();
                    progress.add_bytes(info.size);
                    removed.insert(info.path.clone());
                }
                Err(failure) => {
                    stats.record_failure();
                    progress.add_file();
                    messages.push(format!("{}: {}", info.path.display(), failure.message));
                    if failure.kind == RemovalFailureKind::RecycleBinBlocked {
                        messages.push(
                            "Удаление остановлено: корзина не принимает файлы. Проверьте остальные сообщения и свободное место."
                                .into(),
                        );
                        break 'groups;
                    }
                }
            }
        }
    }
    DeleteReport {
        removed,
        stats,
        messages,
    }
}

/// Рассчитывает эргономичный effective `pixels_per_point`.
///
/// `ui_scale_percent == 0` — «Авто (умный)»: при системном масштабе до 105%
/// сохраняется нативный коэффициент (100% мониторы остаются предельно
/// чёткими), а выше 105% избыточное увеличение сжимается коэффициентом 0.45:
/// 125% → 111.25%, 150% → 122.5%, 175% → 133.75%. Явное значение задаёт
/// точный процент. Итог всегда ограничен `0.85..=1.65`.
fn smart_ui_pixels_per_point(native_ppp: f32, ui_scale_percent: u16) -> f32 {
    let native = if native_ppp.is_finite() && native_ppp > 0.0 {
        native_ppp
    } else {
        1.0
    };
    let raw = if ui_scale_percent == 0 {
        if native <= 1.05 {
            native
        } else {
            1.0 + (native - 1.0) * 0.45
        }
    } else {
        f32::from(ui_scale_percent) / 100.0
    };
    raw.clamp(MIN_EFFECTIVE_PPP, MAX_EFFECTIVE_PPP)
}

/// `zoom_factor`, который egui умножает на нативный DPI. Отношение
/// `effective / native` превращает системный масштаб в эффективный.
fn smart_ui_zoom_factor(native_ppp: f32, ui_scale_percent: u16) -> f32 {
    let native = if native_ppp.is_finite() && native_ppp > 0.0 {
        native_ppp
    } else {
        1.0
    };
    smart_ui_pixels_per_point(native, ui_scale_percent) / native
}

fn normalize_config(config: &mut AppConfig) {
    config.bg_music_volume = config.bg_music_volume.min(100);
    if !UI_SCALE_OPTIONS
        .iter()
        .any(|(value, _)| *value == config.ui_scale_percent)
    {
        // Неизвестное значение из старого/испорченного config.json — «Авто».
        config.ui_scale_percent = 0;
    }
    normalize_folders(&mut config.folders);
    if !config.min_size_mb.is_finite() || config.min_size_mb < 0.0 {
        config.min_size_mb = 1.0;
    }
    config.similarity_threshold = config.similarity_threshold.clamp(1, 32);
    if !config.duration_tolerance.is_finite() {
        config.duration_tolerance = 1.5;
    }
    config.duration_tolerance = config.duration_tolerance.clamp(0.2, 5.0);
    config
        .extensions
        .retain(|extension| crate::cli::is_supported_video_extension(extension));
    media_gui::normalize_media_config(&mut config.photo, MediaKind::Photo);
    media_gui::normalize_media_config(&mut config.music, MediaKind::Music);
    media_gui::normalize_media_config(&mut config.documents, MediaKind::Documents);
    config.smart_organizer.min_files_threshold = config.smart_organizer.min_files_threshold.max(1);
    config.smart_organizer.cooldown_minutes = config.smart_organizer.cooldown_minutes.min(100_000);
    config.tools.space_threshold_mb = if config.tools.space_threshold_mb.is_finite() {
        config.tools.space_threshold_mb.clamp(0.0, 1_000_000.0)
    } else {
        100.0
    };
}

fn normalize_folders(folders: &mut Vec<PathBuf>) {
    let mut normalized: Vec<PathBuf> = Vec::new();
    for folder in folders.drain(..) {
        let absolute = std::path::absolute(&folder).unwrap_or(folder);
        if !normalized
            .iter()
            .any(|existing| same_path(existing, &absolute))
        {
            normalized.push(absolute);
        }
    }
    normalized.sort_by_key(|path| path_key(path));
    let mut kept: Vec<PathBuf> = Vec::new();
    for folder in normalized {
        let key = path_key(&folder);
        let covered = kept.iter().any(|parent| {
            let parent_key = path_key(parent);
            key == parent_key
                || key
                    .strip_prefix(&parent_key)
                    .is_some_and(|tail| tail.starts_with('\\'))
        });
        if !covered {
            kept.push(folder);
        }
    }
    *folders = kept;
}

/// Добавляет папки-источники к уже выбранным: выбранные целиком диски
/// снимаются, а пользовательские папки сохраняются и дополняются новыми
/// без дублей. Используется и диалогом выбора, и drag-and-drop.
fn append_source_folders(target: &mut Vec<PathBuf>, incoming: &[PathBuf]) {
    target.retain(|folder| !config::is_drive_root(folder));
    for folder in incoming {
        if !target.iter().any(|existing| same_path(existing, folder)) {
            target.push(folder.clone());
        }
    }
    normalize_folders(target);
}

fn path_key(path: &Path) -> String {
    let absolute = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    let mut key = absolute.to_string_lossy().replace('/', "\\").to_lowercase();
    while key.len() > 2 && key.ends_with('\\') {
        key.pop();
    }
    key
}

fn same_path(left: &Path, right: &Path) -> bool {
    path_key(left) == path_key(right)
}

fn path_inside_folder(path: &Path, folder: &Path) -> bool {
    let file_key = path_key(path);
    let folder_key = path_key(folder);
    file_key == folder_key
        || file_key
            .strip_prefix(&folder_key)
            .is_some_and(|tail| tail.starts_with('\\'))
}

fn drive_label(path: &Path) -> String {
    path.display().to_string()
}

fn file_name(path: &Path) -> String {
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.display().to_string())
}

/// Бейдж физической жёсткой ссылки. Читает только sidecar-кэш, заполненный
/// фоновым сканированием, поэтому не выполняет файловый I/O при отрисовке.
pub(super) fn hardlink_badge(ui: &mut Ui, path: &Path) {
    if cached_hard_link_flag(path) {
        ui.label(
            RichText::new("[ЖЁСТКАЯ ССЫЛКА]")
                .size(12.0)
                .color(ACCENT_BRIGHT),
        )
        .on_hover_text(
            "Несколько имён указывают на одни данные. Место освободится только после удаления всех ссылок.",
        );
    }
}

fn format_size(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = KIB * 1024.0;
    const GIB: f64 = MIB * 1024.0;
    let value = bytes as f64;
    if value >= GIB {
        format!("{:.2} ГБ", value / GIB)
    } else if value >= MIB {
        format!("{:.1} МБ", value / MIB)
    } else if value >= KIB {
        format!("{:.1} КБ", value / KIB)
    } else {
        format!("{bytes} Б")
    }
}

fn format_duration(seconds: f64) -> String {
    let total = seconds.max(0.0).round() as u64;
    let hours = total / 3600;
    let minutes = (total % 3600) / 60;
    let secs = total % 60;
    if hours > 0 {
        format!("{hours}:{minutes:02}:{secs:02}")
    } else {
        format!("{minutes}:{secs:02}")
    }
}

fn format_bitrate(bits_per_second: u64) -> String {
    if bits_per_second >= 1_000_000 {
        format!("{:.2} Мбит/с", bits_per_second as f64 / 1_000_000.0)
    } else if bits_per_second >= 1_000 {
        format!("{:.0} кбит/с", bits_per_second as f64 / 1_000.0)
    } else if bits_per_second > 0 {
        format!("{bits_per_second} бит/с")
    } else {
        "—".to_string()
    }
}

fn format_timestamp(time: std::time::SystemTime) -> String {
    let local: chrono::DateTime<chrono::Local> = time.into();
    local.format("%Y-%m-%d %H:%M:%S").to_string()
}

/// Наличие сохранённого снимка для вкладок ФОТО/МУЗЫКА.
fn tab_cache_present(config: &TabConfig) -> bool {
    if config.mode != SearchMode::Exact || config.folders.len() != 1 {
        return false;
    }
    let mut extensions = config.extensions.clone();
    extensions.sort();
    extensions.dedup();
    session::state_path_for_with_hidden(
        &config.folders[0],
        min_size_bytes(config.min_size_kb / 1024.0),
        &extensions,
        &config.exclusions,
        config.mode.as_cache_key(),
        config.include_hidden,
    )
    .is_some_and(|path| path.exists())
}

fn send_scan_notification(body: String, toast: bool) {
    std::thread::spawn(move || {
        if toast {
            let _ = notify_rust::Notification::new()
                .appname("VOID_CLEANER")
                .summary("VOID_CLEANER — сканирование завершено")
                .body(&body)
                .timeout(notify_rust::Timeout::Milliseconds(10_000))
                .show();
        }
    });
}

fn open_in_player(path: &Path) -> Result<(), String> {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        let wide: Vec<u16> = path
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let verb: Vec<u16> = "open".encode_utf16().chain(std::iter::once(0)).collect();
        let result = unsafe {
            windows_sys::Win32::UI::Shell::ShellExecuteW(
                std::ptr::null_mut(),
                verb.as_ptr(),
                wide.as_ptr(),
                std::ptr::null(),
                std::ptr::null(),
                1,
            )
        };
        if (result as isize) > 32 {
            Ok(())
        } else {
            Err(format!("не удалось открыть файл (код {})", result as isize))
        }
    }
    #[cfg(not(windows))]
    {
        std::process::Command::new("xdg-open")
            .arg(path)
            .spawn()
            .map(|_| ())
            .map_err(|error| format!("не удалось открыть файл: {error}"))
    }
}

/// Снимает расширенный префикс `\\?\` / `\\?\UNC\`, чтобы Win32 Shell API
/// получил обычный путь вида `D:\...` или `\\server\share\...`.
fn strip_verbatim_prefix(path: &Path) -> PathBuf {
    let text = path.to_string_lossy();
    if let Some(rest) = text.strip_prefix(r"\\?\UNC\") {
        PathBuf::from(format!(r"\\{rest}"))
    } else if let Some(rest) = text.strip_prefix(r"\\?\") {
        PathBuf::from(rest)
    } else {
        path.to_path_buf()
    }
}

/// Ближайший существующий каталог вверх по пути.
fn nearest_existing_directory(path: &Path) -> Option<PathBuf> {
    let mut candidate = path.to_path_buf();
    loop {
        if candidate.is_dir() {
            return Some(candidate);
        }
        match candidate.parent() {
            Some(parent) if parent != candidate.as_path() => candidate = parent.to_path_buf(),
            _ => return None,
        }
    }
}

/// Открывает Проводник с выделением файла или папки.
///
/// Использует нативный `SHOpenFolderAndSelectItems`: PIDL цели открывает её
/// родительский каталог и подсвечивает сам элемент. Это работает и из процесса
/// с повышенными правами и не зависит от разбора строки `/select,` оболочкой.
fn reveal_in_explorer(path: &Path) -> Result<(), String> {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        use std::os::windows::process::CommandExt;
        use windows_sys::Win32::System::Com::{
            COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE, CoInitializeEx, CoUninitialize,
        };

        #[repr(C)]
        struct ItemIdList {
            _private: [u8; 0],
        }

        // windows-sys в проекте собран без фичи `Win32_UI_Shell_Common`, поэтому
        // три функции Shell32 объявлены напрямую (сигнатуры как в windows-sys).
        #[link(name = "shell32")]
        unsafe extern "system" {
            fn ILCreateFromPathW(pszpath: *const u16) -> *const ItemIdList;
            fn ILFree(pidl: *const ItemIdList);
            fn SHOpenFolderAndSelectItems(
                pidl_folder: *const ItemIdList,
                cidl: u32,
                apidl: *const *const ItemIdList,
                dw_flags: u32,
            ) -> i32;
        }

        let clean = strip_verbatim_prefix(path);
        let clean_text = clean.to_string_lossy().into_owned();

        // Файл мог исчезнуть между сканированием и нажатием кнопки: открываем
        // ближайший существующий родительский каталог, а не «Документы».
        if std::fs::symlink_metadata(&clean).is_err() {
            let Some(folder) = nearest_existing_directory(&clean) else {
                return Err(format!(
                    "не удалось открыть проводник: путь не существует: {clean_text}"
                ));
            };
            return std::process::Command::new("explorer.exe")
                .arg(&folder)
                .spawn()
                .map(|_| ())
                .map_err(|error| format!("не удалось открыть проводник: {error}"));
        }

        let wide: Vec<u16> = clean
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        // SAFETY: `wide` — нуль-терминированная строка и живёт до конца блока;
        // COM инициализируется в STA (0x2) без OLE1 (0x4), а CoUninitialize
        // вызывается только при успешной инициализации (HRESULT >= 0).
        let opened = unsafe {
            let init = CoInitializeEx(
                std::ptr::null(),
                (COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) as u32,
            );
            let pidl = ILCreateFromPathW(wide.as_ptr());
            let result = if pidl.is_null() {
                false
            } else {
                let result = SHOpenFolderAndSelectItems(pidl, 0, std::ptr::null(), 0);
                ILFree(pidl);
                result >= 0
            };
            if init >= 0 {
                CoUninitialize();
            }
            result
        };
        if opened {
            return Ok(());
        }

        // Запасной путь: `/select,` с очищенным путём и явными кавычками.
        std::process::Command::new("explorer.exe")
            .raw_arg(format!("/select,\"{clean_text}\""))
            .spawn()
            .map(|_| ())
            .map_err(|error| format!("не удалось открыть проводник: {error}"))
    }
    #[cfg(not(windows))]
    {
        open_in_player(path.parent().unwrap_or(path))
    }
}

/// Запуск внешнего URL силами оболочки рабочего стола через COM.
///
/// `VOID_CLEANER.exe` может работать с правами администратора. Прямой
/// `ShellExecute` из такого процесса порождает браузер с High Integrity,
/// и уже запущенный обычный браузер конфликтует с ним. Здесь URL передаётся
/// объекту `IShellDispatch2` окна рабочего стола (`explorer.exe`):
/// `IShellWindows::FindWindowSW(SWC_DESKTOP)` →
/// `IShellBrowser::QueryActiveShellView` → `IShellView::GetItemObject` →
/// `IShellFolderViewDual::get_Application`. Вызов `ShellExecute` исполняется
/// в процессе оболочки с Medium Integrity, поэтому ссылка открывается так же,
/// как при клике по ней на рабочем столе.
#[cfg(target_os = "windows")]
mod win_shell_dispatch {
    #![allow(non_snake_case)]

    use std::ffi::c_void;
    use std::mem::zeroed;
    use std::ptr::{null, null_mut};

    type Hresult = i32;

    const S_OK: Hresult = 0;
    const S_FALSE: Hresult = 1;
    const RPC_E_CHANGED_MODE: Hresult = 0x8001_0106_u32 as Hresult;
    const COINIT_APARTMENTTHREADED: u32 = 0x2;
    const CLSCTX_ALL: u32 = 0x17;
    const SWC_DESKTOP: i32 = 8;
    const SWFO_NEEDDISPATCH: i32 = 1;
    const SVGIO_BACKGROUND: u32 = 0;
    const LOCALE_USER_DEFAULT: u32 = 0x0400;
    const DISPATCH_METHOD: u16 = 0x1;
    const VT_EMPTY: u16 = 0;
    const VT_BSTR: u16 = 8;
    const TOKEN_QUERY: u32 = 0x0008;
    const TOKEN_ELEVATION_CLASS: i32 = 20;

    #[repr(C)]
    struct Guid {
        data1: u32,
        data2: u16,
        data3: u16,
        data4: [u8; 8],
    }

    const CLSID_SHELL_WINDOWS: Guid = Guid {
        data1: 0x9BA0_5972,
        data2: 0xF6A8,
        data3: 0x11CF,
        data4: [0xA4, 0x42, 0x00, 0xA0, 0xC9, 0x0A, 0x8F, 0x39],
    };

    const IID_ISHELL_WINDOWS: Guid = Guid {
        data1: 0x85CB_6900,
        data2: 0x4D95,
        data3: 0x11CF,
        data4: [0x96, 0x0C, 0x00, 0x80, 0xC7, 0xF4, 0xEE, 0x85],
    };

    const IID_ISHELL_BROWSER: Guid = Guid {
        data1: 0x0002_14E2,
        data2: 0,
        data3: 0,
        data4: [0xC0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x46],
    };

    const IID_ISHELL_FOLDER_VIEW_DUAL: Guid = Guid {
        data1: 0xE7A1_AF80,
        data2: 0x4D96,
        data3: 0x11CF,
        data4: [0x96, 0x0C, 0x00, 0x80, 0xC7, 0xF4, 0xEE, 0x85],
    };

    const IID_IDISPATCH: Guid = Guid {
        data1: 0x0002_0400,
        data2: 0,
        data3: 0,
        data4: [0xC0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x46],
    };

    const IID_NULL: Guid = Guid {
        data1: 0,
        data2: 0,
        data3: 0,
        data4: [0; 8],
    };

    #[repr(C)]
    struct Variant {
        vt: u16,
        reserved1: u16,
        reserved2: u16,
        reserved3: u16,
        data: [usize; 2],
    }

    #[repr(C)]
    struct Dispparams {
        rgvarg: *mut Variant,
        rgdispid_named_args: *mut i32,
        c_args: u32,
        c_named_args: u32,
    }

    #[link(name = "ole32")]
    unsafe extern "system" {
        fn CoInitializeEx(reserved: *const c_void, coinit: u32) -> Hresult;
        fn CoUninitialize();
        fn CoCreateInstance(
            clsid: *const Guid,
            outer: *mut c_void,
            clsctx: u32,
            riid: *const Guid,
            object: *mut *mut c_void,
        ) -> Hresult;
    }

    #[link(name = "oleaut32")]
    unsafe extern "system" {
        fn SysAllocStringLen(text: *const u16, length: u32) -> *mut u16;
        fn SysFreeString(bstr: *mut u16);
    }

    #[link(name = "advapi32")]
    unsafe extern "system" {
        fn OpenProcessToken(process: isize, desired_access: u32, token: *mut isize) -> i32;
        fn GetTokenInformation(
            token: isize,
            info_class: i32,
            info: *mut c_void,
            info_len: u32,
            returned_len: *mut u32,
        ) -> i32;
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetCurrentProcess() -> isize;
        fn CloseHandle(object: isize) -> i32;
    }

    /// Возвращает указатель на метод COM-интерфейса по индексу в vtable.
    macro_rules! com_method {
        ($this:expr, $slot:expr, $($arg:ty),+ $(,)?) => {{
            let vtable = *($this as *const *const *const c_void);
            let address = *vtable.add($slot);
            std::mem::transmute::<*const c_void, unsafe extern "system" fn($($arg),+) -> Hresult>(
                address,
            )
        }};
    }

    /// Владеющий указатель COM-интерфейса: вызывает `Release` при выходе.
    struct ComPtr(*mut c_void);

    impl Drop for ComPtr {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe {
                    let release = com_method!(self.0, 2, *mut c_void);
                    let _ = release(self.0);
                }
            }
        }
    }

    /// Открывает URL через COM-объект рабочего стола.
    /// Возвращает `false` при любом сбое, чтобы вызывающий код мог
    /// скопировать ссылку вместо запуска браузера с правами администратора.
    pub(super) fn try_shell_execute(url: &str) -> bool {
        let initialized = unsafe { CoInitializeEx(null(), COINIT_APARTMENTTHREADED) };
        if initialized != S_OK && initialized != S_FALSE && initialized != RPC_E_CHANGED_MODE {
            return false;
        }
        let opened = dispatch_to_desktop(url);
        if initialized == S_OK || initialized == S_FALSE {
            unsafe { CoUninitialize() };
        }
        opened
    }

    fn dispatch_to_desktop(url: &str) -> bool {
        let outcome = (|| -> Option<()> {
            unsafe {
                let mut shell_windows: *mut c_void = null_mut();
                if CoCreateInstance(
                    &CLSID_SHELL_WINDOWS,
                    null_mut(),
                    CLSCTX_ALL,
                    &IID_ISHELL_WINDOWS,
                    &mut shell_windows,
                ) != S_OK
                    || shell_windows.is_null()
                {
                    return None;
                }
                let shell_windows = ComPtr(shell_windows);

                let mut location: Variant = zeroed();
                location.vt = VT_EMPTY;
                let mut root: Variant = zeroed();
                root.vt = VT_EMPTY;
                let mut hwnd: i32 = 0;
                let mut view_dispatch: *mut c_void = null_mut();
                let find_window = com_method!(
                    shell_windows.0,
                    12,
                    *mut c_void,
                    *mut Variant,
                    *mut Variant,
                    i32,
                    *mut i32,
                    i32,
                    *mut *mut c_void
                );
                if find_window(
                    shell_windows.0,
                    &mut location,
                    &mut root,
                    SWC_DESKTOP,
                    &mut hwnd,
                    SWFO_NEEDDISPATCH,
                    &mut view_dispatch,
                ) != S_OK
                    || view_dispatch.is_null()
                {
                    return None;
                }
                let view_dispatch = ComPtr(view_dispatch);

                let mut browser: *mut c_void = null_mut();
                let query_interface = com_method!(
                    view_dispatch.0,
                    0,
                    *mut c_void,
                    *const Guid,
                    *mut *mut c_void
                );
                if query_interface(view_dispatch.0, &IID_ISHELL_BROWSER, &mut browser) != S_OK
                    || browser.is_null()
                {
                    return None;
                }
                let browser = ComPtr(browser);

                let mut view: *mut c_void = null_mut();
                let query_active_view = com_method!(browser.0, 15, *mut c_void, *mut *mut c_void);
                if query_active_view(browser.0, &mut view) != S_OK || view.is_null() {
                    return None;
                }
                let view = ComPtr(view);

                let mut background: *mut c_void = null_mut();
                let get_item_object =
                    com_method!(view.0, 15, *mut c_void, u32, *const Guid, *mut *mut c_void);
                if get_item_object(view.0, SVGIO_BACKGROUND, &IID_IDISPATCH, &mut background)
                    != S_OK
                    || background.is_null()
                {
                    return None;
                }
                let background = ComPtr(background);

                let mut folder_view: *mut c_void = null_mut();
                let query_folder_view =
                    com_method!(background.0, 0, *mut c_void, *const Guid, *mut *mut c_void);
                if query_folder_view(background.0, &IID_ISHELL_FOLDER_VIEW_DUAL, &mut folder_view)
                    != S_OK
                    || folder_view.is_null()
                {
                    return None;
                }
                let folder_view = ComPtr(folder_view);

                let mut application: *mut c_void = null_mut();
                let get_application = com_method!(folder_view.0, 10, *mut c_void, *mut *mut c_void);
                if get_application(folder_view.0, &mut application) != S_OK || application.is_null()
                {
                    return None;
                }
                let application = ComPtr(application);

                let method_name: Vec<u16> = "ShellExecute"
                    .encode_utf16()
                    .chain(std::iter::once(0))
                    .collect();
                let names: [*const u16; 1] = [method_name.as_ptr()];
                let mut disp_id: i32 = 0;
                let get_ids = com_method!(
                    application.0,
                    5,
                    *mut c_void,
                    *const Guid,
                    *const *const u16,
                    u32,
                    u32,
                    *mut i32
                );
                if get_ids(
                    application.0,
                    &IID_NULL,
                    names.as_ptr(),
                    1,
                    LOCALE_USER_DEFAULT,
                    &mut disp_id,
                ) != S_OK
                {
                    return None;
                }

                let units: Vec<u16> = url.encode_utf16().collect();
                let bstr = SysAllocStringLen(units.as_ptr(), units.len() as u32);
                if bstr.is_null() {
                    return None;
                }
                let mut argument: Variant = zeroed();
                argument.vt = VT_BSTR;
                argument.data[0] = bstr as usize;
                let mut params = Dispparams {
                    rgvarg: &mut argument,
                    rgdispid_named_args: null_mut(),
                    c_args: 1,
                    c_named_args: 0,
                };
                let invoke = com_method!(
                    application.0,
                    6,
                    *mut c_void,
                    i32,
                    *const Guid,
                    u32,
                    u16,
                    *mut Dispparams,
                    *mut Variant,
                    *mut c_void,
                    *mut u32
                );
                let invoked = invoke(
                    application.0,
                    disp_id,
                    &IID_NULL,
                    LOCALE_USER_DEFAULT,
                    DISPATCH_METHOD,
                    &mut params,
                    null_mut(),
                    null_mut(),
                    null_mut(),
                );
                SysFreeString(bstr);
                if invoked != S_OK {
                    return None;
                }
                Some(())
            }
        })();
        outcome.is_some()
    }

    /// Проверяет, запущен ли процесс с повышенными привилегиями.
    /// При невозможности запросить токен считает процесс повышенным, чтобы
    /// не запустить браузер с правами администратора.
    pub(super) fn is_elevated() -> bool {
        unsafe {
            let mut token: isize = 0;
            if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
                return true;
            }
            let mut elevated: u32 = 0;
            let mut returned: u32 = 0;
            let queried = GetTokenInformation(
                token,
                TOKEN_ELEVATION_CLASS,
                (&mut elevated as *mut u32).cast::<c_void>(),
                std::mem::size_of::<u32>() as u32,
                &mut returned,
            );
            let _ = CloseHandle(token);
            queried == 0 || elevated != 0
        }
    }
}

/// Открывает внешний HTTP(S)-адрес в браузере по умолчанию.
///
/// На Windows ссылка передаётся COM-объекту оболочки рабочего стола
/// (`explorer.exe`): URL исполняется внутри уже запущенного процесса оболочки
/// с Medium Integrity, поэтому браузер не наследует административные права
/// `VOID_CLEANER.exe`. Если COM не сработал при повышенных привилегиях,
/// браузер с правами администратора не запускается: вызывающий код копирует
/// ссылку в буфер обмена. Возвращает флаг состояния фоновой попытки.
fn open_url_in_default_browser(ctx: &egui::Context, url: &str) -> Option<Arc<AtomicU8>> {
    if !(url.starts_with("https://") || url.starts_with("http://"))
        || url.contains('\'')
        || url.contains('"')
        || url.chars().any(char::is_control)
    {
        return None;
    }
    #[cfg(target_os = "windows")]
    {
        let state = Arc::new(AtomicU8::new(0));
        let worker_state = Arc::clone(&state);
        let ctx = ctx.clone();
        let url = url.to_owned();
        std::thread::spawn(move || {
            let outcome = if win_shell_dispatch::try_shell_execute(&url) {
                URL_LAUNCH_OK
            } else if win_shell_dispatch::is_elevated() {
                URL_LAUNCH_NEEDS_CLIPBOARD
            } else {
                ctx.open_url(egui::OpenUrl::new_tab(url));
                URL_LAUNCH_OK
            };
            worker_state.store(outcome, Ordering::Release);
            ctx.request_repaint();
        });
        Some(state)
    }
    #[cfg(not(target_os = "windows"))]
    {
        ctx.open_url(egui::OpenUrl::new_tab(url));
        None
    }
}

/// Стилизованное чёрно-красное контекстное меню файла.
/// Возвращает `true`, если пользователь попросил переключить отметку.
fn file_context_menu(ui: &mut Ui, path: &Path, marked: bool, can_toggle: bool) -> bool {
    ui.style_mut().spacing.button_padding = vec2(10.0, 6.0);
    ui.style_mut().spacing.item_spacing = vec2(8.0, 3.0);
    ui.set_min_width(304.0);
    let mut toggle = false;
    let item = |text: &str| RichText::new(text).size(14.0).color(TEXT);
    if ui.add(egui::Button::new(item("▶ Открыть файл"))).clicked() {
        if let Err(error) = open_in_player(path) {
            eprintln!("{error}");
        }
        ui.close_menu();
    }
    if ui
        .add(egui::Button::new(item(
            "📂 Показать в папке (подсветить файл)",
        )))
        .clicked()
    {
        if let Err(error) = reveal_in_explorer(path) {
            eprintln!("{error}");
        }
        ui.close_menu();
    }
    ui.separator();
    if ui
        .add(egui::Button::new(item("📋 Копировать полный путь")))
        .clicked()
    {
        ui.ctx().copy_text(path.display().to_string());
        ui.close_menu();
    }
    if ui
        .add(egui::Button::new(item("📝 Копировать имя файла")))
        .clicked()
    {
        ui.ctx().copy_text(file_name(path));
        ui.close_menu();
    }
    ui.separator();
    let toggle_label = RichText::new("✓ Отметить / Снять отметку")
        .size(14.0)
        .color(if can_toggle { ACCENT_BRIGHT } else { MUTED });
    let toggle_button = ui
        .add_enabled(can_toggle, egui::Button::new(toggle_label))
        .on_hover_text(if can_toggle {
            if marked {
                "Снять отметку"
            } else {
                "Отметить файл"
            }
        } else {
            "Последнюю оставшуюся копию удалить нельзя"
        });
    if toggle_button.clicked() {
        toggle = true;
        ui.close_menu();
    }
    toggle
}

fn draw_hrule(ui: &mut Ui) {
    let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), 1.0), Sense::hover());
    ui.painter()
        .rect_filled(rect, CornerRadius::ZERO, CARD_BORDER);
}

/// Запрошена ли отмена задачи флагом из состояния вкладки.
fn cancel_flag_set(flag: &Option<Arc<AtomicBool>>) -> bool {
    flag.as_ref()
        .is_some_and(|flag| flag.load(Ordering::Relaxed))
}

fn settings_section_heading(ui: &mut Ui, index: &str, title: &str) {
    ui.horizontal(|ui| {
        ui.label(
            RichText::new(index)
                .size(12.0)
                .color(ACCENT_BRIGHT)
                .strong(),
        );
        ui.label(RichText::new(title).size(13.5).color(TEXT).strong());
    });
}

fn general_choice_card(
    ui: &mut Ui,
    selected: bool,
    title: &str,
    note: &str,
    enabled: bool,
) -> bool {
    let width = ui.available_width();
    let sense = if enabled {
        Sense::click()
    } else {
        Sense::hover()
    };
    let (rect, response) = ui.allocate_exact_size(vec2(width, 50.0), sense);
    let hovered = enabled && response.hovered();
    let fill = if selected {
        Color32::from_rgb(27, 14, 18)
    } else if hovered {
        Color32::from_rgb(23, 22, 29)
    } else {
        Color32::from_rgb(16, 16, 21)
    };
    let border = if selected {
        Color32::from_rgb(184, 42, 52)
    } else if hovered {
        Color32::from_rgb(128, 54, 64)
    } else {
        Color32::from_rgb(41, 41, 51)
    };
    let radius = CornerRadius::same(4);
    let painter = ui.painter();
    let accent = if enabled {
        ACCENT_BRIGHT
    } else {
        Color32::from_rgb(96, 39, 46)
    };
    painter.rect_filled(rect, radius, fill);
    painter.rect_stroke(
        rect,
        radius,
        Stroke::new(1.0_f32, border),
        egui::StrokeKind::Inside,
    );
    let radio_center = pos2(rect.left() + 18.0, rect.center().y);
    painter.circle_stroke(
        radio_center,
        6.0,
        Stroke::new(
            1.2_f32,
            if selected {
                accent
            } else {
                Color32::from_rgb(92, 92, 106)
            },
        ),
    );
    if selected {
        painter.circle_filled(radio_center, 3.2, accent);
        let bar = Rect::from_min_max(
            pos2(rect.left() + 1.0, rect.top() + 7.0),
            pos2(rect.left() + 3.0, rect.bottom() - 7.0),
        );
        painter.rect_filled(bar, CornerRadius::same(1), accent);
    }
    painter.text(
        pos2(rect.left() + 36.0, rect.top() + 16.0),
        Align2::LEFT_CENTER,
        title,
        FontId::proportional(14.0),
        if !enabled {
            MUTED
        } else if selected {
            WHITE
        } else {
            TEXT
        },
    );
    painter.text(
        pos2(rect.left() + 36.0, rect.top() + 34.0),
        Align2::LEFT_CENTER,
        note,
        FontId::proportional(12.0),
        if !enabled {
            Color32::from_rgb(104, 104, 116)
        } else if selected {
            Color32::from_rgb(193, 164, 170)
        } else {
            MUTED
        },
    );
    if hovered {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    enabled && response.clicked()
}

fn blend_color(from: Color32, to: Color32, amount: f32) -> Color32 {
    let amount = amount.clamp(0.0, 1.0);
    let mix = |a: u8, b: u8| (a as f32 + (b as f32 - a as f32) * amount).round() as u8;
    Color32::from_rgb(
        mix(from.r(), to.r()),
        mix(from.g(), to.g()),
        mix(from.b(), to.b()),
    )
}

/// Линейная интерполяция скаляра для скользящих подчёркиваний вкладок.
fn lerp(from: f32, to: f32, amount: f32) -> f32 {
    from + (to - from) * amount.clamp(0.0, 1.0)
}

/// Иконка-маркер секции в заголовке карточки конфигурации.
#[derive(Clone, Copy, PartialEq, Eq)]
enum CardIcon {
    Sources,
    Exclusions,
    Filters,
}

/// Декоративный вертикальный блик: цвет сверху с альфой → прозрачный низ.
/// Используется как «стеклянный» градиент на карточках, плитках и кнопках.
fn top_sheen_shape(rect: Rect, inset_x: f32, color: Color32, stop: f32) -> Shape {
    let top = rect.top() + 1.0;
    let left = rect.left() + inset_x;
    let right = (rect.right() - inset_x).max(left + 1.0);
    let bottom = top + ((rect.height() - 2.0) * stop).max(2.0);
    let mut mesh = egui::epaint::Mesh::default();
    mesh.colored_vertex(pos2(left, top), color);
    mesh.colored_vertex(pos2(right, top), color);
    mesh.colored_vertex(pos2(left, bottom), fx::fade(color, 0.0));
    mesh.colored_vertex(pos2(right, bottom), fx::fade(color, 0.0));
    mesh.add_triangle(0, 2, 1);
    mesh.add_triangle(1, 2, 3);
    Shape::mesh(mesh)
}

/// Векторные мини-иконки секций: накопитель, перечёркнутый щит, ползунки.
fn paint_card_icon(painter: &egui::Painter, rect: Rect, icon: Option<CardIcon>) {
    let center = rect.center();
    let steel = Color32::from_rgb(190, 198, 214);
    let slate = Color32::from_rgb(128, 132, 150);
    match icon {
        Some(CardIcon::Sources) => {
            let body = Rect::from_min_max(
                pos2(rect.left() + 0.5, rect.top() + 2.2),
                pos2(rect.right() - 0.5, rect.top() + 9.6),
            );
            painter.rect_filled(body, CornerRadius::same(2), fx::fade(steel, 0.14));
            painter.rect_stroke(
                body,
                CornerRadius::same(2),
                Stroke::new(1.0_f32, steel),
                egui::StrokeKind::Inside,
            );
            painter.circle_filled(
                pos2(rect.right() - 3.4, rect.top() + 6.0),
                1.0,
                ACCENT_BRIGHT,
            );
            painter.line_segment(
                [
                    pos2(rect.left() + 2.0, rect.bottom() - 1.4),
                    pos2(rect.right() - 2.0, rect.bottom() - 1.4),
                ],
                Stroke::new(1.3_f32, steel),
            );
        }
        Some(CardIcon::Exclusions) => {
            paint_shield_icon(painter, rect, Color32::from_rgb(190, 98, 108));
        }
        Some(CardIcon::Filters) => {
            for (index, knob) in [0.30_f32, 0.68, 0.44].into_iter().enumerate() {
                let y = rect.top() + 2.6 + index as f32 * 4.3;
                painter.line_segment(
                    [pos2(rect.left() + 0.5, y), pos2(rect.right() - 0.5, y)],
                    Stroke::new(1.0_f32, fx::fade(slate, 0.85)),
                );
                painter.circle_filled(pos2(rect.left() + rect.width() * knob, y), 1.7, steel);
            }
        }
        None => {
            painter.add(Shape::convex_polygon(
                vec![
                    center + vec2(0.0, -3.4),
                    center + vec2(3.0, 0.0),
                    center + vec2(0.0, 3.4),
                    center + vec2(-3.0, 0.0),
                ],
                fx::blood(0.85),
                Stroke::NONE,
            ));
        }
    }
}

/// Общая геометрия скроллбаров: узкая тёмная полоса в собственном канале.
/// `foreground_color = false` заставляет egui брать цвет ползунка из
/// `widgets.*.bg_fill`, а не из почти белого `fg_stroke`.
fn configure_scroll_style(style: &mut egui::Style) {
    let scroll = &mut style.spacing.scroll;
    scroll.floating = true;
    scroll.foreground_color = false;
    scroll.bar_width = 6.0;
    scroll.floating_width = 6.0;
    scroll.bar_inner_margin = 4.0;
    scroll.bar_outer_margin = 2.0;
    scroll.handle_min_length = 30.0;
    scroll.dormant_background_opacity = 1.0;
    scroll.active_background_opacity = 1.0;
    scroll.interact_background_opacity = 1.0;
    scroll.dormant_handle_opacity = 0.55;
    scroll.active_handle_opacity = 0.85;
    scroll.interact_handle_opacity = 1.0;
}

/// Узкий тёмный скроллбар: обсидиановый трек и тёмно-багровый ползунок,
/// без белых вспышек при перетаскивании.
fn style_thin_scroll(ui: &mut Ui) {
    let style = ui.style_mut();
    configure_scroll_style(style);
    let track = Color32::from_rgb(13, 15, 20); // #0D0F14
    let handle = Color32::from_rgb(74, 18, 26); // #4A121A
    let hovered = Color32::from_rgb(142, 24, 36); // #8E1824
    let active = Color32::from_rgb(200, 30, 46); // #C81E2E
    style.visuals.extreme_bg_color = track;
    style.visuals.widgets.inactive.bg_fill = handle;
    style.visuals.widgets.inactive.weak_bg_fill = handle;
    style.visuals.widgets.hovered.bg_fill = hovered;
    style.visuals.widgets.hovered.weak_bg_fill = hovered;
    style.visuals.widgets.active.bg_fill = active;
    style.visuals.widgets.active.weak_bg_fill = active;
}

/// Возвращает контенту scroll-области штатные цвета виджетов: ползунок
/// скроллбара использует внешний Ui, а поля ввода внутри — уже этот.
fn restore_content_visuals(ui: &mut Ui) {
    let style = ui.style_mut();
    style.visuals.extreme_bg_color = Color32::from_rgb(8, 8, 10);
    style.visuals.widgets.inactive.bg_fill = CARD_ALT;
    style.visuals.widgets.inactive.weak_bg_fill = CARD_ALT;
    style.visuals.widgets.hovered.bg_fill = Color32::from_rgb(60, 24, 29);
    style.visuals.widgets.hovered.weak_bg_fill = Color32::from_rgb(50, 24, 28);
    style.visuals.widgets.active.bg_fill = ACCENT;
    style.visuals.widgets.active.weak_bg_fill = ACCENT;
}

/// Каркас левой панели: закреплённая шапка, прокручиваемое тело с тонким
/// скроллбаром и жёстко закреплённый снизу футер (кнопка сканирования).
fn settings_shell(
    ui: &mut Ui,
    _title: &str,
    subtitle: &str,
    scroll_id: &str,
    add_body: impl FnOnce(&mut Ui),
    add_footer: impl FnOnce(&mut Ui),
) {
    ui.spacing_mut().item_spacing = vec2(0.0, 0.0);
    ui.horizontal(|ui| {
        let (bar, _) = ui.allocate_exact_size(vec2(3.0, 34.0), Sense::hover());
        ui.painter()
            .rect_filled(bar, CornerRadius::same(1), ACCENT_BRIGHT);
        ui.add_space(7.0);
        // Справа всегда зарезервировано ровно 26 px под красную шестерёнку,
        // поэтому подпись никогда не залезает под неё и не переносится.
        let text_w = (ui.available_width() - 30.0).max(80.0);
        let subtitle = subtitle.replace("  //  ", " // ");
        ui.allocate_ui_with_layout(vec2(text_w, 34.0), Layout::top_down(Align::LEFT), |ui| {
            ui.set_width(text_w);
            ui.set_max_width(text_w);
            ui.spacing_mut().item_spacing = vec2(0.0, 1.0);
            ui.add(
                egui::Label::new(
                    RichText::new("КОНФИГУРАЦИЯ")
                        .size(14.5)
                        .color(WHITE)
                        .strong(),
                )
                .truncate(),
            );
            ui.add(
                egui::Label::new(RichText::new(subtitle).size(9.5).color(MUTED))
                    .wrap_mode(egui::TextWrapMode::Truncate)
                    .truncate(),
            );
        });
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            let (ornament, _) = ui.allocate_exact_size(vec2(26.0, 26.0), Sense::hover());
            ui.painter().text(
                ornament.center(),
                Align2::CENTER_CENTER,
                "⚙",
                FontId::proportional(15.0),
                fx::blood(0.90),
            );
        });
    });
    ui.add_space(8.0);
    let (rule, _) = ui.allocate_exact_size(vec2(ui.available_width(), 1.0), Sense::hover());
    let rule_painter = ui.painter();
    rule_painter.rect_filled(rule, CornerRadius::ZERO, Color32::from_rgb(33, 33, 41));
    let accent_rule = Rect::from_min_size(rule.min, vec2(rule.width() * 0.42, 1.0));
    rule_painter.rect_filled(accent_rule, CornerRadius::ZERO, fx::blood(0.9));
    ui.add_space(8.0);

    // Раскладка снизу вверх: сначала футер у нижней кромки, затем скролл
    // на всю оставшуюся высоту. Кнопка не может перекрыть или обрезать поля.
    let remaining = ui.available_size();
    ui.allocate_ui_with_layout(remaining, Layout::bottom_up(Align::LEFT), |ui| {
        add_footer(ui);
        ui.add_space(8.0);
        let scroll_size = ui.available_size();
        ui.allocate_ui_with_layout(scroll_size, Layout::top_down(Align::LEFT), |ui| {
            style_thin_scroll(ui);
            egui::ScrollArea::vertical()
                .id_salt(scroll_id)
                .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::VisibleWhenNeeded)
                .auto_shrink([false, false])
                .max_height(ui.available_height())
                .show(ui, |ui| {
                    restore_content_visuals(ui);
                    // Резерв под полосу прокрутки: карточки и текст не заходят
                    // под ползунок и не пересекают его канал.
                    ui.set_width((ui.available_width() - 10.0).max(120.0));
                    ui.spacing_mut().item_spacing = vec2(0.0, 10.0);
                    add_body(ui);
                    ui.add_space(2.0);
                });
        });
    });
}

/// Вспомогательная кнопка «Добавить папку» / «Исключить папку»: компактная,
/// с векторным плюсом и стальным (или бордовым) hover-акцентом.
fn soft_add_button(ui: &mut Ui, label: &str, burgundy: bool) -> egui::Response {
    let (rect, response) = ui.allocate_exact_size(vec2(ui.available_width(), 28.0), Sense::click());
    let hovered = response.hovered();
    let radius = CornerRadius::same(4);
    let (fill, border, text_color, icon_color) = if burgundy {
        if hovered {
            (
                Color32::from_rgb(42, 18, 25),
                Color32::from_rgb(164, 64, 76),
                Color32::from_rgb(250, 222, 226),
                Color32::from_rgb(232, 112, 124),
            )
        } else {
            (
                Color32::from_rgb(19, 17, 22),
                Color32::from_rgb(54, 38, 46),
                Color32::from_rgb(186, 150, 158),
                Color32::from_rgb(168, 100, 112),
            )
        }
    } else if hovered {
        (
            Color32::from_rgb(27, 33, 43),
            Color32::from_rgb(108, 132, 160),
            WHITE,
            Color32::from_rgb(196, 216, 238),
        )
    } else {
        (
            Color32::from_rgb(19, 21, 27),
            Color32::from_rgb(50, 58, 72),
            Color32::from_rgb(184, 196, 212),
            Color32::from_rgb(156, 176, 200),
        )
    };
    let painter = ui.painter();
    painter.rect_filled(rect, radius, fill);
    painter.rect_stroke(
        rect,
        radius,
        Stroke::new(1.0_f32, border),
        egui::StrokeKind::Inside,
    );
    let galley = painter.layout_no_wrap(label.to_owned(), FontId::proportional(12.0), text_color);
    let total = galley.size().x + 14.0;
    let start_x = rect.center().x - total * 0.5;
    let center_y = rect.center().y;
    let plus = pos2(start_x + 4.0, center_y);
    painter.line_segment(
        [plus + vec2(-4.0, 0.0), plus + vec2(4.0, 0.0)],
        Stroke::new(1.4_f32, icon_color),
    );
    painter.line_segment(
        [plus + vec2(0.0, -4.0), plus + vec2(0.0, 4.0)],
        Stroke::new(1.4_f32, icon_color),
    );
    painter.galley(
        pos2(start_x + 14.0, center_y - galley.size().y * 0.5),
        galley,
        text_color,
    );
    if hovered {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    response.on_hover_cursor(egui::CursorIcon::PointingHand)
}

/// Компактный чип-пресет: скруглённый переключатель с hover-подсветкой.
fn preset_chip(ui: &mut Ui, label: &str, active: bool) -> egui::Response {
    let font = FontId::proportional(11.5);
    let galley = ui.painter().layout_no_wrap(
        label.to_owned(),
        font.clone(),
        if active { WHITE } else { TEXT },
    );
    let width = galley.size().x + 21.0;
    let (rect, response) = ui.allocate_exact_size(vec2(width, 23.0), Sense::click());
    let hovered = response.hovered();
    let radius = CornerRadius::same(3);
    let painter = ui.painter();
    let (fill, border, text_color, marker) = if active {
        (
            Color32::from_rgb(58, 18, 24),
            ACCENT_BRIGHT,
            WHITE,
            ACCENT_BRIGHT,
        )
    } else if hovered {
        (
            Color32::from_rgb(37, 24, 30),
            Color32::from_rgb(168, 66, 78),
            WHITE,
            ACCENT,
        )
    } else {
        (
            Color32::from_rgb(21, 21, 27),
            Color32::from_rgb(47, 47, 59),
            Color32::from_rgb(164, 164, 178),
            Color32::from_rgb(72, 72, 86),
        )
    };
    painter.rect_filled(rect, radius, fill);
    painter.rect_stroke(
        rect,
        radius,
        Stroke::new(1.0_f32, border),
        egui::StrokeKind::Inside,
    );
    // Маленькие «скобки» по краям — фирменный тактический акцент.
    for x in [rect.left() + 4.5, rect.right() - 4.5] {
        painter.line_segment(
            [pos2(x, rect.top() + 6.5), pos2(x, rect.bottom() - 6.5)],
            Stroke::new(1.0_f32, marker),
        );
    }
    painter.text(
        rect.center(),
        Align2::CENTER_CENTER,
        label,
        font,
        text_color,
    );
    if hovered {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    response
}

/// Чипы-пресеты минимального размера. Возвращает true, если значение изменилось.
fn min_size_chips(ui: &mut Ui, value: &mut f64, presets: &[(&str, f64)]) -> bool {
    let mut changed = false;
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing = vec2(5.0, 5.0);
        for &(label, preset) in presets {
            let active = (*value - preset).abs() < 0.01;
            if preset_chip(ui, label, active).clicked() {
                *value = preset;
                changed = true;
            }
        }
    });
    changed
}

/// Чипы-пресеты расширений. Возвращает текст для поля ввода при выборе.
fn extension_chips(
    ui: &mut Ui,
    config_extensions: &[String],
    presets: &[(&str, &'static str, &'static [&'static str])],
) -> Option<&'static str> {
    let mut chosen = None;
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing = vec2(5.0, 5.0);
        for &(label, text, list) in presets {
            let active = if list.is_empty() {
                config_extensions.is_empty()
            } else {
                config_extensions.len() == list.len()
                    && config_extensions
                        .iter()
                        .all(|ext| list.contains(&ext.as_str()))
            };
            if preset_chip(ui, label, active).clicked() {
                chosen = Some(text);
            }
        }
    });
    chosen
}

/// Строка «подпись слева — поле ввода справа» для фильтров.
fn filter_field_label(ui: &mut Ui, label: &str, add_field: impl FnOnce(&mut Ui)) {
    ui.horizontal(|ui| {
        ui.label(
            RichText::new(label)
                .size(11.5)
                .color(Color32::from_rgb(142, 142, 158))
                .strong(),
        );
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            add_field(ui);
        });
    });
}

fn config_card<R>(ui: &mut Ui, title: &str, add_contents: impl FnOnce(&mut Ui) -> R) -> R {
    config_card_icon(ui, None, title, add_contents)
}

/// Делит заголовок секции на название и счётчик в скобках.
fn section_title_parts(title: &str) -> (&str, Option<&str>) {
    for (open, close) in [('(', ')'), ('[', ']')] {
        if title.ends_with(close) {
            if let Some(index) = title.rfind(open) {
                if index > 0 {
                    return (title[..index].trim_end(), Some(&title[index..]));
                }
            }
        }
    }
    (title, None)
}

/// Самостоятельная плашка заголовка секции для собственных панелей разделов
/// (например, системного монитора): те же цвета и геометрия, что у карточек.
pub(super) fn section_plate(ui: &mut Ui, title: &str) -> Rect {
    let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), 32.0), Sense::hover());
    let (label, counter) = section_title_parts(title);
    let painter = ui.painter();
    painter.rect_filled(rect, CornerRadius::ZERO, Color32::from_rgb(24, 24, 31));
    painter.rect_filled(
        Rect::from_min_size(rect.min, vec2(3.0, rect.height())),
        CornerRadius::ZERO,
        ACCENT_BRIGHT,
    );
    painter.line_segment(
        [
            pos2(rect.left(), rect.bottom() - 0.5),
            pos2(rect.right(), rect.bottom() - 0.5),
        ],
        Stroke::new(1.0_f32, Color32::from_rgb(38, 38, 48)),
    );
    let font = FontId::proportional(14.5);
    let galley = painter.layout_no_wrap(label.to_owned(), font.clone(), INSPECTOR_VALUE);
    let x = rect.left() + 12.0;
    let y = rect.center().y - galley.size().y / 2.0;
    let text_width = galley.size().x;
    painter.galley(pos2(x, y), galley, INSPECTOR_VALUE);
    if let Some(counter) = counter {
        let counter_galley = painter.layout_no_wrap(counter.to_owned(), font, ACCENT_BRIGHT);
        painter.galley(pos2(x + text_width + 4.0, y), counter_galley, ACCENT_BRIGHT);
    }
    rect
}

/// Контрастная структурная плашка заголовка секции: фон `#18181F`,
/// левая полоса `#E50914` 3 px, нижняя граница `#262630`, без полной рамки.
/// Тело секции лежит под плашкой в общей подложке.
fn config_accordion_icon(
    ui: &mut Ui,
    icon: Option<CardIcon>,
    title: &str,
    state_id: &str,
    default_collapsed: bool,
    add_contents: impl FnOnce(&mut Ui),
) {
    let id = egui::Id::new(("vd_config_accordion", state_id));
    let mut collapsed = ui
        .ctx()
        .data_mut(|data| data.get_temp::<bool>(id))
        .unwrap_or(default_collapsed);
    Frame::new().inner_margin(Margin::ZERO).show(ui, |ui| {
        ui.set_min_width(ui.available_width());
        ui.spacing_mut().item_spacing = vec2(0.0, 0.0);
        let (head, response) =
            ui.allocate_exact_size(vec2(ui.available_width(), 32.0), Sense::click());
        let hovered = response.hovered();
        if response.clicked() {
            collapsed = !collapsed;
            ui.ctx().data_mut(|data| data.insert_temp(id, collapsed));
            ui.ctx().request_repaint();
        }
        let (title_text, counter) = section_title_parts(title);
        {
            let painter = ui.painter();
            painter.rect_filled(
                head,
                CornerRadius::ZERO,
                if hovered {
                    Color32::from_rgb(33, 31, 40)
                } else {
                    Color32::from_rgb(24, 24, 31)
                },
            );
            painter.rect_filled(
                Rect::from_min_size(head.min, vec2(3.0, head.height())),
                CornerRadius::ZERO,
                ACCENT_BRIGHT,
            );
            painter.line_segment(
                [
                    pos2(head.left(), head.bottom() - 0.5),
                    pos2(head.right(), head.bottom() - 0.5),
                ],
                Stroke::new(1.0_f32, Color32::from_rgb(38, 38, 48)),
            );
            painter.text(
                pos2(head.left() + 9.0, head.center().y),
                Align2::LEFT_CENTER,
                if collapsed { "▸" } else { "▾" },
                FontId::proportional(15.0),
                if hovered { WHITE } else { INSPECTOR_VALUE },
            );
            let icon_rect = Rect::from_min_size(
                pos2(head.left() + 25.0, head.center().y - 7.0),
                vec2(14.0, 14.0),
            );
            paint_card_icon(painter, icon_rect, icon);
            let font = FontId::proportional(14.5);
            let galley =
                painter.layout_no_wrap(title_text.to_owned(), font.clone(), INSPECTOR_VALUE);
            let x = head.left() + 45.0;
            let y = head.center().y - galley.size().y / 2.0;
            let text_width = galley.size().x;
            painter.galley(pos2(x, y), galley, INSPECTOR_VALUE);
            if let Some(counter) = counter {
                let counter_galley =
                    painter.layout_no_wrap(counter.to_owned(), font, ACCENT_BRIGHT);
                painter.galley(pos2(x + text_width + 4.0, y), counter_galley, ACCENT_BRIGHT);
            }
        }
        if hovered {
            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
        }
        if !collapsed {
            Frame::new()
                .fill(Color32::from_rgb(16, 16, 20))
                .inner_margin(Margin {
                    left: 13,
                    right: 13,
                    top: 8,
                    bottom: 8,
                })
                .show(ui, |ui| {
                    ui.set_min_width(ui.available_width());
                    ui.spacing_mut().item_spacing = vec2(8.0, 5.0);
                    add_contents(ui);
                });
        }
    });
}

fn config_card_icon<R>(
    ui: &mut Ui,
    icon: Option<CardIcon>,
    title: &str,
    add_contents: impl FnOnce(&mut Ui) -> R,
) -> R {
    let frame = Frame::new().inner_margin(Margin::ZERO).show(ui, |ui| {
        ui.set_min_width(ui.available_width());
        ui.spacing_mut().item_spacing = vec2(0.0, 0.0);
        let (head, _) = ui.allocate_exact_size(vec2(ui.available_width(), 32.0), Sense::hover());
        let (title_text, counter) = section_title_parts(title);
        {
            let painter = ui.painter();
            painter.rect_filled(head, CornerRadius::ZERO, Color32::from_rgb(24, 24, 31));
            painter.rect_filled(
                Rect::from_min_size(head.min, vec2(3.0, head.height())),
                CornerRadius::ZERO,
                ACCENT_BRIGHT,
            );
            painter.line_segment(
                [
                    pos2(head.left(), head.bottom() - 0.5),
                    pos2(head.right(), head.bottom() - 0.5),
                ],
                Stroke::new(1.0_f32, Color32::from_rgb(38, 38, 48)),
            );
            let icon_rect = Rect::from_min_size(
                pos2(head.left() + 12.0, head.center().y - 7.0),
                vec2(14.0, 14.0),
            );
            paint_card_icon(painter, icon_rect, icon);
            let font = FontId::proportional(14.5);
            let galley =
                painter.layout_no_wrap(title_text.to_owned(), font.clone(), INSPECTOR_VALUE);
            let x = head.left() + 34.0;
            let y = head.center().y - galley.size().y / 2.0;
            let text_width = galley.size().x;
            painter.galley(pos2(x, y), galley, INSPECTOR_VALUE);
            if let Some(counter) = counter {
                let counter_galley =
                    painter.layout_no_wrap(counter.to_owned(), font, ACCENT_BRIGHT);
                painter.galley(pos2(x + text_width + 4.0, y), counter_galley, ACCENT_BRIGHT);
            }
        }
        let body = Frame::new()
            .fill(Color32::from_rgb(16, 16, 20))
            .inner_margin(Margin {
                left: 13,
                right: 13,
                top: 8,
                bottom: 8,
            })
            .show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                ui.spacing_mut().item_spacing = vec2(8.0, 5.0);
                add_contents(ui)
            });
        body.inner
    });
    frame.inner
}

/// Свободное и полное место тома (кэшируется на 20 секунд, чтобы не
/// опрашивать Windows API каждый кадр).
#[derive(Clone, Copy, Debug)]
struct DriveSpace {
    total: u64,
    free: u64,
}

fn drive_space_cached(path: &Path) -> Option<DriveSpace> {
    thread_local! {
        static CACHE: RefCell<HashMap<PathBuf, (Instant, Option<DriveSpace>)>> =
            RefCell::new(HashMap::new());
    }
    CACHE.with(|cache| {
        if let Some((at, value)) = cache.borrow().get(path) {
            if at.elapsed() < Duration::from_secs(20) {
                return *value;
            }
        }
        let value = query_drive_space(path);
        cache
            .borrow_mut()
            .insert(path.to_path_buf(), (Instant::now(), value));
        value
    })
}

fn query_drive_space(path: &Path) -> Option<DriveSpace> {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        let wide: Vec<u16> = path
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let mut available = 0_u64;
        let mut total = 0_u64;
        let mut free = 0_u64;
        // SAFETY: `wide` is NUL-terminated and the three out-pointers are valid
        // for the duration of the call.
        let ok = unsafe {
            windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW(
                wide.as_ptr(),
                &mut available,
                &mut total,
                &mut free,
            )
        };
        if ok != 0 && total > 0 {
            Some(DriveSpace { total, free })
        } else {
            None
        }
    }
    #[cfg(not(windows))]
    {
        let _ = path;
        None
    }
}

fn format_capacity(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = KIB * 1024.0;
    const GIB: f64 = MIB * 1024.0;
    const TIB: f64 = GIB * 1024.0;
    let value = bytes as f64;
    if value >= TIB {
        format!("{:.1} ТБ", value / TIB)
    } else if value >= GIB {
        format!("{:.0} ГБ", value / GIB)
    } else if value >= MIB {
        format!("{:.0} МБ", value / MIB)
    } else if value >= KIB {
        format!("{:.0} КБ", value / KIB)
    } else {
        format!("{bytes} Б")
    }
}

fn selected_volume_space(folders: &[PathBuf]) -> (u64, u64) {
    let mut roots: Vec<PathBuf> = Vec::new();
    for folder in folders {
        if let Some(root) = folder.ancestors().last() {
            let key = root.to_string_lossy().to_ascii_lowercase();
            if !roots
                .iter()
                .any(|known| known.to_string_lossy().to_ascii_lowercase() == key)
            {
                roots.push(root.to_path_buf());
            }
        }
    }
    let mut total = 0_u64;
    let mut free = 0_u64;
    for root in roots {
        if let Some(space) = drive_space_cached(&root) {
            total += space.total;
            free += space.free;
        }
    }
    (total, free)
}

/// Корень существующего диска для начальной папки системного диалога.
fn drive_root_for_dialog(path: &Path) -> Option<PathBuf> {
    if !path.is_dir() {
        return None;
    }
    let root = std::path::absolute(path)
        .ok()?
        .ancestors()
        .last()?
        .to_path_buf();
    root.is_dir().then_some(root)
}

/// Приоритет корня: последний клик по диску → выбранные диски → прочие пути.
fn folder_dialog_root(
    selected_drives: &[PathBuf],
    last_active_drive: Option<&Path>,
    existing_paths: &[PathBuf],
) -> Option<PathBuf> {
    last_active_drive
        .and_then(drive_root_for_dialog)
        .or_else(|| {
            selected_drives
                .iter()
                .find_map(|path| drive_root_for_dialog(path))
        })
        .or_else(|| {
            existing_paths
                .iter()
                .find_map(|path| drive_root_for_dialog(path))
        })
}

/// Единая точка выбора папки для всех вкладок: диалог стартует с корня
/// активного/выбранного диска, а не с «Документов».
pub fn pick_folder_for_drive(
    title: &str,
    selected_drives: &[PathBuf],
    last_active_drive: Option<&Path>,
    existing_paths: &[PathBuf],
) -> Option<PathBuf> {
    let mut dialog = rfd::FileDialog::new().set_title(title);
    if let Some(root) = folder_dialog_root(selected_drives, last_active_drive, existing_paths) {
        dialog = dialog.set_directory(root);
    }
    dialog.pick_folder()
}

/// Сообщает приложению о выборе папки — оверлей подхватит событие в конце
/// текущего кадра и покажет анимацию в центре рабочей области.
pub(super) fn announce_folder_picked(ctx: &egui::Context, folder: &Path) {
    // Отсчёт стартует именно здесь: функция вызывается уже после того, как
    // pick_folder() вернул Some(path), никогда до открытия модального диалога.
    let started = Instant::now();
    ctx.data_mut(|data| {
        data.insert_temp(
            egui::Id::new(FOLDER_PICK_EVENT_ID),
            Some((folder.to_path_buf(), started)),
        );
    });
}

/// Источники для фонового скана: если есть хотя бы одна выбранная вручную
/// папка, сканируются ТОЛЬКО они — выбранные диски не добавляются.
pub(super) fn effective_scan_roots(folders: &[PathBuf]) -> Vec<PathBuf> {
    let custom: Vec<PathBuf> = folders
        .iter()
        .filter(|folder| !config::is_drive_root(folder))
        .cloned()
        .collect();
    if custom.is_empty() {
        folders.to_vec()
    } else {
        custom
    }
}

/// Сетка накопителей 2×N: полноценные плитки с иконкой, заполненностью и
/// сегментированной шкалой. Клик включает/выключает диск в источниках.
fn drive_chip_grid(
    ui: &mut Ui,
    salt: &str,
    drives: &[PathBuf],
    folders: &mut Vec<PathBuf>,
    last_clicked_drive: &mut Option<PathBuf>,
) -> bool {
    let mut changed = false;
    let gap = 8.0;
    let width = ((ui.available_width() - gap) / 2.0).floor().max(96.0);
    egui::Grid::new((salt, "drive_grid"))
        .num_columns(2)
        .spacing(vec2(gap, gap))
        .show(ui, |ui| {
            for (index, drive) in drives.iter().enumerate() {
                let selected = folders.iter().any(|folder| same_path(folder, drive));
                let response = drive_tile(ui, egui::Id::new((salt, index)), drive, selected, width);
                if response.clicked() {
                    *last_clicked_drive = Some(drive.clone());
                    // Клик по диску всегда снимает все добавленные вручную
                    // папки: режимы «диски» и «папка» взаимоисключающи.
                    folders.retain(|folder| config::is_drive_root(folder));
                    if selected {
                        folders.retain(|folder| !same_path(folder, drive));
                    } else if !folders.iter().any(|folder| same_path(folder, drive)) {
                        folders.push(drive.clone());
                    }
                    changed = true;
                }
                if index % 2 == 1 {
                    ui.end_row();
                }
            }
            if drives.len() % 2 == 1 {
                ui.end_row();
            }
        });
    changed
}

/// Полный блок выбора источников, повторяющий карточку «ИСТОЧНИКИ» из
/// вкладки «Видео»: сетка дисков 2×N с кликом по всей плитке, строки
/// добавленных вручную папок и кнопка «ДОБАВИТЬ ПАПКУ».
/// Возвращает `true`, если состав источников был изменён.
pub(super) fn source_picker_block(
    ui: &mut Ui,
    salt: &str,
    drives: &[PathBuf],
    folders: &mut Vec<PathBuf>,
    dialog_title: &str,
    enabled: bool,
    last_clicked_drive: &mut Option<PathBuf>,
) -> bool {
    let mut changed = false;
    ui.add_enabled_ui(enabled, |ui| {
        changed |= drive_chip_grid(ui, salt, drives, folders, last_clicked_drive);
        if soft_add_button(ui, "ДОБАВИТЬ ПАПКУ", false).clicked() {
            if let Some(folder) = pick_folder_for_drive(
                dialog_title,
                folders.as_slice(),
                last_clicked_drive.as_deref(),
                folders.as_slice(),
            ) {
                // Новые папки накапливаются: снимаем только выбранные диски
                // (режимы «диск» и «папка» взаимоисключающи), а все прежние
                // пользовательские папки сохраняем и дополняем без дублей.
                folders.retain(|existing| !config::is_drive_root(existing));
                if !folders.iter().any(|existing| same_path(existing, &folder)) {
                    folders.push(folder.clone());
                }
                changed = true;
                announce_folder_picked(ui.ctx(), &folder);
            }
        }
        // Чипы выбранных вручную папок — сразу под кнопкой добавления.
        let extras: Vec<PathBuf> = folders
            .iter()
            .filter(|folder| !config::is_drive_root(folder))
            .cloned()
            .collect();
        let mut remove_folder: Option<PathBuf> = None;
        for (index, folder) in extras.iter().enumerate() {
            if folder_row(
                ui,
                (salt, "source_folder", index),
                folder,
                "Убрать папку из источников",
            ) {
                remove_folder = Some(folder.clone());
            }
        }
        if let Some(folder) = remove_folder {
            folders.retain(|item| !same_path(item, &folder));
            changed = true;
        }
    });
    if changed {
        normalize_folders(folders);
    }
    changed
}

/// Свободно / всего в гигабайтах: «9.0 / 238 ГБ».
fn format_free_of_total(space: DriveSpace) -> String {
    let gib = 1024.0_f64 * 1024.0 * 1024.0;
    let free = space.free as f64 / gib;
    let total = space.total as f64 / gib;
    let fmt = |value: f64| {
        if value >= 100.0 {
            format!("{value:.0}")
        } else {
            format!("{value:.1}")
        }
    };
    format!("{} / {} ГБ", fmt(free), fmt(total))
}

/// Векторная иконка накопителя: SSD — чип с дорожками, HDD — пластина с
/// коромыслом; внизу лоток и красный светодиод активности.
fn paint_drive_icon(painter: &egui::Painter, rect: Rect, color: Color32, ssd: bool) {
    let body = Rect::from_min_max(
        pos2(rect.left() + 0.5, rect.top() + 1.0),
        pos2(rect.right() - 0.5, rect.top() + rect.height() * 0.70),
    );
    painter.rect_filled(body, CornerRadius::same(2), fx::fade(color, 0.13));
    painter.rect_stroke(
        body,
        CornerRadius::same(2),
        Stroke::new(1.1_f32, color),
        egui::StrokeKind::Inside,
    );
    let center = body.center();
    if ssd {
        let chip = Rect::from_center_size(center + vec2(-1.5, 0.0), vec2(6.5, 5.0));
        painter.rect_stroke(
            chip,
            CornerRadius::same(1),
            Stroke::new(1.0_f32, fx::fade(color, 0.9)),
            egui::StrokeKind::Inside,
        );
        for dy in [-1.4_f32, 1.4] {
            painter.line_segment(
                [
                    pos2(chip.right() + 0.8, center.y + dy),
                    pos2(chip.right() + 3.0, center.y + dy),
                ],
                Stroke::new(0.9_f32, fx::fade(color, 0.8)),
            );
        }
    } else {
        let platter = center + vec2(-1.0, 0.0);
        painter.circle_stroke(
            platter,
            (body.height() * 0.28).max(2.5),
            Stroke::new(1.0_f32, fx::fade(color, 0.9)),
        );
        painter.circle_filled(platter, 1.0, color);
        painter.line_segment(
            [
                platter,
                platter + vec2(body.width() * 0.26, -body.height() * 0.18),
            ],
            Stroke::new(1.0_f32, color),
        );
    }
    let tray_y = rect.bottom() - 1.6;
    painter.line_segment(
        [
            pos2(rect.left() + 1.5, tray_y),
            pos2(rect.right() - 1.5, tray_y),
        ],
        Stroke::new(1.2_f32, fx::fade(color, 0.8)),
    );
    painter.circle_filled(pos2(rect.right() - 4.0, tray_y - 3.2), 1.1, ACCENT_BRIGHT);
}

/// Сегментированная шкала заполненности: 22 прямоугольных сегмента с
/// зазорами; заполненные окрашены в `color` с лёгким затуханием к правому краю.
fn paint_segmented_bar(
    painter: &egui::Painter,
    track: Rect,
    used: f32,
    color: Color32,
    segments: usize,
) {
    let gap = 2.0;
    let seg_w = (track.width() - gap * (segments as f32 - 1.0)) / segments as f32;
    if seg_w <= 0.0 || track.height() <= 0.5 {
        return;
    }
    let filled = (used.clamp(0.0, 1.0) * segments as f32).round() as usize;
    let filled = if used > 0.005 { filled.max(1) } else { 0 };
    for index in 0..segments {
        let left = track.left() + index as f32 * (seg_w + gap);
        let segment =
            Rect::from_min_max(pos2(left, track.top()), pos2(left + seg_w, track.bottom()));
        let fill = if index < filled {
            let dim = 1.0 - 0.20 * (index as f32 / segments as f32);
            Color32::from_rgb(
                (color.r() as f32 * dim).round() as u8,
                (color.g() as f32 * dim).round() as u8,
                (color.b() as f32 * dim).round() as u8,
            )
        } else {
            Color32::from_rgb(37, 37, 47)
        };
        painter.rect_filled(segment, CornerRadius::same(1), fill);
    }
}

/// Плитка диска: иконка, крупная буква, процент заполнения, свободное место
/// и сегментированная шкала. Выбранный диск помечен красной полосой слева.
fn drive_tile(
    ui: &mut Ui,
    id: egui::Id,
    path: &Path,
    selected: bool,
    width: f32,
) -> egui::Response {
    const HEIGHT: f32 = 84.0;
    let (_, rect) = ui.allocate_space(vec2(width, HEIGHT));
    let response = ui.interact(rect, id, Sense::click());
    let hovered = response.hovered();
    let label = drive_label(path);
    let space = drive_space_cached(path);
    let used = space.map_or(0.0, |space| {
        if space.total > 0 {
            (1.0 - space.free as f64 / space.total as f64).clamp(0.0, 1.0) as f32
        } else {
            0.0
        }
    });
    let load_color = if space.is_none() {
        Color32::from_rgb(124, 128, 142)
    } else if used > 0.90 {
        Color32::from_rgb(232, 40, 48)
    } else if used > 0.80 {
        Color32::from_rgb(225, 42, 58)
    } else if selected {
        Color32::from_rgb(206, 212, 224)
    } else {
        Color32::from_rgb(126, 134, 150)
    };
    let radius = CornerRadius::same(5);
    let painter = ui.painter().clone();
    let (base, sheen) = if selected {
        (Color32::from_rgb(24, 14, 18), Color32::from_rgb(58, 19, 25))
    } else if hovered {
        (Color32::from_rgb(20, 20, 26), Color32::from_rgb(36, 34, 44))
    } else {
        (Color32::from_rgb(17, 17, 22), Color32::from_rgb(29, 29, 37))
    };
    painter.rect_filled(rect, radius, base);
    painter.add(top_sheen_shape(rect, 4.0, sheen, 0.70));
    let border = if selected {
        fx::fade(ACCENT_BRIGHT, 0.86)
    } else if hovered {
        Color32::from_rgb(132, 62, 72)
    } else {
        Color32::from_rgb(40, 40, 51)
    };
    painter.rect_stroke(
        rect,
        radius,
        Stroke::new(1.0_f32, border),
        egui::StrokeKind::Inside,
    );
    if selected {
        // Яркая красная полоса-индикатор слева (3 px).
        let bar = Rect::from_min_max(
            pos2(rect.left() + 1.0, rect.top() + 6.0),
            pos2(rect.left() + 4.0, rect.bottom() - 6.0),
        );
        painter.rect_filled(bar, CornerRadius::same(1), ACCENT_BRIGHT);
    }
    let icon_rect = Rect::from_min_size(
        pos2(rect.left() + 11.0, rect.top() + 11.0),
        vec2(19.0, 19.0),
    );
    let icon_color = if selected {
        Color32::from_rgb(255, 214, 218)
    } else if hovered {
        WHITE
    } else {
        Color32::from_rgb(172, 180, 196)
    };
    paint_drive_icon(&painter, icon_rect, icon_color, label.starts_with('C'));
    painter.text(
        pos2(icon_rect.right() + 6.0, rect.top() + 8.0),
        Align2::LEFT_TOP,
        &label,
        FontId::proportional(17.0),
        if selected { WHITE } else { TEXT },
    );
    let percent_text = match space {
        Some(space) if space.total > 0 => format!("{:.0}%", used * 100.0),
        _ => "—".to_string(),
    };
    painter.text(
        pos2(rect.right() - 10.0, rect.top() + 8.0),
        Align2::RIGHT_TOP,
        &percent_text,
        FontId::proportional(15.0),
        load_color,
    );
    if selected {
        let galley = painter.layout_no_wrap(
            "АКТИВЕН".to_owned(),
            FontId::proportional(9.6),
            ACCENT_BRIGHT,
        );
        let pos = pos2(rect.right() - 10.0 - galley.size().x, rect.top() + 27.0);
        painter.circle_filled(
            pos2(pos.x - 5.0, pos.y + galley.size().y * 0.5),
            1.7,
            ACCENT_BRIGHT,
        );
        painter.galley(pos, galley, ACCENT_BRIGHT);
    } else if hovered {
        painter.text(
            pos2(rect.right() - 10.0, rect.top() + 27.0),
            Align2::RIGHT_TOP,
            "ВЫБРАТЬ",
            FontId::proportional(9.6),
            Color32::from_rgb(178, 122, 130),
        );
    }
    let free_text = match space {
        Some(space) => format_free_of_total(space),
        None => "нет данных".to_string(),
    };
    painter.text(
        pos2(rect.left() + 12.0, rect.top() + 41.0),
        Align2::LEFT_TOP,
        &free_text,
        FontId::proportional(11.5),
        if selected {
            Color32::from_rgb(255, 198, 204)
        } else {
            Color32::from_rgb(162, 166, 180)
        },
    );
    // Сегментированная шкала заполненности: серая → янтарная (>80%) → красная (>90%).
    let track = Rect::from_min_max(
        pos2(rect.left() + 11.0, rect.bottom() - 16.0),
        pos2(rect.right() - 11.0, rect.bottom() - 10.0),
    );
    paint_segmented_bar(&painter, track, used, load_color, 22);
    if hovered {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    let action = if selected {
        "Исключить диск из источников"
    } else {
        "Добавить диск в источники"
    };
    let tooltip = match space {
        Some(space) => format!(
            "{label} — свободно {} из {} (занято {:.0}%). {action}",
            format_capacity(space.free),
            format_capacity(space.total),
            used * 100.0,
        ),
        None => action.to_string(),
    };
    response.on_hover_text(tooltip)
}
/// Векторная иконка папки (контур с язычком).
fn paint_folder_icon(painter: &egui::Painter, rect: Rect, color: Color32) {
    let body = Rect::from_min_max(
        pos2(rect.left(), rect.top() + 3.0),
        pos2(rect.right(), rect.bottom() - 1.0),
    );
    let tab = Rect::from_min_max(
        pos2(rect.left() + 1.0, rect.top() + 0.8),
        pos2(rect.left() + rect.width() * 0.50, rect.top() + 4.4),
    );
    painter.rect_filled(tab, CornerRadius::same(1), fx::fade(color, 0.40));
    painter.rect_filled(body, CornerRadius::same(2), fx::fade(color, 0.16));
    painter.rect_stroke(
        body,
        CornerRadius::same(2),
        Stroke::new(1.0_f32, color),
        egui::StrokeKind::Inside,
    );
    painter.line_segment(
        [
            pos2(body.left() + 2.5, body.top() + 3.2),
            pos2(body.right() - 2.5, body.top() + 3.2),
        ],
        Stroke::new(1.0_f32, fx::fade(color, 0.55)),
    );
}

/// Векторная иконка перечёркнутого щита для исключений.
fn paint_shield_icon(painter: &egui::Painter, rect: Rect, color: Color32) {
    let (left, right) = (rect.left(), rect.right());
    let (top, bottom) = (rect.top(), rect.bottom());
    let mid = (left + right) * 0.5;
    let shoulder = top + rect.height() * 0.52;
    let shield = vec![
        pos2(mid, top),
        pos2(right, top + 2.2),
        pos2(right, shoulder),
        pos2(mid, bottom),
        pos2(left, shoulder),
        pos2(left, top + 2.2),
    ];
    painter.add(Shape::closed_line(shield, Stroke::new(1.1_f32, color)));
    // Диагональное перечёркивание с тёмным подрезом, чтобы линия читалась.
    let from = pos2(left - 1.0, top + 1.4);
    let to = pos2(right + 1.0, bottom - 0.6);
    painter.line_segment(
        [from, to],
        Stroke::new(2.8_f32, Color32::from_rgb(20, 19, 24)),
    );
    painter.line_segment([from, to], Stroke::new(1.25_f32, color));
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PathRowTone {
    Folder,
    Exclusion,
}

/// Строка пути в левой панели. Папки-источники — холодный стальной акцент,
/// исключения — приглушённый тёмно-бордовый с hover-подсветкой.
fn path_row_tone(
    ui: &mut Ui,
    id_salt: impl std::hash::Hash,
    path: &Path,
    remove_tooltip: &str,
    tone: PathRowTone,
) -> bool {
    ui.push_id(id_salt, |ui| {
        let path_text = path.display().to_string();
        let (rect, row_response) =
            ui.allocate_exact_size(vec2(ui.available_width(), 30.0), Sense::hover());
        let hovered = ui.rect_contains_pointer(rect);
        let painter = ui.painter().clone();
        let radius = CornerRadius::same(4);
        let (fill, accent, text_color, icon_color, border) = match (tone, hovered) {
            (PathRowTone::Folder, true) => (
                Color32::from_rgb(27, 33, 43),
                Color32::from_rgb(158, 182, 208),
                Color32::from_rgb(229, 236, 246),
                Color32::from_rgb(176, 200, 226),
                Color32::from_rgb(66, 82, 102),
            ),
            (PathRowTone::Folder, false) => (
                Color32::from_rgb(20, 22, 28),
                Color32::from_rgb(112, 132, 154),
                Color32::from_rgb(196, 206, 220),
                Color32::from_rgb(156, 176, 200),
                Color32::from_rgb(42, 47, 58),
            ),
            (PathRowTone::Exclusion, true) => (
                Color32::from_rgb(38, 16, 22),
                Color32::from_rgb(196, 76, 88),
                Color32::from_rgb(246, 216, 220),
                Color32::from_rgb(208, 118, 128),
                Color32::from_rgb(98, 38, 48),
            ),
            (PathRowTone::Exclusion, false) => (
                Color32::from_rgb(20, 19, 24),
                Color32::from_rgb(108, 62, 70),
                Color32::from_rgb(152, 148, 160),
                Color32::from_rgb(152, 88, 98),
                Color32::from_rgb(43, 40, 48),
            ),
        };
        painter.rect_filled(rect, radius, fill);
        painter.rect_stroke(
            rect,
            radius,
            Stroke::new(1.0_f32, border),
            egui::StrokeKind::Inside,
        );
        let accent_bar = Rect::from_min_max(
            pos2(rect.left() + 1.5, rect.top() + 5.0),
            pos2(rect.left() + 3.5, rect.bottom() - 5.0),
        );
        painter.rect_filled(accent_bar, CornerRadius::same(1), accent);
        let icon_rect = Rect::from_min_size(
            pos2(rect.left() + 10.0, rect.center().y - 7.0),
            vec2(14.0, 14.0),
        );
        match tone {
            PathRowTone::Folder => paint_folder_icon(&painter, icon_rect, icon_color),
            PathRowTone::Exclusion => paint_shield_icon(&painter, icon_rect, icon_color),
        }
        let close_width = 24.0;
        let text_left = icon_rect.right() + 6.0;
        let text_right = (rect.right() - close_width - 5.0).max(text_left + 12.0);
        let text_painter = painter.with_clip_rect(
            Rect::from_min_max(
                pos2(text_left, rect.top() + 1.0),
                pos2(text_right, rect.bottom() - 1.0),
            )
            .intersect(ui.clip_rect()),
        );
        text_painter.text(
            pos2(text_left, rect.center().y),
            Align2::LEFT_CENTER,
            &path_text,
            FontId::proportional(12.0),
            text_color,
        );
        // Кнопка [×]: собственный hover-фон и векторный крестик.
        let close_rect = Rect::from_min_max(
            pos2(rect.right() - close_width - 2.0, rect.top() + 4.0),
            pos2(rect.right() - 3.0, rect.bottom() - 4.0),
        );
        let close_response = ui.interact(close_rect, ui.id().with("path_close"), Sense::click());
        let close_hovered = close_response.hovered();
        if close_hovered {
            let close_fill = match tone {
                PathRowTone::Folder => Color32::from_rgb(72, 42, 48),
                PathRowTone::Exclusion => Color32::from_rgb(92, 26, 36),
            };
            painter.rect_filled(close_rect, CornerRadius::same(3), close_fill);
        }
        let center = close_rect.center();
        let arm = 3.2;
        let cross_color = if close_hovered {
            WHITE
        } else {
            match tone {
                PathRowTone::Folder => Color32::from_rgb(150, 156, 172),
                PathRowTone::Exclusion => Color32::from_rgb(144, 104, 112),
            }
        };
        painter.line_segment(
            [center + vec2(-arm, -arm), center + vec2(arm, arm)],
            Stroke::new(1.3_f32, cross_color),
        );
        painter.line_segment(
            [center + vec2(arm, -arm), center + vec2(-arm, arm)],
            Stroke::new(1.3_f32, cross_color),
        );
        if close_hovered {
            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
        }
        let clicked = close_response.clicked();
        if hovered && !close_hovered {
            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
        }
        let _ = close_response.on_hover_text(remove_tooltip);
        let _ = row_response.on_hover_text(path_text);
        clicked
    })
    .inner
}

/// Строка добавленной вручную папки-источника.
fn folder_row(
    ui: &mut Ui,
    id_salt: impl std::hash::Hash,
    path: &Path,
    remove_tooltip: &str,
) -> bool {
    path_row_tone(ui, id_salt, path, remove_tooltip, PathRowTone::Folder)
}

/// Строка исключения: перечёркнутый щит и тёмно-бордовый hover.
fn path_row(ui: &mut Ui, id_salt: impl std::hash::Hash, path: &Path, remove_tooltip: &str) -> bool {
    path_row_tone(ui, id_salt, path, remove_tooltip, PathRowTone::Exclusion)
}
/// Острый квадратный чекбокс вместо стандартной галочки `egui`.
fn tactical_checkbox(ui: &mut Ui, checked: &mut bool, label: &str) -> egui::Response {
    let enabled = ui.is_enabled();
    let sense = if enabled {
        Sense::click()
    } else {
        Sense::hover()
    };
    let (rect, mut response) = ui.allocate_exact_size(vec2(ui.available_width(), 25.0), sense);
    let hovered = enabled && (response.hovered() || response.has_focus());
    let space = enabled && ui.input(|input| input.key_pressed(egui::Key::Space));
    if enabled && (response.clicked() || (response.has_focus() && space)) {
        *checked = !*checked;
        response.mark_changed();
    }
    {
        let painter = ui.painter();
        if hovered {
            painter.rect_filled(
                rect,
                CornerRadius::same(4),
                Color32::from_rgba_unmultiplied(255, 255, 255, 7),
            );
        }
        let box_rect =
            Rect::from_center_size(pos2(rect.left() + 11.0, rect.center().y), vec2(15.0, 15.0));
        let radius = CornerRadius::same(3);
        let fill = if !enabled {
            if *checked {
                Color32::from_rgb(82, 22, 28)
            } else {
                Color32::from_rgb(16, 16, 20)
            }
        } else if *checked {
            ACCENT
        } else if hovered {
            Color32::from_rgb(44, 20, 26)
        } else {
            Color32::from_rgb(13, 13, 17)
        };
        let stroke = if !enabled {
            Color32::from_rgb(58, 58, 68)
        } else if *checked {
            ACCENT_BRIGHT
        } else if hovered {
            ACCENT
        } else {
            Color32::from_rgb(72, 72, 86)
        };
        painter.rect_filled(box_rect, radius, fill);
        painter.rect_stroke(
            box_rect,
            radius,
            Stroke::new(1.0_f32, stroke),
            egui::StrokeKind::Inside,
        );
        if *checked {
            let center_y = box_rect.center().y;
            let left = box_rect.left();
            painter.line_segment(
                [pos2(left + 3.2, center_y), pos2(left + 6.2, center_y + 3.2)],
                Stroke::new(1.9_f32, WHITE),
            );
            painter.line_segment(
                [
                    pos2(left + 6.2, center_y + 3.2),
                    pos2(left + 11.6, center_y - 3.4),
                ],
                Stroke::new(1.9_f32, WHITE),
            );
        }
        painter.text(
            pos2(box_rect.right() + 10.0, rect.center().y),
            Align2::LEFT_CENTER,
            label,
            FontId::proportional(12.0),
            if !enabled {
                Color32::from_rgb(104, 104, 118)
            } else if *checked || hovered {
                WHITE
            } else {
                Color32::from_rgb(156, 156, 170)
            },
        );
    }
    if hovered {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    response.on_hover_cursor(egui::CursorIcon::PointingHand)
}

/// Кастомный острый слайдер: ромбовидный бегунок с красной подсветкой,
/// шкалой делений и числовым значением. Возвращает true при изменении.
#[allow(clippy::too_many_arguments)]
fn tactical_slider(
    ui: &mut Ui,
    label: &str,
    value: &mut f32,
    range: RangeInclusive<f32>,
    step: f32,
    integer: bool,
    unit: &str,
    tooltip: &str,
) -> bool {
    let min = *range.start();
    let max = *range.end();
    let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), 40.0), Sense::hover());
    let id = ui.make_persistent_id(("tactical_slider", label));
    let mut response = ui.interact(rect, id, Sense::click_and_drag());
    let mut changed = false;
    let track_left = rect.left() + 7.0;
    let track_right = rect.right() - 7.0;
    let track_y = rect.top() + 29.0;
    if response.clicked() || response.dragged() {
        if let Some(pointer) = response.interact_pointer_pos() {
            let t =
                ((pointer.x - track_left) / (track_right - track_left).max(1.0)).clamp(0.0, 1.0);
            let raw = min + t * (max - min);
            let snapped = if integer {
                raw.round()
            } else {
                (raw / step.max(1e-4)).round() * step
            };
            let snapped = snapped.clamp(min, max);
            if (snapped - *value).abs() > 1e-4 {
                *value = snapped;
                changed = true;
            }
        }
    }
    if response.has_focus() {
        let delta = ui.input(|input| {
            if input.key_pressed(egui::Key::ArrowRight) || input.key_pressed(egui::Key::ArrowUp) {
                step
            } else if input.key_pressed(egui::Key::ArrowLeft)
                || input.key_pressed(egui::Key::ArrowDown)
            {
                -step
            } else {
                0.0
            }
        });
        if delta != 0.0 {
            let next = (*value + delta).clamp(min, max);
            if (next - *value).abs() > 1e-5 {
                *value = next;
                changed = true;
            }
        }
    }
    let hovered = response.hovered() || response.dragged() || response.has_focus();
    let fraction = if (max - min).abs() > f32::EPSILON {
        ((*value - min) / (max - min)).clamp(0.0, 1.0)
    } else {
        0.0
    };
    let handle_x = track_left + (track_right - track_left) * fraction;
    {
        let painter = ui.painter();
        painter.text(
            pos2(rect.left() + 1.0, rect.top() + 8.0),
            Align2::LEFT_CENTER,
            label,
            FontId::proportional(11.5),
            if hovered { TEXT } else { MUTED },
        );
        let readout = if integer {
            format!("{:.0} {unit}", *value)
        } else {
            format!("{:.1} {unit}", *value)
        };
        painter.text(
            pos2(rect.right() - 1.0, rect.top() + 8.0),
            Align2::RIGHT_CENTER,
            readout,
            FontId::proportional(12.8),
            if hovered { WHITE } else { TEXT },
        );
        let base = Rect::from_min_max(
            pos2(track_left, track_y - 1.0),
            pos2(track_right, track_y + 1.0),
        );
        painter.rect_filled(base, CornerRadius::ZERO, Color32::from_rgb(38, 38, 47));
        painter.rect_filled(
            Rect::from_min_max(base.min, pos2(handle_x.max(track_left), base.max.y)),
            CornerRadius::ZERO,
            Color32::from_rgb(142, 24, 32),
        );
        let tail_start = (handle_x - 18.0).max(track_left);
        if handle_x > tail_start {
            painter.line_segment(
                [pos2(tail_start, track_y), pos2(handle_x, track_y)],
                Stroke::new(2.0_f32, ACCENT_BRIGHT),
            );
        }
        for index in 0..=8 {
            let x = track_left + (track_right - track_left) * index as f32 / 8.0;
            let major = index % 2 == 0;
            painter.line_segment(
                [
                    pos2(x, track_y + 4.0),
                    pos2(x, track_y + if major { 8.0 } else { 6.0 }),
                ],
                Stroke::new(
                    1.0_f32,
                    if major {
                        Color32::from_rgb(72, 72, 86)
                    } else {
                        Color32::from_rgb(44, 44, 54)
                    },
                ),
            );
        }
        if hovered {
            painter.circle_filled(pos2(handle_x, track_y), 15.0, fx::blood(0.10));
            painter.circle_filled(pos2(handle_x, track_y), 9.5, fx::blood(0.16));
        }
        let radius = 6.5;
        painter.add(Shape::convex_polygon(
            vec![
                pos2(handle_x, track_y - radius),
                pos2(handle_x + radius * 0.74, track_y),
                pos2(handle_x, track_y + radius),
                pos2(handle_x - radius * 0.74, track_y),
            ],
            if hovered {
                ACCENT_BRIGHT
            } else {
                Color32::from_rgb(204, 32, 44)
            },
            Stroke::new(
                1.2_f32,
                if hovered {
                    WHITE
                } else {
                    Color32::from_rgb(255, 150, 156)
                },
            ),
        ));
        painter.circle_filled(
            pos2(handle_x, track_y),
            1.2,
            Color32::from_rgb(255, 225, 228),
        );
    }
    if changed {
        response.mark_changed();
    }
    if hovered {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    let response = response.on_hover_text(tooltip);
    response.changed()
}

/// Единый слайдер громкости `0..=100` с шагом ровно 1% для обоих звуковых
/// каналов в настройках. Одинаковые ширина, высота (40 px), тёмно-бордовая
/// шкала/бегунок и выровненный числовой readout `0–100%` гарантируют, что
/// слайдеры фоновой музыки и эффектов выглядят и ведут себя идентично.
fn volume_slider(ui: &mut Ui, label: &str, value: &mut u8, tooltip: &str) -> bool {
    let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), 40.0), Sense::hover());
    let id = ui.make_persistent_id(("volume_slider", label));
    let mut response = ui.interact(rect, id, Sense::click_and_drag());
    let mut changed = false;
    let track_left = rect.left() + 7.0;
    let track_right = rect.right() - 7.0;
    let track_y = rect.top() + 29.0;
    if response.clicked() || response.dragged() {
        if let Some(pointer) = response.interact_pointer_pos() {
            let t =
                ((pointer.x - track_left) / (track_right - track_left).max(1.0)).clamp(0.0, 1.0);
            let snapped = (t * 100.0).round().clamp(0.0, 100.0) as u8;
            if snapped != *value {
                *value = snapped;
                changed = true;
            }
        }
    }
    if response.has_focus() {
        let delta: i16 = ui.input(|input| {
            if input.key_pressed(egui::Key::ArrowRight) || input.key_pressed(egui::Key::ArrowUp) {
                1
            } else if input.key_pressed(egui::Key::ArrowLeft)
                || input.key_pressed(egui::Key::ArrowDown)
            {
                -1
            } else {
                0
            }
        });
        if delta != 0 {
            let next = (i16::from(*value) + delta).clamp(0, 100) as u8;
            if next != *value {
                *value = next;
                changed = true;
            }
        }
    }
    let hovered = response.hovered() || response.dragged() || response.has_focus();
    let fraction = f32::from(*value) / 100.0;
    let handle_x = track_left + (track_right - track_left) * fraction;
    {
        let painter = ui.painter();
        painter.text(
            pos2(rect.left() + 1.0, rect.top() + 8.0),
            Align2::LEFT_CENTER,
            label,
            FontId::proportional(11.5),
            if hovered { TEXT } else { MUTED },
        );
        painter.text(
            pos2(rect.right() - 1.0, rect.top() + 8.0),
            Align2::RIGHT_CENTER,
            format!("{}%", *value),
            FontId::proportional(12.8),
            if hovered { WHITE } else { TEXT },
        );
        let base = Rect::from_min_max(
            pos2(track_left, track_y - 1.5),
            pos2(track_right, track_y + 1.5),
        );
        painter.rect_filled(base, CornerRadius::same(1), Color32::from_rgb(38, 38, 47));
        painter.rect_filled(
            Rect::from_min_max(base.min, pos2(handle_x.max(track_left), base.max.y)),
            CornerRadius::same(1),
            Color32::from_rgb(142, 24, 32),
        );
        let tail_start = (handle_x - 18.0).max(track_left);
        if handle_x > tail_start {
            painter.line_segment(
                [pos2(tail_start, track_y), pos2(handle_x, track_y)],
                Stroke::new(2.2_f32, ACCENT_BRIGHT),
            );
        }
        // Деления через каждые 10%: визуально одинаковы у обоих слайдеров.
        for index in 0..=10 {
            let x = track_left + (track_right - track_left) * index as f32 / 10.0;
            let major = index % 5 == 0;
            painter.line_segment(
                [
                    pos2(x, track_y + 5.0),
                    pos2(x, track_y + if major { 9.0 } else { 7.0 }),
                ],
                Stroke::new(
                    1.0_f32,
                    if major {
                        Color32::from_rgb(72, 72, 86)
                    } else {
                        Color32::from_rgb(44, 44, 54)
                    },
                ),
            );
        }
        if hovered {
            painter.circle_filled(pos2(handle_x, track_y), 15.0, fx::blood(0.10));
            painter.circle_filled(pos2(handle_x, track_y), 9.5, fx::blood(0.16));
        }
        let radius = 6.5;
        painter.add(Shape::convex_polygon(
            vec![
                pos2(handle_x, track_y - radius),
                pos2(handle_x + radius * 0.74, track_y),
                pos2(handle_x, track_y + radius),
                pos2(handle_x - radius * 0.74, track_y),
            ],
            if hovered {
                ACCENT_BRIGHT
            } else {
                Color32::from_rgb(204, 32, 44)
            },
            Stroke::new(
                1.2_f32,
                if hovered {
                    WHITE
                } else {
                    Color32::from_rgb(255, 150, 156)
                },
            ),
        ));
        painter.circle_filled(
            pos2(handle_x, track_y),
            1.2,
            Color32::from_rgb(255, 225, 228),
        );
    }
    if changed {
        response.mark_changed();
    }
    if hovered {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    let response = response.on_hover_text(tooltip);
    response.changed()
}

/// Карточка алгоритма поиска. Активная получает градиентную заливку,
/// красную полосу-индикатор, светящуюся рамку и метку «АКТИВЕН».
fn mode_choice(
    ui: &mut Ui,
    current: &mut SearchMode,
    mode: SearchMode,
    title: &str,
    description: &str,
) {
    let selected = *current == mode;
    let painter = ui.painter().clone();
    let bg_idx = painter.add(Shape::Noop);
    let sheen_idx = painter.add(Shape::Noop);
    let frame = Frame::new()
        .fill(Color32::TRANSPARENT)
        .inner_margin(Margin {
            left: 14,
            right: 9,
            top: 7,
            bottom: 7,
        })
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.spacing_mut().item_spacing = vec2(5.0, 2.0);
            ui.horizontal(|ui| {
                let (mark, _) = ui.allocate_exact_size(vec2(13.0, 13.0), Sense::hover());
                let center = mark.center();
                if selected {
                    ui.painter().add(Shape::convex_polygon(
                        vec![
                            pos2(center.x, center.y - 5.5),
                            pos2(center.x + 5.5, center.y),
                            pos2(center.x, center.y + 5.5),
                            pos2(center.x - 5.5, center.y),
                        ],
                        ACCENT_BRIGHT,
                        Stroke::NONE,
                    ));
                    ui.painter().add(Shape::convex_polygon(
                        vec![
                            pos2(center.x, center.y - 2.2),
                            pos2(center.x + 2.2, center.y),
                            pos2(center.x, center.y + 2.2),
                            pos2(center.x - 2.2, center.y),
                        ],
                        Color32::from_rgb(30, 10, 14),
                        Stroke::NONE,
                    ));
                } else {
                    ui.painter().circle_stroke(
                        center,
                        4.2,
                        Stroke::new(1.0_f32, Color32::from_rgb(84, 84, 98)),
                    );
                }
                ui.label(
                    RichText::new(title)
                        .size(12.8)
                        .color(if selected { WHITE } else { TEXT })
                        .strong(),
                );
                if selected {
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.label(
                            RichText::new("АКТИВЕН")
                                .size(9.6)
                                .color(ACCENT_BRIGHT)
                                .strong(),
                        );
                    });
                }
            });
            ui.label(RichText::new(description).size(11.5).color(if selected {
                Color32::from_rgb(198, 168, 174)
            } else {
                MUTED
            }));
        });
    let rect = frame.response.rect;
    let response = frame.response.interact(Sense::click());
    let hovered = response.hovered();
    let radius = CornerRadius::same(5);
    let base = if selected {
        Color32::from_rgb(27, 14, 18)
    } else if hovered {
        Color32::from_rgb(23, 22, 29)
    } else {
        Color32::from_rgb(16, 16, 21)
    };
    let sheen = if selected {
        Color32::from_rgb(74, 22, 29)
    } else if hovered {
        Color32::from_rgb(34, 30, 41)
    } else {
        Color32::from_rgb(29, 29, 37)
    };
    painter.set(bg_idx, Shape::rect_filled(rect, radius, base));
    painter.set(sheen_idx, top_sheen_shape(rect, 4.0, sheen, 0.72));
    let border = if selected {
        fx::fade(ACCENT_BRIGHT, 0.92)
    } else if hovered {
        Color32::from_rgb(150, 62, 72)
    } else {
        Color32::from_rgb(41, 41, 51)
    };
    painter.rect_stroke(
        rect,
        radius,
        Stroke::new(1.0_f32, border),
        egui::StrokeKind::Inside,
    );
    if selected {
        let bar = Rect::from_min_max(
            pos2(rect.left() + 1.0, rect.top() + 5.0),
            pos2(rect.left() + 4.0, rect.bottom() - 5.0),
        );
        painter.rect_filled(bar, CornerRadius::same(1), ACCENT_BRIGHT);
        painter.line_segment(
            [
                pos2(rect.left() + 12.0, rect.top() + 1.5),
                pos2(rect.right() - 12.0, rect.top() + 1.5),
            ],
            Stroke::new(1.0_f32, Color32::from_rgba_unmultiplied(255, 180, 188, 48)),
        );
    }
    if hovered {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    if response.clicked() {
        *current = mode;
    }
}
#[derive(Clone, Copy)]
enum AboutLinkIcon {
    GitHub,
    Telegram,
}

/// Кнопка-ссылка в модалке «О ПРОЕКТЕ»: тёмная поверхность, алый контур,
/// бегущий блик раз в 3.2 с и кастомная векторная иконка слева от подписи.
fn paint_about_link(
    ui: &mut Ui,
    rect: Rect,
    id: egui::Id,
    label: &str,
    icon: AboutLinkIcon,
    now: f64,
    opacity: f32,
) -> egui::Response {
    let response = ui.interact(rect, id, Sense::click());
    let hovered = response.hovered();
    let s = (rect.height() / 38.0).max(0.01);
    if hovered {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    let painter = ui.painter();
    let radius = CornerRadius::same(5);
    let fill = if hovered {
        Color32::from_rgb(46, 18, 25)
    } else {
        Color32::from_rgb(17, 17, 22)
    };
    painter.rect_filled(rect, radius, fx::fade(fill, opacity));

    let phase = (now as f32 / ABOUT_SHIMMER_SECONDS).rem_euclid(1.0);
    let sweep = rect.left() - 46.0 * s + (rect.width() + 92.0 * s) * phase;
    // Строгий внутренний клип: блик не выходит за рамку кнопки.
    let glint_painter = painter.with_clip_rect(rect.shrink(1.0 * s));
    let sheen_top = rect.top() + 3.0 * s;
    let sheen_bottom = rect.bottom() - 3.0 * s;
    let slant = 16.0 * s;
    let band_half = 3.0 * s;
    // Мягкий диагональный блик: 9 узких полос с затуханием к краям.
    // Наклон делает смазку непринуждённой, а не «суровой вертикальной
    // полосой»; пиковая непрозрачность — не выше 34.
    for band in 0..9 {
        let offset = (band as f32 - 4.0) * band_half * 2.0;
        let strength = 1.0 - (band as f32 - 4.0).abs() / 5.0;
        let alpha = (strength.max(0.0) * 34.0 * opacity).round() as u8;
        if alpha == 0 {
            continue;
        }
        let x = sweep + offset;
        glint_painter.add(Shape::convex_polygon(
            vec![
                pos2(x - band_half - slant * 0.5, sheen_top),
                pos2(x + band_half - slant * 0.5, sheen_top),
                pos2(x + band_half + slant * 0.5, sheen_bottom),
                pos2(x - band_half + slant * 0.5, sheen_bottom),
            ],
            Color32::from_rgba_unmultiplied(250, 44, 62, alpha),
            Stroke::NONE,
        ));
    }

    let border = if hovered {
        Color32::from_rgb(250, 44, 62)
    } else {
        Color32::from_rgb(104, 24, 34)
    };
    let border_width = if hovered { 1.4 } else { 1.0 } * s;
    painter.rect_stroke(
        rect,
        radius,
        Stroke::new(border_width, fx::fade(border, opacity)),
        egui::StrokeKind::Inside,
    );
    let glint_half = 22.0 * s;
    let glint_left = (sweep - glint_half).max(rect.left() + 4.0 * s);
    let glint_right = (sweep + glint_half).min(rect.right() - 4.0 * s);
    if glint_right > glint_left {
        let glint_stroke = Stroke::new(
            1.4_f32 * s,
            Color32::from_rgba_unmultiplied(250, 44, 62, (165.0 * opacity).round() as u8),
        );
        painter.line_segment(
            [
                pos2(glint_left, rect.top() + 0.7 * s),
                pos2(glint_right, rect.top() + 0.7 * s),
            ],
            glint_stroke,
        );
        painter.line_segment(
            [
                pos2(glint_left, rect.bottom() - 0.7 * s),
                pos2(glint_right, rect.bottom() - 0.7 * s),
            ],
            glint_stroke,
        );
    }

    let text_color = fx::fade(
        if hovered {
            Color32::from_rgb(255, 246, 246)
        } else {
            Color32::from_rgb(226, 222, 228)
        },
        opacity,
    );
    let galley =
        painter.layout_no_wrap(label.to_owned(), FontId::proportional(13.0 * s), text_color);
    let icon_size = 18.0 * s;
    let gap = 8.0 * s;
    let total = icon_size + gap + galley.size().x;
    let start = rect.center().x - total / 2.0;
    let icon_rect = Rect::from_min_size(
        pos2(start, rect.center().y - icon_size / 2.0),
        vec2(icon_size, icon_size),
    );
    paint_about_icon(painter, icon_rect, icon, text_color);
    painter.galley(
        pos2(
            start + icon_size + gap,
            rect.center().y - galley.size().y / 2.0,
        ),
        galley,
        text_color,
    );
    response
}

fn paint_about_icon(painter: &egui::Painter, rect: Rect, icon: AboutLinkIcon, color: Color32) {
    let c = rect.center();
    let u = rect.width() / 18.0;
    match icon {
        AboutLinkIcon::GitHub => {
            // Узнаваемый силуэт Octocat: круговая голова, кошачьи уши, плечи и хвост.
            for sign in [-1.0_f32, 1.0] {
                painter.add(Shape::convex_polygon(
                    vec![
                        c + vec2(sign * 6.2 * u, -3.2 * u),
                        c + vec2(sign * 6.8 * u, -9.0 * u),
                        c + vec2(sign * 1.8 * u, -6.3 * u),
                    ],
                    color,
                    Stroke::NONE,
                ));
            }
            painter.circle_filled(c + vec2(0.0, -2.0 * u), 6.2 * u, color);
            painter.add(Shape::convex_polygon(
                vec![
                    c + vec2(-5.6 * u, 8.8 * u),
                    c + vec2(-4.0 * u, 3.0 * u),
                    c + vec2(4.0 * u, 3.0 * u),
                    c + vec2(5.6 * u, 8.8 * u),
                ],
                color,
                Stroke::NONE,
            ));
            painter.add(Shape::line(
                vec![
                    c + vec2(4.4 * u, 7.0 * u),
                    c + vec2(8.2 * u, 7.8 * u),
                    c + vec2(8.4 * u, 4.4 * u),
                    c + vec2(6.2 * u, 3.3 * u),
                ],
                Stroke::new(1.7 * u, color),
            ));
        }
        AboutLinkIcon::Telegram => {
            // Двухтоновый бумажный самолётик: верхнее крыло, нижняя складка и хвост.
            let tip = c + vec2(8.7 * u, -7.7 * u);
            let left = c + vec2(-8.7 * u, 0.6 * u);
            let crease = c + vec2(-1.8 * u, 3.1 * u);
            let lower = c + vec2(-0.6 * u, 8.6 * u);
            painter.add(Shape::convex_polygon(
                vec![left, tip, crease],
                color,
                Stroke::NONE,
            ));
            painter.add(Shape::convex_polygon(
                vec![crease, tip, lower],
                fx::fade(color, 0.64),
                Stroke::NONE,
            ));
            painter.add(Shape::convex_polygon(
                vec![left, crease, c + vec2(-2.4 * u, 6.4 * u)],
                fx::fade(color, 0.82),
                Stroke::NONE,
            ));
        }
    }
}

fn outline_button(ui: &mut Ui, label: &str) -> egui::Response {
    let galley = ui
        .painter()
        .layout_no_wrap(label.to_owned(), FontId::proportional(12.0), TEXT);
    let width = (galley.size().x + 22.0).max(44.0);
    outline_button_tone(ui, label, Some(width), false)
}

fn outline_button_full(ui: &mut Ui, label: &str) -> egui::Response {
    outline_button_tone(ui, label, None, false)
}

/// Плоская кнопка с тонкой рамкой, срезом угла и красным откликом.
fn outline_button_tone(
    ui: &mut Ui,
    label: &str,
    width: Option<f32>,
    accent: bool,
) -> egui::Response {
    let full_width = width.is_none();
    let width = width.unwrap_or(ui.available_width());
    let (rect, response) = ui.allocate_exact_size(vec2(width, 28.0), Sense::click());
    let hovered = response.hovered();
    let (fill, stroke, color) = if accent {
        (Color32::from_rgb(126, 18, 27), ACCENT_BRIGHT, WHITE)
    } else if hovered {
        (Color32::from_rgb(48, 21, 26), ACCENT_BRIGHT, WHITE)
    } else {
        (Color32::from_rgb(21, 21, 26), BORDER, TEXT)
    };
    let cut = 4.0;
    let points = vec![
        pos2(rect.left(), rect.top()),
        pos2(rect.right() - cut, rect.top()),
        pos2(rect.right(), rect.top() + cut),
        pos2(rect.right(), rect.bottom()),
        pos2(rect.left(), rect.bottom()),
    ];
    let galley = ui
        .painter()
        .layout_no_wrap(label.to_owned(), FontId::proportional(12.0), color);
    let text_pos = if full_width {
        rect.center() - galley.size() / 2.0
    } else {
        pos2(rect.left() + 9.0, rect.center().y - galley.size().y / 2.0)
    };
    {
        let painter = ui.painter();
        painter.add(Shape::convex_polygon(
            points,
            fill,
            Stroke::new(1.0_f32, stroke),
        ));
        painter.line_segment(
            [
                pos2(rect.left() + 5.0, rect.top() + 8.0),
                pos2(rect.left() + 5.0, rect.bottom() - 8.0),
            ],
            Stroke::new(
                1.5_f32,
                if accent || hovered {
                    ACCENT_BRIGHT
                } else {
                    Color32::from_rgb(69, 69, 82)
                },
            ),
        );
        painter.galley(text_pos, galley, color);
    }
    if hovered {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    response.on_hover_cursor(egui::CursorIcon::PointingHand)
}

fn cut_button(
    ui: &mut Ui,
    label: &str,
    fill: Color32,
    text_color: Color32,
    accent: bool,
    enabled: bool,
) -> egui::Response {
    cut_button_sized(ui, label, None, fill, text_color, accent, enabled)
}

fn cut_button_full(
    ui: &mut Ui,
    label: &str,
    fill: Color32,
    text_color: Color32,
    accent: bool,
    enabled: bool,
) -> egui::Response {
    let width = ui.available_width();
    cut_button_sized(ui, label, Some(width), fill, text_color, accent, enabled)
}

fn cut_button_sized(
    ui: &mut Ui,
    label: &str,
    width: Option<f32>,
    fill: Color32,
    text_color: Color32,
    accent: bool,
    enabled: bool,
) -> egui::Response {
    let font = FontId::proportional(14.0);
    let galley = ui
        .painter()
        .layout_no_wrap(label.to_owned(), font, text_color);
    let size = vec2(width.unwrap_or(galley.size().x + 34.0), 40.0);
    let sense = if enabled {
        Sense::click()
    } else {
        Sense::hover()
    };
    let (rect, response) = ui.allocate_exact_size(size, sense);
    let hovered = enabled && response.hovered();
    let fill = if enabled {
        if hovered {
            if accent {
                ACCENT_BRIGHT
            } else {
                Color32::from_rgb(48, 24, 28)
            }
        } else {
            fill
        }
    } else {
        CARD_ALT
    };
    let stroke = if enabled {
        Stroke::new(1.0_f32, if hovered { WHITE } else { ACCENT_BRIGHT })
    } else {
        Stroke::new(1.0_f32, BORDER)
    };
    let text = if enabled { text_color } else { MUTED };
    let left = rect.left();
    let top = rect.top();
    let right = rect.right();
    let bottom = rect.bottom();
    let points = vec![
        pos2(left + 8.0, top),
        pos2(right, top),
        pos2(right, bottom - 8.0),
        pos2(right - 8.0, bottom),
        pos2(left, bottom),
        pos2(left, top + 8.0),
    ];
    let painter = ui.painter();
    painter.add(Shape::convex_polygon(points, fill, stroke));
    if enabled {
        // Декоративные косые насечки у левого края кнопки.
        for index in 0..3 {
            let x = left + 14.0 + index as f32 * 4.0;
            painter.line_segment(
                [pos2(x, top + 27.0), pos2(x + 3.0, top + 23.0)],
                Stroke::new(1.0_f32, fx::blood(0.7)),
            );
        }
    }
    painter.galley(rect.center() - galley.size() / 2.0, galley, text);
    if enabled && hovered {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    response
}

/// Короткий читаемый фрагмент описания релиза для карточки обновления.
fn update_notes_preview(notes: &str) -> String {
    let lines: Vec<&str> = notes
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .take(5)
        .collect();
    if lines.is_empty() {
        return "Описание релиза не указано.".to_string();
    }
    let joined = lines.join("\n");
    let mut characters = joined.chars();
    let preview: String = characters.by_ref().take(300).collect();
    if characters.next().is_some() {
        format!("{preview}…")
    } else {
        preview
    }
}

/// Единый блок обновлений для «НАСТРОЕК» и модалки «О ПРОЕКТЕ».
fn show_update_controls(ui: &mut Ui, state: &UpdateUiState) -> Option<UpdateUiAction> {
    let mut action = None;
    ui.spacing_mut().item_spacing = vec2(6.0, 6.0);
    ui.label(
        RichText::new(format!(
            "Текущая версия: v{}",
            crate::updater::current_version()
        ))
        .size(12.0)
        .color(TEXT)
        .strong(),
    );
    let check_enabled = !state.is_busy() && !matches!(state, UpdateUiState::Downloaded(_));
    let width = ui.available_width();
    if cut_button_sized(
        ui,
        "ПРОВЕРИТЬ ОБНОВЛЕНИЯ",
        Some(width),
        Color32::from_rgb(24, 14, 18),
        WHITE,
        true,
        check_enabled,
    )
    .on_hover_text("Запросить последний релиз Pittbur18/VOID_CLEANER на GitHub")
    .clicked()
    {
        action = Some(UpdateUiAction::Check);
    }

    let (status_text, status_color) = match state {
        UpdateUiState::Idle => (
            "Проверьте наличие новой версии на GitHub.".to_string(),
            MUTED,
        ),
        UpdateUiState::Checking => ("Проверка...".to_string(), ACCENT_BRIGHT),
        UpdateUiState::UpToDate { version } => (
            format!("Установлена актуальная версия — v{version}."),
            Color32::from_rgb(164, 214, 178),
        ),
        UpdateUiState::Available(info) => (
            format!("Доступна новая версия — v{}.", info.latest_version),
            ACCENT_BRIGHT,
        ),
        UpdateUiState::Downloading {
            downloaded, total, ..
        } => {
            let text = if let Some(total) = total {
                format!(
                    "Скачивание обновления... {} / {}",
                    format_size(*downloaded),
                    format_size(*total)
                )
            } else {
                format!("Скачивание обновления... {}", format_size(*downloaded))
            };
            (text, ACCENT_BRIGHT)
        }
        UpdateUiState::Downloaded(downloaded) => (
            format!(
                "Обновление v{} скачано. Готово к установке.",
                downloaded.version
            ),
            Color32::from_rgb(164, 214, 178),
        ),
        UpdateUiState::Installing { .. } => (
            "Перезапуск для установки обновления...".to_string(),
            ACCENT_BRIGHT,
        ),
        UpdateUiState::Error { message, .. } => (message.clone(), Color32::from_rgb(255, 132, 140)),
    };
    let mut status_label =
        egui::Label::new(RichText::new(status_text).size(11.5).color(status_color)).wrap();
    if matches!(state, UpdateUiState::Error { .. }) {
        status_label = status_label.selectable(true);
    }
    ui.add(status_label);

    if let UpdateUiState::Downloading {
        downloaded, total, ..
    } = state
    {
        let fraction = total
            .filter(|total| *total > 0)
            .map(|total| (*downloaded as f32 / total as f32).clamp(0.0, 1.0))
            .unwrap_or(0.0);
        let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), 5.0), Sense::hover());
        ui.painter()
            .rect_filled(rect, CornerRadius::same(2), CARD_ALT);
        if fraction > 0.0 {
            ui.painter().rect_filled(
                Rect::from_min_size(rect.min, vec2(rect.width() * fraction, rect.height())),
                CornerRadius::same(2),
                ACCENT_BRIGHT,
            );
        }
    }

    let available_info = match state {
        UpdateUiState::Available(info) => Some(info),
        _ => None,
    };
    if let Some(info) = available_info {
        if !info.release_name.is_empty()
            && info.release_name.to_ascii_lowercase()
                != format!("void_cleaner {}", info.latest_version)
        {
            ui.add(
                egui::Label::new(
                    RichText::new(&info.release_name)
                        .size(11.5)
                        .color(MUTED)
                        .strong(),
                )
                .truncate(),
            )
            .on_hover_text(&info.release_name);
        }
        Frame::new()
            .fill(BG)
            .stroke(Stroke::new(1.0_f32, CARD_BORDER))
            .corner_radius(CornerRadius::same(3))
            .inner_margin(Margin::symmetric(9, 7))
            .show(ui, |ui| {
                ui.add(
                    egui::Label::new(
                        RichText::new(update_notes_preview(&info.notes))
                            .size(11.0)
                            .color(INSPECTOR_LABEL),
                    )
                    .wrap(),
                );
            });
        let label = format!("СКАЧАТЬ ОБНОВЛЕНИЕ (v{})", info.latest_version);
        let width = ui.available_width();
        if cut_button_sized(ui, &label, Some(width), ACCENT, WHITE, true, true).clicked() {
            action = Some(UpdateUiAction::Download);
        }
    }

    if let UpdateUiState::Downloaded(downloaded) = state {
        // Проверка выполнялась до перехода в состояние Downloaded, поэтому
        // кнопка установки появляется только у уже проверенного файла.
        match &downloaded.sha256 {
            crate::updater::Sha256Status::Verified { digest } => {
                ui.add(
                    egui::Label::new(
                        RichText::new("SHA-256 подтверждён")
                            .size(11.0)
                            .color(Color32::from_rgb(164, 214, 178))
                            .strong(),
                    )
                    .wrap(),
                )
                .on_hover_text(format!("SHA-256: {digest}"));
            }
            crate::updater::Sha256Status::NotPublished => {
                ui.add(
                    egui::Label::new(
                        RichText::new("Контрольная сумма SHA-256 не приложена к релизу")
                            .size(11.0)
                            .color(Color32::from_rgb(255, 196, 120))
                            .strong(),
                    )
                    .wrap(),
                );
            }
        }
        let width = ui.available_width();
        if cut_button_sized(
            ui,
            "УСТАНОВИТЬ И ПЕРЕЗАПУСТИТЬ",
            Some(width),
            ACCENT,
            WHITE,
            true,
            true,
        )
        .on_hover_text(format!(
            "Заменить .exe на версию v{} и перезапустить приложение; config.json и данные сохранятся",
            downloaded.version
        ))
        .clicked()
        {
            action = Some(UpdateUiAction::Install);
        }
    }
    if let UpdateUiState::Error {
        info: Some(info), ..
    } = state
    {
        let label = format!("ПОВТОРИТЬ СКАЧИВАНИЕ (v{})", info.latest_version);
        let width = ui.available_width();
        if cut_button_sized(ui, &label, Some(width), ACCENT, WHITE, true, true).clicked() {
            action = Some(UpdateUiAction::Download);
        }
    }
    action
}

/// Кнопка копирования пути с визуальным откликом «СКОПИРОВАНО ✓».
fn path_copy_button(ui: &mut Ui, app: &mut VideoDupesApp, path: &Path) -> bool {
    let path_text = path.display().to_string();
    let now = ui.input(|input| input.time);
    let same_path = app
        .copy_feedback
        .as_ref()
        .is_some_and(|(text, _)| *text == path_text);
    let copied = same_path
        && app
            .copy_feedback
            .as_ref()
            .is_some_and(|(_, until)| now < *until);
    if same_path {
        ui.ctx().request_repaint_after(Duration::from_millis(80));
    }
    let label = if copied {
        "СКОПИРОВАНО  ✓"
    } else {
        "КОПИРОВАТЬ ПУТЬ"
    };
    let response = outline_button_tone(ui, label, None, copied);
    if response.clicked() {
        ui.ctx().copy_text(path_text.clone());
        app.copy_feedback = Some((path_text, now + 1.8));
        app.set_status("Путь скопирован в буфер обмена.", false);
        ui.ctx().request_repaint();
    }
    response.clicked()
}

fn key_value_table(ui: &mut Ui, id_salt: impl std::hash::Hash, rows: &[(&str, String)]) {
    ui.push_id(id_salt, |ui| {
        ui.spacing_mut().item_spacing.y = 0.0;
        let width = ui.available_width().max(40.0);
        let mut outer: Option<Rect> = None;
        for (index, (label, value)) in rows.iter().enumerate() {
            let odd = index % 2 == 1;
            let frame = Frame::new()
                .fill(if odd { ROW_ALT } else { TACTICAL_FILL })
                .inner_margin(Margin {
                    left: 12,
                    right: 9,
                    top: 0,
                    bottom: 0,
                })
                .show(ui, |ui| {
                    ui.set_min_width((width - 21.0).max(20.0));
                    ui.set_min_height(25.0);
                    ui.horizontal(|ui| {
                        let key_width = ((width - 21.0) * 0.40).clamp(74.0, 140.0);
                        ui.allocate_ui_with_layout(
                            vec2(key_width, 25.0),
                            Layout::left_to_right(Align::Center),
                            |ui| {
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(*label)
                                            .size(11.5)
                                            .color(INSPECTOR_LABEL)
                                            .strong(),
                                    )
                                    .truncate(),
                                )
                                .on_hover_text(*label);
                            },
                        );
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            ui.add(
                                egui::Label::new(
                                    RichText::new(value)
                                        .size(12.0)
                                        .color(INSPECTOR_VALUE)
                                        .strong(),
                                )
                                .truncate(),
                            )
                            .on_hover_text(value);
                        });
                    });
                });
            let rect = frame.response.rect;
            outer = Some(match outer {
                Some(existing) => existing.union(rect),
                None => rect,
            });
            let painter = ui.painter();
            painter.line_segment(
                [
                    pos2(rect.left(), rect.bottom()),
                    pos2(rect.right(), rect.bottom()),
                ],
                Stroke::new(1.0_f32, Color32::from_rgb(26, 26, 32)),
            );
            painter.line_segment(
                [
                    pos2(rect.left() + 1.5, rect.center().y - 6.0),
                    pos2(rect.left() + 1.5, rect.center().y + 6.0),
                ],
                Stroke::new(
                    2.0_f32,
                    if odd {
                        ACCENT
                    } else {
                        Color32::from_rgb(58, 58, 70)
                    },
                ),
            );
        }
        if let Some(rect) = outer {
            ui.painter().rect_stroke(
                rect,
                CornerRadius::ZERO,
                Stroke::new(1.0_f32, CARD_BORDER),
                egui::StrokeKind::Inside,
            );
        }
    });
}

/// Укладывает строку в заданную ширину: если текст не помещается, он
/// обрезается с многоточием. Так длинные значения (режим/глубина) никогда
/// не наезжают на левую подпись.
fn fitted_galley(
    painter: &egui::Painter,
    text: &str,
    font: FontId,
    color: Color32,
    max_width: f32,
) -> Arc<egui::Galley> {
    let full = painter.layout_no_wrap(text.to_owned(), font.clone(), color);
    if full.size().x <= max_width || text.is_empty() {
        return full;
    }
    let mut chars: Vec<char> = text.chars().collect();
    while !chars.is_empty() {
        chars.pop();
        let candidate = format!("{}…", chars.iter().collect::<String>());
        let galley = painter.layout_no_wrap(candidate, font.clone(), color);
        if galley.size().x <= max_width {
            return galley;
        }
    }
    painter.layout_no_wrap("…".to_owned(), font, color)
}

fn telemetry_row(ui: &mut Ui, label: &str, value: &str, accent: bool) {
    let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), 21.0), Sense::hover());
    let painter = ui.painter().clone();
    let value_color = if accent {
        ACCENT_BRIGHT
    } else {
        INSPECTOR_VALUE
    };
    let label_color = INSPECTOR_LABEL;
    let full_width = rect.width().max(40.0);
    let max_value_width = (full_width * 0.56).clamp(32.0, (full_width - 28.0).max(32.0));
    let value_galley = fitted_galley(
        &painter,
        value,
        FontId::proportional(12.0),
        value_color,
        max_value_width,
    );
    let max_label_width = (full_width - value_galley.size().x - 10.0).max(16.0);
    let label_galley = fitted_galley(
        &painter,
        label,
        FontId::proportional(11.5),
        label_color,
        max_label_width,
    );
    painter.line_segment(
        [
            pos2(rect.left(), rect.bottom() - 0.5),
            pos2(rect.right(), rect.bottom() - 0.5),
        ],
        Stroke::new(1.0_f32, Color32::from_rgb(27, 27, 34)),
    );
    painter.galley(
        pos2(
            rect.left() + 1.0,
            rect.center().y - label_galley.size().y * 0.5,
        ),
        label_galley,
        label_color,
    );
    painter.galley(
        pos2(
            rect.right() - 1.0 - value_galley.size().x,
            rect.center().y - value_galley.size().y * 0.5,
        ),
        value_galley,
        value_color,
    );
}

fn algorithm_help(kind: MediaKind, mode: SearchMode) -> (&'static str, &'static str) {
    match (kind, mode) {
        (MediaKind::Video, SearchMode::Exact) => (
            "BLAKE3: размер → частичный хеш → полный хеш.",
            "В группу попадают только побайтово идентичные видеофайлы.",
        ),
        (MediaKind::Video, SearchMode::Similar) => (
            "dHash 64 бита по четырём кадрам (Media Foundation).",
            "Пережатые копии группируются, если расстояние не выше порога Хэмминга.",
        ),
        (MediaKind::Photo, SearchMode::Exact) => (
            "BLAKE3: размер → частичный хеш → полный хеш.",
            "В группу попадают только побайтово идентичные изображения.",
        ),
        (MediaKind::Photo, SearchMode::Similar) => (
            "dHash 64 бита по уменьшенной копии изображения.",
            "Ресайзы и пережатия группируются, если расстояние не выше порога.",
        ),
        (MediaKind::Music, SearchMode::Exact) => (
            "BLAKE3: размер → частичный хеш → полный хеш.",
            "В группу попадают только побайтово идентичные аудиофайлы.",
        ),
        (MediaKind::Music, SearchMode::Similar) => (
            "Lofty: исполнитель + название либо имя файла и длительность.",
            "Версии одного трека группируются в пределах допуска длительности.",
        ),
        (MediaKind::Documents, _) => (
            "BLAKE3: размер → частичный хеш → полный хеш.",
            "В группу попадают только побайтово идентичные документы, архивы и установщики.",
        ),
    }
}

fn paint_hotkey_hints(ui: &mut Ui) {
    let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), 24.0), Sense::hover());
    let painter = ui.painter();
    let key_font = FontId::proportional(10.5);
    let caption_font = FontId::proportional(10.0);
    let key_fill = Color32::from_rgb(28, 28, 36);
    let key_border = Color32::from_rgb(52, 52, 66);
    let key_text = Color32::from_rgb(226, 226, 230);
    let y = rect.center().y;
    let mut x = rect.left() + 1.0;
    for (key, caption) in [
        ("[↑/↓]", "Выбор"),
        ("[Пробел]", "Отметить"),
        ("[Enter]", "Открыть"),
    ] {
        let key_galley = painter.layout_no_wrap(key.to_owned(), key_font.clone(), key_text);
        let key_rect =
            Rect::from_min_size(pos2(x, y - 9.0), vec2(key_galley.size().x + 12.0, 18.0));
        painter.rect_filled(key_rect, CornerRadius::same(4), key_fill);
        painter.rect_stroke(
            key_rect,
            CornerRadius::same(4),
            Stroke::new(1.0_f32, key_border),
            egui::StrokeKind::Inside,
        );
        painter.galley(
            key_rect.center() - key_galley.size() / 2.0,
            key_galley,
            key_text,
        );
        x = key_rect.right() + 4.0;
        let caption_galley =
            painter.layout_no_wrap(caption.to_owned(), caption_font.clone(), INSPECTOR_LABEL);
        let caption_width = caption_galley.size().x;
        if x + caption_width <= rect.right() + 1.0 {
            painter.galley(
                pos2(x, y - caption_galley.size().y / 2.0),
                caption_galley,
                INSPECTOR_LABEL,
            );
        }
        x += caption_width + 8.0;
    }
}

/// Верхняя половина пустого INSPECTOR: видоискатель с пентаграммой,
/// координатной сеткой, бегущими телеметрическими метками и пульсацией.
fn paint_empty_monitor(ui: &mut Ui, mode_label: &str, cache_present: bool, is_scanning: bool) {
    // Габариты видоискателя жёстко зафиксированы общими константами, а не
    // зависят от вкладки: переключение разделов не должно менять размер радара.
    let width = ui.available_width().max(120.0);
    let height = MONITOR_CARD_HEIGHT;
    let (rect, _) = ui.allocate_exact_size(vec2(width, height), Sense::hover());
    let time = ui.input(|input| input.time) as f32;
    let (spin, activity) = fx::radar_motion(ui.ctx(), is_scanning);
    let pulse = 0.5 + 0.5 * (time * (2.25 + 2.10 * activity)).sin();
    let painter = ui.painter().with_clip_rect(rect);
    painter.rect_filled(rect, CornerRadius::ZERO, Color32::from_rgb(9, 9, 13));
    painter.rect_stroke(
        rect,
        CornerRadius::ZERO,
        Stroke::new(1.0_f32, CARD_BORDER),
        egui::StrokeKind::Inside,
    );

    // Координатная сетка: тонкие линии и более яркие линии каждые 4 шага.
    let step = 22.0_f32;
    let mut index = 0;
    let mut x = rect.left() + step;
    while x < rect.right() - 1.0 {
        let major = index % 4 == 3;
        painter.line_segment(
            [pos2(x, rect.top()), pos2(x, rect.bottom())],
            Stroke::new(
                1.0_f32,
                if major {
                    Color32::from_rgb(34, 25, 31)
                } else {
                    Color32::from_rgb(21, 22, 28)
                },
            ),
        );
        x += step;
        index += 1;
    }
    let mut index = 0;
    let mut y = rect.top() + step;
    while y < rect.bottom() - 1.0 {
        let major = index % 4 == 3;
        painter.line_segment(
            [pos2(rect.left(), y), pos2(rect.right(), y)],
            Stroke::new(
                1.0_f32,
                if major {
                    Color32::from_rgb(34, 25, 31)
                } else {
                    Color32::from_rgb(21, 22, 28)
                },
            ),
        );
        y += step;
        index += 1;
    }

    let center = rect.center();
    // Внешнее кольцо всегда ровно 84 px от центра — одинаково на всех вкладках.
    let reticle = MONITOR_RADAR_RADIUS / 1.28;
    let at = |radius: f32, angle: f32| center + vec2(angle.cos() * radius, angle.sin() * radius);

    // Направляющие видоискателя.
    let guide = Stroke::new(1.0_f32, Color32::from_rgb(58, 32, 38));
    painter.line_segment(
        [
            pos2(center.x, rect.top() + 26.0),
            pos2(center.x, rect.bottom() - 28.0),
        ],
        guide,
    );
    painter.line_segment(
        [
            pos2(rect.left() + 14.0, center.y),
            pos2(rect.right() - 14.0, center.y),
        ],
        guide,
    );

    // Внешняя шкала: 36 делений; при сканировании вращается вместе с радаром.
    for tick in 0..36 {
        let angle = time * 0.14 + spin + tick as f32 * std::f32::consts::TAU / 36.0;
        let major = tick % 3 == 0;
        painter.line_segment(
            [
                at(reticle * 1.17, angle),
                at(reticle * if major { 1.27 } else { 1.22 }, angle),
            ],
            Stroke::new(
                if major { 1.3_f32 } else { 1.0_f32 },
                fx::blood(if major { 0.75 } else { 0.36 }),
            ),
        );
    }
    for (scale, alpha, width) in [(1.28_f32, 0.28_f32, 1.0_f32), (1.18, 0.52, 1.2)] {
        painter.circle_stroke(
            center,
            reticle * scale,
            Stroke::new(width, fx::blood(alpha)),
        );
    }

    // Концентрические дуги, вращающиеся навстречу друг другу.
    for (scale, segments, span, spin, width, alpha) in [
        (
            1.06_f32,
            8_usize,
            0.24_f32,
            time * 0.52 + spin,
            1.5_f32,
            0.58_f32,
        ),
        (0.88, 6, 0.32, -time * 0.78 - spin, 2.0, 0.48),
    ] {
        for segment in 0..segments {
            let angle = spin + segment as f32 * std::f32::consts::TAU / segments as f32;
            painter.line_segment(
                [
                    at(reticle * scale, angle - span * 0.5),
                    at(reticle * scale, angle + span * 0.5),
                ],
                Stroke::new(width, fx::blood(alpha * (0.65 + 0.35 * pulse))),
            );
        }
    }
    if activity > 0.01 {
        for (trail, alpha) in [(0.22_f32, 0.16_f32), (0.11, 0.30), (0.0, 0.62)] {
            let angle = spin - trail;
            painter.line_segment(
                [center, at(reticle * 1.28, angle)],
                Stroke::new(1.4_f32, fx::blood(alpha * activity)),
            );
        }
    }

    // Фоновая пульсация центра и пентаграмма.
    for (scale, alpha) in [(0.62_f32, 0.055_f32), (0.38, 0.09), (0.19, 0.16)] {
        painter.circle_filled(
            center,
            reticle * scale * (0.74 + 0.26 * pulse),
            fx::blood(alpha * (0.42 + 0.58 * pulse)),
        );
    }
    let sigil_color = blend_color(
        Color32::from_rgb(106, 28, 36),
        Color32::from_rgb(226, 38, 51),
        (0.20 + 0.55 * pulse + 0.18 * activity).min(0.95),
    );
    let sigil_side = reticle / 0.46;
    paint_pentagram_rotating(
        &painter,
        Rect::from_center_size(center, vec2(sigil_side, sigil_side)),
        sigil_color,
        spin,
    );
    painter.circle_filled(
        center,
        2.4 + 1.2 * pulse,
        blend_color(
            fx::blood(0.85),
            Color32::from_rgb(255, 218, 222),
            pulse * 0.75,
        ),
    );

    paint_viewfinder_corners(&painter, rect.shrink(7.0), ACCENT_BRIGHT, 14.0, 1.6);

    // Живые угловые телеметрические метки.
    let mono = FontId::monospace(10.0);
    let telemetry_color = INSPECTOR_LABEL;
    let cache_color = if cache_present {
        ACCENT_BRIGHT
    } else {
        INSPECTOR_LABEL
    };
    let cache_galley = painter.layout_no_wrap(
        if cache_present {
            "КЭШ: ГОТОВ".to_owned()
        } else {
            "КЭШ: ПУСТ".to_owned()
        },
        mono.clone(),
        cache_color,
    );
    painter.galley(
        pos2(
            rect.right() - 15.0 - cache_galley.size().x,
            rect.top() + 14.0,
        ),
        cache_galley.clone(),
        cache_color,
    );
    // Левый режим обрезается многоточием до ширины, свободной от правого
    // статуса кэша: подписи никогда не пересекаются.
    let mode_max_width = (rect.width() - 30.0 - cache_galley.size().x - 10.0).max(32.0);
    let mode_galley = fitted_galley(
        &painter,
        &format!("РЕЖИМ: {mode_label}"),
        mono.clone(),
        telemetry_color,
        mode_max_width,
    );
    painter.galley(
        pos2(rect.left() + 15.0, rect.top() + 14.0),
        mode_galley,
        telemetry_color,
    );
    let blink = 0.42 + 0.58 * (time * 2.6).sin().max(0.0);
    painter.circle_filled(
        pos2(rect.left() + 20.0, rect.bottom() - 22.0),
        2.2,
        fx::blood(blink),
    );
    painter.text(
        pos2(rect.left() + 27.0, rect.bottom() - 22.0),
        Align2::LEFT_CENTER,
        "ПОТОКИ: ГОТОВЫ",
        mono.clone(),
        telemetry_color,
    );
    painter.text(
        pos2(rect.right() - 15.0, rect.bottom() - 22.0),
        Align2::RIGHT_CENTER,
        if is_scanning {
            "СКАНИРОВАНИЕ"
        } else {
            "ОЖИДАНИЕ"
        },
        mono,
        if is_scanning {
            ACCENT_BRIGHT
        } else {
            INSPECTOR_LABEL
        },
    );
}

/// Единая верхняя часть правого «ИНСПЕКТОРА»: строка заголовка высотой 24 px
/// со статусом, заголовок «СИСТЕМНЫЙ МОНИТОР» и карточка радара фиксированного
/// размера. При выбранной строке (`radar = None`) вызывающая сторона рисует
/// детали сразу под заголовком — геометрия шапки при этом не меняется.
pub(super) fn render_inspector_top_radar(
    ui: &mut Ui,
    badge: &str,
    selected: bool,
    radar: Option<(&str, bool, bool)>,
) {
    ui.scope(|ui| {
        ui.spacing_mut().item_spacing = vec2(0.0, 0.0);
        ui.allocate_ui_with_layout(
            vec2(
                (ui.available_width() - INSPECTOR_HEADER_RIGHT_CLEARANCE).max(120.0),
                INSPECTOR_HEADER_HEIGHT,
            ),
            Layout::left_to_right(Align::Center),
            |ui| {
                ui.set_min_height(INSPECTOR_HEADER_HEIGHT);
                ui.set_max_height(INSPECTOR_HEADER_HEIGHT);
                ui.label(RichText::new("ИНСПЕКТОР").size(12.8).color(WHITE).strong());
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    // Текстовые «●/○» из бейджей вкладок не рендерим: вместо
                    // них ниже рисуется векторная точка (глиф «○» мог
                    // выглядеть как буква «О» и ломать выравнивание).
                    let text = badge.trim_start_matches(['●', '○']).trim_start();
                    ui.add(
                        egui::Label::new(
                            RichText::new(text)
                                .size(10.5)
                                .color(if selected {
                                    ACCENT_BRIGHT
                                } else {
                                    INSPECTOR_LABEL
                                })
                                .strong(),
                        )
                        .truncate(),
                    );
                    // Точка 6 px строго по вертикальному центру заголовка,
                    // сразу слева от текста статуса.
                    let (dot_rect, _) = ui.allocate_exact_size(
                        vec2(14.0, INSPECTOR_HEADER_HEIGHT),
                        egui::Sense::hover(),
                    );
                    let center = dot_rect.center();
                    let painter = ui.painter();
                    if selected {
                        painter.circle_filled(
                            center,
                            5.6,
                            Color32::from_rgba_unmultiplied(229, 9, 20, 72),
                        );
                        painter.circle_filled(center, 3.0, ACCENT_BRIGHT);
                    } else {
                        painter.circle_filled(center, 3.0, Color32::from_rgb(150, 72, 84));
                    }
                });
            },
        );
        ui.add_space(4.0);
        ui.label(
            RichText::new("СИСТЕМНЫЙ МОНИТОР")
                .size(12.0)
                .color(TEXT)
                .strong(),
        );
        ui.add_space(4.0);
        if let Some((mode_label, cache_present, is_scanning)) = radar {
            paint_empty_monitor(ui, mode_label, cache_present, is_scanning);
        }
    });
}

fn empty_inspector_summary(
    ui: &mut Ui,
    kind: MediaKind,
    mode: SearchMode,
    folders: &[PathBuf],
    exclusions: usize,
    cache_present: bool,
) {
    let mode_label = match (kind, mode) {
        (MediaKind::Music, SearchMode::Similar) => "ПОХОЖИЕ / Lofty",
        (_, SearchMode::Exact) => "ТОЧНЫЕ / BLAKE3",
        (MediaKind::Video, SearchMode::Similar) => "ПОХОЖИЕ / dHash",
        (MediaKind::Photo, SearchMode::Similar) => "ПОХОЖИЕ / dHash",
        (MediaKind::Documents, SearchMode::Similar) => "ТОЧНЫЕ / BLAKE3",
    };
    let is_scanning = ui.ctx().data(|data| {
        data.get_temp::<bool>(egui::Id::new(ACTIVE_TAB_SCANNING_ID))
            .unwrap_or(false)
    });
    render_inspector_top_radar(
        ui,
        "● ФАЙЛ НЕ ВЫБРАН",
        false,
        Some((mode_label, cache_present, is_scanning)),
    );
    // Плавная пульсация центра — 20 обновлений в секунду, только пока
    // инспектор пуст; это не мешает анимациям сканирования (60 FPS).
    ui.ctx().request_repaint_after(Duration::from_millis(50));
    ui.add_space(5.0);
    ui.label(
        RichText::new(
            "Выберите файл в списке дубликатов — здесь появятся кадр, масштабная линейка и метаданные.",
        )
        .size(11.5)
        .color(INSPECTOR_LABEL),
    );
    ui.add_space(4.0);

    let (total, free) = selected_volume_space(folders);
    let total_text = if total > 0 {
        format_capacity(total)
    } else {
        "—".to_string()
    };
    let free_text = if total > 0 {
        format_capacity(free)
    } else {
        "—".to_string()
    };
    let cache_text = if cache_present {
        "ГОТОВ"
    } else {
        "ПУСТ"
    };
    config_card(
        ui,
        "ТЕЛЕМЕТРИЯ ОБЛАСТИ ПОИСКА",
        |ui| {
            telemetry_row(ui, "ОБЪЁМ ВЫБРАННЫХ ДИСКОВ", &total_text, false);
            telemetry_row(ui, "СВОБОДНО НА НИХ", &free_text, true);
            telemetry_row(ui, "ИСКЛЮЧЕНО ПАПОК", &exclusions.to_string(), false);
            telemetry_row(ui, "КЭШ ТЕКУЩЕЙ ВКЛАДКИ", cache_text, cache_present);
            if total > 0 {
                let fraction = (free as f64 / total as f64).clamp(0.0, 1.0) as f32;
                let (bar, _) =
                    ui.allocate_exact_size(vec2(ui.available_width(), 11.0), Sense::hover());
                let track = Rect::from_min_max(
                    pos2(bar.left(), bar.center().y - 2.0),
                    pos2(bar.right(), bar.center().y + 2.0),
                );
                ui.painter()
                    .rect_filled(track, CornerRadius::ZERO, Color32::from_rgb(30, 30, 38));
                ui.painter().rect_filled(
                    Rect::from_min_max(
                        track.min,
                        pos2(track.left() + track.width() * fraction, track.max.y),
                    ),
                    CornerRadius::ZERO,
                    ACCENT_BRIGHT,
                );
                painter_ticks(ui, track, 10);
            }
        },
    );
    ui.add_space(4.0);
    let (line_a, line_b) = algorithm_help(kind, mode);
    config_card(ui, "СПРАВКА ПО АЛГОРИТМУ", |ui| {
        ui.spacing_mut().item_spacing.y = 2.0;
        ui.add(
            egui::Label::new(
                RichText::new(line_a)
                    .size(12.0)
                    .color(INSPECTOR_VALUE)
                    .strong(),
            )
            .selectable(true),
        );
        ui.add(
            egui::Label::new(RichText::new(line_b).size(11.5).color(INSPECTOR_LABEL))
                .wrap()
                .selectable(true),
        );
    });
}

/// Описание содержимого общего правого «ИНСПЕКТОРА» для системных и
/// сортировочных подвкладок. Детали выбранной строки рисует вызывающая
/// сторона; монитор, телеметрия и справка общие для всех вкладок.
pub(super) struct SharedInspectorSpec<'a> {
    pub badge: &'a str,
    pub selected: bool,
    pub monitor_mode: &'a str,
    pub cache_present: bool,
    pub is_scanning: bool,
    pub scroll_id: &'a str,
    pub telemetry: &'a [(&'a str, String, bool)],
    pub help_title: &'a str,
    pub help_body: &'a str,
}

/// Общая правая панель «ИНСПЕКТОР»: заголовок со статусом, «СИСТЕМНЫЙ
/// МОНИТОР» с анимированной пентаграммой или деталями выбранной строки,
/// «ТЕЛЕМЕТРИЯ ОБЛАСТИ ПОИСКА» и «СПРАВКА ПО АЛГОРИТМУ».
pub(super) fn shared_inspector_panel(
    ui: &mut Ui,
    width: f32,
    spec: &SharedInspectorSpec<'_>,
    draw_selected: impl FnOnce(&mut Ui),
) {
    let inner_w = (width - 24.0)
        .min((ui.available_width() - 24.0).max(120.0))
        .max(120.0);
    Frame::new()
        .fill(CARD)
        .stroke(Stroke::new(1.0_f32, CARD_BORDER))
        .corner_radius(CornerRadius::ZERO)
        .inner_margin(Margin::symmetric(10, 10))
        .show(ui, |ui| {
            ui.set_width(inner_w);
            ui.spacing_mut().item_spacing = vec2(0.0, 5.0);
            style_thin_scroll(ui);
            egui::ScrollArea::vertical()
                .id_salt(spec.scroll_id)
                .scroll_bar_visibility(
                    egui::scroll_area::ScrollBarVisibility::VisibleWhenNeeded,
                )
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    restore_content_visuals(ui);
                    ui.set_width(inner_w);
                    ui.spacing_mut().item_spacing = vec2(0.0, 5.0);
                    let radar = (!spec.selected).then_some((
                        spec.monitor_mode,
                        spec.cache_present,
                        spec.is_scanning,
                    ));
                    render_inspector_top_radar(ui, spec.badge, spec.selected, radar);
                    if spec.selected {
                        draw_selected(ui);
                    } else {
                        ui.add_space(4.0);
                        ui.label(
                            RichText::new(
                                "Кликните по строке — здесь появятся полный путь, размер и назначение.",
                            )
                            .size(11.5)
                            .color(INSPECTOR_LABEL),
                        );
                    }
                    ui.add_space(4.0);
                    config_card(ui, "ТЕЛЕМЕТРИЯ ОБЛАСТИ ПОИСКА", |ui| {
                        for (label, value, accent) in spec.telemetry {
                            telemetry_row(ui, label, value, *accent);
                        }
                    });
                    ui.add_space(4.0);
                    config_card(ui, "СПРАВКА ПО АЛГОРИТМУ", |ui| {
                        ui.spacing_mut().item_spacing.y = 2.0;
                        ui.label(
                            RichText::new(spec.help_title)
                                .size(12.0)
                                .color(INSPECTOR_VALUE)
                                .strong(),
                        );
                        ui.add(
                            egui::Label::new(
                                RichText::new(spec.help_body)
                                    .size(11.5)
                                    .color(INSPECTOR_LABEL),
                            )
                            .wrap()
                            .selectable(true),
                        );
                    });
                });
        });
}

/// Карточка «ПОРЯДОК ДЕЙСТВИЙ // 3 ШАГА»: нумерованные шаги с пояснениями.
pub(super) fn order_steps_card(ui: &mut Ui, title: &str, steps: &[(&str, &str)]) {
    config_card(ui, title, |ui| {
        // Горизонтальная сетка из трёх колонок, как в «ПОИСК ДУБЛИКАТОВ → ВИДЕО»:
        // одинаковые по ширине шаги со стрелками между ними.
        let inner_width = ui.available_width().max(180.0);
        let gap = 6.0_f32;
        let arrow_width = 16.0_f32;
        let arrows = steps.len().saturating_sub(1) as f32;
        let step_width = ((inner_width - arrows * (arrow_width + gap * 2.0))
            / steps.len().max(1) as f32)
            .max(84.0);
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing = vec2(gap, 0.0);
            for (index, (head, body)) in steps.iter().enumerate() {
                ui.vertical(|ui| {
                    ui.set_width(step_width);
                    ui.set_min_width(step_width);
                    let (badge, _) = ui.allocate_exact_size(vec2(22.0, 22.0), Sense::hover());
                    ui.painter().rect_filled(
                        badge,
                        CornerRadius::same(2),
                        Color32::from_rgb(64, 14, 20),
                    );
                    ui.painter().text(
                        badge.center(),
                        Align2::CENTER_CENTER,
                        format!("{}", index + 1),
                        FontId::proportional(12.5),
                        ACCENT_BRIGHT,
                    );
                    ui.add_space(5.0);
                    ui.label(RichText::new(*head).size(12.0).color(WHITE).strong());
                    ui.add_space(2.0);
                    ui.add(egui::Label::new(RichText::new(*body).size(11.0).color(MUTED)).wrap());
                });
                if index + 1 < steps.len() {
                    ui.label(RichText::new("→").size(14.0).color(ACCENT_BRIGHT).strong());
                }
            }
        });
    });
}

/// Прогресс этапа каскада: 0 до `start`, 1 после `end`.
fn steps_cascade_progress(t: f32, start: f32, end: f32) -> f32 {
    ((t - start) / (end - start)).clamp(0.0, 1.0)
}

/// Квадратный бейдж шага с короткой crimson-вспышкой рамки при фиксации.
fn paint_steps_guide_badge(
    painter: &egui::Painter,
    top_left: egui::Pos2,
    number: usize,
    alpha: f32,
    flash: f32,
) {
    let rect = Rect::from_min_size(top_left, vec2(23.0, 23.0));
    painter.rect_filled(
        rect,
        CornerRadius::same(2),
        fx::fade(Color32::from_rgb(32, 17, 22), alpha),
    );
    let flash = flash.clamp(0.0, 1.0);
    let base = [105.0_f32, 28.0, 36.0];
    let hot = [210.0_f32, 40.0, 56.0];
    let border = Color32::from_rgb(
        (base[0] + (hot[0] - base[0]) * flash).round() as u8,
        (base[1] + (hot[1] - base[1]) * flash).round() as u8,
        (base[2] + (hot[2] - base[2]) * flash).round() as u8,
    );
    painter.rect_stroke(
        rect,
        CornerRadius::same(2),
        Stroke::new(1.0 + 0.9 * flash, fx::fade(border, alpha)),
        egui::StrokeKind::Inside,
    );
    painter.text(
        rect.center(),
        Align2::CENTER_CENTER,
        number.to_string(),
        FontId::proportional(13.5),
        fx::fade(Color32::from_rgb(236, 92, 104), alpha),
    );
}

/// Карточка «ПОРЯДОК ДЕЙСТВИЙ // 3 ШАГА» с общим для всех четырёх
/// подвкладок дубликатов каскадом: линия → шаг 1 → стрелка → шаг 2 →
/// стрелка → шаг 3. После 0.85 с не запрашивает перерисовку.
pub(super) fn render_steps_guide_card(
    ui: &mut Ui,
    steps_guide_anim_start: Option<Instant>,
    animations_enabled: bool,
) {
    const STEPS: [&str; 3] = [
        "Выберите диски/папки слева",
        "Настройте фильтры",
        "Запустите сканирование",
    ];
    const DURATION: f32 = 0.85;
    let available_width = ui.available_width();
    let narrow = available_width < 500.0;
    let card_width = available_width.min(590.0);
    let elapsed = if animations_enabled {
        steps_guide_anim_start.map(|start| start.elapsed().as_secs_f32())
    } else {
        None
    };
    // Перерисовка запрашивается строго до 0.85 с, затем каскад статичен.
    let animating = elapsed.is_some_and(|t| t < DURATION);
    if animating {
        ui.ctx().request_repaint();
    }
    let t = elapsed.unwrap_or(DURATION);
    let settled = !animating || t >= DURATION;
    let line_progress = if settled {
        1.0
    } else {
        steps_cascade_progress(t, 0.0, 0.18)
    };
    let step_progress = if settled {
        [1.0; 3]
    } else {
        [
            steps_cascade_progress(t, 0.12, 0.38),
            steps_cascade_progress(t, 0.38, 0.62),
            steps_cascade_progress(t, 0.62, 0.85),
        ]
    };
    let arrow_progress = if settled {
        [1.0; 2]
    } else {
        [
            steps_cascade_progress(t, 0.32, 0.44),
            steps_cascade_progress(t, 0.56, 0.68),
        ]
    };
    let step_offset = [
        (1.0 - fx::ease_out_cubic(step_progress[0])) * 6.0,
        (1.0 - fx::ease_out_cubic(step_progress[1])) * 6.0,
        (1.0 - fx::ease_out_cubic(step_progress[2])) * 6.0,
    ];
    let first_step_flash = if animating {
        (step_progress[0] * std::f32::consts::PI).sin() * 0.65
    } else {
        0.0
    };

    Frame::new()
        .fill(Color32::from_rgba_unmultiplied(18, 18, 22, 238))
        .stroke(Stroke::new(1.0_f32, CARD_BORDER))
        .corner_radius(CornerRadius::same(2))
        .inner_margin(Margin::symmetric(16, 12))
        .show(ui, |ui| {
            let painter = ui.painter().clone();
            let inner_width = (card_width - 32.0).max(160.0);
            ui.set_width(inner_width);
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new("ПОРЯДОК ДЕЙСТВИЙ")
                        .size(12.0)
                        .color(ACCENT_BRIGHT)
                        .strong(),
                );
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.label(RichText::new("3 ШАГА").size(11.5).color(MUTED));
                });
            });
            ui.add_space(5.0);
            let (line_rect, _) =
                ui.allocate_exact_size(vec2(ui.available_width(), 1.0), Sense::hover());
            let line_width = line_rect.width() * line_progress;
            if line_width > 0.0 {
                painter.rect_filled(
                    Rect::from_min_size(line_rect.min, vec2(line_width, 1.0)),
                    CornerRadius::ZERO,
                    CARD_BORDER,
                );
            }
            ui.add_space(9.0);
            let text_font = FontId::proportional(13.5);
            if narrow {
                let text_width = (inner_width - 29.0).max(60.0);
                let text_galleys: Vec<_> = STEPS
                    .iter()
                    .enumerate()
                    .map(|(index, step)| {
                        painter.layout(
                            (*step).to_owned(),
                            text_font.clone(),
                            fx::fade(TEXT, step_progress[index]),
                            text_width,
                        )
                    })
                    .collect();
                let arrow_galleys: Vec<_> = arrow_progress
                    .iter()
                    .map(|progress| {
                        painter.layout_no_wrap(
                            "↓".to_owned(),
                            FontId::proportional(12.8),
                            fx::fade(ACCENT_BRIGHT, *progress),
                        )
                    })
                    .collect();
                let arrow_gap = 3.0;
                let arrow_height = arrow_galleys.first().map_or(0.0, |galley| galley.size().y);
                let mut total_height = 0.0;
                for (index, galley) in text_galleys.iter().enumerate() {
                    total_height += galley.size().y.max(23.0);
                    if index + 1 < text_galleys.len() {
                        total_height += arrow_height + arrow_gap * 2.0;
                    }
                }
                let (block, _) =
                    ui.allocate_exact_size(vec2(inner_width, total_height), Sense::hover());
                let clip = block.intersect(ui.clip_rect());
                let block_painter = painter.with_clip_rect(clip);
                let mut y = block.top();
                for (index, galley) in text_galleys.iter().enumerate() {
                    let row_height = galley.size().y.max(23.0);
                    let offset_y = step_offset[index];
                    paint_steps_guide_badge(
                        &block_painter,
                        pos2(block.left(), y + offset_y),
                        index + 1,
                        step_progress[index],
                        if index == 0 { first_step_flash } else { 0.0 },
                    );
                    block_painter.galley(
                        pos2(
                            block.left() + 27.0,
                            y + (row_height - galley.size().y) * 0.5 + offset_y,
                        ),
                        galley.clone(),
                        fx::fade(TEXT, step_progress[index]),
                    );
                    y += row_height;
                    if index + 1 < text_galleys.len() {
                        y += arrow_gap;
                        if let Some(arrow) = arrow_galleys.get(index) {
                            let alpha = arrow_progress[index];
                            if alpha > 0.002 {
                                let pos = pos2(block.left() + 6.0, y);
                                let reveal = Rect::from_min_size(
                                    pos,
                                    vec2(
                                        arrow.size().x.max(1.0),
                                        (arrow.size().y * alpha).max(0.01),
                                    ),
                                );
                                block_painter
                                    .clone()
                                    .with_clip_rect(reveal.intersect(clip))
                                    .galley(pos, arrow.clone(), fx::fade(ACCENT_BRIGHT, alpha));
                            }
                        }
                        y += arrow_height + arrow_gap;
                    }
                }
            } else {
                let arrow_galleys: Vec<_> = arrow_progress
                    .iter()
                    .map(|progress| {
                        painter.layout_no_wrap(
                            "→".to_owned(),
                            FontId::proportional(15.0),
                            fx::fade(ACCENT_BRIGHT, *progress),
                        )
                    })
                    .collect();
                let arrow_width = arrow_galleys.first().map_or(0.0, |galley| galley.size().x);
                let arrow_slot = arrow_width + 16.0;
                let column_width = ((inner_width - 2.0 * arrow_slot) / 3.0).max(80.0);
                let text_galleys: Vec<_> = STEPS
                    .iter()
                    .enumerate()
                    .map(|(index, step)| {
                        painter.layout(
                            (*step).to_owned(),
                            text_font.clone(),
                            fx::fade(TEXT, step_progress[index]),
                            column_width,
                        )
                    })
                    .collect();
                let text_height = text_galleys
                    .iter()
                    .map(|galley| galley.size().y)
                    .fold(0.0_f32, f32::max);
                let row_height = 23.0 + 7.0 + text_height;
                let total_width = 3.0 * column_width + 2.0 * arrow_slot;
                let (block, _) =
                    ui.allocate_exact_size(vec2(inner_width, row_height), Sense::hover());
                let clip = block.intersect(ui.clip_rect());
                let block_painter = painter.with_clip_rect(clip);
                let start_x = block.left() + ((inner_width - total_width) * 0.5).max(0.0);
                let arrow_height = arrow_galleys.first().map_or(0.0, |galley| galley.size().y);
                for (index, galley) in text_galleys.iter().enumerate() {
                    let x = start_x + index as f32 * (column_width + arrow_slot);
                    let offset_y = step_offset[index];
                    paint_steps_guide_badge(
                        &block_painter,
                        pos2(x, block.top() + offset_y),
                        index + 1,
                        step_progress[index],
                        if index == 0 { first_step_flash } else { 0.0 },
                    );
                    block_painter.galley(
                        pos2(x, block.top() + 30.0 + offset_y),
                        galley.clone(),
                        fx::fade(TEXT, step_progress[index]),
                    );
                    if let Some(arrow) = arrow_galleys.get(index) {
                        let alpha = arrow_progress[index];
                        if alpha > 0.002 {
                            let pos = pos2(
                                x + column_width + (arrow_slot - arrow.size().x) * 0.5,
                                block.top() + (row_height - arrow_height) * 0.5,
                            );
                            let reveal = Rect::from_min_size(
                                pos,
                                vec2((arrow.size().x * alpha).max(0.01), arrow.size().y.max(1.0)),
                            );
                            block_painter
                                .clone()
                                .with_clip_rect(reveal.intersect(clip))
                                .galley(pos, arrow.clone(), fx::fade(ACCENT_BRIGHT, alpha));
                        }
                    }
                }
            }
        });
}

/// Содержимое выбранной строки для общего правого «ИНСПЕКТОРА».
pub(super) struct InspectorDetails {
    pub title: String,
    pub subtitle: String,
    pub rows: Vec<(String, String)>,
}

pub(super) fn draw_inspector_details(ui: &mut Ui, details: &InspectorDetails) {
    ui.add(
        egui::Label::new(
            RichText::new(&details.title)
                .size(13.0)
                .color(WHITE)
                .strong(),
        )
        .truncate(),
    )
    .on_hover_text(&details.title);
    if !details.subtitle.is_empty() {
        ui.add(egui::Label::new(RichText::new(&details.subtitle).size(11.5).color(MUTED)).wrap());
    }
    ui.add_space(3.0);
    for (label, value) in &details.rows {
        ui.label(
            RichText::new(label)
                .size(10.5)
                .color(ACCENT_BRIGHT)
                .strong(),
        );
        // В инспекторе копируемыми должны быть именно пути и имена файлов;
        // остальные строки (тип, размер, дата) остаются обычными подписями.
        let copyable = label.contains("ПУТЬ")
            || label.contains("ОТКУДА")
            || label.contains("КУДА")
            || label.contains("КОРЕНЬ")
            || label.contains("НАЗНАЧЕНИЕ")
            || label.contains("ФАЙЛ")
            || label.contains("ИСТОЧНИК")
            || looks_like_absolute_path(value);
        ui.add(
            egui::Label::new(RichText::new(value).size(11.5).color(TEXT))
                .wrap()
                .selectable(copyable),
        );
        ui.add_space(2.0);
    }
}

fn painter_ticks(ui: &mut Ui, track: Rect, divisions: usize) {
    for tick in 0..=divisions {
        let tx = track.left() + track.width() * tick as f32 / divisions.max(1) as f32;
        ui.painter().line_segment(
            [pos2(tx, track.top() - 2.0), pos2(tx, track.top() - 1.0)],
            Stroke::new(1.0_f32, Color32::from_rgb(74, 74, 88)),
        );
    }
}

fn paint_viewfinder_corners(
    painter: &egui::Painter,
    rect: Rect,
    color: Color32,
    length: f32,
    width: f32,
) {
    let stroke = Stroke::new(width, color);
    let left = rect.left();
    let right = rect.right();
    let top = rect.top();
    let bottom = rect.bottom();
    painter.line_segment([pos2(left, top), pos2(left + length, top)], stroke);
    painter.line_segment([pos2(left, top), pos2(left, top + length)], stroke);
    painter.line_segment([pos2(right, top), pos2(right - length, top)], stroke);
    painter.line_segment([pos2(right, top), pos2(right, top + length)], stroke);
    painter.line_segment([pos2(left, bottom), pos2(left + length, bottom)], stroke);
    painter.line_segment([pos2(left, bottom), pos2(left, bottom - length)], stroke);
    painter.line_segment([pos2(right, bottom), pos2(right - length, bottom)], stroke);
    painter.line_segment([pos2(right, bottom), pos2(right, bottom - length)], stroke);
}

fn paint_pentagram(painter: &egui::Painter, rect: Rect, color: Color32) {
    paint_pentagram_rotating(painter, rect, color, 0.0);
}

/// Пентаграмма с поворотом внутренней звезды; внешнее кольцо остаётся статичным.
fn paint_pentagram_rotating(painter: &egui::Painter, rect: Rect, color: Color32, angle: f32) {
    let center = rect.center();
    let radius = rect.width().min(rect.height()) * 0.46;
    painter.circle_stroke(
        center,
        radius,
        Stroke::new((radius * 0.055).clamp(1.0, 2.2), color),
    );
    let mut points = Vec::with_capacity(5);
    for index in 0..5 {
        let theta =
            -std::f32::consts::FRAC_PI_2 + index as f32 * std::f32::consts::TAU / 5.0 + angle;
        points.push(center + vec2(theta.cos() * radius, theta.sin() * radius));
    }
    for pair in [[0, 2], [2, 4], [4, 1], [1, 3], [3, 0]] {
        painter.line_segment(
            [points[pair[0]], points[pair[1]]],
            Stroke::new((radius * 0.05).clamp(1.0, 2.0), color),
        );
    }
    painter.circle_filled(center, (radius * 0.055).max(1.0), color);
}

/// Полная длительность стартовой заставки «ТАКТИЧЕСКИЙ РАДАР», секунд.
const STARTUP_SPLASH_SECONDS: f64 = 1.45;

/// Палитра стартовой заставки: тёмный обсидиан, белый заголовок,
/// стальной подзаголовок и несколько ступеней тёмно-алого.
const SPLASH_BG: Color32 = Color32::from_rgb(6, 7, 10);
const SPLASH_TITLE: Color32 = Color32::from_rgb(242, 244, 248);
const SPLASH_SUBTITLE: Color32 = Color32::from_rgb(154, 162, 180);
const SPLASH_CRIMSON: Color32 = Color32::from_rgb(229, 9, 20);
const SPLASH_FLARE: Color32 = Color32::from_rgb(255, 42, 60);
const SPLASH_RING_HI: Color32 = Color32::from_rgb(110, 22, 34);
const SPLASH_RING_LO: Color32 = Color32::from_rgb(58, 14, 21);
const SPLASH_SIGIL: Color32 = Color32::from_rgb(142, 24, 36);

// Заставка перенесена в этот файл. Старый векторный API `fx::StartupSplash`
// больше не рисуется, но остаётся частью модуля `fx` до отдельной чистки:
// эти compile-time-ссылки не дают dead-code линту сломать сборку из-за его
// неиспользуемых элементов и ничего не стоят в рантайме.
const _: () = {
    let _ = fx::StartupSplash::new;
    let _ = fx::StartupSplash::start;
    let _ = fx::StartupSplash::skip;
    let _ = fx::StartupSplash::is_pending;
    let _ = fx::StartupSplash::is_active;
    let _ = fx::StartupSplash::is_done;
    let _ = fx::StartupSplash::progress;
    let _ = fx::StartupSplash::advance;
    let _ = fx::StartupSplash::paint;
};

/// Состояние стартовой заставки. Хранит только время старта и признак
/// завершения: фоновых потоков и таймеров нет, поэтому после окончания
/// заставка не создаёт никакой нагрузки и не запрашивает кадры.
struct StartupSplash {
    started: Option<f64>,
    done: bool,
}

impl StartupSplash {
    fn new() -> Self {
        Self {
            started: None,
            done: false,
        }
    }

    fn is_pending(&self) -> bool {
        self.started.is_none() && !self.done
    }

    fn is_active(&self) -> bool {
        self.started.is_some() && !self.done
    }

    fn is_done(&self) -> bool {
        self.done
    }

    fn start(&mut self, now: f64) {
        if self.started.is_none() {
            self.started = Some(now);
        }
    }

    fn skip(&mut self) {
        self.done = true;
    }

    fn advance(&mut self, now: f64) {
        if let Some(started) = self.started {
            if now - started >= STARTUP_SPLASH_SECONDS {
                self.done = true;
            }
        }
    }

    /// Прошедшее время заставки, ограниченное её длительностью.
    fn elapsed(&self, now: f64) -> f32 {
        self.started
            .map(|started| (now - started).clamp(0.0, STARTUP_SPLASH_SECONDS) as f32)
            .unwrap_or(0.0)
    }

    /// Полный кадр заставки: фон, hex-дождь, маски, радар, HUD-рамка,
    /// заголовок, акцентная полоса и подзаголовок.
    fn paint(&self, painter: &egui::Painter, rect: Rect, now: f64) {
        let t = self.elapsed(now);
        // Последние 0.35 с заставка плавно растворяется в основном интерфейсе.
        let fade = 1.0 - splash_ease_out(splash_span(t, 1.10, STARTUP_SPLASH_SECONDS as f32));
        if fade <= 0.001 {
            return;
        }

        painter.rect_filled(rect, CornerRadius::ZERO, splash_alpha(SPLASH_BG, fade));

        let title_font = FontId::monospace(32.0);
        let subtitle_font = FontId::monospace(12.5);
        let hint_font = FontId::monospace(10.5);
        let title_text = "VOID_CLEANER";
        let subtitle_text = "БЕЗОПАСНАЯ ОЧИСТКА // КОНТРОЛЬ МЕДИА";
        let hint_text = "КЛИК ИЛИ КЛАВИША — ПРОПУСТИТЬ";

        // Размеры текстов известны заранее: по ним строятся маски и «плумба».
        let title_size = painter
            .layout_no_wrap(title_text.to_owned(), title_font.clone(), SPLASH_TITLE)
            .size();
        let subtitle_size = painter
            .layout_no_wrap(
                subtitle_text.to_owned(),
                subtitle_font.clone(),
                SPLASH_SUBTITLE,
            )
            .size();
        let hint_size = painter
            .layout_no_wrap(hint_text.to_owned(), hint_font.clone(), SPLASH_SUBTITLE)
            .size();

        // Нижний блок: название, акцентная полоса и подзаголовок по центру.
        let subtitle_center = pos2(
            rect.center().x,
            rect.bottom() - 60.0 - subtitle_size.y * 0.5,
        );
        let bar_y = subtitle_center.y - subtitle_size.y * 0.5 - 12.0;
        let title_center = pos2(rect.center().x, bar_y - 12.0 - title_size.y * 0.5);
        let title_top = title_center.y - title_size.y * 0.5;
        let plate_half = title_size.x.max(subtitle_size.x) * 0.5 + 56.0;
        let plate = Rect::from_min_max(
            pos2(rect.center().x - plate_half, title_top - 26.0),
            pos2(
                rect.center().x + plate_half,
                subtitle_center.y + subtitle_size.y * 0.5 + 16.0,
            ),
        );

        // Центр радара — чуть выше середины окна; радиус зависит от окна
        // и не даёт радару наехать на нижний блок заголовка.
        let center = pos2(rect.center().x, rect.center().y - rect.height() * 0.085);
        let radius = (rect.width().min(rect.height()) * 0.215)
            .clamp(84.0, 188.0)
            .min((title_top - 28.0 - center.y).max(60.0));

        // Подсказка пропуска в правом нижнем углу, с запасом от угловой скобки.
        let hint_anchor = pos2(rect.right() - 42.0, rect.bottom() - 30.0);
        let hint_rect = Rect::from_min_size(
            pos2(hint_anchor.x - hint_size.x, hint_anchor.y - hint_size.y),
            hint_size,
        );

        // 1. Фон: тёмный обсидиан и падающие hex-пары.
        paint_splash_hex_rain(
            painter,
            rect,
            t,
            fade,
            center,
            radius + 34.0,
            &[plate.expand(10.0), hint_rect.expand(10.0)],
        );

        // 2. Маски: радиальная под радаром и мягкие прямоугольные под текстом.
        paint_splash_radial_mask(painter, center, radius + 8.0, radius + 86.0, fade);
        paint_splash_soft_rect(painter, plate, 26.0, fade * 0.97);
        paint_splash_soft_rect(painter, hint_rect.expand(12.0), 12.0, fade * 0.94);

        // 3. Виньетка по верхнему и нижнему краям окна.
        paint_splash_vignette(painter, rect, fade);

        // 4. Радар, HUD-рамка и тактическая подпись над радаром.
        paint_splash_radar(painter, center, radius, t, fade);
        paint_splash_hud_frame(painter, rect, fade);
        paint_splash_header(painter, center, radius, t, fade);

        // 5. Заголовок: появление 0.35–1.45 с, акцентная полоса, подзаголовок.
        let title_p = splash_ease_out(splash_span(t, 0.35, 0.78));
        if title_p > 0.001 {
            let slide = (1.0 - title_p) * 12.0;
            let glow = Rect::from_center_size(
                pos2(rect.center().x, title_center.y + slide),
                vec2(title_size.x + 150.0, title_size.y + 36.0),
            );
            painter.rect_filled(
                glow,
                CornerRadius::same(22),
                splash_alpha(SPLASH_CRIMSON, 0.07 * fade * title_p),
            );
            painter.rect_filled(
                glow.shrink2(vec2(36.0, 10.0)),
                CornerRadius::same(16),
                splash_alpha(SPLASH_CRIMSON, 0.065 * fade * title_p),
            );
            // Тонкая горизонтальная линия-акцент над названием.
            let rule_half = plate_half - 46.0;
            let rule_y = title_top - 15.0 + slide;
            painter.line_segment(
                [
                    pos2(rect.center().x - rule_half, rule_y),
                    pos2(rect.center().x + rule_half, rule_y),
                ],
                Stroke::new(1.0_f32, splash_alpha(SPLASH_CRIMSON, 0.30 * fade * title_p)),
            );
            painter.text(
                pos2(rect.center().x, title_center.y + slide),
                Align2::CENTER_CENTER,
                title_text,
                title_font.clone(),
                splash_alpha(SPLASH_TITLE, 0.99 * fade * title_p),
            );
        }

        // Акцентная полоса-прогресс прямо под названием.
        let bar_p = splash_ease_out(splash_span(t, 0.42, 1.12));
        let bar_half = (title_size.x * 0.5 + 8.0).min(plate_half - 28.0);
        let bar_alpha = fade * splash_ease_out(splash_span(t, 0.35, 0.60));
        if bar_alpha > 0.001 {
            painter.line_segment(
                [
                    pos2(rect.center().x - bar_half, bar_y),
                    pos2(rect.center().x + bar_half, bar_y),
                ],
                Stroke::new(1.0_f32, splash_alpha(SPLASH_RING_HI, 0.55 * bar_alpha)),
            );
            let half = bar_half * bar_p;
            if half > 0.25 {
                painter.line_segment(
                    [
                        pos2(rect.center().x - half, bar_y),
                        pos2(rect.center().x + half, bar_y),
                    ],
                    Stroke::new(5.0_f32, splash_alpha(SPLASH_CRIMSON, 0.13 * bar_alpha)),
                );
                painter.line_segment(
                    [
                        pos2(rect.center().x - half, bar_y),
                        pos2(rect.center().x + half, bar_y),
                    ],
                    Stroke::new(2.0_f32, splash_alpha(SPLASH_CRIMSON, 0.95 * bar_alpha)),
                );
                painter.circle_filled(
                    pos2(rect.center().x + half, bar_y),
                    1.8,
                    splash_alpha(SPLASH_FLARE, bar_alpha),
                );
            }
        }

        // Подзаголовок: чистый серо-стальной текст на маске.
        let sub_p = splash_ease_out(splash_span(t, 0.60, 1.05));
        if sub_p > 0.001 {
            painter.text(
                pos2(subtitle_center.x, subtitle_center.y + (1.0 - sub_p) * 6.0),
                Align2::CENTER_CENTER,
                subtitle_text,
                subtitle_font.clone(),
                splash_alpha(SPLASH_SUBTITLE, 0.96 * fade * sub_p),
            );
        }

        // Подсказка пропуска в правом нижнем углу.
        let hint_p = splash_ease_out(splash_span(t, 0.85, 1.20));
        if hint_p > 0.001 {
            painter.text(
                hint_anchor,
                Align2::RIGHT_BOTTOM,
                hint_text,
                hint_font.clone(),
                splash_alpha(SPLASH_SUBTITLE, 0.72 * fade * hint_p),
            );
        }
    }
}

/// Линейный сегмент таймлайна: 0 до `start`, 1 после `end`.
fn splash_span(t: f32, start: f32, end: f32) -> f32 {
    if end <= start {
        return f32::from(t >= end);
    }
    ((t - start) / (end - start)).clamp(0.0, 1.0)
}

fn splash_ease_out(t: f32) -> f32 {
    let inverse = 1.0 - t.clamp(0.0, 1.0);
    1.0 - inverse * inverse * inverse
}

fn splash_smoothstep(t: f32) -> f32 {
    let t = t.clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

/// Непрозрачный цвет с новой альфой (`0.0..=1.0`).
fn splash_alpha(color: Color32, alpha: f32) -> Color32 {
    Color32::from_rgba_unmultiplied(
        color.r(),
        color.g(),
        color.b(),
        (alpha.clamp(0.0, 1.0) * 255.0).round() as u8,
    )
}

fn splash_rgba(red: u8, green: u8, blue: u8, alpha: f32) -> Color32 {
    Color32::from_rgba_unmultiplied(
        red,
        green,
        blue,
        (alpha.clamp(0.0, 1.0) * 255.0).round() as u8,
    )
}

fn splash_point(center: egui::Pos2, radius: f32, angle: f32) -> egui::Pos2 {
    center + vec2(angle.cos() * radius, angle.sin() * radius)
}

fn splash_hash(mut value: u32) -> u32 {
    value ^= value >> 16;
    value = value.wrapping_mul(0x7FEB_352D);
    value ^= value >> 15;
    value = value.wrapping_mul(0x846C_A68B);
    value ^ (value >> 16)
}

/// Падающие вниз hex-пары `00..FF`: у каждой колонки свой сдвиг, скорость и
/// длина хвоста. Под радаром и текстовыми плашками колонки не рисуются, а
/// мягкие маски поверх дождя полностью скрывают их в этих зонах.
fn paint_splash_hex_rain(
    painter: &egui::Painter,
    rect: Rect,
    t: f32,
    fade: f32,
    radar_center: egui::Pos2,
    radar_clear: f32,
    clear_rects: &[Rect],
) {
    const HEX: [char; 16] = [
        '0', '1', '2', '3', '4', '5', '6', '7', '8', '9', 'A', 'B', 'C', 'D', 'E', 'F',
    ];
    const DIGIT_HEIGHT: f32 = 15.0;
    const COLUMN_WIDTH: f32 = 24.0;

    let columns = (rect.width() / COLUMN_WIDTH).ceil() as u32 + 1;
    let height = rect.height();
    let font = FontId::monospace(11.0);
    let head_alpha = 0.62 * fade;
    let tail_alpha = 0.30 * fade;

    for column in 0..columns {
        let x = rect.left() + 4.0 + column as f32 * COLUMN_WIDTH;
        let seed = splash_hash(column.wrapping_mul(0x9E37_79B9).wrapping_add(0x7F4A_7C15));
        let speed = 62.0 + (seed % 96) as f32;
        let trail = 5 + (seed >> 8) % 6;
        let cycle = height + trail as f32 * DIGIT_HEIGHT + 48.0;
        let phase = ((seed >> 16) % 1024) as f32 / 1024.0 * cycle;
        let head_y = rect.top() - 24.0 + (phase + t * speed) % cycle;

        for step in 0..trail {
            let y = head_y - step as f32 * DIGIT_HEIGHT;
            if y < rect.top() - DIGIT_HEIGHT || y > rect.bottom() {
                continue;
            }
            let position = pos2(x, y);
            if (position - radar_center).length() < radar_clear
                || clear_rects.iter().any(|zone| zone.contains(position))
            {
                continue;
            }
            let tail = 1.0 - step as f32 / trail as f32;
            let alpha = if step == 0 {
                head_alpha
            } else {
                tail_alpha * tail * tail
            };
            if alpha <= 0.004 {
                continue;
            }
            let byte = (splash_hash(
                seed ^ step.wrapping_mul(0x9E37_79B1)
                    ^ ((t * 3.0) as u32).wrapping_mul(0x85EB_CA6B),
            ) & 0xFF) as usize;
            let color = if step == 0 {
                splash_rgba(229, 9, 20, alpha)
            } else {
                splash_rgba(166, 22, 34, alpha)
            };
            painter.text(
                position,
                Align2::LEFT_TOP,
                HEX[(byte >> 4) & 0x0F],
                font.clone(),
                color,
            );
            painter.text(
                pos2(x + 6.6, y),
                Align2::LEFT_TOP,
                HEX[byte & 0x0F],
                font.clone(),
                color,
            );
        }
    }
}

/// Радиальная маска: от полностью непрозрачного `inner` до прозрачного `outer`.
fn paint_splash_radial_mask(
    painter: &egui::Painter,
    center: egui::Pos2,
    inner: f32,
    outer: f32,
    fade: f32,
) {
    const STEPS: usize = 14;
    for step in 1..=STEPS {
        let weight = step as f32 / STEPS as f32;
        let radius = outer - (outer - inner) * weight;
        painter.circle_filled(center, radius, splash_alpha(SPLASH_BG, weight * fade));
    }
}

/// Мягкая прямоугольная маска с пером `feather`: центр непрозрачен, край — нет.
fn paint_splash_soft_rect(painter: &egui::Painter, rect: Rect, feather: f32, fade: f32) {
    const STEPS: usize = 6;
    for step in 1..=STEPS {
        let weight = step as f32 / STEPS as f32;
        let inset = feather * (1.0 - weight);
        painter.rect_filled(
            rect.shrink(inset),
            CornerRadius::same(8),
            splash_alpha(SPLASH_BG, (weight * fade).min(1.0)),
        );
    }
}

/// Виньетка: плавное затемнение к верхней и нижней кромкам окна.
fn paint_splash_vignette(painter: &egui::Painter, rect: Rect, fade: f32) {
    const STEPS: usize = 12;
    const BAND: f32 = 16.0;
    for step in 0..STEPS {
        let weight = 1.0 - step as f32 / STEPS as f32;
        let color = splash_alpha(SPLASH_BG, 0.55 * weight * weight * fade);
        let offset = step as f32 * BAND;
        painter.rect_filled(
            Rect::from_min_size(
                pos2(rect.left(), rect.top() + offset),
                vec2(rect.width(), BAND),
            ),
            CornerRadius::ZERO,
            color,
        );
        painter.rect_filled(
            Rect::from_min_size(
                pos2(rect.left(), rect.bottom() - offset - BAND),
                vec2(rect.width(), BAND),
            ),
            CornerRadius::ZERO,
            color,
        );
    }
}

fn paint_splash_dashed_line(
    painter: &egui::Painter,
    from: egui::Pos2,
    to: egui::Pos2,
    dash: f32,
    gap: f32,
    stroke: Stroke,
) {
    let delta = to - from;
    let length = delta.length();
    if length <= 0.0 {
        return;
    }
    let direction = delta / length;
    let mut covered = 0.0;
    while covered < length {
        let end = (covered + dash).min(length);
        painter.line_segment([from + direction * covered, from + direction * end], stroke);
        covered += dash + gap;
    }
}

fn paint_splash_arc(
    painter: &egui::Painter,
    center: egui::Pos2,
    radius: f32,
    from: f32,
    to: f32,
    color: Color32,
    width: f32,
) {
    const STEPS: usize = 16;
    let mut points = Vec::with_capacity(STEPS + 1);
    for step in 0..=STEPS {
        let angle = from + (to - from) * step as f32 / STEPS as f32;
        points.push(splash_point(center, radius, angle));
    }
    painter.add(Shape::line(points, Stroke::new(width, color)));
}

/// Центральный тактический радар: кольца, перекрестие, 24 деления,
/// пентаграмма, вращающийся луч с веерным следом, четыре цели и ядро.
fn paint_splash_radar(painter: &egui::Painter, center: egui::Pos2, radius: f32, t: f32, fade: f32) {
    use std::f32::consts::{FRAC_PI_2, TAU};

    let reveal = splash_ease_out(splash_span(t, 0.0, 0.28));
    let at = |r: f32, angle: f32| splash_point(center, r, angle);

    // Внешние дуги-«орбиты».
    for index in 0..4 {
        let mid = index as f32 * FRAC_PI_2;
        paint_splash_arc(
            painter,
            center,
            radius * 1.20,
            mid - 0.16,
            mid + 0.16,
            splash_alpha(SPLASH_RING_HI, 0.55 * fade * reveal),
            1.0,
        );
    }

    // 24 тонких деления по 15° вокруг периметра; каждое шестое — длиннее.
    for tick in 0..24 {
        let angle = -FRAC_PI_2 + tick as f32 * TAU / 24.0;
        let major = tick % 6 == 0;
        let (inner, outer) = if major {
            (radius * 1.055, radius * 1.135)
        } else {
            (radius * 1.045, radius * 1.09)
        };
        let color = if major {
            splash_alpha(SPLASH_RING_HI, 0.95 * fade * reveal)
        } else {
            splash_alpha(SPLASH_RING_LO, 0.85 * fade * reveal)
        };
        painter.line_segment(
            [at(inner, angle), at(outer, angle)],
            Stroke::new(if major { 1.4_f32 } else { 1.0_f32 }, color),
        );
    }

    // Три концентрических кольца.
    painter.circle_stroke(
        center,
        radius,
        Stroke::new(1.5_f32, splash_alpha(SPLASH_RING_HI, 0.95 * fade * reveal)),
    );
    painter.circle_stroke(
        center,
        radius * 0.70,
        Stroke::new(1.2_f32, splash_alpha(SPLASH_RING_HI, 0.55 * fade * reveal)),
    );
    painter.circle_stroke(
        center,
        radius * 0.36,
        Stroke::new(1.0_f32, splash_alpha(SPLASH_RING_LO, 0.95 * fade * reveal)),
    );

    // Перекрестие: пунктирные оси север-юг и запад-восток.
    let axis = Stroke::new(1.0_f32, splash_alpha(SPLASH_RING_LO, 0.85 * fade * reveal));
    paint_splash_dashed_line(
        painter,
        pos2(center.x - radius * 0.98, center.y),
        pos2(center.x + radius * 0.98, center.y),
        9.0,
        7.0,
        axis,
    );
    paint_splash_dashed_line(
        painter,
        pos2(center.x, center.y - radius * 0.98),
        pos2(center.x, center.y + radius * 0.98),
        9.0,
        7.0,
        axis,
    );

    // Буквы сторон света чуть внутри кольца.
    for (index, label) in ["N", "E", "S", "W"].iter().enumerate() {
        let angle = -FRAC_PI_2 + index as f32 * FRAC_PI_2;
        painter.text(
            at(radius * 0.93, angle),
            Align2::CENTER_CENTER,
            *label,
            FontId::monospace(8.5),
            splash_alpha(SPLASH_SUBTITLE, 0.55 * fade * reveal),
        );
    }

    // Пентаграмма: плавное появление 0.0–0.35 с.
    let sigil = splash_ease_out(splash_span(t, 0.0, 0.35));
    if sigil > 0.001 {
        let sigil_radius = radius * 0.62;
        let sigil_color = splash_alpha(SPLASH_SIGIL, 0.95 * fade * sigil);
        let mut points = Vec::with_capacity(5);
        for index in 0..5 {
            let angle = -FRAC_PI_2 + index as f32 * TAU / 5.0;
            points.push(at(sigil_radius, angle));
        }
        for pair in [[0, 2], [2, 4], [4, 1], [1, 3], [3, 0]] {
            painter.line_segment(
                [points[pair[0]], points[pair[1]]],
                Stroke::new(1.2_f32, sigil_color),
            );
        }
        painter.circle_stroke(
            center,
            sigil_radius,
            Stroke::new(1.0_f32, splash_alpha(SPLASH_SIGIL, 0.55 * fade * sigil)),
        );
    }

    // Луч радара: полный оборот по часовой стрелке за 0.25–1.15 с.
    let sweep_in = splash_ease_out(splash_span(t, 0.25, 0.33));
    let sweep_out = 1.0 - splash_smoothstep(splash_span(t, 1.15, 1.27));
    let sweep_alpha = fade * sweep_in * sweep_out;
    if sweep_alpha > 0.001 {
        let progress = splash_span(t, 0.25, 1.15);
        let sweep_angle = -FRAC_PI_2 + progress * TAU;
        let trail = 35.0_f32.to_radians();

        // Веерный след ~35°, затухающий от луча к хвосту (alpha 48 → 0).
        let mut mesh = egui::Mesh::default();
        let slices = 14;
        let trail_alpha = 48.0 / 255.0 * sweep_alpha;
        for slice in 0..slices {
            let tail = slice as f32 / slices as f32;
            let head = (slice + 1) as f32 / slices as f32;
            let angle_tail = sweep_angle - trail * (1.0 - tail);
            let angle_head = sweep_angle - trail * (1.0 - head);
            let base = mesh.vertices.len() as u32;
            for (angle, weight) in [(angle_tail, tail), (angle_head, head)] {
                mesh.colored_vertex(
                    at(radius * 0.10, angle),
                    splash_alpha(SPLASH_CRIMSON, trail_alpha * weight * 0.35),
                );
                mesh.colored_vertex(
                    at(radius * 0.99, angle),
                    splash_alpha(SPLASH_CRIMSON, trail_alpha * weight),
                );
            }
            mesh.add_triangle(base, base + 1, base + 2);
            mesh.add_triangle(base + 1, base + 3, base + 2);
        }
        painter.add(Shape::mesh(mesh));

        // Едва заметные радиальные линии внутри следа.
        for (behind, alpha) in [(0.20_f32, 0.10_f32), (0.10_f32, 0.18_f32)] {
            let angle = sweep_angle - behind;
            painter.line_segment(
                [center, at(radius * 0.99, angle)],
                Stroke::new(1.0_f32, splash_alpha(SPLASH_CRIMSON, alpha * sweep_alpha)),
            );
        }

        // Яркий ведущий луч (#E50914, 2 px) и его мягкое свечение.
        for (width, alpha) in [(6.0_f32, 0.10_f32), (3.2_f32, 0.35_f32), (2.0_f32, 1.0_f32)] {
            painter.line_segment(
                [at(radius * 0.04, sweep_angle), at(radius, sweep_angle)],
                Stroke::new(width, splash_alpha(SPLASH_CRIMSON, alpha * sweep_alpha)),
            );
        }
        painter.circle_filled(
            at(radius, sweep_angle),
            2.2,
            splash_alpha(SPLASH_FLARE, sweep_alpha),
        );
    }

    // Четыре цели: вспыхивают, когда луч проходит их азимут, и плавно гаснут.
    let markers = splash_ease_out(splash_span(t, 0.05, 0.30));
    for (degrees, fraction) in [
        (28.0_f32, 0.74_f32),
        (121.0, 0.44),
        (208.0, 0.80),
        (300.0, 0.58),
    ] {
        let angle = degrees.to_radians();
        let position = at(radius * fraction, angle);
        let pulse = 0.5 + 0.5 * (t * 7.0 + degrees).sin();
        painter.circle_filled(
            position,
            2.2,
            splash_alpha(SPLASH_CRIMSON, (0.42 + 0.22 * pulse) * markers * fade),
        );
        painter.circle_stroke(
            position,
            4.8,
            Stroke::new(1.0_f32, splash_alpha(SPLASH_RING_HI, 0.80 * markers * fade)),
        );

        let relative = (degrees + 90.0).rem_euclid(360.0);
        let pass_time = 0.25 + relative / 360.0 * 0.90;
        let since = t - pass_time;
        if since >= 0.0 {
            let flash = (-since * 5.2).exp();
            if flash > 0.01 {
                painter.circle_filled(
                    position,
                    7.5,
                    splash_alpha(SPLASH_FLARE, 0.20 * flash * fade),
                );
                painter.circle_filled(
                    position,
                    3.0 + 0.9 * flash,
                    splash_alpha(SPLASH_FLARE, flash * fade),
                );
            }
            // Крошечное расходящееся микрокольцо после прохода луча.
            let ring_t = (since / 0.40).clamp(0.0, 1.0);
            if ring_t < 1.0 {
                let ring_radius = 4.6 + 13.0 * splash_ease_out(ring_t);
                painter.circle_stroke(
                    position,
                    ring_radius,
                    Stroke::new(
                        1.2_f32,
                        splash_alpha(SPLASH_FLARE, (1.0 - ring_t).powi(2) * 0.90 * fade),
                    ),
                );
            }
        }
    }

    // Ядро и пульсирующее гало на финальном отрезке 1.15–1.45 с.
    let core = splash_ease_out(splash_span(t, 0.0, 0.30)) * fade;
    painter.circle_filled(center, 6.0, splash_alpha(SPLASH_CRIMSON, 0.22 * core));
    painter.circle_filled(center, 3.0, splash_alpha(SPLASH_FLARE, core));
    painter.circle_filled(center, 1.4, splash_alpha(SPLASH_TITLE, core));

    let halo_t = splash_span(t, 1.15, 1.45);
    if halo_t > 0.001 {
        let halo = splash_ease_out(halo_t);
        let wave = 0.5 - 0.5 * (t * 18.0).cos();
        painter.circle_filled(
            center,
            11.0 + 6.0 * wave,
            splash_alpha(SPLASH_CRIMSON, 0.16 * halo * fade * (0.45 + 0.55 * wave)),
        );
        painter.circle_filled(
            center,
            6.0 + 2.0 * wave,
            splash_alpha(SPLASH_CRIMSON, 0.26 * halo * fade),
        );
        painter.circle_stroke(
            center,
            13.0 + 11.0 * halo_t,
            Stroke::new(
                1.0_f32,
                splash_alpha(SPLASH_CRIMSON, (1.0 - halo_t) * 0.55 * fade),
            ),
        );
    }
}

/// Симметричная внешняя HUD-рамка: одинаковый отступ 14 px со всех сторон,
/// скруглённые углы и парные угловые скобки без нижнего обрезания.
fn paint_splash_hud_frame(painter: &egui::Painter, rect: Rect, fade: f32) {
    let hud = rect.shrink(14.0);
    painter.rect_stroke(
        hud,
        CornerRadius::same(16),
        Stroke::new(1.2_f32, splash_alpha(SPLASH_RING_HI, 0.85 * fade)),
        egui::StrokeKind::Inside,
    );
    let accent = Stroke::new(1.6_f32, splash_alpha(SPLASH_CRIMSON, 0.80 * fade));
    for (corner, sx, sy) in [
        (hud.left_top(), 1.0_f32, 1.0_f32),
        (hud.right_top(), -1.0, 1.0),
        (hud.left_bottom(), 1.0, -1.0),
        (hud.right_bottom(), -1.0, -1.0),
    ] {
        let origin = pos2(corner.x + sx * 5.0, corner.y + sy * 5.0);
        let length = 18.0;
        painter.line_segment([origin, pos2(origin.x + sx * length, origin.y)], accent);
        painter.line_segment([origin, pos2(origin.x, origin.y + sy * length)], accent);
    }
}

/// Подпись «ТАКТИЧЕСКИЙ РАДАР» над радарной зоной с тонкими линейками.
fn paint_splash_header(
    painter: &egui::Painter,
    center: egui::Pos2,
    radius: f32,
    t: f32,
    fade: f32,
) {
    let reveal = splash_ease_out(splash_span(t, 0.05, 0.40));
    if reveal <= 0.001 {
        return;
    }
    let color = splash_alpha(SPLASH_SUBTITLE, 0.86 * fade * reveal);
    let galley = painter.layout_no_wrap(
        "ТАКТИЧЕСКИЙ РАДАР".to_owned(),
        FontId::monospace(11.0),
        color,
    );
    let size = galley.size();
    let y = center.y - radius * 1.20 - 26.0;
    let left = center.x - size.x * 0.5;
    painter.galley(pos2(left, y - size.y * 0.5), galley, color);

    let rule = Stroke::new(1.0_f32, splash_alpha(SPLASH_RING_HI, 0.85 * fade * reveal));
    let gap = 14.0;
    let length = 74.0;
    painter.line_segment([pos2(left - gap, y), pos2(left - gap - length, y)], rule);
    painter.line_segment(
        [
            pos2(left + size.x + gap, y),
            pos2(left + size.x + gap + length, y),
        ],
        rule,
    );
    for x in [left - gap - length, left + size.x + gap + length] {
        painter.add(Shape::closed_line(
            vec![
                pos2(x, y - 3.0),
                pos2(x + 3.0, y),
                pos2(x, y + 3.0),
                pos2(x - 3.0, y),
            ],
            Stroke::new(1.0_f32, splash_alpha(SPLASH_CRIMSON, 0.85 * fade * reveal)),
        ));
    }
}

/// Запускает не более двух фоновых генераторов миниатюр строк на вкладку.
fn pump_row_thumb_queue(
    ctx: &egui::Context,
    tx: &Sender<UiMessage>,
    tab: MediaKind,
    cache: &mut RowThumbCache,
) {
    while cache.in_flight < ROW_THUMB_WORKERS {
        let Some(path) = cache.queue.pop_front() else {
            break;
        };
        if !cache.queued.contains(&path) {
            continue;
        }
        cache.in_flight += 1;
        let tx = tx.clone();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let result = crate::winmedia::row_thumbnail(&path, ROW_THUMB_WIDTH, ROW_THUMB_HEIGHT)
                .map(|preview| RowThumbImage {
                    width: preview.width,
                    height: preview.height,
                    rgba: preview.rgba,
                });
            let _ = tx.send(UiMessage::RowThumbReady { tab, path, result });
            ctx.request_repaint();
        });
    }
}

fn paint_row_thumb_placeholder(painter: &egui::Painter, rect: Rect) {
    let dim = Color32::from_rgb(42, 42, 50);
    let line = Stroke::new(1.0_f32, dim);
    painter.rect_stroke(
        rect.shrink(1.0),
        CornerRadius::same(1),
        line,
        egui::StrokeKind::Inside,
    );
    let left = rect.left() + rect.width() * 0.22;
    let right = rect.right() - rect.width() * 0.22;
    let bottom = rect.bottom() - rect.height() * 0.28;
    let top = rect.top() + rect.height() * 0.34;
    let middle = rect.center().x;
    painter.line_segment([pos2(left, bottom), pos2(middle - 3.0, top + 6.0)], line);
    painter.line_segment(
        [
            pos2(middle - 3.0, top + 6.0),
            pos2(middle + 2.0, bottom - 4.0),
        ],
        line,
    );
    painter.line_segment(
        [pos2(middle + 2.0, bottom - 4.0), pos2(right, top + 5.0)],
        line,
    );
    painter.line_segment([pos2(right, top + 5.0), pos2(right, bottom)], line);
    painter.line_segment([pos2(left, bottom), pos2(right, bottom)], line);
    painter.circle_stroke(pos2(left + 5.0, top + 2.0), 2.0, line);
}

/// Место миниатюры 64×48 в строке файла. Запрос ставится в очередь только
/// для строк, пересекающих текущую область прокрутки (viewport кадра).
pub(super) fn row_thumbnail_widget(
    ui: &mut Ui,
    cache: &mut RowThumbCache,
    path: &Path,
    visible: bool,
) {
    let (rect, _) = ui.allocate_exact_size(
        vec2(ROW_THUMB_WIDTH as f32, ROW_THUMB_HEIGHT as f32),
        Sense::hover(),
    );
    ui.painter()
        .rect_filled(rect, CornerRadius::same(2), Color32::from_rgb(18, 18, 22));
    if visible {
        let pending_before = cache.queue.len();
        cache.ensure(path);
        if cache.queue.len() > pending_before {
            ui.ctx().request_repaint();
        }
    }
    let texture = match cache.entries.get(path) {
        Some(RowThumbState::Ready(texture)) => Some(texture.id()),
        _ => None,
    };
    if let Some(texture) = texture {
        ui.painter().image(
            texture,
            rect.shrink(1.0),
            Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)),
            Color32::WHITE,
        );
    } else {
        paint_row_thumb_placeholder(ui.painter(), rect);
    }
    ui.painter().rect_stroke(
        rect,
        CornerRadius::same(2),
        Stroke::new(1.0_f32, Color32::from_rgb(52, 52, 62)),
        egui::StrokeKind::Inside,
    );
}

fn paint_file_shield(painter: &egui::Painter, rect: Rect, color: Color32) {
    let point = |x: f32, y: f32| {
        pos2(
            rect.left() + rect.width() * x,
            rect.top() + rect.height() * y,
        )
    };
    let contour = vec![
        point(0.50, 0.04),
        point(0.92, 0.19),
        point(0.88, 0.58),
        point(0.72, 0.84),
        point(0.50, 0.97),
        point(0.28, 0.84),
        point(0.12, 0.58),
        point(0.08, 0.19),
    ];
    painter.add(Shape::closed_line(contour, Stroke::new(1.25_f32, color)));
    painter.circle_filled(point(0.50, 0.30), 1.3, color);
    painter.line_segment(
        [point(0.50, 0.30), point(0.50, 0.62)],
        Stroke::new(1.25_f32, color),
    );
}

/// Чекбокс строки файла. Для защищённой последней копии рисуется щит 14×14
/// цвета `#666670`; отмеченный чекбокс подсвечивается `#E50914`.
pub(super) fn file_row_checkbox(
    ui: &mut Ui,
    checked: bool,
    protected: bool,
) -> (bool, egui::Response) {
    if protected {
        let (rect, response) = ui.allocate_exact_size(vec2(20.0, 20.0), Sense::hover());
        let shield = Rect::from_center_size(rect.center(), vec2(14.0, 14.0));
        paint_file_shield(ui.painter(), shield, Color32::from_rgb(102, 102, 112));
        return (
            false,
            response.on_hover_text("Последнюю оставшуюся копию удалить нельзя"),
        );
    }
    let (rect, response) = ui.allocate_exact_size(vec2(20.0, 20.0), Sense::click());
    let box_rect = Rect::from_center_size(rect.center(), vec2(15.0, 15.0));
    let hovered = response.hovered();
    let fill = if checked {
        ACCENT_BRIGHT
    } else if hovered {
        Color32::from_rgb(36, 23, 28)
    } else {
        CARD_ALT
    };
    let border = if checked {
        ACCENT_BRIGHT
    } else if hovered {
        ACCENT
    } else {
        BORDER
    };
    let painter = ui.painter();
    painter.rect_filled(box_rect, CornerRadius::same(2), fill);
    painter.rect_stroke(
        box_rect,
        CornerRadius::same(2),
        Stroke::new(1.0_f32, border),
        egui::StrokeKind::Inside,
    );
    if checked {
        let center = box_rect.center();
        painter.add(Shape::line(
            vec![
                pos2(center.x - 3.6, center.y + 0.1),
                pos2(center.x - 1.0, center.y + 2.7),
                pos2(center.x + 4.0, center.y - 2.7),
            ],
            Stroke::new(1.8_f32, WHITE),
        ));
    }
    if hovered {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    (
        if response.clicked() {
            !checked
        } else {
            checked
        },
        response,
    )
}

/// Строгий вертикальный индикатор группы 3×18 px.
pub(super) fn group_accent_indicator(ui: &mut Ui) {
    let (rect, _) = ui.allocate_exact_size(vec2(3.0, 18.0), Sense::hover());
    ui.painter()
        .rect_filled(rect, CornerRadius::ZERO, ACCENT_BRIGHT);
}

/// Анимационное состояние капсулы одной полосы вкладок.
#[derive(Clone, Copy, Default)]
struct TabCapsuleAnim {
    anim_x: f32,
    anim_w: f32,
    ready: bool,
    velocity: f32,
}

/// Геометрия и палитра капсулы: главные вкладки и подвкладки используют один
/// аниматор, различаясь только оттенком, радиусом и алой полосой.
#[derive(Clone, Copy)]
struct TabCapsuleStyle {
    fill_top: Color32,
    fill_bottom: Color32,
    stroke: Color32,
    radius: u8,
    accent_inset: f32,
    accent_height: f32,
    accent_radius: u8,
    tick_len: f32,
}

impl TabCapsuleStyle {
    fn main() -> Self {
        Self {
            fill_top: Color32::from_rgba_unmultiplied(0x26, 0x0A, 0x10, 238),
            fill_bottom: Color32::from_rgba_unmultiplied(0x18, 0x07, 0x0B, 248),
            stroke: Color32::from_rgb(0xB8, 0x18, 0x28),
            radius: 5,
            accent_inset: 1.0,
            accent_height: 2.0,
            accent_radius: 1,
            tick_len: 3.0,
        }
    }

    fn subtab() -> Self {
        Self {
            fill_top: Color32::from_rgba_unmultiplied(0x26, 0x0A, 0x10, 238),
            fill_bottom: Color32::from_rgba_unmultiplied(0x18, 0x07, 0x0B, 248),
            stroke: Color32::from_rgb(0xB8, 0x18, 0x28),
            radius: 3,
            accent_inset: 0.0,
            accent_height: 2.0,
            accent_radius: 0,
            tick_len: 3.0,
        }
    }
}

/// Плавно ведёт капсулу к `target_rect` с кадронезависимым экспоненциальным
/// сглаживанием `1 - exp(-20*dt)` и рисует слоистый HUD-силуэт. Состояние
/// живёт в temp-memory egui, поэтому одинаково работает для главных вкладок и
/// всех полос подвкладок. Пока капсула движется, запрашивает следующий кадр и
/// оставляет затухающий направленный след `#FF1E32`.
fn smooth_tab_capsule(
    ui: &Ui,
    id: egui::Id,
    target_rect: Rect,
    animate: bool,
    style: TabCapsuleStyle,
) -> Rect {
    let ctx = ui.ctx();
    let target_x = target_rect.left();
    let target_w = target_rect.width();
    let mut state = ctx
        .data_mut(|data| data.get_temp::<TabCapsuleAnim>(id))
        .unwrap_or_default();
    if !animate || !state.ready {
        state.anim_x = target_x;
        state.anim_w = target_w;
        state.ready = true;
        state.velocity = 0.0;
    } else {
        let dt = ui.input(|input| input.unstable_dt).clamp(0.001, 0.05);
        // Пружинное экспоненциальное сглаживание: 1 - exp(-20*dt) одинаково
        // для позиции и ширины, поэтому капсула не «щёлкает» и не рвётся.
        let t = 1.0 - (-20.0 * dt).exp();
        let previous_x = state.anim_x;
        let previous_w = state.anim_w;
        state.anim_x = lerp(previous_x, target_x, t);
        state.anim_w = lerp(previous_w, target_w, t);
        let moved = (state.anim_x - previous_x).abs() + (state.anim_w - previous_w).abs();
        state.velocity = moved / dt;
        // Пока есть любое расхождение больше 0.2 px, просим следующий кадр:
        // это даёт 60+ FPS на всех полосах вкладок до полной остановки.
        if (state.anim_x - target_x).abs() > 0.2 || (state.anim_w - target_w).abs() > 0.2 {
            ctx.request_repaint();
        } else {
            state.anim_x = target_x;
            state.anim_w = target_w;
            state.velocity = 0.0;
        }
    }
    let capsule = Rect::from_min_size(
        pos2(state.anim_x, target_rect.top()),
        vec2(state.anim_w, target_rect.height()),
    );
    let motion = state.velocity;
    let remaining_x = target_x - state.anim_x;
    ctx.data_mut(|data| data.insert_temp(id, state));
    let painter = ui.painter();

    // Направленный след: тянется позади движения и гаснет вместе со
    // скоростью. Три слоя дают мягкое растворяющееся продолжение капсулы.
    if motion > 0.5 {
        let intensity = fx::ease_out_quint((motion / 1800.0).clamp(0.0, 1.0));
        let trail_length = 28.0 * intensity;
        for (fraction, alpha) in [
            (0.30_f32, 38.0_f32),
            (0.62_f32, 22.0_f32),
            (1.0_f32, 10.0_f32),
        ] {
            let length = trail_length * fraction;
            let (left, right) = if remaining_x > 0.01 {
                (capsule.left() - length, capsule.right())
            } else {
                (capsule.left(), capsule.right() + length)
            };
            let alpha = (alpha * intensity).round().clamp(0.0, 255.0) as u8;
            if alpha == 0 {
                continue;
            }
            ui.painter().rect_filled(
                Rect::from_min_max(
                    pos2(left, capsule.top() + 2.0),
                    pos2(right, capsule.bottom() - 2.0),
                ),
                CornerRadius::same(style.radius),
                Color32::from_rgba_unmultiplied(0xFF, 0x1E, 0x32, alpha),
            );
        }
    }

    // Слоистая заливка: скруглённая база + вертикальный градиент
    // #260A10 -> #18070B внутри неё. Градиентная полоса отступает на радиус,
    // чтобы не выйти за скруглённые углы.
    painter.rect_filled(capsule, CornerRadius::same(style.radius), style.fill_bottom);
    let inset = style.radius as f32;
    let gradient_rect = Rect::from_min_max(
        pos2(capsule.left() + inset, capsule.top() + 1.0),
        pos2(capsule.right() - inset, capsule.bottom() - 1.0),
    );
    if gradient_rect.width() > 1.0 && gradient_rect.height() > 1.0 {
        let mut mesh = egui::epaint::Mesh::default();
        mesh.colored_vertex(gradient_rect.left_top(), style.fill_top);
        mesh.colored_vertex(gradient_rect.right_top(), style.fill_top);
        mesh.colored_vertex(gradient_rect.left_bottom(), style.fill_bottom);
        mesh.colored_vertex(gradient_rect.right_bottom(), style.fill_bottom);
        mesh.add_triangle(0, 2, 1);
        mesh.add_triangle(1, 2, 3);
        painter.add(Shape::mesh(mesh));
    }
    // Едва заметная внутренняя верхняя кромка — глубина без лишнего шума.
    let sheen_y = capsule.top() + 1.5;
    painter.line_segment(
        [
            pos2(capsule.left() + inset + 2.0, sheen_y),
            pos2(capsule.right() - inset - 2.0, sheen_y),
        ],
        Stroke::new(1.0_f32, Color32::from_rgba_unmultiplied(255, 96, 110, 20)),
    );
    // Чёткая багровая рамка 1.0 px.
    painter.rect_stroke(
        capsule,
        CornerRadius::same(style.radius),
        Stroke::new(1.0_f32, style.stroke),
        egui::StrokeKind::Inside,
    );

    // Нижняя акцентная полоса: яркая #FF1E32 2.0 px с мягким ореолом,
    // обрезанным по силуэту капсулы.
    let accent_rect = Rect::from_min_max(
        pos2(
            capsule.left() + style.accent_inset,
            capsule.bottom() - style.accent_inset - style.accent_height,
        ),
        pos2(
            capsule.right() - style.accent_inset,
            capsule.bottom() - style.accent_inset,
        ),
    );
    let glow_painter = painter.with_clip_rect(capsule);
    glow_painter.rect_filled(
        accent_rect.expand2(vec2(1.0, 3.5)),
        CornerRadius::same(style.accent_radius),
        Color32::from_rgba_unmultiplied(0xFF, 0x1E, 0x32, 18),
    );
    glow_painter.rect_filled(
        accent_rect.expand2(vec2(0.0, 1.8)),
        CornerRadius::same(style.accent_radius),
        Color32::from_rgba_unmultiplied(0xFF, 0x1E, 0x32, 44),
    );
    painter.rect_filled(
        accent_rect,
        CornerRadius::same(style.accent_radius),
        Color32::from_rgb(0xFF, 0x1E, 0x32),
    );

    // HUD-уголки: 3 px L-брекеты в левом верхнем и правом нижнем углах.
    let tick = style.tick_len;
    let tick_stroke = Stroke::new(1.0_f32, Color32::from_rgba_unmultiplied(255, 86, 100, 215));
    let top_left = pos2(capsule.left() + 2.0, capsule.top() + 2.0);
    painter.line_segment([top_left, top_left + vec2(tick, 0.0)], tick_stroke);
    painter.line_segment([top_left, top_left + vec2(0.0, tick)], tick_stroke);
    let bottom_right = pos2(
        capsule.right() - 2.0,
        (capsule.bottom() - style.accent_inset - style.accent_height - 1.5)
            .max(capsule.top() + 3.0),
    );
    painter.line_segment([bottom_right, bottom_right - vec2(tick, 0.0)], tick_stroke);
    painter.line_segment([bottom_right, bottom_right - vec2(0.0, tick)], tick_stroke);
    capsule
}

/// Кликабельная подвкладка второго уровня без выпадающих списков. Капсула
/// активной вкладки рисуется отдельно (`smooth_tab_capsule`), а здесь остаются
/// аллокация, плавно затухающий hover и возврат интенсивности для подписи.
fn subtab_button(
    ui: &mut Ui,
    label: &str,
    selected: bool,
    font_size: f32,
    padding: Vec2,
    animate: bool,
) -> (egui::Response, f32) {
    let galley = ui.painter().layout_no_wrap(
        label.to_owned(),
        FontId::proportional(font_size),
        INSPECTOR_LABEL,
    );
    let width = galley.size().x + padding.x * 2.0;
    let height = CENTER_SUBTAB_ROW_HEIGHT.max(galley.size().y + padding.y * 2.0);
    let (rect, response) = ui.allocate_exact_size(vec2(width, height), Sense::click());
    let hovered = response.hovered() && !selected;
    let hover = if animate {
        ui.ctx()
            .animate_bool_with_time(egui::Id::new(("vd_subtab_hover", label)), hovered, 0.14)
    } else if hovered {
        1.0
    } else {
        0.0
    };
    if hover > 0.001 {
        ui.painter().rect_filled(
            rect,
            CornerRadius::same(2),
            blend_color(SUBTAB_BAR_BG, Color32::from_rgb(22, 22, 28), hover),
        );
        ui.painter().rect_stroke(
            rect,
            CornerRadius::same(2),
            Stroke::new(
                1.0_f32,
                Color32::from_rgba_unmultiplied(135, 22, 34, (90.0 * hover).round() as u8),
            ),
            egui::StrokeKind::Inside,
        );
    }
    if response.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    (response, hover)
}

/// Подпись подвкладки рисуется поверх скользящей капсулы с плавным
/// изменением яркости при наведении.
fn paint_subtab_label(
    painter: &egui::Painter,
    rect: Rect,
    label: &str,
    font_size: f32,
    selected: bool,
    hover: f32,
) {
    let text_color = if selected {
        INSPECTOR_VALUE
    } else {
        blend_color(INSPECTOR_LABEL, INSPECTOR_VALUE, hover)
    };
    let galley = painter.layout_no_wrap(
        label.to_owned(),
        FontId::proportional(font_size),
        text_color,
    );
    painter.galley(
        pos2(
            rect.center().x - galley.size().x / 2.0,
            rect.center().y - galley.size().y / 2.0,
        ),
        galley,
        text_color,
    );
}

/// Ширина кнопки «📊 ДИАГРАММЫ» по той же формуле, что в `charts.rs`.
fn charts_button_width(painter: &egui::Painter) -> f32 {
    let text_width = painter
        .layout_no_wrap("📊 ДИАГРАММЫ".to_owned(), FontId::proportional(10.5), TEXT)
        .size()
        .x;
    (text_width + 52.0).max(134.0)
}

/// Подбирает максимальный кегль и горизонтальные отступы подвкладок так,
/// чтобы все подписи поместились в отведённую область и не наложились на
/// кнопку «ДИАГРАММЫ». Для всех подвкладок кегль и отступы одинаковы.
fn fit_subtab_metrics(
    painter: &egui::Painter,
    tabs: &[(&'static str, AppTab, bool, bool)],
    available_width: f32,
) -> (f32, f32) {
    const FONTS: [f32; 12] = [
        13.5, 13.0, 12.5, 12.0, 11.5, 11.0, 10.5, 10.0, 9.5, 9.0, 8.5, 8.0,
    ];
    const PADS: [f32; 6] = [11.0, 9.0, 7.0, 5.0, 3.0, 2.0];
    const GAP: f32 = 4.0;
    let gaps = GAP * tabs.len().saturating_sub(1) as f32;
    for font_size in FONTS {
        let text_widths: f32 = tabs
            .iter()
            .map(|(label, ..)| {
                painter
                    .layout_no_wrap((*label).to_owned(), FontId::proportional(font_size), TEXT)
                    .size()
                    .x
            })
            .sum();
        for pad in PADS {
            let total = text_widths + (pad * 2.0) * tabs.len() as f32 + gaps;
            if total <= available_width {
                return (font_size, pad);
            }
        }
    }
    (8.0, 2.0)
}

/// Состав второй строки навигации для выбранной главной вкладки.
fn workspace_subtabs(active: AppTab) -> &'static [(&'static str, AppTab, bool, bool)] {
    if active.is_duplicates() {
        &[
            ("ВИДЕО", AppTab::Video, false, false),
            ("ФОТО", AppTab::Photo, false, false),
            ("МУЗЫКА", AppTab::Music, false, false),
            ("ДОКУМЕНТЫ", AppTab::Documents, false, false),
        ]
    } else if active.is_system() {
        &[
            ("УБОРКА ХВОСТОВ", AppTab::Tails, false, false),
            ("БИТЫЕ ФАЙЛЫ", AppTab::BrokenFiles, false, false),
            ("АНАЛИЗ МЕСТА", AppTab::Space, false, false),
            ("ОЧИСТКА МУСОРА", AppTab::System, false, false),
            ("ПРИЗРАКИ APPDATA", AppTab::System, true, false),
            ("МОНИТОР СИСТЕМЫ", AppTab::System, false, true),
        ]
    } else {
        &[
            ("ПО ЦЕЛЕВЫМ ПАПКАМ", AppTab::SortTargets, false, false),
            ("УМНАЯ РАСКЛАДКА", AppTab::SortSmart, false, false),
            ("ПАКЕТНЫЙ РЕНЕЙМЕР", AppTab::SortSmart, true, false),
        ]
    }
}

/// Текст информационной строки для двух режимов сортировки. Для остальных
/// главных разделов подсказка не выводится.
fn sort_mode_hint(tab: AppTab) -> Option<&'static str> {
    match tab {
        AppTab::SortTargets => Some(
            "Ищет на выбранных дисках файлы, подходящие по имени и синонимам к вашим целевым папкам, и предлагает перенести их туда (доступен откат).",
        ),
        AppTab::SortSmart => Some(
            "Автоматически сортирует выбранную папку по категориям, расширениям, дате EXIF или тегам музыки. Перед переносом показывается предпросмотр, есть откат.",
        ),
        _ => None,
    }
}

/// Верхний отступ полосы подвкладок от верха CentralPanel. Один и тот же
/// для «ПОИСКА ДУБЛИКАТОВ», «ОЧИСТКИ СИСТЕМЫ» и «СОРТИРОВКИ».
const CENTER_SUBTAB_TOP_SPACER: f32 = 16.0;
/// Высота строки подвкладок (включая подчёркивание активной вкладки).
const CENTER_SUBTAB_ROW_HEIGHT: f32 = 34.0;
/// Горизонтальный шаг между подвкладками.
const CENTER_SUBTAB_SPACING: f32 = 4.0;
/// Внутренние отступы кнопки подвкладки: `x` — горизонтальный, `y` —
/// минимальный вертикальный (высота строки фиксирована на 34 px).
const SUBTAB_BUTTON_PADDING: Vec2 = Vec2::new(8.0, 5.0);
/// Единый кегль всех шести подвкладок «ОЧИСТКА СИСТЕМЫ» (включая монитор).
const SYSTEM_SUBTAB_FONT_SIZE: f32 = 11.5;

/// Единая верхняя полоса центральной области: подвкладки, правая кнопка
/// «📊 ДИАГРАММЫ», разделитель и подсказка режима. Вызывается первой строкой
/// CentralPanel во всех разделах, поэтому полоса всегда имеет одну и ту же
/// вертикальную и горизонтальную геометрию.
pub(crate) fn render_center_subtab_bar(app: &mut VideoDupesApp, ui: &mut Ui, ctx: &egui::Context) {
    app.show_workspace_tabs(ui, ctx);
}

/// Сводка рабочей области под строкой подвкладок: фиксированная высота,
/// эмблема режима и разделитель `#17171C`. Кнопка диаграмм живёт
/// в верхней полосе центральной панели (`show_workspace_tabs`).
pub(super) fn workspace_header(
    ui: &mut Ui,
    summary: &str,
    details: &str,
    badge: Option<&str>,
    enabled: bool,
) {
    let width = ui.available_width();
    ui.allocate_ui_with_layout(
        vec2(width, 32.0),
        Layout::right_to_left(Align::Center),
        |ui| {
            if let Some(badge) = badge {
                ui.add_space(8.0);
                ui.label(RichText::new(badge).size(12.8).color(ACCENT_BRIGHT));
            }
            ui.add_space(10.0);
            if ui.available_width() > 0.0 {
                ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                    ui.set_clip_rect(ui.clip_rect().intersect(ui.max_rect()));
                    ui.add(
                        egui::Label::new(
                            RichText::new(summary)
                                .size(14.0)
                                .color(if enabled { TEXT } else { MUTED })
                                .strong(),
                        )
                        .truncate(),
                    );
                    if !details.is_empty() && ui.available_width() > 24.0 {
                        ui.add(
                            egui::Label::new(RichText::new(details).size(13.5).color(MUTED))
                                .truncate(),
                        );
                    }
                });
            }
        },
    );
    let (line, _) = ui.allocate_exact_size(vec2(width, 1.0), Sense::hover());
    ui.painter()
        .rect_filled(line, CornerRadius::ZERO, Color32::from_rgb(23, 23, 28));
    ui.add_space(7.0);
}

/// Компактная кликабельная плашка-кнопка: открывает общее модальное окно
/// со списком непрочитанных файлов (путь + причина) и действиями.
pub(super) fn analysis_error_banner(
    ui: &mut Ui,
    failed: usize,
    errors: &[String],
    modal_open: &mut bool,
) {
    if failed == 0 && errors.is_empty() {
        return;
    }
    let count = failed.max(errors.len());
    let label = format!("⚠ Не удалось проанализировать файлов: {count} (показать список)");
    let response = ui.add_sized(
        [ui.available_width(), 30.0],
        egui::Button::new(
            RichText::new(label)
                .size(12.8)
                .color(INSPECTOR_VALUE)
                .strong(),
        )
        .fill(Color32::from_rgb(27, 17, 21))
        .stroke(Stroke::new(1.0_f32, Color32::from_rgb(100, 30, 38)))
        .corner_radius(CornerRadius::same(3)),
    );
    if response
        .on_hover_text("Открыть список файлов с причиной ошибки")
        .clicked()
    {
        *modal_open = true;
    }
    ui.add_space(4.0);
}

fn looks_like_absolute_path(text: &str) -> bool {
    let bytes = text.as_bytes();
    (bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes[2] == b'\\' || bytes[2] == b'/'))
        || text.starts_with(r"\\")
}

/// Делит строку ошибки анализа на путь и причину. Поддерживает форматы
/// «путь: причина» и «путь — причина»; путь распознаётся по абсолютному виду.
fn split_analysis_error(raw: &str) -> Option<(&str, &str)> {
    let separators: Vec<usize> = raw.match_indices(": ").map(|(index, _)| index).collect();
    for &index in separators.iter().rev() {
        let candidate = &raw[..index];
        if looks_like_absolute_path(candidate) {
            return Some((candidate, raw[index + 2..].trim()));
        }
    }
    for separator in [" — ", " – "] {
        if let Some(index) = raw.rfind(separator) {
            let candidate = &raw[..index];
            if looks_like_absolute_path(candidate) {
                return Some((candidate, raw[index + separator.len()..].trim()));
            }
        }
    }
    None
}

/// Извлекает существующий путь из строки ошибки. Проверка ФС выполняется
/// только по клику пользователя, не в потоке отрисовки.
fn resolve_analysis_error_path(raw: &str) -> Option<PathBuf> {
    let separators: Vec<usize> = raw.match_indices(": ").map(|(index, _)| index).collect();
    for &index in separators.iter().rev() {
        let candidate = &raw[..index];
        if looks_like_absolute_path(candidate) && Path::new(candidate).exists() {
            return Some(PathBuf::from(candidate));
        }
    }
    for separator in [" — ", " – "] {
        if let Some(index) = raw.rfind(separator) {
            let candidate = &raw[..index];
            if looks_like_absolute_path(candidate) && Path::new(candidate).exists() {
                return Some(PathBuf::from(candidate));
            }
        }
    }
    None
}

const GIB_F64: f64 = 1024.0 * 1024.0 * 1024.0;

pub(super) fn scan_progress_fraction(progress: Option<&Progress>, stage: u8) -> Option<f32> {
    let progress = progress?;
    if stage <= 1 || stage == 5 {
        return None;
    }
    let total_bytes = progress.total_bytes();
    if total_bytes > 0 {
        return Some((progress.processed_bytes() as f32 / total_bytes as f32).clamp(0.0, 1.0));
    }
    let total_files = progress.total_files();
    if total_files > 0 {
        Some((progress.done_files() as f32 / total_files as f32).clamp(0.0, 1.0))
    } else {
        None
    }
}

fn format_eta(seconds: u64) -> String {
    format!("~{:02} мин {:02} сек", seconds / 60, seconds % 60)
}

/// Строка телеметрии прогресса для этапов обхода, хеширования и анализа.
pub(super) fn scan_progress_telemetry(progress: Option<&Progress>, stage: u8) -> String {
    if stage == 1 {
        let found = progress.map_or(0, Progress::found_videos);
        let bytes = progress.map_or(0, Progress::processed_bytes);
        return format!(
            "ОБХОД КАТАЛОГОВ // НАЙДЕНО: {found} файлов ({:.2} ГБ)",
            bytes as f64 / GIB_F64
        );
    }
    if !(2..=4).contains(&stage) {
        return String::from("…");
    }
    let Some(progress) = progress else {
        return String::from("…");
    };
    let percent = scan_progress_fraction(Some(progress), stage).unwrap_or(0.0) * 100.0;
    let total_bytes = progress.total_bytes();
    let volume = if total_bytes > 0 {
        format!(
            "ОБЪЁМ: {:.2} / {:.2} ГБ ({percent:.1}%)",
            progress.processed_bytes() as f64 / GIB_F64,
            total_bytes as f64 / GIB_F64
        )
    } else {
        format!("ОБЪЁМ: — / — ГБ ({percent:.1}%)")
    };
    let speed = progress.speed_bytes_per_sec();
    let speed_text = if speed > 0.5 {
        format!("{:.1} МБ/с", speed / (1024.0 * 1024.0))
    } else {
        String::from("— МБ/с")
    };
    let eta = progress
        .eta_seconds()
        .map(format_eta)
        .unwrap_or_else(|| String::from("—"));
    format!("{volume} // СКОРОСТЬ: {speed_text} // ОСТАЛОСЬ: {eta}")
}

fn paint_knife(painter: &egui::Painter, rect: Rect, color: Color32) {
    let point = |x: f32, y: f32| {
        pos2(
            rect.left() + rect.width() * x,
            rect.top() + rect.height() * y,
        )
    };
    let blade = vec![
        point(0.82, 0.06),
        point(0.94, 0.18),
        point(0.40, 0.72),
        point(0.25, 0.68),
    ];
    let handle = vec![
        point(0.24, 0.68),
        point(0.36, 0.74),
        point(0.20, 0.95),
        point(0.05, 0.86),
    ];
    let guard = vec![
        point(0.20, 0.70),
        point(0.31, 0.61),
        point(0.39, 0.69),
        point(0.29, 0.78),
    ];
    painter.add(Shape::convex_polygon(blade, color, Stroke::NONE));
    painter.add(Shape::convex_polygon(handle, color, Stroke::NONE));
    painter.add(Shape::convex_polygon(guard, color, Stroke::NONE));
}

/// Масштабная линейка по нижнему краю рамки предпросмотра.
fn paint_preview_ruler(painter: &egui::Painter, rect: Rect) {
    let inner = rect.shrink(1.5);
    if inner.width() < 60.0 {
        return;
    }
    let band = Rect::from_min_max(
        pos2(inner.left(), inner.bottom() - 24.0),
        inner.right_bottom(),
    );
    painter.rect_filled(
        band,
        CornerRadius::ZERO,
        Color32::from_rgba_unmultiplied(8, 8, 12, 208),
    );
    painter.line_segment(
        [band.left_top(), band.right_top()],
        Stroke::new(1.0_f32, Color32::from_rgb(48, 33, 39)),
    );
    let baseline_y = band.bottom() - 8.0;
    painter.line_segment(
        [
            pos2(band.left() + 5.0, baseline_y),
            pos2(band.right() - 5.0, baseline_y),
        ],
        Stroke::new(1.0_f32, Color32::from_rgb(128, 98, 105)),
    );
    let usable = band.width() - 10.0;
    let start = band.left() + 5.0;
    let mut index = 0_usize;
    while (index as f32) * 8.0 <= usable {
        let x = start + index as f32 * 8.0;
        let major = index % 5 == 0;
        painter.line_segment(
            [
                pos2(x, baseline_y),
                pos2(x, baseline_y - if major { 6.0 } else { 3.0 }),
            ],
            Stroke::new(
                if major { 1.1_f32 } else { 0.8_f32 },
                if major {
                    Color32::from_rgb(196, 150, 158)
                } else {
                    Color32::from_rgb(110, 86, 94)
                },
            ),
        );
        index += 1;
    }
    for (fraction, label) in [
        (0.0_f32, "0"),
        (0.25, "25"),
        (0.5, "50"),
        (0.75, "75"),
        (1.0, "100"),
    ] {
        let x = start + usable * fraction;
        let anchor = if fraction <= 0.0 {
            Align2::LEFT_CENTER
        } else if fraction >= 1.0 {
            Align2::RIGHT_CENTER
        } else {
            Align2::CENTER_CENTER
        };
        painter.text(
            pos2(x, band.top() + 8.0),
            anchor,
            label,
            FontId::monospace(9.5),
            Color32::from_rgb(190, 158, 166),
        );
    }
}

/// L-образные засечки, бейдж формата/разрешения и линейка поверх кадра.
fn paint_preview_chrome(painter: &egui::Painter, rect: Rect, badge: Option<&str>) {
    let painter = painter.with_clip_rect(rect);
    paint_viewfinder_corners(&painter, rect.shrink(7.0), ACCENT_BRIGHT, 16.0, 2.0);
    paint_preview_ruler(&painter, rect);
    if let Some(badge) = badge.filter(|text| !text.is_empty()) {
        let galley = painter.layout_no_wrap(
            badge.to_owned(),
            FontId::proportional(11.5),
            Color32::from_rgb(245, 240, 242),
        );
        let inset = 9.0;
        let max_width = (rect.width() - inset * 2.0).max(40.0);
        let badge_rect = Rect::from_min_size(
            pos2(rect.left() + inset, rect.top() + inset),
            vec2((galley.size().x + 18.0).min(max_width), 21.0),
        );
        painter.rect_filled(
            badge_rect,
            CornerRadius::ZERO,
            Color32::from_rgba_unmultiplied(9, 9, 13, 228),
        );
        painter.rect_stroke(
            badge_rect,
            CornerRadius::ZERO,
            Stroke::new(1.0_f32, fx::blood(0.78)),
            egui::StrokeKind::Inside,
        );
        painter.rect_filled(
            Rect::from_min_size(badge_rect.min, vec2(3.0, badge_rect.height())),
            CornerRadius::ZERO,
            ACCENT_BRIGHT,
        );
        painter.galley(
            pos2(
                badge_rect.left() + 9.0,
                badge_rect.center().y - galley.size().y / 2.0,
            ),
            galley,
            Color32::from_rgb(245, 240, 242),
        );
    }
}

/// Итоговый баннер после удаления: счётчик плавно накручивается от нуля.
fn draw_freed_banner(ui: &mut Ui, animation: &FreedAnimation, now: f64) {
    let elapsed = (now - animation.started).max(0.0) as f32;
    let alpha = fx::freed_banner_alpha(elapsed);
    if alpha <= 0.002 {
        return;
    }
    let counted = fx::freed_count_bytes(elapsed, animation.bytes);
    let counted_text = format_size(counted);
    let ratio = if animation.bytes > 0 {
        (counted as f64 / animation.bytes as f64).clamp(0.0, 1.0) as f32
    } else {
        0.0
    };
    let details = format!(
        "ФАЙЛОВ: {}  //  В КОРЗИНУ: {}  //  БЕЗВОЗВРАТНО: {}",
        animation.files,
        format_size(animation.trashed_bytes),
        format_size(animation.freed_bytes)
    );
    let note = if animation.trashed_bytes > 0 {
        "Место из корзины освободится после её очистки."
    } else {
        "Файлы удалены безвозвратно."
    };
    ui.scope(|ui| {
        ui.set_opacity(alpha);
        Frame::new()
            .fill(Color32::from_rgb(30, 16, 20))
            .stroke(Stroke::new(1.0_f32, fx::blood(0.65)))
            .corner_radius(CornerRadius::ZERO)
            .inner_margin(Margin::symmetric(14, 10))
            .show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                ui.horizontal(|ui| {
                    let (icon_rect, _) = ui.allocate_exact_size(vec2(38.0, 38.0), Sense::hover());
                    paint_knife(ui.painter(), icon_rect.shrink(2.0), ACCENT_BRIGHT);
                    ui.vertical(|ui| {
                        ui.label(
                            RichText::new("ОСВОБОЖДЕНО ОТ ДУБЛИКАТОВ")
                                .size(12.8)
                                .color(ACCENT_BRIGHT)
                                .strong(),
                        );
                        ui.label(RichText::new(note).size(12.0).color(MUTED));
                    });
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.label(
                            RichText::new(&counted_text)
                                .size(27.0)
                                .color(WHITE)
                                .strong(),
                        );
                    });
                });
                ui.add(egui::Label::new(RichText::new(details).size(12.0).color(MUTED)).wrap());
                ui.add_space(4.0);
                let width = ui.available_width();
                let (bar, _) = ui.allocate_exact_size(vec2(width, 2.0), Sense::hover());
                ui.painter().rect_filled(bar, CornerRadius::ZERO, CARD_ALT);
                ui.painter().rect_filled(
                    Rect::from_min_size(bar.min, vec2(bar.width() * ratio, 2.0)),
                    CornerRadius::ZERO,
                    ACCENT_BRIGHT,
                );
            });
    });
}

fn preview_thumb(ui: &mut Ui, state: Option<&PreviewState>, size: Vec2) {
    match state {
        Some(PreviewState::Ready { texture, .. }) => {
            let response = ui.add(egui::Image::new((texture.id(), size)).fit_to_exact_size(size));
            ui.painter().rect_stroke(
                response.rect,
                CornerRadius::ZERO,
                Stroke::new(1.0_f32, BORDER),
                egui::StrokeKind::Inside,
            );
        }
        _ => {
            let (rect, _) = ui.allocate_exact_size(size, Sense::hover());
            ui.painter().rect_filled(rect, CornerRadius::ZERO, BG);
            ui.painter().rect_stroke(
                rect,
                CornerRadius::ZERO,
                Stroke::new(1.0_f32, BORDER),
                egui::StrokeKind::Inside,
            );
            let text = match state {
                Some(PreviewState::Failed(_)) => "НЕТ КАДРА",
                _ => "ЗАГРУЗКА…",
            };
            ui.painter().text(
                rect.center(),
                egui::Align2::CENTER_CENTER,
                text,
                FontId::proportional(12.0),
                MUTED,
            );
        }
    }
}

fn install_fonts(ctx: &egui::Context) {
    let mut fonts = FontDefinitions::default();
    let system_fonts = [
        ("segoe-ui", r"C:\Windows\Fonts\segoeui.ttf", true),
        ("segoe-ui-symbol", r"C:\Windows\Fonts\seguisym.ttf", false),
        ("segoe-ui-emoji", r"C:\Windows\Fonts\seguiemj.ttf", false),
        ("consolas", r"C:\Windows\Fonts\consola.ttf", false),
    ];
    for (name, path, first) in system_fonts {
        if let Ok(bytes) = fs::read(path) {
            fonts
                .font_data
                .insert(name.to_owned(), Arc::new(FontData::from_owned(bytes)));
            for family in [FontFamily::Proportional, FontFamily::Monospace] {
                if let Some(list) = fonts.families.get_mut(&family) {
                    if first {
                        list.insert(0, name.to_owned());
                    } else {
                        list.push(name.to_owned());
                    }
                }
            }
        }
    }
    ctx.set_fonts(fonts);
}

fn apply_theme(ctx: &egui::Context) {
    let mut style = (*ctx.style()).clone();
    style.visuals = egui::Visuals::dark();
    // Декоративные заголовки, подписи, бейджи и кнопки не должны выделяться
    // синим при перетаскивании окна. Копируемый текст (пути, ошибки, справка)
    // включает выделение точечно через `Label::selectable(true)`.
    style.interaction.selectable_labels = false;
    let visuals = &mut style.visuals;
    visuals.panel_fill = BG;
    visuals.window_fill = CARD;
    visuals.extreme_bg_color = Color32::from_rgb(8, 8, 10);
    visuals.faint_bg_color = CARD_ALT;
    visuals.window_stroke = Stroke::new(1.0_f32, BORDER);
    visuals.window_corner_radius = CornerRadius::ZERO;
    visuals.menu_corner_radius = CornerRadius::ZERO;
    visuals.selection.bg_fill = Color32::from_rgb(85, 22, 28);
    visuals.selection.stroke = Stroke::new(1.0_f32, ACCENT_BRIGHT);
    visuals.widgets.noninteractive.bg_fill = CARD;
    visuals.widgets.noninteractive.weak_bg_fill = CARD;
    visuals.widgets.noninteractive.bg_stroke = Stroke::new(1.0_f32, BORDER);
    visuals.widgets.noninteractive.fg_stroke = Stroke::new(1.0_f32, TEXT);
    visuals.widgets.noninteractive.corner_radius = CornerRadius::ZERO;
    visuals.widgets.inactive.bg_fill = CARD_ALT;
    visuals.widgets.inactive.weak_bg_fill = CARD_ALT;
    visuals.widgets.inactive.bg_stroke = Stroke::new(1.0_f32, BORDER);
    visuals.widgets.inactive.fg_stroke = Stroke::new(1.0_f32, TEXT);
    visuals.widgets.inactive.corner_radius = CornerRadius::ZERO;
    visuals.widgets.hovered.bg_fill = Color32::from_rgb(60, 24, 29);
    visuals.widgets.hovered.weak_bg_fill = Color32::from_rgb(50, 24, 28);
    visuals.widgets.hovered.bg_stroke = Stroke::new(1.0_f32, ACCENT_BRIGHT);
    visuals.widgets.hovered.fg_stroke = Stroke::new(1.0_f32, WHITE);
    visuals.widgets.hovered.corner_radius = CornerRadius::ZERO;
    visuals.widgets.active.bg_fill = ACCENT;
    visuals.widgets.active.weak_bg_fill = ACCENT;
    visuals.widgets.active.bg_stroke = Stroke::new(1.0_f32, ACCENT_BRIGHT);
    visuals.widgets.active.fg_stroke = Stroke::new(1.0_f32, WHITE);
    visuals.widgets.active.corner_radius = CornerRadius::ZERO;
    style.spacing.item_spacing = vec2(8.0, 6.0);
    style.spacing.button_padding = vec2(10.0, 5.0);
    style.spacing.interact_size.y = 24.0;
    configure_scroll_style(&mut style);
    // Глобальная типографика: вторичные подписи не меньше 12 pt, основной
    // текст 14.5 pt, заголовки 18 pt, моноширинный 13 pt.
    style.text_styles = [
        (TextStyle::Small, FontId::proportional(13.5)),
        (TextStyle::Body, FontId::proportional(14.5)),
        (TextStyle::Button, FontId::proportional(14.5)),
        (TextStyle::Heading, FontId::proportional(18.0)),
        (TextStyle::Monospace, FontId::monospace(14.5)),
    ]
    .into();
    ctx.set_style(style);
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;
    use std::path::PathBuf;
    use std::time::{Duration, UNIX_EPOCH};

    use super::*;

    use super::inspector::{CompareCard, compare_winners, comparison_card, comparison_pair};
    use super::review::draw_review_animation_card;
    use super::video_gui::group_matches_search;

    #[test]
    fn smart_ui_scale_normalizes_high_dpi_and_honors_manual_percent() {
        let close = |left: f32, right: f32| (left - right).abs() < 1e-4;
        // 100% мониторы остаются нативными.
        assert!(close(smart_ui_pixels_per_point(1.0, 0), 1.0));
        // 125% → ~111.25%, 150% → ~122.5%, 175% → ~133.75%.
        assert!(close(smart_ui_pixels_per_point(1.25, 0), 1.1125));
        assert!(close(smart_ui_pixels_per_point(1.5, 0), 1.225));
        assert!(close(smart_ui_pixels_per_point(1.75, 0), 1.3375));
        // Ручные значения задают точный процент.
        for percent in [90u16, 100, 110, 120] {
            assert!(close(
                smart_ui_pixels_per_point(1.5, percent),
                percent as f32 / 100.0
            ));
        }
        // Защитные границы и некорректный вход.
        assert!(close(smart_ui_pixels_per_point(3.0, 0), 1.65));
        assert!(close(smart_ui_pixels_per_point(0.5, 0), 0.85));
        assert!(close(smart_ui_pixels_per_point(f32::NAN, 0), 1.0));
        assert!(close(smart_ui_pixels_per_point(1.0, 200), 1.65));
        // zoom_factor вместе с нативным DPI даёт тот же effective_ppp.
        assert!(close(smart_ui_zoom_factor(1.25, 0), 1.1125 / 1.25));
        assert!(close(smart_ui_zoom_factor(1.5, 110), 1.1 / 1.5));
    }

    fn test_file(
        name: &str,
        size: u64,
        modified: u64,
        width: u32,
        height: u32,
        bitrate: u64,
    ) -> GuiFile {
        GuiFile {
            info: FileInfo {
                path: PathBuf::from(format!(r"C:\video\{name}")),
                size,
                modified: UNIX_EPOCH + Duration::from_secs(modified),
            },
            meta: Some(VideoMeta {
                duration_sec: 30.0,
                width,
                height,
                codec: "h264".to_string(),
                bitrate,
            }),
        }
    }

    fn test_group(kind: GroupKind, files: Vec<GuiFile>, selected: &[usize]) -> GuiGroup {
        let mut group = GuiGroup::from_files(kind, files, None);
        group.selected = selected.iter().copied().collect::<HashSet<_>>();
        group
    }

    fn similar_group(selected: &[usize]) -> GuiGroup {
        test_group(
            GroupKind::Similar,
            vec![
                test_file("low.mp4", 100, 10, 640, 360, 500_000),
                test_file("medium.mp4", 200, 20, 1280, 720, 1_500_000),
                test_file("high.mp4", 300, 30, 1920, 1080, 3_000_000),
            ],
            selected,
        )
    }

    pub(super) fn empty_test_app() -> VideoDupesApp {
        super::demo_app()
    }

    #[test]
    fn window_icon_is_decoded_from_embedded_ico() {
        let icon = window_icon().expect("embedded application icon should decode");
        assert_eq!((icon.width, icon.height), (256, 256));
        assert_eq!(icon.rgba.len(), 256 * 256 * 4);
    }

    #[test]
    fn similar_comparison_pairs_best_original_with_duplicate() {
        let marked = similar_group(&[2]);
        // Досматриваем отмеченный дубликат: слева — лучшая оставшаяся копия.
        assert_eq!(comparison_pair(&marked, 2), Some((1, 2)));
        // Досматриваем оригинал: он остаётся слева, справа — выбранный дубликат.
        assert_eq!(comparison_pair(&marked, 1), Some((1, 2)));
        // Досматриваем ещё одну остающуюся копию — сравниваем её с отмеченной.
        assert_eq!(comparison_pair(&marked, 0), Some((0, 2)));

        let unmarked = similar_group(&[]);
        // Без отметок оригиналом считается лучшее качество.
        assert_eq!(comparison_pair(&unmarked, 0), Some((2, 0)));
        // Если выбран сам оригинал, справа — самая слабая альтернатива.
        assert_eq!(comparison_pair(&unmarked, 2), Some((2, 0)));
    }

    #[test]
    fn exact_comparison_keeps_oldest_remaining_copy() {
        let files = vec![
            test_file("old.mp4", 100, 100, 1920, 1080, 2_000_000),
            test_file("middle.mp4", 100, 200, 1920, 1080, 2_000_000),
            test_file("new.mp4", 100, 300, 1920, 1080, 2_000_000),
        ];
        let marked = test_group(GroupKind::Exact, files.clone(), &[0]);
        assert_eq!(comparison_pair(&marked, 0), Some((1, 0)));
        assert_eq!(comparison_pair(&marked, 1), Some((1, 0)));
        let unmarked = test_group(GroupKind::Exact, files, &[]);
        assert_eq!(comparison_pair(&unmarked, 1), Some((0, 1)));
        assert_eq!(comparison_pair(&unmarked, 0), Some((0, 1)));
    }

    #[test]
    fn comparison_pairs_need_at_least_two_files() {
        let single = test_group(
            GroupKind::Similar,
            vec![test_file("only.mp4", 100, 10, 1280, 720, 1_000_000)],
            &[],
        );
        assert_eq!(comparison_pair(&single, 0), None);
        let group = similar_group(&[]);
        assert_eq!(comparison_pair(&group, 99), None);
    }

    #[test]
    fn comparison_highlights_only_strictly_higher_known_metrics() {
        let full_hd = VideoMeta {
            duration_sec: 30.0,
            width: 1920,
            height: 1080,
            codec: "h264".to_string(),
            bitrate: 4_000_000,
        };
        let hd = VideoMeta {
            width: 1280,
            height: 720,
            bitrate: 2_000_000,
            ..full_hd.clone()
        };

        let left_better = compare_winners(Some(&full_hd), 2_000, Some(&hd), 1_000);
        assert_eq!(left_better.resolution, Some(MetricSide::Left));
        assert_eq!(left_better.bitrate, Some(MetricSide::Left));
        assert_eq!(left_better.size, Some(MetricSide::Left));

        let right_better = compare_winners(Some(&hd), 500, Some(&full_hd), 1_000);
        assert_eq!(right_better.resolution, Some(MetricSide::Right));
        assert_eq!(right_better.bitrate, Some(MetricSide::Right));
        assert_eq!(right_better.size, Some(MetricSide::Right));

        let equal = compare_winners(Some(&full_hd), 2_000, Some(&full_hd), 2_000);
        assert_eq!(equal, CompareWinners::default());

        // Если метаданные ещё не загрузились, разрешение и битрейт не подсвечиваются.
        let missing = compare_winners(None, 100, Some(&full_hd), 200);
        assert_eq!(missing.resolution, None);
        assert_eq!(missing.bitrate, None);
        assert_eq!(missing.size, Some(MetricSide::Right));

        let unknown_bitrate = VideoMeta {
            bitrate: 0,
            ..hd.clone()
        };
        let unknown = compare_winners(Some(&unknown_bitrate), 100, Some(&hd), 100);
        assert_eq!(unknown.bitrate, None);
        assert_eq!(unknown.size, None);
    }

    #[test]
    fn delayed_report_finishes_only_after_review_blade_and_starts_counter() {
        let mut app = empty_test_app();
        let group = similar_group(&[0]);
        let removed_path = group.files[0].info.path.clone();
        app.result = Some(ScanModel {
            mode: SearchMode::Similar,
            groups: vec![group],
            scanned_videos: 2,
            failed_analysis: 0,
            analysis_errors: Vec::new(),
            notice: None,
        });
        app.review_open = true;
        app.deleting = true;
        app.review_finish = Some(ReviewFinishAnimation {
            started: 10.0,
            total_cards: 1,
        });

        let report = DeleteReport {
            removed: HashSet::from([removed_path.clone()]),
            stats: DeleteStats {
                deleted_files: 1,
                trashed_files: 1,
                trashed_bytes: 100,
                ..DeleteStats::default()
            },
            messages: Vec::new(),
        };
        app.tx
            .send(UiMessage::DeleteFinished(report))
            .expect("test channel is open");
        app.receive_messages(&egui::Context::default());

        // Файл уже удалён, но окно ревью ждёт завершения анимации.
        assert!(app.review_finish.is_some());
        assert!(app.review_open);
        assert!(app.deleting);
        assert!(app.pending_delete_report.is_some());
        assert!(app.freed_animation.is_none());
        assert_eq!(app.result.as_ref().unwrap().groups[0].files.len(), 3);

        app.advance_animations(10.0 + f64::from(REVIEW_FINISH_SECONDS) - 0.02);
        assert!(app.review_finish.is_some());
        assert!(app.deleting);

        let finished_at = 10.0 + f64::from(REVIEW_FINISH_SECONDS) + 0.01;
        app.advance_animations(finished_at);
        assert!(app.review_finish.is_none());
        assert!(!app.review_open);
        assert!(!app.deleting);
        assert!(app.pending_delete_report.is_none());
        let remaining = &app.result.as_ref().unwrap().groups[0];
        assert_eq!(remaining.files.len(), 2);
        assert!(
            remaining
                .files
                .iter()
                .all(|file| file.info.path != removed_path)
        );
        let freed = app.freed_animation.expect("freed counter should start");
        assert_eq!(freed.bytes, 100);
        assert_eq!(freed.started, finished_at);
        assert_eq!(freed.files, 1);
        assert_eq!(freed.trashed_bytes, 100);

        // Баннер исчезает после удержания итога.
        app.advance_animations(finished_at + f64::from(FREED_BANNER_SECONDS) + 0.01);
        assert!(app.freed_animation.is_none());
        assert!(!app.has_active_animation(finished_at + 5.0));
    }

    #[test]
    fn comparison_cards_banner_and_review_cards_render_headlessly() {
        let ctx = egui::Context::default();
        let left = test_file("original.mp4", 5_000, 10, 1920, 1080, 5_000_000);
        let right = test_file("copy.mp4", 1_000, 20, 1280, 720, 1_000_000);
        let left_meta = left.meta.as_ref();
        let right_meta = right.meta.as_ref();
        let winners = compare_winners(left_meta, left.info.size, right_meta, right.info.size);
        let banner = FreedAnimation {
            started: 0.0,
            bytes: 1_500_000,
            files: 2,
            trashed_bytes: 1_000_000,
            freed_bytes: 500_000,
        };
        let raw = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(1024.0, 900.0))),
            time: Some(0.6),
            ..egui::RawInput::default()
        };
        let output = ctx.run(raw, |ctx| {
            egui::CentralPanel::default()
                .frame(Frame::new().fill(BG))
                .show(ctx, |ui| {
                    ui.set_width(510.0);
                    ui.columns(2, |columns| {
                        comparison_card(
                            &mut columns[0],
                            CompareCard {
                                role: "ОРИГИНАЛ",
                                status: "ОСТАЁТСЯ В ГРУППЕ",
                                status_color: MUTED,
                                file: &left,
                                meta: left_meta,
                                preview: None,
                                inspected: true,
                                winner_resolution: winners.resolution == Some(MetricSide::Left),
                                winner_bitrate: winners.bitrate == Some(MetricSide::Left),
                                winner_size: winners.size == Some(MetricSide::Left),
                            },
                        );
                        comparison_card(
                            &mut columns[1],
                            CompareCard {
                                role: "ДУБЛИКАТ",
                                status: "К УДАЛЕНИЮ",
                                status_color: ACCENT_BRIGHT,
                                file: &right,
                                meta: right_meta,
                                preview: None,
                                inspected: false,
                                winner_resolution: winners.resolution == Some(MetricSide::Right),
                                winner_bitrate: winners.bitrate == Some(MetricSide::Right),
                                winner_size: winners.size == Some(MetricSide::Right),
                            },
                        );
                    });
                    draw_freed_banner(ui, &banner, 0.6);
                    let timing = fx::review_card_timing(0.45, 0, 2);
                    draw_review_animation_card(ui, 0, GroupKind::Similar, &left, None, timing);
                });
        });
        assert!(output.shapes.len() > 50);
    }

    #[test]
    fn settings_panel_pins_footer_and_scrolls_to_bottom_checkboxes() {
        let ctx = egui::Context::default();
        let mut app = empty_test_app();
        app.drives = ["C:\\", "D:\\", "E:\\", "F:\\"]
            .into_iter()
            .map(PathBuf::from)
            .collect();
        app.config.folders = ["C:\\", "E:\\Archive", "F:\\Архив"]
            .into_iter()
            .map(PathBuf::from)
            .collect();
        app.config.exclusions = ["C:\\Windows", "E:\\cache", "F:\\temp"]
            .into_iter()
            .map(PathBuf::from)
            .collect();
        app.config.extensions = vec!["mp4".to_string(), "mkv".to_string()];
        app.extensions_input = "mp4, mkv".to_string();
        const HEIGHT: f32 = 720.0;
        let mut run = |events: Vec<egui::Event>, time: f64| -> egui::FullOutput {
            let raw = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(1220.0, HEIGHT))),
                time: Some(time),
                events,
                ..egui::RawInput::default()
            };
            ctx.run(raw, |ctx| {
                app.show_header(ctx);
                app.show_settings(ctx);
            })
        };
        // Возвращает прямоугольник текста, реально видимый после обрезки.
        let visible_text = |output: &egui::FullOutput, needle: &str| -> Option<Rect> {
            output.shapes.iter().find_map(|clipped| {
                if let Shape::Text(text) = &clipped.shape {
                    if text.galley.text().contains(needle) {
                        let rect = Rect::from_min_size(text.pos, text.galley.size());
                        let visible = rect.intersect(clipped.clip_rect);
                        if visible.width() > 4.0 && visible.height() > 4.0 {
                            return Some(visible);
                        }
                    }
                }
                None
            })
        };
        let check_footer = |output: &egui::FullOutput, stage: &str| {
            let button = output
                .shapes
                .iter()
                .find_map(|clipped| {
                    if let Shape::Text(text) = &clipped.shape {
                        if text.galley.text().contains("ЗАПУСТИТЬ СКАНИРОВАНИЕ")
                        {
                            return Some(Rect::from_min_size(text.pos, text.galley.size()));
                        }
                    }
                    None
                })
                .unwrap_or_else(|| panic!("{stage}: кнопка запуска не найдена"));
            assert!(
                button.bottom() <= HEIGHT,
                "{stage}: кнопка запуска обрезана снизу: {button:?}"
            );
            assert!(
                button.top() > HEIGHT - 90.0,
                "{stage}: кнопка запуска не прижата к низу: {button:?}"
            );
        };

        let first = run(Vec::new(), 0.5);
        check_footer(&first, "исходный кадр");
        assert!(
            visible_text(&first, "Звуковой сигнал по завершении").is_none(),
            "при высоте 720 px нижние чекбоксы должны уходить в прокрутку"
        );

        // Колесо мыши над панелью: прокручиваем до самого низа.
        let _ = run(
            vec![
                egui::Event::PointerMoved(pos2(160.0, 400.0)),
                egui::Event::MouseWheel {
                    unit: egui::MouseWheelUnit::Point,
                    delta: vec2(0.0, -4000.0),
                    modifiers: egui::Modifiers::NONE,
                },
            ],
            0.52,
        );
        let mut saw_checkbox = false;
        for step in 0..12 {
            let frame = run(Vec::new(), 0.55 + step as f64 * 0.05);
            check_footer(&frame, "после прокрутки");
            if visible_text(&frame, "Звуковой сигнал по завершении").is_some()
            {
                saw_checkbox = true;
                break;
            }
        }
        assert!(
            saw_checkbox,
            "нижний чекбокс должен достигаться прокруткой панели"
        );
    }

    #[test]
    fn full_app_frames_render_in_scanning_result_and_review_states() {
        let ctx = egui::Context::default();
        let run_frame = |app: &mut VideoDupesApp, time: f64| {
            let raw = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(1600.0, 1000.0))),
                time: Some(time),
                ..egui::RawInput::default()
            };
            let _ = ctx.run(raw, |ctx| {
                app.show_header(ctx);
                app.show_settings(ctx);
                app.show_inspector(ctx);
                app.show_center(ctx);
                app.show_bottom_bar(ctx);
                app.show_review(ctx);
                app.paint_scan_transition(ctx, time);
                app.advance_animations(time);
            });
        };

        let mut app = empty_test_app();
        // Пустое состояние.
        run_frame(&mut app, 0.1);

        // Активное сканирование с сигилом и переходом-рассечением.
        app.scanning = true;
        app.scan_intro_started = Some(0.2);
        app.scan_progress = Some(Arc::new(Progress::new(false)));
        run_frame(&mut app, 0.28);
        run_frame(&mut app, 0.7);
        app.scanning = false;
        app.scan_progress = None;

        // Результаты с пережатой парой и включённым сравнением 1:1.
        app.result = Some(ScanModel {
            mode: SearchMode::Similar,
            groups: vec![similar_group(&[0])],
            scanned_videos: 3,
            failed_analysis: 0,
            analysis_errors: Vec::new(),
            notice: None,
        });
        app.selected_file = Some((0, 0));
        app.compare_mode = true;
        run_frame(&mut app, 1.2);

        // Окно ревью в середине анимации удаления.
        app.review_open = true;
        app.deleting = true;
        app.delete_progress = Some(Arc::new(Progress::new(false)));
        app.review_finish = Some(ReviewFinishAnimation {
            started: 2.0,
            total_cards: 1,
        });
        run_frame(&mut app, 2.45);
        assert!(app.review_open, "animation has not finished yet");

        // Итоговый баннер со счётчиком.
        app.review_open = false;
        app.review_finish = None;
        app.deleting = false;
        app.delete_progress = None;
        app.freed_animation = Some(FreedAnimation {
            started: 3.0,
            bytes: 991_017,
            files: 1,
            trashed_bytes: 991_017,
            freed_bytes: 0,
        });
        run_frame(&mut app, 3.6);
        assert!(app.freed_animation.is_some());
    }

    #[test]
    fn full_app_frames_render_photo_and_music_tabs_including_review() {
        let ctx = egui::Context::default();
        let mut app = empty_test_app();
        let run_media_frame = |app: &mut VideoDupesApp, kind: MediaKind, time: f64| {
            let raw = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(1600.0, 1000.0))),
                time: Some(time),
                ..egui::RawInput::default()
            };
            let _ = ctx.run(raw, |ctx| {
                app.show_header(ctx);
                media_gui::show_media_workspace(app, ctx, kind);
                app.paint_tab_transition(ctx, time);
            });
        };

        for kind in [MediaKind::Photo, MediaKind::Music] {
            app.active_tab = AppTab::from_media(kind);
            let state = if kind == MediaKind::Photo {
                &mut app.photo_tab
            } else {
                &mut app.music_tab
            };
            state.scanning = true;
            state.scan_started = Some(0.2);
            state.scan_progress = Some(Arc::new(Progress::new(false)));
            run_media_frame(&mut app, kind, 0.7);

            let state = if kind == MediaKind::Photo {
                &mut app.photo_tab
            } else {
                &mut app.music_tab
            };
            state.scanning = false;
            state.scan_progress = None;
            let files = if kind == MediaKind::Photo {
                vec![
                    media_gui::MediaFile {
                        info: FileInfo {
                            path: PathBuf::from(r"C:\media\original.png"),
                            size: 500_000,
                            modified: std::time::UNIX_EPOCH + Duration::from_secs(100),
                        },
                        meta: Some(media_gui::MediaMeta::Photo(crate::photo::PhotoMeta {
                            width: 1920,
                            height: 1080,
                            format: "PNG".into(),
                            dhash: Some(0x1234),
                        })),
                    },
                    media_gui::MediaFile {
                        info: FileInfo {
                            path: PathBuf::from(r"C:\media\compressed.jpg"),
                            size: 80_000,
                            modified: std::time::UNIX_EPOCH + Duration::from_secs(200),
                        },
                        meta: Some(media_gui::MediaMeta::Photo(crate::photo::PhotoMeta {
                            width: 1280,
                            height: 720,
                            format: "JPG".into(),
                            dhash: Some(0x1235),
                        })),
                    },
                ]
            } else {
                vec![
                    media_gui::MediaFile {
                        info: FileInfo {
                            path: PathBuf::from(r"C:\media\song.flac"),
                            size: 35_000_000,
                            modified: std::time::UNIX_EPOCH + Duration::from_secs(100),
                        },
                        meta: Some(media_gui::MediaMeta::Music(crate::music::MusicMeta {
                            duration_sec: 180.0,
                            bitrate_kbps: 900,
                            sample_rate: 44_100,
                            channels: 2,
                            artist: "Artist".into(),
                            title: "Song".into(),
                            album: "Album".into(),
                            cover: None,
                            format: "FLAC".into(),
                        })),
                    },
                    media_gui::MediaFile {
                        info: FileInfo {
                            path: PathBuf::from(r"C:\media\song.mp3"),
                            size: 4_200_000,
                            modified: std::time::UNIX_EPOCH + Duration::from_secs(200),
                        },
                        meta: Some(media_gui::MediaMeta::Music(crate::music::MusicMeta {
                            duration_sec: 180.4,
                            bitrate_kbps: 128,
                            sample_rate: 44_100,
                            channels: 2,
                            artist: "Artist".into(),
                            title: "Song".into(),
                            album: "Album".into(),
                            cover: None,
                            format: "MP3".into(),
                        })),
                    },
                ]
            };
            let mut group = media_gui::MediaGroup::from_files(
                GroupKind::Similar,
                files,
                Some(if kind == MediaKind::Photo { 2.0 } else { 0.4 }),
            );
            group.selected.insert(1);
            state.result = Some(media_gui::MediaScanModel {
                mode: SearchMode::Similar,
                groups: vec![group],
                scanned: 2,
                failed_analysis: 0,
                analysis_errors: Vec::new(),
                notice: None,
            });
            state.selected_file = Some((0, 0));
            state.compare_mode = true;
            state.charts.toggle(0.0, false);
            state.chart_group = Some(0);
            state.chart_scroll_to = Some(0);
            run_media_frame(&mut app, kind, 1.2);
            let state = if kind == MediaKind::Photo {
                &mut app.photo_tab
            } else {
                &mut app.music_tab
            };
            assert!(state.chart_scroll_to.is_none());

            let state = if kind == MediaKind::Photo {
                &mut app.photo_tab
            } else {
                &mut app.music_tab
            };
            state.review_open = true;
            state.deleting = true;
            state.delete_progress = Some(Arc::new(Progress::new(false)));
            state.review_finish = Some(ReviewFinishAnimation {
                started: 2.0,
                total_cards: 1,
            });
            run_media_frame(&mut app, kind, 2.45);
            let review_still_open = if kind == MediaKind::Photo {
                app.photo_tab.review_open
            } else {
                app.music_tab.review_open
            };
            assert!(
                review_still_open,
                "review animation should still be running"
            );
            let state = if kind == MediaKind::Photo {
                &mut app.photo_tab
            } else {
                &mut app.music_tab
            };
            state.review_open = false;
            state.review_finish = None;
            state.deleting = false;
            state.delete_progress = None;
            state.freed_animation = Some(FreedAnimation {
                started: 3.0,
                bytes: 80_000,
                files: 1,
                trashed_bytes: 80_000,
                freed_bytes: 0,
            });
            run_media_frame(&mut app, kind, 3.6);
        }
        assert!(app.photo_tab.preview_queue.len() + app.music_tab.preview_queue.len() > 0);
    }

    #[test]
    fn reference_folder_preset_keeps_inside_copies_and_guards_other_groups() {
        let file_at = |path: &str, modified: u64| GuiFile {
            info: FileInfo {
                path: PathBuf::from(path),
                size: 100,
                modified: UNIX_EPOCH + Duration::from_secs(modified),
            },
            meta: None,
        };
        let groups = vec![
            GuiGroup::from_files(
                GroupKind::Exact,
                vec![
                    file_at(r"C:\ref\a.mp4", 30),
                    file_at(r"C:\other\a.mp4", 10),
                    file_at(r"C:\ref\sub\a_copy.mp4", 20),
                ],
                None,
            ),
            GuiGroup::from_files(
                GroupKind::Exact,
                vec![
                    file_at(r"C:\outside\b_old.mp4", 5),
                    file_at(r"C:\outside\b_new.mp4", 15),
                ],
                None,
            ),
            GuiGroup::from_files(
                GroupKind::Exact,
                vec![file_at(r"C:\ref\c1.mp4", 1), file_at(r"C:\ref\c2.mp4", 2)],
                None,
            ),
        ];
        let mut app = empty_test_app();
        app.result = Some(ScanModel {
            mode: SearchMode::Exact,
            groups,
            scanned_videos: 7,
            failed_analysis: 0,
            analysis_errors: Vec::new(),
            notice: None,
        });

        app.apply_reference_folder(PathBuf::from(r"C:\REF\"));
        let model = app.result.as_ref().unwrap();
        assert_eq!(model.groups[0].selected, HashSet::from([1]));
        assert_eq!(model.groups[1].selected, HashSet::from([1]));
        assert!(model.groups[2].selected.is_empty());
        assert_eq!(model.selected_count(), 2);
        assert_eq!(app.reference_folder, Some(PathBuf::from(r"C:\REF\")));

        assert!(group_matches_search(&model.groups[0], "A_COPY"));
        assert!(group_matches_search(&model.groups[0], r"c:\ref\"));
        assert!(!group_matches_search(&model.groups[1], "ref"));
    }

    #[test]
    fn system_tab_renders_cards_files_report_and_confirm_modal() {
        use crate::system::{CategoryClean, CleanReport, FileEntry, SystemScan};

        let ctx = egui::Context::default();
        let mut app = empty_test_app();
        app.active_tab = AppTab::System;
        let mut scan = SystemScan {
            free_bytes: 42_000_000_000,
            total_bytes: 100_000_000_000,
            ..SystemScan::default()
        };
        scan.categories[0].files = 12;
        scan.categories[0].bytes = 5_242_880;
        scan.categories[0].top_files.push(FileEntry {
            path: PathBuf::from(r"C:\Users\User\AppData\Local\Temp\big_old.tmp"),
            bytes: 4_000_000,
        });
        scan.categories[2].files = 3;
        scan.categories[2].bytes = 1_048_576;
        app.system.expanded[0] = true;
        system_gui::handle_scan_finished(&mut app, scan);
        let mut report = CleanReport {
            freed_bytes: 6_291_456,
            freed_files: 15,
            skipped_locked: 2,
            ..CleanReport::default()
        };
        report.per_category[0] = CategoryClean {
            freed_bytes: 6_291_456,
            freed_files: 15,
            skipped_locked: 2,
            skipped_other: 0,
        };
        app.system.last_report = Some(report);
        app.system.confirm_open = true;
        app.system.charts.toggle(0.0, false);

        for time in [0.05, 0.35, 0.80] {
            let raw = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(1600.0, 1000.0))),
                time: Some(time),
                ..egui::RawInput::default()
            };
            let _ = ctx.run(raw, |ctx| {
                app.show_header(ctx);
                system_gui::show_system_workspace(&mut app, ctx);
            });
        }
        assert_eq!(app.active_tab, AppTab::System);
        assert!(!app.system.is_busy());
        assert!(!app.has_active_animation(5.0));
    }

    #[test]
    fn video_and_sort_chart_panels_render_open_with_filters_and_scroll() {
        let ctx = egui::Context::default();
        let mut app = empty_test_app();
        let groups = vec![
            test_group(
                GroupKind::Exact,
                vec![
                    test_file("alpha.mp4", 9_000, 10, 1920, 1080, 1_000_000),
                    test_file("alpha copy.mp4", 9_000, 20, 1920, 1080, 1_000_000),
                    test_file("alpha copy 2.mp4", 9_000, 30, 1920, 1080, 1_000_000),
                ],
                &[],
            ),
            test_group(
                GroupKind::Exact,
                vec![
                    test_file("beta.mkv", 2_000, 10, 1280, 720, 500_000),
                    test_file("beta copy.mkv", 2_000, 20, 1280, 720, 500_000),
                ],
                &[],
            ),
        ];
        app.result = Some(ScanModel {
            mode: SearchMode::Exact,
            groups,
            scanned_videos: 5,
            failed_analysis: 0,
            analysis_errors: Vec::new(),
            notice: None,
        });
        app.video_charts.toggle(0.0, false);
        app.video_chart_group = Some(1);
        app.video_chart_extension = Some("mkv".into());
        app.video_chart_scroll_to = Some(1);
        let raw = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(1600.0, 1000.0))),
            time: Some(0.5),
            ..egui::RawInput::default()
        };
        let output = ctx.run(raw.clone(), |ctx| {
            app.show_header(ctx);
            app.show_center(ctx);
        });
        assert!(output.shapes.len() > 100);
        assert!(app.video_chart_scroll_to.is_none());
        assert!(app.result.is_some());

        use crate::organizer_targets::{Candidate, OrganizerTarget};
        let mut sort_app = empty_test_app();
        sort_app.organizer.targets = vec![
            OrganizerTarget {
                path: PathBuf::from(r"C:\Sorted\Video"),
                custom_keywords: Vec::new(),
            },
            OrganizerTarget {
                path: PathBuf::from(r"C:\Sorted\Music"),
                custom_keywords: Vec::new(),
            },
        ];
        sort_app.organizer.candidates = vec![
            Candidate {
                path: PathBuf::from(r"C:\Incoming\clip.mp4"),
                name: "clip.mp4".into(),
                size: 50_000,
                kind: MediaKind::Video,
                keyword: "video".into(),
                matched_targets: vec![0],
            },
            Candidate {
                path: PathBuf::from(r"C:\Incoming\song.mp3"),
                name: "song.mp3".into(),
                size: 8_000,
                kind: MediaKind::Music,
                keyword: "music".into(),
                matched_targets: vec![1],
            },
        ];
        sort_app.organizer.assignments = vec![Some(0), Some(1)];
        sort_app.organizer.approved = vec![true, true];
        sort_app.organizer.apply_keyword_edits();
        sort_app.organizer.charts.toggle(0.0, false);
        sort_app.organizer.target_filter = Some(1);
        let output = ctx.run(raw, |ctx| {
            sort_app.show_header(ctx);
            organizer_targets_gui::show_organizer_workspace(&mut sort_app, ctx);
        });
        assert!(output.shapes.len() > 100);
        assert_eq!(sort_app.organizer.target_filter, Some(1));
        assert_eq!(sort_app.organizer.candidates.len(), 2);
    }

    #[test]
    fn smart_sort_dry_run_tree_and_vacuum_banner_render() {
        use crate::smart_organizer::{ScanDepth, SmartItem, SmartMode, SmartPlan};

        let ctx = egui::Context::default();
        let mut app = empty_test_app();
        app.smart_organizer.mode = SmartMode::SemanticCategories;
        app.smart_organizer.depth = ScanDepth::Vacuum;
        app.smart_organizer.plan = Some(SmartPlan {
            depth: ScanDepth::Vacuum,
            grouping: SmartMode::SemanticCategories,
            skipped_protected: 2,
            items: vec![
                SmartItem {
                    root: PathBuf::from(r"C:\In"),
                    category: "Изображения".into(),
                    bundle: Some(1),
                    selected: true,
                    source: PathBuf::from(r"C:\In\a.jpg"),
                    destination: PathBuf::from(r"C:\In\Изображения\a.jpg"),
                    size: 10,
                    is_dir: false,
                    duplicate_of: None,
                },
                SmartItem {
                    root: PathBuf::from(r"C:\In"),
                    category: "Документы".into(),
                    bundle: None,
                    selected: true,
                    source: PathBuf::from(r"C:\In\doc.pdf"),
                    destination: PathBuf::from(r"C:\In\Документы\doc.pdf"),
                    size: 20,
                    is_dir: false,
                    duplicate_of: Some(PathBuf::from(r"C:\In\Документы\doc.pdf")),
                },
            ],
            ..SmartPlan::default()
        });
        let raw = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(1600.0, 1000.0))),
            time: Some(0.5),
            ..egui::RawInput::default()
        };
        let output = ctx.run(raw, |ctx| {
            app.show_header(ctx);
            smart_organizer_gui::show_smart_workspace(&mut app, ctx);
        });
        assert!(output.shapes.len() > 100);
        // «Пылесос» требует отдельного подтверждения.
        assert!(!app.smart_organizer.vacuum_ack);
        assert_eq!(app.smart_organizer.plan.as_ref().unwrap().items.len(), 2);
    }

    #[test]
    fn about_modal_renders_typography_and_links_then_closes_to_idle() {
        fn collect_text(shape: &egui::Shape, output: &mut Vec<String>) {
            match shape {
                egui::Shape::Text(text) => output.push(text.galley.text().to_owned()),
                egui::Shape::Vec(shapes) => {
                    for shape in shapes {
                        collect_text(shape, output);
                    }
                }
                _ => {}
            }
        }

        let ctx = egui::Context::default();
        let mut app = empty_test_app();
        let raw = |time: f64| egui::RawInput {
            screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(1600.0, 1000.0))),
            time: Some(time),
            ..egui::RawInput::default()
        };
        let _ = ctx.run(raw(1.0), |ctx| {
            app.set_about_open(ctx, 1.0, true);
        });
        // Первый кадр Area — измерительный (sizing pass), второй уже рисует.
        let _ = ctx.run(raw(1.05), |ctx| {
            app.show_about_modal(ctx, 1.05);
        });
        let output = ctx.run(raw(1.09), |ctx| {
            app.show_about_modal(ctx, 1.09);
        });
        let mut texts = Vec::new();
        for clipped in &output.shapes {
            collect_text(&clipped.shape, &mut texts);
        }
        for needle in [
            "VOID_CLEANER // О ПРОЕКТЕ",
            APP_VERSION,
            "Задумка и проектировка: pittbur",
            "«Разработано по брейндед системе",
            "в обнимку с ИИ-ассистентами.»",
            "Портативная утилита · Без записи в реестр · Удаление только в Корзину",
            "GitHub",
            "Telegram",
        ] {
            assert!(
                texts.iter().any(|text| text.contains(needle)),
                "modal text missing: {needle}; rendered: {texts:?}"
            );
        }
        let _ = ctx.run(raw(1.12), |ctx| {
            app.show_about_modal(ctx, 1.12);
            app.set_about_open(ctx, 1.12, false);
        });
        let output = ctx.run(raw(1.4), |ctx| {
            app.show_about_modal(ctx, 1.4);
        });
        let mut closed_texts = Vec::new();
        for clipped in &output.shapes {
            collect_text(&clipped.shape, &mut closed_texts);
        }
        assert!(!closed_texts.iter().any(|text| text.contains("О ПРОЕКТЕ")));
        assert_eq!(app.about_visibility, 0.0);
        assert!(app.about_animation.is_none());
        assert!(!app.has_active_animation(1.4));
    }

    #[test]
    fn header_status_and_settings_stay_inside_standard_and_min_width() {
        let ctx = egui::Context::default();
        let mut app = empty_test_app();
        app.active_tab = AppTab::SortSmart;
        app.last_sort_tab = AppTab::SortSmart;
        for (width, busy) in [(1540.0_f32, false), (1220.0, false), (1220.0, true)] {
            app.smart_organizer.scanning = busy;
            let raw = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(width, 900.0))),
                time: Some(0.5),
                ..egui::RawInput::default()
            };
            let output = ctx.run(raw, |ctx| app.show_header(ctx));
            let mut right = 0.0_f32;
            for clipped in &output.shapes {
                let bounds = clipped.shape.visual_bounding_rect();
                if bounds.max.y < 100.0 {
                    right = right.max(bounds.max.x);
                }
            }
            assert!(
                right <= width + 0.5,
                "шапка обрезана справа при ширине {width} (busy={busy}): {right} > {width}"
            );
            assert!(
                right >= width - 24.0,
                "правый блок шапки не найден: {right}"
            );
        }
        app.smart_organizer.scanning = false;
    }

    #[test]
    fn header_drag_area_does_not_block_main_tab_clicks() {
        let ctx = egui::Context::default();
        let mut app = empty_test_app();
        app.last_sys_tab = AppTab::System;
        let raw = |events: Vec<egui::Event>, time: f64| egui::RawInput {
            screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(1540.0, 900.0))),
            time: Some(time),
            events,
            ..egui::RawInput::default()
        };
        let output = ctx.run(raw(Vec::new(), 0.5), |ctx| app.show_header(ctx));
        let tab_center = output
            .shapes
            .iter()
            .find_map(|clipped| {
                if let Shape::Text(text) = &clipped.shape {
                    if text.galley.text() == "ОЧИСТКА СИСТЕМЫ" && text.pos.y < 100.0 {
                        return Some(Rect::from_min_size(text.pos, text.galley.size()).center());
                    }
                }
                None
            })
            .expect("главная вкладка должна быть отрисована");
        let _ = ctx.run(
            raw(vec![egui::Event::PointerMoved(tab_center)], 0.6),
            |ctx| {
                app.show_header(ctx);
            },
        );
        let click = |pressed| egui::Event::PointerButton {
            pos: tab_center,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        let _ = ctx.run(raw(vec![click(true), click(false)], 0.7), |ctx| {
            app.show_header(ctx);
        });
        assert_eq!(app.active_tab, AppTab::System);
    }

    #[test]
    fn folder_dialog_root_uses_existing_drive_root_in_priority_order() {
        let dir = std::env::temp_dir().join(format!("vd_picker_root_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let expected = std::path::absolute(&dir)
            .unwrap()
            .ancestors()
            .last()
            .unwrap()
            .to_path_buf();
        let missing = dir.join("does-not-exist");

        assert_eq!(
            folder_dialog_root(std::slice::from_ref(&missing), Some(&dir), &[]),
            Some(expected.clone())
        );
        assert_eq!(
            folder_dialog_root(&[missing.clone(), dir.clone()], None, &[]),
            Some(expected.clone())
        );
        assert_eq!(
            folder_dialog_root(
                std::slice::from_ref(&missing),
                None,
                std::slice::from_ref(&dir),
            ),
            Some(expected.clone())
        );
        assert_eq!(folder_dialog_root(&[missing], None, &[]), None);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn empty_video_sources_warn_instead_of_starting_scan() {
        let ctx = egui::Context::default();
        let mut app = empty_test_app();
        app.config.folders.clear();

        app.start_scan(&ctx);

        assert!(!app.scanning, "пустой список источников не запускает обход");
        assert!(app.scan_progress.is_none());
        let status = app.status.as_ref().expect("должно быть предупреждение");
        assert!(status.error);
        assert_eq!(
            status.text,
            "Выберите хотя бы один диск или папку в блоке „Источники“ слева"
        );
    }
}
