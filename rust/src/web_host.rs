use std::borrow::Cow;

use image::{
    ImageEncoder,
    codecs::png::{CompressionType, FilterType, PngEncoder},
};
use serde::Deserialize;
use serde_json::{Value, json};
use winit::{
    application::ApplicationHandler,
    dpi::LogicalSize,
    event::{StartCause, WindowEvent},
    event_loop::{ActiveEventLoop, ControlFlow, EventLoop, EventLoopProxy},
    window::{Icon, WindowId},
};
use wry::{
    NewWindowResponse, WebContext, WebView, WebViewBuilder, WebViewBuilderExtWindows,
    http::{Request, Response},
};

use super::*;

const HOST: &str = "review.localhost";
const HOME: &str = "review://localhost/";
const CSP: &str = "default-src 'none'; script-src 'self'; style-src 'self'; img-src 'self'; base-uri 'none'; form-action 'none'; frame-ancestors 'none'";
const INPUT_DELAY: Duration = Duration::from_millis(350);
const RELEASE_AFTER: Duration = Duration::from_secs(30);
type PictureResource = Arc<Mutex<Option<(u64, Arc<Vec<u8>>)>>>;

enum Event {
    Wake,
    Browser(Command),
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
enum Command {
    Ready,
    Filter {
        source: String,
    },
    Select {
        id: String,
    },
    Edit {
        id: String,
        rule: Option<String>,
        stem: Option<String>,
        dest: Option<String>,
    },
    Format {
        id: String,
        pdf: bool,
    },
    Recent {
        id: String,
        index: usize,
    },
    Choose {
        id: String,
    },
    Approve {
        id: String,
    },
    Skip {
        id: String,
    },
    Retry {
        id: String,
    },
    Preview {
        id: String,
    },
    ClosePreview,
    Settings,
    CloseSettings,
    AddRoot,
    RemoveRoot {
        index: usize,
    },
    SaveSettings {
        profile: Profile,
        theme: String,
        startup: bool,
        allow: bool,
    },
}

pub fn run(home: &Path, silent: bool) -> Result<()> {
    std::fs::create_dir_all(home)?;
    let Some(instance) = Instance::new(
        std::env::var_os("DOWNLOAD_REVIEW_HOME").is_some(),
        home,
        silent,
    )?
    else {
        return Ok(());
    };
    let event_loop = EventLoop::<Event>::with_user_event().build()?;
    let mut app = Host {
        home: home.to_owned(),
        instance: Some(instance),
        silent,
        proxy: event_loop.create_proxy(),
        review: None,
        window: None,
        webview: None,
        context: None,
        hidden_since: None,
        loaded: false,
        current: String::new(),
        resource: Arc::new(Mutex::new(None)),
        fatal: None,
    };
    event_loop.run_app(&mut app)?;
    app.fatal.map_or(Ok(()), Err)
}

struct Host {
    home: PathBuf,
    instance: Option<Instance>,
    silent: bool,
    proxy: EventLoopProxy<Event>,
    review: Option<Review>,
    window: Option<Window>,
    webview: Option<WebView>,
    context: Option<WebContext>,
    hidden_since: Option<Instant>,
    loaded: bool,
    current: String,
    resource: PictureResource,
    fatal: Option<anyhow::Error>,
}

impl Host {
    fn start(&mut self, loop_: &ActiveEventLoop) -> Result<()> {
        let attributes = Window::default_attributes()
            .with_title(desktop::TITLE)
            .with_visible(false)
            .with_inner_size(LogicalSize::new(1090, 750))
            .with_min_inner_size(LogicalSize::new(690, 470))
            .with_window_icon(icon(&self.home));
        let window = loop_.create_window(attributes)?;
        let proxy = self.proxy.clone();
        let wake: Wake = Arc::new(move || {
            let _ = proxy.send_event(Event::Wake);
        });
        self.review = Some(Review::new(
            self.home.clone(),
            &window,
            wake,
            self.instance.take().context("缺少程序实例")?,
            self.silent,
        )?);
        self.window = Some(window);
        Ok(())
    }

    fn ensure_webview(&mut self) -> Result<()> {
        if self.webview.is_some() {
            return Ok(());
        }
        let window = self.window.as_ref().context("窗口尚未建立")?;
        let profile = self.home.join(".webview");
        let context = self
            .context
            .get_or_insert_with(|| WebContext::new(Some(profile)));
        let images = self.resource.clone();
        let proxy = self.proxy.clone();
        let webview = WebViewBuilder::new_with_web_context(context)
            .with_https_scheme(true)
            .with_url(HOME)
            .with_custom_protocol("review".to_owned(), move |_, request| {
                serve(request, &images)
            })
            .with_navigation_handler(|url| url == HOME || url == "https://review.localhost/")
            .with_new_window_req_handler(|_, _| NewWindowResponse::Deny)
            .with_ipc_handler(move |request| {
                if request.body().len() <= 96 * 1024
                    && request
                        .uri()
                        .host()
                        .is_some_and(|host| host == HOST || host == "localhost")
                    && let Ok(command) = serde_json::from_str(request.body())
                {
                    let _ = proxy.send_event(Event::Browser(command));
                }
            })
            .build(window)
            .context("无法启动 WebView2 界面")?;
        self.webview = Some(webview);
        Ok(())
    }

    fn tick(&mut self, loop_: &ActiveEventLoop) -> Result<()> {
        let Some(review) = &mut self.review else {
            return Ok(());
        };
        let window = self.window.as_ref().context("窗口尚未建立")?;
        while let Ok(action) = review.actions.try_recv() {
            review.action(window, action)?;
        }
        while let Ok(update) = review.updates.try_recv() {
            review.on_monitor(update)?;
        }
        while let Ok(job) = review.jobs.try_recv() {
            review.on_job(job)?;
        }

        if review.quitting && !review.working {
            let _ = self.webview.take();
            let _ = self.review.take();
            loop_.exit();
            return Ok(());
        }

        let mut deadline = None;
        if !review.shown && !review.quitting && !review.tray.as_ref().is_some_and(Tray::ready) {
            if Instant::now() >= review.startup_deadline {
                review.reveal(window);
            } else {
                deadline = Some(review.startup_deadline);
            }
        }
        if let Some(changed) = review.edit.as_ref().and_then(|edit| edit.changed) {
            let next = changed + INPUT_DELAY;
            if Instant::now() >= next {
                review.flush()?;
            } else {
                deadline = Some(deadline.map_or(next, |due| due.min(next)));
            }
        }
        if review.ready && review.notify_due {
            review.notify(window.has_focus())?;
            if review.notify_due {
                let retry = Instant::now() + Duration::from_secs(5);
                deadline = Some(deadline.map_or(retry, |due| due.min(retry)));
            }
        }
        review.schedule();
        review.prepare_preview();
        if review.shown {
            self.hidden_since = None;
            if self.webview.is_none() {
                if let Err(error) = self.ensure_webview() {
                    self.fatal = Some(error);
                    loop_.exit();
                    return Ok(());
                }
                self.window.as_ref().expect("窗口已建立").set_visible(true);
            }
            if self.loaded {
                self.render()?;
            }
        } else if self.webview.is_some() && review.settings_dialog.is_none() {
            let release_at = *self.hidden_since.get_or_insert_with(Instant::now) + RELEASE_AFTER;
            if Instant::now() >= release_at {
                self.webview.take();
                self.context.take();
                self.loaded = false;
                self.current.clear();
                review.previews.clear();
                if let Ok(mut picture) = self.resource.lock() {
                    *picture = None;
                }
            } else {
                deadline = Some(deadline.map_or(release_at, |due| due.min(release_at)));
            }
        }
        loop_.set_control_flow(deadline.map_or(ControlFlow::Wait, ControlFlow::WaitUntil));
        Ok(())
    }

    fn render(&mut self) -> Result<()> {
        let (Some(review), Some(webview)) = (&self.review, &self.webview) else {
            return Ok(());
        };
        let next = state(review, &self.resource)?.to_string();
        if self.current != next {
            webview.evaluate_script(&format!("window.renderReview?.({next})"))?;
            self.current = next;
        }
        Ok(())
    }

    fn report(&mut self, loop_: &ActiveEventLoop, error: anyhow::Error) {
        if self.review.is_none() {
            self.fatal = Some(error);
            loop_.exit();
        } else if let Some(review) = &mut self.review {
            review.error = Some(error.to_string());
            let _ = self.render();
        }
    }
}

impl ApplicationHandler<Event> for Host {
    fn resumed(&mut self, loop_: &ActiveEventLoop) {
        if self.window.is_none()
            && let Err(error) = self.start(loop_).and_then(|_| self.tick(loop_))
        {
            self.report(loop_, error);
        }
    }

    fn new_events(&mut self, loop_: &ActiveEventLoop, cause: StartCause) {
        if matches!(cause, StartCause::ResumeTimeReached { .. })
            && let Err(error) = self.tick(loop_)
        {
            self.report(loop_, error);
        }
    }

    fn user_event(&mut self, loop_: &ActiveEventLoop, event: Event) {
        if let Event::Browser(command) = event {
            if matches!(command, Command::Ready) {
                self.current.clear();
                self.loaded = true;
            } else if let (Some(review), Some(window)) = (&mut self.review, &self.window)
                && let Err(error) = review.command(window, command)
            {
                review.error = Some(error.to_string());
            }
        }
        if let Err(error) = self.tick(loop_) {
            self.report(loop_, error);
        }
    }

    fn window_event(&mut self, loop_: &ActiveEventLoop, _: WindowId, event: WindowEvent) {
        let (Some(review), Some(window)) = (&mut self.review, &self.window) else {
            return;
        };
        match event {
            WindowEvent::CloseRequested => {
                if let Err(error) = review.flush() {
                    self.report(loop_, error);
                    return;
                }
                if review.tray.as_ref().is_some_and(Tray::ready) {
                    review.shown = false;
                    window.set_visible(false);
                } else {
                    review.quitting = true;
                }
            }
            WindowEvent::Focused(_) => {}
            _ => return,
        }
        if let Err(error) = self.tick(loop_) {
            self.report(loop_, error);
        }
    }
}

fn icon(home: &Path) -> Option<Icon> {
    let rgba = image::open(home.join("下载归档助手.ico"))
        .ok()?
        .into_rgba8();
    let (width, height) = rgba.dimensions();
    Icon::from_rgba(rgba.into_raw(), width, height).ok()
}

fn serve(request: Request<Vec<u8>>, picture: &PictureResource) -> Response<Cow<'static, [u8]>> {
    let response = |status, mime: &str, data: Cow<'static, [u8]>| {
        Response::builder()
            .status(status)
            .header("Content-Type", mime)
            .header("Content-Security-Policy", CSP)
            .header("X-Content-Type-Options", "nosniff")
            .header("Cache-Control", "no-store")
            .body(data)
            .expect("静态 HTTP 响应")
    };
    if request.method() != "GET" {
        return response(405, "text/plain", Cow::Borrowed(b""));
    }
    let path = request.uri().path();
    let (mime, asset): (&str, &[u8]) = match path {
        "/" => (
            "text/html; charset=utf-8",
            include_bytes!("../web/index.html"),
        ),
        "/style.css" => (
            "text/css; charset=utf-8",
            include_bytes!("../web/style.css"),
        ),
        "/app.js" => (
            "application/javascript; charset=utf-8",
            include_bytes!("../web/app.js"),
        ),
        _ => {
            if let Some(id) = path
                .strip_prefix("/preview/")
                .and_then(|name| name.strip_suffix(".png"))
                .and_then(|id| id.parse::<u64>().ok())
                && let Ok(resource) = picture.lock()
                && let Some((token, png)) = resource.as_ref()
                && id == *token
            {
                return response(200, "image/png", Cow::Owned(png.as_ref().clone()));
            }
            return response(404, "text/plain", Cow::Borrowed(b""));
        }
    };
    response(200, mime, Cow::Borrowed(asset))
}

pub(super) fn picture(id: u64, key: &FileKey) -> Result<DisplayPreview> {
    match files::preview(&key.0, &key.1)? {
        files::Preview::Text(text) => Ok(DisplayPreview::Text(text)),
        files::Preview::Picture(image) => {
            let mut png = Vec::new();
            PngEncoder::new_with_quality(&mut png, CompressionType::Fast, FilterType::Adaptive)
                .write_image(
                    image.as_raw(),
                    image.width(),
                    image.height(),
                    image::ExtendedColorType::Rgba8,
                )?;
            Ok(DisplayPreview::Image {
                id,
                png: Arc::new(png),
            })
        }
    }
}

fn file_id(item: &Item) -> String {
    format!("{}|{}", path_text(&item.path), item.sig)
}

fn kind(path: &Path) -> String {
    let suffix = suffix(path).trim_start_matches('.');
    if suffix.is_empty() {
        "文件".to_owned()
    } else {
        suffix
            .chars()
            .take(5)
            .collect::<String>()
            .to_ascii_uppercase()
    }
}

fn state(review: &Review, resource: &PictureResource) -> Result<Value> {
    let active = review.edit.as_ref().map(|edit| {
        let item = &edit.item;
        json!({
            "id": file_id(item), "name": filename(&item.path), "source": item.source,
            "kind": kind(&item.path), "parent": item.path.parent().map_or("", path_text), "image": files::image_file(&item.path),
            "rule": item.rule, "stem": edit.stem, "dest": edit.dest, "extension": edit.active_suffix(),
            "word": files::word_file(&item.path), "pdf": item.export_pdf,
            "planned": !item.create_under.is_empty(), "queued": item.status == "queued" && edit.changed.is_none(),
            "note": item.note
        })
    });
    let preview = review
        .preview_key()
        .and_then(|key| review.preview_for(&key));
    let mut current = resource
        .lock()
        .map_err(|_| anyhow::anyhow!("预览缓存不可用"))?;
    let preview = match preview {
        Some(DisplayPreview::Image { id, png }) => {
            if current.as_ref().is_none_or(|(known, _)| known != id) {
                *current = Some((*id, png.clone()));
            }
            Some(json!({ "kind": "image", "url": format!("/preview/{id}.png") }))
        }
        other => {
            *current = None;
            match other {
                Some(DisplayPreview::Text(text)) => Some(json!({"kind": "text", "text": text})),
                _ => None,
            }
        }
    };
    let items: Vec<_> = review
        .items
        .iter()
        .filter(|item| review.filter.is_empty() || item.source == review.filter)
        .map(|item| {
            json!({"id": file_id(item), "name": filename(&item.path), "path": item.path,
            "source": item.source, "queued": item.status == "queued", "kind": kind(&item.path)})
        })
        .collect();
    let extra = review
        .settings_dialog
        .as_ref()
        .map_or(&review.settings.extra, |draft| &draft.extra);
    let roots: Vec<_> = review
        .roots
        .iter()
        .filter(|(path, _)| !extra.contains(path))
        .map(|(path, kind)| json!({"path": path, "kind": kind}))
        .collect();
    let settings = review.settings_dialog.as_ref().map(|draft| json!({
        "profile": draft.profile, "extra": draft.extra, "theme": draft.theme, "allow": draft.allow,
        "startup": draft.startup, "startup_available": review.access
    }));
    let receipt = if let Some((path, pdf)) = review.receipt.as_ref() {
        Some(
            json!({"path": path, "name": filename(path), "label": if *pdf { "PDF 已导出" } else { "已归档" }}),
        )
    } else {
        review.history.first().map(|row| {
            json!({"path": row.dest.join(&row.output), "name": row.output,
                "label": if row.pdf { "上次导出" } else { "上次归档" }})
        })
    };
    Ok(
        json!({ "active": active, "items": items, "count": review.items.len(), "filter": review.filter,
        "theme": review.settings.theme, "ready": review.ready, "working": review.working, "error": review.error,
        "recent": review.recent, "receipt": receipt, "preview": preview, "preview_open": review.show_preview,
        "settings": settings, "roots": roots }),
    )
}

impl Review {
    fn command(&mut self, window: &Window, command: Command) -> Result<()> {
        if !self.ready || self.quitting || self.working {
            return Ok(());
        }
        self.error = None;
        match command {
            Command::Ready => {}
            Command::Filter { source } => {
                self.flush()?;
                self.filter = match source.as_str() {
                    store::DOWNLOAD => store::DOWNLOAD,
                    store::WECHAT => store::WECHAT,
                    _ => "",
                };
                self.refresh()?;
            }
            Command::Select { id } => {
                if let Some(path) = self
                    .items
                    .iter()
                    .find(|row| file_id(row) == id)
                    .map(|row| row.path.clone())
                {
                    self.select(&path)?;
                }
            }
            Command::Edit {
                id,
                rule,
                stem,
                dest,
            } if self.is_current(&id) => {
                let edit = self.edit.as_mut().context("未选中文件")?;
                if let Some(rule) = rule.filter(|value| value != &edit.item.rule) {
                    edit.item.rule = rule;
                    edit.mark();
                }
                if let Some(stem) = stem.filter(|value| value != &edit.stem) {
                    edit.stem = stem;
                    edit.mark();
                }
                if let Some(dest) = dest {
                    edit.set_dest(dest);
                }
            }
            Command::Format { id, pdf } if self.is_current(&id) => {
                let edit = self.edit.as_mut().context("未选中文件")?;
                if edit.item.export_pdf != pdf && files::word_file(&edit.item.path) {
                    edit.item.export_pdf = pdf;
                    edit.item.manual_format = true;
                    edit.mark();
                }
            }
            Command::Recent { id, index } if self.is_current(&id) => {
                if let (Some(edit), Some(folder)) = (&mut self.edit, self.recent.get(index)) {
                    edit.set_dest(path_text(folder).to_owned());
                }
            }
            Command::Choose { id } if self.is_current(&id) => {
                let edit = self.edit.as_mut().context("未选中文件")?;
                let mut dialog = rfd::FileDialog::new()
                    .set_parent(window)
                    .set_title("选择归档位置");
                if Path::new(&edit.item.dest).is_dir() {
                    dialog = dialog.set_directory(&edit.item.dest);
                }
                if let Some(folder) = dialog.pick_folder() {
                    edit.set_dest(path_text(&folder).to_owned());
                }
            }
            Command::Approve { id } if self.is_current(&id) => self.approve()?,
            Command::Skip { id } if self.is_current(&id) => self.skip()?,
            Command::Retry { id } if self.is_current(&id) => self.retry()?,
            Command::Preview { id } if self.is_current(&id) => self.show_preview = true,
            Command::ClosePreview => self.show_preview = false,
            Command::Settings => self.settings_dialog = Some(self.settings.clone()),
            Command::CloseSettings => self.settings_dialog = None,
            Command::AddRoot => {
                if let Some(draft) = &mut self.settings_dialog
                    && let Some(folder) = rfd::FileDialog::new()
                        .set_parent(window)
                        .set_title("选择微信接收总目录")
                        .pick_folder()
                    && !draft.extra.contains(&folder)
                {
                    draft.extra.push(folder);
                }
            }
            Command::RemoveRoot { index } => {
                if let Some(draft) = &mut self.settings_dialog
                    && index < draft.extra.len()
                {
                    draft.extra.remove(index);
                }
            }
            Command::SaveSettings {
                profile,
                theme,
                startup,
                allow,
            } => {
                self.save_settings(profile, theme, startup, allow)?;
            }
            _ => {}
        }
        Ok(())
    }

    fn is_current(&self, id: &str) -> bool {
        self.edit
            .as_ref()
            .is_some_and(|edit| file_id(&edit.item) == id)
    }

    fn save_settings(
        &mut self,
        profile: Profile,
        theme: String,
        startup: bool,
        allow: bool,
    ) -> Result<()> {
        let Some(draft) = &self.settings_dialog else {
            return Ok(());
        };
        let profile: Profile = profile
            .into_iter()
            .filter(|(field, _)| ["学号", "姓名", "班级", "专业"].contains(&field.as_str()))
            .map(|(field, value)| (field, value.trim().chars().take(160).collect()))
            .collect();
        let theme = if ["system", "dark", "light"].contains(&theme.as_str()) {
            theme
        } else {
            "system".into()
        };
        let startup = if self.access {
            startup
        } else {
            self.settings.startup
        };
        let new = Settings {
            profile,
            theme,
            startup,
            allow,
            extra: draft.extra.clone(),
        };
        if self.access && new.startup != self.settings.startup {
            desktop::set_startup(new.startup, &std::env::current_exe()?)?;
        }
        let tx = self.db.transaction()?;
        store::set_pref(&tx, "profile", &new.profile)?;
        store::set_pref(&tx, "allow", &new.allow)?;
        store::set_pref(&tx, "extra", &new.extra)?;
        store::set_pref(&tx, "theme", &new.theme)?;
        if new.profile != self.settings.profile || new.allow != self.settings.allow {
            tx.execute(
                "update inbox set revision=revision+1 where status='queued'",
                [],
            )?;
        }
        tx.commit()?;
        if new.extra != self.settings.extra {
            self.monitor.configure(new.extra.clone());
        }
        self.settings = new;
        self.settings_dialog = None;
        self.refresh()
    }
}
