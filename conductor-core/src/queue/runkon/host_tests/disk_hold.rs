//! The queue on a nearly full disk (#4449): with a fake reading of free space, no new ticket run
//! and no new `compute` place while either file system is short, what runs goes on, and the hold
//! ends by itself.

use std::io;

use super::super::item::COMPUTE_POOL;
use super::super::pool_store::RunPoolStore;
use super::*;
use crate::disk::GB;
use crate::queue::runner::runner_status_with;
use crate::queue::DiskHold;

/// What the fake reading answers: free bytes by path, an error for a path, and how often it was
/// asked. A path it has nothing for has a terabyte free.
#[derive(Default)]
struct Disk {
    free: HashMap<PathBuf, u64>,
    broken: HashSet<PathBuf>,
    reads: usize,
}

type FakeDisk = Arc<Mutex<Disk>>;

impl Fixture {
    /// Read free space from a fake from now on.
    fn fake_disk(&self) -> FakeDisk {
        let disk = FakeDisk::default();
        let read = disk.clone();
        self.host.set_free_space(Arc::new(move |path: &Path| {
            let mut disk = read.lock().unwrap();
            disk.reads += 1;
            if disk.broken.contains(path) {
                return Err(io::Error::other("statvfs: input/output error"));
            }
            Ok(disk.free.get(path).copied().unwrap_or(1024 * GB))
        }));
        disk
    }

    /// The runner's state as `queue status` shows it, at the fixture's time.
    fn disk_hold(&self) -> Option<DiskHold> {
        let status = runner_status_with(&self.conn, self.now.get(), &|_| true).unwrap();
        assert!(status.running, "{status:?}");
        status.disk_hold
    }

    fn workspace(&self) -> PathBuf {
        self.config.general.workspace_root.clone()
    }
}

fn set_free(disk: &FakeDisk, path: &Path, gb: u64) {
    disk.lock()
        .unwrap()
        .free
        .insert(path.to_path_buf(), gb * GB);
}

#[test]
fn a_short_disk_starts_no_new_ticket_while_the_running_one_goes_on_and_the_hold_ends_by_itself() {
    let f = Fixture::with_slots(2, 1);
    let disk = f.fake_disk();
    f.settle();
    assert_eq!(f.state(1), QueueState::Running);
    let first = f.run_of(1);

    set_free(&disk, &f.workspace(), 12);
    f.add("alpha", "2", "main", None);
    f.settle();
    // Nothing new started, and the run in flight was left alone.
    assert_ne!(f.state(2), QueueState::Running);
    assert_eq!(f.runs(), 1);
    assert_eq!(f.state(1), QueueState::Running);
    assert_eq!(f.run_of(1), first);
    assert!(matches!(
        f.run_status(&first).as_deref(),
        Some("pending" | "running")
    ));
    let hold = f.disk_hold().expect("a disk hold");
    assert_eq!(hold.path, f.workspace().display().to_string());
    assert_eq!(hold.free_gb, 12.0);
    assert_eq!(hold.min_free_gb, 20);
    assert_eq!(
        hold.reason(),
        format!(
            "waits for disk space: {} has 12.0 GB free, below [queue] min_free_disk_gb = 20",
            f.workspace().display()
        )
    );

    // Room again: the next poll starts it, with nobody asked.
    set_free(&disk, &f.workspace(), 25);
    f.settle();
    assert_eq!(f.state(2), QueueState::Running);
    assert_eq!(f.runs(), 2);
    assert_eq!(f.disk_hold(), None);
}

#[test]
fn a_short_temp_folder_holds_too_and_is_the_path_named() {
    let f = Fixture::new(1);
    let disk = f.fake_disk();
    set_free(&disk, &std::env::temp_dir(), 3);
    f.settle();
    assert_eq!(f.runs(), 0);
    let hold = f.disk_hold().expect("a disk hold");
    assert_eq!(hold.path, std::env::temp_dir().display().to_string());
    assert_eq!(hold.free_gb, 3.0);
    // Both are read each poll, the worktrees' first.
    assert!(disk.lock().unwrap().reads >= 2);

    // When both are short, the worktrees' path is named.
    set_free(&disk, &f.workspace(), 5);
    f.poll();
    assert_eq!(
        f.disk_hold().unwrap().path,
        f.workspace().display().to_string()
    );
}

#[test]
fn zero_turns_the_hold_off_and_reads_nothing() {
    let mut config = counting_config();
    config.queue.min_free_disk_gb = 0;
    let f = Fixture::with_config(config, 1);
    let disk = f.fake_disk();
    set_free(&disk, &f.workspace(), 0);
    set_free(&disk, &std::env::temp_dir(), 0);
    f.settle();
    assert_eq!(f.state(1), QueueState::Running);
    assert_eq!(disk.lock().unwrap().reads, 0);
    assert_eq!(f.disk_hold(), None);
}

#[test]
fn a_reading_that_fails_holds_nothing() {
    let f = Fixture::new(1);
    let disk = f.fake_disk();
    disk.lock().unwrap().broken.insert(f.workspace());
    f.settle();
    assert_eq!(f.state(1), QueueState::Running);
    assert_eq!(f.disk_hold(), None);
    assert!(f.errors.borrow().is_empty(), "{:?}", f.errors.borrow());
}

#[test]
fn one_notification_is_sent_per_hold() {
    let f = Fixture::new(1);
    let disk = f.fake_disk();
    set_free(&disk, &f.workspace(), 10);
    f.poll();
    f.poll();
    // Less room, but the same hold.
    set_free(&disk, &f.workspace(), 9);
    f.poll();
    assert_eq!(f.notices("queue.disk_hold"), 1);
    let since = f.disk_hold().unwrap().since;
    assert_eq!(f.disk_hold().unwrap().free_gb, 9.0);

    // It ends, and a new one is announced again.
    set_free(&disk, &f.workspace(), 30);
    f.poll();
    assert_eq!(f.disk_hold(), None);
    f.advance(60);
    set_free(&disk, &f.workspace(), 10);
    f.poll();
    assert_eq!(f.notices("queue.disk_hold"), 2);
    assert_ne!(f.disk_hold().unwrap().since, since);
}

#[test]
fn a_restarted_runner_in_the_same_hold_keeps_it_and_says_nothing_again() {
    let mut f = Fixture::new(1);
    let disk = f.fake_disk();
    set_free(&disk, &f.workspace(), 10);
    f.poll();
    let since = f.disk_hold().unwrap().since;
    f.restart();
    let disk = f.fake_disk();
    set_free(&disk, &f.workspace(), 10);
    f.advance(30);
    f.poll();
    assert_eq!(f.disk_hold().unwrap().since, since);
    assert_eq!(f.notices("queue.disk_hold"), 1);
}

/// A hold stored before a restart ends at the new runner's first poll that finds room, or that has
/// the check turned off: the hold leaves the notes, which the compute pool reads too.
#[test]
fn a_restarted_runner_ends_a_stored_hold_when_there_is_room_again_or_the_check_is_off() {
    for (free_gb, min_free_gb) in [(30, 20), (10, 0)] {
        let mut f = Fixture::new(1);
        let disk = f.fake_disk();
        set_free(&disk, &f.workspace(), 10);
        f.poll();
        assert!(f.disk_hold().is_some());

        f.config.queue.min_free_disk_gb = min_free_gb;
        f.restart();
        let disk = f.fake_disk();
        set_free(&disk, &f.workspace(), free_gb);
        assert!(f.disk_hold().is_some(), "kept until the first poll");
        f.poll();
        assert_eq!(
            f.disk_hold(),
            None,
            "{free_gb} GB free, limit {min_free_gb}"
        );
        f.settle();
        assert_eq!(f.state(1), QueueState::Running);
        assert_eq!(f.notices("queue.disk_hold"), 1);
    }
}

/// A run's `compute` step waits in line while the runner notes a disk hold: its pool store gives
/// no new place, and grants none. A step that holds a place keeps it, and `agent` places are given
/// as before. The runner's own polls aren't used: they would release the places of these runs,
/// which don't exist.
#[test]
fn the_compute_pool_gives_no_new_place_while_the_disk_is_short() {
    let f = Fixture::new(0);
    let compute = PoolKey::new(COMPUTE_POOL);
    let lease = Duration::seconds(60);
    let now = f.now.get();
    let store = || RunPoolStore::open(&f.db(), &f.config.queue).unwrap();
    let going = Holder::run("going", "build");
    assert!(store()
        .acquire(&compute, &going, 0, lease, now)
        .unwrap()
        .is_some());

    let hold = DiskHold {
        path: f.workspace().display().to_string(),
        free_gb: 10.0,
        free_bytes: 10 * GB,
        min_free_gb: 20,
        since: now.to_rfc3339(),
    };
    crate::queue::seed_disk_hold(&f.conn, Some(hold));
    let held = store();
    let new = Holder::run("new", "build");
    assert!(held
        .acquire(&compute, &new, 0, lease, now)
        .unwrap()
        .is_none());
    let status = held.status(now).unwrap();
    let pool = status.iter().find(|p| p.pool == compute).unwrap();
    assert!(
        pool.waiters.iter().any(|w| w.holder.id() == "new"),
        "{:?}",
        pool.waiters
    );
    // The pool has room, but no waiter is grantable.
    assert!(held.grantable(&compute, now).unwrap().is_empty());
    // The step that has a place goes on with it, to its next step too.
    let next = Holder::run("going", "test");
    assert!(held
        .acquire(&compute, &next, 0, lease, now)
        .unwrap()
        .is_some());
    // Other pools give places as before.
    let agent = PoolKey::new(AGENT_POOL);
    assert!(held
        .acquire(
            &agent,
            &Holder::run("agent-run", "implement"),
            0,
            lease,
            now
        )
        .unwrap()
        .is_some());

    // The hold ended: the waiter is grantable.
    crate::queue::seed_disk_hold(&f.conn, None);
    assert!(store()
        .grantable(&compute, now)
        .unwrap()
        .iter()
        .any(|h| h.id() == "new"));
}

/// A step whose output says the disk was full parks its item with a reason that says so.
#[test]
fn a_step_that_failed_on_a_full_disk_is_named_as_that() {
    let f = Fixture::new(1);
    f.settle();
    let run = f.run_of(1);
    f.fail_step(
        &run,
        "build",
        "Script 'build' exited with code 101\nerror: failed to write target/x.rlib (os error 28)",
        0,
    );
    f.settle();
    let reason = f.reason(1);
    assert!(
        reason.starts_with("the disk is full (No space left on device): failed at build: "),
        "{reason}"
    );
    assert!(
        reason.ends_with(
            "free disk space, then `conductor queue retry` resumes the run where it stopped"
        ),
        "{reason}"
    );

    // Any other failure reads as before.
    let f = Fixture::new(1);
    f.settle();
    let run = f.run_of(1);
    f.fail_step(
        &run,
        "build",
        "Script 'build' exited with code 1\nlint failed",
        0,
    );
    f.settle();
    assert_eq!(f.reason(1), "failed at build: lint failed");
}
