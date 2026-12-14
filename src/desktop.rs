use crate::{COMMAND, UPDATE, Window, draw::Scale, invalidate, shell::*, view::Tab, with_window};
use std::{
    io,
    ptr::{null, null_mut},
};
use windows_sys::{
    Win32::{
        Foundation::*,
        Graphics::Gdi::*,
        System::LibraryLoader::GetModuleHandleW,
        UI::{Controls::*, HiDpi::*, Input::KeyboardAndMouse::*, WindowsAndMessaging::*},
    },
    core::w,
};

pub fn post(hwnd: HWND, id: u32) {
    // SAFETY: posted commands contain numeric IDs only, never borrowed pointers.
    unsafe {
        PostMessageW(hwnd, COMMAND, id as usize, 0);
    }
}

unsafe extern "system" fn proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    // SAFETY: message-specific buffers are owned by user32 or the notifying child for this callback.
    unsafe {
        match msg {
            WM_CLOSE => {
                with_window(|w| {
                    w.prefs.capture(w.controls.list, &w.view, w.scale);
                    if let Err(e) = w.prefs.save() {
                        eprintln!("Could not save preferences: {e}");
                    }
                });
                DestroyWindow(hwnd);
            }
            WM_DESTROY => PostQuitMessage(0),
            WM_ERASEBKGND => return 1,
            WM_TIMER if wp == crate::EXPIRY_TIMER => {
                KillTimer(hwnd, wp);
                with_window(|w| {
                    if w.view.tab == Tab::Processes && !w.view.history.reviewing() && !w.minimized {
                        w.refresh(false)
                    }
                });
            }
            WM_GETMINMAXINFO => {
                let scale = Scale(GetDpiForWindow(hwnd).max(96) as i32);
                (*(lp as *mut MINMAXINFO)).ptMinTrackSize = POINT {
                    x: scale.px(930),
                    y: scale.px(620),
                };
            }
            WM_DPICHANGED => {
                let r = &*(lp as *const RECT);
                SetWindowPos(
                    hwnd,
                    null_mut(),
                    r.left,
                    r.top,
                    r.right - r.left,
                    r.bottom - r.top,
                    SWP_NOZORDER | SWP_NOACTIVATE,
                );
            }
            WM_SIZE => {
                with_window(|w| w.resize(wp == SIZE_MINIMIZED as usize));
                invalidate(hwnd);
            }
            WM_PAINT => {
                let mut ps = PAINTSTRUCT::default();
                let dc = BeginPaint(hwnd, &mut ps);
                if !dc.is_null() {
                    with_window(|w| w.draw(dc));
                }
                EndPaint(hwnd, &ps);
            }
            WM_PRINTCLIENT => {
                with_window(|w| w.draw(wp as HDC));
            }
            WM_COMMAND if (wp >> 16) as u32 == EN_CHANGE => {
                with_window(Window::input);
                invalidate(hwnd);
            }
            WM_COMMAND => post(hwnd, wp as u32 & 0xffff),
            COMMAND => crate::command(hwnd, wp as u32),
            WM_NOTIFY if lp != 0 => {
                let header = &*(lp as *const NMHDR);
                return with_window(|w| {
                    if header.hwndFrom == w.controls.tabs && header.code == TCN_SELCHANGE {
                        let i = SendMessageW(w.controls.tabs, TCM_GETCURSEL, 0, 0);
                        if let Some(tab) = Tab::ALL.get(i as usize) {
                            w.tab(*tab);
                        }
                    } else if header.hwndFrom == w.controls.list {
                        match header.code {
                            LVN_GETINFOTIPW => {
                                w.list.tip(&w.view, &mut *(lp as *mut NMLVGETINFOTIPW))
                            }
                            LVN_GETDISPINFOW => {
                                w.list.display(&w.view, &mut *(lp as *mut NMLVDISPINFOW))
                            }
                            NM_CUSTOMDRAW => {
                                return w.list.draw(&w.view, &mut *(lp as *mut NMLVCUSTOMDRAW));
                            }
                            LVN_COLUMNCLICK => {
                                let i = (*(lp as *const NMLISTVIEW)).iSubItem;
                                w.view.sort(i as usize);
                                w.list.arrow(&w.view);
                                w.refresh(true);
                            }
                            LVN_ITEMCHANGED => {
                                let change = &*(lp as *const NMLISTVIEW);
                                if change.uNewState & LVIS_SELECTED != 0 {
                                    w.select(change.iItem as usize);
                                }
                            }
                            NM_CLICK => {
                                let click = &*(lp as *const NMITEMACTIVATE);
                                if click.iItem >= 0
                                    && click.iSubItem == 0
                                    && w.view.report.rows.get(click.iItem as usize).is_some_and(
                                        |r| {
                                            r.branch
                                                && click.ptAction.x
                                                    < w.scale.px(47 + 16 * r.depth.min(32) as i32)
                                        },
                                    )
                                {
                                    post(hwnd, crate::DEFAULT_ACTION);
                                }
                            }
                            NM_DBLCLK | NM_RETURN => post(hwnd, crate::DEFAULT_ACTION),
                            _ => {}
                        }
                    }
                    0
                })
                .unwrap_or(0);
            }
            WM_CONTEXTMENU => {
                crate::context(hwnd, wp as HWND, lp as i16 as i32, (lp >> 16) as i16 as i32)
            }
            WM_MOUSEWHEEL => {
                with_window(|w| w.wheel((wp >> 16) as i16 as i32));
            }
            WM_LBUTTONDOWN | WM_MOUSEMOVE => {
                if msg == WM_LBUTTONDOWN {
                    SetFocus(hwnd);
                }
                with_window(|w| {
                    w.pointer(
                        lp as i16 as i32,
                        (lp >> 16) as i16 as i32,
                        msg == WM_LBUTTONDOWN,
                    )
                });
            }
            WM_CAPTURECHANGED | WM_LBUTTONUP => {
                with_window(|w| w.drag = false);
                if msg == WM_LBUTTONUP && GetCapture() == hwnd {
                    ReleaseCapture();
                }
            }
            UPDATE => {
                with_window(Window::receive);
            }
            _ => return DefWindowProcW(hwnd, msg, wp, lp),
        }
    }
    0
}

pub fn run() -> io::Result<()> {
    // SAFETY: the main thread creates and owns the top-level window, controls and message loop.
    unsafe {
        SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let instance = GetModuleHandleW(null());
        let class = WNDCLASSW {
            lpfnWndProc: Some(proc),
            hInstance: instance,
            hCursor: LoadCursorW(null_mut(), IDC_ARROW),
            lpszClassName: w!("TasklineWindow"),
            ..Default::default()
        };
        if RegisterClassW(&class) == 0 {
            return Err(io::Error::last_os_error());
        }
        let scale = Scale(GetDpiForSystem() as i32);
        let hwnd = CreateWindowExW(
            0,
            class.lpszClassName,
            w!("Taskline"),
            WS_OVERLAPPEDWINDOW | WS_CLIPCHILDREN,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            scale.px(1110),
            scale.px(790),
            null_mut(),
            null_mut(),
            instance,
            null(),
        );
        if hwnd.is_null() {
            return Err(io::Error::last_os_error());
        }
        Menu::install(hwnd)?;
        let controls = Controls::create(hwnd, instance)?;
        let list = controls.list;
        let edit = controls.edit;
        let window = Window::new(hwnd, scale, controls)?;
        crate::WINDOW.set(Some(window));
        ShowWindow(hwnd, SW_SHOW);
        SetFocus(list);
        let mut msg = MSG::default();
        let result = loop {
            match GetMessageW(&mut msg, null_mut(), 0, 0) {
                -1 => break Err(io::Error::last_os_error()),
                0 => break Ok(()),
                _ => {}
            }
            if msg.hwnd == list && matches!(msg.message, WM_MOUSEMOVE | WM_MOUSELEAVE) {
                let index = if msg.message == WM_MOUSEMOVE {
                    let mut track = TRACKMOUSEEVENT {
                        cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
                        dwFlags: TME_LEAVE,
                        hwndTrack: list,
                        ..Default::default()
                    };
                    TrackMouseEvent(&mut track);
                    let mut hit = LVHITTESTINFO {
                        pt: POINT {
                            x: msg.lParam as i16 as i32,
                            y: (msg.lParam >> 16) as i16 as i32,
                        },
                        ..Default::default()
                    };
                    usize::try_from(SendMessageW(
                        list,
                        LVM_SUBITEMHITTEST,
                        0,
                        (&raw mut hit) as isize,
                    ))
                    .ok()
                } else {
                    None
                };
                with_window(|w| {
                    if w.view.hover_row != index {
                        w.view.hover_row = index;
                        if w.view.tab == Tab::Processes {
                            invalidate(hwnd);
                        }
                    }
                });
            }
            if msg.message == WM_KEYDOWN {
                let ctrl = GetKeyState(VK_CONTROL as i32) < 0;
                let key = msg.wParam as u16;
                let command = match (ctrl, key) {
                    (true, VK_O) => OPEN,
                    (true, VK_S) => SAVE,
                    (true, VK_F) => SEARCH,
                    (true, VK_T) => TIMELINE,
                    (true, VK_1) => GROUP,
                    (true, VK_2) => TREE,
                    (true, VK_3) => FLAT,
                    (_, VK_F5) => REFRESH,
                    (_, VK_ESCAPE) => {
                        with_window(Window::escape);
                        continue;
                    }
                    (_, VK_RETURN) if msg.hwnd == edit => {
                        SetFocus(list);
                        continue;
                    }
                    (_, VK_TAB) => {
                        with_window(|w| w.cycle(GetKeyState(VK_SHIFT as i32) < 0));
                        continue;
                    }
                    _ if msg.hwnd == edit => 0,
                    (_, VK_UP | VK_DOWN)
                        if with_window(|w| w.view.tab == Tab::Performance) == Some(true) =>
                    {
                        with_window(|w| {
                            w.performance
                                .navigate(&w.view, if key == VK_UP { -1 } else { 1 })
                        });
                        invalidate(hwnd);
                        continue;
                    }
                    (_, VK_SPACE) => REVIEW,
                    (_, VK_ADD | VK_SUBTRACT) => {
                        with_window(|w| w.set_branch(Some(key == VK_ADD)));
                        continue;
                    }
                    (_, VK_LEFT) => PREV,
                    (_, VK_RIGHT) => NEXT,
                    (_, VK_END) => LIVE,
                    (_, VK_HOME) => crate::FIRST,
                    (_, VK_APPS) => {
                        PostMessageW(hwnd, WM_CONTEXTMENU, list as usize, -1);
                        continue;
                    }
                    (_, VK_DELETE) => ACTION,
                    _ => 0,
                };
                if command != 0 {
                    post(hwnd, command);
                    continue;
                }
            }
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        };
        if let Some(w) = crate::WINDOW.take() {
            w.shutdown();
        }
        result
    }
}
