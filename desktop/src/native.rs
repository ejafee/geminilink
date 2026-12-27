use super::Model;
use std::{
    ptr::{null, null_mut},
    sync::mpsc::{Receiver, Sender, TryRecvError},
};
use windows_sys::{
    core::w,
    Win32::{
        Foundation::*,
        Graphics::{Dwm::DwmSetWindowAttribute, Gdi::*},
        System::{DataExchange::*, LibraryLoader::GetModuleHandleW, Memory::*},
        UI::{
            Controls::{DRAWITEMSTRUCT, ODS_FOCUS, ODS_SELECTED},
            Input::KeyboardAndMouse::{EnableWindow, SetFocus},
            WindowsAndMessaging::*,
        },
    },
};

const BG: u32 = 0x161616;
const DIM: u32 = 0xbfbfbf;
const FG: u32 = 0xf3f3f3;
const ACTION: u32 = WM_APP + 1;
const W: i32 = 720;
const H: i32 = 480;
const BUTTONS: [(&str, i32, i32, i32); 9] = [
    ("Home", 76, 20, 128),
    ("Skills", 222, 20, 128),
    ("Activity", 368, 20, 128),
    ("Settings", 514, 20, 128),
    ("Start server", 508, 90, 176),
    ("Stop server", 508, 90, 176),
    ("Copy link", 554, 183, 130),
    ("Deny", 134, 345, 210),
    ("Allow pairing", 376, 345, 210),
];
fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain([0]).collect()
}

// The clipboard takes ownership only after SetClipboardData succeeds.
unsafe fn copy_url(hwnd: HWND, text: &str) -> bool {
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

struct View {
    model: Model,
    body: HFONT,
    bold: HFONT,
}
impl View {
    unsafe fn show(&self, hwnd: HWND) {
        let m = &self.model;
        let pairing = !m.pair.is_empty();
        for id in 1..=9 {
            let visible = match id {
                1..=4 => true,
                5 => m.tab == 0 && !m.active && !pairing,
                6 => m.tab == 0 && m.active,
                7 => m.tab == 0 && (!m.url.is_empty() || !m.setup.is_empty()) && !pairing,
                _ => pairing,
            };
            let button = GetDlgItem(hwnd, id);
            EnableWindow(button, (visible && (!pairing || id > 4)) as i32);
            ShowWindow(button, if visible { SW_SHOWNA } else { SW_HIDE });
            InvalidateRect(button, null(), 0);
        }
        InvalidateRect(hwnd, null(), 0);
    }

    unsafe fn button(&self, d: &DRAWITEMSTRUCT) {
        let id = d.CtlID as usize;
        if !(1..=9).contains(&id) {
            return;
        }
        let selected = id == self.model.tab + 1 || d.itemState & ODS_SELECTED != 0;
        let color = if selected { 0x454545 } else { BG };
        let border = if d.itemState & ODS_FOCUS != 0 {
            FG
        } else if id <= 4 {
            color
        } else {
            0x646464
        };
        let dc = d.hDC;
        let saved = SaveDC(dc);
        let rect = d.rcItem;
        let bg = CreateSolidBrush(BG);
        FillRect(dc, &rect, bg);
        DeleteObject(bg);
        let brush = CreateSolidBrush(color);
        let pen = CreatePen(PS_SOLID, 2, border);
        SelectObject(dc, brush);
        SelectObject(dc, pen);
        RoundRect(dc, 1, 1, rect.right - 1, rect.bottom - 1, 42, 42);
        SelectObject(
            dc,
            if selected || id <= 4 {
                self.bold
            } else {
                self.body
            },
        );
        SetBkMode(dc, TRANSPARENT as i32);
        SetTextColor(dc, if id <= 4 && !selected { DIM } else { FG });
        let mut bounds = rect;
        DrawTextW(
            dc,
            wide(BUTTONS[id - 1].0).as_ptr(),
            -1,
            &mut bounds,
            DT_SINGLELINE | DT_CENTER | DT_VCENTER,
        );
        RestoreDC(dc, saved);
        DeleteObject(brush);
        DeleteObject(pen);
    }

    unsafe fn paint(&self, hwnd: HWND) {
        let mut ps = PAINTSTRUCT::default();
        let dc = BeginPaint(hwnd, &mut ps);
        let bg = CreateSolidBrush(BG);
        FillRect(dc, &ps.rcPaint, bg);
        DeleteObject(bg);
        SetBkMode(dc, TRANSPARENT as i32);
        let old = SelectObject(dc, self.body);
        let text = |x, y, right, height, color, strong, s: &str| {
            SelectObject(dc, if strong { self.bold } else { self.body });
            SetTextColor(dc, color);
            let mut rect = RECT {
                left: x,
                top: y,
                right,
                bottom: y + height,
            };
            DrawTextW(
                dc,
                wide(s).as_ptr(),
                -1,
                &mut rect,
                DT_NOPREFIX | DT_WORDBREAK | DT_END_ELLIPSIS,
            );
        };
        let row = |y, title: &str, detail: &str| {
            text(36, y, 196, 52, FG, false, title);
            text(202, y, 684, 74, DIM, false, detail);
        };
        let m = &self.model;
        match m.tab {
            0 => {
                text(36,101,180,40,FG,false,"MCP server");
                text(188,94,498,74,DIM,false,&m.status);
                if !m.pair.is_empty() {
                    text(36,174,684,40,FG,true,"Pair Gemini with this PC?");
                    text(36,213,684,75,FG,true,&m.pair);
                    text(36,278,684,60,DIM,false,"Only allow a request you started in Gemini. Keep the pairing code private.");
                } else if !m.setup.is_empty() {
                    text(36,195,184,36,FG,false,"Setup link");
                    text(188,190,542,74,FG,false,"Tailscale network permissions");
                    row(280,"Review access","Open this link in your browser. Check which devices can use Funnel before approving.");
                    row(368,"Try again","After enabling Funnel, select Start server. Only paste the MCP link into Gemini.");
                } else if m.url.is_empty() {
                    row(184,"Before you start","Tailscale Funnel makes this server public. Gemini must sign in to use the status tool.");
                    row(274,"Connection test","Check pairing first. Files, skills and terminal commands stay unavailable during this test.");
                    row(366,"Next step","Start the server, then copy the link into Gemini’s Create custom app window.");
                } else {
                    text(36,195,184,36,FG,false,"MCP link");
                    text(188,190,542,74,FG,false,&m.url);
                    row(280, "Gemini", "Open Connectors, choose Create custom app and paste this link. Approve pairing here.");
                    row(368, "Access", "Connection test only. Files, skills and terminal commands are unavailable.");
                }
                text(36,435,684,38,FG,true,&m.notice);
            }
            1 => row(106,"Skill folders","Skill access stays off during connection testing. No directories have been shared."),
            2 => {
                text(36,100,684,42,FG,true,"Recent activity");
                if m.recent.is_empty(){text(36,157,684,48,DIM,false,"No activity in this session.");}
                for (i,line) in m.recent.iter().enumerate(){text(36,148+i as i32*45,684,32,DIM,false,line);}
            }
            _=>{
                row(106,"Connection","Tailscale Funnel • HTTPS with OAuth");
                row(196,"Permissions","Status only. Pairing requires approval on this PC.");
                row(286,"Stop sharing","Select Stop server on Home or close this window.");
            }
        }
        SelectObject(dc, old);
        EndPaint(hwnd, &ps);
    }
}

// Calls that change the model run in the message loop, outside the
// reentrant Win32 window procedure. Drawing only borrows the model.
unsafe extern "system" fn window(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    let view = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const View;
    match msg {
        WM_PAINT if !view.is_null() => {
            (*view).paint(hwnd);
            0
        }
        WM_DRAWITEM if !view.is_null() && lp != 0 => {
            (*view).button(&*(lp as *const DRAWITEMSTRUCT));
            1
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

unsafe fn font(weight: u32) -> HFONT {
    CreateFontW(
        -19,
        0,
        0,
        0,
        weight as i32,
        0,
        0,
        0,
        1,
        0,
        0,
        5,
        0,
        w!("Segoe UI"),
    )
}

unsafe fn show_window(tx: &Sender<String>, rx: &Receiver<String>) -> Result<(), std::io::Error> {
    let class = w!("geminilink.connection");
    let instance = GetModuleHandleW(null());
    let wc = WNDCLASSW {
        lpfnWndProc: Some(window),
        hInstance: instance,
        hCursor: LoadCursorW(null_mut(), IDC_ARROW),
        lpszClassName: class,
        ..Default::default()
    };
    if RegisterClassW(&wc) == 0 {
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
        return Err(std::io::Error::last_os_error());
    }
    let dark = 1i32;
    DwmSetWindowAttribute(hwnd, 20, (&dark as *const i32).cast(), 4);
    for (i, (title, x, y, width)) in BUTTONS.iter().enumerate() {
        let btn = CreateWindowExW(
            0,
            w!("BUTTON"),
            wide(title).as_ptr(),
            WS_CHILD | WS_TABSTOP | BS_OWNERDRAW as u32,
            *x,
            *y,
            *width,
            46,
            hwnd,
            (i + 1) as HMENU,
            instance,
            null(),
        );
        if btn.is_null() {
            let err = std::io::Error::last_os_error();
            DestroyWindow(hwnd);
            return Err(err);
        }
    }
    if SetTimer(hwnd, 1, 150, None) == 0 {
        let err = std::io::Error::last_os_error();
        DestroyWindow(hwnd);
        return Err(err);
    }
    let view = Box::into_raw(Box::new(View {
        model: Model {
            status: "Stopped".into(),
            ..Model::default()
        },
        body: font(FW_NORMAL),
        bold: font(FW_SEMIBOLD),
    }));
    SetWindowLongPtrW(hwnd, GWLP_USERDATA, view as isize);
    (*view).show(hwnd);
    ShowWindow(hwnd, SW_SHOW);
    SetFocus(GetDlgItem(hwnd, 1));
    let mut msg = MSG::default();
    while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
        if msg.hwnd == hwnd && msg.message == WM_TIMER {
            let mut changed = false;
            let mut request = false;
            for _ in 0..32 {
                match rx.try_recv() {
                    Ok(data) => {
                        request |= data.starts_with("pair:") && data.len() > 5;
                        (*view).model.receive(&data);
                        changed = true;
                    }
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => {
                        (*view).model.receive("status:Offline. Restart geminilink.");
                        changed = true;
                        KillTimer(hwnd, 1);
                        break;
                    }
                }
            }
            if changed {
                (*view).show(hwnd);
                if request && !(&*view).model.pair.is_empty() {
                    SetFocus(GetDlgItem(hwnd, 8));
                    FlashWindow(hwnd, 1);
                }
            }
        } else if msg.hwnd == hwnd && msg.message == ACTION {
            let id = msg.wParam;
            let model = &(*view).model;
            let link = if model.setup.is_empty() {
                &model.url
            } else {
                &model.setup
            };
            if id == 7 && !link.is_empty() && model.pair.is_empty() {
                (*view).model.notice = if copy_url(hwnd, link) {
                    "Link copied."
                } else {
                    "Clipboard busy. Try again."
                }
                .into();
            } else if let Some(command) = (*view).model.action(id) {
                if tx.send(command.to_owned()).is_err() {
                    (*view).model.receive("status:Offline. Restart geminilink.");
                }
            }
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
    let view = Box::from_raw(view);
    DeleteObject(view.body);
    DeleteObject(view.bold);
    Ok(())
}

/// Run the native message pump on the application's main thread.
pub fn run(tx: Sender<String>, rx: Receiver<String>) {
    // SAFETY: all windows, fonts and View data stay on the UI thread.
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
    let _ = tx.send("exit".into());
}
