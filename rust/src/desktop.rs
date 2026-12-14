use anyhow::{Result, ensure};
use std::{cell::Cell, ffi::OsStr, path::Path, ptr::null_mut, sync::mpsc::Sender};
use windows_sys::Win32::{
    Foundation::{
        CloseHandle, ERROR_ALREADY_EXISTS, GetLastError, HANDLE, HWND, LPARAM, LRESULT, POINT,
        WPARAM,
    },
    System::Threading::{CreateEventW, CreateMutexW, SetEvent, WaitForSingleObject},
    UI::{
        Shell::{
            DefSubclassProc, NIF_ICON, NIF_INFO, NIF_MESSAGE, NIF_TIP, NIIF_INFO, NIM_ADD,
            NIM_DELETE, NIM_MODIFY, NIN_BALLOONUSERCLICK, NOTIFYICONDATAW, RemoveWindowSubclass,
            SetWindowSubclass, Shell_NotifyIconW,
        },
        WindowsAndMessaging::{
            AppendMenuW, CreatePopupMenu, DestroyIcon, DestroyMenu, GetCursorPos, HICON,
            IDI_APPLICATION, IMAGE_ICON, LR_LOADFROMFILE, LoadIconW, LoadImageW, MF_SEPARATOR,
            MF_STRING, RegisterWindowMessageW, SetForegroundWindow, TPM_NONOTIFY, TPM_RETURNCMD,
            TPM_RIGHTBUTTON, TrackPopupMenu, WM_APP, WM_LBUTTONUP, WM_RBUTTONUP,
        },
    },
};
use winreg::{
    RegKey,
    enums::{HKEY_CURRENT_USER, KEY_SET_VALUE},
};

use crate::files::wide;

pub type Wake = std::sync::Arc<dyn Fn() + Send + Sync>;

pub const TITLE: &str = "下载归档助手";
const RUN: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
const CALLBACK: u32 = WM_APP + 57;

pub fn startup_enabled() -> bool {
    RegKey::predef(HKEY_CURRENT_USER)
        .open_subkey(RUN)
        .and_then(|reg| reg.get_value::<String, _>(TITLE))
        .is_ok()
}

pub fn set_startup(enabled: bool, exe: &Path) -> Result<()> {
    let (key, _) =
        RegKey::predef(HKEY_CURRENT_USER).create_subkey_with_flags(RUN, KEY_SET_VALUE)?;
    if enabled {
        key.set_value(TITLE, &format!("\"{}\" --tray", exe.display()))?;
    } else if let Err(error) = key.delete_value(TITLE)
        && error.kind() != std::io::ErrorKind::NotFound
    {
        return Err(error.into());
    }
    Ok(())
}

struct WinHandle(HANDLE);

impl Drop for WinHandle {
    fn drop(&mut self) {
        unsafe {
            CloseHandle(self.0);
        }
    }
}

pub struct Instance {
    _mutex: WinHandle,
    show: WinHandle,
    primary: bool,
}

impl Instance {
    pub fn new(isolated: bool, home: &Path, silent: bool) -> Result<Option<Self>> {
        let name = if isolated {
            format!(
                r"Local\THMDownloadReview-{}",
                &crate::rules::key(&home.to_string_lossy())?[..16]
            )
        } else {
            r"Local\THMDownloadReview".to_owned()
        };
        let mutex_name = wide(OsStr::new(&name));
        let event_name = wide(OsStr::new(&format!("{name}.Show")));
        let handle = unsafe { CreateMutexW(null_mut(), 0, mutex_name.as_ptr()) };
        let status = unsafe { GetLastError() };
        ensure!(!handle.is_null(), "无法创建应用互斥量：{status}");
        let mutex = WinHandle(handle);
        let show = unsafe { CreateEventW(null_mut(), 0, 0, event_name.as_ptr()) };
        ensure!(!show.is_null(), "无法创建应用事件");
        let instance = Self {
            _mutex: mutex,
            show: WinHandle(show),
            primary: status != ERROR_ALREADY_EXISTS,
        };
        if !instance.primary {
            if !silent {
                unsafe {
                    SetEvent(instance.show.0);
                }
            }
            return Ok(None);
        }
        Ok(Some(instance))
    }

    pub fn listen(&self, context: Wake, sender: Sender<Action>) {
        let handle = self.show.0 as usize;
        std::thread::spawn(move || {
            // The process holds the handle until the GUI has shut down.
            while unsafe { WaitForSingleObject(handle as HANDLE, u32::MAX) } == 0 {
                if sender.send(Action::Open).is_err() {
                    break;
                }
                context();
            }
        });
    }
}

#[derive(Clone, Copy)]
pub enum Action {
    Open,
    Settings,
    Notification,
    Quit,
}

struct TrayState {
    hwnd: HWND,
    icon: HICON,
    owned_icon: bool,
    taskbar_created: u32,
    ready: Cell<bool>,
    sender: Sender<Action>,
    context: Wake,
}

pub struct Tray(Box<TrayState>);

impl Tray {
    pub fn new(hwnd: HWND, path: &Path, sender: Sender<Action>, context: Wake) -> Result<Self> {
        let name = wide(path.as_os_str());
        let file_icon = unsafe {
            LoadImageW(
                null_mut(),
                name.as_ptr(),
                IMAGE_ICON,
                32,
                32,
                LR_LOADFROMFILE,
            )
        };
        let icon = if file_icon.is_null() {
            unsafe { LoadIconW(null_mut(), IDI_APPLICATION) }
        } else {
            file_icon
        };
        let msg = wide(OsStr::new("TaskbarCreated"));
        let state = Box::new(TrayState {
            hwnd,
            icon,
            owned_icon: !file_icon.is_null(),
            taskbar_created: unsafe { RegisterWindowMessageW(msg.as_ptr()) },
            ready: Cell::new(false),
            sender,
            context,
        });
        let data = &*state as *const TrayState as usize;
        let tray = Self(state);
        ensure!(
            unsafe { SetWindowSubclass(hwnd, Some(tray_proc), 1, data) } != 0,
            "无法创建系统托盘"
        );
        tray.0.add();
        Ok(tray)
    }

    pub fn ready(&self) -> bool {
        self.0.ready.get()
    }

    pub fn count(&self, count: usize) {
        let mut data = self.0.data();
        data.uFlags = NIF_TIP;
        write_wide(&mut data.szTip, &format!("{TITLE} · {count} 个文件待审批"));
        unsafe {
            Shell_NotifyIconW(NIM_MODIFY, &data);
        }
    }

    pub fn notify(&self, title: &str, message: &str) -> bool {
        let mut data = self.0.data();
        data.uFlags = NIF_INFO;
        data.dwInfoFlags = NIIF_INFO;
        write_wide(&mut data.szInfoTitle, title);
        write_wide(&mut data.szInfo, message);
        unsafe { Shell_NotifyIconW(NIM_MODIFY, &data) != 0 }
    }
}

impl TrayState {
    fn data(&self) -> NOTIFYICONDATAW {
        let mut data: NOTIFYICONDATAW = unsafe { std::mem::zeroed() };
        data.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
        data.hWnd = self.hwnd;
        data.uID = 1;
        data
    }

    fn add(&self) {
        let mut data = self.data();
        data.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP;
        data.uCallbackMessage = CALLBACK;
        data.hIcon = self.icon;
        write_wide(&mut data.szTip, TITLE);
        self.ready
            .set(unsafe { Shell_NotifyIconW(NIM_ADD, &data) } != 0);
    }
}

impl Drop for Tray {
    fn drop(&mut self) {
        unsafe {
            RemoveWindowSubclass(self.0.hwnd, Some(tray_proc), 1);
            Shell_NotifyIconW(NIM_DELETE, &self.0.data());
            if self.0.owned_icon {
                DestroyIcon(self.0.icon);
            }
        }
    }
}

fn write_wide(target: &mut [u16], text: &str) {
    let cap = target.len() - 1;
    for (slot, value) in target[..cap].iter_mut().zip(text.encode_utf16()) {
        *slot = value;
    }
}

unsafe extern "system" fn tray_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    _id: usize,
    data: usize,
) -> LRESULT {
    let tray = unsafe { &*(data as *const TrayState) };
    if msg == tray.taskbar_created && msg != 0 {
        tray.add();
        (tray.context)();
    } else if msg == CALLBACK {
        let action = match lparam as u32 {
            WM_LBUTTONUP => Some(Action::Open),
            NIN_BALLOONUSERCLICK => Some(Action::Notification),
            WM_RBUTTONUP => tray_menu(hwnd),
            _ => None,
        };
        if let Some(action) = action {
            let _ = tray.sender.send(action);
            (tray.context)();
        }
        return 0;
    }
    unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) }
}

fn tray_menu(hwnd: HWND) -> Option<Action> {
    unsafe {
        let menu = CreatePopupMenu();
        if menu.is_null() {
            return None;
        }
        for (id, text) in [(1, "打开收件箱"), (2, "设置…"), (0, ""), (3, "退出助手")] {
            if id == 0 {
                AppendMenuW(menu, MF_SEPARATOR, 0, std::ptr::null());
            } else {
                AppendMenuW(menu, MF_STRING, id, wide(OsStr::new(text)).as_ptr());
            }
        }
        let mut position = POINT { x: 0, y: 0 };
        GetCursorPos(&mut position);
        SetForegroundWindow(hwnd);
        let chosen = TrackPopupMenu(
            menu,
            TPM_RETURNCMD | TPM_NONOTIFY | TPM_RIGHTBUTTON,
            position.x,
            position.y,
            0,
            hwnd,
            std::ptr::null(),
        );
        DestroyMenu(menu);
        match chosen {
            1 => Some(Action::Open),
            2 => Some(Action::Settings),
            3 => Some(Action::Quit),
            _ => None,
        }
    }
}
