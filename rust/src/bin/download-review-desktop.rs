#![windows_subsystem = "windows"]

fn main() {
    if let Err(err) = download_review::desktop_main() {
        use std::{ffi::OsStr, os::windows::ffi::OsStrExt};
        use windows_sys::Win32::UI::WindowsAndMessaging::{MB_ICONERROR, MessageBoxW};
        let wide = |s: &str| {
            OsStr::new(s)
                .encode_wide()
                .chain(std::iter::once(0))
                .collect::<Vec<_>>()
        };
        unsafe {
            MessageBoxW(
                std::ptr::null_mut(),
                wide(&err.to_string()).as_ptr(),
                wide("下载归档助手启动失败").as_ptr(),
                MB_ICONERROR,
            );
        }
        std::process::exit(1);
    }
}
