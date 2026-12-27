// SPDX-License-Identifier: AGPL-3.0-only
//! Native Win32 dark-mode desktop UI for geminilink.

use super::{
    format_bytes, max_mb_label, normalize_crlf, retention_label, ActivePrompt, Model, ACTIVITY_LOG,
    ACTIVITY_PROCESSES, ACTIVITY_RECOVERY, FOLDERS_PER_PAGE, GEMINI_URL, LOG_PER_PAGE,
    PROCESSES_PER_PAGE, RECOVERY_PER_PAGE, SKILLS_PER_PAGE, TAB_ACTIVITY, TAB_HOME, TAB_SETTINGS,
    TAB_SKILLS,
};
use policy::{UiCommand, UiEvent};
use std::{
    os::windows::process::CommandExt,
    path::PathBuf,
    process::Command,
    ptr::{null, null_mut},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, Sender, TryRecvError},
        Arc,
    },
};
use windows_sys::{
    core::w,
    Win32::{
        Foundation::*,
        Graphics::{Dwm::DwmSetWindowAttribute, Gdi::*},
        System::{DataExchange::*, LibraryLoader::GetModuleHandleW, Memory::*},
        UI::{
            Controls::{DRAWITEMSTRUCT, ODS_DISABLED, ODS_FOCUS, ODS_SELECTED},
            Input::KeyboardAndMouse::{EnableWindow, SetFocus},
            Shell::ShellExecuteW,
            WindowsAndMessaging::*,
        },
    },
};

// Win32 COLORREF is 0x00BBGGRR (symmetric grays match RGB).
const OUTER_BG: u32 = 0x0e0e0e;
const BG: u32 = 0x161616;
const CARD_BORDER: u32 = 0x3a3a3a;
const DIVIDER: u32 = 0x262626;
const PILL_SELECTED: u32 = 0x454545;
const PILL_BORDER: u32 = 0x646464;
const EDIT_BG: u32 = 0x1f1f1f;
const TRACK_OFF: u32 = 0x2a2a2a;
const TRACK_ON: u32 = 0x525252;
const GREEN_DOT: u32 = 0x69c25e; // #5ec269 in BGR
const DIM: u32 = 0xbfbfbf;
const MUTED: u32 = 0x8f8f8f;
const FG: u32 = 0xf3f3f3;

const W: i32 = 760;
const H: i32 = 540;
const ACTION: u32 = WM_APP + 1;
const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const DWMWA_USE_IMMERSIVE_DARK_MODE: u32 = 20;
const DWMWA_WINDOW_CORNER_PREFERENCE: u32 = 33;
const DWMWCP_ROUND: i32 = 2;

// Control IDs
const ID_TAB_HOME: i32 = 1;
const ID_TAB_SKILLS: i32 = 2;
const ID_TAB_ACTIVITY: i32 = 3;
const ID_TAB_SETTINGS: i32 = 4;

const ID_TOGGLE_SERVER: i32 = 5;
const ID_COPY_LINK: i32 = 6;
const ID_OPEN_GEMINI: i32 = 7;
const ID_MANAGE_FOLDERS: i32 = 8;

const ID_PROMPT_DENY: i32 = 9;
const ID_PROMPT_ALLOW: i32 = 10;

const ID_FOLDERS_CLEAR: i32 = 11;
const ID_FOLDERS_BACK: i32 = 12;
const ID_FOLDER_REVOKE_BASE: i32 = 13; // 13..=16
const ID_FOLDER_PREV: i32 = 17;
const ID_FOLDER_NEXT: i32 = 18;

const ID_SKILL_ADD: i32 = 19;
const ID_SKILL_REMOVE: i32 = 20;
const ID_SKILL_RESCAN: i32 = 21;
const ID_SKILL_ROW_BASE: i32 = 22; // 22..=25
const ID_SKILL_PREV: i32 = 26;
const ID_SKILL_NEXT: i32 = 27;

const ID_ACT_TAB_LOG: i32 = 28;
const ID_ACT_TAB_PROC: i32 = 29;
const ID_ACT_TAB_REC: i32 = 30;
const ID_ACT_REFRESH: i32 = 31;
const ID_PROC_STOP_BASE: i32 = 32; // 32..=35
const ID_REC_RESTORE_BASE: i32 = 36; // 36..=39
const ID_ACT_PREV: i32 = 40;
const ID_ACT_NEXT: i32 = 41;

const ID_SET_MODE: i32 = 42;
const ID_SET_RETENTION: i32 = 43;
const ID_SET_MAX_MB: i32 = 44;
const ID_SET_REVOKE_ALL: i32 = 45;

const ID_DETAIL_EDIT: i32 = 46;
const LAST_BUTTON_ID: i32 = 45;

struct ControlSpec {
    id: i32,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
}

const CONTROLS: [ControlSpec; 45] = [
    // Nav tabs
    ControlSpec {
        id: ID_TAB_HOME,
        x: 132,
        y: 26,
        w: 112,
        h: 36,
    },
    ControlSpec {
        id: ID_TAB_SKILLS,
        x: 260,
        y: 26,
        w: 112,
        h: 36,
    },
    ControlSpec {
        id: ID_TAB_ACTIVITY,
        x: 388,
        y: 26,
        w: 112,
        h: 36,
    },
    ControlSpec {
        id: ID_TAB_SETTINGS,
        x: 516,
        y: 26,
        w: 112,
        h: 36,
    },
    // Home main controls
    ControlSpec {
        id: ID_TOGGLE_SERVER,
        x: 644,
        y: 110,
        w: 68,
        h: 34,
    },
    ControlSpec {
        id: ID_COPY_LINK,
        x: 572,
        y: 180,
        w: 140,
        h: 36,
    },
    ControlSpec {
        id: ID_OPEN_GEMINI,
        x: 572,
        y: 252,
        w: 140,
        h: 36,
    },
    ControlSpec {
        id: ID_MANAGE_FOLDERS,
        x: 572,
        y: 394,
        w: 140,
        h: 36,
    },
    // Prompt controls
    ControlSpec {
        id: ID_PROMPT_DENY,
        x: 140,
        y: 422,
        w: 220,
        h: 42,
    },
    ControlSpec {
        id: ID_PROMPT_ALLOW,
        x: 400,
        y: 422,
        w: 220,
        h: 42,
    },
    // Manage folders controls
    ControlSpec {
        id: ID_FOLDERS_CLEAR,
        x: 448,
        y: 100,
        w: 124,
        h: 34,
    },
    ControlSpec {
        id: ID_FOLDERS_BACK,
        x: 586,
        y: 100,
        w: 126,
        h: 34,
    },
    ControlSpec {
        id: ID_FOLDER_REVOKE_BASE,
        x: 592,
        y: 168,
        w: 120,
        h: 34,
    },
    ControlSpec {
        id: ID_FOLDER_REVOKE_BASE + 1,
        x: 592,
        y: 230,
        w: 120,
        h: 34,
    },
    ControlSpec {
        id: ID_FOLDER_REVOKE_BASE + 2,
        x: 592,
        y: 292,
        w: 120,
        h: 34,
    },
    ControlSpec {
        id: ID_FOLDER_REVOKE_BASE + 3,
        x: 592,
        y: 354,
        w: 120,
        h: 34,
    },
    ControlSpec {
        id: ID_FOLDER_PREV,
        x: 48,
        y: 432,
        w: 96,
        h: 32,
    },
    ControlSpec {
        id: ID_FOLDER_NEXT,
        x: 266,
        y: 432,
        w: 96,
        h: 32,
    },
    // Skills controls
    ControlSpec {
        id: ID_SKILL_ADD,
        x: 374,
        y: 100,
        w: 108,
        h: 34,
    },
    ControlSpec {
        id: ID_SKILL_REMOVE,
        x: 492,
        y: 100,
        w: 106,
        h: 34,
    },
    ControlSpec {
        id: ID_SKILL_RESCAN,
        x: 608,
        y: 100,
        w: 104,
        h: 34,
    },
    ControlSpec {
        id: ID_SKILL_ROW_BASE,
        x: 48,
        y: 164,
        w: 664,
        h: 36,
    },
    ControlSpec {
        id: ID_SKILL_ROW_BASE + 1,
        x: 48,
        y: 208,
        w: 664,
        h: 36,
    },
    ControlSpec {
        id: ID_SKILL_ROW_BASE + 2,
        x: 48,
        y: 252,
        w: 664,
        h: 36,
    },
    ControlSpec {
        id: ID_SKILL_ROW_BASE + 3,
        x: 48,
        y: 296,
        w: 664,
        h: 36,
    },
    ControlSpec {
        id: ID_SKILL_PREV,
        x: 48,
        y: 344,
        w: 88,
        h: 30,
    },
    ControlSpec {
        id: ID_SKILL_NEXT,
        x: 244,
        y: 344,
        w: 88,
        h: 30,
    },
    // Activity controls
    ControlSpec {
        id: ID_ACT_TAB_LOG,
        x: 48,
        y: 96,
        w: 112,
        h: 34,
    },
    ControlSpec {
        id: ID_ACT_TAB_PROC,
        x: 172,
        y: 96,
        w: 120,
        h: 34,
    },
    ControlSpec {
        id: ID_ACT_TAB_REC,
        x: 304,
        y: 96,
        w: 120,
        h: 34,
    },
    ControlSpec {
        id: ID_ACT_REFRESH,
        x: 602,
        y: 96,
        w: 110,
        h: 34,
    },
    ControlSpec {
        id: ID_PROC_STOP_BASE,
        x: 604,
        y: 162,
        w: 108,
        h: 32,
    },
    ControlSpec {
        id: ID_PROC_STOP_BASE + 1,
        x: 604,
        y: 230,
        w: 108,
        h: 32,
    },
    ControlSpec {
        id: ID_PROC_STOP_BASE + 2,
        x: 604,
        y: 298,
        w: 108,
        h: 32,
    },
    ControlSpec {
        id: ID_PROC_STOP_BASE + 3,
        x: 604,
        y: 366,
        w: 108,
        h: 32,
    },
    ControlSpec {
        id: ID_REC_RESTORE_BASE,
        x: 604,
        y: 162,
        w: 108,
        h: 32,
    },
    ControlSpec {
        id: ID_REC_RESTORE_BASE + 1,
        x: 604,
        y: 230,
        w: 108,
        h: 32,
    },
    ControlSpec {
        id: ID_REC_RESTORE_BASE + 2,
        x: 604,
        y: 298,
        w: 108,
        h: 32,
    },
    ControlSpec {
        id: ID_REC_RESTORE_BASE + 3,
        x: 604,
        y: 366,
        w: 108,
        h: 32,
    },
    ControlSpec {
        id: ID_ACT_PREV,
        x: 48,
        y: 432,
        w: 96,
        h: 32,
    },
    ControlSpec {
        id: ID_ACT_NEXT,
        x: 266,
        y: 432,
        w: 96,
        h: 32,
    },
    // Settings controls
    ControlSpec {
        id: ID_SET_MODE,
        x: 444,
        y: 106,
        w: 268,
        h: 36,
    },
    ControlSpec {
        id: ID_SET_RETENTION,
        x: 444,
        y: 174,
        w: 268,
        h: 36,
    },
    ControlSpec {
        id: ID_SET_MAX_MB,
        x: 444,
        y: 242,
        w: 268,
        h: 36,
    },
    ControlSpec {
        id: ID_SET_REVOKE_ALL,
        x: 512,
        y: 332,
        w: 200,
        h: 36,
    },
];

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain([0]).collect()
}

// The clipboard takes ownership only after SetClipboardData succeeds.
unsafe fn copy_text(hwnd: HWND, text: &str) -> bool {
    let data = wide(text);
    let mem = GlobalAlloc(GMEM_MOVEABLE, data.len() * 2);
    if mem.is_null() {
        return false;
    }
    let dst = GlobalLock(mem).cast::<u16>();
    if !dst.is_null() {
        dst.copy_from_nonoverlapping(data.as_ptr(), data.len());
        GlobalUnlock(mem);
        if OpenClipboard(hwnd) != 0 {
            const UNICODE_TEXT: u32 = 13;
            let ok = EmptyClipboard() != 0 && !SetClipboardData(UNICODE_TEXT, mem).is_null();
            CloseClipboard();
            if ok {
                return true;
            }
        }
    }
    GlobalFree(mem);
    false
}

unsafe fn open_url(url: &str) {
    ShellExecuteW(
        null_mut(),
        w!("open"),
        wide(url).as_ptr(),
        null(),
        null(),
        SW_SHOWNORMAL,
    );
}

unsafe fn load_icon(instance: HINSTANCE, cx: i32, cy: i32) -> (HICON, bool) {
    let embedded = LoadImageW(
        instance,
        std::ptr::without_provenance::<u16>(1),
        IMAGE_ICON,
        cx,
        cy,
        LR_SHARED,
    );
    if !embedded.is_null() {
        return (embedded as HICON, false);
    }
    let Ok(exe) = std::env::current_exe() else {
        return (null_mut(), false);
    };
    let icon_path: PathBuf = exe.parent().map_or_else(
        || PathBuf::from("geminilink.ico"),
        |d| d.join("geminilink.ico"),
    );
    if !icon_path.is_file() {
        return (null_mut(), false);
    }
    let icon_wide = wide(&icon_path.to_string_lossy());
    let flags = if cx == 0 && cy == 0 {
        LR_LOADFROMFILE | LR_DEFAULTSIZE
    } else {
        LR_LOADFROMFILE
    };
    let loaded = LoadImageW(null_mut(), icon_wide.as_ptr(), IMAGE_ICON, cx, cy, flags);
    (loaded as HICON, !loaded.is_null())
}

fn spawn_folder_picker(tx: Sender<String>, busy: Arc<AtomicBool>) {
    if busy.swap(true, Ordering::SeqCst) {
        return;
    }
    std::thread::spawn(move || {
        let script = concat!(
            "Add-Type -AssemblyName System.Windows.Forms; ",
            "$f = New-Object System.Windows.Forms.Form; $f.TopMost = $true; ",
            "$d = New-Object System.Windows.Forms.FolderBrowserDialog; ",
            "$d.Description = 'Select a trusted skills folder'; ",
            "$d.ShowNewFolderButton = $false; ",
            "if ($d.ShowDialog($f) -eq [System.Windows.Forms.DialogResult]::OK) { ",
            "[Console]::Out.Write($d.SelectedPath) }"
        );
        if let Ok(output) = Command::new("powershell.exe")
            .args(["-NoProfile", "-Sta", "-Command", script])
            .creation_flags(CREATE_NO_WINDOW)
            .output()
        {
            if output.status.success() {
                let path = String::from_utf8_lossy(&output.stdout).trim().to_owned();
                if !path.is_empty() {
                    let _ = tx.send(path);
                }
            }
        }
        busy.store(false, Ordering::SeqCst);
    });
}

struct View {
    model: Model,
    body: HFONT,
    bold: HFONT,
    title: HFONT,
    small: HFONT,
    mono: HFONT,
    edit_brush: HBRUSH,
    last_detail: String,
    picker_tx: Sender<String>,
    picker_busy: Arc<AtomicBool>,
}

impl View {
    unsafe fn sync_detail_edit(&mut self, hwnd: HWND) {
        let edit = GetDlgItem(hwnd, ID_DETAIL_EDIT);
        let text = match self.model.active_prompt() {
            Some(ActivePrompt::Pair(pair_text)) => {
                normalize_crlf(&format!(
                    "{pair_text}\r\n\r\nOnly allow a pairing request you started in Gemini.\r\nKeep the pairing code private."
                ))
            }
            Some(ActivePrompt::Approval(req)) => normalize_crlf(&req.detail),
            None => String::new(),
        };
        if text != self.last_detail {
            self.last_detail = text;
            SetWindowTextW(edit, wide(&self.last_detail).as_ptr());
        }
    }

    unsafe fn control_visible(&self, id: i32) -> (bool, bool) {
        let m = &self.model;
        let prompt = m.active_prompt();
        let prompting = prompt.is_some();
        match id {
            ID_TAB_HOME..=ID_TAB_SETTINGS => (true, !prompting),
            ID_TOGGLE_SERVER => {
                let show = m.tab == TAB_HOME && !m.manage_folders && !prompting;
                let en = show && !m.stopping;
                (show, en)
            }
            ID_COPY_LINK => {
                let show = m.tab == TAB_HOME
                    && !m.manage_folders
                    && !prompting
                    && m.copy_target().is_some();
                (show, show)
            }
            ID_OPEN_GEMINI => {
                let show = m.tab == TAB_HOME && !m.manage_folders && !prompting;
                (show, show)
            }
            ID_MANAGE_FOLDERS => {
                let show = m.tab == TAB_HOME && !m.manage_folders && !prompting;
                (show, show)
            }
            ID_PROMPT_DENY | ID_PROMPT_ALLOW => (prompting, prompting),
            ID_FOLDERS_CLEAR => {
                let show = m.tab == TAB_HOME && m.manage_folders && !prompting;
                (show, show && !m.folders.is_empty())
            }
            ID_FOLDERS_BACK => {
                let show = m.tab == TAB_HOME && m.manage_folders && !prompting;
                (show, show)
            }
            id if (ID_FOLDER_REVOKE_BASE..ID_FOLDER_REVOKE_BASE + FOLDERS_PER_PAGE as i32)
                .contains(&id) =>
            {
                let row = (id - ID_FOLDER_REVOKE_BASE) as usize;
                let idx = m.folder_page * FOLDERS_PER_PAGE + row;
                let show =
                    m.tab == TAB_HOME && m.manage_folders && !prompting && idx < m.folders.len();
                (show, show)
            }
            ID_FOLDER_PREV => {
                let show =
                    m.tab == TAB_HOME && m.manage_folders && !prompting && m.folder_pages() > 1;
                (show, show && m.folder_page > 0)
            }
            ID_FOLDER_NEXT => {
                let show =
                    m.tab == TAB_HOME && m.manage_folders && !prompting && m.folder_pages() > 1;
                (show, show && m.folder_page + 1 < m.folder_pages())
            }
            ID_SKILL_ADD | ID_SKILL_RESCAN => {
                let show = m.tab == TAB_SKILLS && !prompting;
                (show, show)
            }
            ID_SKILL_REMOVE => {
                let show = m.tab == TAB_SKILLS && !prompting;
                (show, show && !m.skills.dirs.is_empty())
            }
            id if (ID_SKILL_ROW_BASE..ID_SKILL_ROW_BASE + SKILLS_PER_PAGE as i32).contains(&id) => {
                let row = (id - ID_SKILL_ROW_BASE) as usize;
                let idx = m.skill_page * SKILLS_PER_PAGE + row;
                let show = m.tab == TAB_SKILLS && !prompting && idx < m.skills.dirs.len();
                (show, show)
            }
            ID_SKILL_PREV => {
                let show = m.tab == TAB_SKILLS && !prompting && m.skill_pages() > 1;
                (show, show && m.skill_page > 0)
            }
            ID_SKILL_NEXT => {
                let show = m.tab == TAB_SKILLS && !prompting && m.skill_pages() > 1;
                (show, show && m.skill_page + 1 < m.skill_pages())
            }
            ID_ACT_TAB_LOG | ID_ACT_TAB_PROC | ID_ACT_TAB_REC | ID_ACT_REFRESH => {
                let show = m.tab == TAB_ACTIVITY && !prompting;
                (show, show)
            }
            id if (ID_PROC_STOP_BASE..ID_PROC_STOP_BASE + PROCESSES_PER_PAGE as i32)
                .contains(&id) =>
            {
                let row = (id - ID_PROC_STOP_BASE) as usize;
                let idx = m.activity_page * PROCESSES_PER_PAGE + row;
                let show = m.tab == TAB_ACTIVITY
                    && m.activity_tab == ACTIVITY_PROCESSES
                    && !prompting
                    && idx < m.processes.len();
                let running = m.processes.get(idx).is_some_and(|p| p.running);
                (show, show && running)
            }
            id if (ID_REC_RESTORE_BASE..ID_REC_RESTORE_BASE + RECOVERY_PER_PAGE as i32)
                .contains(&id) =>
            {
                let row = (id - ID_REC_RESTORE_BASE) as usize;
                let idx = m.activity_page * RECOVERY_PER_PAGE + row;
                let show = m.tab == TAB_ACTIVITY
                    && m.activity_tab == ACTIVITY_RECOVERY
                    && !prompting
                    && idx < m.recovery.len();
                (show, show)
            }
            ID_ACT_PREV => {
                let show = m.tab == TAB_ACTIVITY && !prompting && m.activity_pages() > 1;
                (show, show && m.activity_page > 0)
            }
            ID_ACT_NEXT => {
                let show = m.tab == TAB_ACTIVITY && !prompting && m.activity_pages() > 1;
                (show, show && m.activity_page + 1 < m.activity_pages())
            }
            ID_SET_MODE | ID_SET_RETENTION | ID_SET_MAX_MB => {
                let show = m.tab == TAB_SETTINGS && !prompting;
                (show, show)
            }
            ID_SET_REVOKE_ALL => {
                let show = m.tab == TAB_SETTINGS && !prompting;
                (show, show && !m.folders.is_empty())
            }
            _ => (false, false),
        }
    }

    unsafe fn show(&mut self, hwnd: HWND) {
        self.sync_detail_edit(hwnd);
        for id in 1..=LAST_BUTTON_ID {
            let (visible, enabled) = self.control_visible(id);
            let ctrl = GetDlgItem(hwnd, id);
            EnableWindow(ctrl, i32::from(enabled));
            ShowWindow(ctrl, if visible { SW_SHOWNA } else { SW_HIDE });
            InvalidateRect(ctrl, null(), 0);
        }
        let edit_visible = self.model.active_prompt().is_some();
        let edit = GetDlgItem(hwnd, ID_DETAIL_EDIT);
        ShowWindow(edit, if edit_visible { SW_SHOWNA } else { SW_HIDE });
        InvalidateRect(hwnd, null(), 0);
    }

    fn button_label(&self, id: i32) -> String {
        let m = &self.model;
        match id {
            ID_TAB_HOME => "Home".into(),
            ID_TAB_SKILLS => "Skills".into(),
            ID_TAB_ACTIVITY => "Activity".into(),
            ID_TAB_SETTINGS => "Settings".into(),
            ID_COPY_LINK => "Copy link".into(),
            ID_OPEN_GEMINI => "Open Gemini".into(),
            ID_MANAGE_FOLDERS => "Manage".into(),
            ID_PROMPT_DENY => "Deny".into(),
            ID_PROMPT_ALLOW => {
                if matches!(m.active_prompt(), Some(ActivePrompt::Pair(_))) {
                    "Allow pairing".into()
                } else {
                    "Allow once".into()
                }
            }
            ID_FOLDERS_CLEAR => "Clear all".into(),
            ID_FOLDERS_BACK => "Back".into(),
            id if (ID_FOLDER_REVOKE_BASE..ID_FOLDER_REVOKE_BASE + FOLDERS_PER_PAGE as i32)
                .contains(&id) =>
            {
                "Revoke".into()
            }
            ID_FOLDER_PREV | ID_SKILL_PREV | ID_ACT_PREV => "Prev".into(),
            ID_FOLDER_NEXT | ID_SKILL_NEXT | ID_ACT_NEXT => "Next".into(),
            ID_SKILL_ADD => "Add folder".into(),
            ID_SKILL_REMOVE => "Remove".into(),
            ID_SKILL_RESCAN => "Rescan".into(),
            ID_ACT_TAB_LOG => "Log".into(),
            ID_ACT_TAB_PROC => "Processes".into(),
            ID_ACT_TAB_REC => "Recovery".into(),
            ID_ACT_REFRESH => "Refresh".into(),
            id if (ID_PROC_STOP_BASE..ID_PROC_STOP_BASE + PROCESSES_PER_PAGE as i32)
                .contains(&id) =>
            {
                let idx = m.activity_page * PROCESSES_PER_PAGE + (id - ID_PROC_STOP_BASE) as usize;
                if m.processes.get(idx).is_some_and(|p| p.running) {
                    "Stop".into()
                } else {
                    "Exited".into()
                }
            }
            id if (ID_REC_RESTORE_BASE..ID_REC_RESTORE_BASE + RECOVERY_PER_PAGE as i32)
                .contains(&id) =>
            {
                "Restore".into()
            }
            ID_SET_MODE => {
                if m.settings.status_only_mode {
                    "Status-only test".into()
                } else {
                    "Full tools (local approval)".into()
                }
            }
            ID_SET_RETENTION => retention_label(m.settings.recovery_retention_days),
            ID_SET_MAX_MB => max_mb_label(m.settings.recovery_max_mb),
            ID_SET_REVOKE_ALL => "Revoke all grants".into(),
            _ => String::new(),
        }
    }

    unsafe fn draw_toggle(&self, d: &DRAWITEMSTRUCT) {
        let dc = d.hDC;
        let rect = d.rcItem;
        let bg = CreateSolidBrush(BG);
        FillRect(dc, &rect, bg);
        DeleteObject(bg);

        let on = self.model.active && !self.model.stopping;
        let focused = d.itemState & ODS_FOCUS != 0;
        let disabled = d.itemState & ODS_DISABLED != 0;

        let track_color = if on { TRACK_ON } else { TRACK_OFF };
        let border_color = if focused || on { FG } else { PILL_BORDER };
        let track_brush = CreateSolidBrush(track_color);
        let track_pen = CreatePen(PS_SOLID, 1, border_color);
        let old_b = SelectObject(dc, track_brush);
        let old_p = SelectObject(dc, track_pen);
        let h = rect.bottom - rect.top;
        RoundRect(dc, 1, 1, rect.right - 1, rect.bottom - 1, h, h);

        let pad = 5;
        let d_size = h - pad * 2;
        let thumb_x = if on { rect.right - pad - d_size } else { pad };
        let thumb_color = if disabled {
            MUTED
        } else if on {
            FG
        } else {
            DIM
        };
        let thumb_brush = CreateSolidBrush(thumb_color);
        let thumb_pen = CreatePen(PS_SOLID, 1, thumb_color);
        SelectObject(dc, thumb_brush);
        SelectObject(dc, thumb_pen);
        Ellipse(dc, thumb_x, pad, thumb_x + d_size, pad + d_size);

        SelectObject(dc, old_b);
        SelectObject(dc, old_p);
        DeleteObject(track_brush);
        DeleteObject(track_pen);
        DeleteObject(thumb_brush);
        DeleteObject(thumb_pen);
    }

    unsafe fn draw_skill_row(&self, d: &DRAWITEMSTRUCT, row: usize) {
        let dc = d.hDC;
        let rect = d.rcItem;
        let idx = self.model.skill_page * SKILLS_PER_PAGE + row;
        let Some(entry) = self.model.skills.dirs.get(idx) else {
            return;
        };
        let selected = idx == self.model.selected_skill_dir;
        let focused = d.itemState & ODS_FOCUS != 0;

        let bg = CreateSolidBrush(BG);
        FillRect(dc, &rect, bg);
        DeleteObject(bg);

        let fill_color = if selected { 0x262626 } else { 0x1a1a1a };
        let border_color = if focused {
            FG
        } else if selected {
            PILL_BORDER
        } else {
            DIVIDER
        };
        let brush = CreateSolidBrush(fill_color);
        let pen = CreatePen(PS_SOLID, 1, border_color);
        SelectObject(dc, brush);
        SelectObject(dc, pen);
        RoundRect(dc, 1, 1, rect.right - 1, rect.bottom - 1, 16, 16);

        SetBkMode(dc, TRANSPARENT as i32);
        SelectObject(dc, if selected { self.bold } else { self.body });
        SetTextColor(dc, if selected { FG } else { DIM });
        let mut path_rc = RECT {
            left: 14,
            top: rect.top,
            right: rect.right - 104,
            bottom: rect.bottom,
        };
        DrawTextW(
            dc,
            wide(&entry.path).as_ptr(),
            -1,
            &mut path_rc,
            DT_SINGLELINE | DT_VCENTER | DT_PATH_ELLIPSIS | DT_NOPREFIX,
        );

        SelectObject(dc, self.small);
        SetTextColor(dc, MUTED);
        let count_text = if entry.skill_count == 1 {
            "1 skill".to_owned()
        } else {
            format!("{} skills", entry.skill_count)
        };
        let mut count_rc = RECT {
            left: rect.right - 98,
            top: rect.top,
            right: rect.right - 14,
            bottom: rect.bottom,
        };
        DrawTextW(
            dc,
            wide(&count_text).as_ptr(),
            -1,
            &mut count_rc,
            DT_SINGLELINE | DT_VCENTER | DT_RIGHT | DT_NOPREFIX,
        );

        DeleteObject(brush);
        DeleteObject(pen);
    }

    unsafe fn button(&self, d: &DRAWITEMSTRUCT) {
        let id = d.CtlID as i32;
        if id == ID_TOGGLE_SERVER {
            self.draw_toggle(d);
            return;
        }
        if (ID_SKILL_ROW_BASE..ID_SKILL_ROW_BASE + SKILLS_PER_PAGE as i32).contains(&id) {
            self.draw_skill_row(d, (id - ID_SKILL_ROW_BASE) as usize);
            return;
        }
        let is_nav = (ID_TAB_HOME..=ID_TAB_SETTINGS).contains(&id);
        let is_act_tab = (ID_ACT_TAB_LOG..=ID_ACT_TAB_REC).contains(&id);
        let nav_selected = is_nav && (id - ID_TAB_HOME) as usize == self.model.tab;
        let act_selected = is_act_tab && (id - ID_ACT_TAB_LOG) as usize == self.model.activity_tab;
        let pressed = d.itemState & ODS_SELECTED != 0;
        let focused = d.itemState & ODS_FOCUS != 0;
        let disabled = d.itemState & ODS_DISABLED != 0;

        let fill = if nav_selected || act_selected || pressed {
            PILL_SELECTED
        } else {
            BG
        };
        let border = if focused {
            FG
        } else if is_nav && !nav_selected {
            BG
        } else if nav_selected || act_selected {
            PILL_SELECTED
        } else if disabled {
            DIVIDER
        } else {
            PILL_BORDER
        };

        let dc = d.hDC;
        let saved = SaveDC(dc);
        let rect = d.rcItem;
        let bg = CreateSolidBrush(BG);
        FillRect(dc, &rect, bg);
        DeleteObject(bg);

        let brush = CreateSolidBrush(fill);
        let pen = CreatePen(PS_SOLID, 1, border);
        SelectObject(dc, brush);
        SelectObject(dc, pen);
        let radius = (rect.bottom - rect.top).min(38);
        RoundRect(dc, 1, 1, rect.right - 1, rect.bottom - 1, radius, radius);

        SelectObject(
            dc,
            if nav_selected
                || act_selected
                || is_nav
                || id == ID_PROMPT_DENY
                || id == ID_PROMPT_ALLOW
            {
                self.bold
            } else {
                self.body
            },
        );
        SetBkMode(dc, TRANSPARENT as i32);
        let text_color = if disabled {
            MUTED
        } else if (is_nav && !nav_selected) || (is_act_tab && !act_selected) {
            DIM
        } else {
            FG
        };
        SetTextColor(dc, text_color);
        let label = self.button_label(id);
        let mut bounds = rect;
        DrawTextW(
            dc,
            wide(&label).as_ptr(),
            -1,
            &mut bounds,
            DT_SINGLELINE | DT_CENTER | DT_VCENTER | DT_NOPREFIX,
        );
        RestoreDC(dc, saved);
        DeleteObject(brush);
        DeleteObject(pen);
    }

    unsafe fn paint_content(&self, dc: HDC) {
        let m = &self.model;

        // Outer backdrop and single rounded charcoal surface.
        let outer = CreateSolidBrush(OUTER_BG);
        let full = RECT {
            left: 0,
            top: 0,
            right: W,
            bottom: H,
        };
        FillRect(dc, &full, outer);
        DeleteObject(outer);

        let card_brush = CreateSolidBrush(BG);
        let card_pen = CreatePen(PS_SOLID, 1, CARD_BORDER);
        SelectObject(dc, card_brush);
        SelectObject(dc, card_pen);
        RoundRect(dc, 8, 8, W - 8, H - 8, 28, 28);
        DeleteObject(card_brush);
        DeleteObject(card_pen);

        SetBkMode(dc, TRANSPARENT as i32);

        let divider = |y: i32| {
            let pen = CreatePen(PS_SOLID, 1, DIVIDER);
            let old_p = SelectObject(dc, pen);
            MoveToEx(dc, 40, y, null_mut());
            LineTo(dc, W - 40, y);
            SelectObject(dc, old_p);
            DeleteObject(pen);
        };
        let text =
            |x: i32, y: i32, right: i32, h: i32, color: u32, font: HFONT, flags: u32, s: &str| {
                SelectObject(dc, font);
                SetTextColor(dc, color);
                let mut rc = RECT {
                    left: x,
                    top: y,
                    right,
                    bottom: y + h,
                };
                DrawTextW(dc, wide(s).as_ptr(), -1, &mut rc, DT_NOPREFIX | flags);
            };
        let single = DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS;
        let path_line = DT_SINGLELINE | DT_VCENTER | DT_PATH_ELLIPSIS;
        let wrap = DT_WORDBREAK | DT_END_ELLIPSIS;

        // Header divider below top nav tabs.
        divider(76);

        if let Some(prompt) = m.active_prompt() {
            let (p_title, p_summary) = match prompt {
                ActivePrompt::Pair(_) => (
                    "Pair Gemini with this PC?",
                    "Compare the code below with Gemini before allowing pairing.",
                ),
                ActivePrompt::Approval(req) => (req.title.as_str(), req.summary.as_str()),
            };
            text(48, 96, 560, 32, FG, self.title, single, p_title);
            let count = m.pending_count();
            if count > 1 {
                text(
                    566,
                    96,
                    712,
                    32,
                    DIM,
                    self.small,
                    DT_SINGLELINE | DT_VCENTER | DT_RIGHT,
                    &format!("1 of {count} pending"),
                );
            }
            text(48, 132, 712, 40, DIM, self.body, wrap, p_summary);
            text(
                48,
                474,
                712,
                22,
                MUTED,
                self.small,
                single,
                "Deny is focused by default. Decisions are never remembered for edits or commands.",
            );
        } else {
            match m.tab {
                TAB_HOME if m.manage_folders => {
                    text(48, 98, 430, 30, FG, self.title, single, "Approved folders");
                    text(
                        48,
                        128,
                        430,
                        22,
                        MUTED,
                        self.small,
                        single,
                        "In-memory only. Cleared when the server stops.",
                    );
                    if m.folders.is_empty() {
                        text(
                            48,
                            210,
                            712,
                            40,
                            DIM,
                            self.body,
                            single,
                            "No folders approved yet.",
                        );
                    } else {
                        let start = m.folder_page * FOLDERS_PER_PAGE;
                        for (row, folder) in m
                            .folders
                            .iter()
                            .skip(start)
                            .take(FOLDERS_PER_PAGE)
                            .enumerate()
                        {
                            let y = 166 + row as i32 * 62;
                            text(48, y, 574, 36, FG, self.body, path_line, &folder.path);
                            if row < FOLDERS_PER_PAGE - 1 {
                                divider(y + 48);
                            }
                        }
                    }
                    if m.folder_pages() > 1 {
                        text(
                            154,
                            434,
                            258,
                            30,
                            DIM,
                            self.small,
                            DT_SINGLELINE | DT_VCENTER | DT_CENTER,
                            &format!("Page {} of {}", m.folder_page + 1, m.folder_pages()),
                        );
                    }
                }
                TAB_HOME => {
                    // Row 1: Server
                    text(48, 108, 188, 36, FG, self.bold, single, "Server");
                    text(196, 108, 624, 36, DIM, self.body, single, &m.status);
                    divider(162);

                    // Row 2: MCP link / Setup link
                    if !m.setup.is_empty() {
                        text(48, 180, 188, 36, FG, self.bold, single, "Setup link");
                        text(
                            196,
                            180,
                            558,
                            36,
                            FG,
                            self.body,
                            single,
                            "Tailscale Funnel review required",
                        );
                    } else {
                        text(48, 180, 188, 36, FG, self.bold, single, "MCP link");
                        let mcp_text = if m.url.is_empty() {
                            "Start server to generate link"
                        } else {
                            &m.url
                        };
                        text(
                            196,
                            180,
                            558,
                            36,
                            if m.url.is_empty() { MUTED } else { DIM },
                            self.body,
                            single,
                            mcp_text,
                        );
                    }
                    divider(234);

                    // Row 3: Gemini
                    text(48, 252, 188, 36, FG, self.bold, single, "Gemini");
                    let gx = if m.gemini_connected {
                        let dot_b = CreateSolidBrush(GREEN_DOT);
                        let dot_p = CreatePen(PS_SOLID, 1, GREEN_DOT);
                        SelectObject(dc, dot_b);
                        SelectObject(dc, dot_p);
                        Ellipse(dc, 196, 265, 206, 275);
                        DeleteObject(dot_b);
                        DeleteObject(dot_p);
                        214
                    } else {
                        196
                    };
                    text(
                        gx,
                        252,
                        558,
                        36,
                        if m.gemini_connected { FG } else { DIM },
                        self.body,
                        single,
                        m.gemini_label(),
                    );
                    divider(306);

                    // Row 4: Approvals
                    text(48, 324, 188, 36, FG, self.bold, single, "Approvals");
                    let pending = m.pending_count();
                    let approvals_text = if pending == 0 {
                        "No pending requests".to_owned()
                    } else {
                        format!("{pending} pending")
                    };
                    text(196, 324, 708, 36, DIM, self.body, single, &approvals_text);
                    divider(378);

                    // Row 5: Folder access
                    text(48, 394, 188, 36, FG, self.bold, single, "Folder access");
                    let folder_text = format!("{} approved", m.folders.len());
                    text(196, 394, 558, 36, DIM, self.body, single, &folder_text);

                    // Subtle context line below rows
                    let hint = if !m.setup.is_empty() {
                        "Copy the setup link, enable Funnel in your browser, then toggle Server on again."
                    } else if m.settings.status_only_mode {
                        "Status-only test mode is active. Switch to Full tools in Settings."
                    } else {
                        "Full tools mode is active. Every edit, command, and restore needs local approval."
                    };
                    text(48, 456, 712, 24, MUTED, self.small, single, hint);
                }
                TAB_SKILLS => {
                    text(
                        48,
                        98,
                        360,
                        28,
                        FG,
                        self.title,
                        single,
                        "Trusted skill folders",
                    );
                    let stats = format!(
                        "{} folders · {} skills discovered",
                        m.skills.dirs.len(),
                        m.skills.total_skills
                    );
                    text(48, 128, 360, 22, MUTED, self.small, single, &stats);

                    if m.skills.dirs.is_empty() {
                        text(
                            48,
                            210,
                            712,
                            46,
                            DIM,
                            self.body,
                            wrap,
                            "No trusted skill folders yet. Add a folder to let Gemini read SKILL.md files.",
                        );
                    }
                    if m.skill_pages() > 1 {
                        text(
                            146,
                            344,
                            234,
                            30,
                            DIM,
                            self.small,
                            DT_SINGLELINE | DT_VCENTER | DT_CENTER,
                            &format!("Page {} of {}", m.skill_page + 1, m.skill_pages()),
                        );
                    }
                    divider(384);
                    text(
                        48,
                        392,
                        712,
                        24,
                        FG,
                        self.bold,
                        single,
                        if m.skills.duplicates.is_empty() {
                            "Duplicate skills: none"
                        } else {
                            "Duplicate skills"
                        },
                    );
                    for (i, dup) in m.skills.duplicates.iter().take(3).enumerate() {
                        let line = format!(
                            "{} ({} sources): {}",
                            dup.name,
                            dup.sources.len(),
                            dup.sources.join(", ")
                        );
                        text(
                            48,
                            418 + i as i32 * 22,
                            712,
                            20,
                            DIM,
                            self.small,
                            single,
                            &line,
                        );
                    }
                }
                TAB_ACTIVITY => {
                    divider(142);
                    match m.activity_tab {
                        ACTIVITY_PROCESSES => {
                            if m.processes.is_empty() {
                                text(
                                    48,
                                    216,
                                    712,
                                    32,
                                    DIM,
                                    self.body,
                                    single,
                                    "No background processes recorded.",
                                );
                            } else {
                                let start = m.activity_page * PROCESSES_PER_PAGE;
                                for (row, p) in m
                                    .processes
                                    .iter()
                                    .skip(start)
                                    .take(PROCESSES_PER_PAGE)
                                    .enumerate()
                                {
                                    let y = 156 + row as i32 * 68;
                                    text(48, y, 590, 22, FG, self.bold, single, &p.command);
                                    let state = if p.running {
                                        "Running".to_owned()
                                    } else {
                                        format!(
                                            "Exited ({})",
                                            p.exit_code
                                                .map_or_else(|| "?".into(), |c| c.to_string())
                                        )
                                    };
                                    text(
                                        48,
                                        y + 23,
                                        590,
                                        20,
                                        DIM,
                                        self.small,
                                        path_line,
                                        &format!("PID {} · {} · {}", p.pid, state, p.cwd),
                                    );
                                    if row < PROCESSES_PER_PAGE - 1 {
                                        divider(y + 54);
                                    }
                                }
                            }
                        }
                        ACTIVITY_RECOVERY => {
                            if m.recovery.is_empty() {
                                text(
                                    48,
                                    216,
                                    712,
                                    32,
                                    DIM,
                                    self.body,
                                    single,
                                    "No recovery copies saved yet.",
                                );
                            } else {
                                let start = m.activity_page * RECOVERY_PER_PAGE;
                                for (row, r) in m
                                    .recovery
                                    .iter()
                                    .skip(start)
                                    .take(RECOVERY_PER_PAGE)
                                    .enumerate()
                                {
                                    let y = 156 + row as i32 * 68;
                                    text(
                                        48,
                                        y,
                                        590,
                                        22,
                                        FG,
                                        self.body,
                                        path_line,
                                        &r.original_path,
                                    );
                                    text(
                                        48,
                                        y + 23,
                                        590,
                                        20,
                                        MUTED,
                                        self.small,
                                        single,
                                        &format!("{} · {}", format_bytes(r.size_bytes), r.reason),
                                    );
                                    if row < RECOVERY_PER_PAGE - 1 {
                                        divider(y + 54);
                                    }
                                }
                            }
                        }
                        _ => {
                            if !m.activity.is_empty() {
                                let start = m.activity_page * LOG_PER_PAGE;
                                for (row, entry) in
                                    m.activity.iter().skip(start).take(LOG_PER_PAGE).enumerate()
                                {
                                    let y = 156 + row as i32 * 52;
                                    text(
                                        48,
                                        y,
                                        200,
                                        22,
                                        FG,
                                        self.small,
                                        single,
                                        &format!("{} · {}", entry.category, entry.status),
                                    );
                                    text(208, y, 712, 22, DIM, self.body, single, &entry.message);
                                    if row < LOG_PER_PAGE - 1 {
                                        divider(y + 38);
                                    }
                                }
                            } else if !m.recent.is_empty() {
                                let start = m.activity_page * LOG_PER_PAGE;
                                for (row, line) in
                                    m.recent.iter().skip(start).take(LOG_PER_PAGE).enumerate()
                                {
                                    let y = 156 + row as i32 * 52;
                                    text(48, y, 712, 24, DIM, self.body, single, line);
                                    if row < LOG_PER_PAGE - 1 {
                                        divider(y + 38);
                                    }
                                }
                            } else {
                                text(
                                    48,
                                    216,
                                    712,
                                    32,
                                    DIM,
                                    self.body,
                                    single,
                                    "No activity in this session.",
                                );
                            }
                        }
                    }
                    if m.activity_pages() > 1 {
                        text(
                            154,
                            434,
                            258,
                            30,
                            DIM,
                            self.small,
                            DT_SINGLELINE | DT_VCENTER | DT_CENTER,
                            &format!("Page {} of {}", m.activity_page + 1, m.activity_pages()),
                        );
                    }
                }
                _ => {
                    // Settings tab
                    text(48, 102, 420, 24, FG, self.bold, single, "Tool mode");
                    text(
                        48,
                        126,
                        420,
                        20,
                        MUTED,
                        self.small,
                        single,
                        "Switch between connection testing and full local tools.",
                    );
                    divider(158);

                    text(
                        48,
                        170,
                        420,
                        24,
                        FG,
                        self.bold,
                        single,
                        "Recovery retention",
                    );
                    text(
                        48,
                        194,
                        420,
                        20,
                        MUTED,
                        self.small,
                        single,
                        "How long saved recovery copies are kept.",
                    );
                    divider(226);

                    text(
                        48,
                        238,
                        420,
                        24,
                        FG,
                        self.bold,
                        single,
                        "Recovery storage limit",
                    );
                    text(
                        48,
                        262,
                        420,
                        20,
                        MUTED,
                        self.small,
                        single,
                        "Oldest copies go first when space runs out.",
                    );
                    divider(308);

                    text(48, 326, 420, 24, FG, self.bold, single, "Folder grants");
                    text(
                        48,
                        350,
                        480,
                        20,
                        MUTED,
                        self.small,
                        single,
                        &format!(
                            "{} approved in memory (cleared automatically on stop)",
                            m.folders.len()
                        ),
                    );
                    divider(398);

                    text(
                        48,
                        418,
                        712,
                        24,
                        DIM,
                        self.body,
                        single,
                        "Tailscale Funnel · HTTPS with OAuth",
                    );
                    text(
                        48,
                        446,
                        712,
                        22,
                        MUTED,
                        self.small,
                        single,
                        "AGPL-3.0 · github.com/ejafee/geminilink",
                    );
                }
            }
        }

        // Bottom notice strip
        if !m.notice.is_empty() {
            text(48, 496, 712, 24, FG, self.bold, single, &m.notice);
        }
    }

    unsafe fn paint(&self, hwnd: HWND) {
        let mut ps = PAINTSTRUCT::default();
        let hdc = BeginPaint(hwnd, &mut ps);
        let mem_dc = CreateCompatibleDC(hdc);
        if !mem_dc.is_null() {
            let bmp = CreateCompatibleBitmap(hdc, W, H);
            if !bmp.is_null() {
                let old_bmp = SelectObject(mem_dc, bmp);
                let old_font = SelectObject(mem_dc, self.body);
                self.paint_content(mem_dc);
                BitBlt(hdc, 0, 0, W, H, mem_dc, 0, 0, SRCCOPY);
                SelectObject(mem_dc, old_font);
                SelectObject(mem_dc, old_bmp);
                DeleteObject(bmp);
            }
            DeleteDC(mem_dc);
        } else {
            self.paint_content(hdc);
        }
        EndPaint(hwnd, &ps);
    }

    unsafe fn send_cmd(&mut self, tx: &Sender<UiCommand>, cmd: UiCommand) {
        if tx.send(cmd).is_err() {
            self.model
                .receive(UiEvent::Status("Offline. Restart geminilink.".into()));
        }
    }

    unsafe fn handle_action(&mut self, hwnd: HWND, id: i32, tx: &Sender<UiCommand>) {
        match id {
            ID_TAB_HOME..=ID_TAB_SETTINGS => {
                self.model.select_tab((id - ID_TAB_HOME) as usize);
            }
            ID_TOGGLE_SERVER => {
                if let Some(cmd) = self.model.toggle_server() {
                    self.send_cmd(tx, cmd);
                }
            }
            ID_COPY_LINK => {
                if let Some(link) = self.model.copy_target().map(str::to_owned) {
                    self.model.notice = if copy_text(hwnd, &link) {
                        "Link copied.".into()
                    } else {
                        "Clipboard busy. Try again.".into()
                    };
                }
            }
            ID_OPEN_GEMINI => {
                open_url(GEMINI_URL);
            }
            ID_MANAGE_FOLDERS => {
                self.model.set_manage_folders(true);
            }
            ID_PROMPT_DENY => {
                if let Some(cmd) = self.model.decide_prompt(false) {
                    self.send_cmd(tx, cmd);
                }
            }
            ID_PROMPT_ALLOW => {
                if let Some(cmd) = self.model.decide_prompt(true) {
                    self.send_cmd(tx, cmd);
                }
            }
            ID_FOLDERS_CLEAR => {
                let cmd = self.model.clear_folders();
                self.send_cmd(tx, cmd);
            }
            ID_FOLDERS_BACK => {
                self.model.set_manage_folders(false);
            }
            id if (ID_FOLDER_REVOKE_BASE..ID_FOLDER_REVOKE_BASE + FOLDERS_PER_PAGE as i32)
                .contains(&id) =>
            {
                if let Some(cmd) = self
                    .model
                    .revoke_folder_row((id - ID_FOLDER_REVOKE_BASE) as usize)
                {
                    self.send_cmd(tx, cmd);
                }
            }
            ID_FOLDER_PREV => self.model.page_folders(-1),
            ID_FOLDER_NEXT => self.model.page_folders(1),
            ID_SKILL_ADD => {
                spawn_folder_picker(self.picker_tx.clone(), Arc::clone(&self.picker_busy));
            }
            ID_SKILL_REMOVE => {
                if let Some(cmd) = self.model.remove_selected_skill_dir() {
                    self.send_cmd(tx, cmd);
                }
            }
            ID_SKILL_RESCAN => {
                self.send_cmd(tx, UiCommand::RescanSkills);
            }
            id if (ID_SKILL_ROW_BASE..ID_SKILL_ROW_BASE + SKILLS_PER_PAGE as i32).contains(&id) => {
                self.model
                    .select_skill_row((id - ID_SKILL_ROW_BASE) as usize);
            }
            ID_SKILL_PREV => self.model.page_skills(-1),
            ID_SKILL_NEXT => self.model.page_skills(1),
            ID_ACT_TAB_LOG => self.model.select_activity_tab(ACTIVITY_LOG),
            ID_ACT_TAB_PROC => self.model.select_activity_tab(ACTIVITY_PROCESSES),
            ID_ACT_TAB_REC => self.model.select_activity_tab(ACTIVITY_RECOVERY),
            ID_ACT_REFRESH => {
                self.send_cmd(tx, UiCommand::RefreshState);
            }
            id if (ID_PROC_STOP_BASE..ID_PROC_STOP_BASE + PROCESSES_PER_PAGE as i32)
                .contains(&id) =>
            {
                if let Some(cmd) = self
                    .model
                    .stop_process_row((id - ID_PROC_STOP_BASE) as usize)
                {
                    self.send_cmd(tx, cmd);
                }
            }
            id if (ID_REC_RESTORE_BASE..ID_REC_RESTORE_BASE + RECOVERY_PER_PAGE as i32)
                .contains(&id) =>
            {
                if let Some(cmd) = self
                    .model
                    .request_restore_row((id - ID_REC_RESTORE_BASE) as usize)
                {
                    self.send_cmd(tx, cmd);
                }
            }
            ID_ACT_PREV => self.model.page_activity(-1),
            ID_ACT_NEXT => self.model.page_activity(1),
            ID_SET_MODE => {
                let cmd = self.model.toggle_status_only_mode();
                self.send_cmd(tx, cmd);
            }
            ID_SET_RETENTION => {
                let cmd = self.model.cycle_retention_days();
                self.send_cmd(tx, cmd);
            }
            ID_SET_MAX_MB => {
                let cmd = self.model.cycle_max_mb();
                self.send_cmd(tx, cmd);
            }
            ID_SET_REVOKE_ALL => {
                let cmd = self.model.clear_folders();
                self.send_cmd(tx, cmd);
            }
            _ => {}
        }
    }
}

// Calls that mutate the model run in the message loop, outside the
// reentrant Win32 window procedure. Drawing only borrows the model.
unsafe extern "system" fn window_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    let view = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const View;
    match msg {
        WM_ERASEBKGND => 1,
        WM_PAINT if !view.is_null() => {
            (*view).paint(hwnd);
            0
        }
        WM_DRAWITEM if !view.is_null() && lp != 0 => {
            (*view).button(&*(lp as *const DRAWITEMSTRUCT));
            1
        }
        WM_CTLCOLORSTATIC if !view.is_null() => {
            let hdc = wp as HDC;
            SetTextColor(hdc, FG);
            SetBkColor(hdc, EDIT_BG);
            (*view).edit_brush as LRESULT
        }
        WM_COMMAND if wp >> 16 == BN_CLICKED as usize && lp != 0 => {
            PostMessageW(hwnd, ACTION, wp & 0xffff, 0);
            0
        }
        WM_DESTROY => {
            PostQuitMessage(0);
            0
        }
        _ => DefWindowProcW(hwnd, msg, wp, lp),
    }
}

unsafe fn make_font(height: i32, weight: u32, name: *const u16) -> HFONT {
    CreateFontW(height, 0, 0, 0, weight as i32, 0, 0, 0, 1, 0, 0, 5, 0, name)
}

unsafe fn show_window(
    tx: &Sender<UiCommand>,
    rx: &Receiver<UiEvent>,
) -> Result<(), std::io::Error> {
    let class = w!("geminilink.desktop");
    let instance = GetModuleHandleW(null());
    let (class_icon, class_icon_owned) = load_icon(instance, 0, 0);
    let wc = WNDCLASSW {
        lpfnWndProc: Some(window_proc),
        hInstance: instance,
        hIcon: class_icon,
        hCursor: LoadCursorW(null_mut(), IDC_ARROW),
        lpszClassName: class,
        ..Default::default()
    };
    if RegisterClassW(&wc) == 0 {
        if class_icon_owned {
            DestroyIcon(class_icon);
        }
        return Err(std::io::Error::last_os_error());
    }
    let style = WS_CAPTION | WS_SYSMENU | WS_MINIMIZEBOX | WS_CLIPCHILDREN;
    let mut bounds = RECT {
        left: 0,
        top: 0,
        right: W,
        bottom: H,
    };
    AdjustWindowRect(&mut bounds, style, 0);
    let hwnd = CreateWindowExW(
        0,
        class,
        w!("geminilink"),
        style,
        CW_USEDEFAULT,
        CW_USEDEFAULT,
        bounds.right - bounds.left,
        bounds.bottom - bounds.top,
        null_mut(),
        null_mut(),
        instance,
        null(),
    );
    if hwnd.is_null() {
        let err = std::io::Error::last_os_error();
        UnregisterClassW(class, instance);
        if class_icon_owned {
            DestroyIcon(class_icon);
        }
        return Err(err);
    }
    let dark = 1i32;
    DwmSetWindowAttribute(
        hwnd,
        DWMWA_USE_IMMERSIVE_DARK_MODE,
        (&dark as *const i32).cast(),
        4,
    );
    let round = DWMWCP_ROUND;
    DwmSetWindowAttribute(
        hwnd,
        DWMWA_WINDOW_CORNER_PREFERENCE,
        (&round as *const i32).cast(),
        4,
    );
    let (small_icon, small_icon_owned) = load_icon(instance, 16, 16);
    if !small_icon.is_null() {
        SendMessageW(hwnd, WM_SETICON, ICON_SMALL as usize, small_icon as isize);
    }
    let (big_icon, big_icon_owned) = load_icon(instance, 32, 32);
    if !big_icon.is_null() {
        SendMessageW(hwnd, WM_SETICON, ICON_BIG as usize, big_icon as isize);
    }

    for spec in &CONTROLS {
        let btn = CreateWindowExW(
            0,
            w!("BUTTON"),
            w!(""),
            WS_CHILD | WS_TABSTOP | BS_OWNERDRAW as u32,
            spec.x,
            spec.y,
            spec.w,
            spec.h,
            hwnd,
            spec.id as isize as HMENU,
            instance,
            null(),
        );
        if btn.is_null() {
            let err = std::io::Error::last_os_error();
            DestroyWindow(hwnd);
            return Err(err);
        }
    }

    let mono_font = make_font(-14, FW_NORMAL, w!("Consolas"));
    let edit = CreateWindowExW(
        0,
        w!("EDIT"),
        w!(""),
        WS_CHILD
            | WS_BORDER
            | WS_VSCROLL
            | WS_HSCROLL
            | WS_TABSTOP
            | ES_MULTILINE as u32
            | ES_READONLY as u32
            | ES_AUTOHSCROLL as u32
            | ES_AUTOVSCROLL as u32,
        48,
        180,
        664,
        226,
        hwnd,
        ID_DETAIL_EDIT as isize as HMENU,
        instance,
        null(),
    );
    if edit.is_null() {
        let err = std::io::Error::last_os_error();
        DeleteObject(mono_font);
        DestroyWindow(hwnd);
        return Err(err);
    }
    SendMessageW(edit, WM_SETFONT, mono_font as usize, 1);

    if SetTimer(hwnd, 1, 150, None) == 0 {
        let err = std::io::Error::last_os_error();
        DeleteObject(mono_font);
        DestroyWindow(hwnd);
        return Err(err);
    }

    let (picker_tx, picker_rx) = mpsc::channel::<String>();
    let view = Box::into_raw(Box::new(View {
        model: Model::default(),
        body: make_font(-16, FW_NORMAL, w!("Segoe UI")),
        bold: make_font(-16, FW_SEMIBOLD, w!("Segoe UI")),
        title: make_font(-19, FW_SEMIBOLD, w!("Segoe UI")),
        small: make_font(-13, FW_NORMAL, w!("Segoe UI")),
        mono: mono_font,
        edit_brush: CreateSolidBrush(EDIT_BG),
        last_detail: String::new(),
        picker_tx,
        picker_busy: Arc::new(AtomicBool::new(false)),
    }));
    SetWindowLongPtrW(hwnd, GWLP_USERDATA, view as isize);
    (*view).show(hwnd);
    ShowWindow(hwnd, SW_SHOW);
    SetFocus(GetDlgItem(hwnd, ID_TAB_HOME));
    let _ = tx.send(UiCommand::RefreshState);

    let mut msg = MSG::default();
    while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
        if msg.hwnd == hwnd && msg.message == WM_TIMER {
            let mut changed = false;
            let mut focus_deny = false;
            for _ in 0..64 {
                match rx.try_recv() {
                    Ok(ev) => {
                        focus_deny |= (*view).model.receive(ev);
                        changed = true;
                    }
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => {
                        (*view)
                            .model
                            .receive(UiEvent::Status("Offline. Restart geminilink.".into()));
                        changed = true;
                        KillTimer(hwnd, 1);
                        break;
                    }
                }
            }
            while let Ok(dir) = picker_rx.try_recv() {
                if let Some(cmd) = (*view).model.add_skill_dir(&dir) {
                    (*view).send_cmd(tx, cmd);
                    changed = true;
                }
            }
            if changed {
                (*view).show(hwnd);
                if focus_deny && (*view).model.active_prompt().is_some() {
                    SetFocus(GetDlgItem(hwnd, ID_PROMPT_DENY));
                    FlashWindow(hwnd, 1);
                }
            }
        } else if msg.hwnd == hwnd && msg.message == ACTION {
            let id = msg.wParam as i32;
            (*view).handle_action(hwnd, id, tx);
            (*view).show(hwnd);
        } else if IsDialogMessageW(hwnd, &msg) == 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }

    if IsWindow(hwnd) != 0 {
        DestroyWindow(hwnd);
    }
    UnregisterClassW(class, instance);
    if small_icon_owned {
        DestroyIcon(small_icon);
    }
    if big_icon_owned {
        DestroyIcon(big_icon);
    }
    if class_icon_owned {
        DestroyIcon(class_icon);
    }
    let view = Box::from_raw(view);
    DeleteObject(view.body);
    DeleteObject(view.bold);
    DeleteObject(view.title);
    DeleteObject(view.small);
    DeleteObject(view.mono);
    DeleteObject(view.edit_brush);
    Ok(())
}

/// Run the native message pump on the application's main thread.
pub fn run(tx: Sender<UiCommand>, rx: Receiver<UiEvent>) {
    // SAFETY: all windows, fonts, brushes, and View state remain on the UI thread.
    // The window is destroyed before the stored View pointer is released.
    unsafe {
        if let Err(e) = show_window(&tx, &rx) {
            MessageBoxW(
                null_mut(),
                wide(&format!("Could not open geminilink. {e}")).as_ptr(),
                w!("geminilink"),
                MB_OK | MB_ICONERROR,
            );
        }
    }
    let _ = tx.send(UiCommand::Exit);
}
