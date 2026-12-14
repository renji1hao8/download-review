use anyhow::{Context, Result, bail, ensure};
use image::{DynamicImage, ImageDecoder, ImageReader};
use std::{
    ffi::{OsStr, OsString},
    fs::{self, File, OpenOptions},
    io::{BufReader, Read},
    os::windows::{
        ffi::OsStrExt,
        fs::{MetadataExt, OpenOptionsExt},
        process::CommandExt,
    },
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    time::Duration,
};
use wait_timeout::ChildExt;
use windows_sys::Win32::Storage::FileSystem::{
    MOVEFILE_COPY_ALLOWED, MOVEFILE_WRITE_THROUGH, MoveFileExW,
};

use crate::store::{REPARSE_POINT, Roots, filename, stamp, suffix};

pub fn image_file(path: &Path) -> bool {
    matches!(
        suffix(path).to_ascii_lowercase().as_str(),
        ".bmp" | ".gif" | ".ico" | ".jfif" | ".jpg" | ".jpeg" | ".png" | ".tif" | ".tiff" | ".webp"
    )
}

pub fn word_file(path: &Path) -> bool {
    matches!(suffix(path).to_ascii_lowercase().as_str(), ".doc" | ".docx")
}

pub fn binary(name: &str) -> Option<PathBuf> {
    std::env::var_os("PATH")
        .into_iter()
        .flat_map(|p| std::env::split_paths(&p).collect::<Vec<_>>())
        .map(|dir| dir.join(name))
        .find(|p| p.is_file())
}

pub fn wide(text: &OsStr) -> Vec<u16> {
    text.encode_wide().chain(std::iter::once(0)).collect()
}

pub fn command(program: impl AsRef<OsStr>) -> Command {
    let mut cmd = Command::new(program);
    cmd.creation_flags(0x08000000);
    cmd
}

pub fn wait(cmd: &mut Command, seconds: u64, descendants: bool) -> Result<()> {
    wait_child(cmd.spawn()?, seconds, descendants)
}

pub fn wait_child(mut child: Child, seconds: u64, descendants: bool) -> Result<()> {
    if let Some(status) = child.wait_timeout(Duration::from_secs(seconds))? {
        ensure!(status.success(), "外部程序退出（{status}）");
        return Ok(());
    }
    if descendants {
        let _ = command("taskkill.exe")
            .args(["/PID", &child.id().to_string(), "/T", "/F"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    let _ = child.kill();
    let _ = child.wait();
    bail!("外部程序运行超时，请重试。");
}

fn valid_component(name: &str) -> bool {
    let base = name
        .split('.')
        .next()
        .unwrap_or_default()
        .trim_end()
        .to_ascii_uppercase();
    let reserved = matches!(
        base.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) || ["COM", "LPT"].iter().any(|p| {
        base.strip_prefix(p).is_some_and(|n| {
            matches!(
                n,
                "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
            )
        })
    });
    !name.trim().is_empty()
        && !name.ends_with([' ', '.'])
        && !reserved
        && !name.chars().any(|c| c < ' ' || "<>:\"/\\|?*".contains(c))
        && name.encode_utf16().count() <= 255
}

pub fn validate_name(name: &str, source: &Path, pdf: bool) -> Result<()> {
    ensure!(
        valid_component(name) && !name.contains("【待填"),
        "请补齐待填字段，并使用有效的 Windows 文件名。"
    );
    let ext = if pdf { ".pdf" } else { suffix(source) };
    ensure!(
        suffix(Path::new(name)).eq_ignore_ascii_case(ext),
        "文件扩展名与所选输出格式不一致。"
    );
    Ok(())
}

pub fn child_folder(base: &Path, parts: &[String]) -> Result<PathBuf> {
    ensure!(
        base.is_dir() && !parts.is_empty(),
        "新目录需要有有效的上级目录及明确名称。"
    );
    let mut folder = base.to_owned();
    for part in parts {
        ensure!(
            valid_component(part),
            "建议中含有无效的文件夹名称，请重新生成。"
        );
        folder.push(part);
        if let Ok(meta) = fs::symlink_metadata(&folder) {
            ensure!(
                meta.is_dir() && meta.file_attributes() & REPARSE_POINT == 0,
                "目录位置已被文件或链接占用：{}",
                folder.display()
            );
        }
    }
    Ok(folder)
}

fn parts_under(base: &Path, folder: &Path) -> Result<Vec<String>> {
    let relative = folder.strip_prefix(base)?;
    relative
        .components()
        .map(|part| match part {
            std::path::Component::Normal(s) => Ok(s.to_str().context("目录名无法读取")?.to_owned()),
            _ => bail!("目标超出选定的上级目录。"),
        })
        .collect()
}

pub fn valid_destination(folder: &Path, base: &str) -> Result<()> {
    ensure!(folder.is_absolute(), "请输入目标文件夹的完整路径。");
    if base.is_empty() {
        ensure!(folder.is_dir(), "目标文件夹不存在或无法访问。");
    } else {
        let base = Path::new(base);
        child_folder(base, &parts_under(base, folder)?)?;
    }
    Ok(())
}

pub fn manual_parent(folder: &Path) -> Result<Option<PathBuf>> {
    use std::{
        io::ErrorKind,
        path::{Component, Prefix},
    };

    ensure!(folder.is_absolute(), "请输入目标文件夹的完整路径。");
    ensure!(
        !folder.components().any(|part| match part {
            Component::ParentDir => true,
            Component::Prefix(prefix) =>
                matches!(prefix.kind(), Prefix::DeviceNS(_) | Prefix::Verbatim(_)),
            _ => false,
        }),
        "请输入普通磁盘或共享目录的完整路径。"
    );

    for ancestor in folder.ancestors() {
        match ancestor.metadata() {
            Ok(meta) => {
                ensure!(
                    meta.is_dir(),
                    "路径中的文件占用了目录位置：{}",
                    ancestor.display()
                );
                if ancestor == folder {
                    return Ok(None);
                }
                child_folder(ancestor, &parts_under(ancestor, folder)?)?;
                return Ok(Some(ancestor.to_owned()));
            }
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => {
                return Err(error).with_context(|| format!("无法访问目录：{}", ancestor.display()));
            }
        }
    }
    bail!("找不到可用的上级目录，请确认磁盘或共享位置已连接。")
}

pub fn includes(root: &Path, candidate: &Path) -> bool {
    let normal = |path: &Path| {
        let resolved = path
            .canonicalize()
            .or_else(|_| {
                let tail = path
                    .file_name()
                    .context("缺少目录名")
                    .map_err(std::io::Error::other)?;
                let parent = path
                    .parent()
                    .context("缺少上级目录")
                    .map_err(std::io::Error::other)?;
                let mut existing = parent;
                while !existing.is_dir() {
                    existing = existing
                        .parent()
                        .ok_or(std::io::Error::other("找不到可用目录"))?;
                }
                let rebuilt = existing.canonicalize()?.join(
                    parent
                        .strip_prefix(existing)
                        .map_err(std::io::Error::other)?,
                );
                Ok::<_, std::io::Error>(rebuilt.join(tail))
            })
            .unwrap_or_else(|_| path.to_owned());
        resolved
            .components()
            .map(|p| p.as_os_str().to_string_lossy().to_lowercase())
            .collect::<Vec<_>>()
    };
    normal(candidate).starts_with(&normal(root))
}

pub fn output(
    source: &Path,
    sig: &str,
    folder: &Path,
    parent: &str,
    name: &str,
    pdf: bool,
    roots: &Roots,
) -> Result<PathBuf> {
    validate_name(name, source, pdf)?;
    valid_destination(folder, parent)?;
    for (root, kind) in roots {
        if includes(root, folder) && (*kind == crate::store::WECHAT || includes(folder, root)) {
            bail!("请选择监听范围以外的归档目录。");
        }
    }
    if !pdf
        && source
            .parent()
            .is_some_and(|p| includes(p, folder) && includes(folder, p))
    {
        bail!("请选择接收目录以外的有效归档目录。");
    }
    let held = OpenOptions::new()
        .read(true)
        .share_mode(if pdf { 1 } else { 1 | 4 })
        .open(source)?;
    ensure!(
        stamp(&held.metadata()?) == sig,
        "文件已变化，请等待重新分析。"
    );
    let target = folder.join(name);
    ensure!(!target.exists(), "目标目录已有同名文件。");
    let mut created = Vec::new();
    let result = (|| {
        if !parent.is_empty() {
            let base = Path::new(parent);
            let mut current = base.to_owned();
            for part in parts_under(base, folder)? {
                current.push(part);
                match fs::create_dir(&current) {
                    Ok(()) => created.push(current.clone()),
                    Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                        let meta = current.symlink_metadata()?;
                        ensure!(
                            meta.is_dir() && meta.file_attributes() & REPARSE_POINT == 0,
                            "目标目录被占用：{}",
                            current.display()
                        );
                    }
                    Err(e) => return Err(e.into()),
                }
            }
        }
        if pdf {
            export_pdf(source, folder, &target)
        } else {
            move_new(source, &target, true)?;
            ensure!(!source.exists(), "目标已复制，但原件仍在，请核对两处文件。");
            Ok(())
        }
    })();
    if result.is_err() {
        for dir in created.into_iter().rev() {
            let _ = fs::remove_dir(dir);
        }
    }
    result?;
    Ok(target)
}

fn move_new(source: &Path, dest: &Path, copy_allowed: bool) -> Result<()> {
    let source = wide(source.as_os_str());
    let dest = wide(dest.as_os_str());
    let flags = MOVEFILE_WRITE_THROUGH
        | if copy_allowed {
            MOVEFILE_COPY_ALLOWED
        } else {
            0
        };
    if unsafe { MoveFileExW(source.as_ptr(), dest.as_ptr(), flags) } == 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    Ok(())
}

fn export_pdf(source: &Path, folder: &Path, target: &Path) -> Result<()> {
    ensure!(
        word_file(source),
        "导出 PDF 支持 Word 的 .doc 和 .docx 文件。"
    );
    let program = ["ProgramFiles", "ProgramFiles(x86)"]
        .into_iter()
        .filter_map(std::env::var_os)
        .map(|root| PathBuf::from(root).join(r"LibreOffice\program\soffice.com"))
        .find(|p| p.is_file())
        .or_else(|| binary("soffice.com"))
        .or_else(|| binary("soffice.exe"))
        .context("找不到 LibreOffice。")?;
    let profile = tempfile::tempdir()?;
    let uri = url::Url::from_directory_path(profile.path())
        .map_err(|_| anyhow::anyhow!("无效的临时目录"))?;
    let staging = tempfile::Builder::new()
        .prefix(".download-review-")
        .tempdir_in(folder)?;
    wait(
        command(program)
            .arg(format!("-env:UserInstallation={uri}"))
            .args([
                "--headless",
                "--nologo",
                "--nodefault",
                "--norestore",
                "--convert-to",
                "pdf:writer_pdf_Export",
                "--outdir",
            ])
            .arg(staging.path())
            .arg(source)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null()),
        120,
        true,
    )?;
    let converted = staging.path().join(filename(source)).with_extension("pdf");
    let mut header = [0; 5];
    File::open(&converted)
        .context("LibreOffice 无法读取这份文档。")?
        .read_exact(&mut header)?;
    ensure!(&header == b"%PDF-", "未生成有效的 PDF。");
    move_new(&converted, target, false)
}

fn limited_read(path: &Path, length: u64) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    File::open(path)?.take(length).read_to_end(&mut bytes)?;
    Ok(bytes)
}

pub fn excerpt(path: &Path) -> Result<String> {
    let ext = suffix(path).to_ascii_lowercase();
    let text = match ext.as_str() {
        ".txt" | ".md" | ".csv" | ".tsv" => {
            let data = limited_read(path, 8192)?;
            if let Some((encoding, bom)) = encoding_rs::Encoding::for_bom(&data) {
                encoding
                    .decode_without_bom_handling(&data[bom..])
                    .0
                    .into_owned()
            } else {
                String::from_utf8(data).unwrap_or_else(|err| {
                    encoding_rs::GB18030.decode(err.as_bytes()).0.into_owned()
                })
            }
        }
        ".pdf" => {
            let Some(program) = binary("pdftotext.exe") else {
                return Ok(String::new());
            };
            let dir = tempfile::tempdir()?;
            let out = dir.path().join("excerpt.txt");
            wait(
                command(program)
                    .args(["-f", "1", "-l", "2", "-enc", "UTF-8"])
                    .arg(path)
                    .arg(&out)
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null()),
                12,
                false,
            )?;
            String::from_utf8_lossy(&limited_read(&out, 8192)?).into_owned()
        }
        ".docx" | ".pptx" | ".xlsx" if path.metadata()?.len() < 100_000_000 => {
            let members: &[&str] = match ext.as_str() {
                ".docx" => &["word/document.xml"],
                ".pptx" => &[
                    "ppt/slides/slide1.xml",
                    "ppt/slides/slide2.xml",
                    "ppt/slides/slide3.xml",
                ],
                _ => &["xl/sharedStrings.xml", "xl/worksheets/sheet1.xml"],
            };
            let mut result = String::new();
            let mut archive = zip::ZipArchive::new(File::open(path)?)?;
            for name in members {
                let Ok(entry) = archive.by_name(name) else {
                    continue;
                };
                if entry.size() > 8_000_000 {
                    continue;
                }
                let mut reader = quick_xml::Reader::from_reader(BufReader::new(entry));
                let mut buf = Vec::new();
                let mut text_node = false;
                let mut piece = String::new();
                loop {
                    use quick_xml::events::Event;
                    match reader.read_event_into(&mut buf)? {
                        Event::Start(e) => {
                            text_node = matches!(e.local_name().as_ref(), b"t" | b"v")
                        }
                        Event::Text(t) if text_node => piece.push_str(&t.xml_content()?),
                        Event::GeneralRef(reference) if text_node => {
                            if let Some(c) = reference.resolve_char_ref()? {
                                piece.push(c);
                            } else if let Some(c) =
                                quick_xml::escape::resolve_predefined_entity(&reference.decode()?)
                            {
                                piece.push_str(c);
                            }
                        }
                        Event::End(_) if text_node => {
                            if !result.is_empty() && !piece.is_empty() {
                                result.push(' ');
                            }
                            result.push_str(&piece);
                            piece.clear();
                            text_node = false;
                            if result.chars().count() >= 1800 {
                                break;
                            }
                        }
                        Event::Eof => break,
                        _ => {}
                    }
                    buf.clear();
                }
                if result.chars().count() >= 1800 {
                    break;
                }
            }
            result
        }
        _ => String::new(),
    };
    Ok(text.chars().take(1800).collect())
}

pub enum Preview {
    Picture(image::RgbaImage),
    Text(String),
}

fn picture(path: &Path) -> Result<Preview> {
    let mut reader = ImageReader::open(path)?.with_guessed_format()?;
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(25_000);
    limits.max_image_height = Some(25_000);
    limits.max_alloc = Some(192 * 1024 * 1024);
    reader.limits(limits);
    let mut decoder = reader.into_decoder()?;
    let orientation = decoder.orientation()?;
    ensure!(
        decoder.total_bytes() <= 192 * 1024 * 1024,
        "图片过大，无法安全生成预览。"
    );
    let mut image = DynamicImage::from_decoder(decoder)?;
    if image.width().max(image.height()) > 1600 {
        image = image.resize(1600, 1600, image::imageops::FilterType::Triangle);
    }
    image.apply_orientation(orientation);
    let image = image.into_rgba8();
    Ok(Preview::Picture(image))
}

pub fn preview(path: &Path, sig: &str) -> Result<Preview> {
    ensure!(
        stamp(&path.metadata()?) == sig,
        "文件已变化，请重新选择后预览。"
    );
    let value = if image_file(path) {
        picture(path)?
    } else if suffix(path).eq_ignore_ascii_case(".pdf") {
        let page = (|| -> Result<Preview> {
            let program = binary("pdftoppm.exe").context("找不到 PDF 渲染工具")?;
            let dir = tempfile::tempdir()?;
            let output = dir.path().join("page");
            wait(
                command(program)
                    .args([
                        "-f",
                        "1",
                        "-l",
                        "1",
                        "-scale-to",
                        "1500",
                        "-singlefile",
                        "-png",
                    ])
                    .arg(path)
                    .arg(&output)
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null()),
                12,
                false,
            )?;
            picture(&output.with_extension("png"))
        })();
        match page {
            Ok(page) => page,
            Err(_) => Preview::Text(excerpt(path).unwrap_or_default()),
        }
    } else {
        Preview::Text(excerpt(path)?)
    };
    ensure!(
        stamp(&path.metadata()?) == sig,
        "文件已变化，请重新选择后预览。"
    );
    Ok(match value {
        Preview::Text(text) if text.trim().is_empty() => {
            Preview::Text("此文件没有可显示的预览内容。".into())
        }
        value => value,
    })
}

pub fn normalized_path(path: &Path) -> Result<PathBuf> {
    let resolved = path.canonicalize()?;
    let text = resolved.as_os_str().to_string_lossy();
    let unprefixed = text
        .strip_prefix(r"\\?\UNC\")
        .map(|tail| OsString::from(format!(r"\\{tail}")))
        .or_else(|| text.strip_prefix(r"\\?\").map(OsString::from));
    Ok(unprefixed.map(PathBuf::from).unwrap_or(resolved))
}
