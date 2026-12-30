//! Трёхэтапная фильтрация дубликатов и эвристики для выбора «лучшего» имени.

use std::cmp::Ordering;
use std::collections::HashMap;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use blake3::{Hash, Hasher};
use rayon::prelude::*;

use crate::hash::{PARTIAL_CHUNK_SIZE, hash_full_with_progress, hash_partial};
use crate::progress::{Progress, Stage};
use crate::scan::{FileInfo, hard_link_info};
use crate::session::{flush_media_cache, get_cached_file_hashes, store_cached_file_hashes};

/// Размер краевого блока быстрого режима: 64 КБ в начале и 64 КБ в конце.
const FAST_EDGE_CHUNK_BYTES: u64 = 65_536;
/// Суммарный максимум чтения на файл в быстром режиме (128 КБ).
const FAST_EDGE_TOTAL_BYTES: u64 = FAST_EDGE_CHUNK_BYTES * 2;
/// Быстрый режим намеренно ограничен двумя потоками, чтобы не перегружать
/// диск и процессор во время многотерабайтных сканов.
const FAST_SCAN_THREADS: usize = 2;
/// Порция заданий между короткими паузами: успевает остыть очередь I/O.
const FAST_SCAN_BATCH_JOBS: usize = 64;

/// Статистика вычисления хешей.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct HashStats {
    /// Файлов в группах одинакового размера (кандидаты для частичного хеша).
    pub size_candidates: u64,
    /// Успешно вычисленных частичных хешей.
    pub partial_hashed: u64,
    /// Успешно вычисленных полных хешей.
    pub full_hashed: u64,
}

type GroupId = usize;
type PartialKey = (GroupId, Hash);
type HashFailure = (PathBuf, std::io::Error);
type PartialResult = Result<(GroupId, FileInfo, Hash), HashFailure>;
type FullResult = Result<(PartialKey, Hash, FileInfo), HashFailure>;

/// Группа файлов с одинаковым размером и одинаковым содержимым.
#[derive(Debug, Clone)]
pub struct DuplicateGroup {
    pub size: u64,
    pub partial_hash: Hash,
    pub full_hash: Hash,
    /// Файлы группы, отсортированные по полному пути.
    pub files: Vec<FileInfo>,
}

impl DuplicateGroup {
    /// Сколько байт физически освободится, если оставить только первый файл
    /// группы (индекс 0), а остальные выбранные удалить.
    ///
    /// Учитывает жёсткие ссылки: удаление имени, у которого остаются другие
    /// ссылки, места не освобождает; общий размер учитывается один раз и
    /// только когда удаляются все ссылки на файл. Если сведения о ссылках
    /// недоступны, результат консервативно не завышается.
    pub fn wasted_bytes(&self) -> u64 {
        self.reclaimable_bytes_for_kept(0)
    }

    /// Сколько байт физически освободится, если оставить файл с индексом
    /// `kept_index`, а все остальные файлы группы удалить.
    ///
    /// Неверный индекс не выбирает ни одного файла-хранителя и даёт 0:
    /// консервативно не обещаем освобождение без оставленной копии.
    pub fn reclaimable_bytes_for_kept(&self, kept_index: usize) -> u64 {
        if self.files.is_empty() || kept_index >= self.files.len() {
            return 0;
        }
        let mut selected = vec![true; self.files.len()];
        selected[kept_index] = false;
        reclaimable_bytes_for_selection(&self.files, &selected)
    }

    /// Суммарный размер всех файлов группы.
    pub fn total_bytes(&self) -> u64 {
        self.size.saturating_mul(self.files.len() as u64)
    }

    /// Индекс файла, который остаётся при стратегии «оставить самый старый».
    pub fn oldest_index(&self) -> usize {
        keep_index(&self.files, KeepStrategy::Oldest)
    }

    /// Индекс файла, который остаётся при стратегии «оставить самый новый».
    pub fn newest_index(&self) -> usize {
        keep_index(&self.files, KeepStrategy::Newest)
    }

    /// Индекс файла с лучшим (самым коротким информативным) именем.
    pub fn best_name_index(&self) -> usize {
        best_name_index(&self.files)
    }
}

/// Сколько байт физически освободится при удалении выбранных файлов с учётом
/// жёстких ссылок.
///
/// `selected` параллелен `files`: `true` означает, что файл будет удалён.
/// Файлы группируются по физической идентичности `(volume_serial, file_index)`
/// из WinAPI. Размер такой группы засчитывается один раз, только если выбраны
/// ВСЕ ссылки на этот файл (`nNumberOfLinks`): иначе хотя бы одна ссылка
/// останется, и место не освободится. Обычные файлы (`links == 1`) дают
/// прежнюю сумму размеров. Если WinAPI недоступен или вернул ошибку, а также
/// для reparse-точек и каталогов соответствующий файл не засчитывается:
/// оценка никогда не завышается.
pub fn reclaimable_bytes_for_selection(files: &[FileInfo], selected: &[bool]) -> u64 {
    // (volume_serial, file_index) -> (наибольшее известное число ссылок,
    // число выбранных записей, минимальный заявленный размер).
    let mut identities: HashMap<(u64, u64), (u32, usize, u64)> = HashMap::new();
    for (index, file) in files.iter().enumerate() {
        if !selected.get(index).copied().unwrap_or(false) {
            continue;
        }
        let Ok(information) = hard_link_info(&file.path) else {
            continue;
        };
        if information.is_reparse_point || information.is_directory {
            continue;
        }
        let entry = identities
            .entry((information.volume_serial, information.file_index))
            .or_insert((information.links.max(1), 0, file.size));
        // Большее число ссылок делает оценку только осторожнее, а меньший
        // размер не позволяет завысить результат при расхождении снимков.
        entry.0 = entry.0.max(information.links.max(1));
        entry.1 += 1;
        entry.2 = entry.2.min(file.size);
        entry.2 = entry.2.min(information.size);
    }

    identities
        .values()
        .filter(|(links, count, _)| *count >= *links as usize)
        .fold(0_u64, |total, (_, _, size)| total.saturating_add(*size))
}

/// Вариант [`reclaimable_bytes_for_selection`] по индексам выбранных файлов.
///
/// Некорректные индексы и повторы игнорируются.
pub fn reclaimable_bytes_for_indices(files: &[FileInfo], selected_indices: &[usize]) -> u64 {
    let mut selected = vec![false; files.len()];
    for &index in selected_indices {
        if let Some(flag) = selected.get_mut(index) {
            *flag = true;
        }
    }
    reclaimable_bytes_for_selection(files, &selected)
}

/// Сколько байт физически освободится при удалении всех переданных файлов.
pub fn reclaimable_bytes_for_all(files: &[FileInfo]) -> u64 {
    let selected = vec![true; files.len()];
    reclaimable_bytes_for_selection(files, &selected)
}

/// Стратегия пакетного удаления: какой файл группы остаётся.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeepStrategy {
    Oldest,
    Newest,
}

impl KeepStrategy {
    pub fn keeper_index(self, files: &[FileInfo]) -> usize {
        keep_index(files, self)
    }
}

/// Трёхэтапный поиск дубликатов:
/// 1) группировка по размеру;
/// 2) параллельный частичный хеш (начало + конец) только для групп одинакового размера;
/// 3) параллельный полный хеш только для совпавших по размеру и частичному хешу.
///
/// Файлы, которые не прошли какой-либо этап, не попадают в результат. Ошибки
/// чтения выводятся в stderr и не прерывают обработку остальных файлов.
/// Группы отсортированы по убыванию потенциально освобождаемого объёма, затем
/// по пути первого файла; файлы внутри группы — по пути.
pub fn find_duplicate_groups(files: Vec<FileInfo>, stats: &mut HashStats) -> Vec<DuplicateGroup> {
    find_duplicate_groups_with_progress(files, stats, &Progress::disabled())
}

/// То же, что [`find_duplicate_groups`], но сообщает о ходе хеширования в `progress`.
pub fn find_duplicate_groups_with_progress(
    files: Vec<FileInfo>,
    stats: &mut HashStats,
    progress: &Progress,
) -> Vec<DuplicateGroup> {
    if progress.is_cancelled() {
        return Vec::new();
    }
    // Этап 1. Размер — самый дешёвый признак: он уже получен при обходе.
    let mut by_size: HashMap<u64, Vec<FileInfo>> = HashMap::new();
    for file in files {
        by_size.entry(file.size).or_default().push(file);
    }

    let mut size_groups: Vec<(u64, Vec<FileInfo>)> = by_size
        .into_iter()
        .filter(|(_, group)| group.len() > 1)
        .collect();
    size_groups.sort_unstable_by_key(|(size, _)| *size);

    let mut sizes = Vec::with_capacity(size_groups.len());
    let mut partial_jobs: Vec<(usize, FileInfo)> = Vec::new();
    for (group_id, (size, mut group)) in size_groups.into_iter().enumerate() {
        group.sort_unstable_by(|left, right| left.path.cmp(&right.path));
        sizes.push(size);
        stats.size_candidates += group.len() as u64;
        partial_jobs.extend(group.into_iter().map(|file| (group_id, file)));
    }

    // Этап 2. Частичный хеш — параллельно для всех групп одинакового размера.
    // В частичный хеш входят только начало и конец файла, поэтому гигабайтные
    // видео не читаются целиком, если различаются уже на этом этапе.
    let partial_total_bytes = partial_jobs.iter().fold(0_u64, |total, (_, file)| {
        total.saturating_add(partial_read_bytes(file.size))
    });
    progress.begin_stage(
        Stage::Partial,
        Some(partial_jobs.len() as u64),
        Some(partial_total_bytes),
    );

    let partial_results: Vec<PartialResult> = partial_jobs
        .into_par_iter()
        .map(|(group_id, file)| {
            if progress.is_cancelled() {
                return Err((
                    file.path,
                    std::io::Error::new(std::io::ErrorKind::Interrupted, "операция отменена"),
                ));
            }
            let cached_hash = get_cached_file_hashes(&file.path, file.size, file.modified)
                .and_then(|cached| cached.partial_blake3)
                .and_then(|hex| Hash::from_hex(&hex).ok());
            let result = if let Some(hash) = cached_hash {
                Ok(hash)
            } else {
                let fresh = hash_partial(&file.path, file.size);
                if let Ok(hash) = &fresh {
                    store_cached_file_hashes(
                        &file.path,
                        file.size,
                        file.modified,
                        Some(hash.to_hex().as_ref()),
                        None,
                    );
                }
                fresh
            };
            progress.add_file();
            match result {
                Ok(hash) => {
                    progress.add_bytes(partial_read_bytes(file.size));
                    Ok((group_id, file, hash))
                }
                Err(error) => Err((file.path, error)),
            }
        })
        .collect();

    if progress.is_cancelled() {
        return Vec::new();
    }
    let mut partial_groups: HashMap<PartialKey, Vec<FileInfo>> = HashMap::new();
    for result in partial_results {
        match result {
            Ok((group_id, file, hash)) => {
                stats.partial_hashed += 1;
                partial_groups
                    .entry((group_id, hash))
                    .or_default()
                    .push(file);
            }
            Err((path, error)) => {
                if progress.is_cancelled() {
                    continue;
                }
                progress.clear();
                eprintln!(
                    "Предупреждение: не удалось вычислить частичный хеш {}: {error}",
                    path.display()
                );
            }
        }
    }

    // Сортируем частичные группы, чтобы порядок параллельных заданий полного
    // хеша (и предупреждений о чтении) не зависел от случайного порядка HashMap.
    let mut partial_candidates: Vec<(PartialKey, Vec<FileInfo>)> = partial_groups
        .into_iter()
        .filter(|(_, group)| group.len() > 1)
        .collect();
    for (_, group) in &mut partial_candidates {
        group.sort_unstable_by(|left, right| left.path.cmp(&right.path));
    }
    partial_candidates.sort_unstable_by(|(left_key, left_group), (right_key, right_group)| {
        left_key
            .0
            .cmp(&right_key.0)
            .then_with(|| left_group[0].path.cmp(&right_group[0].path))
    });

    let mut full_jobs: Vec<(PartialKey, FileInfo)> = Vec::new();
    for (key, group) in partial_candidates {
        full_jobs.extend(group.into_iter().map(|file| (key, file)));
    }

    // Этап 3. Полный хеш — только для файлов, совпавших по размеру и частичному хешу.
    let full_total_bytes = full_jobs
        .iter()
        .fold(0_u64, |total, (_, file)| total.saturating_add(file.size));
    progress.begin_stage(
        Stage::Full,
        Some(full_jobs.len() as u64),
        Some(full_total_bytes),
    );

    let full_results: Vec<FullResult> = full_jobs
        .into_par_iter()
        .map(|(key, file)| {
            if progress.is_cancelled() {
                return Err((
                    file.path,
                    std::io::Error::new(std::io::ErrorKind::Interrupted, "операция отменена"),
                ));
            }
            let cached_full = get_cached_file_hashes(&file.path, file.size, file.modified)
                .and_then(|cached| cached.full_blake3)
                .and_then(|hex| Hash::from_hex(&hex).ok());
            let result = cached_full
                .map(Ok)
                .unwrap_or_else(|| hash_full_with_progress(&file.path, file.size, progress));
            progress.add_file();
            match result {
                Ok(hash) => {
                    if cached_full.is_none() {
                        store_cached_file_hashes(
                            &file.path,
                            file.size,
                            file.modified,
                            Some(key.1.to_hex().as_ref()),
                            Some(hash.to_hex().as_ref()),
                        );
                    }
                    Ok((key, hash, file))
                }
                Err(error) => Err((file.path, error)),
            }
        })
        .collect();

    if progress.is_cancelled() {
        return Vec::new();
    }
    let mut full_groups: HashMap<(PartialKey, Hash), Vec<FileInfo>> = HashMap::new();
    for result in full_results {
        match result {
            Ok((key, hash, file)) => {
                stats.full_hashed += 1;
                full_groups.entry((key, hash)).or_default().push(file);
            }
            Err((path, error)) => {
                if progress.is_cancelled() {
                    continue;
                }
                progress.clear();
                eprintln!(
                    "Предупреждение: не удалось вычислить полный хеш {}: {error}",
                    path.display()
                );
            }
        }
    }

    let mut groups = Vec::new();
    for (((group_id, partial_hash), full_hash), mut group) in full_groups {
        if group.len() > 1 {
            group.sort_unstable_by(|left, right| left.path.cmp(&right.path));
            let Some(&size) = sizes.get(group_id) else {
                continue;
            };
            groups.push(DuplicateGroup {
                size,
                partial_hash,
                full_hash,
                files: group,
            });
        }
    }

    // Считаем освобождаемый объём один раз на группу: каждый вызов
    // wasted_bytes обращается к WinAPI, а компаратор вызывается многократно.
    let mut ranked: Vec<(u64, DuplicateGroup)> = groups
        .into_iter()
        .map(|group| (group.wasted_bytes(), group))
        .collect();
    ranked.sort_unstable_by(|(left_bytes, left), (right_bytes, right)| {
        right_bytes
            .cmp(left_bytes)
            .then_with(|| left.files[0].path.cmp(&right.files[0].path))
    });
    let _ = flush_media_cache();
    ranked.into_iter().map(|(_, group)| group).collect()
}

/// Читает ровно `len` байт с позиции `offset`.
fn read_exact_at(file: &mut File, offset: u64, len: u64) -> std::io::Result<Vec<u8>> {
    file.seek(SeekFrom::Start(offset))?;
    let mut buffer = vec![0_u8; len as usize];
    file.read_exact(&mut buffer)?;
    Ok(buffer)
}

/// Сколько байт прочитает [`fast_edge_hash`] для файла данного размера.
fn fast_edge_read_bytes(size: u64) -> u64 {
    size.min(FAST_EDGE_TOTAL_BYTES)
}

/// Быстрый краевой отпечаток: BLAKE3 по первым 64 КБ и последним 64 КБ
/// файла. Файлы размером до 128 КБ читаются целиком. Тяжёлые данные в
/// середине больших файлов не читаются, поэтому режим почти не нагружает диск.
pub fn fast_edge_hash(path: &Path, size: u64) -> std::io::Result<Hash> {
    let mut file = File::open(path)?;
    let mut hasher = Hasher::new();
    // Размер добавляем в отпечаток, чтобы разные по длине файлы не могли
    // случайно совпасть только по краям (группировка по размеру это и так
    // гарантирует, но отпечаток остаётся самодостаточным).
    hasher.update(&size.to_le_bytes());
    if size <= FAST_EDGE_TOTAL_BYTES {
        let whole = read_exact_at(&mut file, 0, size)?;
        hasher.update(&whole);
    } else {
        let head = read_exact_at(&mut file, 0, FAST_EDGE_CHUNK_BYTES)?;
        hasher.update(&head);
        let tail = read_exact_at(
            &mut file,
            size - FAST_EDGE_CHUNK_BYTES,
            FAST_EDGE_CHUNK_BYTES,
        )?;
        hasher.update(&tail);
    }
    Ok(hasher.finalize())
}

fn fast_edge_job(group_id: GroupId, file: FileInfo, progress: &Progress) -> PartialResult {
    if progress.is_cancelled() {
        return Err((
            file.path,
            std::io::Error::new(std::io::ErrorKind::Interrupted, "операция отменена"),
        ));
    }
    let result = fast_edge_hash(&file.path, file.size);
    progress.add_file();
    match result {
        Ok(hash) => {
            progress.add_bytes(fast_edge_read_bytes(file.size));
            Ok((group_id, file, hash))
        }
        Err(error) => Err((file.path, error)),
    }
}

/// Быстрый поиск дубликатов (без прогресса): размер → краевой BLAKE3-хеш.
pub fn find_duplicate_groups_fast(
    files: Vec<FileInfo>,
    stats: &mut HashStats,
) -> Vec<DuplicateGroup> {
    find_duplicate_groups_fast_with_progress(files, stats, &Progress::disabled())
}

/// Быстрый щадящий поиск дубликатов:
/// 1) точная группировка по размеру без открытия файлов;
/// 2) BLAKE3 только по первым 64 КБ и последним 64 КБ каждого кандидата
///    (файлы до 128 КБ читаются целиком);
/// 3) не более двух рабочих потоков и 1 мс паузы между порциями заданий.
///
/// Полный хеш, декодирование видео и dHash-анализ изображений не выполняются.
/// Результат имеет ту же структуру [`DuplicateGroup`], поэтому правила
/// сохранения последней копии и учёта жёстких ссылок продолжают работать.
pub fn find_duplicate_groups_fast_with_progress(
    files: Vec<FileInfo>,
    stats: &mut HashStats,
    progress: &Progress,
) -> Vec<DuplicateGroup> {
    if progress.is_cancelled() {
        return Vec::new();
    }
    // Этап 1. Только размер из уже собранных метаданных: ни одного открытия.
    let mut by_size: HashMap<u64, Vec<FileInfo>> = HashMap::new();
    for file in files {
        by_size.entry(file.size).or_default().push(file);
    }
    let mut size_groups: Vec<(u64, Vec<FileInfo>)> = by_size
        .into_iter()
        .filter(|(_, group)| group.len() > 1)
        .collect();
    size_groups.sort_unstable_by_key(|(size, _)| *size);

    let mut sizes = Vec::with_capacity(size_groups.len());
    let mut jobs: Vec<(usize, FileInfo)> = Vec::new();
    for (group_id, (size, mut group)) in size_groups.into_iter().enumerate() {
        group.sort_unstable_by(|left, right| left.path.cmp(&right.path));
        sizes.push(size);
        stats.size_candidates += group.len() as u64;
        jobs.extend(group.into_iter().map(|file| (group_id, file)));
    }
    if jobs.is_empty() {
        return Vec::new();
    }

    // Этап 2. Краевой хеш — только для файлов одинакового размера.
    let total_bytes = jobs.iter().fold(0_u64, |total, (_, file)| {
        total.saturating_add(fast_edge_read_bytes(file.size))
    });
    progress.begin_stage(Stage::Partial, Some(jobs.len() as u64), Some(total_bytes));

    // Свой пул не больше чем на 2 потока: глобальный rayon-пул может иметь
    // десятки потоков и в быстром режиме не используется.
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(FAST_SCAN_THREADS)
        .thread_name(|index| format!("vd-fast-scan-{index}"))
        .build()
        .ok();

    let mut batches: Vec<Vec<(usize, FileInfo)>> = Vec::new();
    let mut jobs = jobs.into_iter();
    loop {
        let batch: Vec<(usize, FileInfo)> = jobs.by_ref().take(FAST_SCAN_BATCH_JOBS).collect();
        if batch.is_empty() {
            break;
        }
        batches.push(batch);
    }

    let mut results: Vec<PartialResult> = Vec::with_capacity(batches.iter().map(Vec::len).sum());
    let batch_count = batches.len();
    for (batch_index, batch) in batches.into_iter().enumerate() {
        if progress.is_cancelled() {
            break;
        }
        let batch_results: Vec<PartialResult> = match &pool {
            Some(pool) => pool.install(|| {
                batch
                    .into_par_iter()
                    .map(|(group_id, file)| fast_edge_job(group_id, file, progress))
                    .collect()
            }),
            // Если пул не удалось создать, работаем последовательно: это
            // строго не превышает лимит в два потока.
            None => batch
                .into_iter()
                .map(|(group_id, file)| fast_edge_job(group_id, file, progress))
                .collect(),
        };
        results.extend(batch_results);
        if progress.is_cancelled() {
            break;
        }
        if batch_index + 1 < batch_count {
            // Даём ОС и диску передохнуть между порциями больших очередей.
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
    }
    if progress.is_cancelled() {
        return Vec::new();
    }

    let mut fast_groups: HashMap<PartialKey, Vec<FileInfo>> = HashMap::new();
    for result in results {
        match result {
            Ok((group_id, file, hash)) => {
                stats.partial_hashed += 1;
                // Отдельного полного хеша в быстром режиме нет; для
                // статистики интерфейса считаем краевой отпечаток финальным.
                stats.full_hashed += 1;
                fast_groups.entry((group_id, hash)).or_default().push(file);
            }
            Err((path, error)) => {
                if progress.is_cancelled() {
                    continue;
                }
                progress.clear();
                eprintln!(
                    "Предупреждение: не удалось вычислить краевой хеш {}: {error}",
                    path.display()
                );
            }
        }
    }

    let mut groups = Vec::new();
    for ((group_id, hash), mut group) in fast_groups {
        if group.len() > 1 {
            group.sort_unstable_by(|left, right| left.path.cmp(&right.path));
            let Some(&size) = sizes.get(group_id) else {
                continue;
            };
            groups.push(DuplicateGroup {
                size,
                partial_hash: hash,
                full_hash: hash,
                files: group,
            });
        }
    }

    // Тот же порядок групп, что и в глубоком режиме.
    let mut ranked: Vec<(u64, DuplicateGroup)> = groups
        .into_iter()
        .map(|group| (group.wasted_bytes(), group))
        .collect();
    ranked.sort_unstable_by(|(left_bytes, left), (right_bytes, right)| {
        right_bytes
            .cmp(left_bytes)
            .then_with(|| left.files[0].path.cmp(&right.files[0].path))
    });
    ranked.into_iter().map(|(_, group)| group).collect()
}

/// Сколько байт прочитает [`hash_partial`] для файла данного размера.
fn partial_read_bytes(size: u64) -> u64 {
    let prefix = size.min(PARTIAL_CHUNK_SIZE);
    let suffix = size
        .saturating_sub(PARTIAL_CHUNK_SIZE)
        .min(PARTIAL_CHUNK_SIZE);
    prefix + suffix
}

/// Выбирает индекс файла, который остаётся при пакетном удалении.
///
/// Первичный критерий — время изменения. При равном времени (или одинаковой
/// точности меток файловой системы) выбирается файл с лучшим именем; если и
/// имена равнозначны — первый по полному пути. Тот же выбор используется для
/// меток [СТАРЕЙШИЙ] и [НОВЕЙШИЙ], поэтому метка всегда соответствует действию
/// old/new.
pub fn keep_index(files: &[FileInfo], strategy: KeepStrategy) -> usize {
    (0..files.len())
        .min_by(|&left, &right| {
            let time_order = files[left].modified.cmp(&files[right].modified);
            let time_order = match strategy {
                KeepStrategy::Oldest => time_order,
                KeepStrategy::Newest => time_order.reverse(),
            };
            time_order.then_with(|| compare_names(&files[left].path, &files[right].path))
        })
        .unwrap_or(0)
}

/// Индекс файла с лучшим именем в группе.
pub fn best_name_index(files: &[FileInfo]) -> usize {
    (0..files.len())
        .min_by(|&left, &right| compare_names(&files[left].path, &files[right].path))
        .unwrap_or(0)
}

/// Сравнение имён: лучший кандидат считается меньшим.
///
/// Эвристика «лучшего имени»:
/// 1. имя не должно выглядеть копией: хвостовые `(1)`, `[2]`, слова `copy`,
///    `копия` (в том числе с разделителями `_`, `-`, пробел или номером);
/// 2. основа имени должна быть информативной: 1–2 символа считаются слабыми;
/// 3. среди равноценных вариантов короче основа — лучше;
/// 4. затем сравниваются имя в нижнем регистре и полный путь.
///
/// Это именно эвристика для пометки, а не критерий удаления: пакетные режимы
/// всегда сохраняют файл по времени изменения.
pub fn compare_names(left_path: &Path, right_path: &Path) -> Ordering {
    name_quality(left_path)
        .cmp(&name_quality(right_path))
        .then_with(|| name_sort_key(left_path).cmp(&name_sort_key(right_path)))
        .then_with(|| left_path.cmp(right_path))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct NameQuality {
    copy_like: bool,
    too_short: bool,
    stem_chars: usize,
}

fn name_quality(path: &Path) -> NameQuality {
    let stem = path
        .file_stem()
        .map(|value| value.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    let stem = stem.trim();
    let stem_chars = stem.chars().count();
    NameQuality {
        copy_like: is_copy_like_stem(stem),
        too_short: stem_chars < 3,
        stem_chars,
    }
}

fn name_sort_key(path: &Path) -> String {
    path.file_name()
        .map(|value| value.to_string_lossy().to_lowercase())
        .unwrap_or_default()
}

fn has_trailing_counter(stem: &str, open: char, close: char) -> bool {
    let Some(prefix) = stem.strip_suffix(close) else {
        return false;
    };
    let Some(start) = prefix.rfind(open) else {
        return false;
    };
    let inside = prefix[start + open.len_utf8()..].trim();
    !inside.is_empty() && inside.bytes().all(|byte| byte.is_ascii_digit())
}

/// Проверяет, похожа ли основа имени на автоматическую копию.
fn is_copy_like_stem(stem: &str) -> bool {
    let stem = stem.trim().to_lowercase();
    if stem.is_empty() {
        return false;
    }

    // «video (1)», «video(12)», «video [2]», «video - Copy (3)».
    if has_trailing_counter(&stem, '(', ')') || has_trailing_counter(&stem, '[', ']') {
        return true;
    }

    // «video - Copy», «video_copy_2», «video копия», «copy of video».
    let normalized = stem.replace(['_', '-', '.'], " ");
    let tokens: Vec<&str> = normalized.split_whitespace().collect();
    if tokens.is_empty() {
        return false;
    }
    if tokens.windows(2).any(|pair| {
        pair[0].trim_matches(|c: char| !c.is_alphanumeric()) == "copy" && pair[1] == "of"
    }) {
        return true;
    }

    // Номер после слова копии не должен мешать распознаванию: «video copy 2».
    let mut end = tokens.len();
    while end > 0 && tokens[end - 1].chars().all(|c| c.is_ascii_digit()) {
        end -= 1;
    }
    if end == 0 {
        return false;
    }
    let last = tokens[end - 1].trim_matches(|c: char| !c.is_alphanumeric());
    matches!(last, "copy" | "копия" | "копи")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{Duration, UNIX_EPOCH};

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(label: &str) -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let path = std::env::temp_dir().join(format!(
                "video_dupes_dup_{label}_{}_{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn scanned(path: &Path) -> FileInfo {
        let metadata = fs::metadata(path).unwrap();
        FileInfo {
            path: path.to_path_buf(),
            size: metadata.len(),
            modified: metadata.modified().unwrap(),
        }
    }

    fn file(name: &str, seconds: u64) -> FileInfo {
        FileInfo {
            path: PathBuf::from(name),
            size: 10,
            modified: UNIX_EPOCH + Duration::from_secs(seconds),
        }
    }

    fn best(names: &[&str]) -> usize {
        let files: Vec<FileInfo> = names.iter().map(|name| file(name, 10)).collect();
        best_name_index(&files)
    }

    #[test]
    fn copy_markers_are_detected() {
        for stem in [
            "video (1)",
            "video(12)",
            "video [2]",
            "video - copy",
            "video_copy_2",
            "video копия",
            "video_Копия 3",
            "copy of video",
            "video (copy)",
        ] {
            assert!(is_copy_like_stem(stem), "ожидалась копия: {stem}");
        }
        for stem in ["video", "отпуск 2025", "IMG_1234", "movie.1080p", "copycat"] {
            assert!(!is_copy_like_stem(stem), "не ожидалась копия: {stem}");
        }
    }

    #[test]
    fn best_name_prefers_original_over_numbered_copy() {
        assert_eq!(best(&["video (1).mp4", "video.mp4"]), 1);
        assert_eq!(best(&["video (1).mp4", "video.mp4", "video (2).mp4"]), 1);
        assert_eq!(best(&["video - Copy.mp4", "video.mp4"]), 1);
    }

    #[test]
    fn best_name_avoids_too_short_and_chooses_shorter_informative_stem() {
        assert_eq!(best(&["a.mp4", "vacation.mp4"]), 1);
        assert_eq!(best(&["vacation_final.mp4", "vacation.mp4"]), 1);
        assert_eq!(
            best(&["Отпуск (2024) (1).mp4", "Отпуск (2024).mp4"]),
            1,
            "копия с (1) должна проигрывать даже имени с годом в скобках"
        );
    }

    #[test]
    fn equal_names_are_resolved_by_full_path() {
        assert_eq!(best(&[r"z\clip.mp4", r"a\clip.mp4"]), 1);
    }

    #[test]
    fn oldest_and_newest_use_time_then_best_name() {
        let files = vec![
            file("new.mp4", 30),
            file("old.mp4", 10),
            file("mid.mp4", 20),
        ];
        assert_eq!(keep_index(&files, KeepStrategy::Oldest), 1);
        assert_eq!(keep_index(&files, KeepStrategy::Newest), 0);

        let tied = vec![file("video (1).mp4", 10), file("video.mp4", 10)];
        assert_eq!(keep_index(&tied, KeepStrategy::Oldest), 1);
        assert_eq!(keep_index(&tied, KeepStrategy::Newest), 1);
    }

    #[test]
    fn group_wasted_and_total_bytes() {
        // Живые обычные файлы: wasted_bytes теперь учитывает физические
        // ссылки и для недоступных путей консервативно возвращает 0.
        let directory = TempDir::new("group");
        let mut files = Vec::new();
        for name in ["a.mp4", "b.mp4", "c.mp4"] {
            let path = directory.path().join(name);
            fs::write(&path, vec![7_u8; 100]).unwrap();
            files.push(scanned(&path));
        }
        let group = DuplicateGroup {
            size: 100,
            partial_hash: blake3::hash(b"partial"),
            full_hash: blake3::hash(b"full"),
            files,
        };
        assert_eq!(group.wasted_bytes(), 200);
        assert_eq!(group.total_bytes(), 300);
    }

    #[test]
    fn reclaim_ordinary_files_keeps_previous_sum() {
        let directory = TempDir::new("reclaim_ordinary");
        let paths: Vec<PathBuf> = ["one.bin", "two.bin", "three.bin"]
            .iter()
            .map(|name| {
                let path = directory.path().join(name);
                fs::write(&path, vec![3_u8; 10]).unwrap();
                path
            })
            .collect();
        let files: Vec<FileInfo> = paths.iter().map(|path| scanned(path)).collect();

        assert_eq!(
            reclaimable_bytes_for_selection(&files, &[true, false, true]),
            20
        );
        assert_eq!(
            reclaimable_bytes_for_selection(&files, &[true, true, true]),
            30
        );
        assert_eq!(
            reclaimable_bytes_for_selection(&files, &[false, false, false]),
            0
        );
        assert_eq!(reclaimable_bytes_for_indices(&files, &[0, 2, 2, 99]), 20);
        assert_eq!(reclaimable_bytes_for_all(&files), 30);
    }

    #[test]
    fn reclaim_does_not_count_errors_or_missing_files() {
        let files = vec![
            file("does-not-exist-1.mp4", 1),
            file("does-not-exist-2.mp4", 2),
        ];
        assert_eq!(
            reclaimable_bytes_for_selection(&files, &[true, true]),
            0,
            "ошибка WinAPI/отсутствие файла не должны завышать оценку"
        );
    }

    #[cfg(windows)]
    #[test]
    fn reclaim_counts_hardlinked_data_only_when_all_links_selected() {
        let directory = TempDir::new("reclaim_links");
        let keeper = directory.path().join("keeper.bin");
        let first = directory.path().join("first.bin");
        let second = directory.path().join("second.bin");
        fs::write(&keeper, vec![1_u8; 1000]).unwrap();
        fs::hard_link(&keeper, &first).unwrap();
        fs::hard_link(&keeper, &second).unwrap();

        let information = hard_link_info(&first).unwrap();
        assert!(information.is_hard_link);
        assert!(information.links >= 3);

        // В списке только две ссылки из трёх: третья (keeper) остаётся.
        let copies = vec![scanned(&first), scanned(&second)];
        assert_eq!(
            reclaimable_bytes_for_selection(&copies, &[true, true]),
            0,
            "nNumberOfLinks больше числа выбранных ссылок — освобождения нет"
        );
        assert_eq!(reclaimable_bytes_for_selection(&copies, &[true, false]), 0);

        let all = vec![scanned(&keeper), scanned(&first), scanned(&second)];
        assert_eq!(
            reclaimable_bytes_for_selection(&all, &[true, true, true]),
            1000,
            "все три ссылки выбраны — размер засчитывается один раз"
        );
        assert_eq!(
            reclaimable_bytes_for_selection(&all, &[false, true, true]),
            0,
            "оставленная ссылка keeper не даёт освободить место"
        );
        assert_eq!(reclaimable_bytes_for_indices(&all, &[0, 1, 2]), 1000);

        // После удаления keeper осталось ровно две ссылки: выбор обеих
        // освобождает данные один раз.
        fs::remove_file(&keeper).unwrap();
        let remaining = vec![scanned(&first), scanned(&second)];
        assert_eq!(hard_link_info(&first).unwrap().links, 2);
        assert_eq!(
            reclaimable_bytes_for_selection(&remaining, &[true, true]),
            1000
        );
    }

    #[cfg(windows)]
    #[test]
    fn group_wasted_bytes_accounts_for_hardlinks() {
        let directory = TempDir::new("group_links");
        let keeper = directory.path().join("keeper.bin");
        let linked = directory.path().join("linked.bin");
        let separate = directory.path().join("separate.bin");
        fs::write(&keeper, vec![9_u8; 100]).unwrap();
        fs::hard_link(&keeper, &linked).unwrap();
        fs::write(&separate, vec![9_u8; 100]).unwrap();

        let group = DuplicateGroup {
            size: 100,
            partial_hash: blake3::hash(b"partial"),
            full_hash: blake3::hash(b"full"),
            files: vec![scanned(&keeper), scanned(&linked), scanned(&separate)],
        };
        // Оставляем keeper: linked остаётся ссылкой на него (0), отдельная
        // копия освобождает свои 100 байт.
        assert_eq!(group.wasted_bytes(), 100);
        // Оставляем отдельную копию: удаляются обе ссылки на keeper — 100.
        assert_eq!(group.reclaimable_bytes_for_kept(2), 100);
        assert_eq!(group.reclaimable_bytes_for_kept(99), 0);

        let only_links = DuplicateGroup {
            files: vec![scanned(&keeper), scanned(&linked)],
            ..group
        };
        // Одна из двух ссылок остаётся — физически ничего не освободится.
        assert_eq!(only_links.wasted_bytes(), 0);
    }

    #[test]
    fn fast_scan_groups_by_exact_size_and_edge_hash_only() {
        let directory = TempDir::new("fast_edges");
        const CHUNK: usize = 65_536;
        const SIZE: usize = 200_000;

        // a и b совпадают по размеру и обоим краям, но различаются в середине.
        let a = vec![1_u8; SIZE];
        let mut b = vec![1_u8; SIZE];
        b[CHUNK..SIZE - CHUNK].fill(2);
        // c отличается только последним байтом, d — уникального размера.
        let mut c = vec![1_u8; SIZE];
        c[SIZE - 1] = 9;
        let d = vec![1_u8; SIZE + 1];

        let path_a = directory.path().join("a.bin");
        let path_b = directory.path().join("b.bin");
        let path_c = directory.path().join("c.bin");
        let path_d = directory.path().join("d.bin");
        fs::write(&path_a, &a).unwrap();
        fs::write(&path_b, &b).unwrap();
        fs::write(&path_c, &c).unwrap();
        fs::write(&path_d, &d).unwrap();

        assert_eq!(
            fast_edge_hash(&path_a, SIZE as u64).unwrap(),
            fast_edge_hash(&path_b, SIZE as u64).unwrap(),
            "края и размер совпадают — быстрый отпечаток должен совпасть"
        );
        assert_ne!(blake3::hash(&a), blake3::hash(&b));
        assert_ne!(
            fast_edge_hash(&path_a, SIZE as u64).unwrap(),
            fast_edge_hash(&path_c, SIZE as u64).unwrap(),
            "разный хвост должен различаться"
        );

        let files = vec![
            scanned(&path_a),
            scanned(&path_b),
            scanned(&path_c),
            scanned(&path_d),
        ];
        let mut stats = HashStats::default();
        let groups = find_duplicate_groups_fast(files, &mut stats);
        assert_eq!(groups.len(), 1, "ожидалась только пара a+b");
        assert_eq!(groups[0].files.len(), 2);
        assert_eq!(stats.size_candidates, 3, "уникальный размер не кандидат");
        let names: Vec<String> = groups[0]
            .files
            .iter()
            .map(|file| {
                file.path
                    .file_name()
                    .unwrap()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect();
        assert_eq!(names, vec!["a.bin".to_string(), "b.bin".to_string()]);
    }
}
