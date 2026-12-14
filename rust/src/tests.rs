use crate::{files, model::Answer, rules, store};
use anyhow::Result;
use std::{collections::BTreeMap, fs, io::Write, path::Path};

#[test]
#[ignore = "requires a signed-in Codex CLI and network access"]
fn luna_returns_a_structured_suggestion_for_synthetic_data() -> Result<()> {
    let answer = crate::model::ask(&serde_json::json!({
        "原名": "高等数学作业一.txt",
        "候选目录": ["高等数学"],
        "老师消息": "提交文件名必须写成 数学练习一"
    }))?;
    assert_eq!(answer.index, 0);
    assert!(answer.subfolders.is_empty());
    assert_eq!(answer.stem, "数学练习一");
    assert!(!answer.reason.is_empty());
    Ok(())
}

#[test]
fn stable_appearance_and_existing_state_are_preserved() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let inbox = dir.path().join("下载");
    fs::create_dir(&inbox)?;
    let original = inbox.join("原有.txt");
    fs::write(&original, "历史")?;
    let roots = BTreeMap::from([(inbox.clone(), store::DOWNLOAD)]);
    let first = store::snapshot(&roots);
    let db_path = dir.path().join("review.sqlite3");
    let mut db = store::open(&db_path, false)?;
    store::init(&mut db, &first, Some(&inbox))?;
    assert!(store::pending(&db)?.is_empty());
    let incoming = inbox.join("下载完成.txt");
    fs::write(&incoming, "已下载")?;
    fs::write(inbox.join("未完成.crdownload"), "忽略")?;
    let second = store::snapshot(&roots);
    assert_eq!(
        store::sync_changes(&mut db, &store::Snapshot::new(), &[], Some(&second))?,
        0
    );
    let stable = second
        .iter()
        .filter(|(path, _)| !first.contains_key(*path))
        .map(|(path, sample)| (path.clone(), sample.clone()))
        .collect::<store::Snapshot>();
    assert_eq!(store::sync_changes(&mut db, &stable, &[], None)?, 1);
    let list = store::pending(&db)?;
    assert_eq!(list.len(), 1);
    assert_eq!(list[0].path, incoming);
    assert_eq!(store::sync_changes(&mut db, &stable, &[], None)?, 0);
    store::set_pref(&db, "profile", &BTreeMap::from([("姓名", "归档测试")]))?;
    drop(db);
    let db = store::open(&db_path, true)?;
    assert_eq!(
        store::pref(&db, "profile", rules::Profile::new())?["姓名"],
        "归档测试"
    );
    Ok(())
}

#[test]
fn reuses_local_course_and_confirmed_submission_format() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let course = dir.path().join("微积分");
    fs::create_dir(&course)?;
    let path = dir.path().join("微积分作业1.docx");
    fs::write(&path, "未使用正文")?;
    let mut item = store::Item {
        path: path.clone(),
        sig: store::stamp(&path.metadata()?),
        rule: "文件名为学号-姓名-作业批次，请提交 PDF".into(),
        ..Default::default()
    };
    let profile = rules::Profile::from([
        ("学号".into(), "00123".into()),
        ("姓名".into(), "小林".into()),
    ]);
    let draft = rules::prepare(&item, std::slice::from_ref(&course), &profile, false, &[])?;
    assert!(draft.complete());
    assert_eq!(draft.plan.directory, store::path_text(&course));
    assert_eq!(draft.plan.pdf, Some(true));
    assert_eq!(draft.plan.name, "00123-小林-作业1.docx");
    let mut db = store::open(&dir.path().join("review.sqlite3"), false)?;
    store::init(&mut db, &store::Snapshot::new(), None)?;
    item.export_pdf = true;
    store::record(
        &db,
        &item,
        &course.join("00123_小林_作业1.pdf"),
        &profile,
        10.0,
        false,
    )?;
    let history = store::history(&db)?;
    assert_eq!(rules::recent(&history, 5), vec![course.clone()]);
    let again = rules::prepare(&item, &[course], &profile, false, &history)?;
    assert_eq!(again.plan.name, "00123_小林_作业1.docx");
    Ok(())
}

#[test]
fn generic_photo_goes_to_manual_preview_and_model_paths_are_validated() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let folder = dir.path().join("课程");
    fs::create_dir(&folder)?;
    let item = store::Item {
        path: dir.path().join("IMG_20261214_160010.png"),
        ..Default::default()
    };
    let draft = rules::prepare(
        &item,
        std::slice::from_ref(&folder),
        &rules::Profile::new(),
        false,
        &[],
    )?;
    assert!(!draft.complete());
    assert!(draft.only_manual(&item));
    let result = draft.resolve(
        &item,
        Some(Answer {
            index: 0,
            subfolders: vec!["..".into()],
            stem: "资料".into(),
            reason: String::new(),
        }),
    );
    assert!(result.is_err());
    assert!(!files::validate_name("CON.txt", Path::new("原名.txt"), false).is_ok());
    Ok(())
}

#[test]
fn preview_is_bounded_and_approval_never_overwrites_or_moves_changed_files() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let source = dir.path().join("图片.png");
    image::RgbImage::from_pixel(420, 204, image::Rgb([90, 110, 200])).save(&source)?;
    let sig = store::stamp(&source.metadata()?);
    let files::Preview::Picture(preview) = files::preview(&source, &sig)? else {
        unreachable!()
    };
    assert_eq!(preview.dimensions(), (420, 204));
    let output = dir.path().join("归档");
    fs::create_dir(&output)?;
    let destination = output.join("图片.png");
    fs::write(&destination, b"existing")?;
    assert!(
        files::output(
            &source,
            &sig,
            &output,
            "",
            "图片.png",
            false,
            &BTreeMap::new()
        )
        .is_err()
    );
    assert_eq!(fs::read(&destination)?, b"existing");
    assert!(source.exists());
    assert!(
        files::output(
            &source,
            "old",
            &output,
            "",
            "新名称.png",
            false,
            &BTreeMap::new()
        )
        .is_err()
    );
    let nested = output.join("实验一");
    let moved = files::output(
        &source,
        &sig,
        &nested,
        store::path_text(&output),
        "新名称.png",
        false,
        &BTreeMap::new(),
    )?;
    assert_eq!(moved, nested.join("新名称.png"));
    assert!(moved.is_file());
    assert!(!source.exists());
    Ok(())
}

#[test]
fn manually_entered_path_creates_missing_directories_only_during_approval() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let original = dir.path().join("下载");
    fs::create_dir(&original)?;
    let file = original.join("作品说明.txt");
    fs::write(&file, "fixture")?;
    let sig = store::stamp(&file.metadata()?);
    let folder = dir.path().join("学科竞赛").join("挑战杯");
    let parent = files::manual_parent(&folder)?.expect("应有可用的上级目录");
    assert_eq!(parent, dir.path());
    assert!(!folder.exists());
    let roots = BTreeMap::from([(original.clone(), store::DOWNLOAD)]);
    let saved = files::output(
        &file,
        &sig,
        &folder,
        store::path_text(&parent),
        "作品说明.txt",
        false,
        &roots,
    )?;
    assert_eq!(saved, folder.join("作品说明.txt"));
    assert!(saved.is_file());
    assert_eq!(files::manual_parent(&folder)?, None);
    assert!(files::manual_parent(&dir.path().join("CON")).is_err());
    let occupied = dir.path().join("占位.txt");
    fs::write(&occupied, "fixture")?;
    assert!(files::manual_parent(&occupied.join("子目录")).is_err());
    Ok(())
}

#[test]
fn word_preview_and_pdf_export_use_temporary_files() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let source = dir.path().join("资料.docx");
    let mut archive = zip::ZipWriter::new(fs::File::create(&source)?);
    let options = zip::write::SimpleFileOptions::default();
    for (path, data) in [
        (
            "[Content_Types].xml",
            r#"<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/><Override PartName="/word/document.xml" ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml"/></Types>"#,
        ),
        (
            "_rels/.rels",
            r#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="r1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="word/document.xml"/></Relationships>"#,
        ),
        (
            "word/document.xml",
            r#"<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"><w:body><w:p><w:r><w:t>课程名称：微积分 &amp; 实验一</w:t></w:r></w:p></w:body></w:document>"#,
        ),
    ] {
        archive.start_file(path, options)?;
        archive.write_all(data.as_bytes())?;
    }
    archive.finish()?;
    let sig = store::stamp(&source.metadata()?);
    assert_eq!(files::excerpt(&source)?, "课程名称：微积分 & 实验一");
    let output = dir.path().join("归档");
    fs::create_dir(&output)?;
    let pdf = files::output(
        &source,
        &sig,
        &output,
        "",
        "提交.pdf",
        true,
        &BTreeMap::new(),
    )?;
    assert!(fs::read(pdf)?.starts_with(b"%PDF-"));
    assert_eq!(store::stamp(&source.metadata()?), sig);
    Ok(())
}
