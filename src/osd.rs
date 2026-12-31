//! Suppressing Lenovo's on-screen display for changes *we* make.
//!
//! `tposd.exe` shows a popup whenever the keyboard backlight level changes. That is useful
//! feedback when the user presses Fn+Space, and noise when this program dims the keyboard
//! on a timer.
//!
//! There is no supported way to turn it off: the `MLCS` ACPI method raises a notification
//! on both of its branches (the `0x00010000` argument bit picks between `MHKQ` and `MHKK`,
//! not whether to notify), and the only registry values under `Software\Lenovo\
//! OnScreenDisplay` are state rather than preferences.
//!
//! So instead we keep the popup off the screen, and only the one our own write caused:
//! anything already visible when we write belongs to the user (Fn+Space), so the popup
//! window is blanked and hidden only while we are driving a change. Fn+Space still shows
//! its OSD, because for that we never write.
//!
//! What the popup looks like when measured on an X1 Carbon 6th:
//!
//! * It is a small (75x70) `WS_POPUP` window, owned by a persistent 1x1 helper window that
//!   `tposd` shows at startup and never hides. Being owned rather than parented, it is a
//!   top-level window itself; the walk also descends into real child windows in case a
//!   different `tposd` build parents it.
//! * For one backlight change `tposd` shows it *twice*: once immediately, then again about a
//!   second later (the fade animation), for about 3 s in total.
//! * Reactively hiding it with `ShowWindow` is not enough. Even when the watcher is fast
//!   enough to hide it within 1-3 ms, a window that becomes visible can still be picked up
//!   by DWM in the next vsync before the hide lands, giving a one-frame (16 ms) flash every
//!   few changes. So the window is neutralised *before* the write: its window region is set
//!   to the empty rectangle while it is hidden (`SetWindowRgn`), which clips it to zero
//!   pixels. `tposd` then shows the popup as usual but nothing draws — verified by sampling
//!   screen pixels across the whole show: identical to the desktop behind. The region is
//!   restored to the full window when the watch ends.
//! * The watcher still hides any new window that appears (a fallback, and enough to catch a
//!   recreated popup within a frame), at 1 ms timer resolution and high thread priority.

use std::ptr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{CloseHandle, HWND, LPARAM};
use windows_sys::Win32::Graphics::Gdi::{CreateRectRgn, SetWindowRgn};
use windows_sys::Win32::Media::{timeBeginPeriod, timeEndPeriod};
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
};
use windows_sys::Win32::System::Threading::{
    GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_HIGHEST,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    EnumChildWindows, EnumWindows, GetWindowThreadProcessId, IsWindowVisible, ShowWindow, SW_HIDE,
};

/// How long after a write to keep watching for the popup.
///
/// The whole period is watched because the popup is shown more than once for a single
/// change. tposd keeps it up for about 3 s, so watch past that.
const WINDOW: Duration = Duration::from_millis(5000);

/// Gap between checks while watching. Tight enough that a show is caught within a frame.
const CHECK: Duration = Duration::from_millis(2);
/// How often to re-check which process is `tposd.exe`; it can be restarted.
const PID_TTL: Duration = Duration::from_secs(30);

/// Watchers currently relying on 1 ms timer resolution.
///
/// `timeBeginPeriod` is per-process and reference-counted here so overlapping watches
/// (a fast dim followed by a keypress restore) cannot restore the old tick early.
static TIMER_USERS: AtomicUsize = AtomicUsize::new(0);

fn acquire_timer() {
    if TIMER_USERS.fetch_add(1, Ordering::SeqCst) == 0 {
        // SAFETY: plain WinMM call, matched by release_timer.
        unsafe {
            timeBeginPeriod(1);
        }
    }
}

fn release_timer() {
    if TIMER_USERS.fetch_sub(1, Ordering::SeqCst) == 1 {
        // SAFETY: plain WinMM call, matches the acquire above.
        unsafe {
            timeEndPeriod(1);
        }
    }
}

/// Clip a window to zero pixels: it can be shown, painted and composited, and nothing lands
/// on screen. `bRedraw` is false because the window is hidden while this is applied.
fn blank_window(hwnd: HWND) {
    // SAFETY: CreateRectRgn returns an owned region; SetWindowRgn takes ownership on
    // success, so the region must not be deleted here.
    unsafe {
        let rgn = CreateRectRgn(0, 0, 0, 0);
        SetWindowRgn(hwnd, rgn, 0);
    }
}

/// Give the window its full area back (a null region means the whole window).
fn unblank_window(hwnd: HWND) {
    // SAFETY: null region is the documented way to reset the window region; the window
    // belongs to tposd in the same session.
    unsafe {
        SetWindowRgn(hwnd, ptr::null_mut(), 1);
    }
}

struct Collect {
    pid: u32,
    /// Every window of the process, visible or not.
    all: Vec<HWND>,
    /// The subset currently visible on screen.
    visible: Vec<HWND>,
}

unsafe extern "system" fn collect_child(hwnd: HWND, lparam: LPARAM) -> i32 {
    // SAFETY: lparam is the &mut Collect handed to EnumWindows below.
    let ctx = unsafe { &mut *(lparam as *mut Collect) };
    let mut pid = 0u32;
    // SAFETY: hwnd comes from the enumerator; pid is a valid out-param.
    unsafe {
        GetWindowThreadProcessId(hwnd, &mut pid);
        if pid == ctx.pid {
            ctx.all.push(hwnd);
            if IsWindowVisible(hwnd) != 0 {
                ctx.visible.push(hwnd);
            }
        }
    }
    1
}

unsafe extern "system" fn collect_top(hwnd: HWND, lparam: LPARAM) -> i32 {
    // SAFETY: lparam is the &mut Collect handed to EnumWindows below.
    let ctx = unsafe { &mut *(lparam as *mut Collect) };
    let mut pid = 0u32;
    // SAFETY: hwnd comes from the enumerator; pid is a valid out-param.
    unsafe {
        GetWindowThreadProcessId(hwnd, &mut pid);
        if pid == ctx.pid {
            ctx.all.push(hwnd);
            if IsWindowVisible(hwnd) != 0 {
                ctx.visible.push(hwnd);
            }
            // Real children of tposd's windows, in case a build parents the popup.
            EnumChildWindows(hwnd, Some(collect_child), lparam);
        }
    }
    1
}

fn windows_of(pid: u32) -> Collect {
    let mut ctx = Collect {
        pid,
        all: Vec::new(),
        visible: Vec::new(),
    };
    // SAFETY: the callbacks only touch `ctx`, which outlives the call.
    unsafe {
        EnumWindows(Some(collect_top), &mut ctx as *mut Collect as LPARAM);
    }
    ctx
}

fn find_tposd() -> Option<u32> {
    // SAFETY: standard ToolHelp walk; the snapshot is closed on every path.
    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snap.is_null() {
            return None;
        }
        let mut entry: PROCESSENTRY32W = std::mem::zeroed();
        entry.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
        let mut found = None;
        if Process32FirstW(snap, &mut entry) != 0 {
            loop {
                let end = entry
                    .szExeFile
                    .iter()
                    .position(|&c| c == 0)
                    .unwrap_or(entry.szExeFile.len());
                let name = String::from_utf16_lossy(&entry.szExeFile[..end]);
                if name.eq_ignore_ascii_case("tposd.exe") {
                    found = Some(entry.th32ProcessID);
                    break;
                }
                if Process32NextW(snap, &mut entry) == 0 {
                    break;
                }
            }
        }
        CloseHandle(snap);
        found
    }
}

/// Keeps `tposd`'s popup off screen for backlight writes we are about to make.
#[derive(Default)]
pub struct OsdSuppressor {
    pid: Option<u32>,
    pid_checked: Option<Instant>,
}

impl OsdSuppressor {
    pub fn new() -> Self {
        Self::default()
    }

    /// Call immediately *before* writing a level.
    ///
    /// The popup window (hidden at this point) is blanked here, synchronously, so it is
    /// already zero pixels when `tposd` reacts to the write. Watching and restoring happen
    /// on a short-lived thread rather than the UI thread, which would otherwise stall for
    /// the watch duration on every level change.
    pub fn arm(&mut self, now: Instant) {
        let stale = self
            .pid_checked
            .is_none_or(|t| now.duration_since(t) >= PID_TTL);
        if stale || self.pid.is_none() {
            self.pid = find_tposd();
            self.pid_checked = Some(now);
        }
        let Some(pid) = self.pid else { return };

        // Anything already on screen belongs to the user (Fn+Space) and is left alone.
        // HWND is a raw pointer and so not `Send`; the watcher only ever passes these back
        // to Win32, so carry them as integers across the thread boundary.
        let w = windows_of(pid);
        let before: Vec<usize> = w.visible.iter().map(|&h| h as usize).collect();

        // Blank every hidden tposd window: among them is the popup, which tposd is about to
        // show. It is a no-op on the persistent helpers and costs a few GDI calls per write.
        let mut blanked: Vec<usize> = Vec::new();
        for &hwnd in &w.all {
            if !before.contains(&(hwnd as usize)) {
                blank_window(hwnd);
                blanked.push(hwnd as usize);
            }
        }

        std::thread::spawn(move || {
            acquire_timer();
            // SAFETY: handle to this very thread; the priority is reverted with the thread.
            unsafe {
                SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST);
            }
            let deadline = Instant::now() + WINDOW;
            while Instant::now() < deadline {
                let w = windows_of(pid);
                // New windows created while we watch get blanked too.
                for &hwnd in &w.all {
                    let h = hwnd as usize;
                    if !before.contains(&h) && !blanked.contains(&h) {
                        blank_window(hwnd);
                        blanked.push(h);
                    }
                }
                // Fallback: hide anything new that is on screen anyway.
                for &hwnd in &w.visible {
                    if !before.contains(&(hwnd as usize)) {
                        // SAFETY: hiding a window in the same user session.
                        unsafe { ShowWindow(hwnd, SW_HIDE) };
                    }
                }
                std::thread::sleep(CHECK);
            }
            // Give the windows their area back; the popup is hidden again by then.
            for h in blanked {
                unblank_window(h as HWND);
            }
            release_timer();
        });
    }
}
