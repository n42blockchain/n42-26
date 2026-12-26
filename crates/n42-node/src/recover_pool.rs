//! `N42_INGEST_RECOVER_THREADS=<n>` (perf, off by default): the batch ingest
//! recovers senders on a pool of `n` threads of its own, not on rayon's global
//! pool, whose size follows `--cpu-cores` and which other work shares.
//!
//! Every sender is recovered as before; only the threads differ. The switch
//! needs `N42_BENCH_UNSAFE=1` and is refused on chain 94 and on a Profile-1
//! genesis ([`check_allowed`]).

use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

const SWITCH: &str = "N42_INGEST_RECOVER_THREADS";

/// Largest pool the switch gives.
const MAX_THREADS: usize = 128;

static POOL: OnceLock<rayon::ThreadPool> = OnceLock::new();

/// Thread time spent on decoding and recovering batches, on either pool.
static BUSY_US: AtomicU64 = AtomicU64::new(0);

/// The thread count a value of the switch asks for: `None` when it is unset,
/// an error when it is not a count of 1 to [`MAX_THREADS`].
fn parse(value: Option<&str>) -> Result<Option<usize>, String> {
    let Some(value) = value else { return Ok(None) };
    match value.parse::<usize>() {
        Ok(threads) if (1..=MAX_THREADS).contains(&threads) => Ok(Some(threads)),
        _ => Err(format!(
            "{SWITCH}={value} is not a count of 1 to {MAX_THREADS}"
        )),
    }
}

/// Refuses the switch on chain 94, on a Profile-1 genesis and without
/// `N42_BENCH_UNSAFE=1`.
fn check_allowed(chain_id: u64, profile: bool, bench: bool) -> Result<(), String> {
    if chain_id == 94 || profile {
        return Err(format!(
            "{SWITCH} is a perf-only switch and is refused on chain {chain_id} (chain 94 or a \
             Profile-1 genesis)"
        ));
    }
    if !bench {
        return Err(format!(
            "{SWITCH} is a bench-only switch; set N42_BENCH_UNSAFE=1"
        ));
    }
    Ok(())
}

/// Makes the pool if the switch is set. An error means the node must not start.
pub fn init(chain_id: u64) -> Result<(), String> {
    let value = std::env::var(SWITCH).ok();
    let Some(threads) = parse(value.as_deref())? else {
        return Ok(());
    };
    check_allowed(
        chain_id,
        n42_chainspec::profile1::n42_profile().is_some(),
        std::env::var("N42_BENCH_UNSAFE").is_ok_and(|v| v == "1"),
    )?;
    let pool = build(threads)?;
    if POOL.set(pool).is_ok() {
        tracing::warn!(target: "n42::ingest", threads,
            "N42_INGEST_RECOVER_THREADS: perf mode, senders are recovered on a pool of their own");
    }
    Ok(())
}

fn build(threads: usize) -> Result<rayon::ThreadPool, String> {
    rayon::ThreadPoolBuilder::new()
        .num_threads(threads)
        .thread_name(|i| format!("n42-recover-{i}"))
        .build()
        .map_err(|error| format!("{SWITCH}: {error}"))
}

/// Runs `work` on the pool of the switch, or where it is called without one:
/// its parallel iterators then use rayon's global pool.
pub fn run<R: Send>(work: impl FnOnce() -> R + Send) -> R {
    match POOL.get() {
        Some(pool) => pool.install(work),
        None => work(),
    }
}

/// Counts the time of one chunk as busy time of its thread.
pub fn timed<R>(work: impl FnOnce() -> R) -> R {
    let start = Instant::now();
    let out = work();
    BUSY_US.fetch_add(start.elapsed().as_micros() as u64, Ordering::Relaxed);
    out
}

/// The busy time so far in milliseconds, and the threads of the pool in use.
pub fn busy() -> (u64, usize) {
    let threads = POOL.get().map_or_else(
        rayon::current_num_threads,
        rayon::ThreadPool::current_num_threads,
    );
    (BUSY_US.load(Ordering::Relaxed) / 1_000, threads)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_switch_takes_a_count_and_nothing_else() {
        assert_eq!(parse(None), Ok(None));
        assert_eq!(parse(Some("64")), Ok(Some(64)));
        assert_eq!(parse(Some("128")), Ok(Some(128)));
        for bad in ["0", "129", "", "all", "-1"] {
            assert!(parse(Some(bad)).is_err(), "{bad}");
        }
    }

    #[test]
    fn the_switch_is_refused_on_chain_94_on_profile_1_and_outside_the_bench() {
        assert!(check_allowed(1220, false, true).is_ok());
        assert!(check_allowed(94, false, true).is_err());
        assert!(check_allowed(1220, true, true).is_err());
        assert!(check_allowed(1220, false, false).is_err());
    }

    /// One process holds one pool, so both halves stand in one test.
    #[test]
    fn work_runs_on_the_pool_once_it_is_made() {
        let name = || std::thread::current().name().map(str::to_owned);
        let here = name();
        assert_eq!(run(name), here);
        POOL.set(build(3).unwrap()).unwrap();
        assert_eq!(run(rayon::current_num_threads), 3);
        assert!(run(name).unwrap().starts_with("n42-recover-"));
        let before = busy().0;
        timed(|| std::thread::sleep(std::time::Duration::from_millis(5)));
        assert!(busy().0 >= before + 5);
        assert_eq!(busy().1, 3);
    }
}
