//! Pictures decoded ahead of a drop: while files are dragged over the window, each is read and
//! decoded on a worker, so letting go of the button places it at once instead of starting then.
//! [`crate::file_cmds`]'s place takes a decode from here when the file, and the settings it is
//! imported with, are still the same; everything else imports as if this didn't exist.

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant, SystemTime};

use photocraft_io::{ImportOptions, ImportResult};
use photocraft_raster::Interrupt;

/// Files decoded ahead at once: a drag of many files places them one after another anyway.
const MAX_FILES: usize = 4;
/// The largest file read ahead.
const MAX_FILE_BYTES: u64 = 64 << 20;
/// The largest picture decoded ahead, in pixels (400 MB in memory).
const MAX_PIXELS: u64 = 100 << 20;
/// How long a decode waits to be used: several files dropped together are placed one by one,
/// each after the last one's Free Transform.
const KEEP: Duration = Duration::from_secs(60);
/// The formats decoded ahead: flat pictures, whose import has no question to ask.
const EXTENSIONS: [&str; 11] = ["jpg", "jpeg", "jpe", "jfif", "png", "webp", "bmp", "gif", "tga", "heic", "heif"];

/// What a file was when it was read.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Stamp(u64, Option<SystemTime>);

fn stamp(path: &Path) -> Option<Stamp> {
    let meta = std::fs::metadata(path).ok().filter(std::fs::Metadata::is_file)?;
    Some(Stamp(meta.len(), meta.modified().ok()))
}

/// A file's contents and what they decode to.
pub(crate) struct Decoded {
    pub(crate) bytes: Arc<Vec<u8>>,
    pub(crate) imported: ImportResult,
}

/// `None` until the worker ends; then what it made (`None`: it couldn't, import as usual).
type Slot = Arc<(Mutex<Option<Option<Decoded>>>, Condvar)>;

struct Entry {
    path: String,
    stamp: Stamp,
    opts: ImportOptions,
    since: Instant,
    slot: Slot,
    stop: Arc<AtomicBool>,
}

static ENTRIES: Mutex<Vec<Entry>> = Mutex::new(Vec::new());

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Starts decoding the pictures among `paths` (dragged over the window), with the settings `prefs`
/// give a place. Files already being decoded are left alone.
pub fn warm(paths: &[String], prefs: &crate::prefs::Preferences) {
    if cfg!(target_arch = "wasm32") {
        return;
    }
    let opts = crate::jobs::import_options(prefs);
    expire();
    for path in paths.iter().take(MAX_FILES) {
        let picture = Path::new(path).extension().is_some_and(|e| EXTENSIONS.iter().any(|x| e.eq_ignore_ascii_case(x)));
        let Some(stamp) = stamp(Path::new(path)).filter(|s| picture && s.0 <= MAX_FILE_BYTES) else { continue };
        let mut entries = lock(&ENTRIES);
        if entries.len() >= MAX_FILES || entries.iter().any(|e| e.path == *path && e.stamp == stamp && e.opts == opts) {
            continue;
        }
        let (slot, stop) = (Slot::default(), Arc::new(AtomicBool::new(false)));
        let (out, ctl, file) = (slot.clone(), stop.clone(), path.clone());
        let started = std::thread::Builder::new().name("drop-prefetch".into()).spawn(move || {
            // Answers however the worker ends, so a place never waits for one that died.
            struct Answer(Slot, Option<Decoded>);
            impl Drop for Answer {
                fn drop(&mut self) {
                    *lock(&self.0.0) = Some(self.1.take());
                    self.0.1.notify_all();
                }
            }
            let mut answer = Answer(out, None);
            answer.1 = decode(&file, &opts, &|| ctl.load(Ordering::Relaxed));
        });
        if started.is_ok() {
            entries.push(Entry { path: path.clone(), stamp, opts, since: Instant::now(), slot, stop });
        }
    }
}

fn decode(path: &str, opts: &ImportOptions, cancelled: &(dyn Fn() -> bool + Sync)) -> Option<Decoded> {
    let bytes = photocraft_format::read_file_limited(Path::new(path), MAX_FILE_BYTES).ok()?;
    let need = crate::memory_gate::place_need(&bytes, 4);
    // A picture that needs asking about, or a lot of memory, waits for the drop.
    crate::memory_gate::ensure("decode a dragged picture", need).ok()?;
    if crate::memory_gate::source_pixels(&bytes) > MAX_PIXELS || cancelled() {
        return None;
    }
    let name = crate::file_cmds::file_name(path);
    let imported = photocraft_io::import_with_options_and_interrupt(&name, &bytes, opts, &Interrupt::cancel_only(cancelled)).ok()?;
    Some(Decoded { bytes: Arc::new(bytes), imported })
}

/// The decode of `path` with `opts`, when one was started and the file hasn't changed since. Waits
/// for one still running (it started before this could have); `cancelled` ends the wait.
pub(crate) fn take(path: &str, opts: &ImportOptions, cancelled: &dyn Fn() -> bool) -> Option<Decoded> {
    let entry = {
        let mut entries = lock(&ENTRIES);
        let i = entries.iter().position(|e| e.path == path && e.opts == *opts)?;
        entries.remove(i)
    };
    if stamp(Path::new(path)) != Some(entry.stamp) {
        entry.stop.store(true, Ordering::Relaxed);
        return None;
    }
    let (state, ended) = &*entry.slot;
    let mut state = lock(state);
    loop {
        if let Some(done) = state.take() {
            return done;
        }
        if cancelled() {
            entry.stop.store(true, Ordering::Relaxed);
            return None;
        }
        state = ended.wait_timeout(state, Duration::from_millis(20)).unwrap_or_else(PoisonError::into_inner).0;
    }
}

/// The drag left the window without a drop: stop, and free what was decoded.
pub fn forget() {
    for e in lock(&ENTRIES).drain(..) {
        e.stop.store(true, Ordering::Relaxed);
    }
}

/// Frees what nothing used in [`KEEP`]. Cheap when there is nothing.
pub fn expire() {
    lock(&ENTRIES).retain(|e| {
        let keep = e.since.elapsed() < KEEP;
        if !keep {
            e.stop.store(true, Ordering::Relaxed);
        }
        keep
    });
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::Session;

    /// One test at a time: the decodes are the process's.
    fn alone() -> MutexGuard<'static, ()> {
        static LOCK: Mutex<()> = Mutex::new(());
        lock(&LOCK)
    }

    fn picture(name: &str, color: [f32; 3]) -> String {
        let mut s = crate::session();
        s.execute("file.new", json!({"width": 60, "height": 40})).unwrap();
        s.edit("colour", |doc, _| {
            let all = doc.bounds();
            doc.layers[0].surface_mut().unwrap().fill_rect(all, &[color[0], color[1], color[2], 1.0]);
            Ok(())
        })
        .unwrap();
        let bytes = photocraft_io::export(&s.active().unwrap().doc, "p.png", &Default::default()).unwrap().bytes;
        let path = std::env::temp_dir().join(format!("prefetch-{}-{name}", std::process::id()));
        std::fs::write(&path, bytes).unwrap();
        path.to_string_lossy().into_owned()
    }

    fn placed_pixel(s: &mut Session, path: &str) -> Vec<f32> {
        s.execute("file.placeEmbedded", json!({"path": path, "fast": true, "frame": false})).unwrap();
        let st = s.active().unwrap();
        st.doc.layer(st.active_layer.unwrap()).unwrap().surface().unwrap().pixel(50, 50)
    }

    fn page() -> Session {
        let mut s = crate::session();
        s.execute("file.new", json!({"width": 100, "height": 100})).unwrap();
        s
    }

    #[test]
    fn a_warmed_file_places_the_same_pixels_and_is_used_up() {
        let _alone = alone();
        let path = picture("same.png", [0.2, 0.4, 0.6]);
        let mut s = page();
        let cold = placed_pixel(&mut s, &path);
        warm(std::slice::from_ref(&path), s.prefs());
        assert_eq!(lock(&ENTRIES).len(), 1);
        assert_eq!(placed_pixel(&mut s, &path), cold);
        assert!(lock(&ENTRIES).is_empty(), "the place took it");
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn a_file_changed_after_the_hover_is_read_again() {
        let _alone = alone();
        let path = picture("changed.png", [1.0, 0.0, 0.0]);
        let mut s = page();
        warm(std::slice::from_ref(&path), s.prefs());
        let blue = picture("blue.png", [0.0, 0.0, 1.0]);
        let mut bytes = std::fs::read(&blue).unwrap();
        // Another size, so the change shows whatever the clock's resolution.
        bytes.extend([0; 7]);
        std::fs::write(&path, bytes).unwrap();
        let px = placed_pixel(&mut s, &path);
        assert!(px[2] > 0.9 && px[0] < 0.1, "{px:?}");
        for p in [path, blue] {
            let _ = std::fs::remove_file(p);
        }
    }

    #[test]
    fn leaving_the_window_frees_the_decodes_and_other_files_are_never_warmed() {
        let _alone = alone();
        let path = picture("left.png", [0.0, 1.0, 0.0]);
        let s = page();
        warm(&[path.clone(), "/nowhere/missing.png".into(), std::env::temp_dir().to_string_lossy().into_owned()], s.prefs());
        assert_eq!(lock(&ENTRIES).len(), 1);
        forget();
        assert!(lock(&ENTRIES).is_empty());
        let _ = std::fs::remove_file(path);
    }
}
