//! Periodic jemalloc heap-profile dumps (feature `jemalloc-prof`).
//!
//! Profiling itself is switched on by jemalloc's own configuration, e.g.
//! `_RJEM_MALLOC_CONF=prof:true,prof_active:true,lg_prof_sample:19`. This
//! module only writes the dumps: when `N42_HEAP_PROFILE_SECS` is set to a
//! positive number of seconds, a thread calls `mallctl("prof.dump")` at that
//! interval, writing `heap-<seq>-<unix_secs>.prof` into
//! `N42_HEAP_PROFILE_DIR` (default `<data dir>/heap-profiles`). Analyse with
//! `jeprof --base=<older> <binary> <newer>`.

use std::{
    ffi::{CString, c_char, c_void},
    path::{Path, PathBuf},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

/// Starts the dump thread when `N42_HEAP_PROFILE_SECS` asks for one.
pub(crate) fn spawn_from_env(data_dir: PathBuf) {
    let Some(secs) = std::env::var("N42_HEAP_PROFILE_SECS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .filter(|s| *s > 0)
    else {
        return;
    };
    let dir = std::env::var_os("N42_HEAP_PROFILE_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| data_dir.join("heap-profiles"));
    if let Err(err) = std::fs::create_dir_all(&dir) {
        eprintln!("heap profile: cannot create {}: {err}", dir.display());
        return;
    }
    let spawned = std::thread::Builder::new()
        .name("n42-heap-prof".into())
        .spawn(move || {
            let mut seq = 0u32;
            loop {
                dump(&dir, seq);
                seq += 1;
                std::thread::sleep(Duration::from_secs(secs));
            }
        });
    if let Err(err) = spawned {
        eprintln!("heap profile: cannot spawn dump thread: {err}");
    }
}

fn dump(dir: &Path, seq: u32) {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let path = dir.join(format!("heap-{seq:04}-{now}.prof"));
    let Ok(c_path) = CString::new(path.as_os_str().as_encoded_bytes()) else {
        return;
    };
    let mut ptr: *const c_char = c_path.as_ptr();
    // SAFETY: "prof.dump" takes a `const char *` file name as its new value;
    // `c_path` outlives the call.
    let rc = unsafe {
        tikv_jemalloc_sys::mallctl(
            c"prof.dump".as_ptr(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut ptr as *mut *const c_char as *mut c_void,
            std::mem::size_of::<*const c_char>(),
        )
    };
    if rc == 0 {
        tracing::info!(target: "n42::mem", path = %path.display(), "N42_HEAP_PROFILE dumped");
    } else {
        tracing::warn!(target: "n42::mem", rc, "N42_HEAP_PROFILE dump failed (is prof:true set?)");
    }
}
