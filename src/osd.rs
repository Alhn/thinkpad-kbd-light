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
//! So instead we hide the popup, and only the one our own write caused: take a snapshot of
//! `tposd`'s visible windows immediately before writing, then hide anything that appears
//! afterwards. Fn+Space still shows its OSD, because for that we never write.
//!
//! What the popup looks like when measured on an X1 Carbon 6th:
//!
//! * It is a small (75x70) `WS_POPUP` window, owned by a persistent 1x1 helper window that
//!   `tposd` shows at startup and never hides. Being owned rather than parented, it is a
//!   top-level window itself; the walk also descends into real child windows in case a
//!   different `tposd` build parents it.
//! * For one backlight change `tposd` shows it *twice*: once immediately, then again about a
//!   second later (the fade animation). A watcher that stops after the first hide lets the
//!   second show through, so watch for the whole ~3 s the popup lives.
//! * The gap between show and hide is what matters. With the default 15.6 ms Windows timer
//!   granularity, `sleep(2ms)` really slept 15-47 ms and the re-show was visible as a
//!   flash. The watcher therefore asks for 1 ms timer resolution while armed and runs at
//!   high thread priority; it then hides within ~2 ms, inside one frame.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{CloseHandle, HWND, LPARAM};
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
/// The whole period is watched, not just until the first hide: the popup is shown more than
/// once for a single change, and stopping early let the re-show through as a visible flash.
/// tposd keeps the popup up for about 3 s, so watch past that.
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

struct Collect {
    pid: u32,
    out: Vec<HWND>,
}

unsafe extern "system" fn collect_child(hwnd: HWND, lparam: LPARAM) -> i32 {
    // SAFETY: lparam is the &mut Collect handed to EnumWindows below.
    let ctx = unsafe { &mut *(lparam as *mut Collect) };
    let mut pid = 0u32;
    // SAFETY: hwnd comes from the enumerator; pid is a valid out-param.
    unsafe {
        GetWindowThreadProcessId(hwnd, &mut pid);
        if pid == ctx.pid && IsWindowVisible(hwnd) != 0 {
            ctx.out.push(hwnd);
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
            if IsWindowVisible(hwnd) != 0 {
                ctx.out.push(hwnd);
            }
            // Real children of tposd's windows, in case a build parents the popup.
            EnumChildWindows(hwnd, Some(collect_child), lparam);
        }
    }
    1
}

fn visible_windows_of(pid: u32) -> Vec<HWND> {
    let mut ctx = Collect {
        pid,
        out: Vec::new(),
    };
    // SAFETY: the callbacks only touch `ctx`, which outlives the call.
    unsafe {
        EnumWindows(Some(collect_top), &mut ctx as *mut Collect as LPARAM);
    }
    ctx.out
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

/// Hides the OSD popup caused by our own backlight writes.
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
    /// Spawns a short-lived watcher rather than doing the work inline: the popup has to be
    /// caught within a frame to avoid a visible flash, and polling that tightly on the UI
    /// thread would stall the tray for several seconds on every level change.
    pub fn arm(&mut self, now: Instant) {
        let stale = self
            .pid_checked
            .is_none_or(|t| now.duration_since(t) >= PID_TTL);
        if stale || self.pid.is_none() {
            self.pid = find_tposd();
            self.pid_checked = Some(now);
        }
        let Some(pid) = self.pid else { return };

        // Anything already on screen is not ours to hide. HWND is a raw pointer and so
        // not `Send`; the watcher only ever passes these back to Win32, so carry them as
        // integers across the thread boundary.
        let before: Vec<usize> = visible_windows_of(pid)
            .into_iter()
            .map(|h| h as usize)
            .collect();

        std::thread::spawn(move || {
            acquire_timer();
            // SAFETY: handle to this very thread; the priority is reverted with the thread.
            unsafe {
                SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST);
            }
            let deadline = Instant::now() + WINDOW;
            while Instant::now() < deadline {
                for hwnd in visible_windows_of(pid) {
                    if !before.contains(&(hwnd as usize)) {
                        // SAFETY: hiding a window in the same user session.
                        unsafe { ShowWindow(hwnd, SW_HIDE) };
                    }
                }
                std::thread::sleep(CHECK);
            }
            release_timer();
        });
    }
}
