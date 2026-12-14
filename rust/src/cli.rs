use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use std::{
    ffi::OsString,
    fs,
    io::{self, Read},
    path::{Path, PathBuf},
};

use crate::{files, model, rules, store};

pub fn run(home: &Path, args: &[OsString]) -> Result<()> {
    match execute(home, args) {
        Ok(result) => {
            println!("{result}");
            Ok(())
        }
        Err(error) => {
            eprintln!("{}", json!({"error": error.to_string()}));
            std::process::exit(1);
        }
    }
}

fn execute(home: &Path, args: &[OsString]) -> Result<Value> {
    let db = store::open(&home.join("review.sqlite3"), true)?;
    let history = store::history(&db)?;
    match args.first().and_then(|s| s.to_str()) {
        Some("recent") => {
            ensure!(args.len() == 1, "recent 不接受额外参数");
            return Ok(json!(rules::recent(&history, 5)));
        }
        Some("history") => {
            ensure!(args.len() == 1, "history 不接受额外参数");
            let records: Vec<_> = history.iter().take(20).map(|row| json!({
                "source": row.source, "original": store::filename(&row.path), "output": row.output,
                "directory": row.dest, "approved_at": row.approved_at
            })).collect();
            return Ok(json!(records));
        }
        Some("preview") => {}
        _ => bail!(
            "用法：archive-tool preview 文件 [--rule 文本 | --rule-file 路径] [--ai] [--no-content]，或 recent / history"
        ),
    }
    let mut source = None;
    let mut rule = None;
    let mut no_content = false;
    let mut ai = false;
    let mut all = args.iter().skip(1);
    while let Some(arg) = all.next() {
        match arg.to_str() {
            Some("--ai") => ai = true,
            Some("--no-content") => no_content = true,
            Some("--rule") | Some("--rule-file") => {
                ensure!(rule.is_none(), "--rule 和 --rule-file 只能使用一个");
                let value = all.next().context("缺少命名要求参数")?;
                let value = if arg == "--rule" {
                    value.to_string_lossy().into_owned()
                } else if value == "-" {
                    let mut text = String::new();
                    io::stdin().read_to_string(&mut text)?;
                    text
                } else {
                    fs::read_to_string(value)?
                };
                rule = Some(value.trim_start_matches('\u{feff}').to_owned());
            }
            Some(arg) if arg.starts_with("--") => bail!("未知参数：{arg}"),
            _ => {
                ensure!(source.is_none(), "preview 只接受一个文件路径");
                source = Some(PathBuf::from(arg));
            }
        }
    }
    let path = files::normalized_path(&source.context("需要一个文件路径")?)?;
    ensure!(path.is_file(), "需要一个文件路径");
    let sig = store::stamp(&path.metadata()?);
    let mut item = store::saved_item(&db, &path, &sig)?.unwrap_or(store::Item {
        path,
        sig,
        ..Default::default()
    });
    if let Some(value) = rule {
        item.rule = value;
    }
    let profile = store::pref(&db, "profile", rules::Profile::new())?;
    let allow = store::pref(&db, "allow", false)? && !no_content;
    let dirs = store::catalog(&db)?;
    let draft = rules::prepare(&item, &dirs, &profile, allow, &history)?;
    let complete = draft.complete();
    let pdf = if item.manual_format {
        item.export_pdf
    } else {
        draft.plan.pdf.unwrap_or(item.export_pdf)
    };
    if !complete && !ai {
        return Ok(
            json!({"status": "needs_model", "context": draft.context, "candidate_paths": draft.choices,
            "known_directory": draft.plan.directory, "known_stem": draft.known_stem,
            "create_under": draft.plan.create_under, "export_pdf": pdf, "requires_approval": true}),
        );
    }
    let answer = if complete {
        None
    } else {
        Some(model::ask(&draft.context)?)
    };
    let plan = draft.resolve(&item, answer)?;
    let name = if pdf {
        Path::new(&plan.name)
            .with_extension("pdf")
            .to_string_lossy()
            .into_owned()
    } else {
        plan.name
    };
    let output =
        if plan.directory.is_empty() || files::validate_name(&name, &item.path, pdf).is_err() {
            None
        } else {
            Some(Path::new(&plan.directory).join(&name))
        };
    Ok(
        json!({"status": "preview", "method": if complete {"local"} else {"model"},
        "directory": plan.directory, "filename": name, "create_under": plan.create_under,
        "output_path": output.as_deref().map_or("", store::path_text),
        "already_exists": output.as_ref().map(|p| p.exists()), "export_pdf": pdf,
        "reason": plan.note, "requires_approval": true}),
    )
}
