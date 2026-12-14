use anyhow::{Result, ensure};
use regex::Regex;
use serde::Serialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    path::{Path, PathBuf},
    sync::LazyLock,
    time::SystemTime,
};
use unicode_normalization::UnicodeNormalization;

use crate::{
    files::{child_folder, excerpt, validate_name, word_file},
    model::Answer,
    store::{Approval, Item, courses_root, filename, path_text, stamp, stem, suffix, unix_time},
};

pub type Profile = BTreeMap<String, String>;
const FIELD: &str = "学号|姓名|班级|专业|课程名称|课程名|作业批次|实验批次|批次|作业类型";
const NUMBER: &str = "[0-9一二三四五六七八九十百两]+";
const KIND: &str = "(?:实验报告|课程设计|上机作业|实验|作业|报告|练习|习题)";
const MAX_CANDIDATES: usize = 12;

macro_rules! regex {
    ($pattern:expr) => {{
        static RX: LazyLock<Regex> =
            LazyLock::new(|| Regex::new($pattern).expect("规则正则表达式"));
        &*RX
    }};
}

fn batch() -> &'static Regex {
    regex!(&format!(
        "第{NUMBER}(?:次|个|周|章|组)(?:{KIND})?|{KIND}[-_ ]*{NUMBER}"
    ))
}

fn normalized(text: &str) -> String {
    text.nfkc().flat_map(char::to_lowercase).collect()
}

fn title(text: &str) -> String {
    regex!(r"\s*\(\d+\)$")
        .replace(&normalized(text), "")
        .trim()
        .to_owned()
}

fn compact(text: &str) -> String {
    normalized(text)
        .chars()
        .filter(|c| c.is_alphanumeric())
        .collect()
}

fn family(name: &str, profile: &Profile) -> String {
    let mut name = title(name);
    if regex!(r"^(?:\d{6,}[\s_-]*[\u{3400}-\u{9fff}]{2,4}|[\u{3400}-\u{9fff}]{2,4}[\s_-]*\d{6,})$")
        .is_match(&name)
    {
        return String::new();
    }
    for value in profile.values().filter(|s| !s.is_empty()) {
        name = name.replace(&normalized(value), "");
    }
    let tail = regex!(&format!(
        "(?:{}|实验报告|上机作业|作业|练习|习题|报告|最终版|修订版|答案)$",
        batch().as_str()
    ));
    loop {
        let shorter = tail.replace(name.trim_end_matches([' ', '_', '-']), "");
        if shorter == name {
            break;
        }
        name = shorter.into_owned();
    }
    let name = compact(&name);
    let generic = regex!(
        r"(?i)学号|姓名|附件|新建|文档|文件|作业|实验报告|实验|报告|副本|下载|未命名|修订版|最终版|第[一二三四五六七八九十\d]+[次周章组个]|document|untitled|homework|assignment|attachment|report|copy|scan"
    );
    let signal = generic.replace_all(&name, "");
    if !regex!(r"\p{L}{2}").is_match(&signal)
        || ["课程", "答案", "模板", "扫描件", "截图", "图片", "个人"].contains(&name.as_str())
    {
        String::new()
    } else {
        name
    }
}

pub fn key(value: &impl Serialize) -> Result<String> {
    fn old_json(value: &Value) -> String {
        match value {
            Value::Array(values) => format!(
                "[{}]",
                values.iter().map(old_json).collect::<Vec<_>>().join(", ")
            ),
            Value::Object(values) => format!(
                "{{{}}}",
                values
                    .iter()
                    .map(|(k, v)| { format!("{}: {}", json!(k), old_json(v)) })
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            other => other.to_string(),
        }
    }
    let value = serde_json::to_value(value)?;
    Ok(format!("{:x}", Sha256::digest(old_json(&value).as_bytes())))
}

pub fn template(rule: &str) -> Option<String> {
    let rule: String = rule.trim().nfkc().collect();
    if rule.is_empty()
        || regex!("不要|不含|不得|禁止|例如|举例|至少|前缀|后缀|再加|附加|另加|加上|开头|末尾|或")
            .is_match(&rule)
    {
        return None;
    }
    let mut forms = Vec::new();
    let fields = regex!(FIELD);
    let form = regex!(&format!("^(?:{FIELD})(?:[ +_\\-－]*(?:{FIELD}))*$"));
    for clause in rule.split([',', '，', '。', ';', '；', '\n']) {
        let clause = regex!(r"^(?:请|统一|提交的?|文件名(?:称)?|文件|用|须|应|以|按|使用|格式|命名为?|为|是|[:： ])+")
            .replace(clause.trim(), "");
        let clause = regex!(r"(?:发送至邮箱|发送到邮箱|发至邮箱|发到邮箱|发送至|发至).*$")
            .replace(&clause, "");
        let clause = regex!(r"(?:的?格式)?(?:进行)?命名$").replace(&clause, "");
        let clause = clause
            .trim()
            .trim_matches(['「', '」', '『', '』', '“', '”', '"', '\''])
            .trim();
        let clause = regex!(r"(?i)\.(?:pdf|docx?)$").replace(clause, "");
        if form.is_match(&clause) {
            forms.push(clause.into_owned());
        } else if fields.is_match(&clause) {
            return None;
        }
    }
    if forms.len() != 1 {
        return None;
    }
    let form = forms.pop()?;
    (fields.find_iter(&form).count() > 1 || rule.contains("命名") || rule.contains("文件名"))
        .then_some(form)
}

pub fn approved_pattern(form: &str, profile: &Profile, output: &str) -> String {
    let fields = regex!(FIELD)
        .find_iter(form)
        .map(|m| m.as_str())
        .collect::<Vec<_>>();
    if fields.is_empty() {
        return String::new();
    }
    let values = fields
        .iter()
        .map(|k| {
            profile
                .get(*k)
                .filter(|s| !s.is_empty())
                .map(|s| regex::escape(s))
        })
        .collect::<Option<Vec<_>>>();
    let Some(values) = values else {
        return String::new();
    };
    let pattern =
        Regex::new(&format!("^{}$", values.join(r"([+\-－_ ·]*)"))).expect("字段均已转义");
    let Some(matched) = pattern.captures(output) else {
        return String::new();
    };
    let mut result = fields[0].to_owned();
    for (group, field) in fields.iter().enumerate().skip(1) {
        result.push_str(&matched[group]);
        result.push_str(field);
    }
    result
}

fn naming(
    rule: &str,
    values: &Profile,
    history: &[Approval],
    folder: Option<&Path>,
) -> Result<Option<String>> {
    let Some(form) = template(rule) else {
        return Ok(None);
    };
    let fields = regex!(FIELD);
    if fields
        .find_iter(&form)
        .any(|m| values.get(m.as_str()).is_none_or(|v| v.is_empty()))
    {
        return Ok(None);
    }
    let rule_key = key(&rule.trim())?;
    let format = history
        .iter()
        .find(|r| {
            Some(r.dest.as_path()) == folder
                && r.form == form
                && !r.pattern.is_empty()
                && r.rule_key == rule_key
        })
        .map_or(form.as_str(), |r| r.pattern.as_str());
    Ok(Some(
        fields
            .replace_all(format, |cap: &regex::Captures<'_>| {
                values.get(&cap[0]).cloned().unwrap_or_default()
            })
            .into_owned(),
    ))
}

pub fn recent(history: &[Approval], limit: usize) -> Vec<PathBuf> {
    let mut seen = HashSet::new();
    history
        .iter()
        .filter(|r| seen.insert(&r.dest) && r.dest.is_dir())
        .take(limit)
        .map(|r| r.dest.clone())
        .collect()
}

fn folder_match<'a>(
    name: &str,
    dirs: &[PathBuf],
    history: &'a [Approval],
    profile: &Profile,
) -> (Option<PathBuf>, Option<&'a Approval>, &'static str) {
    let identity = family(name, profile);
    if identity.is_empty() {
        return (None, None, "");
    }
    let known: HashSet<_> = dirs.iter().collect();
    let normalized_title = title(name);
    let current_batch = batch().find(&normalized_title).map(|m| m.as_str());
    let exact: Vec<_> = history
        .iter()
        .filter(|r| known.contains(&r.dest) && title(stem(&r.path)) == normalized_title)
        .collect();
    if let Some(first) = exact
        .first()
        .filter(|f| exact.iter().all(|r| r.dest == f.dest))
    {
        return (
            Some(first.dest.clone()),
            Some(first),
            "同名材料有已批准的归档记录",
        );
    }
    let related: Vec<_> = history
        .iter()
        .filter(|r| known.contains(&r.dest) && family(stem(&r.path), profile) == identity)
        .collect();
    let parents: BTreeSet<_> = related
        .iter()
        .map(|r| {
            if batch()
                .find(&title(filename(&r.dest)))
                .is_some_and(|m| Some(m.as_str()) != current_batch)
            {
                r.dest.parent().unwrap_or(&r.dest)
            } else {
                &r.dest
            }
        })
        .collect();
    let matches: Vec<_> = dirs
        .iter()
        .filter(|d| compact(filename(d)) == identity)
        .collect();
    if let Some(parent) = parents.first().filter(|p| {
        parents.len() == 1
            && (matches.is_empty()
                || related.iter().any(|r| r.manual)
                || matches.iter().all(|m| p.starts_with(m)))
    }) {
        let mut parent = parent.to_path_buf();
        if let Some(m) = current_batch.filter(|_| {
            related.iter().any(|r| {
                r.dest.parent() == Some(&parent) && batch().is_match(&title(filename(&r.dest)))
            })
        }) {
            parent.push(m);
        }
        return (Some(parent), None, "参考同类材料上次批准的目录");
    }
    if matches.len() == 1 && parents.is_empty() {
        return (
            Some(matches[0].clone()),
            None,
            "文件名中的课程与现有目录完全匹配",
        );
    }
    (None, None, "")
}

fn labeled_course(text: &str, dirs: &[PathBuf]) -> Option<PathBuf> {
    if !text.contains("课程") {
        return None;
    }
    let header = normalized(&text.chars().take(500).collect::<String>());
    let fields: Vec<_> = regex!(r"课程(?:名称|名)?\s*:\s*")
        .find_iter(&header)
        .map(|m| &header[m.end()..])
        .collect();
    let mut found = dirs.iter().filter(|p| {
        let name = normalized(filename(p));
        fields.iter().any(|value| {
            value.strip_prefix(&name).is_some_and(|tail| {
                tail.chars()
                    .next()
                    .is_none_or(|c| c.is_whitespace() || ",;。".contains(c))
            })
        })
    });
    let first = found.next()?;
    found.next().is_none().then(|| first.clone())
}

fn grams(text: &str) -> HashSet<(char, char)> {
    text.chars().zip(text.chars().skip(1)).collect()
}

fn shortlist(dirs: &[PathBuf], text: &str, history: &[Approval], source: &str) -> Vec<PathBuf> {
    if dirs.len() <= MAX_CANDIDATES {
        return dirs.to_owned();
    }
    let query = compact(text);
    let query_grams = grams(&query);
    let now = unix_time(SystemTime::now());
    let mut usage = HashMap::<&Path, f64>::new();
    for entry in history {
        let age_days = (now - entry.approved_at).max(0.0) / 86400.0;
        *usage.entry(&entry.dest).or_default() +=
            if source == entry.source { 1.25 } else { 1.0 } / (1.0 + age_days / 14.0);
    }
    let mut ordered = dirs
        .iter()
        .map(|dir| {
            let word = compact(filename(dir));
            let pairs = grams(&word);
            let overlap =
                query_grams.intersection(&pairs).count() as f64 / pairs.len().max(1) as f64;
            let age = dir
                .metadata()
                .and_then(|m| m.modified())
                .map_or(10000.0, |t| (now - unix_time(t)).max(0.0) / 86400.0);
            let frequency = usage
                .get(dir.as_path())
                .copied()
                .unwrap_or_default()
                .min(4.0);
            (
                dir,
                (
                    word.chars().count() > 1 && query.contains(&word),
                    overlap,
                    frequency + 0.25 / (1.0 + age / 7.0),
                ),
            )
        })
        .collect::<Vec<_>>();
    ordered.sort_by(|(_, a), (_, b)| {
        b.0.cmp(&a.0)
            .then(b.1.total_cmp(&a.1))
            .then(b.2.total_cmp(&a.2))
    });
    let root = courses_root();
    let base = root.as_path();
    let recent = recent(history, 3);
    let known: HashSet<&Path> = dirs.iter().map(PathBuf::as_path).collect();
    let mut seen = HashSet::new();
    ordered
        .iter()
        .take(4)
        .map(|(p, _)| p.as_path())
        .chain(std::iter::once(base))
        .chain(recent.iter().map(PathBuf::as_path))
        .chain(
            ordered
                .iter()
                .map(|(p, _)| p.as_path())
                .filter(|p| {
                    p.parent() == Some(base)
                        && regex!(r"^大[一二三四五][上下夏]$").is_match(filename(p))
                })
                .take(2),
        )
        .chain(ordered.iter().take(3).filter_map(|(p, _)| p.parent()))
        .chain(ordered.iter().map(|(p, _)| p.as_path()))
        .filter(|p| known.contains(p) && seen.insert(*p))
        .take(MAX_CANDIDATES)
        .map(Path::to_owned)
        .collect()
}

#[derive(Debug)]
pub struct Plan {
    pub directory: String,
    pub name: String,
    pub note: String,
    pub create_under: String,
    pub pdf: Option<bool>,
}

#[derive(Debug)]
pub struct Draft {
    pub plan: Plan,
    pub choices: Vec<PathBuf>,
    pub context: Value,
    pub known_stem: Option<String>,
}

impl Draft {
    pub fn complete(&self) -> bool {
        !self.plan.directory.is_empty() && self.known_stem.is_some()
    }

    pub fn only_manual(&self, item: &Item) -> bool {
        item.rule.trim().is_empty() && (self.choices.is_empty()
            || (crate::files::image_file(&item.path)
                && self.plan.directory.is_empty()
                && regex!(r"(?i)^(?:(?:img|dscn?|pxl|mvimg|screenshot|wx_camera)[ _-]*[0-9][0-9_ .()-]*|[a-f0-9]{32}|[a-f0-9]{8}(?:-[a-f0-9]{4}){3}-[a-f0-9]{12})$")
                    .is_match(stem(&item.path))))
    }

    pub fn resolve(mut self, item: &Item, answer: Option<Answer>) -> Result<Plan> {
        let Some(answer) = answer else {
            return Ok(self.plan);
        };
        if self.plan.directory.is_empty() && answer.index >= 0 {
            let base = self
                .choices
                .get(answer.index as usize)
                .ok_or_else(|| anyhow::anyhow!("模型返回了无效候选编号"))?;
            let choice = if answer.subfolders.is_empty() {
                base.clone()
            } else {
                child_folder(base, &answer.subfolders)?
            };
            if !choice.is_dir() {
                self.plan.create_under = path_text(base).to_owned();
            }
            self.plan.directory = path_text(&choice).to_owned();
        }
        if self.known_stem.is_none() && !answer.stem.trim().is_empty() {
            let mut name = answer.stem.trim().to_owned();
            let supplied_suffix = suffix(Path::new(&name));
            if name != stem(&item.path)
                && (supplied_suffix.eq_ignore_ascii_case(suffix(&item.path))
                    || supplied_suffix.eq_ignore_ascii_case(".pdf"))
            {
                name.truncate(name.len() - supplied_suffix.len());
            }
            self.plan.name = format!("{name}{}", suffix(&item.path));
        }
        self.plan.note = format!(
            "{} · {}",
            self.plan.note,
            answer.reason.chars().take(180).collect::<String>()
        );
        Ok(self.plan)
    }
}

pub fn prepare(
    item: &Item,
    dirs: &[PathBuf],
    profile: &Profile,
    allow: bool,
    history: &[Approval],
) -> Result<Draft> {
    let path = &item.path;
    let source_stem = stem(path);
    let rule = item.rule.trim();
    let (mut dest, previous, reason) = folder_match(source_stem, dirs, history, profile);
    let mut reason = reason.to_owned();
    let saved = (!item.dest.is_empty()).then(|| Path::new(&item.dest));
    if let Some(saved) = saved.filter(|_| ["review", "queued"].contains(&item.status.as_str())) {
        let valid = crate::files::valid_destination(saved, &item.create_under).is_ok();
        let from_rule = labeled_course(rule, dirs);
        if valid && (item.manual_dest || from_rule.is_none_or(|c| saved.starts_with(c))) {
            dest = Some(saved.to_owned());
            reason = if item.manual_dest {
                "使用你选定的目录"
            } else {
                "沿用这份文件上次预览的目录"
            }
            .into();
        }
    }
    let read_part = || -> Result<String> {
        if !allow || item.sig.is_empty() {
            return Ok(String::new());
        }
        ensure!(stamp(&path.metadata()?) == item.sig, "文件已变化");
        let flat = excerpt(path)
            .unwrap_or_default()
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        if flat.chars().count() <= 760 {
            return Ok(flat);
        }
        let head = flat.chars().take(420).collect::<String>();
        let tail = &flat[head.len()..];
        let start = regex!(r"课程名称|第[一二三四五六七八九十\d]+次|实验名称|作业名称")
            .find(tail)
            .map_or(0, |m| m.start());
        Ok(format!(
            "{head} … {}",
            tail[start..].chars().take(335).collect::<String>()
        ))
    };
    let mut part = String::new();
    if dest.is_none() {
        part = read_part()?;
        dest = labeled_course(&part, dirs);
        if dest.is_some() {
            reason = "正文的课程名称与现有目录完全匹配".into();
        }
    }
    let mut parent = dest
        .as_ref()
        .filter(|d| !d.is_dir())
        .and_then(|d| d.parent())
        .map_or("", path_text)
        .to_owned();
    if !parent.is_empty() && !item.create_under.is_empty() && dest.as_deref() == saved {
        parent.clone_from(&item.create_under);
    }
    let file_batch = batch().find(source_stem).map(|m| m.as_str());
    let evidence = batch()
        .find_iter(&part)
        .map(|m| m.as_str())
        .collect::<BTreeSet<_>>();
    let batch_text = file_batch
        .or_else(|| {
            (evidence.len() == 1)
                .then(|| evidence.first().copied())
                .flatten()
        })
        .unwrap_or("");
    let kind_context = format!(
        "{source_stem} {}",
        part.chars().take(200).collect::<String>()
    );
    let kind = regex!("实验报告|课程设计|上机作业|作业|练习")
        .find(&kind_context)
        .map_or("", |m| m.as_str());
    let identity = family(source_stem, profile);
    let course = dest.as_deref().map_or("", |d| {
        if reason.starts_with("正文") {
            filename(d)
        } else {
            d.ancestors()
                .map(filename)
                .find(|name| !name.is_empty() && compact(name) == identity)
                .unwrap_or("")
        }
    });
    let mut fields = profile.clone();
    for (field, value) in [
        ("课程名", course),
        ("课程名称", course),
        ("作业类型", kind),
        ("作业批次", batch_text),
        ("实验批次", batch_text),
        ("批次", batch_text),
    ] {
        fields.insert(field.to_owned(), value.to_owned());
    }
    let mut known_stem = if rule.is_empty() {
        None
    } else {
        naming(rule, &fields, history, dest.as_deref())?
    };
    let rule_key = key(&rule)?;
    let mut pdf = None;
    if word_file(path) {
        if regex!(r"(?i)(?:提交|导出|交|转换为|转为)\s*pdf|\.pdf\b").is_match(rule)
            && !regex!(r"(?i)不|或|docx?|word").is_match(rule)
        {
            pdf = Some(true);
        } else if regex!(r"(?i)(?:提交|交)\s*(?:word|docx?)|\.docx?\b").is_match(rule)
            && !regex!(r"(?i)不|或|pdf").is_match(rule)
        {
            pdf = Some(false);
        } else if !regex!(r"(?i)不|或|pdf|docx?|word").is_match(rule) && dest.is_some() {
            let formats = history
                .iter()
                .filter(|r| {
                    Some(r.dest.as_path()) == dest.as_deref()
                        && r.rule_key == rule_key
                        && family(stem(&r.path), profile) == identity
                })
                .map(|r| r.pdf)
                .collect::<BTreeSet<_>>();
            if formats.len() == 1 {
                pdf = formats.first().copied();
            }
        }
    }
    if let Some(previous) = previous
        && previous.rule_key == rule_key
        && previous.profile_key == key(profile)?
    {
        known_stem = Some(stem(Path::new(&previous.output)).to_owned());
    }
    if rule.is_empty() && known_stem.is_none() && dest.is_some() {
        known_stem = Some(
            if !part.is_empty() && !course.is_empty() && identity.is_empty() {
                format!(
                    "{course}{}",
                    if batch_text.is_empty() {
                        kind
                    } else {
                        batch_text
                    }
                )
            } else {
                let trimmed = regex!(r"\s*[(（]\d+[)）]$").replace(source_stem, "");
                if trimmed.is_empty() {
                    source_stem.to_owned()
                } else {
                    trimmed.into_owned()
                }
            },
        );
    }
    if let (Some(folder), Some(name)) = (&mut dest, &known_stem) {
        let export_pdf = if item.manual_format {
            item.export_pdf
        } else {
            pdf.unwrap_or(item.export_pdf)
        };
        let output_name = format!("{name}{}", if export_pdf { ".pdf" } else { suffix(path) });
        if validate_name(&output_name, path, export_pdf).is_err() {
            reason = "请修正提交文件名中的字符后再批准。".into();
        } else if folder.join(&output_name).exists() {
            if let Some(batch) =
                file_batch.filter(|b| previous.is_none() && title(filename(folder)) != title(b))
            {
                let child = if folder.is_dir() {
                    child_folder(folder, &[batch.to_owned()])?
                } else {
                    folder.join(batch)
                };
                if !child.is_dir() && parent.is_empty() {
                    parent = path_text(folder).to_owned();
                }
                if child.is_dir() {
                    parent.clear();
                }
                *folder = child;
            }
            if folder.join(&output_name).exists() {
                reason.push_str("。已有同名文件，请调整名字或目录");
            }
        }
        return Ok(Draft {
            plan: Plan {
                directory: path_text(folder).to_owned(),
                name: format!("{name}{}", suffix(path)),
                note: format!("本地匹配 · {reason}"),
                create_under: parent,
                pdf,
            },
            choices: Vec::new(),
            context: Value::Null,
            known_stem,
        });
    }
    if dest.is_some() && part.is_empty() && !rule.is_empty() && known_stem.is_none() {
        part = read_part()?;
    }
    let choices = dest.clone().map_or_else(
        || {
            shortlist(
                dirs,
                &format!("{source_stem} {rule} {part}"),
                history,
                &item.source,
            )
        },
        |d| vec![d],
    );
    let root = courses_root();
    let base = root.as_path();
    let labels: Vec<_> = choices
        .iter()
        .map(|d| {
            if d == base {
                "课程归档根目录"
            } else {
                d.strip_prefix(base).map_or_else(|_| filename(d), path_text)
            }
        })
        .collect();
    let mut context = json!({"原名": filename(path), "候选目录": labels});
    let recent: Vec<_> = recent(history, 3)
        .iter()
        .filter_map(|d| choices.iter().position(|c| c == d))
        .collect();
    if !recent.is_empty() {
        context["近期已用编号"] = json!(recent);
    }
    if !rule.is_empty() && known_stem.is_none() {
        context["老师消息"] = json!(rule);
        let needed: BTreeMap<_, _> = profile
            .iter()
            .filter(|(k, v)| !v.is_empty() && rule.contains(k.as_str()))
            .collect();
        if !needed.is_empty() {
            context["个人资料"] = json!(needed);
        } else if !profile.is_empty() {
            context["个人资料"] = json!(profile);
        }
    }
    if !part.is_empty() {
        context["正文节选"] = json!(part);
    }
    Ok(Draft {
        plan: Plan {
            directory: dest.as_deref().map_or("", path_text).to_owned(),
            name: format!(
                "{}{}",
                known_stem.as_deref().unwrap_or(source_stem),
                suffix(path)
            ),
            note: if part.is_empty() {
                "依据文件名".into()
            } else {
                format!("参考 {} 字节选", part.chars().count())
            },
            create_under: parent,
            pdf,
        },
        choices,
        context,
        known_stem,
    })
}
