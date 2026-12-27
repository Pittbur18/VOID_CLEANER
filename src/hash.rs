//! Хеширование файлов для трёхэтапной фильтрации дубликатов.

use std::fs::File;
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::Path;

use blake3::Hash;

use crate::progress::Progress;

/// Размер фрагмента для частичного хеша: первые 64 КиБ и последние 64 КиБ.
pub const PARTIAL_CHUNK_SIZE: u64 = 64 * 1024;

/// Размер буфера для полного хеширования: 1 МиБ.
pub const FULL_HASH_BUFFER_SIZE: usize = 1024 * 1024;

fn changed_size_error(expected: u64, actual: u64) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        format!(
            "размер файла изменился во время чтения (ожидалось {expected} байт, фактически {actual})"
        ),
    )
}

/// Частичный BLAKE3-хеш: первые 64 КиБ, затем последние 64 КиБ файла.
///
/// Для файлов короче 128 КиБ диапазоны не перекрываются: сначала хешируется
/// `min(размер, 64 КиБ)` байт с начала, затем остаток до конца файла, если он
/// выходит за первые 64 КиБ. Таким образом, для файла в 70 КиБ в хеш попадут
/// первые 64 КиБ и последние 6 КиБ, а не одни и те же байты дважды. Размер
/// файла одинаков внутри группы, поэтому границы фрагментов у всех кандидатов
/// совпадают.
///
/// Размер файла проверяется до и после чтения: если файл изменился во время
/// сканирования, возвращается ошибка, а не хеш потенциально другого содержимого.
pub fn hash_partial(path: &Path, expected_size: u64) -> io::Result<Hash> {
    let mut file = File::open(path)?;
    let before = file.metadata()?.len();
    if before != expected_size {
        return Err(changed_size_error(expected_size, before));
    }

    let mut hasher = blake3::Hasher::new();
    let mut buffer = [0_u8; PARTIAL_CHUNK_SIZE as usize];

    let prefix_len = expected_size.min(PARTIAL_CHUNK_SIZE) as usize;
    file.read_exact(&mut buffer[..prefix_len])?;
    hasher.update(&buffer[..prefix_len]);

    // Начало последнего 64-КиБ фрагмента, но не раньше конца уже прочитанных
    // первых 64 КиБ. При размере >= 128 КиБ это в точности size - 64 КиБ.
    let suffix_offset = PARTIAL_CHUNK_SIZE.max(expected_size.saturating_sub(PARTIAL_CHUNK_SIZE));
    if suffix_offset < expected_size {
        let suffix_len = (expected_size - suffix_offset) as usize;
        file.seek(SeekFrom::Start(suffix_offset))?;
        file.read_exact(&mut buffer[..suffix_len])?;
        hasher.update(&buffer[..suffix_len]);
    }

    let after = file.metadata()?.len();
    if after != expected_size {
        return Err(changed_size_error(expected_size, after));
    }

    Ok(hasher.finalize())
}

/// Полный BLAKE3-хеш файла с буферизованным чтением блоками по 1 МиБ.
///
/// Размер проверяется до чтения, по фактически прочитанным байтам и после
/// достижения конца файла. Это защищает от группировки файла, который изменили
/// параллельно со сканированием.
pub fn hash_full(path: &Path, expected_size: u64) -> io::Result<Hash> {
    hash_full_impl(path, expected_size, None)
}

/// Полный хеш с учётом прочитанных байт для индикатора прогресса.
pub fn hash_full_with_progress(
    path: &Path,
    expected_size: u64,
    progress: &Progress,
) -> io::Result<Hash> {
    hash_full_impl(path, expected_size, Some(progress))
}

fn hash_full_impl(
    path: &Path,
    expected_size: u64,
    progress: Option<&Progress>,
) -> io::Result<Hash> {
    let file = File::open(path)?;
    let before = file.metadata()?.len();
    if before != expected_size {
        return Err(changed_size_error(expected_size, before));
    }

    let mut reader = BufReader::with_capacity(FULL_HASH_BUFFER_SIZE, file);
    let mut hasher = blake3::Hasher::new();
    let mut total = 0_u64;

    loop {
        if progress.is_some_and(Progress::is_cancelled) {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "операция отменена",
            ));
        }
        let chunk = reader.fill_buf()?;
        if chunk.is_empty() {
            break;
        }

        let chunk_len = chunk.len() as u64;
        total = total
            .checked_add(chunk_len)
            .ok_or_else(|| changed_size_error(expected_size, u64::MAX))?;
        // Если файл вырос, чтение до EOF даст больше байт, чем было при сканировании.
        if total > expected_size {
            return Err(changed_size_error(expected_size, total));
        }

        hasher.update(chunk);
        if let Some(progress) = progress {
            progress.add_bytes(chunk_len);
        }
        let consumed = chunk.len();
        reader.consume(consumed);
    }

    if total != expected_size {
        return Err(changed_size_error(expected_size, total));
    }

    let after = reader.get_ref().metadata()?.len();
    if after != expected_size {
        return Err(changed_size_error(expected_size, after));
    }

    Ok(hasher.finalize())
}
