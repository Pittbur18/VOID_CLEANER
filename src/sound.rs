//! Лёгкие звуковые эффекты VOID_CLEANER: синтез коротких моно 16-бит PCM
//! WAV-буферов прямо в памяти и асинхронное воспроизведение через WinAPI
//! `PlaySoundW`. Внешние `.wav`-файлы и дополнительные крейты не используются.

use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};

use crate::config::{AnimationMode, AppConfig};
use crate::fx;

/// Частота дискретизации всех синтезируемых эффектов.
pub const SAMPLE_RATE: u32 = 44_100;
pub const CHANNELS: u16 = 1;
pub const BITS_PER_SAMPLE: u16 = 16;

pub const DEFAULT_SOUND_VOLUME: f32 = 0.5;
/// Нижняя граница громкости эффектов: `0.0` — полная тишина. Это позволяет
/// слайдеру в настройках работать в едином диапазоне `0..=100%`.
pub const MIN_SOUND_VOLUME: f32 = 0.0;
pub const MAX_SOUND_VOLUME: f32 = 1.0;

/// Длительность звука рассечения совпадает с красной анимацией разреза.
pub const TAB_SLASH_SECONDS: f32 = fx::SCAN_CUT_SECONDS;
pub const SCAN_COMPLETE_SECONDS: f32 = 0.28;
pub const ACTION_SUCCESS_SECONDS: f32 = 0.18;
pub const WARNING_SECONDS: f32 = 0.20;

const VOLUME_EPSILON: f32 = 1.0e-4;
const WAV_HEADER_LEN: usize = 44;

/// События, для которых приложение синтезирует отдельный звук.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SoundEvent {
    /// Тактический лазерный срез при переключении вкладок.
    TabSlash,
    /// Глубокий гармонический двойной импульс завершения сканирования.
    ScanComplete,
    /// Короткий глухой резонансный удар после успешного действия.
    ActionSuccess,
    /// Приглушённый низкий двойной тон ошибки или заблокированного действия.
    Warning,
}

impl SoundEvent {
    const ALL: [Self; 4] = [
        Self::TabSlash,
        Self::ScanComplete,
        Self::ActionSuccess,
        Self::Warning,
    ];

    const fn index(self) -> usize {
        match self {
            Self::TabSlash => 0,
            Self::ScanComplete => 1,
            Self::ActionSuccess => 2,
            Self::Warning => 3,
        }
    }

    /// Длительность эффекта в секундах.
    pub const fn duration_seconds(self) -> f32 {
        match self {
            Self::TabSlash => TAB_SLASH_SECONDS,
            Self::ScanComplete => SCAN_COMPLETE_SECONDS,
            Self::ActionSuccess => ACTION_SUCCESS_SECONDS,
            Self::Warning => WARNING_SECONDS,
        }
    }

    fn sample_count(self) -> usize {
        (self.duration_seconds() * SAMPLE_RATE as f32).round() as usize
    }
}

/// Приводит громкость к допустимому диапазону `0.0..=1.0`.
pub fn clamp_volume(volume: f32) -> f32 {
    if volume.is_finite() {
        volume.clamp(MIN_SOUND_VOLUME, MAX_SOUND_VOLUME)
    } else {
        DEFAULT_SOUND_VOLUME
    }
}

/// Генерирует готовый RIFF/WAVE-буфер с указанной громкостью.
pub fn synthesize(event: SoundEvent, volume: f32) -> Vec<u8> {
    let mut pcm = vec![0.0_f32; event.sample_count()];
    match event {
        SoundEvent::TabSlash => render_tab_slash(&mut pcm),
        SoundEvent::ScanComplete => render_scan_complete(&mut pcm),
        SoundEvent::ActionSuccess => render_action_success(&mut pcm),
        SoundEvent::Warning => render_warning(&mut pcm),
    }
    let target_peak = match event {
        // Умеренный пик ~0.45 от полной шкалы: глубокий звук без утомления.
        SoundEvent::TabSlash => 0.45,
        SoundEvent::ScanComplete => 0.80,
        SoundEvent::ActionSuccess => 0.78,
        SoundEvent::Warning => 0.72,
    };
    normalize_peak(&mut pcm, target_peak);
    apply_edge_fades(&mut pcm);
    encode_wav(&pcm, volume)
}

// ---------------------------------------------------------------------------
// Кэш и воспроизведение
// ---------------------------------------------------------------------------

struct SoundCache {
    volume: f32,
    buffers: [Vec<u8>; 4],
}

impl SoundCache {
    fn empty() -> Self {
        Self {
            volume: f32::NAN,
            buffers: std::array::from_fn(|_| Vec::new()),
        }
    }

    fn needs_rebuild(&self, volume: f32) -> bool {
        let volume = clamp_volume(volume);
        !self.volume.is_finite() || (self.volume - volume).abs() >= VOLUME_EPSILON
    }

    /// Перестраивает все буферы, если громкость изменилась.
    fn prepare(&mut self, volume: f32) -> bool {
        if !self.needs_rebuild(volume) {
            return false;
        }
        let volume = clamp_volume(volume);
        self.volume = volume;
        for event in SoundEvent::ALL {
            self.buffers[event.index()] = synthesize(event, volume);
        }
        true
    }

    fn buffer(&self, event: SoundEvent) -> &[u8] {
        &self.buffers[event.index()]
    }
}

/// В тестах звук отключён; GUI явно снимает блокировку через `enable_for_gui`.
static PLAYBACK_MUTED: AtomicBool = AtomicBool::new(cfg!(test));

/// Команды выделенного фонового audio-потока.
enum SoundCommand {
    Play(SoundEvent, f32),
    SetVolume(f32),
    Stop,
}

static AUDIO: OnceLock<Option<Sender<SoundCommand>>> = OnceLock::new();

/// Поток-владелец активного WAV-буфера. `PlaySoundW` с `SND_MEMORY | SND_ASYNC`
/// не копирует память, поэтому `active` живёт до следующей команды потока:
/// перед заменой буфера старый звук останавливается, и только потом память
/// перезаписывается.
fn audio_thread(receiver: Receiver<SoundCommand>) {
    let mut cache = SoundCache::empty();
    let mut active: Vec<u8> = Vec::new();
    while let Ok(command) = receiver.recv() {
        match command {
            SoundCommand::SetVolume(volume) => {
                cache.prepare(volume);
            }
            SoundCommand::Stop => {
                platform_stop();
                active.clear();
            }
            SoundCommand::Play(event, volume) => {
                if PLAYBACK_MUTED.load(Ordering::Relaxed) {
                    continue;
                }
                cache.prepare(volume);
                platform_stop();
                active.clear();
                active.extend_from_slice(cache.buffer(event));
                platform_play(&active);
            }
        }
    }
}

fn audio_sender() -> Option<&'static Sender<SoundCommand>> {
    AUDIO
        .get_or_init(|| {
            let (sender, receiver) = mpsc::channel::<SoundCommand>();
            std::thread::Builder::new()
                .name("void-cleaner-sound".into())
                .spawn(move || audio_thread(receiver))
                .map_err(|error| eprintln!("Не удалось запустить аудиопоток: {error}"))
                .ok()
                .map(|_| sender)
        })
        .as_ref()
}

fn existing_audio_sender() -> Option<&'static Sender<SoundCommand>> {
    AUDIO.get().and_then(Option::as_ref)
}

/// Явно разрешает воспроизведение при запуске GUI.
pub fn enable_for_gui() {
    PLAYBACK_MUTED.store(false, Ordering::Relaxed);
    let _ = audio_sender();
}

/// Полностью отключает воспроизведение в консольном режиме
/// (`--silent`, `--dump-ui-screens` и остальные CLI-команды).
pub fn disable_for_cli() {
    PLAYBACK_MUTED.store(true, Ordering::Relaxed);
    if let Some(sender) = existing_audio_sender() {
        let _ = sender.send(SoundCommand::Stop);
    }
}

/// Разрешён ли автоматический звук события текущими настройками.
/// Проверочный сигнал кнопки «Проверить звук» вызывается отдельно через
/// `preview` и от этих флагов не зависит.
fn event_enabled(event: SoundEvent, config: &AppConfig) -> bool {
    if config.animations == AnimationMode::Off {
        return false;
    }
    match event {
        SoundEvent::TabSlash => config.sound_tab_slash,
        _ => config.sound_enabled,
    }
}

/// Воспроизводит событие с учётом настроек звука и режима анимаций.
/// При дефолтном конфиге (`sound_enabled = false`, `sound_tab_slash = false`)
/// ни одно событие не проигрывается до явного включения пользователем.
pub fn play(event: SoundEvent, config: &AppConfig) {
    if !event_enabled(event, config) {
        return;
    }
    play_with_volume(event, config.sound_volume);
}

/// Проигрывает короткий проверочный сигнал для кнопки «Проверить звук».
/// Не зависит ни от `sound_enabled` / `sound_tab_slash`, ни от
/// `AnimationMode::Off`: кнопка должна звучать всегда, кроме CLI-режима.
pub fn preview(config: &AppConfig) {
    play_with_volume(SoundEvent::ActionSuccess, config.sound_volume);
}

/// Заранее перестраивает кэш при перемещении ползунка громкости.
pub fn set_volume(volume: f32) {
    if PLAYBACK_MUTED.load(Ordering::Relaxed) {
        return;
    }
    if let Some(sender) = audio_sender() {
        let _ = sender.send(SoundCommand::SetVolume(clamp_volume(volume)));
    }
}

fn play_with_volume(event: SoundEvent, volume: f32) {
    if PLAYBACK_MUTED.load(Ordering::Relaxed) {
        return;
    }
    if let Some(sender) = audio_sender() {
        let _ = sender.send(SoundCommand::Play(event, clamp_volume(volume)));
    }
}

#[cfg(windows)]
fn platform_play(buffer: &[u8]) {
    use windows_sys::Win32::Media::Audio::{PlaySoundW, SND_ASYNC, SND_MEMORY, SND_NODEFAULT};

    let played = unsafe {
        PlaySoundW(
            buffer.as_ptr().cast(),
            std::ptr::null_mut(),
            SND_MEMORY | SND_ASYNC | SND_NODEFAULT,
        )
    };
    if played == 0 {
        let error = std::io::Error::last_os_error();
        eprintln!("PlaySoundW вернул FALSE: {error}");
        if let Some(problem) = wav_header_error(buffer) {
            eprintln!("WAV-заголовок не прошёл проверку: {problem}");
        }
    }
}

#[cfg(windows)]
fn platform_stop() {
    use windows_sys::Win32::Media::Audio::PlaySoundW;

    unsafe {
        PlaySoundW(std::ptr::null(), std::ptr::null_mut(), 0);
    }
}

#[cfg(not(windows))]
fn platform_play(_buffer: &[u8]) {}

#[cfg(not(windows))]
fn platform_stop() {}

// ---------------------------------------------------------------------------
// Синтез
// ---------------------------------------------------------------------------

/// Детерминированный генератор белого шума для воспроизводимого синтеза.
struct NoiseSource {
    state: u32,
}

impl NoiseSource {
    fn new(seed: u32) -> Self {
        Self { state: seed.max(1) }
    }

    fn next(&mut self) -> f32 {
        let mut value = self.state;
        value ^= value << 13;
        value ^= value >> 17;
        value ^= value << 5;
        self.state = value;
        (value as f32 / u32::MAX as f32) * 2.0 - 1.0
    }
}

/// Узкополосный фильтр состояния переменных (Chamberlin SVF).
struct StateVariableFilter {
    low: f32,
    band: f32,
}

impl StateVariableFilter {
    fn new() -> Self {
        Self {
            low: 0.0,
            band: 0.0,
        }
    }

    fn bandpass(&mut self, input: f32, cutoff: f32, damping: f32) -> f32 {
        let normalized = (cutoff / SAMPLE_RATE as f32).clamp(0.0005, 0.42);
        let coefficient = (2.0 * (std::f32::consts::PI * normalized).sin()).clamp(0.001, 1.35);
        let high = input - self.low - damping * self.band;
        self.band += coefficient * high;
        self.low += coefficient * self.band;
        if !self.band.is_finite() || !self.low.is_finite() {
            self.band = 0.0;
            self.low = 0.0;
        }
        self.band
    }
}

fn smoothstep(value: f32) -> f32 {
    let t = value.clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

/// Тактический лазерный срез: короткий тёплый энергетический свип 520 -> 65 Гц
/// с суб-гармоникой и мягким насыщением. Активен ровно 0.24 с, далее тишина.
fn render_tab_slash(pcm: &mut [f32]) {
    /// Длительность активного звука; после этого буфер остаётся нулевым.
    const ACTIVE_SECONDS: f32 = 0.24;
    /// Момент окончания мягкого подъёма.
    const ATTACK_SECONDS: f32 = 0.008;
    /// Длительность плавного затухания после подъёма.
    const DECAY_SECONDS: f32 = ACTIVE_SECONDS - ATTACK_SECONDS;
    const TAU: f32 = std::f32::consts::TAU;
    let sample_rate = SAMPLE_RATE as f32;
    let mut phase = 0.0_f32;

    for (index, sample) in pcm.iter_mut().enumerate() {
        let t = index as f32 / sample_rate;
        if t >= ACTIVE_SECONDS {
            continue;
        }
        let frequency = 65.0 + 455.0 * (-t * 16.0).exp();
        phase += TAU * frequency / sample_rate;

        let wave = phase.sin() * 0.65 + (phase * 0.5).sin() * 0.45;
        let saturated = (wave * 1.4).tanh();
        let attack = smoothstep(t / ATTACK_SECONDS);
        let decay = ((ACTIVE_SECONDS - t) / DECAY_SECONDS)
            .clamp(0.0, 1.0)
            .powf(1.8);
        *sample = saturated * attack * decay;
    }
}

/// Глубокий гармонический двойной импульс: две мягкие ноты (D2 → G2),
/// обогащённые затухающими гармониками.
fn render_scan_complete(pcm: &mut [f32]) {
    const PULSES: [(f32, f32, f32); 2] = [(0.0, 73.42, 1.0), (0.098, 98.0, 0.80)];
    const HARMONICS: [f32; 5] = [1.0, 0.48, 0.26, 0.14, 0.08];

    for (index, sample) in pcm.iter_mut().enumerate() {
        let t = index as f32 / SAMPLE_RATE as f32;
        let mut value = 0.0_f32;
        for (start, fundamental, gain) in PULSES {
            let local = t - start;
            if local < 0.0 {
                continue;
            }
            let envelope = smoothstep(local / 0.007) * (-local / 0.070).exp();
            let mut harmonic_sum = 0.0_f32;
            for (order, amplitude) in HARMONICS.iter().enumerate() {
                let harmonic = (order + 1) as f32;
                harmonic_sum +=
                    amplitude * (std::f32::consts::TAU * fundamental * harmonic * local).sin();
            }
            value += harmonic_sum * envelope * gain;
        }
        *sample = (value * 0.5).tanh();
    }
}

/// Короткий глухой резонансный удар/срез: низкочастотный «удар» с падением
/// высоты и приглушённый шумовой срез.
fn render_action_success(pcm: &mut [f32]) {
    let sample_rate = SAMPLE_RATE as f32;
    let mut noise = NoiseSource::new(0x0BAD_C0DE);
    let mut cutter = StateVariableFilter::new();
    let mut low = 0.0_f32;
    let mut phase = 0.0_f32;

    for (index, sample) in pcm.iter_mut().enumerate() {
        let t = index as f32 / sample_rate;
        let white = noise.next();

        let cut_envelope = smoothstep(t / 0.004) * (-t / 0.032).exp();
        let cutoff = 280.0 + 2_300.0 * (-t / 0.035).exp();
        let cut = cutter.bandpass(white, cutoff, 0.85) * cut_envelope;

        let frequency = 58.0 + 82.0 * (-t / 0.038).exp();
        phase += std::f32::consts::TAU * frequency / sample_rate;
        let hit_envelope = smoothstep(t / 0.005) * (-t / 0.050).exp();
        let hit = (phase.sin() + 0.28 * (2.0 * phase).sin()) * hit_envelope;

        low += 0.09 * (white - low);
        let body = low * hit_envelope * 0.5;
        let value = cut * 0.40 + hit * 0.62 + body;
        *sample = (value * 0.8).tanh();
    }
}

/// Приглушённый низкий двойной тон предупреждения (D3 → A2).
fn render_warning(pcm: &mut [f32]) {
    const TONES: [(f32, f32, f32, f32); 2] =
        [(0.0, 0.090, 147.0, 1.0), (0.100, 0.098, 110.0, 0.92)];

    for (index, sample) in pcm.iter_mut().enumerate() {
        let t = index as f32 / SAMPLE_RATE as f32;
        let mut value = 0.0_f32;
        for (start, length, frequency, gain) in TONES {
            let local = t - start;
            if !(0.0..length).contains(&local) {
                continue;
            }
            let envelope = smoothstep(local / 0.010) * smoothstep((length - local) / 0.028);
            let phase = std::f32::consts::TAU * frequency * local;
            let tone = phase.sin() + 0.22 * (2.0 * phase).sin() + 0.08 * (3.0 * phase).sin();
            value += tone * envelope * gain;
        }
        *sample = (value * 0.55).tanh();
    }
}

fn normalize_peak(pcm: &mut [f32], target: f32) {
    let peak = pcm
        .iter()
        .fold(0.0_f32, |current, sample| current.max(sample.abs()));
    if peak > f32::EPSILON {
        let gain = target / peak;
        for sample in pcm {
            *sample *= gain;
        }
    }
}

/// Гарантирует нулевые значения на концах буфера, чтобы не было щелчков.
fn apply_edge_fades(pcm: &mut [f32]) {
    let total = pcm.len();
    if total == 0 {
        return;
    }
    let fade_in = ((0.002 * SAMPLE_RATE as f32) as usize)
        .min(total / 2)
        .max(1);
    let fade_out = ((0.035 * SAMPLE_RATE as f32) as usize)
        .min(total / 2)
        .max(1);
    for (index, sample) in pcm.iter_mut().take(fade_in).enumerate() {
        *sample *= smoothstep(index as f32 / fade_in as f32);
    }
    for offset in 0..fade_out {
        let index = total - 1 - offset;
        pcm[index] *= smoothstep(offset as f32 / fade_out as f32);
    }
}

fn encode_wav(pcm: &[f32], volume: f32) -> Vec<u8> {
    let volume = clamp_volume(volume);
    let data_len = pcm.len() * 2;
    let block_align = CHANNELS * BITS_PER_SAMPLE / 8;
    let byte_rate = SAMPLE_RATE * u32::from(block_align);
    let mut bytes = Vec::with_capacity(WAV_HEADER_LEN + data_len);
    bytes.extend_from_slice(b"RIFF");
    bytes.extend_from_slice(&((36 + data_len) as u32).to_le_bytes());
    bytes.extend_from_slice(b"WAVE");
    bytes.extend_from_slice(b"fmt ");
    bytes.extend_from_slice(&16_u32.to_le_bytes());
    bytes.extend_from_slice(&1_u16.to_le_bytes());
    bytes.extend_from_slice(&CHANNELS.to_le_bytes());
    bytes.extend_from_slice(&SAMPLE_RATE.to_le_bytes());
    bytes.extend_from_slice(&byte_rate.to_le_bytes());
    bytes.extend_from_slice(&block_align.to_le_bytes());
    bytes.extend_from_slice(&BITS_PER_SAMPLE.to_le_bytes());
    bytes.extend_from_slice(b"data");
    bytes.extend_from_slice(&(data_len as u32).to_le_bytes());
    for sample in pcm {
        let scaled = (sample * volume).clamp(-1.0, 1.0);
        let value = (scaled * i16::MAX as f32).round() as i16;
        bytes.extend_from_slice(&value.to_le_bytes());
    }
    bytes
}

fn u16_at(bytes: &[u8], offset: usize) -> u16 {
    u16::from_le_bytes([bytes[offset], bytes[offset + 1]])
}

fn u32_at(bytes: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes([
        bytes[offset],
        bytes[offset + 1],
        bytes[offset + 2],
        bytes[offset + 3],
    ])
}

/// Проверяет 44-байтный RIFF/WAVE PCM-заголовок и его согласованность с
/// фактическим размером буфера. Возвращает описание первой ошибки.
fn wav_header_error(bytes: &[u8]) -> Option<&'static str> {
    if bytes.len() <= WAV_HEADER_LEN {
        return Some("буфер не длиннее 44-байтного заголовка");
    }
    if &bytes[0..4] != b"RIFF" {
        return Some("нет сигнатуры RIFF");
    }
    if &bytes[8..12] != b"WAVE" {
        return Some("нет сигнатуры WAVE");
    }
    if &bytes[12..16] != b"fmt " {
        return Some("нет чанка fmt ");
    }
    let data_len = (bytes.len() - WAV_HEADER_LEN) as u32;
    if u32_at(bytes, 4) != 36 + data_len {
        return Some("ChunkSize != 36 + Subchunk2Size");
    }
    if u32_at(bytes, 16) != 16 {
        return Some("Subchunk1Size != 16");
    }
    if u16_at(bytes, 20) != 1 {
        return Some("AudioFormat != 1 (PCM)");
    }
    if u16_at(bytes, 22) != CHANNELS {
        return Some("NumChannels != 1");
    }
    if u32_at(bytes, 24) != SAMPLE_RATE {
        return Some("SampleRate != 44100");
    }
    let block_align = CHANNELS * BITS_PER_SAMPLE / 8;
    let byte_rate = SAMPLE_RATE * u32::from(block_align);
    if u32_at(bytes, 28) != byte_rate {
        return Some("ByteRate != 88200");
    }
    if u16_at(bytes, 32) != block_align {
        return Some("BlockAlign != 2");
    }
    if u16_at(bytes, 34) != BITS_PER_SAMPLE {
        return Some("BitsPerSample != 16");
    }
    if &bytes[36..40] != b"data" {
        return Some("нет чанка data");
    }
    if u32_at(bytes, 40) != data_len {
        return Some("Subchunk2Size != размеру данных");
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pcm_samples(wav: &[u8]) -> impl Iterator<Item = i16> + '_ {
        wav[WAV_HEADER_LEN..]
            .chunks_exact(2)
            .map(|pair| i16::from_le_bytes([pair[0], pair[1]]))
    }

    fn peak_amplitude(wav: &[u8]) -> i32 {
        pcm_samples(wav)
            .map(|sample| i32::from(sample).abs())
            .max()
            .unwrap_or(0)
    }

    fn assert_wav_header(wav: &[u8]) {
        assert!(wav.len() > WAV_HEADER_LEN);
        assert_eq!(&wav[0..4], b"RIFF");
        assert_eq!(u32_at(wav, 4) as usize, wav.len() - 8);
        assert_eq!(&wav[8..12], b"WAVE");
        assert_eq!(&wav[12..16], b"fmt ");
        assert_eq!(u32_at(wav, 16), 16);
        assert_eq!(u16_at(wav, 20), 1, "PCM format");
        assert_eq!(u16_at(wav, 22), CHANNELS);
        assert_eq!(u32_at(wav, 24), SAMPLE_RATE);
        assert_eq!(u32_at(wav, 28), SAMPLE_RATE * 2);
        assert_eq!(u16_at(wav, 32), 2);
        assert_eq!(u16_at(wav, 34), BITS_PER_SAMPLE);
        assert_eq!(&wav[36..40], b"data");
        assert_eq!(u32_at(wav, 40) as usize, wav.len() - WAV_HEADER_LEN);
        assert_eq!(u32_at(wav, 40) % 2, 0);
    }

    #[test]
    fn generated_buffers_have_valid_riff_wave_headers() {
        for event in SoundEvent::ALL {
            let wav = synthesize(event, DEFAULT_SOUND_VOLUME);
            assert_wav_header(&wav);
            assert_eq!(wav_header_error(&wav), None);
            assert!(peak_amplitude(&wav) > 0, "{event:?} must not be silent");
        }
    }

    #[test]
    fn wav_header_bytes_are_exact() {
        for event in SoundEvent::ALL {
            let wav = synthesize(event, MAX_SOUND_VOLUME);
            let samples = event.sample_count();
            let data_len = samples * 2;
            assert_eq!(wav.len(), 44 + samples * 2, "{event:?}");

            let mut expected = [0_u8; WAV_HEADER_LEN];
            expected[0..4].copy_from_slice(b"RIFF");
            expected[4..8].copy_from_slice(&((36 + data_len) as u32).to_le_bytes());
            expected[8..12].copy_from_slice(b"WAVE");
            expected[12..16].copy_from_slice(b"fmt ");
            expected[16..20].copy_from_slice(&[16, 0, 0, 0]);
            expected[20..22].copy_from_slice(&[1, 0]);
            expected[22..24].copy_from_slice(&[1, 0]);
            expected[24..28].copy_from_slice(&[0x44, 0xAC, 0x00, 0x00]);
            expected[28..32].copy_from_slice(&[0x88, 0x58, 0x01, 0x00]);
            expected[32..34].copy_from_slice(&[2, 0]);
            expected[34..36].copy_from_slice(&[16, 0]);
            expected[36..40].copy_from_slice(b"data");
            expected[40..44].copy_from_slice(&(data_len as u32).to_le_bytes());

            assert_eq!(&wav[..WAV_HEADER_LEN], &expected, "{event:?}");
            assert_eq!(u32_at(&wav, 24), 44_100);
            assert_eq!(u32_at(&wav, 28), 88_200);
            assert_eq!(u16_at(&wav, 32), 2);
            assert_eq!(u16_at(&wav, 34), 16);
            assert_eq!(wav_header_error(&wav), None, "{event:?}");
        }
    }

    #[test]
    fn tab_slash_duration_matches_fx_animation_constant() {
        let wav = synthesize(SoundEvent::TabSlash, DEFAULT_SOUND_VOLUME);
        let samples = pcm_samples(&wav).count();
        let expected = (fx::SCAN_CUT_SECONDS * SAMPLE_RATE as f32).round() as usize;
        assert_eq!(samples, expected);
        let duration = samples as f32 / SAMPLE_RATE as f32;
        assert!(
            (duration - fx::SCAN_CUT_SECONDS).abs() < 0.000_02,
            "TabSlash duration {duration} must match SCAN_CUT_SECONDS {}",
            fx::SCAN_CUT_SECONDS
        );
    }

    #[test]
    fn other_events_have_expected_durations() {
        for (event, expected) in [
            (SoundEvent::ScanComplete, SCAN_COMPLETE_SECONDS),
            (SoundEvent::ActionSuccess, ACTION_SUCCESS_SECONDS),
            (SoundEvent::Warning, WARNING_SECONDS),
        ] {
            let wav = synthesize(event, DEFAULT_SOUND_VOLUME);
            let duration = pcm_samples(&wav).count() as f32 / SAMPLE_RATE as f32;
            assert!(
                (duration - expected).abs() < 0.000_05,
                "{event:?}: {duration} != {expected}"
            );
        }
    }

    #[test]
    fn volume_scales_pcm_amplitudes() {
        for event in SoundEvent::ALL {
            let full = peak_amplitude(&synthesize(event, MAX_SOUND_VOLUME));
            let half = peak_amplitude(&synthesize(event, 0.5));
            let quiet = peak_amplitude(&synthesize(event, 0.05));
            let silent = peak_amplitude(&synthesize(event, MIN_SOUND_VOLUME));
            assert!(full > 1_000, "{event:?} is unexpectedly quiet");
            let ratio = half as f32 / full as f32;
            assert!(
                (ratio - 0.5).abs() < 0.002,
                "{event:?}: volume scaling ratio {ratio}"
            );
            assert!(quiet > 0 && quiet < half);
            assert_eq!(silent, 0, "{event:?} must be silent at 0%");
        }
        assert!((clamp_volume(0.0) - MIN_SOUND_VOLUME).abs() < f32::EPSILON);
        assert_eq!(MIN_SOUND_VOLUME, 0.0);
        assert!((clamp_volume(5.0) - MAX_SOUND_VOLUME).abs() < f32::EPSILON);
        assert!((clamp_volume(f32::NAN) - DEFAULT_SOUND_VOLUME).abs() < f32::EPSILON);
    }

    #[test]
    fn buffers_start_and_end_at_silence() {
        for event in SoundEvent::ALL {
            let wav = synthesize(event, MAX_SOUND_VOLUME);
            let samples: Vec<i16> = pcm_samples(&wav).collect();
            assert_eq!(samples[0], 0, "{event:?} first sample must be silent");
            assert_eq!(
                samples[samples.len() - 1],
                0,
                "{event:?} last sample must be silent"
            );
            let edge = samples
                .iter()
                .take(4)
                .chain(samples.iter().rev().take(4))
                .map(|sample| i32::from(*sample).abs())
                .max()
                .unwrap_or(0);
            assert!(edge < 200, "{event:?} has an audible edge click: {edge}");
        }
    }

    #[test]
    fn cache_rebuilds_only_when_volume_changes() {
        let mut cache = SoundCache::empty();
        assert!(cache.prepare(DEFAULT_SOUND_VOLUME));
        assert!(!cache.prepare(DEFAULT_SOUND_VOLUME));
        let quiet = cache.buffer(SoundEvent::ScanComplete).to_vec();
        assert!(cache.prepare(0.8));
        let loud = cache.buffer(SoundEvent::ScanComplete).to_vec();
        assert_ne!(quiet, loud);
        assert_eq!(quiet.len(), loud.len());
        assert!(cache.prepare(1.0));
        assert!(!cache.prepare(2.0));
        assert!(cache.buffer(SoundEvent::TabSlash).len() > WAV_HEADER_LEN);
    }

    #[test]
    fn default_config_keeps_all_event_sounds_off_until_enabled() {
        let defaults = AppConfig::default();
        for event in SoundEvent::ALL {
            assert!(
                !event_enabled(event, &defaults),
                "{event:?} must stay silent with default settings"
            );
        }

        let mut enabled = defaults;
        enabled.sound_enabled = true;
        assert!(event_enabled(SoundEvent::ScanComplete, &enabled));
        assert!(event_enabled(SoundEvent::ActionSuccess, &enabled));
        assert!(event_enabled(SoundEvent::Warning, &enabled));
        assert!(!event_enabled(SoundEvent::TabSlash, &enabled));

        enabled.sound_tab_slash = true;
        assert!(event_enabled(SoundEvent::TabSlash, &enabled));

        enabled.animations = AnimationMode::Off;
        for event in SoundEvent::ALL {
            assert!(!event_enabled(event, &enabled));
        }
    }
}
