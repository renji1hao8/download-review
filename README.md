# 下载归档助手

这款 Windows 桌面工具把新下载的文件和微信收到的附件放进同一个待审批列表。你可以预览内容、粘贴老师的命名要求，再核对文件名和去向。**只有你批准后，助手才会创建缺少的目标文件夹并移动文件。**

Rust 负责监听目录、生成建议和操作文件。桌面界面使用 WebView2 加载内嵌的 HTML、CSS 和 JavaScript。

## 构建与安装

准备 Windows x64、Microsoft Edge WebView2 运行时，以及当前稳定版 Rust 工具链和 Cargo。在仓库根目录打开 PowerShell，构建发布版并运行库测试。

```powershell
.\rust\build.ps1 -Test
```

选择一个当前用户可写的安装目录，把以下五个文件放在一起。

| 来源 | 要复制的文件 |
| --- | --- |
| `rust\target-release\release\` | `download-review-desktop.exe`、`download-review.exe`、`WebView2Loader.dll` |
| 仓库根目录 | `archive-tool.cmd`、`下载归档助手.ico` |

双击 `download-review-desktop.exe` 打开收件箱。首次使用新数据库时，助手会记录监听目录里已有的文件。要试用归档流程，等收件箱加载完毕后，再往“下载”文件夹放一份测试文件。

## 归档一份作业

1. 在收件箱选中文件，点 **预览** 查看图片、文档文字或 PDF 首页。微信附件存在其他位置时，可在 **设置 → 添加微信目录** 中补充路径。
2. 将老师的原话粘贴到 **老师的命名要求**，点 **生成建议**。例如，输入“按学号-姓名-实验一命名”，然后核对 **提交文件名**，补齐缺少的字段。
3. 在 **目标文件夹** 输入或粘贴完整路径，也可以点 **最近** 或 **浏览** 选择目录。如果界面显示 **批准后新建**，请先检查路径拼写。
4. 点 **批准并移动** 或 **批准建夹并移动**。助手会再次检查源文件是否变化，遇到同名目标会停止，避免覆盖。暂时不想处理时可点 **跳过**。

对 `.doc` 和 `.docx`，可以改选 **导出 PDF**。批准后，助手会调用 LibreOffice 将 PDF 写入目标目录，原 Word 文件留在原处。PDF 首页预览需要 `pdftoppm.exe`，PDF 文字提取需要 `pdftotext.exe`，可将这两个工具所在的目录加入 `PATH`。

助手通过文件系统通知跟踪变化，并定期复查目录。文件大小和时间戳稳定至少 750 毫秒后，助手才会处理新文件。窗口隐藏到托盘约 30 秒后，助手会释放 WebView2 界面和预览缓存，后台继续监听。可在设置中启用 **登录 Windows 后在托盘运行**。

## Codex Luna 与隐私

桌面端先尝试用本地规则生成建议。线索不足时，助手可能在批准归档前自动调用本机 Codex CLI，使用 `gpt-6-luna` 建议目录和文件名。使用这项功能需要已登录且能访问该模型的 Codex CLI。调用失败时仍可手动填写。

**新数据库默认关闭正文发送，升级时保留已有偏好。** 在设置中勾选 **文件名不足时，允许向 Codex Luna 发送正文片段** 后，助手可以提取正文节选并随请求发送。即使关闭此选项，请求仍可能包含原文件名、候选目录名称、近期使用的目录编号、粘贴的命名要求和已填写的个人资料。若只想在本地试算，请使用下方不带 `--ai` 的命令行预览。

助手默认将收件箱、设置和审批历史保存在 EXE 旁的 `review.sqlite3`。分享程序时请只复制安装清单中的五个文件。需要调整路径时，在启动前设置相应的环境变量。

| 可选环境变量 | 用途 |
| --- | --- |
| `DOWNLOAD_REVIEW_COURSES` | 指定查找课程目录的根路径，默认为 Windows 文档目录下的“课程归档” |
| `DOWNLOAD_REVIEW_HOME` | 指定数据目录，桌面端也会从这里读取 `下载归档助手.ico` |
| `DOWNLOAD_REVIEW_CODEX` | 指定 `codex.exe` 的完整路径 |

## 命令行预览

命令行以只读方式打开数据库。首次使用前，请先启动桌面端，等收件箱完成初始化。若只希望本地试算，请退出托盘程序，再在安装目录打开 PowerShell，使用第一条命令。将示例路径替换为已有文件。

命令返回 JSON，`preview` 只生成方案，实际归档仍需在桌面端批准。

```powershell
.\archive-tool.cmd preview ".\实验报告.docx" --rule "按学号-姓名-实验一命名" --no-content
.\archive-tool.cmd preview ".\实验报告.docx" --rule-file ".\命名要求.txt" --ai --no-content
.\archive-tool.cmd recent
.\archive-tool.cmd history
```

- `preview` 每次接受一个文件。`--rule` 和 `--rule-file` 二选一，也可以都省略。`--rule-file -` 从标准输入读取 UTF-8 文本。
- 默认只用本地规则。返回 `status: needs_model` 表示还需要判断，输出中包含候选路径和模型上下文。加上 `--ai` 后，助手才会在需要时调用 Codex。`--no-content` 对本次预览禁用正文节选。
- 返回 `status: preview` 时，可检查 `output_path` 和 `already_exists`，核对拟用路径以及是否已有同名文件。
- `recent` 列出最近用过且仍存在的最多 5 个不同目录。`history` 列出最近 20 条审批记录。
