//! Small Win32 helpers shared by the modules.

use windows::core::{Param, GUID, HSTRING, PCWSTR, PWSTR};
use windows::Win32::Foundation::{
    CloseHandle, COLORREF, FILETIME, HANDLE, HWND, LPARAM, POINT, RECT, WPARAM,
};
use windows::Win32::Graphics::Gdi::{
    CreateFontW, DrawTextW, CLEARTYPE_QUALITY, CLIP_DEFAULT_PRECIS, DEFAULT_CHARSET,
    DRAW_TEXT_FORMAT, DT_NOPREFIX, FONT_WEIGHT, HDC, HFONT, OUT_DEFAULT_PRECIS,
};
use windows::Win32::System::Registry::{
    RegCloseKey, RegCreateKeyExW, RegGetValueW, RegSetValueExW, HKEY, HKEY_CURRENT_USER,
    KEY_SET_VALUE, REG_OPTION_NON_VOLATILE, REG_ROUTINE_FLAGS, REG_VALUE_TYPE, RRF_RT_REG_BINARY,
    RRF_RT_REG_DWORD, RRF_RT_REG_QWORD, RRF_RT_REG_SZ,
};
use windows::Win32::System::Threading::{
    OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows::Win32::UI::HiDpi::{
    SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetClassNameW, GetForegroundWindow, GetWindowTextW, GetWindowThreadProcessId, PostMessageW,
};

/// Window class of Beckon's hidden main window. The guard and the CLI find it by this name.
pub const MAIN_CLASS: &str = "Beckon.Main";

pub fn enable_per_monitor_dpi() {
    // Fails harmlessly if a manifest already set it.
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
}

pub fn wide(s: &str) -> HSTRING {
    HSTRING::from(s)
}

pub fn pcwstr(s: &HSTRING) -> PCWSTR {
    PCWSTR(s.as_ptr())
}

pub fn hwnd_to_isize(h: HWND) -> isize {
    h.0 as isize
}

/// Whether the window in front belongs to a program running as administrator.
/// While it does, Windows keeps mouse and keyboard input from Beckon's hooks.
pub fn admin_in_front() -> bool {
    thread_local! {
        static LAST: std::cell::Cell<(isize, u32, bool)> = const { std::cell::Cell::new((0, 0, false)) };
    }
    unsafe {
        let hwnd = GetForegroundWindow();
        let pid = pid_of(hwnd);
        if hwnd.is_invalid() || pid == 0 || pid == std::process::id() {
            return false;
        }
        let (h, p, known) = LAST.with(|c| c.get());
        if (h, p) == (hwnd.0 as isize, pid) {
            return known;
        }
        let admin = is_admin(pid) && !is_admin(std::process::id());
        LAST.with(|c| c.set((hwnd.0 as isize, pid, admin)));
        admin
    }
}

/// Whether process `pid` runs with administrator rights.
fn is_admin(pid: u32) -> bool {
    use windows::Win32::Foundation::E_ACCESSDENIED;
    use windows::Win32::Security::{
        GetTokenInformation, TokenElevation, TOKEN_ELEVATION, TOKEN_QUERY,
    };
    use windows::Win32::System::Threading::OpenProcessToken;
    // An ordinary program may not even look at an administrator's token.
    let denied = |e: windows::core::Error| e.code() == E_ACCESSDENIED;
    unsafe {
        let process = match OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) {
            Ok(h) => h,
            Err(e) => return denied(e),
        };
        let mut token = HANDLE::default();
        let opened = OpenProcessToken(process, TOKEN_QUERY, &mut token);
        let _ = CloseHandle(process);
        if let Err(e) = opened {
            return denied(e);
        }
        let mut info = TOKEN_ELEVATION::default();
        let mut len = 0u32;
        let read = GetTokenInformation(
            token,
            TokenElevation,
            Some(&mut info as *mut _ as *mut _),
            std::mem::size_of::<TOKEN_ELEVATION>() as u32,
            &mut len,
        );
        let _ = CloseHandle(token);
        read.is_ok() && info.TokenIsElevated != 0
    }
}

pub fn isize_to_hwnd(v: isize) -> HWND {
    HWND(v as *mut core::ffi::c_void)
}

/// The process a window belongs to (0 if the window is gone).
pub fn pid_of(hwnd: HWND) -> u32 {
    let mut pid = 0u32;
    unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
    pid
}

/// Whether the window is one of this process's own.
pub fn is_own(hwnd: HWND) -> bool {
    pid_of(hwnd) == std::process::id()
}

/// Posts a message, for when it doesn't matter whether the window is still there.
pub fn post(hwnd: HWND, msg: u32, wparam: usize, lparam: isize) {
    let _ = unsafe { PostMessageW(Some(hwnd), msg, WPARAM(wparam), LPARAM(lparam)) };
}

/// The text up to the first NUL, or all of it.
pub fn from_wide(units: &[u16]) -> String {
    let n = units.iter().position(|c| *c == 0).unwrap_or(units.len());
    String::from_utf16_lossy(&units[..n])
}

/// The UTF-16 text in `bytes` up to the first NUL, or all of it.
pub fn from_wide_bytes(bytes: &[u8]) -> String {
    let units: Vec<u16> = bytes
        .chunks_exact(2)
        .map(|c| u16::from_le_bytes([c[0], c[1]]))
        .take_while(|c| *c != 0)
        .collect();
    String::from_utf16_lossy(&units)
}

/// A timer for checks that can wait: it may come up to half of `ms` late, so
/// that Windows wakes the processor once for several of them.
pub fn set_lazy_timer(hwnd: HWND, id: usize, ms: u32) {
    use windows::Win32::UI::WindowsAndMessaging::SetCoalescableTimer;
    unsafe {
        SetCoalescableTimer(Some(hwnd), id, ms, None, (ms / 2).min(15_000));
    }
}

/// Copies a string Windows allocated, and frees it. None if it is null or not
/// valid UTF-16.
pub fn take_pwstr(p: PWSTR) -> Option<String> {
    if p.is_null() {
        return None;
    }
    unsafe {
        let s = p.to_string().ok();
        windows::Win32::System::Com::CoTaskMemFree(Some(p.0 as *const _));
        s
    }
}

/// [`take_pwstr`], with "" for None.
pub fn take_text(p: PWSTR) -> String {
    take_pwstr(p).unwrap_or_default()
}

/// Where to put something `size` long that should start at `pos`, so that it
/// stays between `lo` and `hi` with `gap` to spare. Too big for that, it
/// starts at (or near) `lo`. Unlike a bare `clamp`, any numbers will do.
pub fn keep_inside(pos: i32, size: i32, lo: i32, hi: i32, gap: i32) -> i32 {
    let max = (hi - size - gap).max(lo);
    pos.clamp((lo + gap).min(max), max)
}

/// A window's title ("" if it has none).
pub fn window_text(hwnd: HWND) -> String {
    let mut buf = [0u16; 512];
    let n = unsafe { GetWindowTextW(hwnd, &mut buf) };
    String::from_utf16_lossy(&buf[..n.clamp(0, buf.len() as i32) as usize])
}

/// A window's class name ("" if the window is gone).
pub fn class_name(hwnd: HWND) -> String {
    let mut buf = [0u16; 256];
    let n = unsafe { GetClassNameW(hwnd, &mut buf) };
    String::from_utf16_lossy(&buf[..n.clamp(0, buf.len() as i32) as usize])
}

/// Full path of the exe behind an open process handle (needs
/// PROCESS_QUERY_LIMITED_INFORMATION).
pub fn process_image(h: HANDLE) -> Option<String> {
    let mut buf = [0u16; 1024];
    let mut len = buf.len() as u32;
    unsafe { QueryFullProcessImageNameW(h, PROCESS_NAME_WIN32, PWSTR(buf.as_mut_ptr()), &mut len) }
        .ok()?;
    Some(String::from_utf16_lossy(
        &buf[..(len as usize).min(buf.len())],
    ))
}

/// A FILETIME as one number: 100 ns steps.
pub fn filetime(t: FILETIME) -> u64 {
    (t.dwHighDateTime as u64) << 32 | t.dwLowDateTime as u64
}

/// When a process started (as a FILETIME): with its id, that names it for good.
pub fn process_started(h: HANDLE) -> Option<u64> {
    let [mut created, mut ended, mut kernel, mut user] = [FILETIME::default(); 4];
    unsafe {
        windows::Win32::System::Threading::GetProcessTimes(
            h,
            &mut created,
            &mut ended,
            &mut kernel,
            &mut user,
        )
    }
    .ok()?;
    Some(filetime(created))
}

/// Full path of process `pid`'s exe.
pub fn exe_of_pid(pid: u32) -> Option<String> {
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let path = process_image(h);
        let _ = CloseHandle(h);
        path
    }
}

/// Full path of the exe whose window is in front.
pub fn front_exe() -> Option<String> {
    let pid = pid_of(unsafe { GetForegroundWindow() });
    (pid != 0).then(|| exe_of_pid(pid)).flatten()
}

/// The point (in pixels) packed in a mouse message's LPARAM.
pub fn lparam_point(lparam: LPARAM) -> POINT {
    POINT {
        x: (lparam.0 & 0xFFFF) as i16 as i32,
        y: ((lparam.0 >> 16) & 0xFFFF) as i16 as i32,
    }
}

/// [`lparam_point`] as floats.
pub fn lparam_xy(lparam: LPARAM) -> (f32, f32) {
    let p = lparam_point(lparam);
    (p.x as f32, p.y as f32)
}

/// [`lparam_point`] in DIPs, for a window at `scale` (DPI / 96).
pub fn lparam_dip(lparam: LPARAM, scale: f32) -> (f32, f32) {
    let (x, y) = lparam_xy(lparam);
    (x / scale, y / scale)
}

/// The signed wheel distance in a WM_MOUSEWHEEL WPARAM (120 per notch).
pub fn wheel_delta(wparam: WPARAM) -> i32 {
    ((wparam.0 >> 16) & 0xFFFF) as i16 as i32
}

/// Splits a command line into its program (or file) and the arguments. The
/// path may have spaces without quotes, as Run entries often do: it then ends
/// at the first word that ends in ".exe". A line without one is all file.
pub fn split_command(line: &str) -> (&str, &str) {
    let line = line.trim();
    if let Some(rest) = line.strip_prefix('"') {
        let (file, args) = rest.split_once('"').unwrap_or((rest, ""));
        return (file, args.trim());
    }
    let end = line
        .to_ascii_lowercase()
        .match_indices(".exe")
        .map(|(i, m)| i + m.len())
        .find(|&end| line[end..].is_empty() || line[end..].starts_with(char::is_whitespace))
        .unwrap_or(line.len());
    (&line[..end], line[end..].trim())
}

/// Adds a turn of the wheel, `by` steps, to what is left in `part`, and takes
/// the whole steps out. Touchpads and fine wheels send many small turns.
pub fn whole_steps(part: &mut f32, by: f32) -> isize {
    if *part * by < 0.0 {
        *part = 0.0; // turned back
    }
    *part += by;
    // Thirds of a step must still add up to one.
    let whole = (*part + 0.001f32.copysign(*part)).trunc();
    *part -= whole;
    whole as isize
}

/// The whole steps in a WM_MOUSEWHEEL turn, with `per_notch` of them to a
/// notch of a plain wheel; up is positive. For what moves in steps: what is
/// left over counts toward the next turn.
pub fn wheel_steps(wparam: WPARAM, per_notch: f32) -> i32 {
    thread_local! {
        // One wheel turns over one thing at a time.
        static PART: std::cell::Cell<f32> = const { std::cell::Cell::new(0.0) };
    }
    let mut part = PART.get();
    let steps = whole_steps(&mut part, wheel_delta(wparam) as f32 / 120.0 * per_notch);
    PART.set(part);
    steps as i32
}

/// Reads a registry value into `out`; returns the byte count read.
fn reg_read(
    root: HKEY,
    key: impl Param<PCWSTR>,
    name: impl Param<PCWSTR>,
    kind: REG_ROUTINE_FLAGS,
    out: *mut core::ffi::c_void,
    size: u32,
) -> Option<u32> {
    let mut size = size;
    let out = (!out.is_null()).then_some(out);
    unsafe { RegGetValueW(root, key, name, kind, None, out, Some(&mut size)) }
        .ok()
        .ok()?;
    Some(size)
}

/// A number in the registry; `T` is as long as `kind` says.
fn reg_number<T: Default>(
    root: HKEY,
    key: impl Param<PCWSTR>,
    name: impl Param<PCWSTR>,
    kind: REG_ROUTINE_FLAGS,
) -> Option<T> {
    let mut v = T::default();
    let size = std::mem::size_of::<T>() as u32;
    reg_read(root, key, name, kind, &mut v as *mut T as *mut _, size)?;
    Some(v)
}

/// A REG_DWORD value.
pub fn reg_dword(root: HKEY, key: impl Param<PCWSTR>, name: impl Param<PCWSTR>) -> Option<u32> {
    reg_number(root, key, name, RRF_RT_REG_DWORD)
}

/// A REG_QWORD value.
pub fn reg_qword(root: HKEY, key: impl Param<PCWSTR>, name: impl Param<PCWSTR>) -> Option<u64> {
    reg_number(root, key, name, RRF_RT_REG_QWORD)
}

/// The full path of a program in System32. Started by its name alone, one next
/// to beckon.exe or in the current folder would come first.
pub fn system_program(name: &str) -> std::path::PathBuf {
    system_dir().join(name)
}

pub fn system_dir() -> std::path::PathBuf {
    use windows::Win32::System::SystemInformation::GetSystemDirectoryW;
    let mut buf = [0u16; 260];
    let n = unsafe { GetSystemDirectoryW(Some(&mut buf)) } as usize;
    if n == 0 || n > buf.len() {
        return r"C:\Windows\System32".into();
    }
    String::from_utf16_lossy(&buf[..n]).into()
}

/// A REG_SZ value of up to 1023 characters.
pub fn reg_string(root: HKEY, key: impl Param<PCWSTR>, name: impl Param<PCWSTR>) -> Option<String> {
    let mut buf = [0u16; 1024];
    let size = reg_read(
        root,
        key,
        name,
        RRF_RT_REG_SZ,
        buf.as_mut_ptr() as *mut _,
        (buf.len() * 2) as u32,
    )?;
    let n = (size as usize / 2).saturating_sub(1).min(buf.len());
    Some(String::from_utf16_lossy(&buf[..n]))
}

/// A REG_BINARY value of any size.
pub fn reg_binary(
    root: HKEY,
    key: impl Param<PCWSTR> + Copy,
    name: impl Param<PCWSTR> + Copy,
) -> Option<Vec<u8>> {
    let len = reg_read(root, key, name, RRF_RT_REG_BINARY, std::ptr::null_mut(), 0)?;
    let mut buf = vec![0u8; len as usize];
    let got = reg_read(
        root,
        key,
        name,
        RRF_RT_REG_BINARY,
        buf.as_mut_ptr() as *mut _,
        len,
    )?;
    buf.truncate(got as usize);
    Some(buf)
}

/// Writes a value of the account's own registry, and makes its key if needed.
pub fn reg_set(
    key: impl Param<PCWSTR>,
    name: &str,
    kind: REG_VALUE_TYPE,
    data: &[u8],
) -> windows::core::Result<()> {
    let mut h = HKEY::default();
    unsafe {
        RegCreateKeyExW(
            HKEY_CURRENT_USER,
            key,
            None,
            None,
            REG_OPTION_NON_VOLATILE,
            KEY_SET_VALUE,
            None,
            &mut h,
            None,
        )
        .ok()?;
        let r = RegSetValueExW(h, &HSTRING::from(name), None, kind, Some(data));
        let _ = RegCloseKey(h);
        r.ok()
    }
}

/// A color as GDI wants it, without its opacity.
pub fn colorref(c: crate::render::Rgba) -> COLORREF {
    let b = |v: f32| (v.clamp(0.0, 1.0) * 255.0).round() as u32;
    COLORREF(b(c.0) | (b(c.1) << 8) | (b(c.2) << 16))
}

/// A GDI font, `px` high.
pub fn font(px: i32, weight: FONT_WEIGHT, face: PCWSTR) -> HFONT {
    unsafe {
        CreateFontW(
            -px,
            0,
            0,
            0,
            weight.0 as i32,
            0,
            0,
            0,
            DEFAULT_CHARSET,
            OUT_DEFAULT_PRECIS,
            CLIP_DEFAULT_PRECIS,
            CLEARTYPE_QUALITY,
            0,
            face,
        )
    }
}

/// Text with GDI, in the font and color that `hdc` has.
pub fn draw_text(hdc: HDC, text: &str, mut r: RECT, how: DRAW_TEXT_FORMAT) {
    // DrawTextW reads the first unit even when the length is 0, and an empty
    // Vec points nowhere.
    if text.is_empty() {
        return;
    }
    let mut t: Vec<u16> = text.encode_utf16().collect();
    unsafe {
        DrawTextW(hdc, &mut t, &mut r, how | DT_NOPREFIX);
    }
}

/// A thread that may use COM (and Windows Runtime) objects.
pub fn spawn_com(
    name: &str,
    f: impl FnOnce() + Send + 'static,
) -> std::io::Result<std::thread::JoinHandle<()>> {
    use windows::Win32::System::Com::{CoInitializeEx, COINIT_MULTITHREADED};
    std::thread::Builder::new()
        .name(name.into())
        .spawn(move || {
            unsafe {
                let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            }
            f()
        })
}

/// A GUID from its 16 bytes.
pub fn guid_from(b: &[u8]) -> GUID {
    GUID::from_values(
        u32::from_le_bytes([b[0], b[1], b[2], b[3]]),
        u16::from_le_bytes([b[4], b[5]]),
        u16::from_le_bytes([b[6], b[7]]),
        [b[8], b[9], b[10], b[11], b[12], b[13], b[14], b[15]],
    )
}

/// Registers window class `class` (a no-op if it already exists) with the
/// arrow cursor.
pub fn register_class(
    class: &str,
    proc_: windows::Win32::UI::WindowsAndMessaging::WNDPROC,
    style: windows::Win32::UI::WindowsAndMessaging::WNDCLASS_STYLES,
) -> windows::core::Result<()> {
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::UI::WindowsAndMessaging::{
        LoadCursorW, RegisterClassExW, IDC_ARROW, WNDCLASSEXW,
    };
    unsafe {
        let instance = GetModuleHandleW(None)?;
        let name = wide(class);
        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            style,
            lpfnWndProc: proc_,
            hInstance: instance.into(),
            hCursor: LoadCursorW(None, IDC_ARROW)?,
            lpszClassName: pcwstr(&name),
            ..Default::default()
        };
        RegisterClassExW(&wc);
    }
    Ok(())
}

/// The top-level windows of `class`, front to back.
pub fn windows_of_class(class: windows::core::PCWSTR) -> impl Iterator<Item = HWND> {
    use windows::Win32::UI::WindowsAndMessaging::FindWindowExW;
    let next = move |after| {
        unsafe { FindWindowExW(None, after, class, None) }
            .ok()
            .filter(|h| !h.is_invalid())
    };
    std::iter::successors(next(None), move |h| next(Some(*h)))
}

/// A running process, from [`processes`].
pub struct Process {
    pub pid: u32,
    pub parent: u32,
    /// Program file name, lower case.
    pub exe: String,
}

/// Every running process.
pub fn processes() -> Vec<Process> {
    use windows::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W,
        TH32CS_SNAPPROCESS,
    };
    let mut out = Vec::new();
    unsafe {
        let Ok(snap) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) else {
            return out;
        };
        let mut e = PROCESSENTRY32W {
            dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
            ..Default::default()
        };
        let mut ok = Process32FirstW(snap, &mut e).is_ok();
        while ok {
            out.push(Process {
                pid: e.th32ProcessID,
                parent: e.th32ParentProcessID,
                exe: from_wide(&e.szExeFile).to_lowercase(),
            });
            ok = Process32NextW(snap, &mut e).is_ok();
        }
        let _ = CloseHandle(snap);
    }
    out
}

/// Runs `f` on a process Beckon may ask about. None if Windows doesn't allow
/// it, or the process is gone.
pub fn with_process<R>(pid: u32, f: impl FnOnce(HANDLE) -> R) -> Option<R> {
    use windows::Win32::System::Threading::{OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION};
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let r = f(h);
        let _ = CloseHandle(h);
        Some(r)
    }
}

/// The paths of the files dropped on a window.
pub fn dropped_files(hdrop: windows::Win32::UI::Shell::HDROP) -> Vec<String> {
    use windows::Win32::UI::Shell::DragQueryFileW;
    let read = |i| {
        let len = unsafe { DragQueryFileW(hdrop, i, None) } as usize;
        let mut buf = vec![0u16; len + 1];
        unsafe { DragQueryFileW(hdrop, i, Some(&mut buf)) };
        String::from_utf16_lossy(&buf[..len])
    };
    let n = unsafe { DragQueryFileW(hdrop, u32::MAX, None) };
    (0..n).map(read).collect()
}

/// The header of a 32-bit picture whose rows go from the top down.
pub fn top_down_bgra(width: i32, height: i32) -> windows::Win32::Graphics::Gdi::BITMAPINFO {
    use windows::Win32::Graphics::Gdi::{BITMAPINFO, BITMAPINFOHEADER, BI_RGB};
    BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: width,
            biHeight: -height,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    }
}

/// Makes an icon of `color` (32 bits with alpha), which is used up. The
/// caller destroys the icon.
pub fn icon_from(
    color: windows::Win32::Graphics::Gdi::HBITMAP,
    width: i32,
    height: i32,
) -> Option<windows::Win32::UI::WindowsAndMessaging::HICON> {
    use windows::Win32::Graphics::Gdi::{CreateBitmap, DeleteObject};
    use windows::Win32::UI::WindowsAndMessaging::{CreateIconIndirect, ICONINFO};
    // The alpha says what shows: the mask is only there because it must be.
    // One bit per pixel, rows padded to 16 bits.
    let none = vec![0u8; ((width + 15) / 16 * 2 * height) as usize];
    unsafe {
        let mask = CreateBitmap(width, height, 1, 1, Some(none.as_ptr().cast()));
        let icon = CreateIconIndirect(&ICONINFO {
            fIcon: true.into(),
            hbmMask: mask,
            hbmColor: color,
            ..Default::default()
        });
        let _ = DeleteObject(color.into());
        let _ = DeleteObject(mask.into());
        icon.ok()
    }
}

/// Asks for one WM_MOUSELEAVE when the pointer leaves `hwnd`. False if
/// Windows refused.
pub fn track_leave(hwnd: HWND) -> bool {
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        TrackMouseEvent, TME_LEAVE, TRACKMOUSEEVENT,
    };
    let mut tme = TRACKMOUSEEVENT {
        cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
        dwFlags: TME_LEAVE,
        hwndTrack: hwnd,
        dwHoverTime: 0,
    };
    unsafe { TrackMouseEvent(&mut tme) }.is_ok()
}

/// After a drag with the mouse captured, when leaving the window is ignored:
/// asks for WM_MOUSELEAVE again. False if the pointer is outside by now, and
/// the window should act as if it just left.
pub fn track_leave_after_drag(hwnd: HWND) -> bool {
    let pt = pointer();
    let mut rc = windows::Win32::Foundation::RECT::default();
    let _ = unsafe { windows::Win32::UI::WindowsAndMessaging::GetWindowRect(hwnd, &mut rc) };
    let inside = pt.x >= rc.left && pt.x < rc.right && pt.y >= rc.top && pt.y < rc.bottom;
    inside && track_leave(hwnd)
}

/// On WM_SETCURSOR: shows the text cursor when `on_text` says that this window
/// point (DIPs) is on a text box. False leaves the cursor to Windows.
pub fn text_cursor(
    hwnd: HWND,
    lparam: LPARAM,
    scale: f32,
    on_text: impl FnOnce(f32, f32) -> bool,
) -> bool {
    use windows::Win32::UI::WindowsAndMessaging::{LoadCursorW, SetCursor, HTCLIENT, IDC_IBEAM};
    if (lparam.0 & 0xFFFF) as u32 != HTCLIENT {
        return false;
    }
    let mut pt = pointer();
    unsafe {
        let _ = windows::Win32::Graphics::Gdi::ScreenToClient(hwnd, &mut pt);
        if !on_text(pt.x as f32 / scale, pt.y as f32 / scale) {
            return false;
        }
        let Ok(c) = LoadCursorW(None, IDC_IBEAM) else {
            return false;
        };
        SetCursor(Some(c));
    }
    true
}

/// Milliseconds since Windows started.
pub fn now_ms() -> u64 {
    unsafe { windows::Win32::System::SystemInformation::GetTickCount64() }
}

/// Where the pointer is on the screen.
pub fn pointer() -> POINT {
    let mut pt = Default::default();
    let _ = unsafe { windows::Win32::UI::WindowsAndMessaging::GetCursorPos(&mut pt) };
    pt
}

/// Seconds since the Unix epoch.
pub fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// Writes `path` through a temp file and a rename, so a crash or a full disk
/// never leaves a half-written file. Where `path` is a link (settings kept in
/// a dotfiles folder), the file it points to is written and the link stays.
pub fn write_atomic(path: &std::path::Path, contents: impl AsRef<[u8]>) -> std::io::Result<()> {
    replace_file(path, contents.as_ref(), false)
}

/// `write_atomic` for what must survive a power cut, such as settings: waits
/// until the new file is on the disk before it takes the old one's place.
/// Windows can otherwise do the rename first and leave a file of zeros.
pub fn write_durable(path: &std::path::Path, contents: impl AsRef<[u8]>) -> std::io::Result<()> {
    replace_file(path, contents.as_ref(), true)
}

fn replace_file(path: &std::path::Path, contents: &[u8], flush: bool) -> std::io::Result<()> {
    use std::io::Write;
    use std::sync::atomic::{AtomicU32, Ordering};
    static COUNT: AtomicU32 = AtomicU32::new(0);
    let target = std::fs::symlink_metadata(path)
        .is_ok_and(|m| m.file_type().is_symlink())
        .then(|| std::fs::canonicalize(path).ok())
        .flatten();
    let path = target.as_deref().unwrap_or(path);
    let mut tmp = path.as_os_str().to_owned();
    // A name of its own: the guard, an updater or another thread may be
    // writing the same file.
    let n = COUNT.fetch_add(1, Ordering::Relaxed);
    tmp.push(format!(".{}-{n}.tmp", std::process::id()));
    let tmp = std::path::PathBuf::from(tmp);
    let write = || {
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(contents)?;
        if flush {
            f.sync_all()?;
        }
        drop(f);
        std::fs::rename(&tmp, path)
    };
    write().inspect_err(|_| {
        let _ = std::fs::remove_file(&tmp);
    })
}

/// The current text of a settings file Beckon is about to rewrite: empty if
/// it doesn't exist yet. None (logged) if it exists but can't be read, for
/// example saved as UTF-16 or locked by an editor: the caller must then not
/// write, or the user's file would be replaced.
pub fn read_for_rewrite(path: &std::path::Path) -> Option<String> {
    match std::fs::read_to_string(path) {
        Ok(text) => Some(text),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Some(String::new()),
        Err(e) => {
            tracing::error!("{} can't be read, not overwriting it: {e}", path.display());
            None
        }
    }
}

/// Whether a TOML settings file may be replaced: it is missing or empty, or
/// it reads and parses as `T`. A file with a typo or in another encoding
/// loads as nothing, so saving over it would throw away everything in it.
pub fn may_rewrite<T: serde::de::DeserializeOwned>(path: &std::path::Path) -> bool {
    let Some(old) = read_for_rewrite(path) else {
        return false;
    };
    if old.trim().is_empty() {
        return true;
    }
    match toml::from_str::<T>(&old) {
        Ok(_) => true,
        Err(e) => {
            tracing::error!("{} has an error, not overwriting it: {e}", path.display());
            false
        }
    }
}

/// Saves `value` to the TOML settings file `path`, below the comment lines in
/// `header`. A file with a typo (or in another encoding) loads as nothing, so
/// it is left alone (see `may_rewrite`). Problems are logged; true if saved.
pub fn save_toml<T: serde::Serialize + serde::de::DeserializeOwned>(
    path: &std::path::Path,
    header: &str,
    value: &T,
) -> bool {
    let text = match toml::to_string_pretty(value) {
        Ok(t) => t,
        Err(e) => {
            tracing::error!("could not write {}: {e}", path.display());
            return false;
        }
    };
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    if !may_rewrite::<T>(path) {
        return false;
    }
    write_durable(path, format!("{header}{text}"))
        .inspect_err(|e| tracing::error!("could not save {}: {e}", path.display()))
        .is_ok()
}

/// `s` without `prefix` (ASCII case ignored), or None. Never panics on
/// multi-byte text, unlike slicing at `prefix.len()`.
pub fn strip_prefix_ci<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    let head = s.get(..prefix.len())?;
    head.eq_ignore_ascii_case(prefix)
        .then(|| &s[prefix.len()..])
}

#[cfg(test)]
mod prefix_tests {
    use super::strip_prefix_ci;

    #[test]
    fn strips_ignoring_case_and_never_panics() {
        assert_eq!(
            strip_prefix_ci(r"C:\USERS\yae\x", r"C:\Users\Yae"),
            Some(r"\x")
        );
        assert_eq!(strip_prefix_ci(r"C:\Users\Yaël", r"C:\Users\Yae"), None);
        // 'é' straddles byte 12: slicing there would panic.
        assert_eq!(strip_prefix_ci(r"C:\Users\Yaé", r"C:\Users\Yae"), None);
        assert_eq!(strip_prefix_ci("ab", "abc"), None);
        assert_eq!(strip_prefix_ci("", ""), Some(""));
    }
}

#[cfg(test)]
mod save_tests {
    #[derive(serde::Serialize, serde::Deserialize, Default, PartialEq, Debug)]
    #[serde(default)]
    struct File {
        names: Vec<String>,
    }

    #[test]
    fn saves_and_leaves_broken_files_alone() {
        let dir = std::env::temp_dir().join(format!("beckon-save-{}", std::process::id()));
        let p = dir.join("sub").join("x.toml");
        let file = File {
            names: vec!["a".into()],
        };
        assert!(super::save_toml(&p, "# header\n\n", &file), "new folder");
        let text = std::fs::read_to_string(&p).unwrap();
        assert!(text.starts_with("# header\n\n"));
        assert_eq!(toml::from_str::<File>(&text).unwrap(), file);
        std::fs::write(&p, "names = [").unwrap();
        assert!(!super::save_toml(&p, "", &file), "typo");
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "names = [");
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod rewrite_tests {
    use super::{keep_inside, may_rewrite, split_command, wheel_steps, whole_steps, WPARAM};

    #[test]
    fn small_wheel_turns_add_up() {
        let mut part = 0.0;
        assert_eq!(whole_steps(&mut part, 3.0), 3);
        assert_eq!(whole_steps(&mut part, -1.0), -1);
        // 30 events of a touchpad that make two and a half steps.
        let moved: isize = (0..30).map(|_| whole_steps(&mut part, 10.0 / 120.0)).sum();
        assert_eq!(moved, 2);
        // Turning back starts at once.
        assert_eq!(whole_steps(&mut part, -1.0), -1);
        let mut part = 0.0;
        let thirds: isize = (0..3).map(|_| whole_steps(&mut part, 1.0 / 3.0)).sum();
        assert_eq!(thirds, 1);
    }

    #[test]
    fn keeps_things_inside() {
        assert_eq!(keep_inside(50, 100, 0, 1000, 4), 50);
        assert_eq!(keep_inside(-50, 100, 0, 1000, 4), 4);
        assert_eq!(keep_inside(990, 100, 0, 1000, 4), 896);
        // Hardly fits, exactly as big, too big, on a monitor to the left.
        assert_eq!(keep_inside(50, 998, 0, 1000, 4), 0);
        assert_eq!(keep_inside(50, 1000, 0, 1000, 4), 0);
        assert_eq!(keep_inside(50, 1940, 0, 1000, 4), 0);
        assert_eq!(keep_inside(0, 3000, -1920, 0, 4), -1920);
    }

    #[derive(serde::Deserialize)]
    #[allow(dead_code)]
    struct File {
        name: String,
    }

    #[test]
    fn refuses_files_it_cannot_read_or_parse() {
        let dir = std::env::temp_dir().join(format!("beckon-rewrite-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("x.toml");
        assert!(may_rewrite::<File>(&p), "missing file");
        std::fs::write(&p, "  \n").unwrap();
        assert!(may_rewrite::<File>(&p), "empty file");
        std::fs::write(&p, "name = \"a\"\n").unwrap();
        assert!(may_rewrite::<File>(&p), "good file");
        std::fs::write(&p, "name = \n").unwrap();
        assert!(!may_rewrite::<File>(&p), "typo");
        // "name" saved as UTF-16 LE with a BOM, as Notepad's "Unicode".
        let mut utf16 = vec![0xFF, 0xFE];
        utf16.extend("name = \"a\"".encode_utf16().flat_map(u16::to_le_bytes));
        std::fs::write(&p, utf16).unwrap();
        assert!(!may_rewrite::<File>(&p), "UTF-16");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn commands_split_into_program_and_arguments() {
        assert_eq!(
            split_command(r#""C:\Program Files\Tool\tool.exe" /tray -x "a b""#),
            (r"C:\Program Files\Tool\tool.exe", r#"/tray -x "a b""#)
        );
        assert_eq!(
            split_command(r" C:\Program Files\Tool\Tool.EXE  /tray c.exe"),
            (r"C:\Program Files\Tool\Tool.EXE", "/tray c.exe")
        );
        assert_eq!(
            split_command(r"C:\a.exe.d\b.exe"),
            (r"C:\a.exe.d\b.exe", "")
        );
        assert_eq!(
            split_command(r"C:\My Notes\ä.txt"),
            (r"C:\My Notes\ä.txt", "")
        );
        assert_eq!(split_command(""), ("", ""));
    }

    #[test]
    fn small_wheel_turns_add_up_to_a_notch() {
        let turn = |delta: i16| WPARAM((delta as u16 as usize) << 16);
        assert_eq!(wheel_steps(turn(120), 2.0), 2);
        assert_eq!(wheel_steps(turn(-240), 1.0), -2);
        let small: Vec<i32> = (0..8).map(|_| wheel_steps(turn(-30), 1.0)).collect();
        assert_eq!(small, [0, 0, 0, -1, 0, 0, 0, -1]);
        // Turning back starts over.
        assert_eq!(wheel_steps(turn(-90), 1.0), 0);
        assert_eq!(wheel_steps(turn(60), 1.0), 0);
        assert_eq!(wheel_steps(turn(60), 1.0), 1);
    }
}
