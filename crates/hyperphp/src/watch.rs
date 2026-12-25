//! The watch mode: the workers load the PHP code again when a file of the watched paths changes,
//! as `SIGHUP` does.

use std::{
    path::{Path, PathBuf},
    sync::mpsc,
    time::{Duration, Instant},
};

use notify::{EventKind, RecursiveMode, Watcher};
use schemars::JsonSchema;
use serde::Deserialize;

/// Changes closer than this make one reload: an editor writes a file in several steps, `git
/// checkout` many files.
const SETTLE: Duration = Duration::from_millis(200);

/// What changes in these directories does not reload: caches and logs the application writes,
/// which would reload it again and again.
pub const DEFAULT_IGNORE: &[&str] = &[
    ".git",
    ".idea",
    "node_modules",
    "var/cache",
    "var/log",
    "storage/framework",
    "storage/logs",
];

/// The `watch` section: the paths, or the paths and what to ignore in them.
#[derive(Debug, Clone, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WatchConfig {
    pub paths: Vec<PathBuf>,
    /// Directories (`var/cache`) whose changes do not reload, at any depth. [`DEFAULT_IGNORE`] when
    /// not given.
    pub ignore: Option<Vec<String>>,
}

/// Watches `config.paths` from a thread of its own, and calls `reload` after a change, until the
/// process exits.
pub fn start(config: &WatchConfig, reload: impl Fn() + Send + 'static) -> Result<(), String> {
    let (events, received) = mpsc::channel();
    let mut watcher = notify::recommended_watcher(events).map_err(|err| format!("cannot watch the files: {err}"))?;
    for path in &config.paths {
        watcher
            .watch(path, RecursiveMode::Recursive)
            .map_err(|err| format!("cannot watch {}: {err}", path.display()))?;
    }
    let ignore = config
        .ignore
        .clone()
        .unwrap_or_else(|| DEFAULT_IGNORE.iter().map(|&i| i.to_owned()).collect());
    let ignore = ignore
        .iter()
        .map(|fragment| {
            fragment
                .trim_matches('/')
                .split('/')
                .map(str::to_owned)
                .collect::<Vec<_>>()
        })
        .collect::<Vec<_>>();

    std::thread::Builder::new()
        .name("watch".into())
        .spawn(move || {
            // Lives as long as the thread: the watch stops when it is dropped.
            let _watcher = watcher;
            let relevant = |event: &notify::Event| {
                matches!(
                    event.kind,
                    EventKind::Create(_) | EventKind::Modify(_) | EventKind::Remove(_)
                ) && event.paths.iter().any(|path| !ignored(path, &ignore))
            };

            while let Ok(event) = received.recv() {
                let first = match event {
                    Ok(event) if relevant(&event) => event,
                    Ok(_) => continue,
                    Err(err) => {
                        tracing::warn!("cannot watch the files: {err}");
                        continue;
                    }
                };
                // Waits until the changes settle.
                let mut deadline = Instant::now() + SETTLE;
                loop {
                    match received.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
                        Ok(Ok(event)) if relevant(&event) => deadline = Instant::now() + SETTLE,
                        Ok(_) => {}
                        Err(mpsc::RecvTimeoutError::Timeout) => break,
                        Err(mpsc::RecvTimeoutError::Disconnected) => return,
                    }
                }
                let path = first.paths.first().map(|p| p.display().to_string()).unwrap_or_default();
                tracing::info!("{path} changed, reloading");
                reload();
            }
        })
        .map_err(|err| format!("cannot watch the files: {err}"))?;
    Ok(())
}

/// `path` has one of the `ignore` sequences of directories in it.
fn ignored(path: &Path, ignore: &[Vec<String>]) -> bool {
    let components = path
        .components()
        .map(|c| c.as_os_str().to_string_lossy().into_owned())
        .collect::<Vec<_>>();
    ignore.iter().any(|fragment| {
        !fragment.is_empty()
            && components
                .windows(fragment.len())
                .any(|window| window == fragment.as_slice())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ignores_caches() {
        let ignore = [vec!["var".to_owned(), "cache".to_owned()], vec![".git".to_owned()]];
        assert!(ignored(Path::new("/app/var/cache/dev/a.php"), &ignore));
        assert!(ignored(Path::new("/app/.git/index"), &ignore));
        assert!(!ignored(Path::new("/app/var/data.php"), &ignore));
        assert!(!ignored(Path::new("/app/src/cache/a.php"), &ignore));
    }
}
