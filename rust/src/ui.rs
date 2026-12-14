#[path = "web_host.rs"]
mod host;
pub use host::run;

use anyhow::{Context as _, Result, ensure};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use rusqlite::{Connection, params};
use std::{
    collections::VecDeque,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        mpsc::{self, Receiver, Sender},
    },
    time::{Duration, Instant, SystemTime},
};
use winit::window::Window;

use crate::{
    desktop::{self, Action, Instance, Tray, Wake},
    files, model,
    monitor::{Monitor, Update},
    rules::{self, Draft, Plan, Profile},
    store::{self, Approval, Item, Roots, filename, path_text, stem, suffix},
};

#[derive(Clone, Debug, PartialEq, Eq)]
struct Key {
    path: PathBuf,
    sig: String,
    revision: i64,
}

impl From<&Item> for Key {
    fn from(item: &Item) -> Self {
        Self {
            path: item.path.clone(),
            sig: item.sig.clone(),
            revision: item.revision,
        }
    }
}

type FileKey = (PathBuf, String);
type Catalog = Arc<Mutex<Option<(Instant, Vec<PathBuf>)>>>;

enum Job {
    Prepared(Item, Result<Draft>),
    Suggested(Item, Result<Plan>, Option<Plan>),
    Output(Item, Result<PathBuf>),
    Preview(FileKey, Result<DisplayPreview>),
}

struct Edit {
    item: Item,
    stem: String,
    dest: String,
    changed: Option<Instant>,
}

impl Edit {
    fn new(mut item: Item) -> Self {
        if item.manual_dest {
            item.create_under = files::manual_parent(Path::new(&item.dest))
                .ok()
                .flatten()
                .as_deref()
                .map_or("", path_text)
                .to_owned();
        }
        let name = if item.name.is_empty() {
            filename(&item.path)
        } else {
            &item.name
        };
        let displayed = stem(Path::new(name));
        let stem = if displayed.is_empty() {
            name
        } else {
            displayed
        }
        .to_owned();
        let dest = item.dest.clone();
        Self {
            item,
            stem,
            dest,
            changed: None,
        }
    }

    fn set_dest(&mut self, value: String) {
        self.dest = value;
        self.destination_changed();
    }

    fn destination_changed(&mut self) {
        let value = self.dest.trim();
        let normalized = value
            .strip_prefix('"')
            .and_then(|v| v.strip_suffix('"'))
            .unwrap_or(value)
            .trim();
        if normalized != self.item.dest {
            self.item.dest = normalized.to_owned();
            self.item.manual_dest = true;
            self.item.create_under.clear();
            self.mark();
        }
    }

    fn mark(&mut self) {
        self.changed = Some(Instant::now());
    }

    fn active_suffix(&self) -> &str {
        if self.item.export_pdf {
            ".pdf"
        } else {
            suffix(&self.item.path)
        }
    }

    fn normalized_stem(&self) -> &str {
        let raw = self.stem.trim();
        let ext = self.active_suffix();
        if !ext.is_empty()
            && raw.len() > ext.len()
            && suffix(Path::new(raw)).eq_ignore_ascii_case(ext)
        {
            &raw[..raw.len() - ext.len()]
        } else {
            raw
        }
    }
}

#[derive(Clone)]
struct Settings {
    profile: Profile,
    extra: Vec<PathBuf>,
    theme: String,
    allow: bool,
    startup: bool,
}

enum DisplayPreview {
    Image { id: u64, png: Arc<Vec<u8>> },
    Text(String),
}

struct Review {
    home: PathBuf,
    wake: Wake,
    db: Connection,
    access: bool,
    settings: Settings,
    settings_dialog: Option<Settings>,
    monitor: Monitor,
    updates: Receiver<Update>,
    actions: Receiver<Action>,
    jobs: Receiver<Job>,
    send_job: Sender<Job>,
    tray: Option<Tray>,
    _instance: Instance,
    roots: Roots,
    items: Vec<Item>,
    edit: Option<Edit>,
    history: Arc<Vec<Approval>>,
    recent: Vec<PathBuf>,
    catalog: Catalog,
    preparing: Option<Key>,
    modeling: Option<Key>,
    model_queue: VecDeque<(Item, Draft)>,
    working: bool,
    shown: bool,
    startup_deadline: Instant,
    quitting: bool,
    filter: &'static str,
    ready: bool,
    error: Option<String>,
    receipt: Option<(PathBuf, bool)>,
    alert_path: Option<PathBuf>,
    notify_due: bool,
    show_preview: bool,
    preview_job: Option<FileKey>,
    preview_serial: u64,
    previews: VecDeque<(FileKey, DisplayPreview)>,
}

impl Review {
    fn new(
        home: PathBuf,
        window: &Window,
        wake: Wake,
        instance: Instance,
        silent: bool,
    ) -> Result<Self> {
        let db = store::open(&home.join("review.sqlite3"), false)?;
        let access = std::env::var_os("DOWNLOAD_REVIEW_HOME").is_none();
        let mut settings = Settings {
            profile: Profile::new(),
            extra: Vec::new(),
            theme: "system".into(),
            allow: false,
            startup: access && desktop::startup_enabled(),
        };
        if db.query_row(
            "select exists(select 1 from sqlite_master where name='prefs')",
            [],
            |r| r.get::<_, bool>(0),
        )? {
            settings.profile = store::pref(&db, "profile", Profile::new())?;
            settings.extra = store::pref(&db, "extra", Vec::new())?;
            settings.theme = store::pref(&db, "theme", "system".to_owned())?;
            settings.allow = store::pref(&db, "allow", false)?;
        }
        let (watch_tx, updates) = mpsc::channel();
        let monitor = Monitor::start(settings.extra.clone(), watch_tx, wake.clone());
        let (action_tx, actions) = mpsc::channel();
        instance.listen(wake.clone(), action_tx.clone());
        let tray = window.window_handle().ok().and_then(|handle| {
            let RawWindowHandle::Win32(handle) = handle.as_raw() else {
                return None;
            };
            Tray::new(
                handle.hwnd.get() as _,
                &home.join("下载归档助手.ico"),
                action_tx,
                wake.clone(),
            )
            .ok()
        });
        let (send_job, jobs) = mpsc::channel();
        Ok(Self {
            home,
            wake,
            db,
            access,
            settings,
            settings_dialog: None,
            monitor,
            updates,
            actions,
            jobs,
            send_job,
            tray,
            _instance: instance,
            roots: Roots::new(),
            items: Vec::new(),
            edit: None,
            history: Arc::new(Vec::new()),
            recent: Vec::new(),
            catalog: Arc::new(Mutex::new(None)),
            preparing: None,
            modeling: None,
            model_queue: VecDeque::new(),
            working: false,
            shown: !silent,
            startup_deadline: Instant::now() + Duration::from_secs(4),
            quitting: false,
            filter: "",
            ready: false,
            error: None,
            receipt: None,
            alert_path: None,
            notify_due: false,
            show_preview: false,
            preview_job: None,
            preview_serial: 0,
            previews: VecDeque::new(),
        })
    }

    fn work(&self, work: impl FnOnce() -> Job + Send + 'static) {
        let tx = self.send_job.clone();
        let wake = self.wake.clone();
        std::thread::spawn(move || {
            let _ = tx.send(work());
            wake();
        });
    }

    fn load_history(&mut self) -> Result<()> {
        self.history = Arc::new(store::history(&self.db)?);
        self.recent = rules::recent(&self.history, 5);
        Ok(())
    }

    fn refresh(&mut self) -> Result<()> {
        if !self.ready {
            return Ok(());
        }
        self.items = store::pending(&self.db)?;
        self.notify_due = true;
        let visible = self
            .items
            .iter()
            .filter(|row| self.filter.is_empty() || row.source == self.filter);
        let selected = self.edit.as_ref().map(|edit| &edit.item.path);
        let next = visible
            .clone()
            .find(|row| selected == Some(&row.path))
            .or_else(|| visible.into_iter().next());
        let replace = match (&self.edit, next) {
            (None, None) => false,
            (Some(edit), Some(next))
                if edit.item.path == next.path && edit.item.sig == next.sig =>
            {
                edit.changed.is_none()
                    && (edit.item.status != next.status || edit.item.revision != next.revision)
            }
            _ => true,
        };
        if replace {
            let same = self
                .edit
                .as_ref()
                .zip(next)
                .is_some_and(|(edit, next)| edit.item.path == next.path);
            self.edit = next.cloned().map(Edit::new);
            if !same {
                self.show_preview = false;
            }
        }
        if let Some(tray) = &self.tray {
            tray.count(self.items.len());
        }
        Ok(())
    }

    fn select(&mut self, path: &Path) -> Result<()> {
        self.flush()?;
        if let Some(selected) = self.items.iter().find(|row| row.path == path) {
            self.edit = Some(Edit::new(selected.clone()));
            self.show_preview = false;
            self.error = None;
        }
        Ok(())
    }

    fn flush(&mut self) -> Result<()> {
        let Some(edit) = &mut self.edit else {
            return Ok(());
        };
        if edit.changed.is_none() {
            return Ok(());
        }
        if edit.item.manual_dest && edit.item.create_under.is_empty() {
            edit.item.create_under = files::manual_parent(Path::new(&edit.item.dest))
                .ok()
                .flatten()
                .as_deref()
                .map_or("", path_text)
                .to_owned();
        }
        let item = &edit.item;
        let name = format!("{}{}", edit.normalized_stem(), suffix(&item.path));
        let note = "已修改。请核对后批准，或重新生成建议。";
        let count = self.db.execute(
            "update inbox set dest=?,name=?,rule=?,export_pdf=?,manual_dest=?,manual_format=?,create_under=?,
             status='review',revision=revision+1,note=? where path=? and sig=? and revision=?",
            params![item.dest, name, item.rule, item.export_pdf, item.manual_dest, item.manual_format,
                item.create_under, note, path_text(&item.path), item.sig, item.revision])?;
        edit.changed = None;
        ensure!(count == 1, "文件或建议已变化，请重新打开这条审批。");
        edit.item.status = "review".into();
        edit.item.note = note.into();
        edit.item.name = name;
        edit.item.revision += 1;
        if let Some(cached) = self.items.iter_mut().find(|row| row.path == edit.item.path) {
            *cached = edit.item.clone();
        }
        Ok(())
    }

    fn on_monitor(&mut self, update: Update) -> Result<()> {
        match update {
            Update::Baseline {
                roots,
                files,
                initial,
            } => {
                self.roots = roots;
                if initial {
                    let download = self
                        .roots
                        .iter()
                        .find(|(_, kind)| **kind == store::DOWNLOAD)
                        .map(|(p, _)| p.as_path());
                    store::init(&mut self.db, &files, download)?;
                    self.ready = true;
                    self.load_history()?;
                    self.refresh()?;
                } else if !files.is_empty() {
                    let tx = self.db.transaction()?;
                    for (path, (sig, kind)) in files {
                        tx.execute("insert or ignore into inbox(path,sig,source,status,name) values(?,?,?,'old',?)",
                            params![path_text(&path), sig, kind, filename(&path)])?;
                    }
                    tx.commit()?;
                }
            }
            Update::Delta {
                stable,
                removed,
                inventory,
            } => {
                if self.ready
                    && store::sync_changes(&mut self.db, &stable, &removed, inventory.as_ref())? > 0
                {
                    self.refresh()?;
                }
            }
        }
        Ok(())
    }

    fn notify(&mut self, focused: bool) -> Result<()> {
        let pending = {
            let mut query = self.db.prepare_cached(
                "select path,sig,source from inbox where status in ('queued','review')
                and notified=0 order by rowid desc",
            )?;
            query
                .query_map([], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                    ))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?
        };
        let Some((first, _, kind)) = pending.first() else {
            self.notify_due = false;
            return Ok(());
        };
        if !self.shown
            || !focused
            || pending
                .iter()
                .any(|(_, _, kind)| !self.filter.is_empty() && kind != self.filter)
        {
            let message = if pending.len() == 1 {
                format!("{kind} · {}", filename(Path::new(first)))
            } else {
                "点击查看收件箱，核对文件名与归档位置。".into()
            };
            if !self.tray.as_ref().is_some_and(|tray| {
                tray.notify(&format!("{} 个新文件待审批", pending.len()), &message)
            }) {
                return Ok(());
            }
            self.alert_path = Some(PathBuf::from(first));
        }
        let tx = self.db.transaction()?;
        for (path, sig, _) in pending {
            tx.execute(
                "update inbox set notified=1 where path=? and sig=?",
                params![path, sig],
            )?;
        }
        tx.commit()?;
        self.notify_due = false;
        Ok(())
    }

    fn schedule(&mut self) {
        if !self.ready || self.quitting {
            return;
        }
        let pending: Vec<Key> = self
            .items
            .iter()
            .filter(|row| row.status == "queued")
            .map(Key::from)
            .collect();
        self.model_queue
            .retain(|(row, _)| pending.contains(&Key::from(row)));
        if self.modeling.is_none() {
            if let Some((row, draft)) = self.model_queue.pop_front() {
                self.modeling = Some(Key::from(&row));
                self.work(move || {
                    let (result, fallback) = match model::ask(&draft.context) {
                        Ok(answer) => {
                            let fallback = copy_plan(&draft.plan);
                            (draft.resolve(&row, Some(answer)), Some(fallback))
                        }
                        Err(error) => (Err(error), Some(draft.plan)),
                    };
                    Job::Suggested(row, result, fallback)
                });
            }
        }
        if self.preparing.is_some() {
            return;
        }
        let current = self.edit.as_ref().map(|e| &e.item.path);
        let candidate = self
            .items
            .iter()
            .filter(|row| row.status == "queued")
            .filter(|row| {
                let key = Key::from(*row);
                self.modeling.as_ref() != Some(&key)
                    && !self
                        .model_queue
                        .iter()
                        .any(|(queued, _)| Key::from(queued) == key)
                    && !self
                        .edit
                        .as_ref()
                        .is_some_and(|e| row.path == e.item.path && e.changed.is_some())
            })
            .min_by_key(|row| (Some(&row.path) != current, std::cmp::Reverse(row.revision)));
        let Some(row) = candidate.cloned() else {
            return;
        };
        self.preparing = Some(Key::from(&row));
        let profile = self.settings.profile.clone();
        let allow = self.settings.allow;
        let history = self.history.clone();
        let catalog = self.catalog.clone();
        let home = self.home.clone();
        self.work(move || {
            let result = (|| {
                let mut state = catalog
                    .lock()
                    .map_err(|_| anyhow::anyhow!("目录缓存异常"))?;
                if state
                    .as_ref()
                    .is_none_or(|(when, _)| when.elapsed() > Duration::from_secs(30))
                {
                    let db = store::open(&home.join("review.sqlite3"), true)?;
                    *state = Some((Instant::now(), store::catalog(&db)?));
                }
                let dirs = state
                    .as_ref()
                    .map(|(_, dirs)| dirs.clone())
                    .unwrap_or_default();
                drop(state);
                rules::prepare(&row, &dirs, &profile, allow, &history)
            })();
            Job::Prepared(row, result)
        });
    }

    fn apply_plan(&mut self, row: &Item, plan: Plan) -> Result<()> {
        if self
            .edit
            .as_ref()
            .is_some_and(|edit| edit.item.path == row.path && edit.changed.is_some())
        {
            self.flush()?;
        }
        let changed = self.db.execute(
            "update inbox set dest=case when manual_dest=0 then ? else dest end,
             create_under=case when manual_dest=0 then ? else create_under end,
             export_pdf=case when manual_format=0 then coalesce(?,export_pdf) else export_pdf end,
             name=?,note=?,status='review' where path=? and sig=? and revision=? and status='queued'",
            params![plan.directory, plan.create_under, plan.pdf, plan.name, plan.note, path_text(&row.path), row.sig, row.revision])?;
        if changed > 0 {
            self.refresh()?;
        }
        Ok(())
    }

    fn on_job(&mut self, job: Job) -> Result<()> {
        match job {
            Job::Prepared(row, result) => {
                self.preparing = None;
                match result {
                    Ok(draft) if draft.complete() => self.apply_plan(&row, draft.plan)?,
                    Ok(mut draft) if draft.only_manual(&row) => {
                        draft.plan.note =
                            "文件名里缺少可判断的归档线索。请查看预览并选择归档位置。".into();
                        self.apply_plan(&row, draft.plan)?;
                    }
                    Ok(draft) => self.model_queue.push_back((row, draft)),
                    Err(err) => {
                        let plan = fallback_plan(&row, err);
                        self.apply_plan(&row, plan)?;
                    }
                }
            }
            Job::Suggested(row, result, fallback) => {
                self.modeling = None;
                let plan = result.unwrap_or_else(|error| {
                    let mut plan = fallback.unwrap_or_else(|| fallback_plan(&row, &error));
                    plan.note = format!("{error} 可手动填写或重新生成。");
                    plan
                });
                self.apply_plan(&row, plan)?;
            }
            Job::Output(item, result) => {
                self.working = false;
                match result {
                    Ok(path) => {
                        self.receipt = Some((path.clone(), item.export_pdf));
                        let tx = self.db.transaction()?;
                        store::record(
                            &tx,
                            &item,
                            &path,
                            &self.settings.profile,
                            store::unix_time(SystemTime::now()),
                            false,
                        )?;
                        tx.execute(
                            "insert or ignore into folders values(?)",
                            [path_text(path.parent().context("缺少归档目录")?)],
                        )?;
                        if item.export_pdf {
                            tx.execute(
                                "update inbox set status='done' where path=? and sig=?",
                                params![path_text(&item.path), item.sig],
                            )?;
                        } else {
                            tx.execute(
                                "delete from inbox where path=? and sig=?",
                                params![path_text(&item.path), item.sig],
                            )?;
                        }
                        tx.commit()?;
                        if let Ok(mut cache) = self.catalog.lock() {
                            *cache = None;
                        }
                        self.load_history()?;
                        self.refresh()?;
                    }
                    Err(err) => self.error = Some(format!("操作未完成。{err}")),
                }
            }
            Job::Preview(key, result) => {
                self.preview_job = None;
                let display = result
                    .unwrap_or_else(|error| DisplayPreview::Text(format!("无法预览。{error}")));
                self.previews.push_front((key, display));
                self.previews.truncate(3);
            }
        }
        Ok(())
    }

    fn preview_key(&self) -> Option<FileKey> {
        let row = &self.edit.as_ref()?.item;
        Some((row.path.clone(), row.sig.clone()))
    }

    fn preview_for(&self, key: &FileKey) -> Option<&DisplayPreview> {
        self.previews
            .iter()
            .find_map(|(known, display)| (known == key).then_some(display))
    }

    fn prepare_preview(&mut self) {
        if !self.shown || self.preview_job.is_some() {
            return;
        }
        let Some(key) = self.preview_key() else {
            return;
        };
        if self.preview_for(&key).is_none() && (self.show_preview || files::image_file(&key.0)) {
            self.preview_job = Some(key.clone());
            self.preview_serial += 1;
            let id = self.preview_serial;
            self.work(move || {
                let result = host::picture(id, &key);
                Job::Preview(key, result)
            });
        }
    }

    fn retry(&mut self) -> Result<()> {
        self.flush()?;
        let Some(edit) = &self.edit else {
            return Ok(());
        };
        let item = &edit.item;
        self.db.execute(
            "update inbox set status='queued',revision=revision+1 where path=? and sig=?",
            params![path_text(&item.path), item.sig],
        )?;
        self.refresh()
    }

    fn skip(&mut self) -> Result<()> {
        self.flush()?;
        let Some(edit) = &self.edit else {
            return Ok(());
        };
        self.db.execute(
            "update inbox set status='skip' where path=? and sig=?",
            params![path_text(&edit.item.path), edit.item.sig],
        )?;
        self.refresh()
    }

    fn approve(&mut self) -> Result<()> {
        self.flush()?;
        let Some(edit) = &mut self.edit else {
            return Ok(());
        };
        if edit.item.dest.is_empty() {
            if let Some(folder) = rfd::FileDialog::new()
                .set_title("选择归档位置")
                .pick_folder()
            {
                edit.set_dest(path_text(&folder).to_owned());
                self.flush()?;
            }
            return Ok(());
        }
        if edit.item.manual_dest {
            edit.item.create_under = files::manual_parent(Path::new(&edit.item.dest))?
                .as_deref()
                .map_or("", path_text)
                .to_owned();
        }
        let row = &edit.item;
        let name = edit.normalized_stem();
        ensure!(!name.is_empty(), "请填写提交文件名。");
        let output = format!("{name}{}", edit.active_suffix());
        files::validate_name(&output, &row.path, row.export_pdf)?;
        files::valid_destination(Path::new(&row.dest), &row.create_under)?;
        self.db.execute(
            "update inbox set status='review',revision=revision+1 where path=? and sig=?",
            params![path_text(&row.path), row.sig],
        )?;
        let item = row.clone();
        let roots = self.roots.clone();
        self.working = true;
        self.receipt = None;
        self.show_preview = false;
        self.refresh()?;
        self.work(move || {
            let result = files::output(
                &item.path,
                &item.sig,
                Path::new(&item.dest),
                &item.create_under,
                &output,
                item.export_pdf,
                &roots,
            );
            Job::Output(item, result)
        });
        Ok(())
    }

    fn reveal(&mut self, window: &Window) {
        self.shown = true;
        window.set_visible(true);
        window.set_minimized(false);
        window.focus_window();
    }

    fn action(&mut self, window: &Window, action: Action) -> Result<()> {
        match action {
            Action::Open => self.reveal(window),
            Action::Settings => {
                self.reveal(window);
                self.settings_dialog = Some(self.settings.clone());
            }
            Action::Notification => {
                self.reveal(window);
                self.filter = "";
                self.refresh()?;
                if let Some(path) = self.alert_path.clone() {
                    self.select(&path)?;
                }
            }
            Action::Quit => {
                self.flush()?;
                self.quitting = true;
                if self.working {
                    self.shown = false;
                    window.set_visible(false);
                }
            }
        }
        Ok(())
    }
}

fn copy_plan(source: &Plan) -> Plan {
    Plan {
        directory: source.directory.clone(),
        name: source.name.clone(),
        note: source.note.clone(),
        create_under: source.create_under.clone(),
        pdf: source.pdf,
    }
}

fn fallback_plan(item: &Item, err: impl std::fmt::Display) -> Plan {
    Plan {
        directory: String::new(),
        name: filename(&item.path).to_owned(),
        create_under: String::new(),
        pdf: None,
        note: format!("分析未完成。{err} 可手动填写或重新生成。"),
    }
}
