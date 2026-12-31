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
//! Two things about how `tposd` draws the popup matter here (measured on an X1 Carbon 6th):
//!
//! * It is a **child** window of a persistent 1x1 top-level host that `tposd` shows at
//!   startup and never hides. Top-level enumeration alone sees only that host — always
//!   visible, so always in the snapshot — so the popup itself was never found. The walk has
//!   to descend into child windows.
//! * Reactively hiding the child is not enough on its own: `tposd` shows the popup a second
//!   time about a second later, and when the 2 ms poll slips (Windows' default 15.6 ms timer
//!   granularity) the popup stays on screen for a couple of frames. Hiding the **host**
//!   while armed closes that gap completely: a child with WS_VISIBLE is not drawn while an
//!   ancestor is hidden, and `tposd` never touches the host's own visibility when it shows
//!   the popup. The host is restored when the watch ends.

use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{CloseHandle, HWND, LPARAM};
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    EnumChildWindows, EnumWindows, GetWindowThreadProcessId, IsWindowVisible, ShowWindow, SW_HIDE,
    SW_SHOWNOACTIVATE,
};

/// How long after a write to keep watching for the popup.
///
/// The whole period is watched, not just until the first hide: the popup can be shown
/// more than once for a single change (it animates), and stopping early let the re-show
/// through as a visible flash. tposd keeps the popup up for about 3 s, so watch past that.
const WINDOW: Duration = Duration::from_millis(5000);

/// Gap between checks while watching.
const CHECK: Duration = Duration::from_millis(2);
/// How often to re-check which process is `tposd.exe`; it can be restarted.
const PID_TTL: Duration = Duration::from_secs(30);

struct Walk {
    pid: u32,
    /// Every top-level window of the process, visible or not.
    tops: Vec<HWND>,
    /// Every visible window of the process, top-level and child alike.
    visible: Vec<HWND>,
}

unsafe extern "system" fn walk_child(hwnd: HWND, lparam: LPARAM) -> i32 {
    // SAFETY: lparam is the &mut Walk handed to EnumWindows below.
    let ctx = unsafe { &mut *(lparam as *mut Walk) };
    let mut pid = 0u32;
    // SAFETY: hwnd comes from the enumerator; pid is a valid out-param.
    unsafe {
        GetWindowThreadProcessId(hwnd, &mut pid);
        if pid == ctx.pid && IsWindowVisible(hwnd) != 0 {
            ctx.visible.push(hwnd);
        }
    }
    1
}

unsafe extern "system" fn walk_top(hwnd: HWND, lparam: LPARAM) -> i32 {
    // SAFETY: lparam is the &mut Walk handed to EnumWindows below.
    let ctx = unsafe { &mut *(lparam as *mut Walk) };
    let mut pid = 0u32;
    // SAFETY: hwnd comes from the enumerator; pid is a valid out-param.
    unsafe {
        GetWindowThreadProcessId(hwnd, &mut pid);
        if pid == ctx.pid {
            ctx.tops.push(hwnd);
            if IsWindowVisible(hwnd) != 0 {
                ctx.visible.push(hwnd);
            }
            // EnumChildWindows walks every descendant of hwnd, whoever owns it.
            EnumChildWindows(hwnd, Some(walk_child), lparam);
        }
    }
    1
}

fn walk(pid: u32) -> Walk {
    let mut ctx = Walk {
        pid,
        tops: Vec::new(),
        visible: Vec::new(),
    };
    // SAFETY: the callbacks only touch `ctx`, which outlives the call.
    unsafe {
        EnumWindows(Some(walk_top), &mut ctx as *mut Walk as LPARAM);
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
        let before: Vec<usize> = walk(pid).visible.into_iter().map(|h| h as usize).collect();

        std::thread::spawn(move || {
            // Hosts we hid and must put back when the watch ends.
            let mut hidden_hosts: Vec<usize> = Vec::new();
            let deadline = Instant::now() + WINDOW;
            while Instant::now() < deadline {
                let w = walk(pid);
                // Hide any host that was on screen when we armed, so the popup child
                // cannot paint even for a frame while it is being shown.
                for hwnd in &w.tops {
                    let h = *hwnd as usize;
                    if before.contains(&h) && !hidden_hosts.contains(&h) {
                        // SAFETY: hiding a top-level window in the same user session.
                        unsafe { ShowWindow(*hwnd, SW_HIDE) };
                        hidden_hosts.push(h);
                    }
                }
                // Anything new that slipped out anyway (a fresh top-level, or a child
                // whose host was re-shown) is hidden too.
                for hwnd in &w.visible {
                    if !before.contains(&(*hwnd as usize)) {
                        // SAFETY: hiding a window in the same user session.
                        unsafe { ShowWindow(*hwnd, SW_HIDE) };
                    }
                }
                std::thread::sleep(CHECK);
            }
            // Put the hosts back exactly as they were; they are 1x1 transparent helpers.
            for h in hidden_hosts {
                // SAFETY: still a window in this session (we only ever hid it).
                unsafe { ShowWindow(h as HWND, SW_SHOWNOACTIVATE) };
            }
        });
    }
}
