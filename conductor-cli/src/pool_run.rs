//! `conductor queue pool run` (#4153): wait for a place in a pool, run a command, give the place
//! back. What the place is and who has it is
//! [`conductor_core::queue::pool_run`]'s; this is the process around it.
//!
//! - **Output.** The command inherits stdout and stderr. Conductor's own lines go to stderr, and
//!   only when the command has to wait, loses its place or can't start.
//! - **stdin** is passed on, unless it is a terminal: the command runs in a process group of its
//!   own, and one in the background that reads the terminal is stopped for good.
//! - **Signals.** SIGINT, SIGTERM and SIGHUP go to the command's process group, which gets
//!   [`KILL_GRACE`] to end before SIGKILL. While the command still waits, they end the wait.
//! - **Exit codes.** The command's own, 128 + the signal when one ended it, 126 and 127 as a shell
//!   has them for a command that can't start, and [`GAVE_UP`] for `--max-wait`.

use std::io::{ErrorKind, IsTerminal, Write};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicI32, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use rusqlite::Connection;

use conductor_core::config::Config;
use conductor_core::queue::pool_run::{
    check_pool_name, parse_max_wait, Caller, Kept, PoolLine, Turn, HOLDER_ENV, KILL_GRACE,
    PLACE_LEASE, POLL_EVERY, RENEW_EVERY,
};

/// The exit code when `--max-wait` ran out (`EX_TEMPFAIL`).
const GAVE_UP: i32 = 75;
/// The exit codes a shell has for a command that isn't there, and one it can't execute.
const NOT_FOUND: i32 = 127;
const NOT_EXECUTABLE: i32 = 126;

/// How often the loops look at the child, the clock and the signal.
const TICK: Duration = Duration::from_millis(100);

/// The first signal that asked this process to end, 0 for none.
static SIGNAL: AtomicI32 = AtomicI32::new(0);

extern "C" fn on_signal(signal: libc::c_int) {
    let _an_earlier_one_counts =
        SIGNAL.compare_exchange(0, signal, Ordering::SeqCst, Ordering::SeqCst);
}

fn signalled() -> Option<i32> {
    Some(SIGNAL.load(Ordering::SeqCst)).filter(|signal| *signal != 0)
}

/// Make SIGINT, SIGTERM and SIGHUP set [`SIGNAL`]. A SIGHUP that was ignored when this process
/// started (`nohup`) stays ignored.
fn install_signal_handlers() {
    let handler = on_signal as extern "C" fn(libc::c_int) as libc::sighandler_t;
    // SAFETY: the handler only changes an atomic, which is async-signal-safe.
    unsafe {
        libc::signal(libc::SIGINT, handler);
        libc::signal(libc::SIGTERM, handler);
        if libc::signal(libc::SIGHUP, handler) == libc::SIG_IGN {
            libc::signal(libc::SIGHUP, libc::SIG_IGN);
        }
    }
}

/// A line of conductor's own, on stderr. A closed stderr is no reason to end the command.
fn say(line: &str) {
    let _nobody_reads_it = writeln!(std::io::stderr(), "conductor: {line}");
}

/// Whether `every` has passed since `last`, by the wall clock, which goes on while the machine
/// sleeps: a place is renewed right after it wakes. True also when the clock was set back.
fn is_due(last: DateTime<Utc>, every: chrono::Duration, now: DateTime<Utc>) -> bool {
    now < last || now - last >= every
}

/// Run `command` with a place in the pool `pool`. Returns the exit code for this process. The
/// place, or the place in line, is given back on every way out.
pub fn run(
    conn: &Connection,
    config: &Config,
    pool: &str,
    max_wait: Option<&str>,
    command: &[String],
) -> Result<i32> {
    let key = check_pool_name(pool)?;
    let max_wait = max_wait.map(parse_max_wait).transpose()?;
    install_signal_handlers();
    let mut line = PoolLine::new(conn, config, key, &Caller::from_env(), command)?;
    let code = match wait_for_place(&mut line, pool, max_wait)? {
        Waited::Starts => run_command(&mut line, pool, command)?,
        Waited::Ends(code) => code,
    };
    if let Err(e) = line.leave() {
        say(&format!(
            "giving back the place in the pool {pool} failed; it ends within {} s: {e}",
            PLACE_LEASE.num_seconds()
        ));
    }
    Ok(code)
}

/// How the wait for a place ended.
enum Waited {
    Starts,
    /// Nothing runs; the exit code says why.
    Ends(i32),
}

fn wait_for_place(
    line: &mut PoolLine<'_>,
    pool: &str,
    max_wait: Option<chrono::Duration>,
) -> Result<Waited> {
    let started = Utc::now();
    let mut last_poll = None;
    let mut last_answer = started;
    let mut said = String::new();
    loop {
        if let Some(signal) = signalled() {
            return Ok(Waited::Ends(128 + signal));
        }
        let now = Utc::now();
        let gives_up = max_wait.is_some_and(|limit| is_due(started, limit, now));
        if gives_up || last_poll.is_none_or(|last| is_due(last, POLL_EVERY, now)) {
            match line.try_start(now) {
                Ok(Turn::HasPlace | Turn::RunsUnder) => {
                    // A signal that came meanwhile still keeps the command from starting.
                    return Ok(match signalled() {
                        Some(signal) => Waited::Ends(128 + signal),
                        None => Waited::Starts,
                    });
                }
                Ok(Turn::Waits) => {
                    last_answer = now;
                    if !gives_up {
                        say_who_has_it(line, pool, now, &mut said);
                    }
                }
                // A busy database, say. One that stays unreadable for as long as the place in
                // line lasts has lost it anyway.
                Err(e) if last_poll.is_some() && now - last_answer < PLACE_LEASE => {
                    say(&format!(
                        "asking for a place in the pool {pool} failed: {e}"
                    ));
                }
                Err(e) => {
                    return Err(e)
                        .with_context(|| format!("asking for a place in the pool {pool}"));
                }
            }
            last_poll = Some(now);
        }
        if gives_up {
            say(&format!(
                "no place in the pool {pool} within --max-wait; the command didn't run"
            ));
            return Ok(Waited::Ends(GAVE_UP));
        }
        std::thread::sleep(TICK);
    }
}

/// Print who has the pool's places, when that isn't what was `said` last.
fn say_who_has_it(line: &PoolLine<'_>, pool: &str, now: DateTime<Utc>, said: &mut String) {
    let who = match line.who_has_it(now) {
        Ok(who) => who,
        Err(e) => format!("reading who has it failed: {e}"),
    };
    if who != *said {
        say(&format!("waiting for a place in the pool {pool}: {who}"));
        *said = who;
    }
}

/// Start `command` and stay with it until it ends, renewing its place.
fn run_command(line: &mut PoolLine<'_>, pool: &str, command: &[String]) -> Result<i32> {
    let (program, args) = command.split_first().context("no command to run")?;
    let mut cmd = Command::new(program);
    cmd.args(args)
        .env(HOLDER_ENV, line.holder_env())
        .process_group(0);
    if std::io::stdin().is_terminal() {
        cmd.stdin(Stdio::null());
    }
    die_with_parent(&mut cmd);
    let mut child = match cmd.spawn() {
        Ok(child) => child,
        Err(e) => {
            say(&format!("could not start `{program}`: {e}"));
            return Ok(match e.kind() {
                ErrorKind::NotFound => NOT_FOUND,
                _ => NOT_EXECUTABLE,
            });
        }
    };

    let mut last_renewal = Utc::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Ok(exit_code(status)),
            Ok(None) => {}
            Err(e) => {
                end_group(&mut child, libc::SIGTERM);
                return Err(e).with_context(|| format!("waiting for `{program}`"));
            }
        }
        if let Some(signal) = signalled() {
            end_group(&mut child, signal);
            return Ok(128 + signal);
        }
        let now = Utc::now();
        if is_due(last_renewal, RENEW_EVERY, now) {
            last_renewal = now;
            keep_place(line, pool, now);
        }
        std::thread::sleep(TICK);
    }
}

/// Renew the place, and say when it was lost or is there again. Nothing here ends the command.
fn keep_place(line: &mut PoolLine<'_>, pool: &str, now: DateTime<Utc>) {
    match line.keep(now) {
        Ok(Kept::Kept | Kept::StillLost) => {}
        Ok(Kept::Lost) => say(&format!(
            "the place in the pool {pool} ran out and somebody else has it (did the machine \
             sleep?); the command goes on, and is in line for a place again"
        )),
        Ok(Kept::Regained) => say(&format!(
            "the place in the pool {pool} ran out; the command has one again"
        )),
        Err(e) => say(&format!(
            "renewing the place in the pool {pool} failed, trying again: {e}"
        )),
    }
}

/// The shell's `$?` for `status`.
fn exit_code(status: ExitStatus) -> i32 {
    status
        .code()
        .or_else(|| status.signal().map(|signal| 128 + signal))
        .unwrap_or(1)
}

/// Send `signal` to the process group `group`. False when nothing is left in it.
fn signal_group(group: libc::pid_t, signal: libc::c_int) -> bool {
    // SAFETY: kill(2) with a negative pid signals that process group; no memory is touched.
    group > 1 && unsafe { libc::kill(-group, signal) } == 0
}

/// End the process group of `child` with `signal`, and with SIGKILL what is left of it after
/// [`KILL_GRACE`].
fn end_group(child: &mut Child, signal: libc::c_int) {
    let Ok(group) = libc::pid_t::try_from(child.id()) else {
        return;
    };
    signal_group(group, signal);
    let deadline = Instant::now() + KILL_GRACE;
    let mut left = true;
    while left && Instant::now() < deadline {
        std::thread::sleep(TICK);
        // The leader counts as there until it is reaped. The rest of the group may outlive it.
        let reaped = !matches!(child.try_wait(), Ok(None));
        left = !reaped || signal_group(group, 0);
    }
    if left {
        signal_group(group, libc::SIGKILL);
    }
    if let Err(e) = child.wait() {
        say(&format!("waiting for the ended command failed: {e}"));
    }
}

/// On Linux, have the kernel SIGKILL the command when this process dies, even by SIGKILL: its
/// place lapses then, and the next command would run beside it.
#[cfg(target_os = "linux")]
fn die_with_parent(cmd: &mut Command) {
    // SAFETY: the closure only calls prctl(2), which is async-signal-safe.
    unsafe {
        cmd.pre_exec(|| {
            libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL);
            Ok(())
        });
    }
}

/// macOS has no equivalent: a command whose wrapper was killed with SIGKILL goes on.
#[cfg(not(target_os = "linux"))]
fn die_with_parent(_cmd: &mut Command) {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_renewal_goes_by_the_wall_clock() {
        let last: DateTime<Utc> = "2026-12-22T10:00:00Z".parse().unwrap();
        let after = |secs| last + chrono::Duration::seconds(secs);
        assert!(!is_due(last, RENEW_EVERY, last));
        assert!(!is_due(last, RENEW_EVERY, after(19)));
        assert!(is_due(last, RENEW_EVERY, after(20)));
        // The machine slept, or its clock was set back.
        assert!(is_due(last, RENEW_EVERY, after(8 * 3600)));
        assert!(is_due(last, RENEW_EVERY, after(-1)));
    }

    #[test]
    fn a_place_outlasts_two_missed_renewals() {
        assert!(RENEW_EVERY * 3 <= PLACE_LEASE);
        assert!(POLL_EVERY * 3 <= PLACE_LEASE);
        // Ending a command renews nothing.
        let grace = chrono::Duration::from_std(KILL_GRACE).unwrap();
        assert!(RENEW_EVERY + grace < PLACE_LEASE);
    }

    #[test]
    fn the_exit_code_is_the_shells() {
        assert_eq!(exit_code(ExitStatus::from_raw(3 << 8)), 3);
        assert_eq!(exit_code(ExitStatus::from_raw(libc::SIGKILL)), 137);
    }
}
