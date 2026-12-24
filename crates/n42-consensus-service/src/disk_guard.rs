//! Ends the member in order while its disks still have room.
//!
//! A thread asks every file system the member writes to for its free space.
//! Below the limit in two readings in a row the member signs nothing more, puts
//! the reason into [`REASON_FILE`] and on stderr, and only then ends as after a
//! SIGTERM. The reason file is a record: no start reads it. No thread that signs
//! or serves the network asks a file system here.

use std::{
    ffi::OsString,
    fs::File,
    io::{self, Write},
    os::{
        fd::{AsFd, AsRawFd},
        unix::fs::{FileExt, MetadataExt},
    },
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, OnceLock, PoisonError,
        atomic::{AtomicBool, Ordering::SeqCst},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

/// The option, taken out of the command line before reth's parser sees it.
pub const LIMIT_FLAG: &str = "--n42.min-free-disk";
/// Where the reason of a stop is recorded, in the consensus directory.
pub const REASON_FILE: &str = "stop_reason.txt";
/// The exit code of such a stop. A help for scripts; the reason file decides.
pub const EXIT_CODE: i32 = 28;

const GB: u64 = 1_000_000_000;
const DEFAULT_LIMIT: u64 = 5 * GB;
/// What a start needs above the limit, so that a launcher does not go round in circles.
const START_EXTRA: u64 = GB;
const MIN_INODES: u64 = 10_000;
const LOOK_EVERY: Duration = Duration::from_secs(5);
const WARN_EVERY: Duration = Duration::from_secs(600);
const SAY_EVERY: Duration = Duration::from_secs(60);
/// The longest an ordinary end may take once the reason is written.
const END_WITHIN: Duration = Duration::from_secs(60);
/// The reason file has this size from the start on, so the reason needs no new block.
const REASON_BYTES: usize = 4096;

/// Takes [`LIMIT_FLAG`] out of `args`; returns the rest and the limit in bytes.
pub fn take_limit(
    args: impl IntoIterator<Item = OsString>,
) -> Result<(Vec<OsString>, u64), String> {
    let (mut rest, mut limit) = (Vec::new(), None);
    let mut args = args.into_iter();
    while let Some(arg) = args.next() {
        let value = match arg.to_str().and_then(|text| text.strip_prefix(LIMIT_FLAG)) {
            Some("") => args.next().and_then(|value| value.into_string().ok()),
            Some(tail) if tail.starts_with('=') => Some(tail[1..].to_owned()),
            _ => {
                rest.push(arg);
                continue;
            }
        };
        let value = value.ok_or_else(|| format!("{LIMIT_FLAG} needs a size"))?;
        let size = parse_size(&value)
            .ok_or_else(|| format!("{LIMIT_FLAG} {value:?} is not a size like 5GB, 500MB or 0"))?;
        if limit.replace(size).is_some() {
            return Err(format!("{LIMIT_FLAG} given twice"));
        }
    }
    Ok((rest, limit.unwrap_or(DEFAULT_LIMIT)))
}

fn parse_size(text: &str) -> Option<u64> {
    let text = text.trim().to_ascii_uppercase();
    let digits = text.trim_end_matches(|c: char| !c.is_ascii_digit());
    let unit = match text[digits.len()..].trim() {
        "" | "B" => 1,
        "K" | "KB" => 1_000,
        "M" | "MB" => 1_000_000,
        "G" | "GB" => GB,
        "T" | "TB" => 1_000 * GB,
        _ => return None,
    };
    digits.parse::<u64>().ok()?.checked_mul(unit)
}

/// What a file system still gives an ordinary user.
#[derive(Debug, Clone, Copy)]
struct Free {
    bytes: u64,
    /// None where the file system does not count them.
    inodes: Option<u64>,
}

impl Free {
    /// `(free, limit)` as text, if one of the two is below its limit.
    fn below(&self, limit: u64) -> Option<(String, String)> {
        let gb = |bytes: u64| format!("{:.2} GB", bytes as f64 / GB as f64);
        if self.bytes < limit {
            return Some((gb(self.bytes), gb(limit)));
        }
        let inodes = self.inodes.filter(|inodes| *inodes < MIN_INODES)?;
        Some((format!("{inodes} inodes"), format!("{MIN_INODES} inodes")))
    }
}

type Reader = Box<dyn FnMut() -> io::Result<Free> + Send>;

/// One file system, by a path of ours on it.
struct Place {
    path: PathBuf,
    device: u64,
    /// Whether the member stops for it, or only warns.
    stops: bool,
    free: Reader,
    low: u8,
    warned: Option<Instant>,
}

fn free_on(file: &File) -> io::Result<Free> {
    // SAFETY: an all-zero statvfs is a value of the type; the call fills it.
    let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
    // SAFETY: the descriptor is open as long as `file`, and `stat` outlives the call.
    if unsafe { libc::fstatvfs(file.as_raw_fd(), &mut stat) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(Free {
        bytes: stat.f_bavail.saturating_mul(stat.f_frsize),
        inodes: (stat.f_files > 0).then_some(stat.f_favail),
    })
}

fn place(path: PathBuf, file: File, stops: bool) -> io::Result<Place> {
    let device = file.metadata()?.dev();
    let free = Box::new(move || free_on(&file));
    Ok(Place {
        path,
        device,
        stops,
        free,
        low: 0,
        warned: None,
    })
}

/// Each file system once; one that anything stops for stops.
fn once_each(all: Vec<Place>) -> Vec<Place> {
    let mut places: Vec<Place> = Vec::new();
    for place in all {
        match places.iter_mut().find(|known| known.device == place.device) {
            Some(known) => known.stops |= place.stops,
            None => places.push(place),
        }
    }
    places
}

/// The file systems of `directories` (a missing one counts as the nearest that is there),
/// of stdout and stderr where they are regular files, and of `logs`, which only warns.
fn places(directories: &[PathBuf], logs: &Path) -> io::Result<Vec<Place>> {
    let mut all = Vec::new();
    let directories = directories.iter().map(|path| (path.as_path(), true));
    for (path, stops) in directories.chain([(logs, false)]) {
        let path = std::path::absolute(path)?;
        let there = path.ancestors().find(|path| path.exists());
        let there = there.unwrap_or(Path::new("/"));
        all.push(place(there.to_owned(), File::open(there)?, stops)?);
    }
    for (fd, owned) in [
        (1, io::stdout().as_fd().try_clone_to_owned()),
        (2, io::stderr().as_fd().try_clone_to_owned()),
    ] {
        // A closed one is no file of ours.
        let Ok(file) = owned.map(File::from) else {
            continue;
        };
        if file.metadata()?.is_file() {
            let path = std::fs::read_link(format!("/proc/self/fd/{fd}")).unwrap_or_default();
            all.push(place(path, file, true)?);
        }
    }
    Ok(once_each(all))
}

fn stopped_line(path: &Path, (free, limit): &(String, String)) -> String {
    format!(
        "STOPPED: disk space: {} has {free} free, limit {limit}; make room and start again, nothing else",
        path.display()
    )
}

/// Never `eprintln!`: that ends the thread when stderr is on the full disk.
fn say(out: &mut dyn Write, line: &str) {
    let _ = writeln!(out, "{line}").and_then(|()| out.flush());
}

/// Says why on stderr and ends the process without the teardown of statics.
fn end_now(line: &str) -> ! {
    say(&mut io::stderr(), line);
    // SAFETY: ends the process, nothing of it is used after.
    unsafe { libc::_exit(EXIT_CODE) }
}

/// What the guard shares with the rest of the member.
pub struct DiskGuard {
    limit: u64,
    directories: Vec<PathBuf>,
    logs: PathBuf,
    /// Set before anything else of a stop; the vote log reads it.
    no_records: Arc<AtomicBool>,
    /// Whether evidence is held that is not on disk.
    evidence: Mutex<Vec<Box<dyn FnMut() -> bool + Send>>>,
    /// Height and view for the reason file.
    position: OnceLock<Box<dyn Fn() -> String + Send + Sync>>,
    /// The line of the stop, once the reason is recorded.
    stopped: OnceLock<String>,
}

impl std::fmt::Debug for DiskGuard {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DiskGuard")
            .field("limit", &self.limit)
            .field("stopped", &self.stopped)
            .finish_non_exhaustive()
    }
}

impl DiskGuard {
    /// A guard with `limit` bytes (0: off) over `directories` and the debug log's directory.
    pub fn new(limit: u64, directories: Vec<PathBuf>, logs: PathBuf) -> Arc<Self> {
        Arc::new(Self {
            limit,
            directories,
            logs,
            no_records: Arc::default(),
            evidence: Mutex::default(),
            position: OnceLock::new(),
            stopped: OnceLock::new(),
        })
    }

    /// Asked once before a start opens or writes anything: ends the process with the
    /// line and the code of a stop if the room is not there.
    pub fn check_start(&self) {
        if self.limit == 0 {
            say(
                &mut io::stderr(),
                &format!("WARN: {LIMIT_FLAG} 0: the free disk space is not watched"),
            );
            return;
        }
        match places(&self.directories, &self.logs) {
            Ok(mut places) => {
                if let Some(line) = refusal(&mut places, self.limit) {
                    end_now(&line);
                }
            }
            Err(error) => say(
                &mut io::stderr(),
                &format!("WARN: the free disk space cannot be read: {error}"),
            ),
        }
    }

    /// Makes the reason file in `dir`, whose lock the caller holds, and starts the thread.
    pub fn start(self: &Arc<Self>, dir: &Path) -> io::Result<()> {
        if self.limit == 0 {
            return Ok(());
        }
        let mut watch = Watch {
            guard: self.clone(),
            places: places(&self.directories, &self.logs)?,
            reason: open_reason(dir)?,
            line: None,
            said: None,
        };
        std::thread::Builder::new()
            .name("n42-disk-guard".into())
            .spawn(move || {
                while !watch.look(Instant::now(), &mut io::stderr()) {
                    std::thread::sleep(LOOK_EVERY);
                }
                std::thread::sleep(END_WITHIN);
                end_now(watch.guard.stopped.get().map_or("", String::as_str));
            })?;
        Ok(())
    }

    /// True from the moment on in which nothing more may be signed.
    pub fn no_records(&self) -> Arc<AtomicBool> {
        self.no_records.clone()
    }

    /// No stop while `unwritten` says that `holder` has evidence that is not on disk. The
    /// guard does not keep `holder` alive; the last answer stays when it is gone.
    pub fn wait_for_evidence<T: Send + Sync + 'static>(
        &self,
        holder: &Arc<T>,
        unwritten: impl Fn(&T) -> bool + Send + 'static,
    ) {
        let (holder, mut last) = (Arc::downgrade(holder), false);
        let ask = move || {
            if let Some(holder) = holder.upgrade() {
                last = unwritten(&holder);
            }
            last
        };
        let mut evidence = self.evidence.lock().unwrap_or_else(PoisonError::into_inner);
        evidence.push(Box::new(ask));
    }

    /// Where the member stands, for the reason file. `position` must keep no store open.
    pub fn set_position(&self, position: impl Fn() -> String + Send + Sync + 'static) {
        let _ = self.position.set(Box::new(position));
    }

    /// Returns once the reason of a stop is recorded: the member may be torn down.
    pub async fn stopped(&self) {
        while self.stopped.get().is_none() {
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }

    /// The last step of `main`: after a stop, says the line again and ends with
    /// [`EXIT_CODE`]; otherwise returns.
    pub fn end_if_stopped(&self) {
        if let Some(line) = self.stopped.get() {
            end_now(line);
        }
    }

    /// Asks all of them: each keeps its last answer.
    fn evidence_unwritten(&self) -> bool {
        let mut evidence = self.evidence.lock().unwrap_or_else(PoisonError::into_inner);
        evidence.iter_mut().fold(false, |held, ask| ask() | held)
    }
}

fn refusal(places: &mut [Place], limit: u64) -> Option<String> {
    places
        .iter_mut()
        .filter(|place| place.stops)
        .find_map(|place| {
            let free = (place.free)().ok()?;
            let below = free.below(limit.saturating_add(START_EXTRA))?;
            Some(stopped_line(&place.path, &below))
        })
}

fn unix_now() -> u64 {
    let now = SystemTime::now().duration_since(UNIX_EPOCH);
    now.map_or(0, |since| since.as_secs())
}

fn open_reason(dir: &Path) -> io::Result<File> {
    let file = File::options()
        .write(true)
        .create(true)
        .truncate(false)
        .open(dir.join(REASON_FILE))?;
    let running = format!(
        "running since unix {}, pid {}",
        unix_now(),
        std::process::id()
    );
    write_reason(&file, &running)?;
    file.set_len(REASON_BYTES as u64)?;
    file.sync_all()?;
    File::open(dir)?.sync_all()?;
    Ok(file)
}

/// In place, over what was there.
fn write_reason(file: &File, text: &str) -> io::Result<()> {
    let mut bytes = text.as_bytes().to_vec();
    bytes.resize(REASON_BYTES - 1, b' ');
    bytes.push(b'\n');
    file.write_all_at(&bytes, 0)?;
    file.sync_all()
}

/// The thread's own state.
struct Watch {
    guard: Arc<DiskGuard>,
    places: Vec<Place>,
    reason: File,
    /// Of the stop that was decided.
    line: Option<String>,
    /// When it last said that it waits for evidence.
    said: Option<Instant>,
}

impl Watch {
    /// One round; true when the member stops, its reason recorded.
    fn look(&mut self, now: Instant, out: &mut dyn Write) -> bool {
        let limit = self.guard.limit;
        let mut short = None;
        for place in &mut self.places {
            let free = match (place.free)() {
                Ok(free) => free,
                Err(error) => {
                    place.low = 0;
                    tracing::debug!(target: "n42::disk", path = %place.path.display(), %error, "free space not read");
                    continue;
                }
            };
            let path = place.path.display().to_string();
            metrics::gauge!("n42_disk_free_bytes", "path" => path.clone()).set(free.bytes as f64);
            let below = free.below(limit);
            place.low = if below.is_some() {
                place.low.saturating_add(1)
            } else {
                0
            };
            if let Some(below) = below.filter(|_| place.stops && place.low >= 2) {
                short.get_or_insert(stopped_line(&place.path, &below));
            } else if self.line.is_none() // The log may be on the full disk.
                && free.below(limit.saturating_mul(4)).is_some()
                && place.warned.is_none_or(|at| now >= at + WARN_EVERY)
            {
                place.warned = Some(now);
                tracing::warn!(target: "n42::disk", path, free_bytes = free.bytes, free_inodes = ?free.inodes, limit_bytes = limit, stops_below_limit = place.stops, "disk space is getting short");
            }
        }
        metrics::gauge!("n42_disk_checked_at_seconds").set(unix_now() as f64);
        // Kept if there is room again: the member stops, now or when it may.
        self.line = short.or(self.line.take());
        let Some(line) = self.line.clone() else {
            return false;
        };
        self.guard.no_records.store(true, SeqCst);
        if self.guard.evidence_unwritten() {
            if self.said.is_none_or(|at| now >= at + SAY_EVERY) {
                self.said = Some(now);
                let why = line.split(';').next().unwrap_or_default();
                say(
                    out,
                    &format!(
                        "NOT {why}; evidence of a fork is held and cannot be written: this member signs nothing and stays up; make room, do not end it"
                    ),
                );
            }
            return false;
        }
        let position = self
            .guard
            .position
            .get()
            .map_or_else(String::new, |at| at());
        let reason = format!(
            "{line}\ntime: unix {}\n{position}\npid: {}",
            unix_now(),
            std::process::id()
        );
        if let Err(error) = write_reason(&self.reason, &reason) {
            say(
                out,
                &format!("the reason could not be written to {REASON_FILE}: {error}"),
            );
        }
        say(out, &line);
        let _ = self.guard.stopped.set(line);
        true
    }
}

#[cfg(test)]
pub(crate) mod tests;
