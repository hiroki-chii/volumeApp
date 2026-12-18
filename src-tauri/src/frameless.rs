use windows::{
    core::Result,
    Win32::{
        Foundation::{HWND, LPARAM, LRESULT, WPARAM},
        UI::{
            Shell::{DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass},
            WindowsAndMessaging::{
                GetWindowLongW, SetWindowLongW, SetWindowPos, GWL_EXSTYLE, GWL_STYLE, STYLESTRUCT,
                SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER,
                WM_NCACTIVATE, WM_NCDESTROY, WM_NCPAINT, WM_STYLECHANGING, WS_EX_WINDOWEDGE,
                WS_OVERLAPPEDWINDOW, WS_POPUP,
            },
        },
    },
};

fn popup_style(style: u32) -> u32 {
    (style & !WS_OVERLAPPEDWINDOW.0) | WS_POPUP.0
}

// Tao keeps WS_CAPTION even for undecorated top-level windows and reapplies it
// on show/hide. Filter those changes before Windows paints behind the webview.
unsafe extern "system" fn filter_frame(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    id: usize,
    _: usize,
) -> LRESULT {
    if message == WM_NCACTIVATE {
        // Tao tracks focus here. Forward the transition, but tell DefWindowProc
        // not to repaint an inactive caption behind the transparent webview.
        return unsafe { DefSubclassProc(hwnd, message, wparam, LPARAM(-1)) };
    }
    if message == WM_NCPAINT {
        return LRESULT(0);
    }
    if message == WM_STYLECHANGING {
        // WM_STYLECHANGING supplies a writable STYLESTRUCT for this call.
        if let Some(change) = unsafe { (lparam.0 as *mut STYLESTRUCT).as_mut() } {
            if wparam.0 as i32 == GWL_STYLE.0 {
                change.styleNew = popup_style(change.styleNew);
            } else if wparam.0 as i32 == GWL_EXSTYLE.0 {
                change.styleNew &= !WS_EX_WINDOWEDGE.0;
            }
        }
    } else if message == WM_NCDESTROY {
        let _ = unsafe { RemoveWindowSubclass(hwnd, Some(filter_frame), id) };
    }
    unsafe { DefSubclassProc(hwnd, message, wparam, lparam) }
}

// Called on the window's owning thread before the first show.
pub(super) fn install(hwnd: HWND) -> Result<()> {
    unsafe {
        SetWindowSubclass(hwnd, Some(filter_frame), 1, 0).ok()?;
        let style = GetWindowLongW(hwnd, GWL_STYLE) as u32;
        let extended = GetWindowLongW(hwnd, GWL_EXSTYLE) as u32;
        SetWindowLongW(hwnd, GWL_STYLE, popup_style(style) as i32);
        SetWindowLongW(hwnd, GWL_EXSTYLE, (extended & !WS_EX_WINDOWEDGE.0) as i32);
        SetWindowPos(
            hwnd,
            None,
            0,
            0,
            0,
            0,
            SWP_FRAMECHANGED | SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::{
        core::w,
        Win32::UI::WindowsAndMessaging::{
            CreateWindowExW, DestroyWindow, SendMessageW, WS_CLIPSIBLINGS, WS_EX_ACCEPTFILES,
        },
    };

    fn hidden_window() -> Result<HWND> {
        unsafe {
            CreateWindowExW(
                WS_EX_WINDOWEDGE,
                w!("STATIC"),
                w!(""),
                WS_OVERLAPPEDWINDOW,
                0,
                0,
                300,
                80,
                None,
                None,
                None,
                None,
            )
        }
    }

    #[test]
    fn focus_changes_reach_the_window_without_repainting_the_caption() -> Result<()> {
        // Stand in for the framework's window procedure below our filter.
        unsafe extern "system" fn observe(
            hwnd: HWND,
            message: u32,
            wparam: WPARAM,
            lparam: LPARAM,
            _: usize,
            _: usize,
        ) -> LRESULT {
            match message {
                WM_NCACTIVATE if lparam == LPARAM(-1) => LRESULT(10 + wparam.0 as isize),
                WM_NCACTIVATE | WM_NCPAINT => LRESULT(1),
                _ => unsafe { DefSubclassProc(hwnd, message, wparam, lparam) },
            }
        }

        unsafe {
            let hwnd = hidden_window()?;
            SetWindowSubclass(hwnd, Some(observe), 2, 0).ok()?;
            install(hwnd)?;
            let active = SendMessageW(hwnd, WM_NCACTIVATE, Some(WPARAM(1)), None);
            let inactive = SendMessageW(hwnd, WM_NCACTIVATE, Some(WPARAM(0)), None);
            let paint = SendMessageW(hwnd, WM_NCPAINT, Some(WPARAM(1)), None);
            RemoveWindowSubclass(hwnd, Some(observe), 2).ok()?;
            DestroyWindow(hwnd)?;

            assert_eq!(active, LRESULT(11));
            assert_eq!(inactive, LRESULT(10));
            assert_eq!(paint, LRESULT(0));
        }
        Ok(())
    }

    #[test]
    fn native_frame_stays_removed_when_window_styles_are_reapplied() -> Result<()> {
        unsafe {
            let hwnd = hidden_window()?;
            install(hwnd)?;
            let initial = GetWindowLongW(hwnd, GWL_STYLE) as u32;
            let style = WS_OVERLAPPEDWINDOW | WS_CLIPSIBLINGS;
            let extended = WS_EX_WINDOWEDGE | WS_EX_ACCEPTFILES;
            SetWindowLongW(hwnd, GWL_STYLE, style.0 as i32);
            SetWindowLongW(hwnd, GWL_EXSTYLE, extended.0 as i32);
            let updated = GetWindowLongW(hwnd, GWL_STYLE) as u32;
            let updated_ex = GetWindowLongW(hwnd, GWL_EXSTYLE) as u32;
            DestroyWindow(hwnd)?;

            assert_eq!(initial & WS_OVERLAPPEDWINDOW.0, 0);
            assert_eq!(updated & WS_OVERLAPPEDWINDOW.0, 0);
            assert_ne!(updated & WS_POPUP.0, 0);
            assert_ne!(updated & WS_CLIPSIBLINGS.0, 0);
            assert_eq!(updated_ex & WS_EX_WINDOWEDGE.0, 0);
            assert_ne!(updated_ex & WS_EX_ACCEPTFILES.0, 0);
        }
        Ok(())
    }
}
