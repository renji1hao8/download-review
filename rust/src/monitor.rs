use crate::{
    desktop::Wake,
    store::{self, REPARSE_POINT, Roots, Snapshot, WECHAT},
};
use notify::{Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use std::{
    collections::{BTreeSet, HashMap},
    os::windows::fs::MetadataExt,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        mpsc::{self, RecvTimeoutError, Sender},
    },
    time::{Duration, Instant},
};

const BATCH_DELAY: Duration = Duration::from_millis(160);
const STABLE_FOR: Duration = Duration::from_millis(750);
const DISCOVER_EVERY: Duration = Duration::from_secs(60);
const RECONCILE_EVERY: Duration = Duration::from_secs(300);
const MAX_EVENT_PATHS: usize = 512;

enum Signal {
    Changed,
    Configure(Vec<PathBuf>),
    Stop,
}

pub enum Update {
    Baseline {
        roots: Roots,
        files: Snapshot,
        initial: bool,
    },
    Delta {
        stable: Snapshot,
        removed: Vec<PathBuf>,
        inventory: Option<Snapshot>,
    },
}

#[derive(Default)]
struct Changes {
    paths: BTreeSet<PathBuf>,
    rescan: bool,
    rearm: bool,
}

impl Changes {
    fn push(&mut self, event: notify::Result<Event>) -> bool {
        let empty = self.paths.is_empty() && !self.rescan;
        self.rearm |= event.is_err();
        if !self.rescan {
            match event {
                Ok(event) if !event.need_rescan() && !event.paths.is_empty() => {
                    self.paths.extend(event.paths);
                    self.rescan = self.paths.len() > MAX_EVENT_PATHS;
                }
                _ => self.rescan = true,
            }
            if self.rescan {
                self.paths.clear();
            }
        }
        empty
    }
}

#[derive(Default)]
struct Tracker {
    observed: Snapshot,
    pending: HashMap<PathBuf, Instant>,
}

impl Tracker {
    fn merge(
        &mut self,
        current: Snapshot,
        covers: impl Fn(&Path) -> bool,
        now: Instant,
        removed: &mut Vec<PathBuf>,
    ) {
        self.observed.retain(|path, _| {
            if covers(path) && !current.contains_key(path) {
                self.pending.remove(path);
                removed.push(path.clone());
                false
            } else {
                true
            }
        });
        for (path, sample) in current {
            if self.observed.get(&path) != Some(&sample) {
                self.pending.insert(path.clone(), now + STABLE_FOR);
                self.observed.insert(path, sample);
            }
        }
    }

    fn resample(&mut self, path: &Path, roots: &Roots, now: Instant, removed: &mut Vec<PathBuf>) {
        let Some((root, kind)) = root_for(path, roots) else {
            return;
        };
        if path == root {
            self.merge(
                store::snapshot_dir(root, kind),
                |item| item.starts_with(root),
                now,
                removed,
            );
            return;
        }
        let existing_subtree = kind == WECHAT
            && !self.observed.contains_key(path)
            && self
                .observed
                .keys()
                .any(|item| item != path && item.starts_with(path));
        let traversable = kind == WECHAT && valid_subtree(path, root);
        if traversable || existing_subtree {
            let current = if traversable {
                store::snapshot_dir(path, kind)
            } else {
                Snapshot::new()
            };
            self.merge(current, |item| item.starts_with(path), now, removed);
            return;
        }
        let value = probe(path, root, kind);
        if let Some(value) = value {
            if self.observed.get(path) != Some(&value) {
                self.observed.insert(path.to_owned(), value);
                self.pending.insert(path.to_owned(), now + STABLE_FOR);
            }
        } else if self.observed.remove(path).is_some() {
            self.pending.remove(path);
            removed.push(path.to_owned());
        }
    }

    fn settle(&mut self, roots: &Roots, now: Instant, removed: &mut Vec<PathBuf>) -> Snapshot {
        let due: Vec<_> = self
            .pending
            .iter()
            .filter(|(_, due)| **due <= now)
            .map(|(path, _)| path.clone())
            .collect();
        let mut stable = Snapshot::new();
        for path in due {
            self.pending.remove(&path);
            match root_for(&path, roots).and_then(|(root, kind)| probe(&path, root, kind)) {
                Some(value) if self.observed.get(&path) == Some(&value) => {
                    stable.insert(path, value);
                }
                Some(value) => {
                    self.observed.insert(path.clone(), value);
                    self.pending.insert(path, now + STABLE_FOR);
                }
                None => {
                    self.observed.remove(&path);
                    removed.push(path);
                }
            }
        }
        stable
    }
}

fn root_for<'a>(path: &Path, roots: &'a Roots) -> Option<(&'a Path, &'static str)> {
    roots.iter().rev().find_map(|(root, kind)| {
        (path == root
            || if *kind == WECHAT {
                path.starts_with(root)
            } else {
                path.parent() == Some(root)
            })
        .then_some((root.as_path(), *kind))
    })
}

fn valid_subtree(path: &Path, root: &Path) -> bool {
    path.ancestors()
        .take_while(|parent| *parent != root)
        .all(|part| {
            store::visible_entry(part)
                && part
                    .symlink_metadata()
                    .is_ok_and(|meta| meta.is_dir() && meta.file_attributes() & REPARSE_POINT == 0)
        })
}

fn probe(path: &Path, root: &Path, kind: &'static str) -> Option<store::Sample> {
    if path == root
        || !path
            .parent()
            .is_some_and(|parent| valid_subtree(parent, root))
    {
        return None;
    }
    store::sample_file(path, kind)
}

fn watch(
    watcher: &mut Option<RecommendedWatcher>,
    watched: &mut BTreeSet<PathBuf>,
    roots: &Roots,
) -> bool {
    let Some(watcher) = watcher else { return false };
    let desired: BTreeSet<_> = roots.keys().filter(|p| p.is_dir()).cloned().collect();
    for old in watched.difference(&desired) {
        let _ = watcher.unwatch(old);
    }
    watched.retain(|p| desired.contains(p));
    for path in &desired {
        if !watched.contains(path) {
            let mode = if roots[path] == WECHAT {
                RecursiveMode::Recursive
            } else {
                RecursiveMode::NonRecursive
            };
            if watcher.watch(path, mode).is_ok() {
                watched.insert(path.clone());
            }
        }
    }
    desired == *watched
}

pub struct Monitor(Sender<Signal>);

impl Monitor {
    pub fn start(extra: Vec<PathBuf>, output: Sender<Update>, wake: Wake) -> Self {
        let (send, recv) = mpsc::channel();
        let queued = Arc::new(Mutex::new(Changes::default()));
        let (callback, changed) = (queued.clone(), send.clone());
        std::thread::spawn(move || {
            let mut watcher = notify::recommended_watcher(move |event: notify::Result<Event>| {
                if event
                    .as_ref()
                    .is_ok_and(|event| matches!(event.kind, EventKind::Access(_)))
                {
                    return;
                }
                if let Ok(mut batch) = callback.lock()
                    && batch.push(event)
                {
                    let _ = changed.send(Signal::Changed);
                }
            })
            .ok();
            let mut extra = extra;
            let mut roots = store::roots(&extra);
            let mut watched = BTreeSet::new();
            let mut healthy = watch(&mut watcher, &mut watched, &roots);
            let initial = store::snapshot(&roots);
            let announce = |update| {
                if output.send(update).is_err() {
                    return false;
                }
                wake();
                true
            };
            if !announce(Update::Baseline {
                roots: roots.clone(),
                files: initial.clone(),
                initial: true,
            }) {
                return;
            }
            let mut tracker = Tracker::default();
            tracker.merge(initial.clone(), |_| true, Instant::now(), &mut Vec::new());
            if !announce(Update::Delta {
                stable: Snapshot::new(),
                removed: Vec::new(),
                inventory: Some(initial),
            }) {
                return;
            }
            let mut due = None;
            let mut discover = Instant::now() + DISCOVER_EVERY;
            let mut reconcile = Instant::now()
                + if healthy {
                    RECONCILE_EVERY
                } else {
                    DISCOVER_EVERY
                };
            loop {
                let deadline = tracker
                    .pending
                    .values()
                    .copied()
                    .chain(due)
                    .chain([discover, reconcile])
                    .min()
                    .unwrap_or(reconcile);
                let mut configured = false;
                match recv.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
                    Ok(Signal::Stop) | Err(RecvTimeoutError::Disconnected) => break,
                    Ok(Signal::Changed) => {
                        due.get_or_insert_with(|| Instant::now() + BATCH_DELAY);
                    }
                    Ok(Signal::Configure(new)) => {
                        extra = new;
                        configured = true;
                    }
                    Err(RecvTimeoutError::Timeout) => {}
                }
                let now = Instant::now();
                let mut removed = Vec::new();
                let mut inventory = None;
                if configured || now >= discover {
                    let updated = store::roots(&extra);
                    let count = watched.len();
                    healthy = watch(&mut watcher, &mut watched, &updated);
                    if watched.len() != count {
                        reconcile = now;
                    }
                    if updated != roots {
                        let added = updated
                            .iter()
                            .filter(|(path, _)| !roots.contains_key(*path))
                            .map(|(path, kind)| (path.clone(), *kind))
                            .collect();
                        let baseline = if configured {
                            store::snapshot(&added)
                        } else {
                            Snapshot::new()
                        };
                        tracker.observed.extend(baseline.clone());
                        roots = updated;
                        if !announce(Update::Baseline {
                            roots: roots.clone(),
                            files: baseline,
                            initial: false,
                        }) {
                            break;
                        }
                        reconcile = now;
                    }
                    if !healthy {
                        reconcile = reconcile.min(now + DISCOVER_EVERY);
                    }
                    discover = now + DISCOVER_EVERY;
                }
                if due.is_some_and(|due| due <= now) {
                    due = None;
                    if let Ok(mut shared) = queued.lock() {
                        let batch = std::mem::take(&mut *shared);
                        drop(shared);
                        if batch.rearm {
                            if let Some(watcher) = &mut watcher {
                                for path in &watched {
                                    let _ = watcher.unwatch(path);
                                }
                            }
                            watched.clear();
                            healthy = watch(&mut watcher, &mut watched, &roots);
                        }
                        if batch.rescan || batch.paths.iter().any(|p| root_for(p, &roots).is_none())
                        {
                            reconcile = now;
                        } else if now < reconcile {
                            for path in batch.paths {
                                tracker.resample(&path, &roots, now, &mut removed);
                            }
                        }
                    }
                }
                if now >= reconcile {
                    let snapshot = store::snapshot(&roots);
                    tracker.merge(snapshot.clone(), |_| true, now, &mut removed);
                    inventory = Some(snapshot);
                    reconcile = now
                        + if healthy {
                            RECONCILE_EVERY
                        } else {
                            DISCOVER_EVERY
                        };
                }
                let stable = tracker.settle(&roots, Instant::now(), &mut removed);
                if (!stable.is_empty() || !removed.is_empty() || inventory.is_some())
                    && !announce(Update::Delta {
                        stable,
                        removed,
                        inventory,
                    })
                {
                    break;
                }
            }
        });
        Self(send)
    }

    pub fn configure(&self, paths: Vec<PathBuf>) {
        let _ = self.0.send(Signal::Configure(paths));
    }
}

impl Drop for Monitor {
    fn drop(&mut self) {
        let _ = self.0.send(Signal::Stop);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn notification_resamples_only_the_named_path_and_waits_for_stability() -> anyhow::Result<()> {
        let temp = tempfile::tempdir()?;
        let first = temp.path().join("first.txt");
        let second = temp.path().join("second.txt");
        fs::write(&first, "1")?;
        fs::write(&second, "2")?;
        let roots = Roots::from([(temp.path().to_owned(), store::DOWNLOAD)]);
        let start = Instant::now();
        let mut tracker = Tracker::default();
        let mut removed = Vec::new();
        tracker.resample(&first, &roots, start, &mut removed);
        assert!(tracker.settle(&roots, start, &mut removed).is_empty());
        fs::write(&first, "123")?;
        tracker.resample(&first, &roots, start + BATCH_DELAY, &mut removed);
        assert!(
            tracker
                .settle(&roots, start + STABLE_FOR, &mut removed)
                .is_empty()
        );
        let stable = tracker.settle(&roots, start + BATCH_DELAY + STABLE_FOR, &mut removed);
        assert_eq!(stable.keys().collect::<Vec<_>>(), vec![&first]);
        assert!(!tracker.observed.contains_key(&second));
        Ok(())
    }

    #[test]
    fn moved_subtree_is_discovered_and_removed_without_touching_siblings() -> anyhow::Result<()> {
        let temp = tempfile::tempdir()?;
        let subtree = temp.path().join("微信月份");
        let file = subtree.join("图片.png");
        let other = temp.path().join("其他.txt");
        fs::create_dir(&subtree)?;
        fs::write(&file, "test")?;
        fs::write(&other, "test")?;
        let roots = Roots::from([(temp.path().to_owned(), WECHAT)]);
        let now = Instant::now();
        let mut tracker = Tracker::default();
        let mut removed = Vec::new();
        tracker.resample(&subtree, &roots, now, &mut removed);
        assert!(tracker.observed.contains_key(&file));
        assert!(!tracker.observed.contains_key(&other));
        fs::remove_file(&file)?;
        fs::remove_dir(&subtree)?;
        tracker.resample(&subtree, &roots, now, &mut removed);
        assert_eq!(removed, vec![file]);
        assert!(tracker.pending.is_empty());
        Ok(())
    }
}
