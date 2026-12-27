//! Лёгкий индикатор прогресса: обновляет одну строку в stderr не чаще раза в 100 мс.

use std::collections::VecDeque;
use std::io::{self, Write};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

const REDRAW_INTERVAL_MS: u64 = 100;
const SPEED_WINDOW_MS: u64 = 3_000;
const SPEED_SAMPLE_INTERVAL_MS: u64 = 100;
const MIB: f64 = 1024.0 * 1024.0;
const GIB: f64 = 1024.0 * 1024.0 * 1024.0;

/// Окно «моментальных» замеров объёма для скользящей скорости за ~3 секунды.
struct SpeedWindow {
    samples: VecDeque<(u64, u64)>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum Stage {
    Scan = 1,
    Partial = 2,
    Full = 3,
    Similar = 4,
    Removal = 5,
}

/// Индикатор прогресса. При `enabled == false` все методы являются пустышками.
pub struct Progress {
    /// Рисовать ли строку прогресса в stderr. Счётчики ведутся всегда, чтобы
    /// их мог читать GUI в фоновом потоке.
    enabled: bool,
    cancel: Arc<AtomicBool>,
    started: Instant,
    stage: AtomicU8,
    done_files: AtomicU64,
    total_files: AtomicU64,
    processed_bytes: AtomicU64,
    total_bytes: AtomicU64,
    aux_count: AtomicU64,
    last_draw_ms: AtomicU64,
    line_width: Mutex<usize>,
    speed: Mutex<SpeedWindow>,
}

impl Progress {
    pub fn new(enabled: bool) -> Self {
        Self {
            enabled,
            cancel: Arc::new(AtomicBool::new(false)),
            started: Instant::now(),
            stage: AtomicU8::new(0),
            done_files: AtomicU64::new(0),
            total_files: AtomicU64::new(0),
            processed_bytes: AtomicU64::new(0),
            total_bytes: AtomicU64::new(0),
            aux_count: AtomicU64::new(0),
            last_draw_ms: AtomicU64::new(0),
            line_width: Mutex::new(0),
            speed: Mutex::new(SpeedWindow {
                samples: VecDeque::new(),
            }),
        }
    }

    pub fn disabled() -> Self {
        Self::new(false)
    }

    /// Флаг отмены, который можно передать в другой поток или GUI.
    pub fn cancel_handle(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.cancel)
    }

    /// Проверить, запрошена ли отмена текущей операции.
    pub fn is_cancelled(&self) -> bool {
        self.cancel.load(Ordering::Relaxed)
    }

    /// Запросить отмену текущей операции.
    pub fn cancel(&self) {
        self.cancel.store(true, Ordering::Relaxed);
    }

    pub fn stage_number(&self) -> u8 {
        self.stage.load(Ordering::Relaxed)
    }

    pub fn done_files(&self) -> u64 {
        self.done_files.load(Ordering::Relaxed)
    }

    pub fn total_files(&self) -> u64 {
        self.total_files.load(Ordering::Relaxed)
    }

    pub fn done_bytes(&self) -> u64 {
        self.processed_bytes()
    }

    /// Обработанный объём в байтах (атомарный счётчик для фоновых потоков).
    pub fn processed_bytes(&self) -> u64 {
        self.processed_bytes.load(Ordering::Relaxed)
    }

    pub fn total_bytes(&self) -> u64 {
        self.total_bytes.load(Ordering::Relaxed)
    }

    pub fn found_videos(&self) -> u64 {
        self.aux_count.load(Ordering::Relaxed)
    }

    /// Скользящая скорость обработки байт за последние ~3 секунды.
    pub fn speed_bytes_per_sec(&self) -> f64 {
        let now = self.now_ms();
        let window = self
            .speed
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if window.samples.len() < 2 {
            return 0.0;
        }
        let Some(&(last_time, last_bytes)) = window.samples.back() else {
            return 0.0;
        };
        if now.saturating_sub(last_time) > SPEED_WINDOW_MS {
            return 0.0;
        }
        // Берём самый ранний замер внутри окна ~3 секунды, чтобы старая
        // базовая точка не занижала скорость после короткой паузы.
        let cutoff = last_time.saturating_sub(SPEED_WINDOW_MS);
        let mut first_time = last_time;
        let mut first_bytes = last_bytes;
        for &(sample_time, sample_bytes) in &window.samples {
            if sample_time >= cutoff {
                first_time = sample_time;
                first_bytes = sample_bytes;
                break;
            }
        }
        if last_time <= first_time || last_bytes <= first_bytes {
            return 0.0;
        }
        (last_bytes - first_bytes) as f64 / ((last_time - first_time) as f64 / 1000.0)
    }

    /// Оставшееся время: по байтам, а если объём этапа неизвестен — по файлам.
    pub fn eta_seconds(&self) -> Option<u64> {
        let total = self.total_bytes();
        let done = self.processed_bytes();
        if total > done && done > 0 {
            let speed = self.speed_bytes_per_sec();
            if speed > 0.5 {
                let seconds = ((total - done) as f64 / speed).ceil() as u64;
                return Some(seconds.max(1));
            }
        }
        let total_files = self.total_files();
        let done_files = self.done_files();
        if total_files > done_files && done_files > 0 {
            let elapsed = self.now_ms() as f64 / 1000.0;
            if elapsed > 0.3 {
                let remaining = (total_files - done_files) as f64 / (done_files as f64 / elapsed);
                return Some((remaining.ceil() as u64).max(1));
            }
        }
        None
    }

    /// Начинает этап и сразу показывает его, не дожидаясь 100-мс интервала.
    pub fn begin_stage(&self, stage: Stage, total_files: Option<u64>, total_bytes: Option<u64>) {
        self.stage.store(stage as u8, Ordering::Relaxed);
        self.done_files.store(0, Ordering::Relaxed);
        self.processed_bytes.store(0, Ordering::Relaxed);
        self.total_files
            .store(total_files.unwrap_or(0), Ordering::Relaxed);
        self.total_bytes
            .store(total_bytes.unwrap_or(0), Ordering::Relaxed);
        self.aux_count.store(0, Ordering::Relaxed);
        let mut window = self
            .speed
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        window.samples.clear();
        window.samples.push_back((self.now_ms(), 0));
        if self.enabled {
            self.last_draw_ms.store(self.now_ms(), Ordering::Relaxed);
            self.render();
        }
    }

    /// Учитывает ещё один обработанный файл и, если прошло 100 мс, обновляет строку.
    pub fn add_file(&self) {
        self.done_files.fetch_add(1, Ordering::Relaxed);
        if self.enabled {
            self.request_draw();
        }
    }

    /// Учитывает обработанный объём и, если прошло 100 мс, обновляет строку.
    pub fn add_bytes(&self, bytes: u64) {
        let processed = self
            .processed_bytes
            .fetch_add(bytes, Ordering::Relaxed)
            .saturating_add(bytes);
        let now = self.now_ms();
        let mut window = self
            .speed
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let should_push = match window.samples.back() {
            Some(&(last_time, _)) => now.saturating_sub(last_time) >= SPEED_SAMPLE_INTERVAL_MS,
            None => true,
        };
        if should_push {
            window.samples.push_back((now, processed));
        }
        while window.samples.len() > 2
            && window
                .samples
                .front()
                .is_some_and(|&(time, _)| now.saturating_sub(time) > SPEED_WINDOW_MS)
        {
            window.samples.pop_front();
        }
        if self.enabled {
            self.request_draw();
        }
    }

    /// Учитывает видеофайл, прошедший фильтры этапа обхода.
    pub fn add_video(&self) {
        self.aux_count.fetch_add(1, Ordering::Relaxed);
    }

    /// Стирает строку прогресса. Можно вызывать многократно.
    pub fn clear(&self) {
        if !self.enabled {
            return;
        }
        let mut width = self
            .line_width
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if *width == 0 {
            return;
        }
        let mut stderr = io::stderr().lock();
        let _ = write!(stderr, "\r{}\r", " ".repeat(*width));
        let _ = stderr.flush();
        *width = 0;
    }

    fn now_ms(&self) -> u64 {
        self.started.elapsed().as_millis().min(u128::from(u64::MAX)) as u64
    }

    fn request_draw(&self) {
        let now = self.now_ms();
        let last = self.last_draw_ms.load(Ordering::Relaxed);
        if now.saturating_sub(last) < REDRAW_INTERVAL_MS {
            return;
        }
        if self
            .last_draw_ms
            .compare_exchange(last, now, Ordering::Relaxed, Ordering::Relaxed)
            .is_err()
        {
            return;
        }
        self.render();
    }

    fn render(&self) {
        let text = self.status_line();
        let chars = text.chars().count();
        let mut previous = self
            .line_width
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let padded = (*previous).max(chars);
        let mut stderr = io::stderr().lock();
        let _ = write!(
            stderr,
            "\r{text}{}",
            " ".repeat(padded.saturating_sub(chars))
        );
        let _ = stderr.flush();
        *previous = padded;
    }

    fn status_line(&self) -> String {
        let files = self.done_files.load(Ordering::Relaxed);
        let bytes = self.processed_bytes.load(Ordering::Relaxed);
        match self.stage.load(Ordering::Relaxed) {
            1 => {
                let videos = self.aux_count.load(Ordering::Relaxed);
                format!(
                    "[1/3 обход файлов] файлов: {files}; видео: {videos}; объём: {}",
                    format_bytes(bytes)
                )
            }
            stage_number @ (2 | 3) => {
                let name = if stage_number == 2 {
                    "частичный хеш"
                } else {
                    "полный хеш"
                };
                let total_files = self.total_files.load(Ordering::Relaxed);
                let total_bytes = self.total_bytes.load(Ordering::Relaxed);
                format!(
                    "[{stage_number}/3 {name}] файлов: {files}/{total_files}; объём: {} / {}",
                    format_bytes(bytes),
                    format_bytes(total_bytes)
                )
            }
            4 => {
                let total_files = self.total_files.load(Ordering::Relaxed);
                format!("[4/4 анализ видео] файлов: {files}/{total_files}")
            }
            5 => {
                let total_files = self.total_files.load(Ordering::Relaxed);
                format!("[удаление] файлов: {files}/{total_files}")
            }
            _ => String::from("[подготовка]"),
        }
    }
}

impl Drop for Progress {
    fn drop(&mut self) {
        self.clear();
    }
}

fn format_bytes(bytes: u64) -> String {
    let value = bytes as f64;
    if value >= GIB {
        format!("{:.2} ГБ", value / GIB)
    } else {
        format!("{:.1} МБ", value / MIB)
    }
}
