//! The verifier owns a top-level window even without a console. Windows Hello
//! supplies its own UI. Only the explicit Windows sign-in choice needs controls.
use std::mem::size_of;
use std::ptr::{null, null_mut};
use std::time::Instant;

use windows_sys::core::w;
use windows_sys::Win32::Foundation::{HANDLE, HWND, LPARAM, WAIT_FAILED, WPARAM};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::RemoteDesktop::{
    WTSActive, WTSConnectState, WTSFreeMemory, WTSQuerySessionInformationW,
    WTS_CURRENT_SERVER_HANDLE, WTS_CURRENT_SESSION,
};
use windows_sys::Win32::System::StationsAndDesktops::{
    CloseDesktop, GetProcessWindowStation, GetThreadDesktop, GetUserObjectInformationW,
    OpenInputDesktop, DESKTOP_CREATEWINDOW, DESKTOP_READOBJECTS, UOI_FLAGS, UOI_NAME,
    USEROBJECTFLAGS,
};
use windows_sys::Win32::System::Threading::GetCurrentThreadId;
use windows_sys::Win32::UI::WindowsAndMessaging::*;

use super::VaultError;

fn connected() -> bool {
    let mut state = null_mut();
    let mut len = 0;
    // SAFETY: WTS allocates the result for this session. WTSConnectState
    // returns one WTS_CONNECTSTATE_CLASS. Free the allocation on success.
    unsafe {
        if WTSQuerySessionInformationW(
            WTS_CURRENT_SERVER_HANDLE,
            WTS_CURRENT_SESSION,
            WTSConnectState,
            &mut state,
            &mut len,
        ) == 0
        {
            return false;
        }
        let active = !state.is_null()
            && len as usize >= size_of::<i32>()
            && state.cast::<i32>().read_unaligned() == WTSActive;
        WTSFreeMemory(state.cast());
        active
    }
}

fn desktop_name(handle: HANDLE) -> Option<Vec<u16>> {
    let mut bytes = 0;
    // SAFETY: the first query sizes the UTF-16 buffer. The second query
    // uses exactly that capacity while the desktop is still open.
    unsafe {
        GetUserObjectInformationW(handle, UOI_NAME, null_mut(), 0, &mut bytes);
        if bytes < 2 || bytes % 2 != 0 {
            return None;
        }
        let mut name = vec![0u16; bytes as usize / 2];
        (GetUserObjectInformationW(
            handle,
            UOI_NAME,
            name.as_mut_ptr().cast(),
            bytes,
            &mut bytes,
        ) != 0)
            .then_some(name)
    }
}

pub(super) fn interactive() -> bool {
    if !connected() {
        return false;
    }
    let mut flags = USEROBJECTFLAGS::default();
    let mut len = 0;
    // SAFETY: station and thread desktop handles are borrowed. Only the
    // input desktop must be closed. Never switch or attach to another desktop.
    unsafe {
        let station = GetProcessWindowStation();
        if station.is_null()
            || GetUserObjectInformationW(
                station,
                UOI_FLAGS,
                std::ptr::from_mut(&mut flags).cast(),
                size_of::<USEROBJECTFLAGS>() as u32,
                &mut len,
            ) == 0
            || flags.dwFlags & WSF_VISIBLE as u32 == 0
        {
            return false;
        }
        let input = OpenInputDesktop(0, 0, DESKTOP_READOBJECTS | DESKTOP_CREATEWINDOW);
        if input.is_null() {
            return false;
        }
        let current = GetThreadDesktop(GetCurrentThreadId());
        let same = desktop_name(input).is_some_and(|name| desktop_name(current) == Some(name));
        CloseDesktop(input);
        same
    }
}

const CONTINUE: u32 = WM_APP + 1;
pub(super) const MESSAGE: i32 = 101;

// Standard Win32 in-memory dialog template. Each control starts on a DWORD
// boundary. Dialog units follow the selected system font and display scaling.
#[repr(C, align(4))]
struct Control {
    header: DLGITEMTEMPLATE,
    class: [u16; 2],
    title: u16,
    extra: u16,
}

impl Control {
    fn new(id: i32, class: u16, bounds: [i16; 4], style: u32) -> Self {
        let [x, y, cx, cy] = bounds;
        Self {
            header: DLGITEMTEMPLATE {
                style: WS_CHILD | WS_VISIBLE | style,
                x,
                y,
                cx,
                cy,
                id: id as u16,
                ..Default::default()
            },
            class: [0xffff, class],
            title: 0,
            extra: 0,
        }
    }
}

#[repr(C, align(4))]
struct Template {
    dialog: DLGTEMPLATE,
    menu: u16,
    class: u16,
    title: u16,
    points: u16,
    face: [u16; 9],
    controls: [Control; 3],
}

impl Template {
    fn new(sign_in: bool) -> Self {
        let height = 106;
        let button = height - 28;
        Self {
            dialog: DLGTEMPLATE {
                style: WS_POPUP
                    | WS_CAPTION
                    | WS_SYSMENU
                    | (DS_CENTER | DS_MODALFRAME | DS_SETFONT) as u32,
                dwExtendedStyle: if sign_in {
                    WS_EX_APPWINDOW
                } else {
                    WS_EX_TOOLWINDOW
                },
                cdit: if sign_in { 3 } else { 0 },
                cx: 270,
                cy: height,
                ..Default::default()
            },
            menu: 0,
            class: 0,
            title: 0,
            points: 9,
            face: (*b"Segoe UI\0").map(u16::from),
            controls: [
                Control::new(MESSAGE, 0x82, [14, 12, 242, button - 16], 0),
                Control::new(IDCANCEL, 0x80, [201, button, 55, 17], WS_TABSTOP),
                Control::new(
                    IDOK,
                    0x80,
                    [69, button, 126, 17],
                    WS_TABSTOP | BS_DEFPUSHBUTTON as u32,
                ),
            ],
        }
    }
}

unsafe extern "system" fn dialog_proc(window: HWND, msg: u32, w: WPARAM, _: LPARAM) -> isize {
    let command = (w & 0xffff) as i32;
    if msg == WM_CLOSE || (msg == WM_COMMAND && command == IDCANCEL) {
        // SAFETY: the current thread owns this modeless dialog.
        unsafe { DestroyWindow(window) };
        return 1;
    }
    if msg == WM_COMMAND && command == IDOK {
        // SAFETY: post a selection only. The OS must still verify the user.
        unsafe { PostMessageW(window, CONTINUE, 0, 0) };
        return 1;
    }
    isize::from(msg == WM_INITDIALOG)
}

pub(super) struct Owner {
    handle: HWND,
    deadline: Instant,
}

impl Owner {
    pub(super) fn new(sign_in_prompt: Option<&str>, deadline: Instant) -> Result<Self, VaultError> {
        if Instant::now() >= deadline {
            return Err(VaultError::IdentityTimeout);
        }
        let template = Template::new(sign_in_prompt.is_some());
        // SAFETY: the aligned template, all inline controls and text live
        // through creation. The callback captures no state or pointers.
        unsafe {
            let handle = CreateDialogIndirectParamW(
                GetModuleHandleW(null()),
                std::ptr::from_ref(&template).cast(),
                null_mut(),
                Some(dialog_proc),
                0,
            );
            if handle.is_null() {
                return Err(VaultError::DesktopUnavailable);
            }
            let owner = Self { handle, deadline };
            // Never show or activate the Hello owner, even briefly. The system
            // prompt displays the operation and handles user cancellation.
            let Some(text) = sign_in_prompt else {
                return Ok(owner);
            };
            let wide: Vec<_> = text.encode_utf16().chain([0]).collect();
            if SetWindowTextW(handle, w!("agentenv vault")) == 0
                || SetDlgItemTextW(handle, MESSAGE, wide.as_ptr()) == 0
                || SetDlgItemTextW(handle, IDCANCEL, w!("Cancel")) == 0
                || SetDlgItemTextW(handle, IDOK, w!("Verify with Windows sign-in")) == 0
            {
                return Err(VaultError::DesktopUnavailable);
            }
            ShowWindow(handle, SW_SHOW);
            // A launcher can override the first ShowWindow call through
            // STARTUPINFO, including a hidden or minimized startup state.
            if IsWindowVisible(handle) == 0 || IsIconic(handle) != 0 {
                ShowWindow(handle, SW_SHOWNORMAL);
                if IsWindowVisible(handle) == 0 || IsIconic(handle) != 0 {
                    return Err(VaultError::DesktopUnavailable);
                }
            }
            if SetForegroundWindow(handle) == 0 {
                // Background clients may not take focus. The user can click
                // the taskbar item, so keep pumping instead of stealing focus.
                FlashWindow(handle, 1);
            }
            Ok(owner)
        }
    }

    pub(super) fn hwnd(&self) -> windows::Win32::Foundation::HWND {
        windows::Win32::Foundation::HWND(self.handle)
    }

    pub(super) fn check(&self) -> Result<(), VaultError> {
        // SAFETY: this is a handle lookup with no ownership transfer.
        if unsafe { IsWindow(self.handle) } == 0 {
            return Err(VaultError::Cancelled);
        }
        if Instant::now() >= self.deadline {
            return Err(VaultError::IdentityTimeout);
        }
        Ok(())
    }

    pub(super) fn pump(&self) -> Result<bool, VaultError> {
        let mut selected = false;
        let mut event = MSG::default();
        // SAFETY: this thread owns the window and its message queue. All
        // messages use a live stack buffer and never carry credential data.
        unsafe {
            if MsgWaitForMultipleObjectsEx(0, null(), 40, QS_ALLINPUT, MWMO_INPUTAVAILABLE)
                == WAIT_FAILED
            {
                return Err(VaultError::DesktopUnavailable);
            }
            while PeekMessageW(&mut event, null_mut(), 0, 0, PM_REMOVE) != 0 {
                if event.message == WM_QUIT {
                    return Err(VaultError::Cancelled);
                }
                if event.hwnd == self.handle && event.message == CONTINUE {
                    selected = true;
                } else if IsDialogMessageW(self.handle, &event) == 0 {
                    TranslateMessage(&event);
                    DispatchMessageW(&event);
                }
                self.check()?;
            }
        }
        self.check()?;
        Ok(selected)
    }

    pub(super) fn wait_for_sign_in(&self) -> Result<(), VaultError> {
        loop {
            let selected = self.pump()?;
            // SAFETY: compare borrowed window handles. Never pass another
            // process's foreground window as the owner of an identity request.
            let active = unsafe { GetForegroundWindow() } == self.handle;
            if active && selected {
                return Ok(());
            }
        }
    }
}

impl Drop for Owner {
    fn drop(&mut self) {
        // SAFETY: this dialog stays on its creating thread. Cancellation
        // may already have destroyed it from inside the dialog procedure.
        unsafe {
            if IsWindow(self.handle) != 0 {
                DestroyWindow(self.handle);
            }
        }
    }
}
