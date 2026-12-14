"use strict";

const $ = (id) => document.getElementById(id);
const send = (type, data = {}) => window.ipc.postMessage(JSON.stringify({ type, ...data }));
const fields = Object.fromEntries(["rule", "stem", "dest"].map((name) => [name, $(name)]));
const filters = [...document.querySelectorAll("[data-filter]")];
const previewDialog = $("preview-dialog");
const settingsDialog = $("settings-dialog");
const settingsForm = $("settings-form");
const settingsFields = ["学号", "姓名", "班级", "专业"];
const snapshots = new Map();
let state = null;
let active = null;
let currentSettings = null;

function element(tag, className = "", value = "") {
  const node = document.createElement(tag);
  if (className) node.className = className;
  if (value) node.textContent = value;
  return node;
}

function changed(key, value, render) {
  const encoded = JSON.stringify(value);
  if (snapshots.get(key) === encoded) return;
  snapshots.set(key, encoded);
  render(value);
}

function text(id, value) {
  const node = $(id);
  if (node.textContent !== value) node.textContent = value;
}

function pressed(node, selected) {
  node.setAttribute("aria-pressed", String(selected));
}

function modify(name, value) {
  if (!active || state?.working) return;
  send("edit", { id: active.id, [name]: value });
}

function activeCommand(type, data = {}) {
  if (active) send(type, { id: active.id, ...data });
}

for (const [name, field] of Object.entries(fields)) {
  field.addEventListener("input", () => modify(name, field.value));
}

fields.dest.addEventListener("keydown", (event) => {
  if (event.key === "Enter") {
    event.preventDefault();
    fields.dest.blur();
  }
});

for (const filter of filters) {
  filter.onclick = () => {
    send("filter", { source: filter.dataset.filter });
  };
}

function renderInbox(rows, selection, working) {
  changed("inbox", [rows, selection, working], ([files]) => {
    const fragment = document.createDocumentFragment();
    const activeButton = document.activeElement?.dataset?.id;
    let restoreFocus = null;
    for (const file of files) {
      const row = element("li");
      const button = element("button", "inbox-item");
      button.type = "button";
      button.dataset.id = file.id;
      button.disabled = working;
      button.title = file.path;
      button.setAttribute("aria-current", String(selection === file.id));
      const label = element("span");
      label.append(element("strong", "", file.name),
        element("small", "", file.source + " · " + (file.queued ? "分析中" : "待确认")));
      const badge = element("span", "file-type", file.kind);
      badge.setAttribute("aria-hidden", "true");
      button.append(badge, label);
      button.onclick = () => {
        send("select", { id: file.id });
      };
      row.append(button);
      fragment.append(row);
      if (file.id === activeButton) restoreFocus = button;
    }
    $("inbox").replaceChildren(fragment);
    restoreFocus?.focus({ preventScroll: true });
  });
}

function renderRecent(paths) {
  changed("recent", paths, (values) => {
    $("recent").hidden = values.length === 0;
    const nodes = values.map((path, index) => {
      const row = element("li");
      const button = element("button", "", path);
      button.type = "button";
      button.onclick = () => {
        $("recent").open = false;
        activeCommand("recent", { index });
      };
      row.append(button);
      return row;
    });
    $("recent-list").replaceChildren(...nodes);
  });
}

function setImage(node, url) {
  if (url) {
    if (node.getAttribute("src") !== url) node.src = url;
  } else if (node.hasAttribute("src")) {
    node.removeAttribute("src");
  }
  node.hidden = !url;
}

function renderPreview(file, preview, open) {
  const image = preview?.kind === "image" ? preview.url : "";
  const excerpt = preview?.kind === "text" ? preview.text : null;
  setImage($("thumbnail"), file?.image ? image : "");
  $("file-kind").hidden = !$("thumbnail").hidden;
  if (file && open) {
    if (!previewDialog.open) previewDialog.showModal();
    text("preview-title", file.name);
    setImage($("preview-image"), image);
    $("preview-text").hidden = excerpt === null;
    text("preview-text", excerpt ?? "");
    $("preview-status").hidden = Boolean(preview);
  } else {
    setImage($("preview-image"), "");
    if (previewDialog.open) previewDialog.close("host");
  }
}

function renderSettings(settings, roots, error) {
  if (!settings) {
    if (settingsDialog.open) settingsDialog.close("host");
    currentSettings = null;
    return;
  }
  if (!currentSettings) {
    for (const key of settingsFields) settingsForm.elements.namedItem(key).value = settings.profile[key] ?? "";
    settingsForm.elements.theme.value = settings.theme;
    settingsForm.elements.startup.checked = settings.startup;
    settingsForm.elements.startup.disabled = !settings.startup_available;
    settingsForm.elements.allow.checked = settings.allow;
  }
  currentSettings = settings;
  changed("roots", [roots, settings.extra], ([base, extra]) => {
    const items = [
      ...base.map(({ kind, path }) => element("li", "", kind + " · " + path)),
      ...extra.map((path, index) => {
        const row = element("li");
        const remove = element("button", "ghost", "移除");
        remove.type = "button";
        remove.onclick = () => send("removeRoot", { index });
        row.append(element("span", "", "微信 · " + path), remove);
        return row;
      }),
    ];
    $("roots").replaceChildren(...items);
  });
  $("settings-error").hidden = !error;
  text("settings-error", error ?? "");
  if (!settingsDialog.open) settingsDialog.showModal();
}

window.renderReview = (data) => {
  const previous = active;
  state = data;
  active = data.active;
  const changedFile = previous?.id !== active?.id;
  document.documentElement.dataset.theme = data.theme;
  text("count", String(data.count));
  text("monitor", data.ready ? "监听中" : "正在读取");
  $("settings").disabled = !data.ready || data.working;
  for (const filter of filters) {
    pressed(filter, filter.dataset.filter === data.filter);
    filter.disabled = data.working;
  }
  renderInbox(data.items, active?.id, data.working);
  $("empty").hidden = Boolean(active);
  $("review").hidden = !active;
  if (active) {
    if (changedFile) {
      $("recent").open = false;
    }
    text("source-name", active.name);
    $("source-name").title = active.name;
    text("source-dir", active.source + " · " + active.parent);
    $("source-dir").title = active.parent;
    text("file-kind", active.kind);
    for (const [name, field] of Object.entries(fields)) {
      // 保留尚未被后端确认的输入。已同步的字段可以接收后台建议，即使仍有焦点。
      if (changedFile || document.activeElement !== field || field.value === previous?.[name]) {
        if (field.value !== active[name]) field.value = active[name];
      }
      field.disabled = data.working;
    }
    text("extension", active.extension);
    $("formats").hidden = !active.word;
    pressed($("original"), !active.pdf);
    pressed($("pdf"), active.pdf);
    $("new-folder").hidden = !active.planned;
    for (const name of ["original", "pdf", "preview", "preview-tile", "choose", "skip", "approve"]) $(name).disabled = data.working;
    $("retry").disabled = data.working || active.queued;
    $("recent").inert = data.working;
    const processing = active.pdf ? "正在导出 PDF…" : "正在移动文件…";
    text("note", data.working ? processing : active.queued ? "正在分析。你也可以直接修改归档信息。" : active.note || "请核对文件名和目标文件夹。");
    text("effect", data.working ? processing : active.pdf ? "转换完成后保留原 Word 文件。" : "批准后移动原文件。");
    text("approve", data.working ? processing : (active.planned ? "批准建夹并" : "批准并") + (active.pdf ? "导出 PDF" : "移动"));
    renderRecent(data.recent);
  } else {
    text("empty-title", !data.ready ? "正在读取收件箱…" : data.filter ? data.filter + "暂无待审批文件" : "暂无待审批文件");
    text("empty-text", data.ready && data.count ? "切换到「全部」可以查看其他来源的文件。" : "新文件就绪后会显示在这里。");
  }
  $("error").hidden = !data.error || Boolean(data.settings);
  text("error", data.error ?? "");
  $("receipt").hidden = !data.receipt;
  if (data.receipt) {
    text("receipt-name", data.receipt.label + " · " + data.receipt.name);
    text("receipt-path", data.receipt.path);
    $("receipt-path").title = data.receipt.path;
  }
  renderPreview(active, data.preview, data.preview_open);
  renderSettings(data.settings, data.roots, data.error);
};

$("original").onclick = () => activeCommand("format", { pdf: false });
$("pdf").onclick = () => activeCommand("format", { pdf: true });
$("retry").onclick = () => activeCommand("retry");
$("choose").onclick = () => activeCommand("choose");
$("skip").onclick = () => activeCommand("skip");
$("approve").onclick = () => activeCommand("approve");
$("preview").onclick = $("preview-tile").onclick = () => activeCommand("preview");
$("close-preview").onclick = () => send("closePreview");
$("settings").onclick = () => send("settings");
$("close-settings").onclick = () => send("closeSettings");
$("add-root").onclick = () => send("addRoot");
$("copy-path").onclick = async () => {
  const path = state?.receipt?.path;
  if (!path) return;
  if (navigator.clipboard) {
    try {
      await navigator.clipboard.writeText(path);
      return;
    } catch (_) {
      // The embedded browser may decline the clipboard permission.
    }
  }
  const field = element("textarea");
  field.value = path;
  $("receipt").append(field);
  field.select();
  document.execCommand("copy");
  field.remove();
};

previewDialog.addEventListener("cancel", (event) => { event.preventDefault(); send("closePreview"); });
settingsDialog.addEventListener("cancel", (event) => { event.preventDefault(); send("closeSettings"); });
settingsForm.onsubmit = (event) => {
  event.preventDefault();
  const values = settingsForm.elements;
  const profile = Object.fromEntries(settingsFields.map((key) => [key, values.namedItem(key).value]));
  send("saveSettings", { profile, theme: values.theme.value,
    startup: values.startup.checked, allow: values.allow.checked });
};

send("ready");
