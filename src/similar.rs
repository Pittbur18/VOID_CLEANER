//! Поиск пережатых дубликатов: метаданные и dHash ключевых кадров,
//! группировка по длительности и визуальному расстоянию. Основной движок —
//! встроенный Media Foundation Windows; ffmpeg/ffprobe используются лишь как
//! необязательный запасной вариант.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::progress::{Progress, Stage};
use crate::scan::FileInfo;

const KEY_FRAME_FRACTIONS: [f64; 4] = [0.15, 0.40, 0.65, 0.85];
pub const PREVIEW_WIDTH: u32 = 480;
pub const PREVIEW_HEIGHT: u32 = 270;

#[derive(Debug, Clone)]
pub struct MediaTools {
    pub ffmpeg: PathBuf,
    pub ffprobe: PathBuf,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
pub struct VideoMeta {
    pub duration_sec: f64,
    pub width: u32,
    pub height: u32,
    pub codec: String,
    pub bitrate: u64,
}

impl VideoMeta {
    pub fn resolution(&self) -> String {
        format!("{} x {}", self.width, self.height)
    }

    pub fn pixels(&self) -> u64 {
        u64::from(self.width).saturating_mul(u64::from(self.height))
    }

    pub fn quality_key(&self) -> (u64, u64) {
        (self.pixels(), self.bitrate)
    }
}

#[derive(Debug, Clone)]
pub struct SimilarCandidate {
    pub file: FileInfo,
    pub meta: VideoMeta,
    /// 3–4 dHash-подписи (по 64 бита) ключевых кадров.
    pub hashes: Vec<u64>,
}

#[derive(Debug, Clone)]
pub struct SimilarGroup {
    pub files: Vec<SimilarCandidate>,
    /// Максимальное среднее расстояние Хэмминга среди пар внутри группы.
    pub max_distance: f64,
}

impl SimilarGroup {
    pub fn total_bytes(&self) -> u64 {
        self.files.iter().map(|candidate| candidate.file.size).sum()
    }
}

#[derive(Debug, Default)]
pub struct SimilarOutcome {
    pub groups: Vec<SimilarGroup>,
    pub analyzed: usize,
    pub failed: usize,
    pub errors: Vec<String>,
}

/// Находит необязательный запасной комплект `ffmpeg` и `ffprobe` в `bin\`
/// рядом с exe, затем в самом каталоге exe, затем в `PATH`.
pub fn locate_tools() -> Option<MediaTools> {
    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|path| path.parent().map(Path::to_path_buf))
        .unwrap_or_else(|| PathBuf::from("."));
    let bin_dir = exe_dir.join("bin");
    let ffmpeg = find_tool("ffmpeg", &[bin_dir.clone(), exe_dir.clone()]);
    let ffprobe = find_tool("ffprobe", &[bin_dir.clone(), exe_dir.clone()]);
    match (ffmpeg, ffprobe) {
        (Some(ffmpeg), Some(ffprobe)) => Some(MediaTools { ffmpeg, ffprobe }),
        _ => None,
    }
}

fn find_tool(name: &str, directories: &[PathBuf]) -> Option<PathBuf> {
    for directory in directories {
        let candidate = directory.join(format!("{name}.exe"));
        if candidate.is_file() && command_works(&candidate, name) {
            return Some(candidate);
        }
    }
    let candidate = PathBuf::from(format!("{name}.exe"));
    if command_works(&candidate, name) {
        return Some(candidate);
    }
    None
}

fn command_works(program: &Path, name: &str) -> bool {
    hidden_command(program)
        .arg("-version")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
        && (program.is_absolute()
            || name.eq_ignore_ascii_case("ffmpeg")
            || name.eq_ignore_ascii_case("ffprobe"))
}

fn hidden_command(program: impl AsRef<OsStr>) -> Command {
    let mut command = Command::new(program);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    command.stdin(Stdio::null());
    command
}

pub fn ffprobe_video(tools: &MediaTools, path: &Path) -> Result<VideoMeta, String> {
    let output = hidden_command(&tools.ffprobe)
        .args([
            "-v",
            "error",
            "-print_format",
            "json",
            "-show_format",
            "-show_streams",
        ])
        .arg(path)
        .output()
        .map_err(|error| format!("не удалось запустить ffprobe: {error}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!(
            "ffprobe завершился с ошибкой: {}",
            stderr.trim().lines().last().unwrap_or("без описания")
        ));
    }
    parse_probe_json(&output.stdout)
}

/// Метаданные видео: сначала встроенный Media Foundation Windows, затем
/// необязательный ffprobe, если он есть.
pub fn probe_video(tools: Option<&MediaTools>, path: &Path) -> Result<VideoMeta, String> {
    #[cfg(windows)]
    {
        match crate::winmedia::probe_video(path) {
            Ok(meta) => Ok(meta),
            Err(native_error) => match tools {
                Some(tools) => ffprobe_video(tools, path)
                    .map_err(|fallback_error| format!("{native_error}; ffprobe: {fallback_error}")),
                None => Err(native_error),
            },
        }
    }
    #[cfg(not(windows))]
    {
        let tools = tools.ok_or_else(|| "для чтения метаданных нужен ffprobe".to_string())?;
        ffprobe_video(tools, path)
    }
}

pub fn parse_probe_json(bytes: &[u8]) -> Result<VideoMeta, String> {
    let value: Value = serde_json::from_slice(bytes)
        .map_err(|error| format!("некорректный JSON ffprobe: {error}"))?;
    let streams = value["streams"].as_array();
    let stream = streams
        .and_then(|items| {
            items.iter().find(|stream| {
                stream["codec_type"].as_str() == Some("video")
                    && stream["disposition"]["attached_pic"].as_i64() != Some(1)
            })
        })
        .or_else(|| {
            streams.and_then(|items| {
                items
                    .iter()
                    .find(|stream| stream["codec_type"].as_str() == Some("video"))
            })
        })
        .ok_or_else(|| "в файле не найден видеопоток".to_string())?;

    let width = stream["width"].as_u64().unwrap_or(0) as u32;
    let height = stream["height"].as_u64().unwrap_or(0) as u32;
    let duration_sec = value["format"]["duration"]
        .as_f64()
        .or_else(|| stream["duration"].as_f64())
        .or_else(|| {
            value["format"]["duration"]
                .as_str()
                .and_then(|text| text.parse().ok())
        })
        .or_else(|| {
            stream["duration"]
                .as_str()
                .and_then(|text| text.parse().ok())
        })
        .filter(|duration| duration.is_finite() && *duration > 0.0)
        .ok_or_else(|| "ffprobe не вернул длительность видео".to_string())?;
    if width == 0 || height == 0 {
        return Err("ffprobe не вернул разрешение видео".to_string());
    }
    let codec = stream["codec_name"]
        .as_str()
        .unwrap_or("unknown")
        .to_string();
    let bitrate = value["format"]["bit_rate"]
        .as_u64()
        .or_else(|| {
            value["format"]["bit_rate"]
                .as_str()
                .and_then(|text| text.parse().ok())
        })
        .or_else(|| stream["bit_rate"].as_u64())
        .or_else(|| {
            stream["bit_rate"]
                .as_str()
                .and_then(|text| text.parse().ok())
        })
        .unwrap_or(0);
    Ok(VideoMeta {
        duration_sec,
        width,
        height,
        codec,
        bitrate,
    })
}

/// dHash 64-bit из серого кадра 9×8: для каждой строки сравниваются соседние
/// пиксели слева направо.
pub fn dhash_from_gray(gray: &[u8]) -> Result<u64, String> {
    if gray.len() != 9 * 8 {
        return Err(format!(
            "ожидался кадр 9×8 (72 байта), получено {} байт",
            gray.len()
        ));
    }
    let mut hash = 0_u64;
    let mut bit = 0_u32;
    for row in 0..8 {
        for column in 0..8 {
            let left = gray[row * 9 + column];
            let right = gray[row * 9 + column + 1];
            if left > right {
                hash |= 1_u64 << bit;
            }
            bit += 1;
        }
    }
    Ok(hash)
}

pub fn hamming_distance(left: u64, right: u64) -> u32 {
    (left ^ right).count_ones()
}

/// Среднее расстояние по общим по позициям кадрам (в битах на кадр).
pub fn average_hamming(left: &[u64], right: &[u64]) -> f64 {
    let common = left.len().min(right.len());
    if common == 0 {
        return 64.0;
    }
    let total: u32 = left
        .iter()
        .zip(right.iter())
        .take(common)
        .map(|(left, right)| hamming_distance(*left, *right))
        .sum();
    f64::from(total) / common as f64
}

fn keyframe_hashes(tools: &MediaTools, path: &Path, duration: f64) -> Result<Vec<u64>, String> {
    let mut hashes = Vec::new();
    let mut last_error = String::new();
    for fraction in KEY_FRAME_FRACTIONS {
        let time = (duration * fraction).min((duration - 0.05).max(0.0));
        match frame_hash_at(tools, path, time) {
            Ok(hash) => hashes.push(hash),
            Err(error) => last_error = error,
        }
    }
    if hashes.len() < 3 {
        return Err(if last_error.is_empty() {
            "ffmpeg не вернул ключевые кадры".to_string()
        } else {
            format!("не удалось получить ключевые кадры: {last_error}")
        });
    }
    Ok(hashes)
}

fn frame_hash_at(tools: &MediaTools, path: &Path, time: f64) -> Result<u64, String> {
    let output = hidden_command(&tools.ffmpeg)
        .args(["-hide_banner", "-loglevel", "error", "-nostdin", "-ss"])
        .arg(format!("{time:.3}"))
        .arg("-i")
        .arg(path)
        .args([
            "-frames:v",
            "1",
            "-vf",
            "scale=9:8:flags=area,format=gray",
            "-f",
            "rawvideo",
            "-pix_fmt",
            "gray",
            "pipe:1",
        ])
        .output()
        .map_err(|error| format!("не удалось запустить ffmpeg: {error}"))?;
    if !output.status.success() || output.stdout.len() < 9 * 8 {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(stderr
            .trim()
            .lines()
            .last()
            .unwrap_or("кадр не получен")
            .to_string());
    }
    dhash_from_gray(&output.stdout[..9 * 8])
}

fn analyze_video_ffmpeg(tools: &MediaTools, file: FileInfo) -> Result<SimilarCandidate, String> {
    let meta = ffprobe_video(tools, &file.path)?;
    let hashes = keyframe_hashes(tools, &file.path, meta.duration_sec)?;
    Ok(SimilarCandidate { file, meta, hashes })
}

/// Один файл для режима «Пережатые»: нативный Media Foundation, а при его
/// ошибке — необязательный ffmpeg/ffprobe.
pub fn analyze_video(
    tools: Option<&MediaTools>,
    file: FileInfo,
) -> Result<SimilarCandidate, String> {
    if let Some(entry) = crate::session::get_media_cache(&file.path, file.size, file.modified) {
        if let Some(meta) = entry.video_meta {
            if !entry.video_dhash.is_empty() {
                return Ok(SimilarCandidate {
                    file,
                    meta,
                    hashes: entry.video_dhash,
                });
            }
        }
    }
    let candidate = analyze_video_uncached(tools, file)?;
    crate::session::save_media_cache_entry(crate::session::MediaCacheEntry::from_video(
        &candidate.file,
        &candidate.meta,
        &candidate.hashes,
    ));
    Ok(candidate)
}

fn analyze_video_uncached(
    tools: Option<&MediaTools>,
    file: FileInfo,
) -> Result<SimilarCandidate, String> {
    #[cfg(windows)]
    {
        match crate::winmedia::analyze_video(&file.path) {
            Ok(native) => Ok(SimilarCandidate {
                file,
                meta: native.meta,
                hashes: native.hashes,
            }),
            Err(native_error) => match tools {
                Some(tools) => analyze_video_ffmpeg(tools, file).map_err(|fallback_error| {
                    format!("{native_error}; резервный ffmpeg/ffprobe: {fallback_error}")
                }),
                None => Err(native_error),
            },
        }
    }
    #[cfg(not(windows))]
    {
        let tools =
            tools.ok_or_else(|| "для анализа пережатых видео нужен ffmpeg/ffprobe".to_string())?;
        analyze_video_ffmpeg(tools, file)
    }
}

/// Полный проход по режиму «Пережатые»: метаданные + 4 ключевых кадра на
/// файл, затем группировка. Основной путь полностью автономен в Windows.
pub fn analyze_videos(
    files: Vec<FileInfo>,
    progress: &Progress,
    threshold: u32,
    duration_tolerance: f64,
) -> Result<SimilarOutcome, String> {
    let tools = locate_tools();
    progress.begin_stage(Stage::Similar, Some(files.len() as u64), Some(0));
    let results: Vec<Result<SimilarCandidate, (PathBuf, String)>> = files
        .into_par_iter()
        .map(|file| {
            if progress.is_cancelled() {
                return Err((file.path.clone(), "операция отменена".to_string()));
            }
            let result = analyze_video(tools.as_ref(), file.clone());
            progress.add_file();
            result.map_err(|error| (file.path, error))
        })
        .collect();
    let _ = crate::session::flush_media_cache();
    if progress.is_cancelled() {
        return Err("Операция отменена".to_string());
    }
    let mut candidates = Vec::new();
    let mut errors = Vec::new();
    let mut failed = 0_usize;
    for result in results {
        match result {
            Ok(candidate) => candidates.push(candidate),
            Err((path, error)) => {
                failed += 1;
                errors.push(format!("{}: {error}", path.display()));
            }
        }
    }
    let analyzed = candidates.len();
    let groups = build_similar_groups(candidates, threshold, duration_tolerance);
    Ok(SimilarOutcome {
        groups,
        analyzed,
        failed,
        errors,
    })
}

/// Группирует кандидатов: разница длительности ≤ tolerance и среднее
/// расстояние Хэмминга ≤ threshold. Каждый новый файл добавляется только в
/// группу, где он совместим со всеми её участниками (complete-linkage).
pub fn build_similar_groups(
    mut candidates: Vec<SimilarCandidate>,
    threshold: u32,
    duration_tolerance: f64,
) -> Vec<SimilarGroup> {
    candidates.sort_by(|left, right| left.file.path.cmp(&right.file.path));
    let mut order: Vec<usize> = (0..candidates.len()).collect();
    order.sort_by(|&left, &right| {
        candidates[left]
            .meta
            .duration_sec
            .partial_cmp(&candidates[right].meta.duration_sec)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| candidates[left].file.path.cmp(&candidates[right].file.path))
    });
    let threshold = f64::from(threshold);
    let mut buckets: Vec<Vec<usize>> = Vec::new();
    for index in order {
        let mut placed = false;
        for members in &mut buckets {
            let compatible = members.iter().all(|&member| {
                (candidates[index].meta.duration_sec - candidates[member].meta.duration_sec).abs()
                    <= duration_tolerance + 1e-9
                    && average_hamming(&candidates[index].hashes, &candidates[member].hashes)
                        <= threshold
            });
            if compatible {
                members.push(index);
                placed = true;
                break;
            }
        }
        if !placed {
            buckets.push(vec![index]);
        }
    }
    let mut groups: Vec<SimilarGroup> = buckets
        .into_iter()
        .filter(|members| members.len() > 1)
        .map(|members| {
            let mut files: Vec<SimilarCandidate> = members
                .into_iter()
                .map(|index| candidates[index].clone())
                .collect();
            files.sort_by(|left, right| left.file.path.cmp(&right.file.path));
            let mut max_distance = 0.0_f64;
            for left in 0..files.len() {
                for right in left + 1..files.len() {
                    max_distance = max_distance
                        .max(average_hamming(&files[left].hashes, &files[right].hashes));
                }
            }
            SimilarGroup {
                files,
                max_distance,
            }
        })
        .collect();
    groups.sort_by(|left, right| {
        right
            .total_bytes()
            .cmp(&left.total_bytes())
            .then_with(|| left.files[0].file.path.cmp(&right.files[0].file.path))
    });
    groups
}

/// Лучшее качество: максимальное разрешение (число пикселей), затем битрейт.
pub fn best_quality_index(group: &SimilarGroup) -> usize {
    group
        .files
        .iter()
        .enumerate()
        .max_by(|(_, left), (_, right)| {
            left.meta
                .quality_key()
                .cmp(&right.meta.quality_key())
                .then_with(|| right.file.path.cmp(&left.file.path))
        })
        .map(|(index, _)| index)
        .unwrap_or(0)
}

#[derive(Debug, Clone)]
pub struct PreviewImage {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
    pub meta: Option<VideoMeta>,
}

/// Большой превью-кадр 480×270 из встроенного механизма Windows.
pub fn load_preview(tools: Option<&MediaTools>, path: &Path) -> Result<PreviewImage, String> {
    load_preview_sized(tools, path, PREVIEW_WIDTH, PREVIEW_HEIGHT)
}

pub fn load_preview_sized(
    tools: Option<&MediaTools>,
    path: &Path,
    width: u32,
    height: u32,
) -> Result<PreviewImage, String> {
    #[cfg(windows)]
    {
        crate::winmedia::preview_with_fallback(tools, path, width, height)
    }
    #[cfg(not(windows))]
    {
        let tools = tools.ok_or_else(|| "для превью-кадра нужен ffmpeg".to_string())?;
        load_preview_ffmpeg(tools, path, width, height)
    }
}

/// Необязательный резервный путь: кадр через ffmpeg.
pub(crate) fn load_preview_ffmpeg(
    tools: &MediaTools,
    path: &Path,
    width: u32,
    height: u32,
) -> Result<PreviewImage, String> {
    let meta = ffprobe_video(tools, path).ok();
    let mut attempts = vec![0.0_f64];
    if let Some(meta) = &meta {
        attempts.insert(0, (meta.duration_sec * 0.25).max(0.0));
    }
    let mut last_error = String::new();
    for time in attempts {
        match preview_at(tools, path, time, width, height) {
            Ok(rgba) => {
                return Ok(PreviewImage {
                    width,
                    height,
                    rgba,
                    meta,
                });
            }
            Err(error) => last_error = error,
        }
    }
    Err(format!("не удалось получить превью-кадр: {last_error}"))
}

fn preview_at(
    tools: &MediaTools,
    path: &Path,
    time: f64,
    width: u32,
    height: u32,
) -> Result<Vec<u8>, String> {
    let filter = format!(
        "scale={width}:{height}:force_original_aspect_ratio=decrease,\
         pad={width}:{height}:(ow-iw)/2:(oh-ih)/2:color=0x0B0B0D,format=rgba"
    );
    let output = hidden_command(&tools.ffmpeg)
        .args(["-hide_banner", "-loglevel", "error", "-nostdin", "-ss"])
        .arg(format!("{time:.3}"))
        .arg("-i")
        .arg(path)
        .args([
            "-frames:v",
            "1",
            "-vf",
            &filter,
            "-f",
            "rawvideo",
            "-pix_fmt",
            "rgba",
            "pipe:1",
        ])
        .output()
        .map_err(|error| format!("не удалось запустить ffmpeg: {error}"))?;
    let expected = (width * height * 4) as usize;
    if !output.status.success() || output.stdout.len() < expected {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(stderr
            .trim()
            .lines()
            .last()
            .unwrap_or("ffmpeg не вернул кадр")
            .to_string());
    }
    let mut rgba = output.stdout;
    rgba.truncate(expected);
    Ok(rgba)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, UNIX_EPOCH};

    fn candidate(
        name: &str,
        duration: f64,
        hash: u64,
        width: u32,
        bitrate: u64,
    ) -> SimilarCandidate {
        SimilarCandidate {
            file: FileInfo {
                path: PathBuf::from(name),
                size: 100,
                modified: UNIX_EPOCH + Duration::from_secs(1),
            },
            meta: VideoMeta {
                duration_sec: duration,
                width,
                height: width * 9 / 16,
                codec: "h264".into(),
                bitrate,
            },
            hashes: vec![hash, hash, hash, hash],
        }
    }

    #[test]
    fn dhash_is_stable_and_uses_neighbor_differences() {
        let mut flat = vec![100_u8; 72];
        let first = dhash_from_gray(&flat).unwrap();
        assert_eq!(first, 0);
        for row in 0..8 {
            flat[row * 9] = 200;
        }
        assert_eq!(dhash_from_gray(&flat).unwrap().count_ones(), 8);
        assert!(dhash_from_gray(&[0; 3]).is_err());
    }

    #[test]
    fn similar_groups_respect_duration_and_threshold() {
        let groups = build_similar_groups(
            vec![
                candidate("a.mp4", 100.0, 0, 1920, 4_000_000),
                candidate("b.mp4", 101.0, 0b1111, 1280, 2_000_000),
                candidate("c.mp4", 103.0, 0, 1280, 2_000_000),
                candidate("d.mp4", 100.0, u64::MAX, 1920, 4_000_000),
            ],
            10,
            1.5,
        );
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].files.len(), 2);
    }

    #[test]
    fn quality_prefers_resolution_then_bitrate() {
        let group = SimilarGroup {
            files: vec![
                candidate("small.mp4", 10.0, 0, 1280, 8_000_000),
                candidate("hd.mp4", 10.0, 0, 1920, 3_000_000),
                candidate("hd-high.mp4", 10.0, 0, 1920, 5_000_000),
            ],
            max_distance: 0.0,
        };
        assert_eq!(
            group.files[best_quality_index(&group)].file.path,
            PathBuf::from("hd-high.mp4")
        );
    }
}
