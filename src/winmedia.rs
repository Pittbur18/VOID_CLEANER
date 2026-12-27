//! Автономные мультимедийные возможности Windows:
//! * обложки и превью-кадры через оболочку (`IShellItemImageFactory`);
//! * метаданные и кадры для dHash через Media Foundation (`IMFSourceReader`).

use std::ffi::c_void;
use std::path::Path;

use windows::Win32::Foundation::SIZE;
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAP, BITMAPINFO, BITMAPINFOHEADER, DIB_RGB_COLORS, GetDC, GetDIBits, GetObjectW,
    HBITMAP, HDC, HGDIOBJ, ReleaseDC,
};
use windows::Win32::Media::MediaFoundation::{
    IMFAttributes, IMFMediaType, IMFSample, IMFSourceReader, MF_ACCESSMODE_READ, MF_FILEFLAGS_NONE,
    MF_MT_AUDIO_AVG_BYTES_PER_SECOND, MF_MT_AUDIO_NUM_CHANNELS, MF_MT_AUDIO_SAMPLES_PER_SECOND,
    MF_MT_AVG_BITRATE, MF_MT_DEFAULT_STRIDE, MF_MT_FRAME_SIZE, MF_MT_MAJOR_TYPE, MF_MT_SUBTYPE,
    MF_MT_VIDEO_ROTATION, MF_OPENMODE_FAIL_IF_NOT_EXIST, MF_PD_DURATION,
    MF_SOURCE_READER_ALL_STREAMS, MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING,
    MF_SOURCE_READER_FIRST_AUDIO_STREAM, MF_SOURCE_READER_FIRST_VIDEO_STREAM,
    MF_SOURCE_READER_MEDIASOURCE, MF_SOURCE_READERF_CURRENTMEDIATYPECHANGED,
    MF_SOURCE_READERF_ENDOFSTREAM, MF_SOURCE_READERF_ERROR, MF_VERSION, MFCreateAttributes,
    MFCreateFile, MFCreateMediaType, MFCreateSourceReaderFromByteStream,
    MFCreateSourceReaderFromURL, MFMediaType_Video, MFSTARTUP_FULL, MFShutdown, MFStartup,
    MFVideoFormat_AV1, MFVideoFormat_H263, MFVideoFormat_H264, MFVideoFormat_HEVC,
    MFVideoFormat_M4S2, MFVideoFormat_MJPG, MFVideoFormat_MP4S, MFVideoFormat_MP4V,
    MFVideoFormat_MP43, MFVideoFormat_MPEG2, MFVideoFormat_MPG1, MFVideoFormat_RGB32,
    MFVideoFormat_Theora, MFVideoFormat_VP80, MFVideoFormat_VP90, MFVideoFormat_WMV1,
    MFVideoFormat_WMV2, MFVideoFormat_WMV3, MFVideoFormat_WVC1,
};
use windows::Win32::System::Com::StructuredStorage::PROPVARIANT;
use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx, CoUninitialize};
use windows::Win32::System::Variant::{VT_I4, VT_I8, VT_UI4, VT_UI8};
use windows::Win32::UI::Shell::{
    IShellItemImageFactory, SHCreateItemFromParsingName, SIIGBF_BIGGERSIZEOK, SIIGBF_SCALEUP,
    SIIGBF_THUMBNAILONLY, UrlCreateFromPathW,
};
use windows::core::{GUID, PCWSTR, PWSTR};

use crate::similar::{VideoMeta, dhash_from_gray};

const VIDEO_STREAM: u32 = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;
const AUDIO_STREAM: u32 = MF_SOURCE_READER_FIRST_AUDIO_STREAM.0 as u32;
const ALL_STREAMS: u32 = MF_SOURCE_READER_ALL_STREAMS.0 as u32;
const MEDIA_SOURCE: u32 = MF_SOURCE_READER_MEDIASOURCE.0 as u32;
const BG: [u8; 4] = [11, 11, 13, 255];
const TICKS_PER_SECOND: f64 = 10_000_000.0;
const KEY_FRAME_FRACTIONS: [f64; 4] = [0.15, 0.40, 0.65, 0.85];

pub struct NativeAnalysis {
    pub meta: VideoMeta,
    pub hashes: Vec<u64>,
}

pub struct NativePreview {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

/// Аудиопараметры, которые удаётся получить из Media Foundation без
/// декодирования звука. Используются как запасной источник для `lofty`.
#[derive(Debug)]
pub struct AudioMeta {
    pub duration_sec: f64,
    pub bitrate_kbps: u32,
    pub sample_rate: u32,
    pub channels: u8,
}

struct ComGuard;

impl Drop for ComGuard {
    fn drop(&mut self) {
        unsafe { CoUninitialize() };
    }
}

fn init_com() -> Result<ComGuard, String> {
    unsafe {
        CoInitializeEx(None, COINIT_APARTMENTTHREADED)
            .ok()
            .map_err(|error| format!("не удалось инициализировать COM: {error}"))?;
    }
    Ok(ComGuard)
}

struct MfGuard;

impl Drop for MfGuard {
    fn drop(&mut self) {
        unsafe {
            let _ = MFShutdown();
        }
    }
}

fn start_media_foundation() -> Result<MfGuard, String> {
    unsafe {
        MFStartup(MF_VERSION, MFSTARTUP_FULL)
            .map_err(|error| format!("не удалось запустить Media Foundation: {error}"))?;
    }
    Ok(MfGuard)
}

fn wide_path(path: &Path) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;

    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|directory| directory.join(path))
            .unwrap_or_else(|_| path.to_path_buf())
    };
    let mut wide: Vec<u16> = absolute.as_os_str().encode_wide().collect();
    // MFCreateSourceReaderFromURL не любит префикс расширенной длины.
    if wide.starts_with(&[b'\\' as u16, b'\\' as u16, b'?' as u16, b'\\' as u16]) {
        wide.drain(..4);
    }
    wide.push(0);
    wide
}

/// Превью-кадр от штатного обработчика оболочек Windows. Работает без
/// сторонних программ и использует системные декодеры и кеш миниатюр.
pub fn shell_thumbnail(path: &Path, width: u32, height: u32) -> Result<NativePreview, String> {
    if width == 0 || height == 0 || width > i32::MAX as u32 || height > i32::MAX as u32 {
        return Err("некорректный размер превью".into());
    }
    let _com = init_com()?;
    let wide = wide_path(path);
    unsafe {
        let factory: IShellItemImageFactory =
            SHCreateItemFromParsingName(PCWSTR(wide.as_ptr()), None)
                .map_err(|error| format!("оболочка Windows не открыла файл: {error}"))?;
        let bitmap = factory
            .GetImage(
                SIZE {
                    cx: width as i32,
                    cy: height as i32,
                },
                SIIGBF_THUMBNAILONLY | SIIGBF_SCALEUP | SIIGBF_BIGGERSIZEOK,
            )
            .map_err(|error| format!("оболочка Windows не создала миниатюру: {error}"))?;
        let _bitmap = BitmapGuard(bitmap);
        let (source_width, source_height, rgba) = bitmap_rgba(bitmap)?;
        if source_width == 0 || source_height == 0 {
            return Err("оболочка Windows вернула пустую миниатюру".into());
        }
        let rgba = fit_on_canvas(rgba, source_width, source_height, width, height);
        Ok(NativePreview {
            width,
            height,
            rgba,
        })
    }
}

/// Быстрая миниатюра для строки списка: сначала `IShellItemImageFactory`,
/// затем декодирование `image` (фото/обложки), затем первый кадр
/// через Media Foundation (видео без обложки).
pub fn row_thumbnail(path: &Path, width: u32, height: u32) -> Result<NativePreview, String> {
    let shell_error = match shell_thumbnail(path, width, height) {
        Ok(preview) => return Ok(preview),
        Err(error) => error,
    };
    if let Ok(image) = image::open(path) {
        let resized = image.resize(width, height, image::imageops::FilterType::Triangle);
        let rgba = resized.to_rgba8();
        let (source_width, source_height) = (rgba.width(), rgba.height());
        let rgba = fit_on_canvas(rgba.into_raw(), source_width, source_height, width, height);
        return Ok(NativePreview {
            width,
            height,
            rgba,
        });
    }
    match media_foundation_thumbnail(path, width, height) {
        Ok(preview) => Ok(preview),
        Err(mf_error) => Err(format!(
            "оболочка Windows: {shell_error}; image: не удалось декодировать; Media Foundation: {mf_error}"
        )),
    }
}

fn media_foundation_thumbnail(
    path: &Path,
    width: u32,
    height: u32,
) -> Result<NativePreview, String> {
    if !path.is_file() {
        return Err(format!("файл недоступен: {}", path.display()));
    }
    let _com = init_com()?;
    let _mf = start_media_foundation()?;
    let duration = probe_video(path)
        .map(|meta| meta.duration_sec)
        .unwrap_or(0.0);
    unsafe {
        let reader = open_source_reader(path)?;
        select_first_video(&reader)?;
        configure_rgb32(&reader)?;
        let output_type = reader
            .GetCurrentMediaType(VIDEO_STREAM)
            .map_err(|error| format!("Media Foundation не вернула тип вывода: {error}"))?;
        let frame_size = output_type
            .GetUINT64(&MF_MT_FRAME_SIZE)
            .map_err(|error| format!("Media Foundation не вернула размер RGB-кадра: {error}"))?;
        let frame_width = (frame_size >> 32) as u32;
        let frame_height = frame_size as u32;
        if frame_width == 0 || frame_height == 0 {
            return Err("Media Foundation вернула нулевой размер RGB-кадра".into());
        }
        let mut stride = output_type
            .GetUINT32(&MF_MT_DEFAULT_STRIDE)
            .map(|value| value as i32)
            .unwrap_or(frame_width as i32 * 4);
        if stride == 0 {
            stride = frame_width as i32 * 4;
        }
        let time = if duration > 0.0 {
            (duration * 0.15).min((duration - 0.05).max(0.0))
        } else {
            0.0
        };
        let sample = thumbnail_sample_at(&reader, time)?;
        let buffer = sample
            .ConvertToContiguousBuffer()
            .map_err(|error| format!("кадр не преобразован в непрерывный буфер: {error}"))?;
        let mut data = std::ptr::null_mut::<u8>();
        let mut max_length = 0_u32;
        let mut current_length = 0_u32;
        buffer
            .Lock(&mut data, Some(&mut max_length), Some(&mut current_length))
            .map_err(|error| format!("блокировка буфера кадра: {error}"))?;
        let result = if current_length <= max_length && !data.is_null() {
            let pixels = std::slice::from_raw_parts(data, current_length as usize);
            rgb32_frame_to_rgba(pixels, frame_width, frame_height, stride)
        } else {
            Err("Media Foundation вернула некорректный буфер кадра".into())
        };
        let unlock = buffer.Unlock();
        let rgba = result?;
        unlock.map_err(|error| format!("разблокировка буфера кадра: {error}"))?;
        let rgba = fit_on_canvas(rgba, frame_width, frame_height, width, height);
        Ok(NativePreview {
            width,
            height,
            rgba,
        })
    }
}

/// Универсальная обёртка для превью: сначала нативный Shell, затем ffmpeg,
/// если он необязательно присутствует рядом с программой или в PATH.
pub fn preview_with_fallback(
    tools: Option<&crate::similar::MediaTools>,
    path: &Path,
    width: u32,
    height: u32,
) -> Result<crate::similar::PreviewImage, String> {
    use crate::similar::{PreviewImage, ffprobe_video, load_preview_ffmpeg};

    let mut meta = probe_video(path).ok();
    if meta.is_none() {
        if let Some(tools) = tools {
            meta = ffprobe_video(tools, path).ok();
        }
    }

    match shell_thumbnail(path, width, height) {
        Ok(image) => Ok(PreviewImage {
            width: image.width,
            height: image.height,
            rgba: image.rgba,
            meta,
        }),
        Err(native_error) => {
            let Some(tools) = tools else {
                return Err(format!(
                    "встроенный механизм Windows не смог получить превью-кадр: {native_error}"
                ));
            };
            let mut image = load_preview_ffmpeg(tools, path, width, height)
                .map_err(|ff_error| format!("Windows: {native_error}; ffmpeg: {ff_error}"))?;
            if meta.is_some() {
                image.meta = meta;
            }
            Ok(image)
        }
    }
}

struct BitmapGuard(HBITMAP);

impl Drop for BitmapGuard {
    fn drop(&mut self) {
        unsafe {
            let _ = windows::Win32::Graphics::Gdi::DeleteObject(HGDIOBJ(self.0.0));
        }
    }
}

struct DcGuard(HDC);

impl Drop for DcGuard {
    fn drop(&mut self) {
        unsafe {
            ReleaseDC(None, self.0);
        }
    }
}

/// Превращает HBITMAP (DDB или DIB) в непрозрачные пиксели RGBA.
unsafe fn bitmap_rgba(bitmap: HBITMAP) -> Result<(u32, u32, Vec<u8>), String> {
    let mut info = BITMAP::default();
    let copied = unsafe {
        GetObjectW(
            HGDIOBJ(bitmap.0),
            std::mem::size_of::<BITMAP>() as i32,
            Some((&mut info as *mut BITMAP).cast::<c_void>()),
        )
    };
    if copied == 0 {
        return Err("GetObjectW не прочитал параметры HBITMAP".into());
    }
    let width = u32::try_from(info.bmWidth).map_err(|_| "некорректная ширина HBITMAP")?;
    let height = u32::try_from(info.bmHeight).map_err(|_| "некорректная высота HBITMAP")?;
    if width == 0 || height == 0 {
        return Err("HBITMAP имеет нулевой размер".into());
    }

    let mut bitmap_info = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: info.bmWidth,
            // Отрицательная высота просит GDI вернуть строки сверху вниз.
            biHeight: -info.bmHeight,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };

    let dc = unsafe { GetDC(None) };
    if dc.0.is_null() {
        return Err("GetDC вернул пустой контекст устройства".into());
    }
    let _dc = DcGuard(dc);
    let first = unsafe {
        GetDIBits(
            dc,
            bitmap,
            0,
            height,
            None,
            &mut bitmap_info,
            DIB_RGB_COLORS,
        )
    };
    if first == 0 {
        return Err("GDI не смог определить формат пикселей миниатюры".into());
    }

    let mut pixels = vec![0_u8; width as usize * height as usize * 4];
    let lines = unsafe {
        GetDIBits(
            dc,
            bitmap,
            0,
            height,
            Some(pixels.as_mut_ptr().cast::<c_void>()),
            &mut bitmap_info,
            DIB_RGB_COLORS,
        )
    };
    if lines == 0 {
        return Err("GDI не смог скопировать пиксели миниатюры".into());
    }
    // 32-битный DIB хранит пиксели как BGRA; для видео альфа не нужна.
    for pixel in pixels.chunks_exact_mut(4) {
        pixel.swap(0, 2);
        pixel[3] = 255;
    }
    Ok((width, height, pixels))
}

/// Вписывает миниатюру в прямоугольник 16:9 (или 16:10 для списка),
/// заполняя поля фоном интерфейса.
fn fit_on_canvas(
    rgba: Vec<u8>,
    source_width: u32,
    source_height: u32,
    width: u32,
    height: u32,
) -> Vec<u8> {
    if source_width == width
        && source_height == height
        && rgba.len() == width as usize * height as usize * 4
    {
        return rgba;
    }
    let mut output = vec![0_u8; width as usize * height as usize * 4];
    for pixel in output.chunks_exact_mut(4) {
        pixel.copy_from_slice(&BG);
    }
    if source_width == 0
        || source_height == 0
        || rgba.len() < source_width as usize * source_height as usize * 4
    {
        return output;
    }

    let scale = (width as f64 / source_width as f64).min(height as f64 / source_height as f64);
    let fitted_width = ((source_width as f64 * scale).round() as u32).clamp(1, width);
    let fitted_height = ((source_height as f64 * scale).round() as u32).clamp(1, height);
    let left = (width - fitted_width) / 2;
    let top = (height - fitted_height) / 2;

    for y in 0..fitted_height {
        let source_y = ((y as f32 + 0.5) * source_height as f32 / fitted_height as f32 - 0.5)
            .clamp(0.0, (source_height - 1) as f32);
        let y0 = source_y.floor() as usize;
        let y1 = (y0 + 1).min(source_height as usize - 1);
        let fy = source_y - y0 as f32;
        for x in 0..fitted_width {
            let source_x = ((x as f32 + 0.5) * source_width as f32 / fitted_width as f32 - 0.5)
                .clamp(0.0, (source_width - 1) as f32);
            let x0 = source_x.floor() as usize;
            let x1 = (x0 + 1).min(source_width as usize - 1);
            let fx = source_x - x0 as f32;
            let target = ((top + y) as usize * width as usize + (left + x) as usize) * 4;
            for channel in 0..4 {
                let a = rgba[(y0 * source_width as usize + x0) * 4 + channel] as f32;
                let b = rgba[(y0 * source_width as usize + x1) * 4 + channel] as f32;
                let c = rgba[(y1 * source_width as usize + x0) * 4 + channel] as f32;
                let d = rgba[(y1 * source_width as usize + x1) * 4 + channel] as f32;
                let value = a + (b - a) * fx + (c - a) * fy + (a - b - c + d) * fx * fy;
                output[target + channel] = value.round().clamp(0.0, 255.0) as u8;
            }
            output[target + 3] = 255;
        }
    }
    output
}

unsafe fn select_first_video(reader: &IMFSourceReader) -> Result<(), String> {
    unsafe {
        reader
            .SetStreamSelection(ALL_STREAMS, false)
            .map_err(|error| format!("Media Foundation не отключил лишние потоки: {error}"))?;
        reader
            .SetStreamSelection(VIDEO_STREAM, true)
            .map_err(|error| format!("в файле не найден видеопоток: {error}"))?;
    }
    Ok(())
}

unsafe fn select_first_audio(reader: &IMFSourceReader) -> Result<(), String> {
    unsafe {
        reader
            .SetStreamSelection(ALL_STREAMS, false)
            .map_err(|error| format!("Media Foundation не отключила лишние потоки: {error}"))?;
        reader
            .SetStreamSelection(AUDIO_STREAM, true)
            .map_err(|error| format!("в файле не найден аудиопоток: {error}"))?;
    }
    Ok(())
}

unsafe fn open_source_reader(path: &Path) -> Result<IMFSourceReader, String> {
    let wide = wide_path(path);
    let mut url = vec![0_u16; 32_768];
    let mut url_length = url.len() as u32;
    unsafe {
        UrlCreateFromPathW(
            PCWSTR(wide.as_ptr()),
            PWSTR(url.as_mut_ptr()),
            &mut url_length,
            0,
        )
        .map_err(|error| format!("не удалось преобразовать путь в file URL: {error}"))?;
    }
    let mut attributes: Option<IMFAttributes> = None;
    unsafe {
        MFCreateAttributes(&mut attributes, 1)
            .map_err(|error| format!("MFCreateAttributes: {error}"))?;
    }
    let attributes = attributes.ok_or_else(|| "MFCreateAttributes вернул NULL".to_string())?;
    unsafe {
        attributes
            .SetUINT32(&MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING, 1)
            .map_err(|error| format!("настройка обработки видео: {error}"))?;
        MFCreateSourceReaderFromURL(PCWSTR(url.as_ptr()), Some(&attributes))
            .map_err(|error| format!("Media Foundation не открыла видео: {error}"))
    }
}

/// Запасное открытие через собственный файловый байтовый поток. Некоторые
/// обработчики URL возвращают `E_ACCESSDENIED` для локальных файлов; этот
/// путь не зависит от URL-схемы и подходит для чтения аудиометаданных.
unsafe fn open_audio_source_reader(path: &Path) -> Result<IMFSourceReader, String> {
    let wide = wide_path(path);
    unsafe {
        let stream = MFCreateFile(
            MF_ACCESSMODE_READ,
            MF_OPENMODE_FAIL_IF_NOT_EXIST,
            MF_FILEFLAGS_NONE,
            PCWSTR(wide.as_ptr()),
        )
        .map_err(|error| format!("Media Foundation не открыла аудиофайл: {error}"))?;
        MFCreateSourceReaderFromByteStream(&stream, None)
            .map_err(|error| format!("Media Foundation не создала аудиопоток: {error}"))
    }
}

unsafe fn native_media_type(reader: &IMFSourceReader) -> Result<IMFMediaType, String> {
    unsafe {
        reader
            .GetNativeMediaType(VIDEO_STREAM, 0)
            .map_err(|error| format!("Media Foundation не нашла видеопоток: {error}"))
    }
}

fn prop_u64(value: &PROPVARIANT) -> Option<u64> {
    unsafe {
        let inner = &value.Anonymous.Anonymous;
        let data = &inner.Anonymous;
        match inner.vt {
            VT_UI8 => Some(data.uhVal),
            VT_I8 => u64::try_from(data.hVal).ok(),
            VT_UI4 => Some(u64::from(data.ulVal)),
            VT_I4 => u64::try_from(data.lVal).ok(),
            _ => None,
        }
    }
}

fn codec_name(subtype: GUID) -> &'static str {
    if subtype == MFVideoFormat_H264 {
        "h264"
    } else if subtype == MFVideoFormat_HEVC {
        "hevc"
    } else if subtype == MFVideoFormat_AV1 {
        "av1"
    } else if subtype == MFVideoFormat_VP90 {
        "vp9"
    } else if subtype == MFVideoFormat_VP80 {
        "vp8"
    } else if subtype == MFVideoFormat_MP4V || subtype == MFVideoFormat_MP4S {
        "mpeg4"
    } else if subtype == MFVideoFormat_MP43 {
        "msmpeg4v3"
    } else if subtype == MFVideoFormat_MPEG2 {
        "mpeg2video"
    } else if subtype == MFVideoFormat_MPG1 {
        "mpeg1video"
    } else if subtype == MFVideoFormat_MJPG {
        "mjpeg"
    } else if subtype == MFVideoFormat_WMV1
        || subtype == MFVideoFormat_WMV2
        || subtype == MFVideoFormat_WMV3
    {
        "wmv"
    } else if subtype == MFVideoFormat_WVC1 {
        "vc1"
    } else if subtype == MFVideoFormat_H263 {
        "h263"
    } else if subtype == MFVideoFormat_M4S2 {
        "mpeg4"
    } else if subtype == MFVideoFormat_Theora {
        "theora"
    } else {
        "unknown"
    }
}

unsafe fn read_meta(
    reader: &IMFSourceReader,
    native: &IMFMediaType,
    path: &Path,
) -> Result<VideoMeta, String> {
    unsafe {
        let duration_ticks = reader
            .GetPresentationAttribute(MEDIA_SOURCE, &MF_PD_DURATION)
            .ok()
            .and_then(|value| prop_u64(&value))
            .filter(|ticks| *ticks > 0)
            .ok_or_else(|| "Media Foundation не вернула длительность видео".to_string())?;
        let duration_sec = duration_ticks as f64 / TICKS_PER_SECOND;

        let frame_size = native
            .GetUINT64(&MF_MT_FRAME_SIZE)
            .map_err(|error| format!("Media Foundation не вернула размер кадра: {error}"))?;
        let mut width = (frame_size >> 32) as u32;
        let mut height = frame_size as u32;
        if width == 0 || height == 0 {
            return Err("Media Foundation вернула нулевое разрешение видео".into());
        }
        let rotation = native.GetUINT32(&MF_MT_VIDEO_ROTATION).unwrap_or(0);
        if rotation == 90 || rotation == 270 {
            std::mem::swap(&mut width, &mut height);
        }

        let codec = native
            .GetGUID(&MF_MT_SUBTYPE)
            .map(codec_name)
            .unwrap_or("unknown");
        let mut bitrate = native
            .GetUINT32(&MF_MT_AVG_BITRATE)
            .map(u64::from)
            .unwrap_or(0);
        if bitrate == 0 {
            let file_size = std::fs::metadata(path)
                .map(|metadata| metadata.len())
                .unwrap_or(0);
            bitrate = (file_size as f64 * 8.0 / duration_sec).round() as u64;
        }

        Ok(VideoMeta {
            duration_sec,
            width,
            height,
            codec: codec.to_string(),
            bitrate,
        })
    }
}

/// Метаданные из встроенного Media Foundation. Не требует ffprobe.
pub fn probe_video(path: &Path) -> Result<VideoMeta, String> {
    if !path.is_file() {
        return Err(format!("файл недоступен: {}", path.display()));
    }
    let _com = init_com()?;
    let _mf = start_media_foundation()?;
    unsafe {
        let reader = open_source_reader(path)?;
        select_first_video(&reader)?;
        let native = native_media_type(&reader)?;
        read_meta(&reader, &native, path)
    }
}

/// Читает длительность, битрейт и параметры первого аудиопотока через
/// `IMFSourceReader`. Полезно для переименованных MP4/AAC и файлов с
/// повреждёнными тегами, которые не разбирает `lofty`.
pub fn probe_audio(path: &Path) -> Result<AudioMeta, String> {
    if !path.is_file() {
        return Err(format!("файл недоступен: {}", path.display()));
    }
    let _com = init_com()?;
    let _mf = start_media_foundation()?;
    unsafe {
        let reader = open_audio_source_reader(path)?;
        select_first_audio(&reader)?;
        let native = reader
            .GetNativeMediaType(AUDIO_STREAM, 0)
            .map_err(|error| format!("Media Foundation не нашла аудиопоток: {error}"))?;
        let duration_ticks = reader
            .GetPresentationAttribute(MEDIA_SOURCE, &MF_PD_DURATION)
            .ok()
            .and_then(|value| prop_u64(&value))
            .filter(|ticks| *ticks > 0)
            .ok_or_else(|| "Media Foundation не вернула длительность аудио".to_string())?;
        let duration_sec = duration_ticks as f64 / TICKS_PER_SECOND;
        let sample_rate = native
            .GetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND)
            .unwrap_or(0);
        let channels = native
            .GetUINT32(&MF_MT_AUDIO_NUM_CHANNELS)
            .unwrap_or(0)
            .min(u32::from(u8::MAX)) as u8;
        let mut bitrate_kbps = native
            .GetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND)
            .ok()
            .map(|bytes_per_second| {
                u32::try_from(u64::from(bytes_per_second).saturating_mul(8) / 1000)
                    .unwrap_or(u32::MAX)
            })
            .unwrap_or(0);
        if bitrate_kbps == 0 {
            bitrate_kbps = native
                .GetUINT32(&MF_MT_AVG_BITRATE)
                .ok()
                .map(|bits_per_second| bits_per_second / 1000)
                .unwrap_or(0);
        }
        if bitrate_kbps == 0 && duration_sec > 0.0 {
            let file_size = std::fs::metadata(path)
                .map(|metadata| metadata.len())
                .unwrap_or(0);
            bitrate_kbps =
                u32::try_from((file_size as f64 * 8.0 / duration_sec / 1000.0).round() as u64)
                    .unwrap_or(u32::MAX);
        }
        Ok(AudioMeta {
            duration_sec,
            bitrate_kbps,
            sample_rate,
            channels,
        })
    }
}

/// Метаданные + dHash четырёх ключевых кадров (15%, 40%, 65%, 85%).
pub fn analyze_video(path: &Path) -> Result<NativeAnalysis, String> {
    if !path.is_file() {
        return Err(format!("файл недоступен: {}", path.display()));
    }
    let _com = init_com()?;
    let _mf = start_media_foundation()?;
    unsafe {
        let reader = open_source_reader(path)?;
        select_first_video(&reader)?;
        let native = native_media_type(&reader)?;
        let meta = read_meta(&reader, &native, path)?;
        configure_rgb32(&reader)?;
        let output_type = reader
            .GetCurrentMediaType(VIDEO_STREAM)
            .map_err(|error| format!("Media Foundation не вернула тип вывода: {error}"))?;
        let frame_size = output_type
            .GetUINT64(&MF_MT_FRAME_SIZE)
            .map_err(|error| format!("Media Foundation не вернула размер RGB-кадра: {error}"))?;
        let frame_width = (frame_size >> 32) as u32;
        let frame_height = frame_size as u32;
        if frame_width == 0 || frame_height == 0 {
            return Err("Media Foundation вернула нулевой размер RGB-кадра".into());
        }
        let mut stride = output_type
            .GetUINT32(&MF_MT_DEFAULT_STRIDE)
            .map(|value| value as i32)
            .unwrap_or(frame_width as i32 * 4);
        if stride == 0 {
            stride = frame_width as i32 * 4;
        }
        let hashes = keyframe_hashes(
            &reader,
            meta.duration_sec,
            frame_width,
            frame_height,
            stride,
        )?;
        Ok(NativeAnalysis { meta, hashes })
    }
}

unsafe fn configure_rgb32(reader: &IMFSourceReader) -> Result<(), String> {
    unsafe {
        let media_type =
            MFCreateMediaType().map_err(|error| format!("MFCreateMediaType: {error}"))?;
        media_type
            .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
            .map_err(|error| format!("Media Foundation: тип видео: {error}"))?;
        media_type
            .SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_RGB32)
            .map_err(|error| format!("Media Foundation: формат RGB32: {error}"))?;
        reader
            .SetCurrentMediaType(VIDEO_STREAM, None, &media_type)
            .map_err(|error| format!("Media Foundation не включила декодирование в RGB32: {error}"))
    }
}

unsafe fn keyframe_hashes(
    reader: &IMFSourceReader,
    duration: f64,
    width: u32,
    height: u32,
    stride: i32,
) -> Result<Vec<u64>, String> {
    let mut hashes = Vec::with_capacity(KEY_FRAME_FRACTIONS.len());
    let mut last_error = String::new();
    for fraction in KEY_FRAME_FRACTIONS {
        let time = (duration * fraction).min((duration - 0.05).max(0.0));
        match unsafe { frame_hash_at(reader, time, width, height, stride) } {
            Ok(hash) => hashes.push(hash),
            Err(error) => last_error = error,
        }
    }
    if hashes.len() < 3 {
        return Err(if last_error.is_empty() {
            "Media Foundation не вернула ключевые кадры".to_string()
        } else {
            format!("не удалось получить ключевые кадры через Media Foundation: {last_error}")
        });
    }
    Ok(hashes)
}

unsafe fn frame_hash_at(
    reader: &IMFSourceReader,
    time: f64,
    width: u32,
    height: u32,
    stride: i32,
) -> Result<u64, String> {
    let ticks = (time * TICKS_PER_SECOND)
        .round()
        .clamp(0.0, i64::MAX as f64) as i64;
    let mut position = PROPVARIANT::default();
    unsafe {
        let inner = &mut *position.Anonymous.Anonymous;
        inner.vt = VT_I8;
        inner.Anonymous.hVal = ticks;
        reader
            .SetCurrentPosition(&GUID::zeroed(), &position)
            .map_err(|error| format!("перемотка на {time:.2} с: {error}"))?;
    }

    let error_flag = MF_SOURCE_READERF_ERROR.0 as u32;
    let end_flag = MF_SOURCE_READERF_ENDOFSTREAM.0 as u32;
    let changed_flag = MF_SOURCE_READERF_CURRENTMEDIATYPECHANGED.0 as u32;
    let mut pending: Option<IMFSample> = None;
    for _ in 0..4096 {
        let mut actual_stream = 0_u32;
        let mut flags = 0_u32;
        let mut timestamp = 0_i64;
        let mut sample: Option<IMFSample> = None;
        unsafe {
            reader
                .ReadSample(
                    VIDEO_STREAM,
                    0,
                    Some(&mut actual_stream),
                    Some(&mut flags),
                    Some(&mut timestamp),
                    Some(&mut sample),
                )
                .map_err(|error| format!("чтение кадра на {time:.2} с: {error}"))?;
        }
        if flags & error_flag != 0 {
            if let Some(sample) = pending {
                return unsafe { sample_dhash(&sample, width, height, stride) };
            }
            return Err(format!("ошибка декодирования кадра на {time:.2} с"));
        }
        if flags & end_flag != 0 {
            if let Some(sample) = pending {
                return unsafe { sample_dhash(&sample, width, height, stride) };
            }
            return Err(format!("достигнут конец файла до кадра на {time:.2} с"));
        }
        if flags & changed_flag != 0 && sample.is_none() {
            continue;
        }
        if let Some(sample) = sample {
            // SetCurrentPosition перематывает на ключевой кадр не позже
            // запрошенного времени. Дочитываем до самого таймкода, чтобы
            // сравнивать одинаковые моменты у роликов с разными GOP.
            if timestamp >= ticks {
                return unsafe { sample_dhash(&sample, width, height, stride) };
            }
            pending = Some(sample);
        }
    }
    if let Some(sample) = pending {
        return unsafe { sample_dhash(&sample, width, height, stride) };
    }
    Err(format!("кадр на {time:.2} с не получен за 4096 сэмплов"))
}

unsafe fn thumbnail_sample_at(reader: &IMFSourceReader, time: f64) -> Result<IMFSample, String> {
    let ticks = (time * TICKS_PER_SECOND)
        .round()
        .clamp(0.0, i64::MAX as f64) as i64;
    let mut position = PROPVARIANT::default();
    unsafe {
        let inner = &mut *position.Anonymous.Anonymous;
        inner.vt = VT_I8;
        inner.Anonymous.hVal = ticks;
        reader
            .SetCurrentPosition(&GUID::zeroed(), &position)
            .map_err(|error| format!("перемотка на {time:.2} с: {error}"))?;
    }
    let error_flag = MF_SOURCE_READERF_ERROR.0 as u32;
    let end_flag = MF_SOURCE_READERF_ENDOFSTREAM.0 as u32;
    let changed_flag = MF_SOURCE_READERF_CURRENTMEDIATYPECHANGED.0 as u32;
    let mut pending: Option<IMFSample> = None;
    for _ in 0..4096 {
        let mut actual_stream = 0_u32;
        let mut flags = 0_u32;
        let mut timestamp = 0_i64;
        let mut sample: Option<IMFSample> = None;
        unsafe {
            reader
                .ReadSample(
                    VIDEO_STREAM,
                    0,
                    Some(&mut actual_stream),
                    Some(&mut flags),
                    Some(&mut timestamp),
                    Some(&mut sample),
                )
                .map_err(|error| format!("чтение кадра на {time:.2} с: {error}"))?;
        }
        if flags & error_flag != 0 {
            return pending.ok_or_else(|| format!("ошибка декодирования кадра на {time:.2} с"));
        }
        if flags & end_flag != 0 {
            return pending.ok_or_else(|| format!("достигнут конец файла до кадра на {time:.2} с"));
        }
        if flags & changed_flag != 0 && sample.is_none() {
            continue;
        }
        if let Some(sample) = sample {
            if timestamp >= ticks {
                return Ok(sample);
            }
            pending = Some(sample);
        }
    }
    pending.ok_or_else(|| format!("кадр на {time:.2} с не получен за 4096 сэмплов"))
}

fn rgb32_frame_to_rgba(
    pixels: &[u8],
    width: u32,
    height: u32,
    pitch: i32,
) -> Result<Vec<u8>, String> {
    let image_width = width as usize;
    let image_height = height as usize;
    if image_width == 0 || image_height == 0 {
        return Err("пустой кадр".into());
    }
    let stride = pitch.unsigned_abs() as usize;
    let required = stride
        .checked_mul(image_height)
        .ok_or_else(|| "слишком большой размер кадра".to_string())?;
    if stride < image_width * 4 || pixels.len() < required {
        return Err(format!(
            "буфер RGB32 короче кадра: {} байт вместо {required}",
            pixels.len()
        ));
    }
    let mut rgba = vec![0_u8; image_width * image_height * 4];
    for y in 0..image_height {
        let row = if pitch < 0 { image_height - 1 - y } else { y };
        let row_start = row * stride;
        for x in 0..image_width {
            let source = row_start + x * 4;
            let target = (y * image_width + x) * 4;
            rgba[target] = pixels[source + 2];
            rgba[target + 1] = pixels[source + 1];
            rgba[target + 2] = pixels[source];
            rgba[target + 3] = 255;
        }
    }
    Ok(rgba)
}

unsafe fn sample_dhash(
    sample: &IMFSample,
    width: u32,
    height: u32,
    stride: i32,
) -> Result<u64, String> {
    let buffer = unsafe {
        sample
            .ConvertToContiguousBuffer()
            .map_err(|error| format!("кадр не преобразован в непрерывный буфер: {error}"))?
    };
    let mut data = std::ptr::null_mut::<u8>();
    let mut max_length = 0_u32;
    let mut current_length = 0_u32;
    unsafe {
        buffer
            .Lock(&mut data, Some(&mut max_length), Some(&mut current_length))
            .map_err(|error| format!("блокировка буфера кадра: {error}"))?;
    }
    let result = if current_length <= max_length && !data.is_null() {
        let pixels = unsafe { std::slice::from_raw_parts(data, current_length as usize) };
        dhash_from_rgb32_pixels(pixels, width, height, stride)
    } else {
        Err("Media Foundation вернула некорректный буфер кадра".into())
    };
    let unlock = unsafe { buffer.Unlock() };
    let hash = result?;
    unlock.map_err(|error| format!("разблокировка буфера кадра: {error}"))?;
    Ok(hash)
}

/// Считает dHash из непрерывного кадра RGB32 (порядок байтов B, G, R, X).
/// `pitch` — шаг в байтах; отрицательное значение означает bottom-up кадр.
fn dhash_from_rgb32_pixels(
    pixels: &[u8],
    width: u32,
    height: u32,
    pitch: i32,
) -> Result<u64, String> {
    if width == 0 || height == 0 {
        return Err("пустой кадр".into());
    }
    let stride = pitch.unsigned_abs() as usize;
    let required = stride
        .checked_mul(height as usize)
        .ok_or_else(|| "слишком большой размер кадра".to_string())?;
    if stride < width as usize * 4 || pixels.len() < required {
        return Err(format!(
            "буфер RGB32 короче кадра: {} байт вместо {required}",
            pixels.len()
        ));
    }

    let mut gray = [0_u8; 72];
    let image_width = width as usize;
    let image_height = height as usize;
    for cell_y in 0..8 {
        let y0 = cell_y * image_height / 8;
        let y1 = ((cell_y + 1) * image_height / 8)
            .max(y0 + 1)
            .min(image_height);
        for cell_x in 0..9 {
            let x0 = cell_x * image_width / 9;
            let x1 = ((cell_x + 1) * image_width / 9)
                .max(x0 + 1)
                .min(image_width);
            let mut sum = 0_u64;
            let mut count = 0_u64;
            for y in y0..y1 {
                let row = if pitch < 0 { image_height - 1 - y } else { y };
                let row_start = row * stride;
                for x in x0..x1 {
                    let offset = row_start + x * 4;
                    let blue = u64::from(pixels[offset]);
                    let green = u64::from(pixels[offset + 1]);
                    let red = u64::from(pixels[offset + 2]);
                    sum += 77 * red + 150 * green + 29 * blue;
                    count += 1;
                }
            }
            gray[cell_y * 9 + cell_x] = ((sum + count * 128) / (count * 256)) as u8;
        }
    }
    dhash_from_gray(&gray)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rgb32_dhash_handles_top_down_and_bottom_up_frames() {
        let (width, height) = (18_u32, 16_u32);
        let stride = width as usize * 4;
        let mut top_down = vec![0_u8; stride * height as usize];
        for y in 0..height as usize {
            for x in 0..width as usize {
                let value = if (x / 2 + y / 2) % 2 == 0 { 20 } else { 220 };
                let offset = y * stride + x * 4;
                top_down[offset + 2] = value;
            }
        }
        let top_hash = dhash_from_rgb32_pixels(&top_down, width, height, stride as i32).unwrap();
        let mut bottom_up = Vec::with_capacity(top_down.len());
        for row in top_down.chunks_exact(stride).rev() {
            bottom_up.extend_from_slice(row);
        }
        let bottom_hash =
            dhash_from_rgb32_pixels(&bottom_up, width, height, -(stride as i32)).unwrap();
        assert_eq!(top_hash, bottom_hash);
        assert_ne!(top_hash, 0);
    }

    #[test]
    fn thumbnail_letterbox_preserves_aspect_ratio() {
        let (width, height) = (4_u32, 4_u32);
        let source = vec![255_u8; 4 * 4 * 4];
        let fitted = fit_on_canvas(source, width, height, 16, 8);
        assert_eq!(fitted.len(), 16 * 8 * 4);
        assert_eq!(&fitted[(4 * 16 + 3) * 4..(4 * 16 + 3) * 4 + 4], &BG);
        assert_eq!(&fitted[(4 * 16 + 8) * 4..(4 * 16 + 8) * 4 + 4], &[255; 4]);
    }
}
