use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

static LOG_PATH: OnceLock<PathBuf> = OnceLock::new();
static LOG_WRITE: Mutex<()> = Mutex::new(());

pub fn init(directory: PathBuf) {
    if fs::create_dir_all(&directory).is_err()
        || LOG_PATH.set(directory.join("parallax.log")).is_err()
    {
        return;
    }

    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        log(&format!("{info}"));
        previous(info);
    }));
}

pub fn log(message: &str) {
    let Some(path) = LOG_PATH.get() else { return };
    let _guard = LOG_WRITE.lock().unwrap_or_else(|p| p.into_inner());
    if fs::metadata(path).is_ok_and(|m| m.len() > 1024 * 1024) {
        let backup = path.with_extension("log.1");
        let _ = fs::remove_file(&backup);
        let _ = fs::rename(path, &backup);
    }
    let mut options = OpenOptions::new();
    options.create(true).append(true);
    if let Ok(mut file) = options.open(path) {
        let time = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default();
        let _ = writeln!(
            file,
            "{}.{:03} {message}",
            time.as_secs(),
            time.subsec_millis()
        );
    }
}
