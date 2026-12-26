//! `conductor statusline`: one short line for Claude Code's status line (#4012).
//!
//! The command runs often and in every open session, so it answers from a 10-second cache, opens
//! the database read-only, and prints nothing on any error. The cache holds the counts, not the
//! line: sessions with another width or colour setting share it.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anstyle::{Ansi256Color, AnsiColor, Style};
use anyhow::Result;
use chrono::Utc;
use conductor_core::config::{cache_dir, db_path, load_config};
use conductor_core::db::open_current_database_read_only;
use conductor_core::idle::{local_time, IdleReason};
use conductor_core::statusline::{read_counts, IdleWord, StatuslineCounts};
use serde::{Deserialize, Serialize};

use crate::color::{Painter, ATTENTION};

/// How long the cached counts are used.
const CACHE_MS: i64 = 10_000;
/// The cache's file name in [`cache_dir`].
const CACHE_FILE: &str = "statusline.json";
/// How long to wait for a database lock before printing nothing.
const BUSY_TIMEOUT: Duration = Duration::from_millis(100);

/// Between two parts of the line.
const SEPARATOR: &str = "  │  ";

/// Orange: something to decide.
const DECIDE: Style = Ansi256Color(208).on_default();
/// Blue: a question to answer.
const ANSWER: Style = AnsiColor::Blue.on_default();

/// Entry point from `main`: print the line and exit 0. On any error or panic it prints nothing.
pub fn run_and_exit(no_color: bool, max_width: Option<usize>) -> ! {
    std::panic::set_hook(Box::new(|_| {}));
    let line = std::panic::catch_unwind(|| status_line(no_color, max_width));
    if let Ok(Ok(line)) = line {
        // Not `println!`, which panics when the reader has closed the pipe.
        let mut out = std::io::stdout().lock();
        let _ = out.write_all(format!("{line}\n").as_bytes());
        let _ = out.flush();
    }
    std::process::exit(0)
}

fn status_line(no_color: bool, max_width: Option<usize>) -> Result<String> {
    let db = db_path();
    let counts = cached_counts(&cache_dir(), &db, Utc::now().timestamp_millis(), || {
        let conn = open_current_database_read_only(&db, BUSY_TIMEOUT)?;
        Ok(read_counts(&conn, &load_config()?)?)
    })?;
    // Not `Painter::stdout`: a status line command always writes to a pipe.
    let no_color = no_color || std::env::var_os("NO_COLOR").is_some_and(|v| !v.is_empty());
    let columns = std::env::var("COLUMNS").ok();
    let max_width = max_width.or_else(|| columns_width(columns.as_deref()));
    Ok(render(&counts, Painter::new(!no_color), max_width))
}

/// The width `COLUMNS` gives: none when it is unset, unreadable or zero.
fn columns_width(columns: Option<&str>) -> Option<usize> {
    columns?.trim().parse().ok().filter(|n| *n > 0)
}

/// The line for `counts`, without a newline; empty when there is nothing to show. A line longer
/// than `max_width` columns loses the queue (or the idle reason in its place), then the running
/// runs, never the requests.
fn render(counts: &StatuslineCounts, painter: Painter, max_width: Option<usize>) -> String {
    let plain = Painter::new(false);
    let fits = |parts: usize| {
        max_width.is_none_or(|max| line(counts, plain, parts).chars().count() <= max)
    };
    let parts = [3, 2].into_iter().find(|n| fits(*n)).unwrap_or(1);
    line(counts, painter, parts)
}

/// The first `parts` of requests, running runs and queue, without the ones that are zero. When
/// conductor is idle, why takes the queue's place (#4044).
fn line(counts: &StatuslineCounts, painter: Painter, parts: usize) -> String {
    [
        requests_part(counts, painter),
        running_part(counts),
        idle_part(counts, painter).or_else(|| queue_part(counts)),
    ]
    .into_iter()
    .take(parts)
    .flatten()
    .collect::<Vec<_>>()
    .join(SEPARATOR)
}

fn requests_part(counts: &StatuslineCounts, painter: Painter) -> Option<String> {
    let groups: Vec<String> = [
        (counts.decide, "decide", DECIDE),
        (counts.answer, "answer", ANSWER),
        (counts.fix, "fix", ATTENTION),
    ]
    .into_iter()
    .filter(|(n, _, _)| *n > 0)
    .map(|(n, word, style)| format!("{} {n} {word}", painter.paint("●", style)))
    .collect();
    (!groups.is_empty()).then(|| groups.join(" "))
}

fn running_part(counts: &StatuslineCounts) -> Option<String> {
    (counts.running > 0).then(|| format!("▶ {} running", counts.running))
}

fn idle_part(counts: &StatuslineCounts, painter: Painter) -> Option<String> {
    let IdleWord { reason, resets_at } = counts.idle.as_ref()?;
    let why = match reason {
        IdleReason::NeedsYou => return Some(painter.paint("idle · needs you", ATTENTION)),
        IdleReason::QueueDone => "queue done".to_string(),
        IdleReason::UsageLimit => match resets_at {
            Some(at) => format!("usage until {}", local_time(at)),
            None => "usage limit".to_string(),
        },
        IdleReason::RunnerStopped => "queue stopped".to_string(),
        IdleReason::NothingToDo => "nothing to do".to_string(),
    };
    Some(format!("idle · {why}"))
}

fn queue_part(counts: &StatuslineCounts) -> Option<String> {
    let queue = counts.queue.as_ref()?;
    let mut text = format!("queue {} · {}", queue.items, queue.runner.as_str());
    if queue.parked > 0 {
        text.push_str(&format!(" · parked {}", queue.parked));
    }
    Some(text)
}

/// The cache file.
#[derive(Serialize, Deserialize)]
struct Cached {
    /// When the counts were read, in Unix milliseconds.
    read_at_ms: i64,
    /// The database they were read from: `CONDUCTOR_DB_PATH` can name another one.
    db_path: PathBuf,
    counts: StatuslineCounts,
}

/// The counts of the database `db`: the ones cached in `dir` while they are fresh at `now_ms`,
/// else what `read` gives, which is then cached. An error isn't cached, and a cache that can't
/// be written is ignored.
fn cached_counts(
    dir: &Path,
    db: &Path,
    now_ms: i64,
    read: impl FnOnce() -> Result<StatuslineCounts>,
) -> Result<StatuslineCounts> {
    if let Some(counts) = read_cache(dir, db, now_ms) {
        return Ok(counts);
    }
    let cached = Cached {
        read_at_ms: now_ms,
        db_path: db.to_path_buf(),
        counts: read()?,
    };
    let _ = write_cache(dir, &cached);
    Ok(cached.counts)
}

/// The cached counts, unless they are missing, unreadable, of another database, too old or from
/// the future (the clock was set back).
fn read_cache(dir: &Path, db: &Path, now_ms: i64) -> Option<StatuslineCounts> {
    let text = std::fs::read(dir.join(CACHE_FILE)).ok()?;
    let cached: Cached = serde_json::from_slice(&text).ok()?;
    let age = now_ms.checked_sub(cached.read_at_ms)?;
    (cached.db_path == db && (0..CACHE_MS).contains(&age)).then_some(cached.counts)
}

/// Replace the cache file in one step, so another session never reads half of it.
fn write_cache(dir: &Path, cached: &Cached) -> Result<()> {
    std::fs::create_dir_all(dir)?;
    let mut file = tempfile::NamedTempFile::new_in(dir)?;
    file.write_all(&serde_json::to_vec(cached)?)?;
    file.persist(dir.join(CACHE_FILE))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use conductor_core::statusline::{QueueCounts, RunnerWord};

    const FULL: &str =
        "● 2 decide ● 1 answer ● 1 fix  │  ▶ 2 running  │  queue 4 · running · parked 1";

    fn queue(items: usize, parked: usize, runner: RunnerWord) -> Option<QueueCounts> {
        Some(QueueCounts {
            items,
            parked,
            runner,
        })
    }

    fn full() -> StatuslineCounts {
        StatuslineCounts {
            decide: 2,
            answer: 1,
            fix: 1,
            running: 2,
            queue: queue(4, 1, RunnerWord::Running),
            idle: None,
        }
    }

    fn idle(reason: IdleReason, resets_at: Option<&str>) -> Option<IdleWord> {
        Some(IdleWord {
            reason,
            resets_at: resets_at.map(str::to_string),
        })
    }

    #[test]
    fn the_idle_reason_takes_the_queues_place() {
        let at = "2026-01-01T19:20:00Z";
        let usage = format!("idle · usage until {}", local_time(at));
        for (word, want) in [
            (idle(IdleReason::NeedsYou, None), "idle · needs you"),
            (idle(IdleReason::UsageLimit, Some(at)), usage.as_str()),
            (idle(IdleReason::QueueDone, None), "idle · queue done"),
            (
                idle(IdleReason::RunnerStopped, None),
                "idle · queue stopped",
            ),
            (idle(IdleReason::NothingToDo, None), "idle · nothing to do"),
        ] {
            let counts = StatuslineCounts {
                idle: word,
                ..full()
            };
            let got = plain(&counts, None);
            assert_eq!(
                got,
                format!("● 2 decide ● 1 answer ● 1 fix  │  ▶ 2 running  │  {want}")
            );
        }
    }

    #[test]
    fn idle_needs_you_is_painted_red() {
        let counts = StatuslineCounts {
            idle: idle(IdleReason::NeedsYou, None),
            ..StatuslineCounts::default()
        };
        let painted = render(&counts, Painter::new(true), None);
        let red = format!("{ATTENTION}idle · needs you{ATTENTION:#}");
        assert_eq!(painted, red);
        let counts = StatuslineCounts {
            idle: idle(IdleReason::QueueDone, None),
            ..StatuslineCounts::default()
        };
        assert!(!render(&counts, Painter::new(true), None).contains('\x1b'));
    }

    #[test]
    fn a_cache_without_idle_still_reads() {
        let db = Path::new("/a/conductor.db");
        let dir = tempfile::tempdir().unwrap();
        let old = serde_json::json!({
            "read_at_ms": READ_AT,
            "db_path": db,
            "counts": {"decide": 2, "answer": 1, "fix": 1, "running": 2,
                       "queue": {"items": 4, "parked": 1, "runner": "running"}},
        });
        std::fs::write(dir.path().join(CACHE_FILE), old.to_string()).unwrap();
        assert_eq!(read_cache(dir.path(), db, READ_AT), Some(full()));
    }

    fn plain(counts: &StatuslineCounts, max_width: Option<usize>) -> String {
        render(counts, Painter::new(false), max_width)
    }

    #[test]
    fn each_part_shows_alone_and_all_together() {
        let none = StatuslineCounts::default;
        for (counts, want) in [
            (none(), ""),
            (
                StatuslineCounts {
                    decide: 2,
                    ..none()
                },
                "● 2 decide",
            ),
            (
                StatuslineCounts {
                    answer: 1,
                    ..none()
                },
                "● 1 answer",
            ),
            (StatuslineCounts { fix: 3, ..none() }, "● 3 fix"),
            (
                StatuslineCounts {
                    running: 2,
                    ..none()
                },
                "▶ 2 running",
            ),
            (
                StatuslineCounts {
                    queue: queue(4, 0, RunnerWord::Running),
                    ..none()
                },
                "queue 4 · running",
            ),
            (
                StatuslineCounts {
                    queue: queue(4, 0, RunnerWord::Stopped),
                    ..none()
                },
                "queue 4 · stopped",
            ),
            (
                StatuslineCounts {
                    queue: queue(4, 0, RunnerWord::Paused),
                    ..none()
                },
                "queue 4 · paused",
            ),
            (
                StatuslineCounts {
                    queue: queue(4, 2, RunnerWord::Held),
                    ..none()
                },
                "queue 4 · held · parked 2",
            ),
            (full(), FULL),
        ] {
            assert_eq!(plain(&counts, None), want);
        }
    }

    #[test]
    fn only_the_dots_are_painted() {
        let painted = render(&full(), Painter::new(true), None);
        assert_eq!(anstream::adapter::strip_str(&painted).to_string(), FULL);
        for style in [DECIDE, ANSWER, ATTENTION] {
            let dot = format!("{style}●{style:#}");
            assert_eq!(painted.matches(&dot).count(), 1, "{painted:?}");
        }
        // One code before and one after each dot, and no others.
        assert_eq!(painted.matches('\x1b').count(), 6, "{painted:?}");
        assert!(!plain(&full(), None).contains('\x1b'));
    }

    #[test]
    fn a_narrow_line_drops_the_queue_then_the_running_runs() {
        let requests = "● 2 decide ● 1 answer ● 1 fix";
        let with_running = format!("{requests}  │  ▶ 2 running");
        let width = |s: &str| s.chars().count();
        for (max, want) in [
            (width(FULL), FULL),
            (width(FULL) - 1, with_running.as_str()),
            (width(&with_running), with_running.as_str()),
            (width(&with_running) - 1, requests),
            (1, requests),
        ] {
            assert_eq!(plain(&full(), Some(max)), want, "max {max}");
            // The colour codes don't count.
            let painted = render(&full(), Painter::new(true), Some(max));
            assert_eq!(
                anstream::adapter::strip_str(&painted).to_string(),
                want,
                "max {max}"
            );
        }
    }

    #[test]
    fn columns_is_a_limit_only_when_it_is_a_positive_number() {
        assert_eq!(columns_width(Some("80")), Some(80));
        for none in [None, Some(""), Some("0"), Some("-3"), Some("wide")] {
            assert_eq!(columns_width(none), None, "{none:?}");
        }
    }

    const READ_AT: i64 = 1_800_000_000_000;

    fn no_read() -> Result<StatuslineCounts> {
        panic!("the cache should have answered")
    }

    /// A cache folder that holds [`full`], read from `db` at [`READ_AT`].
    fn cached(db: &Path) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        cached_counts(dir.path(), db, READ_AT, || Ok(full())).unwrap();
        dir
    }

    #[test]
    fn the_cache_answers_for_ten_seconds() {
        let db = Path::new("/a/conductor.db");
        let dir = cached(db);
        for now in [READ_AT, READ_AT + 9_999] {
            assert_eq!(cached_counts(dir.path(), db, now, no_read).unwrap(), full());
        }
        assert_eq!(read_cache(dir.path(), db, READ_AT + 10_000), None);
        assert_eq!(read_cache(dir.path(), db, READ_AT - 1), None, "future");

        // An expired cache is read again and replaced.
        let now = READ_AT + 10_000;
        let fresh = cached_counts(dir.path(), db, now, || Ok(StatuslineCounts::default()));
        assert_eq!(fresh.unwrap(), StatuslineCounts::default());
        assert_eq!(
            read_cache(dir.path(), db, now),
            Some(StatuslineCounts::default())
        );
    }

    #[test]
    fn another_database_or_a_broken_file_is_a_miss() {
        let db = Path::new("/a/conductor.db");
        let dir = cached(db);
        let other = Path::new("/b/conductor.db");
        assert_eq!(read_cache(dir.path(), other, READ_AT), None);
        std::fs::write(dir.path().join(CACHE_FILE), "{\"read_at_ms\":").unwrap();
        assert_eq!(read_cache(dir.path(), db, READ_AT), None);
    }

    #[test]
    fn an_error_is_not_cached_and_an_unwritable_cache_is_ignored() {
        let db = Path::new("/a/conductor.db");
        let dir = tempfile::tempdir().unwrap();
        let cache = dir.path().join("cache");
        assert!(cached_counts(&cache, db, READ_AT, || anyhow::bail!("locked")).is_err());
        assert!(!cache.exists());

        // A file where the folder should be.
        std::fs::write(&cache, "").unwrap();
        let got = cached_counts(&cache, db, READ_AT, || Ok(full())).unwrap();
        assert_eq!(got, full());
    }
}
