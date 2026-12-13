use crate::config::{CaptureRegion, MonitorInfo};
use std::cell::RefCell;
use std::thread;
use windows::core::{HSTRING, PCWSTR};
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, CreateCompatibleBitmap, CreateCompatibleDC, CreateFontW, CreatePen,
    CreateSolidBrush, DeleteDC, DeleteObject, DrawTextW, EndPaint, FillRect, FrameRect, InvalidateRect,
    SelectObject, SetBkMode, SetTextColor, BitBlt, CLIP_DEFAULT_PRECIS, DEFAULT_CHARSET,
    DEFAULT_PITCH, DEFAULT_QUALITY, DT_CENTER, DT_SINGLELINE, DT_VCENTER, FW_BOLD, HFONT,
    OUT_DEFAULT_PRECIS, PAINTSTRUCT, PS_SOLID, SRCCOPY, TRANSPARENT,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Input::KeyboardAndMouse::{ReleaseCapture, SetCapture, VK_ESCAPE};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW, LoadCursorW,
    PostQuitMessage, RegisterClassExW, SetCursor, SetForegroundWindow, SetLayeredWindowAttributes,
    SetWindowPos, ShowWindow, TranslateMessage, UnregisterClassW, HWND_TOPMOST, IDC_CROSS,
    LWA_ALPHA, MSG, SWP_NOMOVE, SWP_NOSIZE, SWP_SHOWWINDOW, SW_SHOW, WM_CLOSE, WM_DESTROY,
    WM_KEYDOWN, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSEMOVE, WM_PAINT, WM_RBUTTONDOWN,
    WNDCLASSEXW, WS_EX_LAYERED, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP,
};

struct OverlayState {
    mon_width: i32,
    mon_height: i32,
    dragging: bool,
    start_x: i32,
    start_y: i32,
    cur_x: i32,
    cur_y: i32,
    result: Option<CaptureRegion>,
    monitor_index: usize,
    done: bool,
}

thread_local! {
    static OVERLAY_STATE: RefCell<Option<OverlayState>> = const { RefCell::new(None) };
}

fn current_selection_rect(st: &OverlayState) -> Option<(i32, i32, i32, i32)> {
    if !st.dragging && st.start_x == st.cur_x && st.start_y == st.cur_y {
        return None;
    }
    let left = st.start_x.min(st.cur_x).clamp(0, st.mon_width);
    let top = st.start_y.min(st.cur_y).clamp(0, st.mon_height);
    let right = st.start_x.max(st.cur_x).clamp(0, st.mon_width);
    let bottom = st.start_y.max(st.cur_y).clamp(0, st.mon_height);
    if right > left && bottom > top {
        Some((left, top, right - left, bottom - top))
    } else {
        None
    }
}

fn x_lparam(lparam: LPARAM) -> i32 {
    (lparam.0 & 0xFFFF) as i16 as i32
}

fn y_lparam(lparam: LPARAM) -> i32 {
    ((lparam.0 >> 16) & 0xFFFF) as i16 as i32
}

unsafe fn paint_overlay(hwnd: HWND) {
    let mut ps = PAINTSTRUCT::default();
    let hdc = BeginPaint(hwnd, &mut ps);

    let (w, h, sel) = OVERLAY_STATE.with(|cell| {
        let borrow = cell.borrow();
        if let Some(ref st) = *borrow {
            (st.mon_width, st.mon_height, current_selection_rect(st))
        } else {
            (1920, 1080, None)
        }
    });

    let mem_dc = CreateCompatibleDC(hdc);
    let mem_bmp = CreateCompatibleBitmap(hdc, w, h);
    let old_bmp = SelectObject(mem_dc, mem_bmp);

    // Dark semi-transparent backdrop
    let bg_brush = CreateSolidBrush(COLORREF(0x001E1610)); // dark slate
    let full_rect = RECT {
        left: 0,
        top: 0,
        right: w,
        bottom: h,
    };
    FillRect(mem_dc, &full_rect, bg_brush);
    let _ = DeleteObject(bg_brush);

    let font_face = HSTRING::from("Segoe UI");
    let font: HFONT = CreateFontW(
        -18,
        0,
        0,
        0,
        FW_BOLD.0 as i32,
        0,
        0,
        0,
        DEFAULT_CHARSET.0 as u32,
        OUT_DEFAULT_PRECIS.0 as u32,
        CLIP_DEFAULT_PRECIS.0 as u32,
        DEFAULT_QUALITY.0 as u32,
        DEFAULT_PITCH.0 as u32,
        PCWSTR(font_face.as_ptr()),
    );
    let old_font = SelectObject(mem_dc, font);
    let _ = SetBkMode(mem_dc, TRANSPARENT);

    // Top instruction banner
    let banner_w = 540.min(w - 40);
    let banner_x = (w - banner_w) / 2;
    let banner_rect = RECT {
        left: banner_x,
        top: 22,
        right: banner_x + banner_w,
        bottom: 62,
    };
    let pill_brush = CreateSolidBrush(COLORREF(0x00261D19));
    FillRect(mem_dc, &banner_rect, pill_brush);
    let pill_border = CreateSolidBrush(COLORREF(0x00F6823B));
    FrameRect(mem_dc, &banner_rect, pill_border);
    let _ = DeleteObject(pill_brush);
    let _ = DeleteObject(pill_border);

    SetTextColor(mem_dc, COLORREF(0x00FAF8F0));
    let mut hint: Vec<u16> = "Drag to select region  •  Esc / Right-Click: Cancel"
        .encode_utf16()
        .collect();
    let mut hint_rect = banner_rect;
    let _ = DrawTextW(
        mem_dc,
        &mut hint,
        &mut hint_rect,
        DT_CENTER | DT_VCENTER | DT_SINGLELINE,
    );

    // Active drag selection rectangle
    if let Some((sl, st_y, sw, sh)) = sel {
        let sel_rect = RECT {
            left: sl,
            top: st_y,
            right: sl + sw,
            bottom: st_y + sh,
        };
        let fill_sel = CreateSolidBrush(COLORREF(0x00483324));
        FillRect(mem_dc, &sel_rect, fill_sel);
        let _ = DeleteObject(fill_sel);

        let pen = CreatePen(PS_SOLID, 2, COLORREF(0x00F8BD38)); // sky cyan BGR
        let old_pen = SelectObject(mem_dc, pen);
        let border_brush = CreateSolidBrush(COLORREF(0x00F8BD38));
        FrameRect(mem_dc, &sel_rect, border_brush);
        let inner_rect = RECT {
            left: sl + 1,
            top: st_y + 1,
            right: (sl + sw - 1).max(sl + 2),
            bottom: (st_y + sh - 1).max(st_y + 2),
        };
        FrameRect(mem_dc, &inner_rect, border_brush);
        SelectObject(mem_dc, old_pen);
        let _ = DeleteObject(pen);
        let _ = DeleteObject(border_brush);

        // Pixel size badge
        let badge_text = format!("{} x {} px", sw & !1, sh & !1);
        let mut badge_w: Vec<u16> = badge_text.encode_utf16().collect();
        let pill_w = 148;
        let pill_h = 30;
        let by = if st_y >= pill_h + 10 {
            st_y - pill_h - 6
        } else {
            (st_y + sh + 6).min(h - pill_h - 6)
        };
        let bx = sl.min(w - pill_w - 6);
        let mut badge_rect = RECT {
            left: bx,
            top: by,
            right: bx + pill_w,
            bottom: by + pill_h,
        };
        let b_brush = CreateSolidBrush(COLORREF(0x00D84E1D));
        FillRect(mem_dc, &badge_rect, b_brush);
        let _ = DeleteObject(b_brush);
        SetTextColor(mem_dc, COLORREF(0x00FFFFFF));
        let _ = DrawTextW(
            mem_dc,
            &mut badge_w,
            &mut badge_rect,
            DT_CENTER | DT_VCENTER | DT_SINGLELINE,
        );
    }

    SelectObject(mem_dc, old_font);
    let _ = DeleteObject(font);

    let _ = BitBlt(hdc, 0, 0, w, h, mem_dc, 0, 0, SRCCOPY);
    SelectObject(mem_dc, old_bmp);
    let _ = DeleteObject(mem_bmp);
    let _ = DeleteDC(mem_dc);
    let _ = EndPaint(hwnd, &ps);
}

unsafe extern "system" fn overlay_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_PAINT => {
            paint_overlay(hwnd);
            LRESULT(0)
        }
        WM_LBUTTONDOWN => {
            let x = x_lparam(lparam);
            let y = y_lparam(lparam);
            SetCapture(hwnd);
            OVERLAY_STATE.with(|cell| {
                if let Some(ref mut st) = *cell.borrow_mut() {
                    st.dragging = true;
                    st.start_x = x;
                    st.start_y = y;
                    st.cur_x = x;
                    st.cur_y = y;
                }
            });
            let _ = InvalidateRect(hwnd, None, false);
            LRESULT(0)
        }
        WM_MOUSEMOVE => {
            if let Ok(cur) = LoadCursorW(None, IDC_CROSS) {
                SetCursor(cur);
            }
            let x = x_lparam(lparam);
            let y = y_lparam(lparam);
            let updated = OVERLAY_STATE.with(|cell| {
                if let Some(ref mut st) = *cell.borrow_mut() {
                    if st.dragging {
                        st.cur_x = x;
                        st.cur_y = y;
                        return true;
                    }
                }
                false
            });
            if updated {
                let _ = InvalidateRect(hwnd, None, false);
            }
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            let _ = ReleaseCapture();
            let x = x_lparam(lparam);
            let y = y_lparam(lparam);
            let finished = OVERLAY_STATE.with(|cell| {
                if let Some(ref mut st) = *cell.borrow_mut() {
                    st.dragging = false;
                    st.cur_x = x;
                    st.cur_y = y;
                    if let Some((rl, rt, rw, rh)) = current_selection_rect(st) {
                        if rw >= 16 && rh >= 16 {
                            let raw = CaptureRegion {
                                left: rl,
                                top: rt,
                                width: rw as u32,
                                height: rh as u32,
                                monitor_index: st.monitor_index,
                            };
                            st.result = raw.normalized(st.mon_width as u32, st.mon_height as u32);
                            st.done = true;
                            return true;
                        }
                    }
                }
                false
            });
            if finished {
                let _ = DestroyWindow(hwnd);
            } else {
                let _ = InvalidateRect(hwnd, None, false);
            }
            LRESULT(0)
        }
        WM_RBUTTONDOWN => {
            let _ = ReleaseCapture();
            OVERLAY_STATE.with(|cell| {
                if let Some(ref mut st) = *cell.borrow_mut() {
                    st.result = None;
                    st.done = true;
                }
            });
            let _ = DestroyWindow(hwnd);
            LRESULT(0)
        }
        WM_KEYDOWN => {
            if wparam.0 as u16 == VK_ESCAPE.0 {
                let _ = ReleaseCapture();
                OVERLAY_STATE.with(|cell| {
                    if let Some(ref mut st) = *cell.borrow_mut() {
                        st.result = None;
                        st.done = true;
                    }
                });
                let _ = DestroyWindow(hwnd);
            }
            LRESULT(0)
        }
        WM_CLOSE => {
            let _ = DestroyWindow(hwnd);
            LRESULT(0)
        }
        WM_DESTROY => {
            PostQuitMessage(0);
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

/// Show a fullscreen dark drag-select overlay on `monitor` and return selected physical monitor-relative pixels.
pub fn select_region_interactive(monitor: MonitorInfo) -> Option<CaptureRegion> {
    let join = thread::Builder::new()
        .name("QuickClip-RegionOverlay".into())
        .spawn(move || unsafe {
            let hinstance = GetModuleHandleW(None).unwrap_or_default();
            let class_name = format!("QuickClipOverlayClass_{}", std::process::id());
            let class_w = HSTRING::from(class_name.as_str());
            let cross = LoadCursorW(None, IDC_CROSS).ok();

            let wc = WNDCLASSEXW {
                cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
                lpfnWndProc: Some(overlay_wnd_proc),
                hInstance: hinstance.into(),
                hCursor: cross.unwrap_or_default(),
                lpszClassName: PCWSTR(class_w.as_ptr()),
                ..Default::default()
            };
            RegisterClassExW(&wc);

            OVERLAY_STATE.with(|cell| {
                *cell.borrow_mut() = Some(OverlayState {
                    mon_width: monitor.width as i32,
                    mon_height: monitor.height as i32,
                    dragging: false,
                    start_x: 0,
                    start_y: 0,
                    cur_x: 0,
                    cur_y: 0,
                    result: None,
                    monitor_index: monitor.index,
                    done: false,
                });
            });

            let title = HSTRING::from("QuickClip Region Selection");
            let Ok(hwnd) = CreateWindowExW(
                WS_EX_LAYERED | WS_EX_TOPMOST | WS_EX_TOOLWINDOW,
                PCWSTR(class_w.as_ptr()),
                PCWSTR(title.as_ptr()),
                WS_POPUP,
                monitor.left,
                monitor.top,
                monitor.width as i32,
                monitor.height as i32,
                None,
                None,
                hinstance,
                None,
            ) else {
                OVERLAY_STATE.with(|cell| *cell.borrow_mut() = None);
                let _ = UnregisterClassW(PCWSTR(class_w.as_ptr()), hinstance);
                return None;
            };

            let _ = SetLayeredWindowAttributes(hwnd, COLORREF(0), 145, LWA_ALPHA);
            let _ = ShowWindow(hwnd, SW_SHOW);
            let _ = SetWindowPos(
                hwnd,
                HWND_TOPMOST,
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_SHOWWINDOW,
            );
            let _ = SetForegroundWindow(hwnd);

            let mut msg = MSG::default();
            while GetMessageW(&mut msg, None, 0, 0).as_bool() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }

            let out = OVERLAY_STATE.with(|cell| {
                cell.borrow_mut()
                    .take()
                    .and_then(|st| if st.done { st.result } else { None })
            });
            let _ = UnregisterClassW(PCWSTR(class_w.as_ptr()), hinstance);
            out
        })
        .ok()?;

    join.join().ok().flatten()
}
