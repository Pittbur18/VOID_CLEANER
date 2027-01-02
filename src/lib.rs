//! `video_dupes` — автономный поиск, сравнение и безопасное удаление
//! дубликатов видео, фото и музыки.

pub mod app;
pub mod audit_log;
pub mod batch_rename;
pub mod broken_files;
pub mod cli;
pub mod config;
pub mod disk_health;
pub mod duplicates;
pub(crate) mod fx;
pub mod gui;
pub mod hash;
pub mod media;
pub mod music;
pub mod organizer_targets;
pub mod photo;
pub mod progress;
pub mod removal;
pub mod scan;
pub mod session;
pub mod similar;
pub mod smart_organizer;
pub mod sound;
pub mod space;
pub mod system;
pub mod tails;
pub mod updater;

#[cfg(windows)]
mod winmedia;
