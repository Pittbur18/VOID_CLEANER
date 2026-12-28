//! Headless-рендер ключевых экранов приложения (скрытый флаг
//! `--dump-ui-screens`). Настоящие экраны egui рисуются в `Context::run` на
//! тестовых данных, тесселируются и растеризуются на CPU: треугольники,
//! текстура шрифтового атласа и альфа-смешивание. Окно, GPU, дисплей, сеть и
//! фоновые задачи не используются.

use super::media_gui::{MediaFile, MediaGroup, MediaMeta, MediaScanModel};
use super::*;
use crate::music::MusicMeta;
use crate::organizer_targets::{Candidate, OrganizerTarget};
use crate::photo::PhotoMeta;
use crate::smart_organizer::{ScanDepth, SmartItem, SmartMode, SmartPlan};
use crate::space::{SpaceFile, SpaceFolder, SpaceScan};
use crate::system::{CategoryScan, FileEntry, SystemScan};
use crate::tails::{TailItem, TailKind, TailScan};
use std::time::UNIX_EPOCH;

const WIDTH: usize = 1920;
const HEIGHT: usize = 1080;
const SCALE: f32 = 1.0;

type Setup = fn(&mut VideoDupesApp);

const SCREENS: [(&str, Setup); 13] = [
    ("01-video.png", screen_video),
    ("02-photo.png", screen_photo),
    ("03-music.png", screen_music),
    ("04-documents.png", screen_documents),
    ("05-cleanup.png", screen_cleanup),
    ("06-space.png", screen_space),
    ("07-tails.png", screen_tails),
    ("08-sort-targets.png", screen_sort),
    ("09-smart-sort.png", screen_smart_sort),
    ("10-charts.png", screen_charts),
    ("11-compare.png", screen_compare),
    ("12-review.png", screen_review),
    ("13-analysis-errors.png", screen_analysis_errors),
];

/// Создаёт `directory`, рендерит все экраны и сохраняет PNG. Возвращает пути
/// сохранённых файлов в детерминированном порядке.
pub(super) fn dump_all(directory: &Path) -> Result<Vec<PathBuf>, String> {
    fs::create_dir_all(directory)
        .map_err(|error| format!("не удалось создать папку {}: {error}", directory.display()))?;
    let ctx = egui::Context::default();
    install_fonts(&ctx);
    apply_theme(&ctx);
    let mut saved = Vec::with_capacity(SCREENS.len());
    for (name, setup) in SCREENS {
        let canvas = render_screen(&ctx, setup);
        let path = directory.join(name);
        let image = image::RgbaImage::from_raw(WIDTH as u32, HEIGHT as u32, canvas.pixels)
            .ok_or_else(|| format!("{name}: неверный размер буфера кадра"))?;
        image
            .save_with_format(&path, image::ImageFormat::Png)
            .map_err(|error| format!("не удалось сохранить {}: {error}", path.display()))?;
        saved.push(path);
    }
    Ok(saved)
}

fn render_screen(ctx: &egui::Context, setup: Setup) -> Canvas {
    let mut app = demo_app();
    app.config.animations = AnimationMode::Off;
    setup(&mut app);
    let screen = Rect::from_min_size(pos2(0.0, 0.0), vec2(WIDTH as f32, HEIGHT as f32));
    let mut shapes = Vec::new();
    // Несколько проходов: egui успевает измерить прокручиваемые области и
    // панели, а последний кадр содержит уже устоявшуюся раскладку.
    for pass in 0..3 {
        let raw = egui::RawInput {
            screen_rect: Some(screen),
            time: Some(10.0 + f64::from(pass) * 0.25),
            ..egui::RawInput::default()
        };
        let output = ctx.run(raw, |ctx| draw_app(&mut app, ctx));
        shapes = output.shapes;
    }
    let primitives = ctx.tessellate(shapes, SCALE);
    let atlas = Atlas::from_fonts(ctx);
    rasterize(&primitives, &atlas)
}

/// Повторяет композицию `VideoDupesApp::update`, но без eframe-окна, ввода,
/// фоновых задач и сохранения конфигурации.
fn draw_app(app: &mut VideoDupesApp, ctx: &egui::Context) {
    app.show_header(ctx);
    match app.active_tab {
        AppTab::Video => {
            app.show_settings(ctx);
            app.show_inspector(ctx);
            app.show_center(ctx);
            app.show_bottom_bar(ctx);
            app.show_review(ctx);
        }
        AppTab::Photo => media_gui::show_media_workspace(app, ctx, MediaKind::Photo),
        AppTab::Music => media_gui::show_media_workspace(app, ctx, MediaKind::Music),
        AppTab::Documents => media_gui::show_media_workspace(app, ctx, MediaKind::Documents),
        AppTab::System => system_gui::show_system_workspace(app, ctx),
        AppTab::BrokenFiles => broken_files_gui::show_broken_files_workspace(app, ctx),
        AppTab::Space => tools_gui::show_space_workspace(app, ctx),
        AppTab::Tails => tools_gui::show_tails_workspace(app, ctx),
        AppTab::SortTargets => organizer_targets_gui::show_organizer_workspace(app, ctx),
        AppTab::SortSmart => smart_organizer_gui::show_smart_workspace(app, ctx),
    }
    app.show_analysis_errors_modal(ctx);
    app.show_general_settings(ctx);
}

// ---------------------------------------------------------------------------
// Демонстрационные данные
// ---------------------------------------------------------------------------

fn vmeta(duration: f64, width: u32, height: u32, codec: &str, bitrate: u64) -> VideoMeta {
    VideoMeta {
        duration_sec: duration,
        width,
        height,
        codec: codec.to_string(),
        bitrate,
    }
}

fn vfile(path: &str, size: u64, modified: u64, meta: VideoMeta) -> GuiFile {
    GuiFile {
        info: FileInfo {
            path: PathBuf::from(path),
            size,
            modified: UNIX_EPOCH + Duration::from_secs(modified),
        },
        meta: Some(meta),
    }
}

fn video_group(
    kind: GroupKind,
    files: Vec<GuiFile>,
    selected: &[usize],
    max_distance: Option<f64>,
) -> GuiGroup {
    let mut group = GuiGroup::from_files(kind, files, max_distance);
    group.selected = selected.iter().copied().collect();
    group
}

fn mfile(path: &str, size: u64, modified: u64, meta: MediaMeta) -> MediaFile {
    MediaFile {
        info: FileInfo {
            path: PathBuf::from(path),
            size,
            modified: UNIX_EPOCH + Duration::from_secs(modified),
        },
        meta: Some(meta),
    }
}

/// Точные дубликаты видео: четыре группы, часть копий отмечена к удалению.
fn video_result() -> ScanModel {
    let groups = vec![
        video_group(
            GroupKind::Exact,
            vec![
                vfile(
                    r"D:\Видео\Отпуск 2024\Байкал — финальный монтаж.mp4",
                    1_482_000_000,
                    1_700_000_000,
                    vmeta(222.4, 1920, 1080, "h264", 5_200_000),
                ),
                vfile(
                    r"E:\Backup\Video\Байкал — финальный монтаж (копия).mp4",
                    1_482_000_000,
                    1_715_000_000,
                    vmeta(222.4, 1920, 1080, "h264", 5_200_000),
                ),
                vfile(
                    r"F:\Архив\2024\Байкал — финальный монтаж.mp4",
                    1_482_000_000,
                    1_730_000_000,
                    vmeta(222.4, 1920, 1080, "h264", 5_200_000),
                ),
            ],
            &[1, 2],
            None,
        ),
        video_group(
            GroupKind::Exact,
            vec![
                vfile(
                    r"D:\Видео\Концерт\Концерт в филармонии — полная версия.mkv",
                    2_640_000_000,
                    1_690_000_000,
                    vmeta(392.0, 3840, 2160, "hevc", 14_000_000),
                ),
                vfile(
                    r"E:\Backup\Video\Концерт в филармонии — полная версия.mkv",
                    2_640_000_000,
                    1_705_000_000,
                    vmeta(392.0, 3840, 2160, "hevc", 14_000_000),
                ),
            ],
            &[1],
            None,
        ),
        video_group(
            GroupKind::Exact,
            vec![
                vfile(
                    r"D:\Съёмка\drone_flyover_4k.mov",
                    3_100_000_000,
                    1_720_000_000,
                    vmeta(96.5, 3840, 2160, "h264", 62_000_000),
                ),
                vfile(
                    r"E:\Backup\Video\drone_flyover_4k (1).mov",
                    3_100_000_000,
                    1_721_000_000,
                    vmeta(96.5, 3840, 2160, "h264", 62_000_000),
                ),
            ],
            &[1],
            None,
        ),
        video_group(
            GroupKind::Exact,
            vec![
                vfile(
                    r"D:\Видео\Семья\Свадьба_Анна_и_Михаил.mp4",
                    1_980_000_000,
                    1_660_000_000,
                    vmeta(1_850.0, 1920, 1080, "h264", 6_800_000),
                ),
                vfile(
                    r"E:\Backup\Video\Свадьба_Анна_и_Михаил.mp4",
                    1_980_000_000,
                    1_665_000_000,
                    vmeta(1_850.0, 1920, 1080, "h264", 6_800_000),
                ),
                vfile(
                    r"F:\Архив\Семья\Свадьба_Анна_и_Михаил.mp4",
                    1_980_000_000,
                    1_670_000_000,
                    vmeta(1_850.0, 1920, 1080, "h264", 6_800_000),
                ),
            ],
            &[1, 2],
            None,
        ),
    ];
    ScanModel {
        mode: SearchMode::Exact,
        groups,
        scanned_videos: 1_248,
        failed_analysis: 0,
        analysis_errors: Vec::new(),
        notice: None,
    }
}

/// Нечёткий поиск: копии с разным качеством для сравнения 1 : 1.
fn similar_result() -> ScanModel {
    let groups = vec![
        video_group(
            GroupKind::Similar,
            vec![
                vfile(
                    r"D:\Видео\Концерт\master_4k.mp4",
                    2_640_000_000,
                    1_710_000_000,
                    vmeta(392.0, 3840, 2160, "hevc", 14_000_000),
                ),
                vfile(
                    r"D:\Видео\Концерт\export_1080p.mp4",
                    894_000_000,
                    1_720_000_000,
                    vmeta(392.0, 1920, 1080, "h264", 4_200_000),
                ),
                vfile(
                    r"C:\Users\User\Videos\concert_mobile.mp4",
                    214_000_000,
                    1_730_000_000,
                    vmeta(391.0, 1280, 720, "h264", 1_500_000),
                ),
            ],
            &[2],
            Some(6.0),
        ),
        video_group(
            GroupKind::Similar,
            vec![
                vfile(
                    r"D:\Видео\Отпуск 2023\Море — оригинал.mp4",
                    1_250_000_000,
                    1_680_000_000,
                    vmeta(184.0, 2560, 1440, "h264", 7_400_000),
                ),
                vfile(
                    r"D:\Видео\Отпуск 2023\Море — для соцсетей.mp4",
                    312_000_000,
                    1_700_000_000,
                    vmeta(184.0, 1920, 1080, "h264", 2_100_000),
                ),
            ],
            &[1],
            Some(11.0),
        ),
    ];
    ScanModel {
        mode: SearchMode::Similar,
        groups,
        scanned_videos: 842,
        failed_analysis: 0,
        analysis_errors: Vec::new(),
        notice: None,
    }
}

fn photo_state() -> media_gui::MediaTabState {
    let mut state = media_gui::MediaTabState::new(MediaKind::Photo, TabConfig::photo_defaults());
    let mut first = MediaGroup::from_files(
        GroupKind::Similar,
        vec![
            mfile(
                r"D:\Фото\2025\Отпуск\IMG_4821.HEIC",
                8_400_000,
                1_735_000_000,
                MediaMeta::Photo(PhotoMeta {
                    width: 4032,
                    height: 3024,
                    format: "HEIC".into(),
                    dhash: Some(0x1234_5678_9ABC_DEF0),
                }),
            ),
            mfile(
                r"D:\Фото\2025\Отпуск\IMG_4821 (копия).JPG",
                4_900_000,
                1_735_200_000,
                MediaMeta::Photo(PhotoMeta {
                    width: 4032,
                    height: 3024,
                    format: "JPG".into(),
                    dhash: Some(0x1234_5678_9ABC_DEF1),
                }),
            ),
            mfile(
                r"D:\Фото\Экспорт\IMG_4821_1920.jpg",
                1_200_000,
                1_740_000_000,
                MediaMeta::Photo(PhotoMeta {
                    width: 1920,
                    height: 1440,
                    format: "JPG".into(),
                    dhash: Some(0x1234_5678_9ABC_DEF7),
                }),
            ),
        ],
        Some(3.0),
    );
    first.selected = HashSet::from([2]);
    let mut second = MediaGroup::from_files(
        GroupKind::Similar,
        vec![
            mfile(
                r"D:\Фото\2024\Семья\DSC_0912.JPG",
                12_100_000,
                1_700_000_000,
                MediaMeta::Photo(PhotoMeta {
                    width: 6000,
                    height: 4000,
                    format: "JPG".into(),
                    dhash: Some(0x0F0F_1111_2222_3333),
                }),
            ),
            mfile(
                r"D:\Фото\Экспорт\DSC_0912_web.jpg",
                1_900_000,
                1_705_000_000,
                MediaMeta::Photo(PhotoMeta {
                    width: 1920,
                    height: 1280,
                    format: "JPG".into(),
                    dhash: Some(0x0F0F_1111_2222_3337),
                }),
            ),
        ],
        Some(4.0),
    );
    second.selected = HashSet::from([1]);
    let mut third = MediaGroup::from_files(
        GroupKind::Exact,
        vec![
            mfile(
                r"D:\Фото\Скриншоты\screenshot_2025-03-14_18-22-05.png",
                2_340_000,
                1_742_000_000,
                MediaMeta::Photo(PhotoMeta {
                    width: 2560,
                    height: 1440,
                    format: "PNG".into(),
                    dhash: None,
                }),
            ),
            mfile(
                r"D:\Фото\Экспорт\screenshot_2025-03-14_18-22-05.png",
                2_340_000,
                1_742_100_000,
                MediaMeta::Photo(PhotoMeta {
                    width: 2560,
                    height: 1440,
                    format: "PNG".into(),
                    dhash: None,
                }),
            ),
        ],
        None,
    );
    third.selected = HashSet::from([1]);
    state.result = Some(MediaScanModel {
        mode: SearchMode::Similar,
        groups: vec![first, second, third],
        scanned: 1_284,
        failed_analysis: 0,
        analysis_errors: Vec::new(),
        notice: None,
    });
    state.selected_file = Some((0, 0));
    state.compare_mode = false;
    state
}

fn music_state() -> media_gui::MediaTabState {
    let mut state = media_gui::MediaTabState::new(MediaKind::Music, TabConfig::music_defaults());
    let mut first = MediaGroup::from_files(
        GroupKind::Similar,
        vec![
            mfile(
                r"D:\Музыка\Северный Ветер\Тихие огни\01 — Ночной эфир.flac",
                42_300_000,
                1_700_000_000,
                MediaMeta::Music(MusicMeta {
                    duration_sec: 246.0,
                    bitrate_kbps: 900,
                    sample_rate: 44_100,
                    channels: 2,
                    artist: "Северный Ветер".into(),
                    title: "Ночной эфир".into(),
                    album: "Тихие огни".into(),
                    cover: None,
                    format: "FLAC".into(),
                }),
            ),
            mfile(
                r"D:\Музыка\Плейлисты\Ночной эфир (320).mp3",
                9_800_000,
                1_705_000_000,
                MediaMeta::Music(MusicMeta {
                    duration_sec: 246.2,
                    bitrate_kbps: 320,
                    sample_rate: 44_100,
                    channels: 2,
                    artist: "Северный Ветер".into(),
                    title: "Ночной эфир".into(),
                    album: "Тихие огни".into(),
                    cover: None,
                    format: "MP3".into(),
                }),
            ),
            mfile(
                r"C:\Users\User\Music\Ночной эфир.mp3",
                4_100_000,
                1_710_000_000,
                MediaMeta::Music(MusicMeta {
                    duration_sec: 246.0,
                    bitrate_kbps: 128,
                    sample_rate: 44_100,
                    channels: 2,
                    artist: "Северный Ветер".into(),
                    title: "Ночной эфир".into(),
                    album: "Тихие огни".into(),
                    cover: None,
                    format: "MP3".into(),
                }),
            ),
        ],
        Some(0.4),
    );
    first.selected = HashSet::from([1, 2]);
    let mut second = MediaGroup::from_files(
        GroupKind::Similar,
        vec![
            mfile(
                r"D:\Музыка\Полярный круг\Звёздный дождь.flac",
                31_600_000,
                1_690_000_000,
                MediaMeta::Music(MusicMeta {
                    duration_sec: 205.0,
                    bitrate_kbps: 940,
                    sample_rate: 48_000,
                    channels: 2,
                    artist: "Полярный круг".into(),
                    title: "Звёздный дождь".into(),
                    album: "Северное сияние".into(),
                    cover: None,
                    format: "FLAC".into(),
                }),
            ),
            mfile(
                r"D:\Музыка\Полярный круг\Звёздный дождь.wav",
                108_000_000,
                1_695_000_000,
                MediaMeta::Music(MusicMeta {
                    duration_sec: 205.0,
                    bitrate_kbps: 1_411,
                    sample_rate: 48_000,
                    channels: 2,
                    artist: "Полярный круг".into(),
                    title: "Звёздный дождь".into(),
                    album: "Северное сияние".into(),
                    cover: None,
                    format: "WAV".into(),
                }),
            ),
        ],
        Some(0.2),
    );
    second.selected = HashSet::from([1]);
    state.result = Some(MediaScanModel {
        mode: SearchMode::Similar,
        groups: vec![first, second],
        scanned: 2_104,
        failed_analysis: 0,
        analysis_errors: Vec::new(),
        notice: None,
    });
    state.selected_file = Some((0, 0));
    state.compare_mode = false;
    state
}

fn documents_state() -> media_gui::MediaTabState {
    let mut state =
        media_gui::MediaTabState::new(MediaKind::Documents, TabConfig::documents_defaults());
    let mut first = MediaGroup::from_files(
        GroupKind::Exact,
        vec![
            mfile(
                r"D:\Документы\Договоры\Договор аренды — подписанный.pdf",
                4_820_000,
                1_700_000_000,
                MediaMeta::Document,
            ),
            mfile(
                r"E:\Backup\Docs\Договор аренды — подписанный.pdf",
                4_820_000,
                1_710_000_000,
                MediaMeta::Document,
            ),
        ],
        None,
    );
    first.selected = HashSet::from([1]);
    let mut second = MediaGroup::from_files(
        GroupKind::Exact,
        vec![
            mfile(
                r"D:\Документы\Архивы\project_backup_2024.zip",
                842_000_000,
                1_680_000_000,
                MediaMeta::Document,
            ),
            mfile(
                r"F:\Архив\Docs\project_backup_2024.zip",
                842_000_000,
                1_685_000_000,
                MediaMeta::Document,
            ),
            mfile(
                r"F:\Архив\Docs\project_backup_2024 (1).zip",
                842_000_000,
                1_690_000_000,
                MediaMeta::Document,
            ),
        ],
        None,
    );
    second.selected = HashSet::from([1, 2]);
    let mut third = MediaGroup::from_files(
        GroupKind::Exact,
        vec![
            mfile(
                r"D:\Документы\Презентации\Итоги_года.pptx",
                18_300_000,
                1_720_000_000,
                MediaMeta::Document,
            ),
            mfile(
                r"D:\Документы\Копии\Итоги_года.pptx",
                18_300_000,
                1_721_000_000,
                MediaMeta::Document,
            ),
        ],
        None,
    );
    third.selected = HashSet::from([1]);
    state.result = Some(MediaScanModel {
        mode: SearchMode::Exact,
        groups: vec![first, second, third],
        scanned: 512,
        failed_analysis: 0,
        analysis_errors: Vec::new(),
        notice: None,
    });
    state.selected_file = Some((0, 0));
    state.compare_mode = false;
    state
}

fn entry(path: &str, bytes: u64) -> FileEntry {
    FileEntry {
        path: PathBuf::from(path),
        bytes,
    }
}

fn category(files: u64, bytes: u64, top_files: Vec<FileEntry>) -> CategoryScan {
    CategoryScan {
        files,
        bytes,
        top_files,
        errors: 0,
    }
}

fn drives() -> Vec<PathBuf> {
    [r"C:\", r"D:\", r"E:\", r"F:\"]
        .into_iter()
        .map(PathBuf::from)
        .collect()
}

/// Общая конфигурация для экранов вкладки ВИДЕО (без обращения к диску).
fn video_context(app: &mut VideoDupesApp, mode: SearchMode) {
    app.active_tab = AppTab::Video;
    app.last_dup_tab = AppTab::Video;
    app.drives = drives();
    app.config.mode = mode;
    app.config.folders = [r"D:\Видео", r"E:\Backup\Video", r"F:\Архив"]
        .into_iter()
        .map(PathBuf::from)
        .collect();
    app.config.extensions = ["mp4", "mkv", "mov"]
        .into_iter()
        .map(String::from)
        .collect();
    app.extensions_input = "mp4, mkv, mov".into();
}

fn screen_video(app: &mut VideoDupesApp) {
    video_context(app, SearchMode::Exact);
    app.result = Some(video_result());
    app.selected_file = Some((0, 0));
    app.compare_mode = false;
}

fn screen_photo(app: &mut VideoDupesApp) {
    app.active_tab = AppTab::Photo;
    app.last_dup_tab = AppTab::Photo;
    app.drives = drives();
    let mut state = photo_state();
    state.config.mode = SearchMode::Similar;
    state.config.folders = [r"D:\Фото", r"E:\Фото_архив"]
        .into_iter()
        .map(PathBuf::from)
        .collect();
    app.photo_tab = state;
}

fn screen_music(app: &mut VideoDupesApp) {
    app.active_tab = AppTab::Music;
    app.last_dup_tab = AppTab::Music;
    app.drives = drives();
    let mut state = music_state();
    state.config.mode = SearchMode::Similar;
    state.config.folders = [r"D:\Музыка", r"C:\Users\User\Music"]
        .into_iter()
        .map(PathBuf::from)
        .collect();
    app.music_tab = state;
}

fn screen_documents(app: &mut VideoDupesApp) {
    app.active_tab = AppTab::Documents;
    app.last_dup_tab = AppTab::Documents;
    app.drives = drives();
    let mut state = documents_state();
    state.config.folders = [r"D:\Документы", r"E:\Backup\Docs", r"F:\Архив\Docs"]
        .into_iter()
        .map(PathBuf::from)
        .collect();
    app.docs_tab = state;
}

fn screen_cleanup(app: &mut VideoDupesApp) {
    app.active_tab = AppTab::System;
    app.last_sys_tab = AppTab::System;
    let mut scan = SystemScan {
        free_bytes: 84_000_000_000,
        total_bytes: 512_000_000_000,
        ..SystemScan::default()
    };
    scan.categories[0] = category(
        412,
        8_640_000_000,
        vec![
            entry(
                r"C:\Users\User\AppData\Local\Temp\setup_cache_2024.tmp",
                1_240_000_000,
            ),
            entry(
                r"C:\Users\User\AppData\Local\Temp\Adobe\Premiere\media_cache.bin",
                890_000_000,
            ),
            entry(r"C:\Windows\Temp\old_installer.msi", 640_000_000),
        ],
    );
    scan.categories[1] = category(
        96,
        2_310_000_000,
        vec![
            entry(
                r"C:\Users\User\AppData\Local\NVIDIA\DXCache\shader_cache.bin",
                980_000_000,
            ),
            entry(
                r"C:\Users\User\AppData\Local\D3DSCache\driver_cache.bin",
                720_000_000,
            ),
        ],
    );
    scan.categories[2] = category(
        14,
        184_000_000,
        vec![entry(
            r"C:\Users\User\AppData\Local\Microsoft\Windows\Explorer\thumbcache_256.db",
            96_000_000,
        )],
    );
    scan.categories[3] = category(
        22,
        940_000_000,
        vec![entry(
            r"C:\Users\User\AppData\Local\CrashDumps\app.5678.dmp",
            512_000_000,
        )],
    );
    scan.categories[4] = category(
        7,
        4_200_000_000,
        vec![entry(
            r"C:\Windows\SoftwareDistribution\Download\windows_update_2025.cab",
            1_800_000_000,
        )],
    );
    scan.categories[5] = category(
        63,
        1_670_000_000,
        vec![entry(
            r"C:\$Recycle.Bin\S-1-5-21-0000\old_project.zip",
            780_000_000,
        )],
    );
    system_gui::handle_scan_finished(app, scan);
    app.system.expanded[0] = true;
}

fn screen_space(app: &mut VideoDupesApp) {
    app.active_tab = AppTab::Space;
    app.last_sys_tab = AppTab::Space;
    let stamp = |days_ago: u64| Some(UNIX_EPOCH + Duration::from_secs(1_760_000_000 - days_ago));
    let scan = SpaceScan {
        root: PathBuf::from(r"D:\"),
        total_bytes: 1_840_000_000_000,
        total_files: 183_422,
        total_dirs: 24_811,
        folders: vec![
            SpaceFolder {
                path: PathBuf::from(r"D:\Видео"),
                bytes: 486_400_000_000,
                files: 1_240,
                depth: 1,
            },
            SpaceFolder {
                path: PathBuf::from(r"D:\Видео\Архив"),
                bytes: 312_800_000_000,
                files: 428,
                depth: 2,
            },
            SpaceFolder {
                path: PathBuf::from(r"D:\Фото\RAW"),
                bytes: 208_600_000_000,
                files: 1_840,
                depth: 2,
            },
            SpaceFolder {
                path: PathBuf::from(r"D:\Игры\SteamLibrary"),
                bytes: 164_200_000_000,
                files: 28_110,
                depth: 1,
            },
            SpaceFolder {
                path: PathBuf::from(r"D:\Монтаж\Проекты"),
                bytes: 98_700_000_000,
                files: 932,
                depth: 1,
            },
            SpaceFolder {
                path: PathBuf::from(r"C:\Users\User\AppData\Local\Docker"),
                bytes: 61_400_000_000,
                files: 1_880,
                depth: 1,
            },
            SpaceFolder {
                path: PathBuf::from(r"D:\Backup"),
                bytes: 44_900_000_000,
                files: 313,
                depth: 1,
            },
            SpaceFolder {
                path: PathBuf::from(r"D:\Downloads"),
                bytes: 21_300_000_000,
                files: 128,
                depth: 1,
            },
        ],
        files: vec![
            SpaceFile {
                path: PathBuf::from(r"D:\Видео\Архив\Концерт_4K_master.mov"),
                size: 86_400_000_000,
                modified: stamp(420),
                accessed: stamp(411),
                last_activity: stamp(411),
            },
            SpaceFile {
                path: PathBuf::from(r"D:\Видео\Архив\Байкал_raw_2024.mp4"),
                size: 48_200_000_000,
                modified: stamp(380),
                accessed: stamp(372),
                last_activity: stamp(372),
            },
            SpaceFile {
                path: PathBuf::from(
                    r"D:\Игры\SteamLibrary\steamapps\common\SpaceGame\pak01_dir.vpk",
                ),
                size: 34_600_000_000,
                modified: stamp(210),
                accessed: stamp(210),
                last_activity: stamp(210),
            },
            SpaceFile {
                path: PathBuf::from(r"D:\Монтаж\Проекты\Реклама\render_final.mov"),
                size: 28_900_000_000,
                modified: stamp(95),
                accessed: stamp(90),
                last_activity: stamp(90),
            },
            SpaceFile {
                path: PathBuf::from(r"D:\Фото\RAW\Архив_съёмок_2024.7z"),
                size: 15_400_000_000,
                modified: stamp(520),
                accessed: stamp(500),
                last_activity: stamp(500),
            },
            SpaceFile {
                path: PathBuf::from(r"D:\Backup\Системный_образ_2025.iso"),
                size: 12_800_000_000,
                modified: stamp(140),
                accessed: stamp(138),
                last_activity: stamp(138),
            },
            SpaceFile {
                path: PathBuf::from(r"D:\Downloads\Linux_distro_2025.iso"),
                size: 5_600_000_000,
                modified: stamp(55),
                accessed: stamp(50),
                last_activity: stamp(50),
            },
        ],
        errors: 3,
        min_file_bytes: 100 * 1024 * 1024,
        heavy_files_total: 42,
        elapsed_ms: 1_843,
    };
    tools_gui::handle_space_finished(app, scan);
}

fn screen_tails(app: &mut VideoDupesApp) {
    app.active_tab = AppTab::Tails;
    app.last_sys_tab = AppTab::Tails;
    let scan = TailScan {
        root: PathBuf::from(r"D:\"),
        items: vec![
            TailItem {
                path: PathBuf::from(r"D:\Incoming\Старые загрузки\Новая папка"),
                kind: TailKind::EmptyFolder,
                bytes: 0,
                detail: "включая вложенные пустые папки: 3".into(),
            },
            TailItem {
                path: PathBuf::from(r"D:\Video\render_cache"),
                kind: TailKind::EmptyFolder,
                bytes: 0,
                detail: "включая вложенные пустые папки: 1".into(),
            },
            TailItem {
                path: PathBuf::from(r"D:\Downloads\setup_partial.exe"),
                kind: TailKind::ZeroByte,
                bytes: 0,
                detail: "0 байт".into(),
            },
            TailItem {
                path: PathBuf::from(r"D:\Downloads\Большой фильм 2025.mkv.crdownload"),
                kind: TailKind::Temporary,
                bytes: 734_003_200,
                detail: "временный хвост · 3 дн.".into(),
            },
            TailItem {
                path: PathBuf::from(r"D:\Downloads\archive.zip.part"),
                kind: TailKind::Temporary,
                bytes: 268_435_456,
                detail: "временный хвост · 11 дн.".into(),
            },
            TailItem {
                path: PathBuf::from(r"C:\Users\User\AppData\Local\Temp\old_setup.tmp"),
                kind: TailKind::Temporary,
                bytes: 18_874_368,
                detail: "временный хвост · 27 дн.".into(),
            },
            TailItem {
                path: PathBuf::from(r"C:\Users\User\Desktop\Ярлык на удалённый диск.lnk"),
                kind: TailKind::BrokenShortcut,
                bytes: 1_024,
                detail: "цель не найдена: E:\\Projects\\old".into(),
            },
            TailItem {
                path: PathBuf::from(r"D:\Монтаж\Ярлык на проект.lnk"),
                kind: TailKind::BrokenShortcut,
                bytes: 1_280,
                detail: "цель не найдена: F:\\Work\\timeline".into(),
            },
        ],
        errors: 1,
        scanned_dirs: 8_214,
        scanned_files: 34_512,
        protected_root: false,
    };
    tools_gui::handle_tails_finished(app, scan);
}

fn candidate(
    path: &str,
    name: &str,
    size: u64,
    kind: MediaKind,
    keyword: &str,
    matched: &[usize],
) -> Candidate {
    Candidate {
        path: PathBuf::from(path),
        name: name.into(),
        size,
        kind,
        keyword: keyword.into(),
        matched_targets: matched.to_vec(),
    }
}

fn screen_sort(app: &mut VideoDupesApp) {
    app.active_tab = AppTab::SortTargets;
    let state = &mut app.organizer;
    state.targets = vec![
        OrganizerTarget {
            path: PathBuf::from(r"D:\Медиатека\Видео"),
            custom_keywords: vec!["кино".into(), "запись".into()],
        },
        OrganizerTarget {
            path: PathBuf::from(r"D:\Медиатека\Фото"),
            custom_keywords: vec!["снимки".into()],
        },
        OrganizerTarget {
            path: PathBuf::from(r"D:\Медиатека\Музыка"),
            custom_keywords: vec!["треки".into()],
        },
        OrganizerTarget {
            path: PathBuf::from(r"D:\Медиатека\Документы"),
            custom_keywords: vec!["документы".into()],
        },
    ];
    state.sources = vec![
        PathBuf::from(r"D:\Incoming"),
        PathBuf::from(r"C:\Users\User\Downloads"),
    ];
    state.apply_keyword_edits();
    state.candidates = vec![
        candidate(
            r"D:\Incoming\Отпуск_Байкал_2025.mp4",
            "Отпуск_Байкал_2025.mp4",
            1_840_000_000,
            MediaKind::Video,
            "Видео",
            &[0],
        ),
        candidate(
            r"C:\Users\User\Downloads\Концерт_запись.mkv",
            "Концерт_запись.mkv",
            2_310_000_000,
            MediaKind::Video,
            "запись",
            &[0],
        ),
        candidate(
            r"D:\Incoming\Фото_с_поездки\IMG_2048.HEIC",
            "IMG_2048.HEIC",
            7_900_000,
            MediaKind::Photo,
            "Фото",
            &[1],
        ),
        candidate(
            r"D:\Incoming\Музыка_из_плейлиста\track_09.flac",
            "track_09.flac",
            38_400_000,
            MediaKind::Music,
            "Музыка",
            &[2],
        ),
        candidate(
            r"D:\Incoming\Договор_и_смета.pdf",
            "Договор_и_смета.pdf",
            2_140_000,
            MediaKind::Documents,
            "Документы",
            &[3],
        ),
        candidate(
            r"D:\Incoming\Видео_Музыка_концерт.mp4",
            "Видео_Музыка_концерт.mp4",
            912_000_000,
            MediaKind::Video,
            "Видео / Музыка",
            &[0, 2],
        ),
        candidate(
            r"D:\Incoming\Семейный_архив_фото.zip",
            "Семейный_архив_фото.zip",
            3_270_000_000,
            MediaKind::Documents,
            "архив",
            &[3],
        ),
    ];
    state.assignments = vec![Some(0), Some(0), Some(1), Some(2), Some(3), None, Some(3)];
    state.approved = vec![true, true, true, false, true, false, false];
    state.selected = Some(2);
    state.scanned = 3_874;
    state.errors = 2;
    state.status = Some((
        "Найдено 7 кандидатов · 3 874 файла просканировано".to_string(),
        false,
    ));
    state.target_filter = None;
}

fn screen_smart_sort(app: &mut VideoDupesApp) {
    app.active_tab = AppTab::SortSmart;
    let state = &mut app.smart_organizer;
    state.mode = SmartMode::SemanticCategories;
    state.depth = ScanDepth::Vacuum;
    state.min_files_threshold = 3;
    state.cooldown_minutes = 20;
    state.sources = vec![
        PathBuf::from(r"D:\Incoming"),
        PathBuf::from(r"C:\Users\User\Downloads"),
    ];
    state.scanned = 3_874;
    state.errors = 0;
    state.undo_available = true;
    state.plan = Some(SmartPlan {
        depth: ScanDepth::Vacuum,
        grouping: SmartMode::SemanticCategories,
        scanned: 3_874,
        skipped_protected: 3,
        skipped_junk: 2,
        items: vec![
            SmartItem {
                root: PathBuf::from(r"D:\Incoming"),
                category: "Изображения".into(),
                bundle: None,
                selected: true,
                source: PathBuf::from(r"D:\Incoming\Отпуск_2025.jpg"),
                destination: PathBuf::from(r"D:\Incoming\Изображения\Отпуск_2025.jpg"),
                size: 3_840_000,
                is_dir: false,
                duplicate_of: None,
            },
            SmartItem {
                root: PathBuf::from(r"D:\Incoming"),
                category: "Документы".into(),
                bundle: Some(1),
                selected: true,
                source: PathBuf::from(r"D:\Incoming\page.html"),
                destination: PathBuf::from(r"D:\Incoming\Документы\page.html"),
                size: 82_000,
                is_dir: false,
                duplicate_of: None,
            },
            SmartItem {
                root: PathBuf::from(r"D:\Incoming"),
                category: "Документы".into(),
                bundle: Some(1),
                selected: true,
                source: PathBuf::from(r"D:\Incoming\page_files"),
                destination: PathBuf::from(r"D:\Incoming\Документы\page_files"),
                size: 1_240_000,
                is_dir: true,
                duplicate_of: None,
            },
            SmartItem {
                root: PathBuf::from(r"D:\Incoming"),
                category: "Видео".into(),
                bundle: None,
                selected: true,
                source: PathBuf::from(r"D:\Incoming\Концерт.mp4"),
                destination: PathBuf::from(r"D:\Incoming\Видео\Концерт.mp4"),
                size: 1_840_000_000,
                is_dir: false,
                duplicate_of: Some(PathBuf::from(r"D:\Incoming\Видео\Концерт.mp4")),
            },
        ],
        ..SmartPlan::default()
    });
    state.status = Some((
        "Dry-Run: будет создано папок — 3; перемещено файлов — 4; защищено папок проектов/программ — 3.".to_string(),
        false,
    ));
    state.vacuum_ack = false;
}

fn screen_charts(app: &mut VideoDupesApp) {
    video_context(app, SearchMode::Exact);
    app.result = Some(video_result());
    app.selected_file = Some((0, 0));
    app.compare_mode = false;
    app.video_charts.toggle(0.0, false);
    app.video_chart_group = Some(0);
}

fn screen_compare(app: &mut VideoDupesApp) {
    video_context(app, SearchMode::Similar);
    app.result = Some(similar_result());
    app.selected_file = Some((0, 0));
    app.compare_mode = true;
}

fn screen_review(app: &mut VideoDupesApp) {
    video_context(app, SearchMode::Exact);
    app.result = Some(video_result());
    app.selected_file = Some((0, 0));
    app.compare_mode = false;
    app.review_open = true;
    app.removal_choice = RemovalChoice::Trash;
}

/// Кликабельная плашка ошибок раскрыта: модальный список путей и причин.
fn screen_analysis_errors(app: &mut VideoDupesApp) {
    video_context(app, SearchMode::Exact);
    let mut model = video_result();
    model.failed_analysis = 3;
    model.analysis_errors = vec![
        r"D:\Видео\Старые\повреждённый_архив.mkv: не удалось прочитать кадр (код 0x8007001F)"
            .to_string(),
        r"D:\Видео\Телефон\broken_clip.mp4 — декодер не поддерживает поток".to_string(),
        r"D:\Видео\Свалка\read_error.avi: файл повреждён или усечён".to_string(),
    ];
    app.result = Some(model);
    app.compare_mode = false;
    app.video_analysis_errors_open = true;
}

// ---------------------------------------------------------------------------
// Программный растеризатор
// ---------------------------------------------------------------------------

struct Atlas {
    width: usize,
    height: usize,
    pixels: Vec<[u8; 4]>,
}

impl Atlas {
    fn from_fonts(ctx: &egui::Context) -> Self {
        let image = ctx.fonts(|fonts| fonts.image());
        let [width, height] = image.size;
        let pixels = image
            .srgba_pixels(None)
            .map(|color| color.to_array())
            .collect();
        Self {
            width,
            height,
            pixels,
        }
    }

    /// Белая текстура 1×1 для мешей без шрифтового атласа (например, картинок):
    /// в снимках пользовательские текстуры не используются, но пусть не будет
    /// чёрных дыр, если какой-то виджет всё же сошлётся на другую текстуру.
    fn white() -> Self {
        Self {
            width: 1,
            height: 1,
            pixels: vec![[255, 255, 255, 255]],
        }
    }

    fn sample(&self, uv: egui::Pos2) -> [f32; 4] {
        let x = ((uv.x * self.width as f32).floor() as isize).clamp(0, self.width as isize - 1)
            as usize;
        let y = ((uv.y * self.height as f32).floor() as isize).clamp(0, self.height as isize - 1)
            as usize;
        let pixel = self.pixels[y * self.width + x];
        [
            f32::from(pixel[0]),
            f32::from(pixel[1]),
            f32::from(pixel[2]),
            f32::from(pixel[3]),
        ]
    }
}

struct Canvas {
    width: i32,
    height: i32,
    pixels: Vec<u8>,
}

fn clip_bounds(rect: Rect, width: i32, height: i32) -> Option<[i32; 4]> {
    let min_x = rect.min.x.floor().clamp(0.0, width as f32) as i32;
    let min_y = rect.min.y.floor().clamp(0.0, height as f32) as i32;
    let max_x = rect.max.x.ceil().clamp(0.0, width as f32) as i32 - 1;
    let max_y = rect.max.y.ceil().clamp(0.0, height as f32) as i32 - 1;
    (min_x <= max_x && min_y <= max_y).then_some([min_x, min_y, max_x, max_y])
}

fn rasterize(primitives: &[egui::ClippedPrimitive], atlas: &Atlas) -> Canvas {
    let mut pixels = vec![0_u8; WIDTH * HEIGHT * 4];
    let background = [BG.r(), BG.g(), BG.b(), 255];
    for pixel in pixels.chunks_exact_mut(4) {
        pixel.copy_from_slice(&background);
    }
    let mut canvas = Canvas {
        width: WIDTH as i32,
        height: HEIGHT as i32,
        pixels,
    };
    let white = Atlas::white();
    for primitive in primitives {
        let egui::epaint::Primitive::Mesh(mesh) = &primitive.primitive else {
            continue;
        };
        let texture = match mesh.texture_id {
            egui::TextureId::Managed(0) => atlas,
            _ => &white,
        };
        let Some(clip) = clip_bounds(primitive.clip_rect, canvas.width, canvas.height) else {
            continue;
        };
        for triangle in mesh.indices.chunks_exact(3) {
            let vertex = |index: u32| mesh.vertices.get(index as usize);
            let (Some(a), Some(b), Some(c)) = (
                vertex(triangle[0]),
                vertex(triangle[1]),
                vertex(triangle[2]),
            ) else {
                continue;
            };
            raster_triangle(&mut canvas, texture, clip, a, b, c);
        }
    }
    canvas
}

/// Растеризует один треугольник с интерполяцией цвета и UV. Цвета egui уже
/// премультиплицированы, поэтому итог — `src + dst * (1 - alpha)`.
fn raster_triangle(
    canvas: &mut Canvas,
    atlas: &Atlas,
    clip: [i32; 4],
    a: &egui::epaint::Vertex,
    b: &egui::epaint::Vertex,
    c: &egui::epaint::Vertex,
) {
    let (ax, ay) = (a.pos.x, a.pos.y);
    let (bx, by) = (b.pos.x, b.pos.y);
    let (cx, cy) = (c.pos.x, c.pos.y);
    if ![ax, ay, bx, by, cx, cy]
        .iter()
        .all(|value| value.is_finite())
    {
        return;
    }
    let area = (bx - ax) * (cy - ay) - (by - ay) * (cx - ax);
    if area.abs() < 1.0e-7 {
        return;
    }
    let min_x = (ax.min(bx).min(cx).floor() as i32).max(clip[0]);
    let max_x = (ax.max(bx).max(cx).ceil() as i32).min(clip[2]);
    let min_y = (ay.min(by).min(cy).floor() as i32).max(clip[1]);
    let max_y = (ay.max(by).max(cy).ceil() as i32).min(clip[3]);
    if min_x > max_x || min_y > max_y {
        return;
    }
    let colors = [a.color.to_array(), b.color.to_array(), c.color.to_array()];
    for y in min_y..=max_y {
        let py = y as f32 + 0.5;
        for x in min_x..=max_x {
            let px = x as f32 + 0.5;
            let w0 = ((bx - px) * (cy - py) - (by - py) * (cx - px)) / area;
            let w1 = ((cx - px) * (ay - py) - (cy - py) * (ax - px)) / area;
            let w2 = 1.0 - w0 - w1;
            if w0 < -0.0001 || w1 < -0.0001 || w2 < -0.0001 {
                continue;
            }
            let mut color = [0.0_f32; 4];
            for (channel, value) in color.iter_mut().enumerate() {
                *value = w0 * f32::from(colors[0][channel])
                    + w1 * f32::from(colors[1][channel])
                    + w2 * f32::from(colors[2][channel]);
            }
            let u = w0 * a.uv.x + w1 * b.uv.x + w2 * c.uv.x;
            let v = w0 * a.uv.y + w1 * b.uv.y + w2 * c.uv.y;
            let texel = atlas.sample(pos2(u, v));
            let alpha = (color[3] * texel[3] / 255.0).clamp(0.0, 255.0);
            let src = [
                (color[0] * texel[0] / 255.0).clamp(0.0, 255.0),
                (color[1] * texel[1] / 255.0).clamp(0.0, 255.0),
                (color[2] * texel[2] / 255.0).clamp(0.0, 255.0),
                alpha,
            ];
            let inverse = 1.0 - alpha / 255.0;
            let index = ((y * canvas.width + x) * 4) as usize;
            let dst = &mut canvas.pixels[index..index + 4];
            for (channel, target) in dst.iter_mut().enumerate() {
                let blended = src[channel] + f32::from(*target) * inverse;
                *target = blended.round().clamp(0.0, 255.0) as u8;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dump_creates_all_distinct_non_blank_pngs() {
        let unique = std::time::SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|value| value.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!(
            "video_dupes_ui_screens_{}_{unique}",
            std::process::id()
        ));
        let files = dump_all(&dir).expect("снимки должны сгенерироваться");
        assert_eq!(files.len(), 13);
        let names: Vec<String> = files
            .iter()
            .map(|path| {
                path.file_name()
                    .map(|name| name.to_string_lossy().into_owned())
                    .unwrap_or_default()
            })
            .collect();
        assert_eq!(
            names,
            [
                "01-video.png",
                "02-photo.png",
                "03-music.png",
                "04-documents.png",
                "05-cleanup.png",
                "06-space.png",
                "07-tails.png",
                "08-sort-targets.png",
                "09-smart-sort.png",
                "10-charts.png",
                "11-compare.png",
                "12-review.png",
                "13-analysis-errors.png",
            ]
        );
        let mut hashes = HashSet::new();
        for file in &files {
            let bytes = fs::read(file).expect("файл снимка должен читаться");
            assert!(bytes.starts_with(b"\x89PNG\r\n\x1a\n"), "{file:?}");
            let image = image::load_from_memory(&bytes)
                .expect("валидный PNG")
                .to_rgba8();
            assert_eq!(
                (image.width(), image.height()),
                (WIDTH as u32, HEIGHT as u32)
            );
            let mut colors = HashSet::new();
            let mut hash = 0xcbf2_9ce4_8422_2325_u64;
            for pixel in image.pixels().step_by(37) {
                let [r, g, b, _] = pixel.0;
                colors.insert((r / 16, g / 16, b / 16));
                hash ^= u64::from(r)
                    | (u64::from(g) << 8)
                    | (u64::from(b) << 16)
                    | (u64::from(pixel.0[3]) << 24);
                hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
            }
            assert!(
                colors.len() > 20,
                "{file:?}: снимок слишком однотонный ({} оттенков)",
                colors.len()
            );
            assert!(
                hashes.insert(hash),
                "{file:?}: снимок совпадает с другим экраном"
            );
        }
        let _ = fs::remove_dir_all(&dir);
    }
}
