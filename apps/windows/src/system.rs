//! Small Windows integrations: single instance, autostart registry entry,
//! window icons from the exe's icon resource.

use windows::core::{w, HSTRING, PCWSTR};
use windows::Win32::Foundation::{GetLastError, ERROR_ALREADY_EXISTS, HANDLE};
use windows::Win32::System::Registry::{RegDeleteKeyValueW, RegSetKeyValueW, HKEY_CURRENT_USER, REG_SZ};
use windows::Win32::System::Threading::{CreateEventW, CreateMutexW, OpenEventW, SetEvent, WaitForSingleObject, EVENT_MODIFY_STATE, INFINITE};

const RUN_KEY: PCWSTR = w!("Software\\Microsoft\\Windows\\CurrentVersion\\Run");
const RUN_VALUE: PCWSTR = w!("ToasterMic");

/// `true` if this is the first instance. Otherwise the running instance is
/// asked to show its window.
pub fn claim_single_instance() -> bool {
    unsafe {
        let _mutex = CreateMutexW(None, true, w!("Local\\ToasterMic.Instance"));
        if GetLastError() == ERROR_ALREADY_EXISTS {
            if let Ok(event) = OpenEventW(EVENT_MODIFY_STATE, false, w!("Local\\ToasterMic.Show")) {
                let _ = SetEvent(event);
            }
            return false;
        }
        // The mutex handle is intentionally kept for the process lifetime.
        std::mem::forget(_mutex);
        true
    }
}

/// Calls `on_show` whenever a second instance is started. The thread sleeps
/// on a kernel event and costs nothing while waiting.
pub fn on_second_instance(on_show: impl Fn() + Send + 'static) {
    unsafe {
        let Ok(event) = CreateEventW(None, false, false, w!("Local\\ToasterMic.Show")) else { return };
        let event = SendHandle(event);
        std::thread::Builder::new()
            .name("toaster-instance".into())
            .spawn(move || {
                let event = event;
                loop {
                    WaitForSingleObject(event.0, INFINITE);
                    on_show();
                }
            })
            .ok();
    }
}

struct SendHandle(HANDLE);
unsafe impl Send for SendHandle {}

pub fn set_autostart(enabled: bool) -> windows::core::Result<()> {
    unsafe {
        if enabled {
            let exe = std::env::current_exe().map_err(|e| windows::core::Error::new(windows::core::HRESULT(-1), e.to_string()))?;
            let command = format!("\"{}\" --tray", exe.display());
            let wide: Vec<u16> = command.encode_utf16().chain(std::iter::once(0)).collect();
            RegSetKeyValueW(HKEY_CURRENT_USER, RUN_KEY, RUN_VALUE, REG_SZ.0, Some(wide.as_ptr() as *const _), (wide.len() * 2) as u32)
                .ok()
        } else {
            let r = RegDeleteKeyValueW(HKEY_CURRENT_USER, RUN_KEY, RUN_VALUE);
            if r.is_ok() || r == windows::Win32::Foundation::ERROR_FILE_NOT_FOUND {
                Ok(())
            } else {
                r.ok()
            }
        }
    }
}

/// Gives this thread's visible windows the exe's icon (resource id 1) as big
/// and small icon, so the taskbar shows a crisp icon at every DPI.
pub fn apply_window_icons() {
    use windows::core::BOOL;
    use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::System::Threading::GetCurrentThreadId;
    use windows::Win32::UI::WindowsAndMessaging::{
        EnumThreadWindows, GetSystemMetrics, IsWindowVisible, LoadImageW, SendMessageW, ICON_BIG, ICON_SMALL, IMAGE_ICON,
        LR_DEFAULTCOLOR, SM_CXICON, SM_CXSMICON, WM_SETICON,
    };

    unsafe extern "system" fn each(hwnd: HWND, _: LPARAM) -> BOOL {
        unsafe {
            if IsWindowVisible(hwnd).as_bool() {
                let Ok(module) = GetModuleHandleW(None) else { return BOOL(1) };
                for (kind, metric) in [(ICON_BIG, SM_CXICON), (ICON_SMALL, SM_CXSMICON)] {
                    let size = GetSystemMetrics(metric);
                    // MAKEINTRESOURCE(1)
                    let id = PCWSTR(1 as *const u16);
                    if let Ok(icon) = LoadImageW(Some(module.into()), id, IMAGE_ICON, size, size, LR_DEFAULTCOLOR) {
                        SendMessageW(hwnd, WM_SETICON, Some(WPARAM(kind as usize)), Some(LPARAM(icon.0 as isize)));
                    }
                }
            }
            BOOL(1)
        }
    }
    unsafe {
        let _ = EnumThreadWindows(GetCurrentThreadId(), Some(each), LPARAM(0));
    }
}

pub fn hstring(s: &str) -> HSTRING {
    HSTRING::from(s)
}

/// Name of this computer as Windows shows it.
pub fn computer_name() -> String {
    use windows::core::PWSTR;
    use windows::Win32::System::SystemInformation::{ComputerNamePhysicalDnsHostname, GetComputerNameExW};
    let mut buf = [0u16; 256];
    let mut len = buf.len() as u32;
    let name = unsafe { GetComputerNameExW(ComputerNamePhysicalDnsHostname, Some(PWSTR(buf.as_mut_ptr())), &mut len) }
        .map(|_| String::from_utf16_lossy(&buf[..len as usize]))
        .unwrap_or_default();
    if name.is_empty() { std::env::var("COMPUTERNAME").unwrap_or_default() } else { name }
}
