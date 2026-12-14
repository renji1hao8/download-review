use anyhow::{Context, Result};
use rusqlite::{Connection, OpenFlags, Row, params};
use serde::{Serialize, de::DeserializeOwned};
use std::{
    collections::{BTreeMap, HashMap},
    fs::{self, Metadata},
    os::windows::fs::MetadataExt,
    path::{Path, PathBuf},
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use winreg::{RegKey, enums::HKEY_CURRENT_USER};

pub const DOWNLOAD: &str = "下载";
pub const WECHAT: &str = "微信";
pub const REPARSE_POINT: u32 = 0x400;
pub type Roots = BTreeMap<PathBuf, &'static str>;
pub type Sample = (String, &'static str);
pub type Snapshot = HashMap<PathBuf, Sample>;

#[derive(Clone, Debug, Default)]
pub struct Item {
    pub path: PathBuf,
    pub sig: String,
    pub source: String,
    pub status: String,
    pub dest: String,
    pub name: String,
    pub rule: String,
    pub note: String,
    pub revision: i64,
    pub manual_dest: bool,
    pub export_pdf: bool,
    pub manual_format: bool,
    pub create_under: String,
}

impl Item {
    fn read(row: &Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            path: PathBuf::from(row.get::<_, String>("path")?),
            sig: row.get("sig")?,
            source: row.get("source")?,
            status: row.get("status")?,
            dest: row.get("dest")?,
            name: row.get("name")?,
            rule: row.get("rule")?,
            note: row.get("note")?,
            revision: row.get("revision")?,
            manual_dest: row.get("manual_dest")?,
            export_pdf: row.get("export_pdf")?,
            manual_format: row.get("manual_format")?,
            create_under: row.get("create_under")?,
        })
    }
}

#[derive(Clone, Debug)]
pub struct Approval {
    pub path: PathBuf,
    pub source: String,
    pub dest: PathBuf,
    pub output: String,
    pub pdf: bool,
    pub rule_key: String,
    pub profile_key: String,
    pub approved_at: f64,
    pub form: String,
    pub pattern: String,
    pub manual: bool,
}

pub fn open(path: &Path, readonly: bool) -> Result<Connection> {
    let db = if readonly {
        Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?
    } else {
        Connection::open(path)?
    };
    db.busy_timeout(Duration::from_secs(3))?;
    Ok(db)
}

pub fn init(db: &mut Connection, initial: &Snapshot, downloads: Option<&Path>) -> Result<()> {
    let tx = db.transaction()?;
    tx.execute_batch(
        "create table if not exists folders(path text primary key);
         create table if not exists prefs(key text primary key,value text);
         create table if not exists inbox(path text primary key,sig text,source text,status text,
            dest text default '',name text default '',rule text default '',note text default '',
            revision integer default 0);
         create table if not exists approvals(id integer primary key,path text not null,sig text not null,
            source text not null,dest text not null,output text not null,pdf integer not null,
            rule_key text not null,profile_key text not null,approved_at real not null,
            form text not null,pattern text not null,manual integer not null,unique(path,sig,dest,output));",
    )?;
    let columns: Vec<String> = tx
        .prepare("pragma table_info(inbox)")?
        .query_map([], |r| r.get(1))?
        .collect::<rusqlite::Result<_>>()?;
    for (name, sql) in [
        (
            "manual_dest",
            "alter table inbox add column manual_dest integer default 0",
        ),
        (
            "export_pdf",
            "alter table inbox add column export_pdf integer not null default 0",
        ),
        (
            "notified",
            "alter table inbox add column notified integer not null default 0",
        ),
        (
            "create_under",
            "alter table inbox add column create_under text not null default ''",
        ),
        (
            "manual_format",
            "alter table inbox add column manual_format integer not null default 0;
                           update inbox set manual_format=1 where export_pdf=1",
        ),
    ] {
        if !columns.iter().any(|c| c == name) {
            tx.execute_batch(sql)?;
        }
    }
    if !pref(&tx, "ready", 0_u8)?.eq(&1) {
        let mut legacy = HashMap::new();
        if has_table(&tx, "files")? {
            let mut query = tx.prepare("select name,sig,status,dest,note from files")?;
            for row in query.query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    (
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, String>(3)?,
                        r.get::<_, String>(4)?,
                    ),
                ))
            })? {
                let (name, details) = row?;
                legacy.insert(name, details);
            }
        }
        let mut insert = tx.prepare_cached(
            "insert or ignore into inbox(path,sig,source,status,dest,name,note) values(?,?,?,?,?,?,?)")?;
        for (path, (sig, kind)) in initial {
            let name = filename(path);
            let state = if *kind == DOWNLOAD && !legacy.is_empty() {
                "queued"
            } else {
                "old"
            };
            let saved = (path.parent() == downloads)
                .then(|| legacy.get(name))
                .flatten();
            let (status, dest, note) = match saved {
                Some((old_sig, status, dest, note))
                    if old_sig.split('/').skip(1).eq(sig.split('/').take(2)) =>
                {
                    (status.as_str(), dest.as_str(), note.as_str())
                }
                _ => (state, "", ""),
            };
            insert.execute(params![
                path_text(path),
                sig,
                kind,
                status,
                dest,
                name,
                note
            ])?;
        }
        set_pref(&tx, "ready", &1)?;
    }
    if pref(&tx, "approval_history_ready", 0_u8)? != 1 {
        let old = query_items(&tx, "where status='done' and export_pdf=1 and dest<>''")?;
        let profile = pref(&tx, "profile", BTreeMap::new())?;
        for item in old {
            let output = Path::new(&item.name).with_extension("pdf");
            let saved = Path::new(&item.dest).join(&output);
            let time = saved
                .metadata()
                .and_then(|m| m.modified())
                .map_or(0.0, unix_time);
            record(&tx, &item, &saved, &profile, time, true)?;
        }
        set_pref(&tx, "approval_history_ready", &1)?;
    }
    tx.commit()?;
    Ok(())
}

fn has_table(db: &Connection, name: &str) -> Result<bool> {
    Ok(db.query_row(
        "select exists(select 1 from sqlite_master where name=?)",
        [name],
        |row| row.get(0),
    )?)
}

pub fn pref<T: DeserializeOwned>(db: &Connection, key: &str, default: T) -> Result<T> {
    let mut query = db.prepare_cached("select value from prefs where key=?")?;
    let mut rows = query.query([key])?;
    match rows.next()? {
        Some(value) => Ok(serde_json::from_str(&value.get::<_, String>(0)?)?),
        None => Ok(default),
    }
}

pub fn set_pref<T: Serialize>(db: &Connection, key: &str, value: &T) -> Result<()> {
    db.execute(
        "insert or replace into prefs values(?,?)",
        params![key, serde_json::to_string(value)?],
    )?;
    Ok(())
}

fn query_items(db: &Connection, clause: &str) -> Result<Vec<Item>> {
    Ok(db
        .prepare(&format!("select * from inbox {clause}"))?
        .query_map([], Item::read)?
        .collect::<rusqlite::Result<_>>()?)
}

pub fn pending(db: &Connection) -> Result<Vec<Item>> {
    query_items(
        db,
        "where status in ('queued','review') order by rowid desc",
    )
}

pub fn saved_item(db: &Connection, path: &Path, sig: &str) -> Result<Option<Item>> {
    let mut query = db.prepare_cached("select * from inbox where path=? and sig=?")?;
    let mut rows = query.query(params![path_text(path), sig])?;
    Ok(rows.next()?.map(Item::read).transpose()?)
}

pub fn catalog(db: &Connection) -> Result<Vec<PathBuf>> {
    use std::collections::BTreeSet;
    let mut query = db.prepare_cached("select path from folders")?;
    let mut dirs = query
        .query_map([], |r| r.get::<_, String>(0))?
        .map(|r| r.map(PathBuf::from))
        .collect::<rusqlite::Result<BTreeSet<_>>>()?;
    let base = courses_root();
    if base.is_dir() {
        for first in subdirs(&base) {
            if ["大一", "大二", "大三", "大四"]
                .iter()
                .any(|p| filename(&first).starts_with(p))
            {
                dirs.extend(subdirs(&first));
            }
            dirs.insert(first);
        }
        dirs.insert(base);
    }
    Ok(dirs.into_iter().filter(|p| p.is_dir()).collect())
}

pub fn history(db: &Connection) -> Result<Vec<Approval>> {
    if !has_table(db, "approvals")? {
        return Ok(Vec::new());
    }
    let mut query =
        db.prepare_cached("select * from approvals order by approved_at desc,id desc")?;
    Ok(query
        .query_map([], |r| {
            Ok(Approval {
                path: PathBuf::from(r.get::<_, String>("path")?),
                source: r.get("source")?,
                dest: PathBuf::from(r.get::<_, String>("dest")?),
                output: r.get("output")?,
                pdf: r.get("pdf")?,
                rule_key: r.get("rule_key")?,
                profile_key: r.get("profile_key")?,
                approved_at: r.get("approved_at")?,
                form: r.get("form")?,
                pattern: r.get("pattern")?,
                manual: r.get("manual")?,
            })
        })?
        .collect::<rusqlite::Result<_>>()?)
}

pub fn record(
    db: &Connection,
    item: &Item,
    output: &Path,
    profile: &BTreeMap<String, String>,
    time: f64,
    legacy: bool,
) -> Result<()> {
    use crate::rules::{approved_pattern, key, template};
    let form = template(&item.rule).unwrap_or_default();
    let pattern = approved_pattern(&form, profile, stem(output));
    let profile_key = if legacy { String::new() } else { key(profile)? };
    db.execute(
        "insert or ignore into approvals(path,sig,source,dest,output,pdf,rule_key,profile_key,approved_at,
          form,pattern,manual) values(?,?,?,?,?,?,?,?,?,?,?,?)",
        params![path_text(&item.path), item.sig, item.source, path_text(output.parent().context("缺少输出目录")?),
          filename(output), item.export_pdf, key(&item.rule.trim())?, profile_key, time, form, pattern, item.manual_dest],
    )?;
    Ok(())
}

pub fn unix_time(time: SystemTime) -> f64 {
    time.duration_since(UNIX_EPOCH)
        .map_or(0.0, |d| d.as_secs_f64())
}

pub fn path_text(path: &Path) -> &str {
    path.to_str().unwrap_or_default()
}
pub fn filename(path: &Path) -> &str {
    path.file_name()
        .and_then(|s| s.to_str())
        .unwrap_or_default()
}
pub fn stem(path: &Path) -> &str {
    path.file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or_default()
}
pub fn suffix(path: &Path) -> &str {
    let name = filename(path);
    path.extension()
        .and_then(|s| s.to_str())
        .map_or("", |s| &name[name.len() - s.len() - 1..])
}

pub fn stamp(meta: &Metadata) -> String {
    let ns = |t| (i128::from(t) - 116_444_736_000_000_000) * 100;
    format!(
        "{}/{}/{}",
        meta.len(),
        ns(meta.last_write_time()),
        ns(meta.creation_time())
    )
}

fn subdirs(path: &Path) -> impl Iterator<Item = PathBuf> {
    fs::read_dir(path)
        .into_iter()
        .flatten()
        .filter_map(std::result::Result::ok)
        .map(|entry| entry.path())
        .filter(|p| p.is_dir())
}

fn user_home() -> PathBuf {
    std::env::var_os("USERPROFILE")
        .map(PathBuf::from)
        .unwrap_or_default()
}

fn shell_folder(name: &str) -> Option<PathBuf> {
    RegKey::predef(HKEY_CURRENT_USER)
        .open_subkey(r"Software\Microsoft\Windows\CurrentVersion\Explorer\Shell Folders")
        .ok()?
        .get_value::<String, _>(name)
        .ok()
        .map(PathBuf::from)
}

pub fn courses_root() -> PathBuf {
    std::env::var_os("DOWNLOAD_REVIEW_COURSES")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .or_else(|| {
            let root = crate::app_dir().ok()?;
            let value = fs::read_to_string(root.join("courses-root.txt")).ok()?;
            let path = PathBuf::from(value.trim());
            path.is_absolute().then_some(path)
        })
        .unwrap_or_else(|| {
            shell_folder("Personal")
                .unwrap_or_else(|| user_home().join("Documents"))
                .join("课程归档")
        })
}

pub fn roots(extra: &[PathBuf]) -> Roots {
    let mut roots = Roots::new();
    if let Some(root) = std::env::var_os("DOWNLOAD_REVIEW_INBOX") {
        roots.insert(root.into(), DOWNLOAD);
        roots.extend(extra.iter().cloned().map(|path| (path, WECHAT)));
        return roots;
    }
    let user = user_home();
    let download = shell_folder("{374DE290-123F-4565-9164-39C4925E467B}")
        .unwrap_or_else(|| user.join("Downloads"));
    roots.insert(download, DOWNLOAD);
    let documents = shell_folder("Personal").unwrap_or_else(|| user.join("Documents"));
    for base in [&documents, &user.join("Documents"), &user] {
        for (folder, child) in [
            ("xwechat_files", r"msg\file"),
            ("WeChat Files", r"FileStorage\File"),
        ] {
            for account in subdirs(&base.join(folder)) {
                let inbox = account.join(child);
                if inbox.is_dir() {
                    roots.insert(inbox, WECHAT);
                }
            }
        }
    }
    roots.extend(extra.iter().cloned().map(|p| (p, WECHAT)));
    roots
}

pub fn snapshot(roots: &Roots) -> Snapshot {
    let mut items = Snapshot::new();
    for (root, kind) in roots {
        items.extend(snapshot_dir(root, kind));
    }
    items
}

pub fn visible_entry(path: &Path) -> bool {
    let name = filename(path);
    !name.is_empty() && !name.starts_with('.') && !name.starts_with("~$")
}

fn sample(path: &Path, metadata: &Metadata, kind: &'static str) -> Option<Sample> {
    let extension = suffix(path).to_ascii_lowercase();
    (metadata.is_file()
        && metadata.file_attributes() & REPARSE_POINT == 0
        && visible_entry(path)
        && !matches!(
            extension.as_str(),
            ".crdownload" | ".part" | ".partial" | ".tmp" | ".download" | ".aria2"
        ))
    .then(|| (stamp(metadata), kind))
}

pub fn sample_file(path: &Path, kind: &'static str) -> Option<Sample> {
    sample(path, &path.symlink_metadata().ok()?, kind)
}

pub fn snapshot_dir(root: &Path, kind: &'static str) -> Snapshot {
    let mut items = Snapshot::new();
    let mut todo = vec![root.to_owned()];
    while let Some(dir) = todo.pop() {
        for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
            let path = entry.path();
            if !visible_entry(&path) {
                continue;
            }
            let Ok(meta) = entry.metadata() else { continue };
            if meta.is_dir() && kind == WECHAT && meta.file_attributes() & REPARSE_POINT == 0 {
                todo.push(path);
            } else if let Some(value) = sample(&path, &meta, kind) {
                items.insert(path, value);
            }
        }
    }
    items
}

pub fn sync_changes(
    db: &mut Connection,
    stable: &Snapshot,
    removed_paths: &[PathBuf],
    inventory: Option<&Snapshot>,
) -> Result<usize> {
    let tx = db.transaction()?;
    let changed = {
        let mut removed = tx.prepare_cached("delete from inbox where path=?")?;
        let mut arrived = tx.prepare_cached(
            "insert or replace into inbox(path,sig,source,status,name)
             select ?1,?2,?3,'queued',?4
             where not exists(select 1 from inbox where path=?1 and sig=?2)",
        )?;
        let mut count = 0;
        if let Some(inventory) = inventory {
            let mut query = tx.prepare_cached("select path from inbox")?;
            let known = query
                .query_map([], |r| r.get::<_, String>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            for path in &known {
                let path = Path::new(path);
                if !inventory.contains_key(path) && is_missing_file(path) {
                    count += removed.execute([path_text(path)])?;
                }
            }
        }
        for path in removed_paths {
            if is_missing_file(path) {
                count += removed.execute([path_text(path)])?;
            }
        }
        for (path, sample) in stable {
            if path.is_file() {
                count += arrived.execute(params![
                    path_text(path),
                    sample.0,
                    sample.1,
                    filename(path)
                ])?;
            }
        }
        count
    };
    tx.commit()?;
    Ok(changed)
}

fn is_missing_file(path: &Path) -> bool {
    match path.metadata() {
        Ok(metadata) => !metadata.is_file(),
        Err(error) => matches!(
            error.kind(),
            std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
        ),
    }
}
