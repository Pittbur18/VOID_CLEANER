//! Интеграционные и библиотечные проверки `video_dupes` на временных файлах.
//!
//! Тесты создают данные во временном каталоге Cargo, не трогают корзину
//! (режим корзины проверяется только через --dry-run) и удаляют за собой файлы.

use std::fs::{self, FileTimes, OpenOptions};
use std::io::{self, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, UNIX_EPOCH};

use chrono::{DateTime, Local};
use video_dupes::hash::{hash_full, hash_partial};
use video_dupes::removal::{RemovalMode, RemovalOutcome, remove_scanned_file};
use video_dupes::scan::scan_directory;

const MIB: usize = 1024 * 1024;

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(tag: &str) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let base = PathBuf::from(env!("CARGO_TARGET_TMPDIR"));
        fs::create_dir_all(&base).expect("создать CARGO_TARGET_TMPDIR");
        let unique = NEXT.fetch_add(1, Ordering::Relaxed);
        let path = base.join(format!("{tag}_{}_{}", std::process::id(), unique));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("создать временный каталог");
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }

    fn write(&self, relative: &str, data: &[u8]) -> PathBuf {
        let path = self.path.join(relative);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("создать родительский каталог");
        }
        fs::write(&path, data).expect("записать тестовый файл");
        path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn run_cli(args: &[&str], stdin_data: &str) -> Output {
    let mut child = Command::new(env!("CARGO_BIN_EXE_video_dupes"))
        .args(args)
        .env("LOCALAPPDATA", test_local_app_data())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("запустить video_dupes");

    let mut stdin = child.stdin.take().expect("stdin ребёнка");
    let data = stdin_data.as_bytes().to_vec();
    // Пишем в отдельном потоке, чтобы не заблокироваться, если процесс завершится раньше.
    let writer = std::thread::spawn(move || {
        let _ = stdin.write_all(&data);
    });
    let output = child.wait_with_output().expect("дождаться video_dupes");
    writer.join().expect("поток записи stdin");
    output
}

/// Изолированное системное хранилище для CLI-тестов: кэш сканирования
/// пишется в `target/tmp`, а не в реальный `%LOCALAPPDATA%`.
fn test_local_app_data() -> PathBuf {
    let path = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("localappdata");
    fs::create_dir_all(&path).expect("создать тестовый LOCALAPPDATA");
    path
}

struct HookedRun {
    stdout: String,
    stderr: String,
    success: bool,
}

/// Запускает CLI, ждёт появления приглашения `prompt` в stdout, затем выполняет
/// `hook` (например, меняет файл, пока пользователь «думает») и отправляет
/// заранее заданный ответ. Нужен для детерминированной проверки защиты от
/// изменений файлов между сканированием и подтверждением.
fn run_cli_with_hook(
    args: &[&str],
    prompt: &str,
    stdin_data: &str,
    hook: impl FnOnce() + Send + 'static,
) -> HookedRun {
    let mut child = Command::new(env!("CARGO_BIN_EXE_video_dupes"))
        .args(args)
        .env("LOCALAPPDATA", test_local_app_data())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("запустить video_dupes");

    let mut stdin = child.stdin.take().expect("stdin ребёнка");
    let stdout_pipe = child.stdout.take().expect("stdout ребёнка");
    let stderr_pipe = child.stderr.take().expect("stderr ребёнка");
    let prompt = prompt.to_string();

    let stderr_thread = thread::spawn(move || {
        let mut collected = String::new();
        BufReader::new(stderr_pipe)
            .read_to_string(&mut collected)
            .expect("прочитать stderr");
        collected
    });
    let (prompt_seen_tx, prompt_seen_rx) = mpsc::channel();
    let stdout_thread = thread::spawn(move || {
        let mut reader = BufReader::new(stdout_pipe);
        let mut collected = Vec::new();
        let mut buffer = [0_u8; 1024];
        let mut notified = false;
        loop {
            let read = match reader.read(&mut buffer) {
                Ok(0) | Err(_) => break,
                Ok(read) => read,
            };
            collected.extend_from_slice(&buffer[..read]);
            if !notified && String::from_utf8_lossy(&collected).contains(&prompt) {
                notified = true;
                let _ = prompt_seen_tx.send(());
            }
        }
        String::from_utf8_lossy(&collected).into_owned()
    });

    prompt_seen_rx
        .recv_timeout(Duration::from_secs(30))
        .expect("дождаться приглашения в stdout");
    hook();
    stdin
        .write_all(stdin_data.as_bytes())
        .expect("ответить на приглашение");
    drop(stdin);

    let status = child.wait().expect("дождаться video_dupes");
    let output = stdout_thread.join().expect("поток stdout");
    let error = stderr_thread.join().expect("поток stderr");
    HookedRun {
        stdout: output,
        stderr: error,
        success: status.success(),
    }
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn assert_ok(output: &Output) {
    assert!(
        output.status.success(),
        "код выхода: {:?}\n--- stdout ---\n{}\n--- stderr ---\n{}",
        output.status.code(),
        stdout(output),
        stderr(output)
    );
}

fn pattern(len: usize, seed: u8) -> Vec<u8> {
    let mut data = vec![0_u8; len];
    for (index, byte) in data.iter_mut().enumerate() {
        *byte = seed.wrapping_add(((index % 251) as u8).wrapping_mul(31));
    }
    data
}

fn set_mtime(path: &Path, unix_seconds: u64) {
    let file = OpenOptions::new()
        .write(true)
        .open(path)
        .expect("открыть файл для установки времени изменения");
    let time = UNIX_EPOCH + Duration::from_secs(unix_seconds);
    file.set_times(FileTimes::new().set_modified(time))
        .expect("установить время изменения");
}

fn local_timestamp(unix_seconds: u64) -> String {
    let time = UNIX_EPOCH + Duration::from_secs(unix_seconds);
    let local: DateTime<Local> = time.into();
    local.format("%Y-%m-%d %H:%M:%S").to_string()
}

#[cfg(windows)]
fn create_file_symlink(target: &Path, link: &Path) -> io::Result<()> {
    std::os::windows::fs::symlink_file(target, link)
}

#[cfg(unix)]
fn create_file_symlink(target: &Path, link: &Path) -> io::Result<()> {
    std::os::unix::fs::symlink(target, link)
}

#[test]
fn three_stage_filtering_labels_and_extension_rules() {
    let temp = TempDir::new("three_stage");
    let data = pattern(2 * MIB, 11);
    let original = temp.write("original.mp4", &data);
    let copy = temp.write("sub/original (1).mp4", &data);
    let copy_dash = temp.write("sub/original - Copy.MP4", &data);
    set_mtime(&original, 1_700_000_000);
    set_mtime(&copy, 1_700_000_100);
    set_mtime(&copy_dash, 1_700_000_200);

    // Совпадает размер и начало, но отличается последний байт: частичный хеш
    // должен отсеять файл до полного чтения.
    let mut almost = data.clone();
    *almost.last_mut().unwrap() ^= 0xFF;
    temp.write("other/almost.mp4", &almost);

    // Совпадают размер, первые 64 КиБ и последние 64 КиБ, но различается
    // середина: частичный хеш совпадёт, а полный — нет.
    let middle_a = pattern(300 * 1024, 37);
    let mut middle_b = middle_a.clone();
    let middle = middle_b.len() / 2;
    middle_b[middle] ^= 0xFF;
    temp.write("middle-a.mkv", &middle_a);
    temp.write("middle-b.MKV", &middle_b);

    // Эти файлы не должны попасть в сравнение или в вывод групп.
    temp.write("notes.txt", &data);
    temp.write("original.mp4.bak", &data);
    temp.write("empty.mp4", &[]);
    temp.write("sub/empty-copy.mp4", &[]);
    temp.write("tiny.mp4", &[1, 2, 3]);

    let output = run_cli(&["--min-size", "0.25", &temp.path().to_string_lossy()], "");
    assert_ok(&output);
    let out = stdout(&output);
    let err = stderr(&output);
    assert!(
        !err.contains("Предупреждение"),
        "неожиданные предупреждения:\n{err}"
    );

    assert!(out.contains("Видеофайлов найдено: 9;"), "{out}");
    assert!(out.contains("просканировано после фильтров: 6."), "{out}");
    assert!(
        out.contains("Пропущено: пустых файлов: 2; меньше минимального размера: 1."),
        "{out}"
    );
    assert!(
        out.contains(
            "Кандидатов одинакового размера: 6; вычислено частичных хешей: 6; полных хешей: 5."
        ),
        "ожидалось, что almost.mp4 отсеется частичным хешем, а middle-* — полным:\n{out}"
    );
    assert!(out.contains("Групп дубликатов найдено: 1"), "{out}");
    assert!(
        out.contains(
            "Группа 1 из 1 — 3 файла, размер каждого 2.00 МБ, всего 6.00 МБ; можно освободить 4.00 МБ."
        ),
        "{out}"
    );

    let best_lines: Vec<&str> = out
        .lines()
        .filter(|line| {
            line.contains("[ЛУЧШЕЕ ИМЯ]") && !line.contains("самый короткий информативный вариант")
        })
        .collect();
    assert_eq!(best_lines.len(), 1, "{out}");
    assert!(
        best_lines[0].contains("original.mp4") && !best_lines[0].contains("(1)"),
        "лучшим должно быть original.mp4:\n{out}"
    );

    let oldest_line = out
        .lines()
        .find(|line| line.contains("[СТАРЕЙШИЙ]") && !line.contains("—"))
        .expect("метка [СТАРЕЙШИЙ]");
    let newest_line = out
        .lines()
        .find(|line| line.contains("[НОВЕЙШИЙ]") && !line.contains("—"))
        .expect("метка [НОВЕЙШИЙ]");
    assert!(oldest_line.contains("original.mp4"), "{out}");
    assert!(newest_line.contains("original - Copy.MP4"), "{out}");

    let expected_timestamp = local_timestamp(1_700_000_000);
    assert!(
        out.contains(&format!("Изменён: {expected_timestamp}")),
        "ожидалась дата в формате YYYY-MM-DD HH:MM:SS ({expected_timestamp}):\n{out}"
    );

    for ignored in [
        "notes.txt",
        "original.mp4.bak",
        "empty.mp4",
        "tiny.mp4",
        "almost.mp4",
        "middle-a.mkv",
        "middle-b.MKV",
    ] {
        assert!(
            !out.contains(ignored),
            "{ignored} не должен выводиться как дубликат:\n{out}"
        );
    }

    assert!(
        out.contains("Файлов удалено: 0 (в корзину: 0, безвозвратно: 0)"),
        "{out}"
    );
    assert!(out.contains("Освобождено: 0.000 ГБ"), "{out}");
    assert!(original.exists() && copy.exists() && copy_dash.exists());
}

#[test]
fn default_min_size_and_extension_filter() {
    let temp = TempDir::new("filters");
    let data = pattern(MIB, 5);
    temp.write("clip.mp4", &data);
    temp.write("clip.MKV", &data);
    temp.write("other.avi", &data);
    let small = pattern(100 * 1024, 9);
    temp.write("small-a.mp4", &small);
    temp.write("small-b.mp4", &small);
    temp.write("empty.mp4", &[]);
    temp.write("notes.txt", &data);
    let root = temp.path().to_string_lossy().into_owned();

    let without_filter = run_cli(&[&root], "");
    assert_ok(&without_filter);
    let out = stdout(&without_filter);
    assert!(out.contains("Минимальный размер: 1 МБ"), "{out}");
    assert!(out.contains("Видеофайлов найдено: 6;"), "{out}");
    assert!(out.contains("просканировано после фильтров: 3."), "{out}");
    assert!(
        out.contains("Пропущено: пустых файлов: 1; меньше минимального размера: 2."),
        "{out}"
    );
    assert!(out.contains("Группа 1 из 1 — 3 файла"), "{out}");

    let only_mp4 = run_cli(&["--ext", "mp4", &root], "");
    assert_ok(&only_mp4);
    let out = stdout(&only_mp4);
    assert!(out.contains("Форматы: mp4"), "{out}");
    assert!(out.contains("Видеофайлов найдено: 4;"), "{out}");
    assert!(out.contains("просканировано после фильтров: 1."), "{out}");
    assert!(out.contains("Дубликаты не найдены."), "{out}");
    assert!(
        !out.contains("clip.MKV") && !out.contains("other.avi"),
        "{out}"
    );

    let only_mkv = run_cli(&["--ext", ".MKV", &root], "");
    assert_ok(&only_mkv);
    let out = stdout(&only_mkv);
    assert!(out.contains("Форматы: mkv"), "{out}");
    assert!(out.contains("Видеофайлов найдено: 1;"), "{out}");
    assert!(out.contains("просканировано после фильтров: 1."), "{out}");
    assert!(out.contains("Дубликаты не найдены."), "{out}");

    let invalid = run_cli(&["--ext", "mp4,exe", &root], "");
    assert!(!invalid.status.success());
    assert_eq!(invalid.status.code(), Some(2));
    let err = stderr(&invalid);
    assert!(err.contains("неподдерживаемое расширение"), "{err}");
}

#[test]
fn symlinks_are_ignored() {
    let temp = TempDir::new("symlink");
    let data = pattern(MIB, 17);
    let real = temp.write("real.mp4", &data);
    let link = temp.path().join("link-to-real.mp4");
    if let Err(error) = create_file_symlink(&real, &link) {
        // В Windows создание ссылок может требовать дополнительной привилегии.
        eprintln!("тест символьных ссылок пропущен: {error}");
        return;
    }

    let output = run_cli(&[&temp.path().to_string_lossy()], "");
    assert_ok(&output);
    let out = stdout(&output);
    assert!(out.contains("Видеофайлов найдено: 1;"), "{out}");
    assert!(out.contains("просканировано после фильтров: 1."), "{out}");
    assert!(out.contains("Дубликаты не найдены."), "{out}");
    assert!(
        !out.contains("Группа 1"),
        "ссылка не должна образовать группу:\n{out}"
    );
    assert!(real.exists() && link.symlink_metadata().is_ok());

    // Ссылка, переданная как корень сканирования, отклоняется с понятной
    // ошибкой: раскрывать её автоматически нельзя.
    let root_link = run_cli(&[&link.to_string_lossy()], "");
    assert!(!root_link.status.success());
    assert_eq!(root_link.status.code(), Some(1));
    assert!(
        stderr(&root_link).contains("является символической ссылкой"),
        "{}",
        stderr(&root_link)
    );
}

#[test]
fn batch_requires_confirmation_then_oldest_is_kept() {
    let temp = TempDir::new("batch_oldest");
    let data = pattern(MIB, 3);
    let old = temp.write("old.mp4", &data);
    let new = temp.write("new.mp4", &data);
    set_mtime(&old, 1_700_000_000);
    set_mtime(&new, 1_700_000_100);
    let root = temp.path().to_string_lossy().into_owned();

    let declined = run_cli(&["--delete-all-except-oldest", "--permanent", &root], "n\n");
    assert_ok(&declined);
    let out = stdout(&declined);
    assert!(out.contains("=== Сводка пакетного удаления ==="), "{out}");
    assert!(
        out.contains("Будет удалено видеофайлов: 1 (в каждой группе остаётся самый старый)."),
        "{out}"
    );
    assert!(
        out.contains("Способ: безвозвратное удаление (--permanent)."),
        "{out}"
    );
    assert!(out.contains("Будет освобождено: 0.000977 ГБ."), "{out}");
    assert!(
        out.contains("Операция отменена; файлы не изменены."),
        "{out}"
    );
    assert!(
        out.contains("Файлов удалено: 0 (в корзину: 0, безвозвратно: 0)"),
        "{out}"
    );
    assert!(
        old.exists() && new.exists(),
        "при отказе файлы должны остаться"
    );

    let confirmed = run_cli(&["--delete-all-except-oldest", "--permanent", &root], "y\n");
    assert_ok(&confirmed);
    let out = stdout(&confirmed);
    assert!(
        out.contains("Файлов удалено: 1 (в корзину: 0, безвозвратно: 1)"),
        "{out}"
    );
    assert!(out.contains("Освобождено: 0.000977 ГБ"), "{out}");
    assert!(old.exists(), "самый старый файл должен остаться");
    assert!(!new.exists(), "более новый дубликат должен быть удалён");
    assert!(out.contains("Удалено безвозвратно:"), "{out}");
    assert!(!out.contains("Операция отменена"), "{out}");
}

#[test]
fn second_run_resumes_saved_scan_without_rescanning() {
    let temp = TempDir::new("resume_scan");
    let data = pattern(MIB, 59);
    let old = temp.write("old.mp4", &data);
    let new = temp.write("new.mp4", &data);
    set_mtime(&old, 1_700_000_000);
    set_mtime(&new, 1_700_000_100);
    let root = temp.path().to_string_lossy().into_owned();

    let first = run_cli(&[&root], "");
    assert_ok(&first);
    assert!(
        stdout(&first).contains("Группа 1 из 1 — 2 файла"),
        "{}",
        stdout(&first)
    );

    // Файл появился уже после сканирования. Если бы второй запуск сканировал
    // заново, он увидел бы три копии и удалил бы и late.mp4 тоже.
    let late = temp.write("late.mp4", &data);
    set_mtime(&late, 1_700_000_200);

    let second = run_cli(&["--delete-all-except-oldest", "--permanent", &root], "y\n");
    assert_ok(&second);
    let out = stdout(&second);
    assert!(
        out.contains("Загружен сохранённый результат прошлого сканирования"),
        "{out}"
    );
    assert!(out.contains("Групп дубликатов найдено: 1"), "{out}");
    assert!(
        out.contains("Файлов удалено: 1 (в корзину: 0, безвозвратно: 1)"),
        "{out}"
    );
    assert!(
        old.exists(),
        "сохранённый самый старый файл должен остаться"
    );
    assert!(!new.exists(), "новая копия из сохранённой группы удалена");
    assert!(
        late.exists(),
        "файл, появившийся после сканирования, не должен участвовать без --rescan"
    );
}

#[test]
fn batch_newest_dry_run_simulates_trash_without_touching_files() {
    let temp = TempDir::new("batch_newest_dry");
    let data = pattern(MIB, 13);
    let new = temp.write("a-new.mp4", &data);
    let old = temp.write("z-old.mp4", &data);
    set_mtime(&new, 1_700_000_200);
    set_mtime(&old, 1_700_000_000);
    let root = temp.path().to_string_lossy().into_owned();

    let output = run_cli(&["--delete-all-except-newest", "--dry-run", &root], "y\n");
    assert_ok(&output);
    let out = stdout(&output);
    assert!(out.contains("Режим: пакетное удаление: оставить самый новый; способ: системная корзина; симуляция (--dry-run)"), "{out}");
    assert!(
        out.contains("Будет удалено видеофайлов: 1 (в каждой группе остаётся самый новый)."),
        "{out}"
    );
    assert!(
        out.contains("Способ: перемещение в системную корзину."),
        "{out}"
    );
    assert!(
        out.contains("Будет освобождено сейчас: 0.000 ГБ; после очистки корзины: 0.000977 ГБ."),
        "{out}"
    );
    assert!(
        out.contains("Режим: симуляция (--dry-run) — файлы изменены не будут."),
        "{out}"
    );

    let simulated_line = out
        .lines()
        .find(|line| line.starts_with("[симуляция]"))
        .expect("строка симуляции удаления");
    assert!(
        simulated_line.contains("было бы перемещено в корзину"),
        "{out}"
    );
    assert!(
        simulated_line.contains("z-old.mp4"),
        "удаляться должен самый старый файл:\n{out}"
    );
    assert!(
        out.contains("Файлов удалено: 0 (в корзину: 0, безвозвратно: 0)"),
        "{out}"
    );
    assert!(out.contains("Освобождено: 0.000 ГБ"), "{out}");
    assert!(
        out.contains("Симуляция (--dry-run): было бы удалено файлов: 1; в корзину: 0.000977 ГБ; освободилось бы: 0.000 ГБ"),
        "{out}"
    );
    assert!(
        new.exists() && old.exists(),
        "dry-run не должен менять файлы"
    );
}

#[test]
fn interactive_refuses_deleting_whole_group_then_honours_numbers() {
    let temp = TempDir::new("interactive_numbers");
    let data = pattern(80 * 1024, 21);
    let one = temp.write("one.mp4", &data);
    let three = temp.write("three.mp4", &data);
    let two = temp.write("two.mp4", &data);
    let root = temp.path().to_string_lossy().into_owned();

    // Сначала попытка удалить все три файла (должна быть отклонена), затем — файлы [2] и [3].
    let output = run_cli(
        &["--interactive", "--permanent", "--min-size", "0", &root],
        "1 2 3\n2 3\n",
    );
    assert_ok(&output);
    let out = stdout(&output);
    assert!(out.contains("Группа 1 из 1 — 3 файла"), "{out}");
    assert!(
        out.contains("Нельзя удалить все копии группы: хотя бы один файл должен остаться."),
        "{out}"
    );
    assert_eq!(out.matches("Удалено безвозвратно:").count(), 2, "{out}");
    assert!(
        out.contains("Файлов удалено: 2 (в корзину: 0, безвозвратно: 2)"),
        "{out}"
    );
    assert!(one.exists(), "файл [1] должен остаться");
    assert!(!three.exists(), "файл [2] (three.mp4) должен быть удалён");
    assert!(!two.exists(), "файл [3] (two.mp4) должен быть удалён");
}

#[test]
fn interactive_old_keeps_oldest_by_mtime_even_if_its_name_is_worse() {
    let temp = TempDir::new("interactive_old");
    let data = pattern(90 * 1024, 23);
    let new = temp.write("alpha-new.mp4", &data);
    let middle = temp.write("middle.mp4", &data);
    let old = temp.write("zeta-old.mp4", &data);
    set_mtime(&new, 1_700_000_200);
    set_mtime(&middle, 1_700_000_100);
    set_mtime(&old, 1_700_000_000);
    let root = temp.path().to_string_lossy().into_owned();

    let output = run_cli(
        &["--interactive", "--permanent", "--min-size", "0", &root],
        "old\n",
    );
    assert_ok(&output);
    let out = stdout(&output);
    assert!(
        out.contains("Оставляем [3]"),
        "самый старый файл имеет номер [3]:\n{out}"
    );
    assert!(out.contains("zeta-old.mp4"), "{out}");
    assert_eq!(out.matches("Удалено безвозвратно:").count(), 2, "{out}");
    assert!(
        out.contains("Файлов удалено: 2 (в корзину: 0, безвозвратно: 2)"),
        "{out}"
    );
    assert!(old.exists(), "old должен сохранить zeta-old.mp4");
    assert!(
        !new.exists() && !middle.exists(),
        "остальные копии должны быть удалены"
    );
}

#[test]
fn interactive_skip_enter_and_quit_do_not_delete() {
    let temp = TempDir::new("interactive_skip");
    let group_a = pattern(90 * 1024, 31);
    let group_b = pattern(50 * 1024, 32);
    let a1 = temp.write("a1.mp4", &group_a);
    let a2 = temp.write("a2.mp4", &group_a);
    let a3 = temp.write("a3.mp4", &group_a);
    let b1 = temp.write("b1.mkv", &group_b);
    let b2 = temp.write("b2.mkv", &group_b);
    let root = temp.path().to_string_lossy().into_owned();
    let args = ["--interactive", "--permanent", "--min-size", "0", &root];

    let skipped_quit = run_cli(&args, "skip\nquit\n");
    assert_ok(&skipped_quit);
    let out = stdout(&skipped_quit);
    assert!(out.contains("Группа 1 из 2 — 3 файла"), "{out}");
    assert!(out.contains("Группа пропущена."), "{out}");
    assert!(out.contains("Группа 2 из 2 — 2 файла"), "{out}");
    assert!(out.contains("Завершение по команде quit."), "{out}");
    assert!(
        out.contains("Файлов удалено: 0 (в корзину: 0, безвозвратно: 0)"),
        "{out}"
    );

    // Enter пропускает первую группу, затем EOF на второй завершает работу.
    let enter_eof = run_cli(&args, "\n");
    assert_ok(&enter_eof);
    let out = stdout(&enter_eof);
    assert!(out.contains("Группа 1 из 2 — 3 файла"), "{out}");
    assert!(out.contains("Группа пропущена."), "{out}");
    assert!(out.contains("Группа 2 из 2 — 2 файла"), "{out}");
    assert!(
        out.contains("Ввод завершён — выходим из интерактивного режима."),
        "{out}"
    );
    assert!(
        out.contains("Файлов удалено: 0 (в корзину: 0, безвозвратно: 0)"),
        "{out}"
    );

    for file in [&a1, &a2, &a3, &b1, &b2] {
        assert!(
            file.exists(),
            "файл {} не должен быть удалён",
            file.display()
        );
    }
}

#[test]
fn partial_hash_covers_start_and_end_while_full_hash_covers_everything() {
    let temp = TempDir::new("hashes");
    let base = pattern(300 * 1024, 41);

    let a = temp.write("a.mp4", &base);
    let mut different_middle = base.clone();
    let middle = different_middle.len() / 2;
    different_middle[middle] ^= 0x55;
    let b = temp.write("b.mp4", &different_middle);
    let mut different_tail = base.clone();
    *different_tail.last_mut().unwrap() ^= 0x55;
    let c = temp.write("c.mp4", &different_tail);

    let size = base.len() as u64;
    let partial_a = hash_partial(&a, size).unwrap();
    let partial_b = hash_partial(&b, size).unwrap();
    let partial_c = hash_partial(&c, size).unwrap();
    assert_eq!(
        partial_a, partial_b,
        "различие в середине не видно частичному хешу"
    );
    assert_ne!(
        partial_a, partial_c,
        "различие в последнем байте должно менять частичный хеш"
    );

    let full_a = hash_full(&a, size).unwrap();
    let full_b = hash_full(&b, size).unwrap();
    let full_c = hash_full(&c, size).unwrap();
    assert_ne!(
        full_a, full_b,
        "полный хеш обязан увидеть различие в середине"
    );
    assert_ne!(full_a, full_c);

    // Для файла короче 64 КиБ частичный хеш покрывает весь файл.
    let tiny = pattern(30 * 1024, 43);
    let tiny_path = temp.write("tiny.mp4", &tiny);
    let tiny_size = tiny.len() as u64;
    assert_eq!(
        hash_partial(&tiny_path, tiny_size).unwrap(),
        hash_full(&tiny_path, tiny_size).unwrap()
    );
}

#[test]
fn removal_rechecks_file_snapshot_and_dry_run_does_not_touch_files() {
    let temp = TempDir::new("removal_safety");
    let data = pattern(64 * 1024, 47);
    let path = temp.write("clip.mp4", &data);
    let scanned = scan_directory(temp.path(), None, 0).expect("сканирование");
    assert_eq!(scanned.files.len(), 1);
    let file = scanned.files[0].clone();

    // Симуляция не должна ни удалять файл, ни обращаться к корзине.
    let simulated = remove_scanned_file(&file, RemovalMode::Trash, true).expect("симуляция");
    assert_eq!(
        simulated,
        RemovalOutcome::Simulated {
            bytes: data.len() as u64,
            permanent: false
        }
    );
    assert!(path.exists());

    // Меняем время изменения после сканирования: удаление обязано отказаться.
    set_mtime(&path, 1_700_000_500);
    let stale_mtime = remove_scanned_file(&file, RemovalMode::Permanent, false)
        .expect_err("изменённый файл нельзя удалять по старому снимку");
    assert!(
        stale_mtime.contains("файл изменился после сканирования"),
        "{stale_mtime}"
    );
    assert!(
        path.exists(),
        "файл с изменённым временем не должен быть удалён"
    );

    // То же самое должно действовать и для dry-run: он тоже перепроверяет снимок.
    let stale_dry_run = remove_scanned_file(&file, RemovalMode::Trash, true)
        .expect_err("dry-run тоже должен заметить изменение файла");
    assert!(
        stale_dry_run.contains("файл изменился после сканирования"),
        "{stale_dry_run}"
    );

    // Новый снимок, затем меняем размер — снова отказ.
    let rescanned = scan_directory(temp.path(), None, 0).expect("повторное сканирование");
    let fresh = rescanned.files[0].clone();
    let mut grown = data.clone();
    grown.extend_from_slice(b"extra");
    fs::write(&path, grown).expect("изменить размер файла");
    let stale_size = remove_scanned_file(&fresh, RemovalMode::Permanent, false)
        .expect_err("файл с другим размером нельзя удалять по старому снимку");
    assert!(
        stale_size.contains("файл изменился после сканирования"),
        "{stale_size}"
    );
    assert!(path.exists());
}

#[test]
fn scan_skips_windows_service_directories() {
    let temp = TempDir::new("scan_service_dirs");
    let data = pattern(80 * 1024, 49);
    let visible = temp.write("keep.mp4", &data);
    let similarly_named = temp.write("$RECYCLE.BIN_backup\\also-visible.mp4", &data);

    temp.write(
        "$Recycle.Bin\\S-1-5-21-1234567890-1001\\$RABC12\\original\\trashed.mp4",
        &data,
    );
    temp.write("system volume information\\nested\\restore.mp4", &data);
    temp.write("sub\\$RECYCLE.BIN\\deeply-nested.mp4", &data);

    let scanned = scan_directory(temp.path(), None, 0).expect("сканирование");
    let mut paths: Vec<PathBuf> = scanned.files.iter().map(|file| file.path.clone()).collect();
    paths.sort();
    let mut expected = vec![visible, similarly_named];
    expected.sort();

    assert_eq!(paths, expected);
    assert_eq!(scanned.stats.skipped_system_dirs, 3);
    assert_eq!(scanned.stats.walk_errors, 0);
}

#[test]
fn batch_skips_group_when_keeper_changes_during_confirmation() {
    let temp = TempDir::new("batch_stale_keeper");
    let data = pattern(MIB, 51);
    let keeper = temp.write("old-keeper.mp4", &data);
    let duplicate = temp.write("new-duplicate.mp4", &data);
    set_mtime(&keeper, 1_700_000_000);
    set_mtime(&duplicate, 1_700_000_100);
    let root = temp.path().to_string_lossy().into_owned();
    let args = ["--delete-all-except-oldest", "--permanent", &root];

    // Пока пользователь читает сводку, самый старый файл (keeper) меняется.
    // После подтверждения приложение обязано перепроверить keeper и не удалять
    // единственную оставшуюся целую копию.
    let keeper_for_hook = keeper.clone();
    let run = run_cli_with_hook(
        &args,
        "Подтвердите удаление [y/N]: ",
        "y\n",
        move || set_mtime(&keeper_for_hook, 1_700_000_500),
    );

    assert!(
        run.success,
        "stdout:\n{}\nstderr:\n{}",
        run.stdout, run.stderr
    );
    assert!(
        run.stdout
            .contains("Групп пропущено из-за изменений сохраняемых файлов: 1"),
        "{}",
        run.stdout
    );
    assert!(
        run.stdout
            .contains("Файлов удалено: 0 (в корзину: 0, безвозвратно: 0)"),
        "{}",
        run.stdout
    );
    assert!(
        run.stderr
            .contains("Предупреждение: группа пропущена, удаление отменено"),
        "{}",
        run.stderr
    );
    assert!(keeper.exists(), "изменённый keeper не должен удаляться");
    assert!(
        duplicate.exists(),
        "нельзя удалять дубликат, пока сохраняемая копия не подтверждена"
    );
}

#[test]
fn interactive_skips_group_when_surviving_file_changes_before_choice() {
    let temp = TempDir::new("interactive_stale_survivor");
    let data = pattern(80 * 1024, 53);
    let survivor = temp.write("a-survivor.mp4", &data);
    let chosen_for_deletion = temp.write("b-delete.mp4", &data);
    let root = temp.path().to_string_lossy().into_owned();
    let args = ["--interactive", "--permanent", "--min-size", "0", &root];

    // Пользователь собирается удалить [2], оставляя [1]. Пока он думает,
    // файл [1] меняется. Удалять [2] уже нельзя: целой копии не останется.
    let survivor_for_hook = survivor.clone();
    let run = run_cli_with_hook(
        &args,
        "Действие (номера | old | new | skip | quit): ",
        "2\n",
        move || set_mtime(&survivor_for_hook, 1_700_000_500),
    );

    assert!(
        run.success,
        "stdout:\n{}\nstderr:\n{}",
        run.stdout, run.stderr
    );
    assert!(
        run.stdout
            .contains("Групп пропущено из-за изменений сохраняемых файлов: 1"),
        "{}",
        run.stdout
    );
    assert!(
        !run.stdout.contains("Удалено безвозвратно:"),
        "{}",
        run.stdout
    );
    assert!(
        run.stderr
            .contains("Предупреждение: группа пропущена, удаление отменено"),
        "{}",
        run.stderr
    );
    assert!(survivor.exists());
    assert!(
        chosen_for_deletion.exists(),
        "файл [2] нельзя удалять, если остающийся файл [1] изменился"
    );
}

#[test]
fn exclude_flag_skips_whole_directory_during_walk() {
    let temp = TempDir::new("exclude_walk");
    let data = pattern(MIB, 67);
    temp.write("kept/a.mp4", &data);
    temp.write("kept/b.mp4", &data);
    let excluded = temp.write("excluded/hidden.mp4", &data);
    let root = temp.path().to_string_lossy().into_owned();
    let excluded_dir = temp.path().join("excluded");
    let excluded_arg = excluded_dir.to_string_lossy().into_owned();
    let output = run_cli(&["--exclude", excluded_arg.as_str(), &root], "");
    assert_ok(&output);
    let out = stdout(&output);
    assert!(out.contains("Группа 1 из 1 — 2 файла"), "{out}");
    assert!(out.contains("a.mp4"), "{out}");
    assert!(out.contains("b.mp4"), "{out}");
    assert!(!out.contains("hidden.mp4"), "{out}");
    assert!(excluded.exists());
}

#[test]
fn cache_key_depends_on_exclusions_and_search_mode() {
    use video_dupes::config::SearchMode;
    use video_dupes::session::state_path_for;

    let root = Path::new(r"D:\video_dupes_cache_key_test");
    let plain = state_path_for(root, MIB as u64, &[], &[], SearchMode::Exact.as_cache_key());
    let excluded = state_path_for(
        root,
        MIB as u64,
        &[],
        &[PathBuf::from(r"D:\video_dupes_cache_key_test\skip")],
        SearchMode::Exact.as_cache_key(),
    );
    let similar = state_path_for(
        root,
        MIB as u64,
        &[],
        &[],
        SearchMode::Similar.as_cache_key(),
    );
    assert!(plain.is_some());
    assert_ne!(plain, excluded);
    assert_ne!(plain, similar);
}
