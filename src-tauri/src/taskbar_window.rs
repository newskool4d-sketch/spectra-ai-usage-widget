#![cfg(target_os = "windows")]

use std::cell::{Cell, RefCell};
use std::sync::{Arc, Mutex};

use windows_sys::Win32::Foundation::{GetLastError, SetLastError, COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows_sys::Win32::Graphics::Gdi::{
    CreateCompatibleDC, CreateDIBSection, CreateFontIndirectW, DeleteDC, DeleteObject, DrawTextW,
    GdiFlush, GetDC, GetMonitorInfoW, MonitorFromWindow, ReleaseDC, SelectObject, SetBkMode, SetTextColor,
    AC_SRC_ALPHA, AC_SRC_OVER, BLENDFUNCTION, BI_RGB, BITMAPINFO, BITMAPINFOHEADER,
    CLR_INVALID, DIB_RGB_COLORS, DT_CALCRECT, DT_NOPREFIX, DT_SINGLELINE, DT_VCENTER,
    HBITMAP, HDC, HFONT, HGDIOBJ, LOGFONTW, MONITORINFO, MONITOR_DEFAULTTONULL,
    NONANTIALIASED_QUALITY, TRANSPARENT,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Registry::{RegGetValueW, HKEY_CURRENT_USER, RRF_RT_REG_DWORD};
use windows_sys::Win32::UI::Accessibility::{SetWinEventHook, UnhookWinEvent, HWINEVENTHOOK};
use windows_sys::Win32::UI::Controls::{
    InitCommonControlsEx, ICC_BAR_CLASSES, INITCOMMONCONTROLSEX, TOOLTIPS_CLASSW,
    TTF_IDISHWND, TTF_SUBCLASS, TTM_ACTIVATE, TTM_ADDTOOLW, TTM_DELTOOLW,
    TTM_POP, TTM_SETMAXTIPWIDTH, TTM_UPDATETIPTEXTW, TTS_ALWAYSTIP, TTS_NOPREFIX, TTTOOLINFOW, WM_MOUSELEAVE,
};
use windows_sys::Win32::UI::HiDpi::{
    GetDpiForWindow, SetThreadDpiAwarenessContext, SystemParametersInfoForDpi,
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};
use windows_sys::Win32::UI::Shell::{
    SHAppBarMessage, SHQueryUserNotificationState, ABM_GETSTATE, ABM_GETTASKBARPOS, ABS_AUTOHIDE,
    APPBARDATA, QUNS_PRESENTATION_MODE, QUNS_RUNNING_D3D_FULL_SCREEN,
};
use windows_sys::Win32::UI::WindowsAndMessaging::*;

use crate::taskbar_strip::{compact_model, palette, place_strip, retheme_model, Rect as StripRect, StripModel, StripTheme, TaskbarEdge};

const CLASS_NAME: &str = "SpectraTaskbarStrip";
const WM_STRIP_REDRAW: u32 = WM_APP + 1;
const WM_STRIP_SHELL_CHANGED: u32 = WM_APP + 2;
const SHELL_RECOVERY_TIMER: usize = 1;
const SHELL_RECOVERY_INTERVAL_MS: u32 = 1_000;
const STRIP_FONT_WEIGHT: i32 = 600;
const STRIP_FONT_SCALE_PERCENT: i64 = 110;
// SDK TTTOOLINFOW_V2_SIZE: all fields we use, accepted with or without a v6 manifest.
const TOOL_INFO_SIZE: u32 = (std::mem::offset_of!(TTTOOLINFOW, lParam) + std::mem::size_of::<LPARAM>()) as u32;

// OUTOFCONTEXT 콜백은 hook 등록 스레드에서 전달된다. 상태 포인터·앱 잠금을 공유하지 않는다.
thread_local! {
    static SHELL_TARGET: Cell<HWND> = const { Cell::new(std::ptr::null_mut()) };
    static SHELL_PENDING: Cell<bool> = const { Cell::new(false) };
    static TASKBAR_WINDOW: Cell<HWND> = const { Cell::new(std::ptr::null_mut()) };
}

fn is_primary_taskbar(hwnd: HWND) -> bool {
    if hwnd.is_null() || unsafe { IsWindow(hwnd) } == 0 { return false; }
    let mut class = [0u16; 32];
    let length = unsafe { GetClassNameW(hwnd, class.as_mut_ptr(), class.len() as i32) };
    let expected = wide("Shell_TrayWnd");
    length > 0 && class[..length as usize] == expected[..expected.len() - 1]
}

fn taskbar_from_cache(cache: &Cell<HWND>, lookup: impl FnOnce() -> HWND) -> HWND {
    let cached = cache.get();
    // A shell band transition can temporarily exclude a live taskbar from lookup.
    // Validate the handle and class instead of treating that lookup gap as destruction.
    if is_primary_taskbar(cached) { return cached; }
    let found = lookup();
    let current = if is_primary_taskbar(found) { found } else { std::ptr::null_mut() };
    cache.set(current);
    current
}

fn current_taskbar() -> HWND {
    let found = TASKBAR_WINDOW.with(|cache| taskbar_from_cache(cache, || unsafe {
        FindWindowW(wide("Shell_TrayWnd").as_ptr(), std::ptr::null())
    }));
    if !found.is_null() { return found; }
    let target = SHELL_TARGET.with(Cell::get);
    let state = unsafe { (GetWindowLongPtrW(target, GWLP_USERDATA) as *const StripState).as_ref() };
    if state.is_some_and(|state| state.follow_taskbar_owner) {
        // This owner was verified when we attached it. A transient shell lookup
        // failure does not revoke that relationship; Windows clears it on destruction.
        let owner = unsafe { GetWindow(target, GW_OWNER) };
        if !owner.is_null() { return owner; }
    }
    std::ptr::null_mut()
}

fn request_shell_redraw() {
    let hwnd = SHELL_TARGET.with(Cell::get);
    if hwnd.is_null() { return; }
    SHELL_PENDING.with(|pending| {
        if !pending.replace(true) && unsafe { PostMessageW(hwnd, WM_STRIP_SHELL_CHANGED, 0, 0) } == 0 {
            pending.set(false); // 실패한 요청이 다음 정상 이벤트를 막지 않게 한다.
        }
    });
}

fn is_taskbar_geometry_window(hwnd: HWND) -> bool {
    // Explorer 재시작 뒤에도 현재 셸 HWND를 확인한다. 다른 앱의 위치 이벤트는 무시한다.
    let taskbar = current_taskbar();
    if taskbar.is_null() || hwnd.is_null() { return false; }
    hwnd == taskbar || hwnd == unsafe {
        FindWindowExW(taskbar, std::ptr::null_mut(), wide("TrayNotifyWnd").as_ptr(), std::ptr::null())
    }
}

unsafe extern "system" fn on_win_event(
    _hook: HWINEVENTHOOK, event: u32, hwnd: HWND, object: i32, child: i32,
    _thread: u32, _time: u32,
) {
    let target = SHELL_TARGET.with(Cell::get);
    if target.is_null() || hwnd == target { return; }
    match event {
        EVENT_SYSTEM_FOREGROUND => request_shell_redraw(), // NULL 전경도 재확인한다.
        EVENT_OBJECT_LOCATIONCHANGE
            if !hwnd.is_null() && object == OBJID_WINDOW && child == CHILDID_SELF as i32
                && (hwnd == GetForegroundWindow() || is_taskbar_geometry_window(hwnd)) => request_shell_redraw(),
        _ => {}
    }
}

fn register_win_event(event: u32) -> Result<HWINEVENTHOOK, String> {
    // SPECTRA 창으로 돌아오는 전경 이벤트도 필요하므로 SKIPOWNPROCESS를 쓰지 않는다.
    let hook = unsafe {
        SetWinEventHook(event, event, std::ptr::null_mut(), Some(on_win_event), 0, 0, WINEVENT_OUTOFCONTEXT)
    };
    if hook.is_null() { Err(win32_error("SetWinEventHook")) } else { Ok(hook) }
}

fn register_recovery_timer(hwnd: HWND) -> Result<usize, String> {
    let timer = unsafe { SetTimer(hwnd, SHELL_RECOVERY_TIMER, SHELL_RECOVERY_INTERVAL_MS, None) };
    if timer == 0 { Err(win32_error("SetTimer shell recovery")) } else { Ok(timer) }
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

/// 작업표시줄 테마. UiPrefs.theme와 연결하지 않는다(스펙 §3-5).
pub fn current_theme() -> StripTheme {
    let sub = wide("SOFTWARE\\Microsoft\\Windows\\CurrentVersion\\Themes\\Personalize");
    let name = wide("SystemUsesLightTheme");
    let mut value: u32 = 0;
    let mut size = std::mem::size_of::<u32>() as u32;
    let status = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            sub.as_ptr(),
            name.as_ptr(),
            RRF_RT_REG_DWORD,
            std::ptr::null_mut(),
            &mut value as *mut u32 as *mut _,
            &mut size,
        )
    };
    // 값이 없으면 Windows 기본값(다크 작업표시줄)을 따른다.
    if status == 0 && value == 1 { StripTheme::Light } else { StripTheme::Dark }
}

/// 작업표시줄 사각형과 붙은 모서리, 대상 모니터의 DPI.
fn taskbar_rect() -> Option<(StripRect, TaskbarEdge, u32)> {
    let taskbar = current_taskbar();
    let dpi = unsafe { GetDpiForWindow(taskbar) };
    if dpi == 0 { return None; }
    let mut data: APPBARDATA = unsafe { std::mem::zeroed() };
    data.cbSize = std::mem::size_of::<APPBARDATA>() as u32;
    if unsafe { SHAppBarMessage(ABM_GETTASKBARPOS, &mut data) } == 0 {
        return None;
    }
    let edge = match data.uEdge {
        0 => TaskbarEdge::Left,
        1 => TaskbarEdge::Top,
        2 => TaskbarEdge::Right,
        _ => TaskbarEdge::Bottom,
    };
    let rc = data.rc;
    Some((StripRect { left: rc.left, top: rc.top, right: rc.right, bottom: rc.bottom }, edge, dpi))
}

/// 알림 영역(트레이~시계)의 왼쪽 가장자리. 실측상 Windows 11 26200에서도 존재한다.
fn tray_left() -> Option<i32> {
    let tray = current_taskbar();
    if tray.is_null() {
        return None;
    }
    let notify = unsafe { FindWindowExW(tray, std::ptr::null_mut(), wide("TrayNotifyWnd").as_ptr(), std::ptr::null()) };
    if notify.is_null() {
        return None;
    }
    let mut rc: RECT = unsafe { std::mem::zeroed() };
    if unsafe { GetWindowRect(notify, &mut rc) } == 0 {
        return None;
    }
    Some(rc.left)
}

/// The control may retain lpszText. Keep the old buffer alive through the synchronous
/// update, and remove the tool/destroy the control before releasing the last buffer.
/// This object is used and dropped only on the strip window's thread.
struct StripTooltip {
    hwnd: HWND,
    owner: HWND,
    text: Vec<u16>,
    registered: bool,
    enabled: bool,
}

impl StripTooltip {
    fn new(owner: HWND) -> Result<Self, String> {
        if unsafe { IsWindow(owner) } == 0 { return Err("tooltip owner is unavailable".into()); }
        let controls = INITCOMMONCONTROLSEX {
            dwSize: std::mem::size_of::<INITCOMMONCONTROLSEX>() as u32,
            dwICC: ICC_BAR_CLASSES,
        };
        if unsafe { InitCommonControlsEx(&controls) } == 0 {
            return Err(win32_error("InitCommonControlsEx tooltip"));
        }
        let hwnd = unsafe {
            CreateWindowExW(
                WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                TOOLTIPS_CLASSW, std::ptr::null(), WS_POPUP | TTS_ALWAYSTIP | TTS_NOPREFIX,
                CW_USEDEFAULT, CW_USEDEFAULT, CW_USEDEFAULT, CW_USEDEFAULT,
                owner, std::ptr::null_mut(), GetModuleHandleW(std::ptr::null()), std::ptr::null(),
            )
        };
        if hwnd.is_null() { return Err(win32_error("CreateWindowExW tooltip")); }
        let mut tooltip = Self { hwnd, owner, text: vec![0], registered: false, enabled: false };
        let mut info = tooltip.tool_info();
        info.lpszText = tooltip.text.as_mut_ptr();
        if unsafe { SendMessageW(hwnd, TTM_ADDTOOLW, 0, &info as *const _ as LPARAM) } == 0 {
            return Err("tooltip tool registration failed".into());
        }
        tooltip.registered = true;
        unsafe { SendMessageW(hwnd, TTM_ACTIVATE, 0, 0) };
        Ok(tooltip)
    }

    fn tool_info(&self) -> TTTOOLINFOW {
        TTTOOLINFOW {
            cbSize: TOOL_INFO_SIZE,
            // Common Controls intercepts mouse messages; no polling/cursor movement.
            // IDISHWND also follows the entire client area after a DPI/size change.
            uFlags: TTF_IDISHWND | TTF_SUBCLASS,
            hwnd: self.owner,
            uId: self.owner as usize,
            ..unsafe { std::mem::zeroed() }
        }
    }

    fn set_text(&mut self, text: &str) {
        let mut next: Vec<u16> = text.encode_utf16().map(|unit| if unit == 0 { 32 } else { unit })
            .chain(std::iter::once(0)).collect();
        if next != self.text {
            let mut info = self.tool_info();
            info.lpszText = next.as_mut_ptr();
            unsafe { SendMessageW(self.hwnd, TTM_UPDATETIPTEXTW, 0, &info as *const _ as LPARAM) };
            self.text = next;
        }
        let dpi = unsafe { GetDpiForWindow(self.owner) }.max(96);
        let width = (u64::from(dpi) * 360 / 96).min(i32::MAX as u64) as LPARAM;
        // A nonnegative maximum width enables multiline Korean status text.
        unsafe { SendMessageW(self.hwnd, TTM_SETMAXTIPWIDTH, 0, width) };
    }

    fn pop(&self) {
        unsafe { SendMessageW(self.hwnd, TTM_POP, 0, 0) };
    }

    fn set_enabled(&mut self, enabled: bool) {
        let enabled = enabled && self.text.len() > 1;
        if !enabled { self.pop(); }
        if self.enabled != enabled {
            unsafe { SendMessageW(self.hwnd, TTM_ACTIVATE, usize::from(enabled), 0) };
            self.enabled = enabled;
        }
    }
}

impl Drop for StripTooltip {
    fn drop(&mut self) {
        // Windows may already have destroyed this owned popup during owner teardown.
        if unsafe { IsWindow(self.hwnd) } != 0 {
            self.pop();
            if self.registered {
                let info = self.tool_info();
                unsafe { SendMessageW(self.hwnd, TTM_DELTOOLW, 0, &info as *const _ as LPARAM) };
            }
            if unsafe { DestroyWindow(self.hwnd) } == 0 {
                eprintln!("spectra: tooltip window could not be destroyed");
            }
        }
    }
}

struct StripState {
    model: Arc<Mutex<Option<StripModel>>>,
    on_click: Box<dyn Fn() + Send + 'static>,
    font: Cell<HFONT>,
    font_dpi: Cell<u32>,
    taskbar_created: u32,
    hooks: [HWINEVENTHOOK; 2],
    recovery_timer: usize,
    follow_taskbar_owner: bool,
    /// The taskbar this strip was last seen owned by. See `sync_taskbar_owner_with`.
    attached_taskbar: Cell<HWND>,
    shell_recovery_pending: Cell<bool>,
    tooltip: RefCell<Option<StripTooltip>>,
}

impl StripState {
    fn new(model: Arc<Mutex<Option<StripModel>>>, on_click: Box<dyn Fn() + Send + 'static>) -> Self {
        Self {
            model, on_click, font: Cell::new(std::ptr::null_mut()), font_dpi: Cell::new(0),
            taskbar_created: 0, hooks: [std::ptr::null_mut(); 2], recovery_timer: 0,
            follow_taskbar_owner: false, attached_taskbar: Cell::new(std::ptr::null_mut()),
            shell_recovery_pending: Cell::new(false),
            tooltip: RefCell::new(None),
        }
    }

    fn for_taskbar(model: Arc<Mutex<Option<StripModel>>>, on_click: Box<dyn Fn() + Send + 'static>) -> Self {
        let mut state = Self::new(model, on_click);
        state.follow_taskbar_owner = true;
        state
    }

    fn font_for_dpi(&self, dpi: u32) -> Result<HFONT, String> {
        if self.font.get().is_null() || self.font_dpi.get() != dpi {
            // 새 글꼴 생성이 성공해야 기존 캐시를 교체한다. 선택 중인 DC는 없어야 한다.
            let font = shell_font(dpi)?;
            let old = self.font.replace(font);
            self.font_dpi.set(dpi);
            if !old.is_null() {
                let released = unsafe { DeleteObject(old as _) };
                if released == 0 { eprintln!("spectra: old strip font could not be deleted"); }
            }
        }
        Ok(self.font.get())
    }

    fn sync_tooltip(&self, text: &str) {
        if let Ok(mut slot) = self.tooltip.try_borrow_mut() {
            if let Some(tooltip) = slot.as_mut() { tooltip.set_text(text); }
        }
    }

    fn enable_tooltip(&self, enabled: bool) {
        // Synchronous window messages can reenter this window procedure.
        if let Ok(mut slot) = self.tooltip.try_borrow_mut() {
            if let Some(tooltip) = slot.as_mut() { tooltip.set_enabled(enabled); }
        }
    }

    fn pop_tooltip(&self) {
        if let Ok(slot) = self.tooltip.try_borrow() {
            if let Some(tooltip) = slot.as_ref() { tooltip.pop(); }
        }
    }
}

impl Drop for StripState {
    fn drop(&mut self) {
        // Userdata is already cleared. Any tooltip notifications now see no Rust state.
        drop(self.tooltip.get_mut().take());
        // WM_DESTROY가 콜백 대상을 먼저 비운 뒤, 등록한 바로 그 스레드에서 해제한다.
        for hook in &mut self.hooks {
            if !hook.is_null() {
                if unsafe { UnhookWinEvent(*hook) } == 0 {
                    eprintln!("spectra: strip event hook could not be released");
                }
                *hook = std::ptr::null_mut();
            }
        }
        if !self.font.get().is_null() {
            if unsafe { DeleteObject(self.font.get() as _) } == 0 {
                eprintln!("spectra: strip font could not be deleted during shutdown");
            }
        }
    }
}

pub struct StripHandle {
    hwnd: isize,
    model: Arc<Mutex<Option<StripModel>>>,
}

// HWND를 isize로 들고 PostMessage로만 건드리므로 스레드 간 이동이 안전하다.
unsafe impl Send for StripHandle {}
unsafe impl Sync for StripHandle {}

impl StripHandle {
    pub fn update(&self, model: Option<StripModel>) {
        if let Ok(mut slot) = self.model.lock() {
            if *slot == model { return; }
            *slot = model;
        }
        unsafe { PostMessageW(self.hwnd as HWND, WM_STRIP_REDRAW, 0, 0) };
    }

    pub fn shutdown(&self) {
        unsafe { PostMessageW(self.hwnd as HWND, WM_CLOSE, 0, 0) };
    }
}

pub fn spawn(model: StripModel, on_click: Box<dyn Fn() + Send + 'static>) -> Result<StripHandle, String> {
    let shared = Arc::new(Mutex::new(Some(model)));
    let thread_model = Arc::clone(&shared);
    let (tx, rx) = std::sync::mpsc::channel::<Result<isize, String>>();

    std::thread::Builder::new()
        .name("spectra-taskbar-strip".to_string())
        .spawn(move || {
            let hwnd = match create_window(StripState::for_taskbar(thread_model, on_click)) {
                Ok(hwnd) => hwnd,
                Err(error) => {
                    let _ = tx.send(Err(error));
                    return;
                }
            };
            if let Err(error) = redraw(hwnd) {
                unsafe { DestroyWindow(hwnd) };
                let _ = tx.send(Err(error));
                return;
            }
            let _ = tx.send(Ok(hwnd as isize));
            let mut msg: MSG = unsafe { std::mem::zeroed() };
            while unsafe { GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) } > 0 {
                unsafe {
                    TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
            }
            // GetMessage 실패/외부 quit에서도 창·hook 소유권을 남기지 않는다.
            if unsafe { IsWindow(hwnd) } != 0 { unsafe { DestroyWindow(hwnd) }; }
        })
        .map_err(|error| format!("strip thread could not start: {error}"))?;

    let hwnd = rx.recv().map_err(|_| "strip thread ended before reporting".to_string())??;
    Ok(StripHandle { hwnd, model: shared })
}

fn create_window(state: StripState) -> Result<HWND, String> {
    create_window_with_hooks(state, register_win_event)
}

fn create_window_with_hooks(
    state: StripState,
    register: impl FnMut(u32) -> Result<HWINEVENTHOOK, String>,
) -> Result<HWND, String> {
    create_window_with_resources(state, register, register_recovery_timer)
}

fn create_window_with_resources(
    state: StripState,
    mut register: impl FnMut(u32) -> Result<HWINEVENTHOOK, String>,
    register_timer: impl FnOnce(HWND) -> Result<usize, String>,
) -> Result<HWND, String> {
    if !SHELL_TARGET.with(Cell::get).is_null() {
        return Err("a strip window already owns this thread".into());
    }
    // 전용 스레드에서 창을 만들기 전에 물리 좌표계를 설정하고 종료까지 유지한다.
    if unsafe { SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) }.is_null() {
        return Err(win32_error("SetThreadDpiAwarenessContext"));
    }
    let class = wide(CLASS_NAME);
    let instance = unsafe { GetModuleHandleW(std::ptr::null()) };
    let wc = WNDCLASSW {
        style: 0,
        lpfnWndProc: Some(wnd_proc),
        cbClsExtra: 0,
        cbWndExtra: 0,
        hInstance: instance as _,
        hIcon: std::ptr::null_mut(),
        hCursor: unsafe { LoadCursorW(std::ptr::null_mut(), IDC_ARROW) },
        hbrBackground: std::ptr::null_mut(),
        lpszMenuName: std::ptr::null(),
        lpszClassName: class.as_ptr(),
    };
    // 이미 등록돼 있으면 0이 돌아오지만 그대로 진행해도 된다(재생성 경로).
    unsafe { RegisterClassW(&wc) };

    let hwnd = unsafe {
        CreateWindowExW(
            WS_EX_LAYERED | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_TOPMOST,
            class.as_ptr(),
            wide("SPECTRA").as_ptr(),
            WS_POPUP,
            0,
            0,
            1, // 숨겨진 초기 크기. 최초 redraw에서 실제 텍스트 크기로 교체한다.
            1,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            instance as _,
            std::ptr::null(),
        )
    };
    if hwnd.is_null() {
        return Err("strip window could not be created".to_string());
    }
    let boxed = Box::into_raw(Box::new(state));
    unsafe { SetWindowLongPtrW(hwnd, GWLP_USERDATA, boxed as isize) };
    let initialized = (|| -> Result<(), String> {
        let message = unsafe { RegisterWindowMessageW(wide("TaskbarCreated").as_ptr()) };
        if message == 0 { return Err(win32_error("RegisterWindowMessageW TaskbarCreated")); }
        unsafe { (*boxed).taskbar_created = message; }
        SHELL_PENDING.with(|pending| pending.set(false));
        SHELL_TARGET.with(|target| target.set(hwnd));
        for (index, event) in [EVENT_SYSTEM_FOREGROUND, EVENT_OBJECT_LOCATIONCHANGE].into_iter().enumerate() {
            let hook = register(event)?;
            unsafe { (*boxed).hooks[index] = hook; }
        }
        let tooltip = StripTooltip::new(hwnd)?;
        unsafe { (*boxed).tooltip.replace(Some(tooltip)); }
        let timer = register_timer(hwnd)?;
        unsafe { (*boxed).recovery_timer = timer; }
        Ok(())
    })();
    if let Err(error) = initialized {
        // 일부 hook만 등록됐어도 WM_DESTROY가 대상 초기화·hook 해제·상태 해제를 수행한다.
        unsafe { DestroyWindow(hwnd) };
        return Err(error);
    }
    Ok(hwnd)
}

unsafe extern "system" fn wnd_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        WM_SETTINGCHANGE | WM_DISPLAYCHANGE | WM_DPICHANGED | WM_THEMECHANGED => {
            if matches!(msg, WM_SETTINGCHANGE | WM_DPICHANGED | WM_THEMECHANGED) {
                let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const StripState;
                if let Some(state) = ptr.as_ref() {
                    state.font_dpi.set(0); // 같은 DPI에서 바뀐 시스템 글꼴도 다시 읽는다.
                }
            }
            // UpdateLayeredWindow/SetWindowPos 중 DPI 메시지가 재진입해도 렌더링을 중첩하지 않는다.
            request_shell_redraw();
            0
        }
        WM_STRIP_REDRAW | WM_STRIP_SHELL_CHANGED => {
            if msg == WM_STRIP_SHELL_CHANGED { SHELL_PENDING.with(|pending| pending.set(false)); }
            if let Err(error) = redraw(hwnd) {
                hide_strip(hwnd);
                eprintln!("spectra: strip redraw failed: {error}");
            }
            0
        }
        WM_TIMER if wparam == SHELL_RECOVERY_TIMER => {
            // Quick Settings may reorder the taskbar without a foreground/location event.
            // Stable/hidden strips do no rendering; a covered strip rechecks normal hide policy.
            let taskbar = current_taskbar();
            let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const StripState;
            if let Some(state) = ptr.as_ref().filter(|state| state.follow_taskbar_owner) {
                match sync_taskbar_owner(hwnd, state, taskbar) {
                    Ok(TaskbarOwnerSync::Missing) => return 0,
                    Ok(TaskbarOwnerSync::Changed) => {
                        if let Err(error) = redraw_with_order(hwnd, Some(taskbar), tray_left) {
                            eprintln!("spectra: strip owner recovery failed: {error}");
                        }
                        return 0;
                    }
                    Ok(TaskbarOwnerSync::Unchanged) => {}
                    Err(error) => {
                        eprintln!("spectra: strip owner sync failed: {error}");
                        return 0;
                    }
                }
            }
            if let Err(error) = recover_occluded_strip(hwnd, taskbar) {
                eprintln!("spectra: strip shell recovery failed: {error}");
            }
            0
        }
        WM_LBUTTONUP => {
            let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const StripState;
            if let Some(state) = ptr.as_ref() {
                state.pop_tooltip();
                (state.on_click)();
            }
            0
        }
        WM_SHOWWINDOW if wparam == 0 => {
            let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const StripState;
            if let Some(state) = ptr.as_ref() { state.enable_tooltip(false); }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_CANCELMODE | WM_MOUSELEAVE => {
            let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const StripState;
            if let Some(state) = ptr.as_ref() { state.pop_tooltip(); }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_DESTROY => {
            if SHELL_TARGET.with(Cell::get) == hwnd {
                SHELL_TARGET.with(|target| target.set(std::ptr::null_mut()));
                SHELL_PENDING.with(|pending| pending.set(false));
            }
            let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut StripState;
            if !ptr.is_null() {
                if (*ptr).recovery_timer != 0 {
                    KillTimer(hwnd, (*ptr).recovery_timer);
                    (*ptr).recovery_timer = 0;
                }
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
                drop(Box::from_raw(ptr));
            }
            PostQuitMessage(0);
            0
        }
        _ => {
            let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const StripState;
            if let Some(state) = ptr.as_ref() {
                if state.taskbar_created != 0 && msg == state.taskbar_created {
                    TASKBAR_WINDOW.with(|cache| cache.set(std::ptr::null_mut()));
                    request_shell_redraw(); // 새 Explorer HWND/위치를 다시 찾는다.
                    return 0;
                }
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
    }
}

fn win32_error(operation: &str) -> String {
    format!("{operation} failed: {}", std::io::Error::last_os_error())
}

fn shell_font(dpi: u32) -> Result<HFONT, String> {
    if dpi == 0 {
        return Err("strip DPI is unavailable".to_string());
    }
    let mut metrics: NONCLIENTMETRICSW = unsafe { std::mem::zeroed() };
    metrics.cbSize = std::mem::size_of::<NONCLIENTMETRICSW>() as u32;
    let ok = unsafe {
        SystemParametersInfoForDpi(SPI_GETNONCLIENTMETRICS, metrics.cbSize, &mut metrics as *mut _ as *mut _, 0, dpi)
    };
    let mut font: LOGFONTW = if ok != 0 { metrics.lfStatusFont } else { unsafe { std::mem::zeroed() } };
    if ok == 0 {
        let height = dpi.checked_mul(12).and_then(|value| i32::try_from(value / 96).ok())
            .filter(|height| *height > 0).ok_or("strip fallback font size is invalid")?;
        font.lfHeight = -height;
    }
    font.lfHeight = scale_font_height(font.lfHeight);
    font.lfWeight = STRIP_FONT_WEIGHT;
    // 검은 DIB와 섞인 안티앨리어싱 픽셀이 알파 복원 후 후광으로 남지 않게 한다.
    font.lfQuality = NONANTIALIASED_QUALITY;
    let handle = unsafe { CreateFontIndirectW(&font) };
    if handle.is_null() { Err(win32_error("CreateFontIndirectW")) } else { Ok(handle) }
}

fn scale_font_height(height: i32) -> i32 {
    let magnitude = i64::from(height).abs();
    let scaled = magnitude
        .saturating_mul(STRIP_FONT_SCALE_PERCENT)
        .saturating_add(99)
        / 100;
    let scaled = scaled.min(i64::from(i32::MAX)) as i32;
    if height < 0 { -scaled } else { scaled }
}

fn bitmap_byte_len(width: i32, height: i32) -> Result<usize, String> {
    if width <= 0 || height <= 0 {
        return Err("strip bitmap dimensions must be positive".to_string());
    }
    (width as usize).checked_mul(height as usize).and_then(|size| size.checked_mul(4))
        .filter(|size| *size <= isize::MAX as usize)
        .ok_or_else(|| "strip bitmap dimensions overflow".to_string())
}

/// 부분 생성에 실패해도 확보한 GDI 객체를 생성 스레드에서 정리한다.
struct DibSurface {
    screen: HDC,
    dc: HDC,
    bitmap: HBITMAP,
    old_bitmap: HGDIOBJ,
    pixels: *mut std::ffi::c_void,
}

impl DibSurface {
    fn for_size(width: i32, height: i32) -> Result<Self, String> {
        bitmap_byte_len(width, height)?;
        let mut info: BITMAPINFO = unsafe { std::mem::zeroed() };
        info.bmiHeader.biSize = std::mem::size_of::<BITMAPINFOHEADER>() as u32;
        info.bmiHeader.biWidth = width;
        info.bmiHeader.biHeight = -height; // top-down 32bpp
        info.bmiHeader.biPlanes = 1;
        info.bmiHeader.biBitCount = 32;
        info.bmiHeader.biCompression = BI_RGB;
        Self::new(&info)
    }

    fn new(info: &BITMAPINFO) -> Result<Self, String> {
        let mut surface = Self {
            screen: std::ptr::null_mut(),
            dc: std::ptr::null_mut(),
            bitmap: std::ptr::null_mut(),
            old_bitmap: std::ptr::null_mut(),
            pixels: std::ptr::null_mut(),
        };
        unsafe {
            surface.screen = GetDC(std::ptr::null_mut());
            if surface.screen.is_null() {
                return Err(win32_error("GetDC"));
            }
            surface.dc = CreateCompatibleDC(surface.screen);
            if surface.dc.is_null() {
                return Err(win32_error("CreateCompatibleDC"));
            }
            surface.bitmap = CreateDIBSection(surface.dc, info, DIB_RGB_COLORS, &mut surface.pixels, std::ptr::null_mut(), 0);
            if surface.bitmap.is_null() || surface.pixels.is_null() {
                return Err(win32_error("CreateDIBSection"));
            }
            surface.old_bitmap = SelectObject(surface.dc, surface.bitmap as _);
            if surface.old_bitmap.is_null() {
                return Err(win32_error("SelectObject"));
            }
        }
        Ok(surface)
    }

    fn select_font(&self, font: HFONT) -> Result<SelectedFont<'_>, String> {
        let previous = unsafe { SelectObject(self.dc, font as _) };
        if previous.is_null() {
            Err(win32_error("SelectObject font"))
        } else {
            Ok(SelectedFont { surface: self, previous })
        }
    }
}

struct SelectedFont<'a> {
    surface: &'a DibSurface,
    previous: HGDIOBJ,
}

impl Drop for SelectedFont<'_> {
    fn drop(&mut self) {
        unsafe { SelectObject(self.surface.dc, self.previous) };
    }
}

impl Drop for DibSurface {
    fn drop(&mut self) {
        unsafe {
            if !self.old_bitmap.is_null() {
                SelectObject(self.dc, self.old_bitmap);
            }
            // 복원에 실패해도 비트맵이 선택된 채 남지 않도록 DC를 먼저 해제한다.
            if !self.dc.is_null() {
                DeleteDC(self.dc);
            }
            if !self.bitmap.is_null() {
                DeleteObject(self.bitmap as _);
            }
            if !self.screen.is_null() {
                ReleaseDC(std::ptr::null_mut(), self.screen);
            }
        }
    }
}

const CI_MASK_SIDE: usize = 64;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ProviderCi { Codex, Claude }

impl ProviderCi {
    fn for_label(label: &str) -> Option<Self> {
        match label { "Codex" => Some(Self::Codex), "Claude" => Some(Self::Claude), _ => None }
    }

    fn mask(self) -> &'static [u8; CI_MASK_SIDE * CI_MASK_SIDE] {
        match self {
            Self::Codex => include_bytes!("../assets/provider-ci/codex.alpha"),
            Self::Claude => include_bytes!("../assets/provider-ci/claude.alpha"),
        }
    }

    fn color(self, theme: StripTheme) -> [u8; 3] {
        match (self, theme) {
            (Self::Codex, StripTheme::Light) => [0, 0, 0],
            (Self::Codex, StripTheme::Dark) => [255, 255, 255],
            (Self::Claude, _) => [0xD9, 0x77, 0x57],
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum RunContent { Text(String), Ci(ProviderCi) }

struct TextRun {
    content: RunContent,
    color: [u8; 3],
    width: i32,
}

struct TextLayout {
    runs: Vec<TextRun>,
    width: i32,
    height: i32,
}

fn measure_run(dc: HDC, text: &str) -> Result<(i32, i32), String> {
    if text.is_empty() { return Ok((0, 0)); }
    let text = wide(text);
    let mut rc = RECT { left: 0, top: 0, right: 4096, bottom: 0 };
    if unsafe { DrawTextW(dc, text.as_ptr(), -1, &mut rc, DT_SINGLELINE | DT_NOPREFIX | DT_CALCRECT) } == 0 {
        return Err(win32_error("DrawTextW measurement"));
    }
    Ok((rc.right, rc.bottom))
}

fn measure_layout(model: &StripModel, theme: StripTheme, font: HFONT, dpi: u32) -> Result<TextLayout, String> {
    let colors = palette(theme);
    let icon_size = dpi.checked_mul(16).and_then(|value| i32::try_from(value / 96).ok())
        .filter(|size| *size > 0).ok_or("strip CI size is invalid")?;
    let measure = DibSurface::for_size(1, 1)?;
    let _font = measure.select_font(font)?;
    let mut runs = Vec::new();
    let mut width: i32 = 0;
    let mut height: i32 = 0;
    let mut append = |content: RunContent, color| -> Result<(), String> {
        let (run_width, run_height) = match &content {
            RunContent::Text(text) => measure_run(measure.dc, text)?,
            RunContent::Ci(_) => (icon_size, icon_size),
        };
        if run_width < 0 || run_height < 0 {
            return Err("strip text measurement is invalid".to_string());
        }
        width = width.checked_add(run_width).ok_or("strip text width overflow")?;
        height = height.max(run_height);
        runs.push(TextRun { content, color, width: run_width });
        Ok(())
    };
    for (index, segment) in model.segments.iter().enumerate() {
        if index > 0 { append(RunContent::Text(" · ".into()), colors.separator)?; }
        // 같은 공급자의 기간별 값은 CI 하나 뒤에 묶어서 표시한다.
        if index == 0 || model.segments[index - 1].label != segment.label {
            if let Some(ci) = ProviderCi::for_label(&segment.label) {
                append(RunContent::Ci(ci), ci.color(theme))?;
            } else if segment.label == "Antigravity" {
                let color = match theme { StripTheme::Light => [0x71, 0x51, 0xAC], StripTheme::Dark => [0xB5, 0x8A, 0xF0] };
                append(RunContent::Text("AG".into()), color)?;
            } else {
                append(RunContent::Text(segment.label.clone()), colors.label)?;
            }
            append(RunContent::Text(" ".into()), colors.label)?;
        }
        if let Some(label) = segment.window_label {
            append(RunContent::Text(format!("{label} ")), colors.label)?;
        }
        append(RunContent::Text(segment.value.clone()), segment.value_color)?;
    }
    let padding = dpi.checked_mul(4).and_then(|value| i32::try_from(value / 96).ok())
        .and_then(|value| value.checked_mul(2)).ok_or("strip text padding overflow")?;
    height = height.checked_add(padding).ok_or("strip text height overflow")?;
    bitmap_byte_len(width, height)?;
    Ok(TextLayout { runs, width, height })
}

fn draw_run(dc: HDC, run: &TextRun, x: i32, height: i32) -> Result<(), String> {
    let RunContent::Text(text) = &run.content else { return Ok(()) };
    if text.is_empty() { return Ok(()); }
    let text = wide(text);
    let right = x.checked_add(run.width).ok_or("strip text position overflow")?;
    let mut rc = RECT { left: x, top: 0, right, bottom: height };
    let color = (run.color[0] as u32) | ((run.color[1] as u32) << 8) | ((run.color[2] as u32) << 16);
    unsafe {
        if SetTextColor(dc, color) == CLR_INVALID { return Err(win32_error("SetTextColor")); }
        if SetBkMode(dc, TRANSPARENT as i32) == 0 { return Err(win32_error("SetBkMode")); }
        if DrawTextW(dc, text.as_ptr(), -1, &mut rc, DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX) == 0 {
            return Err(win32_error("DrawTextW drawing"));
        }
    }
    Ok(())
}

/// CI의 가장자리 알파를 보존한다. GDI 텍스트 알파 복원이 끝난 뒤 빈 CI 영역에 합성한다.
fn draw_ci(buffer: &mut [u8], stride: usize, x: usize, height: usize, size: usize, ci: ProviderCi, rgb: [u8; 3]) {
    let mask = ci.mask();
    let top = (height - size) / 2;
    for dy in 0..size {
        let sy = ((dy as f64 + 0.5) * CI_MASK_SIDE as f64 / size as f64 - 0.5)
            .clamp(0.0, (CI_MASK_SIDE - 1) as f64);
        let y0 = sy.floor() as usize;
        let y1 = (y0 + 1).min(CI_MASK_SIDE - 1);
        let fy = sy - y0 as f64;
        for dx in 0..size {
            let sx = ((dx as f64 + 0.5) * CI_MASK_SIDE as f64 / size as f64 - 0.5)
                .clamp(0.0, (CI_MASK_SIDE - 1) as f64);
            let x0 = sx.floor() as usize;
            let x1 = (x0 + 1).min(CI_MASK_SIDE - 1);
            let fx = sx - x0 as f64;
            let upper = mask[y0 * CI_MASK_SIDE + x0] as f64 * (1.0 - fx) + mask[y0 * CI_MASK_SIDE + x1] as f64 * fx;
            let lower = mask[y1 * CI_MASK_SIDE + x0] as f64 * (1.0 - fx) + mask[y1 * CI_MASK_SIDE + x1] as f64 * fx;
            let alpha = (upper * (1.0 - fy) + lower * fy).round() as u8;
            let pixel = &mut buffer[((top + dy) * stride + x + dx) * 4..][..4];
            for (channel, color) in pixel[..3].iter_mut().zip(rgb.into_iter().rev()) {
                *channel = ((color as u16 * alpha as u16 + 127) / 255) as u8;
            }
            pixel[3] = alpha;
        }
    }
}

struct RenderedStrip {
    surface: DibSurface,
    layout: TextLayout,
}

fn render_model(model: &StripModel, theme: StripTheme, font: HFONT, dpi: u32) -> Result<RenderedStrip, String> {
    let layout = measure_layout(model, theme, font, dpi)?;
    let byte_len = bitmap_byte_len(layout.width, layout.height)?;
    let surface = DibSurface::for_size(layout.width, layout.height)?;
    // 투명 배경을 초기화하고 GDI가 그리는 동안 Rust 가변 슬라이스를 유지하지 않는다.
    unsafe { std::ptr::write_bytes(surface.pixels as *mut u8, 0, byte_len) };
    {
        let _font = surface.select_font(font)?;
        let mut x: i32 = 0;
        for run in &layout.runs {
            draw_run(surface.dc, run, x, layout.height)?;
            x = x.checked_add(run.width).ok_or("strip text position overflow")?;
        }
        debug_assert_eq!(x, layout.width);
        if unsafe { GdiFlush() } == 0 { return Err(win32_error("GdiFlush")); }
    } // 창 API의 동기 재진입 전에 셸 글꼴 선택을 복원한다.
    unsafe {
        let buffer = std::slice::from_raw_parts_mut(surface.pixels as *mut u8, byte_len);
        for pixel in buffer.chunks_exact_mut(4) {
            pixel[3] = if pixel[..3].iter().any(|value| *value != 0) { 255 } else { 0 };
        }
        let mut x = 0;
        for run in &layout.runs {
            if let RunContent::Ci(ci) = &run.content {
                draw_ci(buffer, layout.width as usize, x, layout.height as usize, run.width as usize, *ci, run.color);
            }
            x += run.width as usize;
        }
    }
    Ok(RenderedStrip { surface, layout })
}

fn rect_covers_monitor(window: RECT, monitor: RECT) -> bool {
    monitor.right > monitor.left && monitor.bottom > monitor.top
        && window.left <= monitor.left && window.top <= monitor.top
        && window.right >= monitor.right && window.bottom >= monitor.bottom
}

fn foreground_covers_taskbar_monitor(strip: HWND) -> bool {
    unsafe {
        let foreground = GetForegroundWindow();
        let taskbar = current_taskbar();
        if foreground.is_null() || taskbar.is_null() || foreground == strip || foreground == taskbar
            || foreground == GetDesktopWindow() || foreground == GetShellWindow()
            || IsWindowVisible(foreground) == 0 || IsIconic(foreground) != 0 {
            return false;
        }
        // 바탕 화면 클릭 시 전경이 되는 보조 shell 창도 전체화면 앱으로 오인하지 않는다.
        let mut class = [0u16; 64];
        let len = GetClassNameW(foreground, class.as_mut_ptr(), class.len() as i32);
        if len > 0 && matches!(String::from_utf16_lossy(&class[..len as usize]).as_str(),
            "Progman" | "WorkerW" | "Shell_SecondaryTrayWnd") {
            return false;
        }
        let monitor = MonitorFromWindow(taskbar, MONITOR_DEFAULTTONULL);
        if monitor.is_null() || MonitorFromWindow(foreground, MONITOR_DEFAULTTONULL) != monitor {
            return false; // 다른 모니터의 일반 borderless/F11 전체화면은 제외한다.
        }
        let mut info: MONITORINFO = std::mem::zeroed();
        info.cbSize = std::mem::size_of::<MONITORINFO>() as u32;
        let mut window: RECT = std::mem::zeroed();
        if GetMonitorInfoW(monitor, &mut info) == 0 || GetWindowRect(foreground, &mut window) == 0 {
            return false;
        }
        // rcWork가 아닌 전체 모니터와 비교한다. 일반 최대화의 보이지 않는 테두리도
        // 작업표시줄 높이를 덮지는 않으므로 전체화면으로 오인하지 않는다.
        rect_covers_monitor(window, info.rcMonitor)
    }
}

fn should_hide(strip: HWND) -> bool {
    let mut data: APPBARDATA = unsafe { std::mem::zeroed() };
    data.cbSize = std::mem::size_of::<APPBARDATA>() as u32;
    if unsafe { SHAppBarMessage(ABM_GETSTATE, &mut data) } & ABS_AUTOHIDE as usize != 0 {
        return true; // v1: 자동숨김 옵션이 켜진 동안 계속 숨긴다.
    }
    let mut notification = 0;
    if unsafe { SHQueryUserNotificationState(&mut notification) } == 0
        && matches!(notification, QUNS_RUNNING_D3D_FULL_SCREEN | QUNS_PRESENTATION_MODE) {
        return true;
    }
    foreground_covers_taskbar_monitor(strip)
}

/// CI와 셸 글꼴로 측정한 크기의 투명 스트립을 작업표시줄 위에 올린다.
fn hide_strip(hwnd: HWND) {
    let state = unsafe { (GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const StripState).as_ref() };
    if let Some(state) = state { state.enable_tooltip(false); }
    unsafe { ShowWindow(hwnd, SW_HIDE) };
}

#[derive(Debug, PartialEq, Eq)]
enum TaskbarOwnerSync { Unchanged, Changed, Missing }

fn set_window_owner(hwnd: HWND, owner: HWND) -> Result<(), String> {
    // An unowned popup legitimately returns zero on success; clear/check last error.
    unsafe { SetLastError(0) };
    let previous = unsafe { SetWindowLongPtrW(hwnd, GWLP_HWNDPARENT, owner as isize) };
    let error = unsafe { GetLastError() };
    if previous == 0 && error != 0 {
        return Err(format!("SetWindowLongPtrW taskbar owner failed: {}", std::io::Error::from_raw_os_error(error as i32)));
    }
    Ok(())
}

fn sync_taskbar_owner(hwnd: HWND, state: &StripState, taskbar: HWND) -> Result<TaskbarOwnerSync, String> {
    sync_taskbar_owner_with(hwnd, state, taskbar, set_window_owner)
}

fn sync_taskbar_owner_with(
    hwnd: HWND, state: &StripState, taskbar: HWND,
    assign: impl FnOnce(HWND, HWND) -> Result<(), String>,
) -> Result<TaskbarOwnerSync, String> {
    let owner = unsafe { GetWindow(hwnd, GW_OWNER) };
    let taskbar = if (taskbar.is_null() || unsafe { IsWindow(taskbar) } == 0)
        && is_primary_taskbar(owner) { owner } else { taskbar };
    if taskbar.is_null() || unsafe { IsWindow(taskbar) } == 0 {
        if !owner.is_null() {
            return Ok(if state.shell_recovery_pending.get() {
                TaskbarOwnerSync::Changed
            } else { TaskbarOwnerSync::Unchanged });
        }
        state.shell_recovery_pending.set(true);
        hide_strip(hwnd);
        return Ok(TaskbarOwnerSync::Missing);
    }
    // While Start or search is open, Explorer raises the taskbar into a shell band. The owned
    // strip rides along and GetWindow reports no owner until both return. Assigning the owner
    // in that state detaches the strip and strands it in the shell band, where it can never be
    // owned again (measured 2026-11-17, Windows 11 26300). Only the owner's destruction removes
    // the link, so a live taskbar that was attached before still owns this strip.
    let riding_shell_band = owner.is_null() && state.attached_taskbar.get() == taskbar;
    if owner != taskbar && !riding_shell_band {
        state.shell_recovery_pending.set(true);
        assign(hwnd, taskbar)?;
        // Windows can acknowledge this call without retaining a cross-band owner.
        // Keep the HWND/timer alive and retry instead of treating that as a binding.
        if unsafe { GetWindow(hwnd, GW_OWNER) } != taskbar {
            hide_strip(hwnd);
            return Ok(TaskbarOwnerSync::Missing);
        }
    }
    state.attached_taskbar.set(taskbar);
    // Explorer's cross-thread owner destruction disowns this popup, leaving its timer alive.
    // Rebind even if the replacement taskbar appeared between ticks without a missing interval.
    // Keep retrying until geometry is available and redraw has made a visibility decision.
    Ok(if state.shell_recovery_pending.get() { TaskbarOwnerSync::Changed } else { TaskbarOwnerSync::Unchanged })
}

/// Return a position immediately above the covering taskbar, preserving any menus above it.
/// EnumWindows avoids manually following a changing HWND linked list.
fn taskbar_recovery_anchor(strip: HWND, taskbar: HWND) -> Option<HWND> {
    unsafe {
        if strip.is_null() || taskbar.is_null() || strip == taskbar
            || IsWindowVisible(strip) == 0 || IsWindowVisible(taskbar) == 0 {
            return None;
        }
        let mut strip_rect: RECT = std::mem::zeroed();
        let mut taskbar_rect: RECT = std::mem::zeroed();
        if GetWindowRect(strip, &mut strip_rect) == 0 || GetWindowRect(taskbar, &mut taskbar_rect) == 0
            || strip_rect.left >= taskbar_rect.right || taskbar_rect.left >= strip_rect.right
            || strip_rect.top >= taskbar_rect.bottom || taskbar_rect.top >= strip_rect.bottom {
            return None;
        }
        struct OrderProbe { strip: HWND, taskbar: HWND, previous: HWND, anchor: Option<HWND> }
        unsafe extern "system" fn visit(hwnd: HWND, parameter: LPARAM) -> i32 {
            let probe = &mut *(parameter as *mut OrderProbe);
            if hwnd == probe.strip { return 0; } // Already above the taskbar.
            if hwnd == probe.taskbar {
                probe.anchor = Some(if probe.previous.is_null() { HWND_TOPMOST } else { probe.previous });
                return 0;
            }
            probe.previous = hwnd;
            1
        }
        let mut probe = OrderProbe { strip, taskbar, previous: std::ptr::null_mut(), anchor: None };
        EnumWindows(Some(visit), &mut probe as *mut _ as LPARAM);
        probe.anchor
    }
}

fn recover_occluded_strip(hwnd: HWND, covering_window: HWND) -> Result<(), String> {
    if taskbar_recovery_anchor(hwnd, covering_window).is_some() {
        redraw_with_order(hwnd, Some(covering_window), tray_left)?;
    }
    Ok(())
}

fn restore_visible_order(hwnd: HWND, state: &StripState, covering_window: HWND) -> Result<(), String> {
    let owner = unsafe { GetWindow(hwnd, GW_OWNER) };
    if (state.follow_taskbar_owner || !owner.is_null()) && (owner.is_null() || owner != state.attached_taskbar.get()) {
        return Ok(()); // During a shell-band transition the attachment may temporarily be unreadable.
    }
    if let Some(anchor) = taskbar_recovery_anchor(hwnd, covering_window) {
        let flags = SWP_NOACTIVATE | SWP_NOOWNERZORDER | SWP_NOMOVE | SWP_NOSIZE;
        if unsafe { SetWindowPos(hwnd, anchor, 0, 0, 0, 0, flags) } == 0 {
            return Err(win32_error("SetWindowPos shell recovery"));
        }
    }
    Ok(())
}

fn redraw(hwnd: HWND) -> Result<(), String> {
    redraw_with_order(hwnd, None, tray_left)
}

fn redraw_with_order(
    hwnd: HWND, recovery_cover: Option<HWND>, get_tray_left: impl FnOnce() -> Option<i32>,
) -> Result<(), String> {
    let state = unsafe { (GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const StripState).as_ref() };
    let Some(state) = state else { return Ok(()) };
    if state.follow_taskbar_owner {
        let taskbar = current_taskbar();
        if sync_taskbar_owner(hwnd, state, taskbar)? == TaskbarOwnerSync::Missing { return Ok(()); }
    }
    let model = state.model.lock().ok().and_then(|slot| slot.clone());
    let Some(mut model) = model else {
        state.sync_tooltip("");
        state.shell_recovery_pending.set(false);
        hide_strip(hwnd);
        return Ok(());
    };
    if should_hide(hwnd) {
        state.shell_recovery_pending.set(false);
        hide_strip(hwnd);
        return Ok(());
    }
    let (Some((taskbar, edge, dpi)), Some(tray)) = (taskbar_rect(), get_tray_left()) else {
        if state.follow_taskbar_owner { state.shell_recovery_pending.set(true); }
        if !state.follow_taskbar_owner || unsafe { GetWindow(hwnd, GW_OWNER) }.is_null() {
            hide_strip(hwnd);
        }
        return Ok(());
    };
    // 지원하지 않는 세로 작업표시줄에서는 렌더링 자체를 건너뛴다.
    if matches!(edge, TaskbarEdge::Left | TaskbarEdge::Right) {
        state.shell_recovery_pending.set(false);
        hide_strip(hwnd);
        return Ok(());
    }
    render_at_geometry_with_order(hwnd, state, &mut model, taskbar, edge, tray, dpi, recovery_cover)
}

#[cfg(test)]
fn render_at_geometry(
    hwnd: HWND, state: &StripState, model: &mut StripModel, taskbar: StripRect, edge: TaskbarEdge, tray: i32, dpi: u32,
) -> Result<(), String> {
    render_at_geometry_with_order(hwnd, state, model, taskbar, edge, tray, dpi, None)
}

fn render_at_geometry_with_order(
    hwnd: HWND, state: &StripState, model: &mut StripModel, taskbar: StripRect, edge: TaskbarEdge,
    tray: i32, dpi: u32, recovery_cover: Option<HWND>,
) -> Result<(), String> {
    // 이동 전 스트립 HWND는 이전 모니터의 DPI를 유지할 수 있다.
    // 작업표시줄의 DPI를 사용해야 공간 부족으로 숨긴 뒤에도 새 모니터에서 복원된다.
    let font = state.font_for_dpi(dpi)?;
    let theme = current_theme();
    retheme_model(model, theme);
    let mut rendered = render_model(model, theme, font, dpi)?;
    let mut tooltip = model.tooltip.clone();
    if place_strip(taskbar, edge, tray, (rendered.layout.width, rendered.layout.height)).is_none() {
        let mut compact = compact_model(model);
        retheme_model(&mut compact, theme);
        rendered = render_model(&compact, theme, font, dpi)?;
        tooltip = compact.tooltip;
    }
    let (width, height) = (rendered.layout.width, rendered.layout.height);
    let Some((x, y)) = place_strip(taskbar, edge, tray, (width, height)) else {
        state.shell_recovery_pending.set(false);
        hide_strip(hwnd);
        return Ok(());
    };
    let surface = &rendered.surface;
    unsafe {
        let mut position = POINT { x, y };
        let mut size = windows_sys::Win32::Foundation::SIZE { cx: width, cy: height };
        let mut source = POINT { x: 0, y: 0 };
        let blend = BLENDFUNCTION { BlendOp: AC_SRC_OVER as u8, BlendFlags: 0, SourceConstantAlpha: 255, AlphaFormat: AC_SRC_ALPHA as u8 };
        if UpdateLayeredWindow(hwnd, surface.screen, &mut position, &mut size, surface.dc, &mut source, 0 as COLORREF, &blend, ULW_ALPHA) == 0 {
            return Err(win32_error("UpdateLayeredWindow"));
        }
        // The layered bitmap is now committed, even if the subsequent placement fails.
        state.sync_tooltip(&tooltip);
        let mut flags = SWP_NOACTIVATE | SWP_NOOWNERZORDER | SWP_SHOWWINDOW;
        if recovery_cover.is_some() || state.follow_taskbar_owner || !GetWindow(hwnd, GW_OWNER).is_null() {
            flags |= SWP_NOZORDER;
        }
        if SetWindowPos(hwnd, HWND_TOPMOST, x, y, width, height, flags) == 0 {
            return Err(win32_error("SetWindowPos"));
        }
    }
    // Showing or rebinding an owned popup need not put it above Explorer. Measure the actual
    // order after showing it so initially hidden strips and already-visible strips both recover.
    if let Some(cover) = recovery_cover {
        restore_visible_order(hwnd, state, cover)?;
    }
    state.shell_recovery_pending.set(false);
    state.enable_tooltip(true);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::taskbar_strip::StripSegment;
    use windows_sys::Win32::Graphics::Gdi::{GetCurrentObject, GetObjectW, OBJ_BITMAP, OBJ_FONT};
    use windows_sys::Win32::UI::Controls::{
        TTHITTESTINFOW, TTM_GETMAXTIPWIDTH, TTM_GETTEXTW, TTM_GETTOOLCOUNT,
        TTM_GETTOOLINFOW, TTM_HITTESTW,
    };
    use windows_sys::Win32::UI::HiDpi::{
        AreDpiAwarenessContextsEqual, GetWindowDpiAwarenessContext, DPI_AWARENESS_CONTEXT_UNAWARE,
    };

    #[test]
    fn fullscreen_geometry_distinguishes_f11_from_normal_maximization() {
        let monitor = RECT { left: 0, top: 0, right: 1920, bottom: 1080 };
        assert!(rect_covers_monitor(monitor, monitor), "F11 has no non-client frame");
        assert!(rect_covers_monitor(RECT { left: -8, top: -8, right: 1928, bottom: 1088 }, monitor));
        assert!(!rect_covers_monitor(RECT { left: -8, top: -8, right: 1928, bottom: 1040 }, monitor),
            "ordinary maximization includes invisible borders but leaves the taskbar free");
        assert!(!rect_covers_monitor(RECT { left: -8, top: 40, right: 1928, bottom: 1088 }, monitor),
            "ordinary maximization also leaves a top taskbar free");
        assert!(!rect_covers_monitor(RECT { left: 0, top: 0, right: 1919, bottom: 1080 }, monitor));
    }

    #[test]
    fn fullscreen_geometry_handles_negative_coordinates_and_other_monitors() {
        let monitor = RECT { left: -2560, top: -400, right: 0, bottom: 1040 };
        assert!(rect_covers_monitor(monitor, monitor));
        assert!(!rect_covers_monitor(RECT { left: 0, top: 0, right: 1920, bottom: 1080 }, monitor));
        assert!(!rect_covers_monitor(RECT { left: -2560, top: -400, right: 0, bottom: 980 }, monitor));
        assert!(!rect_covers_monitor(monitor, RECT { left: 0, top: 0, right: 0, bottom: 0 }));
    }

    unsafe fn discard_quit_message() {
        let mut message: MSG = std::mem::zeroed();
        PeekMessageW(&mut message, std::ptr::null_mut(), WM_QUIT, WM_QUIT, PM_REMOVE);
    }

    #[test]
    #[ignore = "requires Windows Common Controls; run with --ignored --test-threads=1"]
    fn tooltip_control_consumes_model_updates_and_releases_with_owner() {
        std::thread::spawn(|| unsafe {
            struct WindowGuard(HWND);
            impl Drop for WindowGuard {
                fn drop(&mut self) {
                    unsafe { if IsWindow(self.0) != 0 { DestroyWindow(self.0); } }
                }
            }
            assert!(StripTooltip::new(std::ptr::null_mut()).is_err());
            let initial = "Claude · 갱신 대기 (캐시)\n마지막 동기화: 5분 전 (데이터 수집 기준)";
            let make_model = |text: &str| StripModel {
                segments: vec![StripSegment { label: "Claude".into(), window_label: Some("5h"), value: "72%".into(), value_color: [80, 180, 160], stale: false }],
                tooltip: text.into(),
            };
            let shared = Arc::new(Mutex::new(Some(make_model(initial))));
            let hwnd = create_window(StripState::new(Arc::clone(&shared), Box::new(|| {}))).unwrap();
            let owner = WindowGuard(hwnd);
            let tip = {
                let state = &*(GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const StripState);
                let slot = state.tooltip.borrow();
                slot.as_ref().unwrap().hwnd
            };
            let read_text = |expected: &str| {
                let mut buffer = vec![0u16; expected.encode_utf16().count() + 1];
                let mut info = TTTOOLINFOW {
                    cbSize: TOOL_INFO_SIZE,
                    hwnd, uId: hwnd as usize, lpszText: buffer.as_mut_ptr(),
                    ..std::mem::zeroed()
                };
                SendMessageW(tip, TTM_GETTEXTW, buffer.len(), &mut info as *mut _ as LPARAM);
                let len = buffer.iter().position(|unit| *unit == 0).unwrap_or(buffer.len());
                String::from_utf16(&buffer[..len]).unwrap()
            };
            // Exercise the same window message/redraw path used by StripHandle::update.
            SendMessageW(hwnd, WM_STRIP_REDRAW, 0, 0);
            assert_eq!(SendMessageW(tip, TTM_GETTOOLCOUNT, 0, 0), 1);
            assert_eq!(read_text(initial), initial, "native control must consume the model payload");
            let mut info = TTTOOLINFOW {
                cbSize: TOOL_INFO_SIZE,
                hwnd, uId: hwnd as usize, ..std::mem::zeroed()
            };
            assert_ne!(SendMessageW(tip, TTM_GETTOOLINFOW, 0, &mut info as *mut _ as LPARAM), 0);
            assert_eq!(info.uFlags & (TTF_IDISHWND | TTF_SUBCLASS), TTF_IDISHWND | TTF_SUBCLASS,
                "the control must intercept hover messages on the actual strip HWND");
            assert!(SendMessageW(tip, TTM_GETMAXTIPWIDTH, 0, 0) >= 360, "multiline tips are enabled");

            // Geometry/hit testing uses the real control, without moving the user's cursor.
            assert_ne!(SetWindowPos(hwnd, std::ptr::null_mut(), 0, 0, 240, 40,
                SWP_NOACTIVATE | SWP_NOZORDER | SWP_NOMOVE), 0);
            let mut hit = TTHITTESTINFOW { hwnd, pt: POINT { x: 5, y: 5 }, ti: info };
            hit.ti.lpszText = std::ptr::null_mut();
            assert_ne!(SendMessageW(tip, TTM_HITTESTW, 0, &mut hit as *mut _ as LPARAM), 0);
            assert_eq!(hit.ti.uId, hwnd as usize);
            SendMessageW(hwnd, WM_MOUSEMOVE, 0, (5 << 16) | 5);
            SendMessageW(hwnd, WM_MOUSELEAVE, 0, 0);

            let updated = format!("Claude · 로그인 필요\n{}", "갱신 대기 · 🕒 & 100%\n".repeat(100));
            *shared.lock().unwrap() = Some(make_model(&updated));
            SendMessageW(hwnd, WM_STRIP_REDRAW, 0, 0);
            let _heap_churn = vec![vec![42u16; updated.encode_utf16().count() + 1]; 16];
            assert_eq!(read_text(&updated), updated, "updated UTF-16 buffer must outlive SendMessage");
            SendMessageW(hwnd, WM_CANCELMODE, 0, 0);
            *shared.lock().unwrap() = None;
            SendMessageW(hwnd, WM_STRIP_REDRAW, 0, 0);
            assert_eq!(read_text(""), "");
            assert_eq!(IsWindowVisible(hwnd), 0);
            assert_eq!(IsWindowVisible(tip), 0);
            {
                let state = &*(GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const StripState);
                assert!(!state.tooltip.borrow().as_ref().unwrap().enabled);
            }
            drop(owner);
            assert_eq!(IsWindow(hwnd), 0);
            assert_eq!(IsWindow(tip), 0, "tooltip must not outlive its owner/buffer");
            discard_quit_message();
        }).join().unwrap();
    }

    #[test]
    #[ignore = "requires a Windows desktop; run with --ignored --test-threads=1"]
    fn shell_hooks_release_after_ten_window_lifecycles() {
        std::thread::spawn(|| unsafe {
            for cycle in 1..=10 {
                let hwnd = create_window(StripState::new(Arc::new(Mutex::new(None)), Box::new(|| {}))).unwrap();
                let state = &*(GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const StripState);
                let hooks = state.hooks;
                let timer = state.recovery_timer;
                let tooltip = state.tooltip.borrow().as_ref().unwrap().hwnd;
                assert!(hooks.iter().all(|hook| !hook.is_null()));
                assert_eq!(timer, SHELL_RECOVERY_TIMER);
                assert_eq!(SHELL_TARGET.with(Cell::get), hwnd);
                assert!(state.taskbar_created >= 0xc000);
                request_shell_redraw();
                assert!(SHELL_PENDING.with(Cell::get));
                assert_ne!(DestroyWindow(hwnd), 0);
                assert_eq!(IsWindow(hwnd), 0);
                assert_eq!(IsWindow(tooltip), 0, "owned tooltip must be released in cycle {cycle}");
                assert_eq!(KillTimer(hwnd, timer), 0, "timer must already be released in cycle {cycle}");
                assert!(SHELL_TARGET.with(Cell::get).is_null());
                assert!(!SHELL_PENDING.with(Cell::get));
                for hook in hooks {
                    assert_eq!(UnhookWinEvent(hook), 0, "hook must already be released in cycle {cycle}");
                }
                discard_quit_message();
            }
            eprintln!("10 strip HWND cycles: both hooks released and callback targets cleared");
        }).join().unwrap();
    }

    #[test]
    #[ignore = "requires a Windows desktop; run with --ignored --test-threads=1"]
    fn shell_hook_registration_failures_destroy_partial_state_and_allow_retry() {
        std::thread::spawn(|| unsafe {
            for fail_at in [0, 1] {
                let mut registered = Vec::new();
                let mut attempted_hwnd = std::ptr::null_mut();
                let result = create_window_with_hooks(
                    StripState::new(Arc::new(Mutex::new(None)), Box::new(|| {})),
                    |event| {
                        attempted_hwnd = SHELL_TARGET.with(Cell::get);
                        if registered.len() == fail_at { return Err("injected hook registration failure".into()); }
                        let hook = register_win_event(event)?;
                        registered.push(hook);
                        Ok(hook)
                    },
                );
                assert_eq!(result.unwrap_err(), "injected hook registration failure");
                assert!(!attempted_hwnd.is_null());
                assert_eq!(IsWindow(attempted_hwnd), 0);
                assert!(SHELL_TARGET.with(Cell::get).is_null());
                assert!(!SHELL_PENDING.with(Cell::get));
                for hook in registered { assert_eq!(UnhookWinEvent(hook), 0, "release partial registration"); }
                discard_quit_message();
            }
            let hwnd = create_window(StripState::new(Arc::new(Mutex::new(None)), Box::new(|| {}))).unwrap();
            assert_ne!(DestroyWindow(hwnd), 0, "retry succeeds after failed setup");
            eprintln!("first/second hook failure injection: HWND and hooks released; real registration retry succeeded");
        }).join().unwrap();
    }

    #[test]
    #[ignore = "requires a Windows desktop; run with --ignored --test-threads=1"]
    fn live_taskbar_survives_lookup_gaps_without_hiding_or_detaching_strip() {
        std::thread::spawn(|| unsafe {
            let taskbar = FindWindowW(wide("Shell_TrayWnd").as_ptr(), std::ptr::null());
            assert!(is_primary_taskbar(taskbar));
            let foreground = GetForegroundWindow();
            let cache = Cell::new(taskbar);
            assert_eq!(taskbar_from_cache(&cache, || {
                panic!("a validated live shell must not depend on lookup during a band transition")
            }), taskbar);

            let other = CreateWindowExW(WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                wide("STATIC").as_ptr(), std::ptr::null(), WS_POPUP,
                0, 0, 1, 1, std::ptr::null_mut(), std::ptr::null_mut(),
                GetModuleHandleW(std::ptr::null()), std::ptr::null());
            assert!(!other.is_null());
            assert!(!is_primary_taskbar(other), "reject a live handle with the wrong class");
            cache.set(other);
            assert_eq!(taskbar_from_cache(&cache, || taskbar), taskbar);
            assert_ne!(DestroyWindow(other), 0);
            cache.set(other);
            assert!(taskbar_from_cache(&cache, std::ptr::null_mut).is_null(),
                "a destroyed cached shell and missing replacement must remain unavailable");
            assert_eq!(taskbar_from_cache(&cache, || taskbar), taskbar);

            let strip = create_window(StripState::new(Arc::new(Mutex::new(None)), Box::new(|| {}))).unwrap();
            let state = &*(GetWindowLongPtrW(strip, GWLP_USERDATA) as *const StripState);
            assert_eq!(sync_taskbar_owner(strip, state, taskbar).unwrap(), TaskbarOwnerSync::Changed);
            state.shell_recovery_pending.set(false);
            assert_ne!(SetWindowPos(strip, HWND_TOPMOST, 0, 0, 0, 0,
                SWP_NOACTIVATE | SWP_NOOWNERZORDER | SWP_NOMOVE | SWP_NOSIZE | SWP_SHOWWINDOW), 0);
            assert_ne!(IsWindowVisible(strip), 0);
            assert_eq!(sync_taskbar_owner(strip, state, std::ptr::null_mut()).unwrap(), TaskbarOwnerSync::Unchanged);
            assert_eq!(GetWindow(strip, GW_OWNER), taskbar, "a lookup gap must not detach a live shell owner");
            assert_ne!(IsWindowVisible(strip), 0, "a lookup gap must not hide the surface");
            assert_eq!(GetForegroundWindow(), foreground);
            assert_ne!(DestroyWindow(strip), 0);
            discard_quit_message();
        }).join().unwrap();
    }

    #[test]
    #[ignore = "requires a Windows desktop; run with --ignored --test-threads=1"]
    fn cross_thread_owner_destruction_disowns_strip_without_ending_its_lifetime() {
        std::thread::spawn(|| unsafe {
            let (tx, rx) = std::sync::mpsc::channel();
            let owner_thread = std::thread::spawn(move || {
                let owner = CreateWindowExW(WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                    wide("STATIC").as_ptr(), std::ptr::null(), WS_POPUP,
                    0, 0, 1, 1, std::ptr::null_mut(), std::ptr::null_mut(),
                    GetModuleHandleW(std::ptr::null()), std::ptr::null());
                assert!(!owner.is_null());
                tx.send(owner as isize).unwrap();
                let mut message: MSG = std::mem::zeroed();
                while GetMessageW(&mut message, std::ptr::null_mut(), 0, 0) > 0 {
                    DispatchMessageW(&message);
                    if IsWindow(owner) == 0 { break; }
                }
                assert_eq!(IsWindow(owner), 0);
            });
            let owner = rx.recv().unwrap() as HWND;
            let strip = create_window(StripState::new(Arc::new(Mutex::new(None)), Box::new(|| {}))).unwrap();
            set_window_owner(strip, owner).unwrap();
            assert_eq!(GetWindow(strip, GW_OWNER), owner);
            assert_ne!(PostMessageW(owner, WM_CLOSE, 0, 0), 0);
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            while !owner_thread.is_finished() {
                let mut message: MSG = std::mem::zeroed();
                while PeekMessageW(&mut message, std::ptr::null_mut(), 0, 0, PM_REMOVE) != 0 {
                    DispatchMessageW(&message);
                }
                assert!(std::time::Instant::now() < deadline, "owner shutdown must not block");
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            owner_thread.join().unwrap();
            assert_ne!(IsWindow(strip), 0, "an owner on another thread must not destroy the strip");
            assert!(GetWindow(strip, GW_OWNER).is_null(), "the surviving popup must be disowned");
            let state = &*(GetWindowLongPtrW(strip, GWLP_USERDATA) as *const StripState);
            assert_eq!(state.recovery_timer, SHELL_RECOVERY_TIMER);
            assert_eq!(SHELL_TARGET.with(Cell::get), strip);
            let replacement = CreateWindowExW(WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                wide("STATIC").as_ptr(), std::ptr::null(), WS_POPUP,
                0, 0, 1, 1, std::ptr::null_mut(), std::ptr::null_mut(),
                GetModuleHandleW(std::ptr::null()), std::ptr::null());
            assert!(!replacement.is_null());
            assert_eq!(sync_taskbar_owner(strip, state, replacement).unwrap(), TaskbarOwnerSync::Changed);
            assert_eq!(GetWindow(strip, GW_OWNER), replacement, "bind a replacement without needing a missing tick");
            assert_ne!(DestroyWindow(strip), 0);
            assert_ne!(DestroyWindow(replacement), 0);
            discard_quit_message();
            eprintln!("cross-thread owner destroyed: strip survived, owner cleared, timer and hook target retained");
        }).join().unwrap();
    }

    #[test]
    #[ignore = "requires a Windows desktop; run with --ignored --test-threads=1"]
    fn attached_live_owner_is_not_reassigned_while_a_shell_band_hides_it() {
        std::thread::spawn(|| unsafe {
            let popup = || CreateWindowExW(WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                wide("STATIC").as_ptr(), std::ptr::null(), WS_POPUP,
                0, 0, 1, 1, std::ptr::null_mut(), std::ptr::null_mut(),
                GetModuleHandleW(std::ptr::null()), std::ptr::null());
            let owner = popup();
            assert!(!owner.is_null());
            let strip = create_window(StripState::new(Arc::new(Mutex::new(None)), Box::new(|| {}))).unwrap();
            let state = &*(GetWindowLongPtrW(strip, GWLP_USERDATA) as *const StripState);
            assert_eq!(sync_taskbar_owner(strip, state, owner).unwrap(), TaskbarOwnerSync::Changed);
            state.shell_recovery_pending.set(false);
            assert_ne!(SetWindowPos(strip, HWND_TOPMOST, 0, 0, 0, 0,
                SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE | SWP_SHOWWINDOW), 0);
            // Start raises the taskbar and its owned strip into a shell band, where GW_OWNER reads
            // null although the link is intact. Clearing the owner gives a synthetic window that reading.
            set_window_owner(strip, std::ptr::null_mut()).unwrap();
            assert_eq!(sync_taskbar_owner_with(strip, state, owner, |_, _| {
                panic!("reassigning a live attached owner strands the strip in the shell band")
            }).unwrap(), TaskbarOwnerSync::Unchanged);
            assert_ne!(IsWindowVisible(strip), 0, "an unreadable owner must not hide the strip");
            assert!(!state.shell_recovery_pending.get());

            // A destroyed taskbar is the one real way to lose the owner; its replacement binds.
            assert_ne!(DestroyWindow(owner), 0);
            let replacement = popup();
            assert!(!replacement.is_null());
            assert_eq!(sync_taskbar_owner(strip, state, replacement).unwrap(), TaskbarOwnerSync::Changed);
            assert_eq!(GetWindow(strip, GW_OWNER), replacement);
            assert_ne!(DestroyWindow(strip), 0);
            assert_ne!(DestroyWindow(replacement), 0);
            discard_quit_message();
        }).join().unwrap();
    }

    #[test]
    #[ignore = "requires a Windows desktop; run with --ignored --test-threads=1"]
    fn taskbar_owner_sync_recovers_shell_replacement_without_reordering_or_activating_owner() {
        std::thread::spawn(|| unsafe {
            struct Windows(Vec<HWND>);
            impl Drop for Windows {
                fn drop(&mut self) {
                    for hwnd in self.0.iter().rev() { unsafe { if IsWindow(*hwnd) != 0 { DestroyWindow(*hwnd); } } }
                }
            }
            let foreground = GetForegroundWindow();
            let mut windows = Windows(Vec::new());
            let geometry = StripRect { left: 20, top: 20, right: 800, bottom: 80 };
            for _ in 0..2 {
                let hwnd = CreateWindowExW(
                    WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_TOPMOST | WS_EX_LAYERED,
                    wide("STATIC").as_ptr(), std::ptr::null(), WS_POPUP,
                    20, 20, 780, 60, std::ptr::null_mut(), std::ptr::null_mut(),
                    GetModuleHandleW(std::ptr::null()), std::ptr::null(),
                );
                assert!(!hwnd.is_null());
                windows.0.push(hwnd);
                assert_ne!(SetLayeredWindowAttributes(hwnd, 0, 1, LWA_ALPHA), 0);
                assert_ne!(SetWindowPos(hwnd, HWND_TOPMOST, 0, 0, 0, 0,
                    SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE | SWP_SHOWWINDOW), 0);
            }
            let (owner, replacement) = (windows.0[0], windows.0[1]);
            let mut model = StripModel {
                segments: vec![StripSegment { label: "Codex".into(), window_label: Some("5h"),
                    value: "42%".into(), value_color: [0; 3], stale: false }],
                tooltip: "owner binding regression".into(),
            };
            let strip = create_window(StripState::new(Arc::new(Mutex::new(Some(model.clone()))), Box::new(|| {}))).unwrap();
            windows.0.push(strip);
            let state = &*(GetWindowLongPtrW(strip, GWLP_USERDATA) as *const StripState);
            assert!(!state.follow_taskbar_owner, "synthetic HWNDs must never bind the real taskbar");
            assert!(GetWindow(strip, GW_OWNER).is_null());
            assert!(set_window_owner(std::ptr::null_mut(), owner).is_err(), "check native owner assignment failures");
            assert_ne!(SetWindowPos(strip, HWND_TOPMOST, 0, 0, 0, 0,
                SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE | SWP_SHOWWINDOW), 0);
            assert_eq!(sync_taskbar_owner_with(strip, state, owner, |_, _| Ok(())).unwrap(),
                TaskbarOwnerSync::Missing, "API success without an actual owner must stay pending");
            assert!(state.shell_recovery_pending.get());
            assert_eq!(IsWindowVisible(strip), 0);
            assert!(GetWindow(strip, GW_OWNER).is_null());
            assert_eq!(sync_taskbar_owner(strip, state, owner).unwrap(), TaskbarOwnerSync::Changed);
            assert_eq!(GetWindow(strip, GW_OWNER), owner);
            assert_eq!(sync_taskbar_owner(strip, state, owner).unwrap(), TaskbarOwnerSync::Changed,
                "keep retrying until geometry/rendering becomes available");
            assert_ne!(SetWindowPos(replacement, HWND_TOPMOST, 0, 0, 0, 0,
                SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE), 0);
            assert!(taskbar_recovery_anchor(owner, replacement).is_some());
            render_at_geometry(strip, state, &mut model, geometry, TaskbarEdge::Top, geometry.right, 96).unwrap();
            assert!(taskbar_recovery_anchor(owner, replacement).is_some(), "render must not raise its shell owner");
            assert_eq!(sync_taskbar_owner(strip, state, owner).unwrap(), TaskbarOwnerSync::Unchanged);
            assert_eq!(GetForegroundWindow(), foreground);
            assert_ne!(IsWindowVisible(strip), 0);

            assert_eq!(sync_taskbar_owner(strip, state, std::ptr::null_mut()).unwrap(), TaskbarOwnerSync::Unchanged);
            assert_eq!(GetWindow(strip, GW_OWNER), owner, "missing lookup must not revoke an existing binding");
            assert_ne!(IsWindowVisible(strip), 0, "missing lookup must not hide an owned surface");
            set_window_owner(strip, std::ptr::null_mut()).unwrap(); // Simulate the shell's destruction/disowning.
            assert_eq!(sync_taskbar_owner(strip, state, std::ptr::null_mut()).unwrap(), TaskbarOwnerSync::Missing);
            assert_eq!(IsWindowVisible(strip), 0);
            assert!(GetWindow(strip, GW_OWNER).is_null());
            assert!(state.shell_recovery_pending.get());
            assert_eq!(sync_taskbar_owner(strip, state, replacement).unwrap(), TaskbarOwnerSync::Changed);
            assert_eq!(GetWindow(strip, GW_OWNER), replacement);
            render_at_geometry(strip, state, &mut model, geometry, TaskbarEdge::Top, geometry.right, 96).unwrap();
            assert_ne!(IsWindowVisible(strip), 0, "same HWND recovers after a shell outage");
            assert!(!state.shell_recovery_pending.get());
            hide_strip(strip);
            assert_eq!(sync_taskbar_owner(strip, state, replacement).unwrap(), TaskbarOwnerSync::Unchanged);
            assert_eq!(IsWindowVisible(strip), 0, "a stable owner must not undo intentional hiding");
            assert_eq!(GetForegroundWindow(), foreground);
            drop(windows);
            discard_quit_message();
            eprintln!("checked owner assignment, missing/replaced shell, redraw retry, owner Z order and focus: PASS");
        }).join().unwrap();
    }

    #[test]
    #[ignore = "requires a Windows desktop; run with --ignored --test-threads=1"]
    fn recovery_timer_registration_failure_releases_window_hooks_and_tooltip() {
        std::thread::spawn(|| unsafe {
            let mut attempted = std::ptr::null_mut();
            let mut tooltip = std::ptr::null_mut();
            let mut hooks = Vec::new();
            let result = create_window_with_resources(
                StripState::new(Arc::new(Mutex::new(None)), Box::new(|| {})),
                |event| {
                    let hook = register_win_event(event)?;
                    hooks.push(hook);
                    Ok(hook)
                },
                |hwnd| {
                    attempted = hwnd;
                    let state = &*(GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const StripState);
                    tooltip = state.tooltip.borrow().as_ref().unwrap().hwnd;
                    Err("injected recovery timer registration failure".into())
                },
            );
            assert_eq!(result.unwrap_err(), "injected recovery timer registration failure");
            assert!(!attempted.is_null() && !tooltip.is_null());
            assert_eq!(IsWindow(attempted), 0);
            assert_eq!(IsWindow(tooltip), 0);
            assert!(SHELL_TARGET.with(Cell::get).is_null());
            for hook in hooks { assert_eq!(UnhookWinEvent(hook), 0); }
            discard_quit_message();
            let hwnd = create_window(StripState::new(Arc::new(Mutex::new(None)), Box::new(|| {}))).unwrap();
            assert_ne!(DestroyWindow(hwnd), 0, "timer registration can retry after failed setup");
            discard_quit_message();
        }).join().unwrap();
    }

    #[test]
    #[ignore = "requires a Windows desktop; run with --ignored --test-threads=1"]
    fn recovery_order_preserves_popups_and_skips_hidden_uncovered_windows() {
        std::thread::spawn(|| unsafe {
            struct Windows(Vec<HWND>);
            impl Drop for Windows {
                fn drop(&mut self) { for hwnd in &self.0 { unsafe { DestroyWindow(*hwnd); } } }
            }
            let mut windows = Windows(Vec::new());
            let foreground = GetForegroundWindow();
            for _ in 0..3 {
                let hwnd = CreateWindowExW(
                    WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_TOPMOST | WS_EX_LAYERED,
                    wide("STATIC").as_ptr(), std::ptr::null(), WS_POPUP,
                    20, 20, 80, 30, std::ptr::null_mut(), std::ptr::null_mut(),
                    GetModuleHandleW(std::ptr::null()), std::ptr::null(),
                );
                assert!(!hwnd.is_null());
                windows.0.push(hwnd);
                assert_ne!(SetLayeredWindowAttributes(hwnd, 0, 1, LWA_ALPHA), 0);
                assert_ne!(SetWindowPos(hwnd, HWND_TOPMOST, 0, 0, 0, 0,
                    SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE | SWP_SHOWWINDOW), 0);
            }
            let (strip, taskbar, popup) = (windows.0[0], windows.0[1], windows.0[2]);
            let anchor = taskbar_recovery_anchor(strip, taskbar).expect("cover reproduces missing strip");
            assert_eq!(anchor, popup, "place after the menu, immediately before the taskbar");
            assert_ne!(SetWindowPos(strip, anchor, 0, 0, 0, 0,
                SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE), 0);
            assert!(taskbar_recovery_anchor(strip, taskbar).is_none(), "strip now precedes cover");
            assert!(taskbar_recovery_anchor(popup, strip).is_none(), "popup stays ahead of strip");
            assert_eq!(GetForegroundWindow(), foreground, "recovery must never activate a window");

            // An unrelated window above the strip must not trigger recovery.
            assert!(taskbar_recovery_anchor(strip, std::ptr::null_mut()).is_none());
            ShowWindow(strip, SW_HIDE);
            assert!(taskbar_recovery_anchor(strip, taskbar).is_none());
            assert_ne!(SetWindowPos(strip, taskbar, 200, 200, 0, 0,
                SWP_NOACTIVATE | SWP_NOSIZE | SWP_SHOWWINDOW), 0);
            assert!(taskbar_recovery_anchor(strip, taskbar).is_none(), "nonoverlapping window is harmless");
            assert_ne!(SetWindowPos(strip, taskbar, 20, 20, 0, 0,
                SWP_NOACTIVATE | SWP_NOSIZE), 0);
            ShowWindow(taskbar, SW_HIDE);
            assert!(taskbar_recovery_anchor(strip, taskbar).is_none());
        }).join().unwrap();
    }

    #[test]
    #[ignore = "requires a visible Windows taskbar; run with --ignored --test-threads=1"]
    fn owned_timer_recovers_covered_strip_and_commits_tooltip_with_pixels() {
        std::thread::spawn(|| unsafe {
            let model = |value: &str| StripModel {
                segments: vec![StripSegment { label: "Codex".into(), window_label: Some("5h"),
                    value: value.into(), value_color: [0; 3], stale: false }],
                tooltip: format!("Codex 5h {value}"),
            };
            let shared = Arc::new(Mutex::new(Some(model("100%"))));
            let hwnd = create_window(StripState::for_taskbar(Arc::clone(&shared), Box::new(|| {}))).unwrap();
            let state = &*(GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const StripState);
            let taskbar = current_taskbar();
            let foreground = GetForegroundWindow();
            let (bounds, _, _) = taskbar_rect().expect("requires a visible horizontal taskbar");
            assert!(!should_hide(hwnd));
            assert!(state.follow_taskbar_owner);
            // Begin behind Explorer, as a surviving popup can be before binding a replacement shell.
            assert_ne!(SetWindowPos(hwnd, taskbar, bounds.left, bounds.top, 10, 10,
                SWP_NOACTIVATE | SWP_NOOWNERZORDER | SWP_SHOWWINDOW), 0);
            assert!(taskbar_recovery_anchor(hwnd, taskbar).is_some());
            SendMessageW(hwnd, WM_TIMER, SHELL_RECOVERY_TIMER, 0);
            assert_eq!(GetWindow(hwnd, GW_OWNER), taskbar);
            assert_ne!(IsWindowVisible(hwnd), 0);
            assert!(taskbar_recovery_anchor(hwnd, taskbar).is_none(), "owned strip must be above Explorer");

            let width = || {
                let mut rect: RECT = std::mem::zeroed();
                assert_ne!(GetWindowRect(hwnd, &mut rect), 0);
                rect.right - rect.left
            };
            let tooltip = || state.tooltip.borrow().as_ref().unwrap().text.clone();
            // Exercise the stable-owner recovery branch with an overlapping, disposable shell
            // surface. Windows normally prevents placing an owned popup below its actual owner.
            let mut surface: RECT = std::mem::zeroed();
            assert_ne!(GetWindowRect(hwnd, &mut surface), 0);
            let cover = CreateWindowExW(WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_LAYERED,
                wide("STATIC").as_ptr(), std::ptr::null(), WS_POPUP, surface.left, surface.top, 10, 10,
                std::ptr::null_mut(), std::ptr::null_mut(), GetModuleHandleW(std::ptr::null()), std::ptr::null());
            assert!(!cover.is_null());
            assert_ne!(SetLayeredWindowAttributes(cover, 0, 1, LWA_ALPHA), 0);
            assert_ne!(SetWindowPos(cover, HWND_TOPMOST, 0, 0, 0, 0,
                SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE | SWP_SHOWWINDOW), 0);
            assert!(taskbar_recovery_anchor(hwnd, cover).is_some());
            recover_occluded_strip(hwnd, cover).unwrap();
            assert!(taskbar_recovery_anchor(hwnd, cover).is_none());
            assert_eq!(GetWindow(hwnd, GW_OWNER), taskbar);
            assert_ne!(DestroyWindow(cover), 0);

            let old_width = width();
            assert_eq!(tooltip(), wide("Codex 5h 100%"));
            *shared.lock().unwrap() = Some(model("1%"));
            redraw_with_order(hwnd, None, || None).unwrap();
            assert!(state.shell_recovery_pending.get());
            assert_ne!(IsWindowVisible(hwnd), 0);
            assert_eq!(width(), old_width);
            assert_eq!(tooltip(), wide("Codex 5h 100%"), "keep the tooltip of the still-visible frame");

            SendMessageW(hwnd, WM_TIMER, SHELL_RECOVERY_TIMER, 0);
            assert!(!state.shell_recovery_pending.get());
            assert!(width() < old_width, "paint the shorter value on recovery");
            assert_eq!(tooltip(), wide("Codex 5h 1%"));
            assert_eq!(GetWindow(hwnd, GW_OWNER), taskbar);
            assert!(taskbar_recovery_anchor(hwnd, taskbar).is_none());
            assert_eq!(GetForegroundWindow(), foreground);
            assert_ne!(DestroyWindow(hwnd), 0);
            discard_quit_message();
        }).join().unwrap();
    }

    #[test]
    #[ignore = "requires a visible Windows taskbar; run with --ignored --test-threads=1"]
    fn recovery_timer_repairs_repeated_occlusion_without_shell_events_or_model_updates() {
        std::thread::spawn(|| unsafe {
            struct WindowGuard(HWND);
            impl Drop for WindowGuard {
                fn drop(&mut self) { unsafe { if IsWindow(self.0) != 0 { DestroyWindow(self.0); } } }
            }
            let model = Arc::new(Mutex::new(Some(StripModel {
                segments: vec![StripSegment { label: "Codex".into(), window_label: Some("5h"),
                    value: "42%".into(), value_color: [0; 3], stale: false }],
                tooltip: "SPECTRA recovery regression".into(),
            })));
            let hwnd = create_window(StripState::new(Arc::clone(&model), Box::new(|| {}))).unwrap();
            let _guard = WindowGuard(hwnd);
            assert!(!should_hide(hwnd), "run with auto-hide/fullscreen disabled");
            redraw(hwnd).unwrap();
            assert_ne!(IsWindowVisible(hwnd), 0);
            let taskbar = FindWindowW(wide("Shell_TrayWnd").as_ptr(), std::ptr::null());
            assert!(!taskbar.is_null());
            let foreground = GetForegroundWindow();
            for _ in 0..3 {
                // Move only our disposable HWND. The actual taskbar and installed app are untouched.
                assert_ne!(SetWindowPos(hwnd, taskbar, 0, 0, 0, 0,
                    SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE), 0);
                assert!(taskbar_recovery_anchor(hwnd, taskbar).is_some(), "old behavior remains covered");
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
                loop {
                    // Intentionally dispatch no foreground/location/model messages: only real WM_TIMER.
                    let mut message: MSG = std::mem::zeroed();
                    if PeekMessageW(&mut message, hwnd, WM_TIMER, WM_TIMER, PM_REMOVE) != 0 {
                        assert_eq!(message.wParam, SHELL_RECOVERY_TIMER);
                        DispatchMessageW(&message);
                        break;
                    }
                    assert!(std::time::Instant::now() < deadline, "recovery timer must tick");
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                assert!(taskbar_recovery_anchor(hwnd, taskbar).is_none(), "timer must restore Z order");
                assert_ne!(IsWindowVisible(hwnd), 0);
                assert_eq!(GetForegroundWindow(), foreground);
            }
            let state = &*(GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const StripState);
            state.font_dpi.set(0);
            for _ in 0..3 { SendMessageW(hwnd, WM_TIMER, SHELL_RECOVERY_TIMER, 0); }
            assert_eq!(state.font_dpi.get(), 0, "stable timer ticks do not rerender or allocate fonts");
            hide_strip(hwnd);
            SendMessageW(hwnd, WM_TIMER, SHELL_RECOVERY_TIMER, 0);
            assert_eq!(IsWindowVisible(hwnd), 0, "intentional hiding must survive the timer");
            assert_eq!(state.font_dpi.get(), 0);
            redraw(hwnd).unwrap();
            *model.lock().unwrap() = None;
            assert_ne!(SetWindowPos(hwnd, taskbar, 0, 0, 0, 0,
                SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE), 0);
            SendMessageW(hwnd, WM_TIMER, SHELL_RECOVERY_TIMER, 0);
            assert_eq!(IsWindowVisible(hwnd), 0, "recovery must recheck the current model");
            assert_ne!(DestroyWindow(hwnd), 0);
            discard_quit_message();
            eprintln!("three native timer-only recoveries, no stable redraw, hidden/model policy and focus preservation: PASS");
        }).join().unwrap();
    }

    #[test]
    #[ignore = "requires a Windows desktop; run with --ignored --test-threads=1"]
    fn shell_callbacks_filter_coalesce_and_recover_from_a_failed_post() {
        std::thread::spawn(|| unsafe {
            let model = Arc::new(Mutex::new(None));
            let hwnd = create_window(StripState::new(Arc::clone(&model), Box::new(|| {}))).unwrap();
            let invoke = |event, window, object, child| {
                on_win_event(std::ptr::null_mut(), event, window, object, child, 0, 0);
            };
            // 콜백은 앱/모델 잠금을 잡지 않는다. NULL 전경 전환도 한 번만 큐에 넣는다.
            {
                let _locked = model.lock().unwrap();
                invoke(EVENT_SYSTEM_FOREGROUND, hwnd, OBJID_WINDOW, 0);
                invoke(EVENT_OBJECT_LOCATIONCHANGE, GetForegroundWindow(), OBJID_CLIENT, 0);
                invoke(EVENT_OBJECT_LOCATIONCHANGE, GetForegroundWindow(), OBJID_WINDOW, 1);
                invoke(EVENT_OBJECT_LOCATIONCHANGE, std::ptr::null_mut(), OBJID_WINDOW, 0);
                assert!(!SHELL_PENDING.with(Cell::get), "ignore own/child/non-window location events");
                for _ in 0..100 { invoke(EVENT_SYSTEM_FOREGROUND, std::ptr::null_mut(), OBJID_WINDOW, 0); }
                assert!(SHELL_PENDING.with(Cell::get));
            }
            let mut message: MSG = std::mem::zeroed();
            assert_ne!(PeekMessageW(&mut message, hwnd, WM_STRIP_SHELL_CHANGED, WM_STRIP_SHELL_CHANGED, PM_REMOVE), 0);
            assert_eq!(message.message, WM_STRIP_SHELL_CHANGED);
            let mut duplicate: MSG = std::mem::zeroed();
            assert_eq!(PeekMessageW(&mut duplicate, hwnd, WM_STRIP_SHELL_CHANGED, WM_STRIP_SHELL_CHANGED, PM_REMOVE), 0);
            DispatchMessageW(&message);
            assert!(!SHELL_PENDING.with(Cell::get), "message handling permits the next event");
            assert_eq!(IsWindowVisible(hwnd), 0, "empty-cache redraw stays hidden with hooks alive");
            let foreground = GetForegroundWindow();
            assert!(!foreground.is_null());
            invoke(EVENT_OBJECT_LOCATIONCHANGE, foreground, OBJID_WINDOW, 0);
            assert!(SHELL_PENDING.with(Cell::get), "foreground resize is observed while hidden");
            assert_ne!(PeekMessageW(&mut message, hwnd, WM_STRIP_SHELL_CHANGED, WM_STRIP_SHELL_CHANGED, PM_REMOVE), 0);
            DispatchMessageW(&message);
            let taskbar = FindWindowW(wide("Shell_TrayWnd").as_ptr(), std::ptr::null());
            let notify = FindWindowExW(taskbar, std::ptr::null_mut(), wide("TrayNotifyWnd").as_ptr(), std::ptr::null());
            for shell_window in [taskbar, notify] {
                assert!(!shell_window.is_null(), "desktop shell window must exist for this native test");
                invoke(EVENT_OBJECT_LOCATIONCHANGE, shell_window, OBJID_WINDOW, CHILDID_SELF as i32);
                assert!(SHELL_PENDING.with(Cell::get), "taskbar/tray geometry changes must redraw even while hidden");
                assert_ne!(PeekMessageW(&mut message, hwnd, WM_STRIP_SHELL_CHANGED, WM_STRIP_SHELL_CHANGED, PM_REMOVE), 0);
                DispatchMessageW(&message);
                assert!(!SHELL_PENDING.with(Cell::get));
            }
            let state = &*(GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const StripState);
            let font = state.font_for_dpi(96).unwrap();
            SendMessageW(hwnd, WM_SETTINGCHANGE, 0, 0);
            assert_eq!(state.font_dpi.get(), 0, "settings invalidate the font without deleting a selected object");
            assert_eq!(state.font.get(), font);
            SendMessageW(hwnd, WM_DISPLAYCHANGE, 0, 0);
            SendMessageW(hwnd, WM_DPICHANGED, 0, 0);
            SendMessageW(hwnd, state.taskbar_created, 0, 0);
            assert_ne!(PeekMessageW(&mut message, hwnd, WM_STRIP_SHELL_CHANGED, WM_STRIP_SHELL_CHANGED, PM_REMOVE), 0);
            assert_eq!(PeekMessageW(&mut duplicate, hwnd, WM_STRIP_SHELL_CHANGED, WM_STRIP_SHELL_CHANGED, PM_REMOVE), 0);
            DispatchMessageW(&message);
            assert_ne!(DestroyWindow(hwnd), 0);
            invoke(EVENT_SYSTEM_FOREGROUND, std::ptr::null_mut(), OBJID_WINDOW, 0);
            assert!(!SHELL_PENDING.with(Cell::get), "late callback after destroy does nothing");
            // 파기된 우리 HWND로 PostMessage 실패를 일으킨 뒤 pending이 풀리는지 확인한다.
            SHELL_TARGET.with(|target| target.set(hwnd));
            request_shell_redraw();
            assert!(!SHELL_PENDING.with(Cell::get), "failed post must not latch pending");
            SHELL_TARGET.with(|target| target.set(std::ptr::null_mut()));
            eprintln!("callback filters, 100-to-1 coalescing, hidden resize, taskbar/tray geometry, shell messages, teardown and post failure: PASS");
        }).join().unwrap();
    }

    #[test]
    #[ignore = "requires a Windows desktop; run with --ignored --test-threads=1"]
    fn strip_geometry_hides_and_recovers_the_native_window_and_tooltip() {
        std::thread::spawn(|| unsafe {
            use std::sync::atomic::{AtomicUsize, Ordering};
            struct WindowGuard(HWND);
            impl Drop for WindowGuard {
                fn drop(&mut self) {
                    unsafe { if IsWindow(self.0) != 0 { DestroyWindow(self.0); } }
                }
            }
            let clicks = Arc::new(AtomicUsize::new(0));
            let callback_clicks = Arc::clone(&clicks);
            let hwnd = create_window(StripState::new(Arc::new(Mutex::new(None)), Box::new(move || {
                callback_clicks.fetch_add(1, Ordering::Relaxed);
            }))).unwrap();
            let _window = WindowGuard(hwnd);
            let state = &*(GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const StripState);
            let tip = state.tooltip.borrow().as_ref().unwrap().hwnd;
            let mut model = StripModel {
                segments: [("Codex", "5h", "100%"), ("Codex", "7d", "20%"),
                    ("Claude", "5h", "8%"), ("Claude", "7d", "—"), ("Antigravity", "", "83%")].into_iter()
                    .map(|(label, period, value)| StripSegment {
                        label: label.into(), window_label: (!period.is_empty()).then_some(period), value: value.into(), value_color: [0; 3], stale: false,
                    }).collect(),
                tooltip: "SPECTRA synthetic geometry test".into(),
            };
            state.sync_tooltip(&model.tooltip);
            let (taskbar, edge, dpi) = taskbar_rect().expect("desktop taskbar geometry");
            let shell = FindWindowW(wide("Shell_TrayWnd").as_ptr(), std::ptr::null());
            assert_eq!(dpi, GetDpiForWindow(shell), "render at the destination taskbar DPI");
            assert!(matches!(edge, TaskbarEdge::Top | TaskbarEdge::Bottom));
            // 실제 HWND/GDI 경로에 합성 트레이 경계만 주입한다. 셸 설정은 변경하지 않는다.
            for visible in [false, true, false, true] {
                let tray = if visible { taskbar.right } else { taskbar.left + 1 };
                render_at_geometry(hwnd, state, &mut model, taskbar, edge, tray, dpi).unwrap();
                assert_eq!(IsWindowVisible(hwnd) != 0, visible);
                assert_eq!(state.tooltip.borrow().as_ref().unwrap().enabled, visible);
                if visible {
                    let mut rect: RECT = std::mem::zeroed();
                    assert_ne!(GetWindowRect(hwnd, &mut rect), 0);
                    assert_eq!(rect.right, tray);
                    assert!(rect.left >= taskbar.left && rect.top >= taskbar.top && rect.bottom <= taskbar.bottom);
                    SendMessageW(hwnd, WM_LBUTTONUP, 0, 0);
                } else {
                    assert_eq!(IsWindowVisible(tip), 0, "hidden strip must not leave a tooltip above other windows");
                }
            }
            assert_eq!(clicks.load(Ordering::Relaxed), 2, "click callback survives hide/recover cycles");
            let font = state.font_for_dpi(dpi).unwrap();
            let full_width = measure_layout(&model, current_theme(), font, dpi).unwrap().width;
            let compact = compact_model(&model);
            assert_eq!(compact.segments.iter().map(|s| s.label.as_str()).collect::<Vec<_>>(), ["Codex", "Claude", "Antigravity"]);
            let compact_width = measure_layout(&compact, current_theme(), font, dpi).unwrap().width;
            assert!(compact_width < full_width);
            for (available, expected_width) in [(compact_width, compact_width), (full_width, full_width)] {
                render_at_geometry(hwnd, state, &mut model, taskbar, edge, taskbar.left + available, dpi).unwrap();
                assert_ne!(IsWindowVisible(hwnd), 0, "three providers remain visible in narrow and wide layouts");
                let mut rect: RECT = std::mem::zeroed();
                assert_ne!(GetWindowRect(hwnd, &mut rect), 0);
                assert_eq!(rect.right - rect.left, expected_width);
                assert_eq!(rect.left, taskbar.left, "no horizontal clipping at the exact fit boundary");
                let tooltip = state.tooltip.borrow();
                let text = String::from_utf16_lossy(&tooltip.as_ref().unwrap().text);
                assert_eq!(text.starts_with("간결 표시 · 서비스별 최소 잔여율"), available == compact_width);
                assert!(text.contains(&model.tooltip), "detailed model and period context survives compression");
            }
            let font = state.font_for_dpi(96).unwrap();
            let compact_height = render_model(&model, current_theme(), font, 96).unwrap().layout.height;
            let compact_taskbar = StripRect { bottom: taskbar.top + compact_height, ..taskbar };
            // 한 HWND의 DPI는 그대로 두고 대상 셸 DPI만 300%→100%로 바꾼다.
            // 이전 고배율 폰트가 남아 낮은 작업표시줄에서 영구 숨김되는 회귀를 검증한다.
            for target_dpi in [288, 96, 288, 96] {
                render_at_geometry(hwnd, state, &mut model, compact_taskbar, edge, taskbar.right, target_dpi).unwrap();
                let visible = target_dpi == 96;
                assert_eq!(IsWindowVisible(hwnd) != 0, visible, "destination DPI {target_dpi} must determine fit");
                assert_eq!(state.tooltip.borrow().as_ref().unwrap().enabled, visible);
                if visible {
                    let mut rect: RECT = std::mem::zeroed();
                    assert_ne!(GetWindowRect(hwnd, &mut rect), 0);
                    assert_eq!(rect.bottom - rect.top, compact_height);
                }
            }
            assert_ne!(DestroyWindow(hwnd), 0);
            assert_eq!(IsWindow(tip), 0);
            discard_quit_message();
            eprintln!("synthetic narrow/wide geometry and 300%/100% destination DPI: real HWND/GDI and tooltip hide/recover, click dispatch and teardown: PASS");
        }).join().unwrap();
    }

    // 실제 Win32 API를 사용하는 명시 실행용 검사. 육안 배치 검증을 대신하지 않는다.
    #[test]
    #[ignore = "requires a Windows desktop; run with --ignored --test-threads=1"]
    fn strip_window_sets_dpi_before_creation_without_tauri() {
        std::thread::spawn(|| unsafe {
            assert!(!SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_UNAWARE).is_null());
            let hwnd = create_window(StripState::new(Arc::new(Mutex::new(None)), Box::new(|| {})))
                .expect("hidden strip window");
            let matches = AreDpiAwarenessContextsEqual(
                GetWindowDpiAwarenessContext(hwnd),
                DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
            );
            let destroyed = DestroyWindow(hwnd);
            assert_ne!(matches, 0, "the HWND must use per-monitor-v2 DPI");
            assert_ne!(destroyed, 0);
        }).join().unwrap();
    }

    #[test]
    #[ignore = "requires a Windows desktop; run with --ignored --test-threads=1"]
    fn dib_surface_handles_failed_creation_and_a_valid_retry() {
        let mut info: BITMAPINFO = unsafe { std::mem::zeroed() };
        info.bmiHeader.biSize = std::mem::size_of::<BITMAPINFOHEADER>() as u32;
        info.bmiHeader.biWidth = 0; // CreateDIBSection 실패를 실제로 발생시킨다.
        info.bmiHeader.biHeight = -2;
        info.bmiHeader.biPlanes = 1;
        info.bmiHeader.biBitCount = 32;
        info.bmiHeader.biCompression = BI_RGB;
        let error = DibSurface::new(&info).err().expect("zero-width DIB must fail");
        assert!(error.starts_with("CreateDIBSection failed:"), "{error}");

        info.bmiHeader.biWidth = 2;
        let surface = DibSurface::new(&info).expect("valid DIB after failure");
        unsafe {
            assert_eq!(GetCurrentObject(surface.dc, OBJ_BITMAP as u32), surface.bitmap as _);
            let pixels = std::slice::from_raw_parts_mut(surface.pixels as *mut u8, 2 * 2 * 4);
            pixels.fill(0x7f);
            assert_eq!(pixels, &[0x7f; 16]);
        }
    }

    #[test]
    #[ignore = "requires Windows GDI; run with --ignored --test-threads=1"]
    fn shell_font_cache_reuses_replaces_and_releases_handles() {
        let read_font = |handle: HFONT| -> Option<LOGFONTW> {
            let mut font: LOGFONTW = unsafe { std::mem::zeroed() };
            let bytes = unsafe {
                GetObjectW(handle as _, std::mem::size_of::<LOGFONTW>() as i32, &mut font as *mut _ as *mut _)
            };
            (bytes == std::mem::size_of::<LOGFONTW>() as i32).then_some(font)
        };
        let state = StripState::new(Arc::new(Mutex::new(None)), Box::new(|| {}));
        let first = state.font_for_dpi(96).expect("96-DPI shell font");
        assert_eq!(state.font_for_dpi(96).unwrap(), first, "same DPI reuses the font");
        assert!(state.font_for_dpi(0).is_err());
        assert_eq!(state.font.get(), first, "failed replacement retains the font");
        let scaled = state.font_for_dpi(144).expect("144-DPI shell font");
        unsafe {
            assert_ne!(GdiFlush(), 0, "complete pending GDI operations before inspecting handles");
            // GetObjectType은 이 환경에서 삭제된 핸들의 종류도 반환하므로 실제 조회로 확인한다.
            assert!(read_font(first).is_none(), "old font must be released");
            let font = read_font(scaled).expect("live font properties");
            let mut metrics: NONCLIENTMETRICSW = std::mem::zeroed();
            metrics.cbSize = std::mem::size_of::<NONCLIENTMETRICSW>() as u32;
            assert_ne!(SystemParametersInfoForDpi(
                SPI_GETNONCLIENTMETRICS, metrics.cbSize, &mut metrics as *mut _ as *mut _, 0, 144,
            ), 0);
            assert_eq!(font.lfHeight, scale_font_height(metrics.lfStatusFont.lfHeight), "use the slightly larger scaled shell height");
            assert_eq!(font.lfWeight, STRIP_FONT_WEIGHT, "use a semibold strip font");
            assert_eq!(font.lfFaceName, metrics.lfStatusFont.lfFaceName, "use the shell font family");
            assert_eq!(font.lfQuality, NONANTIALIASED_QUALITY);
        }
        state.font_dpi.set(0); // WM_SETTINGCHANGE invalidates a same-DPI font.
        let refreshed = state.font_for_dpi(144).expect("font after settings change");
        assert_ne!(unsafe { GdiFlush() }, 0);
        assert!(read_font(scaled).is_none());
        assert!(read_font(refreshed).is_some());
        drop(state);
        assert_ne!(unsafe { GdiFlush() }, 0);
        assert!(read_font(refreshed).is_none(), "state drop releases the last font");
    }

    #[test]
    #[ignore = "requires Windows GDI; run with --ignored --test-threads=1"]
    fn ci_rendering_preserves_values_colors_transparency_and_reduces_width() {
        const SINGLE_CODEX: &[(&str, Option<&str>)] = &[("Codex", None), ("Claude", Some("5h")), ("Claude", Some("7d"))];
        const DUAL_CODEX: &[(&str, Option<&str>)] = &[("Codex", Some("5h")), ("Codex", Some("7d")), ("Claude", Some("5h")), ("Claude", Some("7d"))];
        let state = StripState::new(Arc::new(Mutex::new(None)), Box::new(|| {}));
        for theme in [StripTheme::Light, StripTheme::Dark] {
            let colors = palette(theme);
            for (labels, values, value_colors) in [
                (SINGLE_CODEX, vec!["55%", "72%", "31%"], vec![colors.high, colors.high, colors.mid]),
                (SINGLE_CODEX, vec!["0%", "100%", "0%"], vec![colors.low, colors.high, colors.low]),
                (SINGLE_CODEX, vec!["—", "—", "31%"], vec![colors.label, colors.label, colors.mid]),
                (SINGLE_CODEX, vec!["8%", "72%", "—"], vec![colors.low, colors.high, colors.label]),
                (SINGLE_CODEX, vec!["8%", "—", "—"], vec![colors.low, colors.label, colors.label]),
                (DUAL_CODEX, vec!["72%", "55%", "31%", "8%"], vec![colors.high, colors.high, colors.mid, colors.low]),
                (DUAL_CODEX, vec!["0%", "100%", "100%", "0%"], vec![colors.low, colors.high, colors.high, colors.low]),
                (DUAL_CODEX, vec!["100%", "—", "0%", "—"], vec![colors.high, colors.label, colors.low, colors.label]),
                (DUAL_CODEX, vec!["—", "—", "72%", "31%"], vec![colors.label, colors.label, colors.high, colors.mid]),
                (DUAL_CODEX, vec!["8%", "20%", "—", "—"], vec![colors.low, colors.mid, colors.label, colors.label]),
            ] {
                let mut model = StripModel {
                    segments: labels
                        .iter().copied().enumerate().map(|(index, (label, window_label))| StripSegment {
                        label: label.into(), window_label, value: values[index].into(), value_color: value_colors[index], stale: false,
                    }).collect(),
                    tooltip: String::new(),
                };
                // 공급자 수가 늘어도 Codex 기간 계약은 provider/window 쌍으로 판단한다.
                let dual_codex = model.segments.iter().any(|s| s.label == "Codex" && s.window_label == Some("5h"));
                let ag_color = match theme { StripTheme::Light => [0x71, 0x51, 0xAC], StripTheme::Dark => [0xB5, 0x8A, 0xF0] };
                model.segments.push(StripSegment { label: "Antigravity".into(), window_label: None, value: "83%".into(), value_color: colors.label, stale: true });
                let mut previous_size = (0, 0);
                for dpi in [96, 120, 144] {
                    let font = state.font_for_dpi(dpi).unwrap();
                    let rendered = render_model(&model, theme, font, dpi).expect("offscreen text render");
                    assert_ne!(unsafe { GetCurrentObject(rendered.surface.dc, OBJ_FONT as u32) }, font as _, "restore the DC font before window API calls");
                    let layout = &rendered.layout;
                    let (width, height) = (layout.width as usize, layout.height as usize);
                    assert!(layout.width > previous_size.0 && layout.height > previous_size.1, "DPI must scale the text");
                    previous_size = (layout.width, layout.height);
                    let pixels = unsafe {
                        std::slice::from_raw_parts(rendered.surface.pixels as *const u8, width * height * 4)
                    };
                    let mut expected_runs = if dual_codex { vec![
                        (RunContent::Ci(ProviderCi::Codex), ProviderCi::Codex.color(theme)),
                        (RunContent::Text(" ".into()), colors.label),
                        (RunContent::Text("5h ".into()), colors.label),
                        (RunContent::Text(values[0].into()), value_colors[0]),
                        (RunContent::Text(" · ".into()), colors.separator),
                        (RunContent::Text("7d ".into()), colors.label),
                        (RunContent::Text(values[1].into()), value_colors[1]),
                        (RunContent::Text(" · ".into()), colors.separator),
                        (RunContent::Ci(ProviderCi::Claude), ProviderCi::Claude.color(theme)),
                        (RunContent::Text(" ".into()), colors.label),
                        (RunContent::Text("5h ".into()), colors.label),
                        (RunContent::Text(values[2].into()), value_colors[2]),
                        (RunContent::Text(" · ".into()), colors.separator),
                        (RunContent::Text("7d ".into()), colors.label),
                        (RunContent::Text(values[3].into()), value_colors[3]),
                    ] } else { vec![
                        (RunContent::Ci(ProviderCi::Codex), ProviderCi::Codex.color(theme)),
                        (RunContent::Text(" ".into()), colors.label),
                        (RunContent::Text(values[0].into()), value_colors[0]),
                        (RunContent::Text(" · ".into()), colors.separator),
                        (RunContent::Ci(ProviderCi::Claude), ProviderCi::Claude.color(theme)),
                        (RunContent::Text(" ".into()), colors.label),
                        (RunContent::Text("5h ".into()), colors.label),
                        (RunContent::Text(values[1].into()), value_colors[1]),
                        (RunContent::Text(" · ".into()), colors.separator),
                        (RunContent::Text("7d ".into()), colors.label),
                        (RunContent::Text(values[2].into()), value_colors[2]),
                    ] };
                    expected_runs.extend([
                        (RunContent::Text(" · ".into()), colors.separator),
                        (RunContent::Text("AG".into()), ag_color),
                        (RunContent::Text(" ".into()), colors.label),
                        (RunContent::Text("83%".into()), colors.label),
                    ]);
                    assert_eq!(layout.runs.len(), expected_runs.len());
                    let mut x = 0;
                    for (run, (content, rgb)) in layout.runs.iter().zip(expected_runs) {
                        assert_eq!(run.content, content);
                        let bgra = [rgb[2], rgb[1], rgb[0], 255];
                        let mut ink = 0;
                        let mut partial_alpha = 0;
                        for row in pixels.chunks_exact(width * 4) {
                            for pixel in row[x * 4..(x + run.width as usize) * 4].chunks_exact(4) {
                                if pixel[3] == 0 {
                                    assert_eq!(pixel, &[0, 0, 0, 0], "transparent pixels must be clear");
                                } else {
                                    match &content {
                                        RunContent::Text(_) => assert_eq!(pixel, &bgra, "text color changed in {content:?}"),
                                        RunContent::Ci(_) => {
                                            for (channel, color) in pixel[..3].iter().zip(rgb.into_iter().rev()) {
                                                assert_eq!(*channel, ((color as u16 * pixel[3] as u16 + 127) / 255) as u8, "CI must use premultiplied alpha");
                                            }
                                            partial_alpha += usize::from(pixel[3] < 255);
                                        }
                                    }
                                    ink += 1;
                                }
                            }
                        }
                        match &content {
                            RunContent::Text(text) => assert_eq!(ink > 0, !text.trim().is_empty(), "missing or stray text in {content:?} at {dpi} DPI"),
                            RunContent::Ci(_) => {
                                assert_eq!(run.width, (16 * dpi / 96) as i32);
                                assert!(ink > 0 && partial_alpha > 0, "CI must remain visible with smooth transparent edges");
                            }
                        }
                        x += run.width as usize;
                    }
                    assert_eq!(x, width, "all runs must fit in the measured width");
                    let padding = (4 * dpi / 96) as usize;
                    assert!(pixels[..padding * width * 4].iter().all(|byte| *byte == 0), "top padding must be transparent");
                    assert!(pixels[(height - padding) * width * 4..].iter().all(|byte| *byte == 0), "bottom padding must be transparent");
                    let legacy = if dual_codex {
                        format!("Codex 5h {} · 7d {} · Claude 5h {} · 7d {}", values[0], values[1], values[2], values[3])
                    } else {
                        format!("Codex {} · Claude 5h {} · 7d {}", values[0], values[1], values[2])
                    };
                    let measure = DibSurface::for_size(1, 1).unwrap();
                    let _font = measure.select_font(font).unwrap();
                    let legacy_width = measure_run(measure.dc, &format!("{legacy} · Antigravity 83%")).unwrap().0;
                    assert!(layout.width < legacy_width, "CI layout must be narrower than service names");
                    eprintln!("{theme:?} {dpi} DPI: {values:?} = {width}x{height}, names={legacy_width}px");
                    if values == ["55%", "72%", "31%"] || values == ["72%", "55%", "31%", "8%"] {
                        if let Some(root) = std::env::var_os("SPECTRA_STRIP_PREVIEW_DIR") {
                            let prefix = if dual_codex { "four-values-" } else { "" };
                            let path = std::path::PathBuf::from(root).join(format!("{prefix}{theme:?}-{dpi}-{width}x{height}.bgra"));
                            std::fs::write(path, pixels).expect("offscreen preview bytes");
                        }
                    }
                }
            }
        }
    }
}
