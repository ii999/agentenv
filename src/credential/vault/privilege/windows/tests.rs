//! Windows-only tests exercise the actual credential store, token, native clock
//! and vault files. Only the human consent decision is scripted in the unit
//! test executable. Production and test-support CLI binaries have no such switch.
use super::*;
use crate::credential::{
    vault::{self, Vault, VaultProvider},
    CapturedSecret, Provider,
};
use std::collections::VecDeque;
use std::os::windows::process::CommandExt;
use std::process::Command;
use std::sync::{mpsc, Mutex, OnceLock};
use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;

enum Decision {
    Allow,
    Cancel,
    Wait(mpsc::Receiver<()>),
}

static ANSWERS: OnceLock<Mutex<VecDeque<(Purpose, Decision)>>> = OnceLock::new();

pub(super) fn consent(purpose: Purpose) -> Option<Result<(), AppError>> {
    let (request, decision) = ANSWERS
        .get()?
        .lock()
        .unwrap()
        .pop_front()
        .expect("unexpected challenge");
    assert_eq!(purpose, request);
    Some(match decision {
        Decision::Allow => Ok(()),
        Decision::Cancel => Err(VaultError::Cancelled.into()),
        Decision::Wait(waiting) => {
            run_until(Instant::now() + Duration::from_millis(100), move || {
                waiting.recv_timeout(Duration::from_secs(10)).unwrap();
                Ok(())
            })
            .map_err(Into::into)
        }
    })
}

// Use a dedicated test process so no parallel test or real profile can
// point these operations at another vault. Do not inherit a test store.
fn isolated(name: &str, interactive: bool) -> bool {
    const CHILD: &str = "AGENTENV_WINDOWS_VAULT_CHILD";
    if std::env::var(CHILD).as_deref() == Ok(name) {
        return true;
    }
    let mut child = Command::new(std::env::current_exe().unwrap());
    child
        .args([
            "--exact",
            &format!("{}::{name}", module_path!().split_once("::").unwrap().1),
            "--nocapture",
        ])
        .env(CHILD, name)
        .env_remove("AGENTENV_TEST_KEYCHAIN")
        .creation_flags(CREATE_NO_WINDOW);
    if interactive {
        child.arg("--ignored");
    }
    let output = child.output().unwrap();
    assert!(
        output.status.success()
            && String::from_utf8_lossy(&output.stdout).contains("1 passed; 0 failed"),
        "the detached test did not pass: {}",
        String::from_utf8_lossy(&output.stderr),
    );
    false
}

struct Keys(Vec<Id>);

impl Keys {
    fn remember(&mut self) -> Id {
        let id = Vault::read().unwrap().id;
        self.0.push(id);
        id
    }
}

impl Drop for Keys {
    fn drop(&mut self) {
        let mut cleared = true;
        for id in &self.0 {
            cleared &= store::remove(*id, Item::Grant).is_ok();
            cleared &= store::remove(*id, Item::Key).is_ok();
            cleared &= vault::key_item(id, false).delete().is_ok();
        }
        if !std::thread::panicking() {
            assert!(
                cleared,
                "could not remove a temporary Credential Manager item"
            );
        }
    }
}

fn example(name: &str, privileged: bool) {
    let value = CapturedSecret::new(format!("synthetic-{name}").into_bytes())
        .into_secret()
        .unwrap();
    VaultProvider {
        slot: name.into(),
        auth_limit: privileged.then_some(255),
    }
    .store(value)
    .unwrap();
}

fn deliver(slot: &str) -> Result<(), AppError> {
    let secret = vault::authentication(slot, 255)?;
    assert!(secret.as_str() == format!("synthetic-{slot}"));
    Ok(())
}

fn private_directory() -> tempfile::TempDir {
    let directory = tempfile::tempdir().unwrap();
    // Only this Windows test runs in the detached child process.
    std::env::set_var("LOCALAPPDATA", directory.path());
    assert!(store::native_store());
    assert_eq!(
        vault::location().unwrap().0,
        directory.path().join("agentenv/vault/credentials.aev")
    );
    directory
}

#[test]
fn native_credential_manager_lifecycle() {
    if !isolated("native_credential_manager_lifecycle", false) {
        return;
    }
    let directory = private_directory();
    let mut keys = Keys(Vec::new());
    assert!(store::supports_local_keys());
    use Decision::{Allow, Cancel, Wait};
    let (resume, waiting) = mpsc::channel();
    assert!(ANSWERS
        .set(Mutex::new(VecDeque::from([
            (Purpose::Initialize, Allow),
            (Purpose::Edit, Allow),
            (Purpose::Edit, Allow),
            (Purpose::Sudo, Allow),
            (Purpose::Backup, Cancel),
            (Purpose::Backup, Allow),
            (Purpose::Rotate, Wait(waiting)),
            (Purpose::Rotate, Allow),
            (Purpose::Sudo, Cancel),
            (Purpose::Retire, Allow),
            (Purpose::Restore, Allow),
            (Purpose::Sudo, Allow),
        ])))
        .is_ok());
    assert!(vault::initialize().unwrap());
    let first = keys.remember();
    assert_eq!(ordinary_persistence(&first).unwrap(), "local-machine");
    example("ordinary", false);
    example("admin", true);
    example("second", true);
    let original = Native.moment().unwrap();
    assert_eq!(
        vault::inventory().unwrap().authorization_remaining_seconds,
        0
    );
    deliver("admin").unwrap();
    deliver("second").unwrap();
    let active = Native.moment().unwrap();
    assert_eq!(active.boot, original.boot);
    assert!(active.nanos >= original.nanos);
    assert!(store::read(first, Item::Grant).unwrap().is_some());
    assert!((1..=86400).contains(&vault::inventory().unwrap().authorization_remaining_seconds));

    let archive = directory.path().join("test.aev");
    let phrase = b"temporary-archive-only";
    assert!(matches!(
        vault::backup(&archive, phrase),
        Err(AppError::Vault(VaultError::Cancelled))
    ));
    assert!(!archive.exists());
    assert_eq!(vault::backup(&archive, phrase).unwrap(), 3);
    // Another reader must regain the real file lock before the abandoned
    // confirmation returns, with the original generation still active.
    assert!(matches!(
        vault::rotate(),
        Err(AppError::Vault(VaultError::IdentityTimeout))
    ));
    assert_eq!(Vault::read().unwrap().id, first);
    resume.send(()).unwrap();
    let change = vault::rotate().unwrap();
    let second = keys.remember();
    assert_ne!(second, first);
    assert_eq!(ordinary_persistence(&second).unwrap(), "local-machine");
    assert!(store::read(first, Item::Grant).unwrap().is_none());
    assert!(store::read(second, Item::Key).unwrap().is_some());
    assert!(matches!(
        deliver("admin"),
        Err(AppError::Vault(VaultError::Cancelled))
    ));
    vault::retire(&change.previous.unwrap()).unwrap();
    assert!(matches!(
        vault::load_key(&first, false),
        Err(AppError::Vault(VaultError::KeyMissing))
    ));
    assert!(store::read(first, Item::Key).unwrap().is_none());

    let config = directory.path().join("unused.toml");
    let bindings = vault::Classification::load(
        &|key| (key == "AGENTENV_FILE").then(|| config.to_string_lossy().into_owned()),
        vec![],
        vec![],
        false,
    )
    .unwrap();
    vault::restore(&archive, phrase, true, bindings).unwrap();
    let third = keys.remember();
    assert_ne!(third, second);
    let inventory = vault::inventory().unwrap();
    assert_eq!(inventory.ordinary_key_persistence, "local-machine");
    assert_eq!(inventory.privileged_slots.len(), 2);
    assert_eq!(inventory.authorization_remaining_seconds, 0);
    deliver("second").unwrap();
    vault::lock().unwrap();
    assert!(store::read(third, Item::Grant).unwrap().is_none());
    assert!(ANSWERS.get().unwrap().lock().unwrap().is_empty());
}

#[test]
#[ignore = "requires the local user to complete real Windows verification on an interactive desktop"]
fn interactive_windows_verification() {
    if !isolated("interactive_windows_verification", true) {
        return;
    }
    let directory = private_directory();
    let mut keys = Keys(Vec::new());
    let preflight = windows_preflight(false).unwrap();
    assert!(preflight.reason.is_none(), "{:?}", preflight.reason);
    assert!(vault::initialize().unwrap());
    keys.remember();
    example("admin", true);
    example("second", true);
    assert_eq!(
        vault::inventory().unwrap().authorization_remaining_seconds,
        0
    );
    deliver("admin").unwrap();
    let before = vault::inventory().unwrap().authorization_remaining_seconds;
    deliver("second").unwrap();
    assert!(before > 0 && vault::inventory().unwrap().authorization_remaining_seconds <= before);
    vault::backup(
        &directory.path().join("interactive.aev"),
        b"synthetic-test-only",
    )
    .unwrap();
    vault::lock().unwrap();
    assert_eq!(
        vault::inventory().unwrap().authorization_remaining_seconds,
        0
    );
}

// Measure the text with the actual dialog font and control size, including
// the multi-line explanation that appears when Hello is unavailable.
fn assert_text_fits(window: windows_sys::Win32::Foundation::HWND, id: i32, text: &str) {
    use windows_sys::Win32::Foundation::RECT;
    use windows_sys::Win32::Graphics::Gdi::{
        DrawTextW, GetDC, ReleaseDC, SelectObject, DT_CALCRECT, DT_SINGLELINE, DT_WORDBREAK,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GetClientRect, GetDlgItem, GetWindowTextW, SendMessageW, WM_GETFONT,
    };
    let mut bounds = RECT::default();
    let mut actual = [0u16; 512];
    let format = if id == desktop::MESSAGE {
        DT_WORDBREAK
    } else {
        DT_SINGLELINE
    };
    // SAFETY: these are live controls in our own dialog. Restore the previous
    // font and release the borrowed DC before checking the measurement.
    unsafe {
        let control = GetDlgItem(window, id);
        assert!(!control.is_null());
        let length = GetWindowTextW(control, actual.as_mut_ptr(), actual.len() as i32);
        assert_eq!(String::from_utf16_lossy(&actual[..length as usize]), text);
        assert_ne!(GetClientRect(control, &mut bounds), 0);
        let font = SendMessageW(control, WM_GETFONT, 0, 0);
        assert_ne!(font, 0);
        let dc = GetDC(control);
        assert!(!dc.is_null());
        let previous = SelectObject(dc, font as *mut _);
        let mut needed = bounds;
        let height = DrawTextW(
            dc,
            actual.as_ptr(),
            length,
            &mut needed,
            DT_CALCRECT | format,
        );
        SelectObject(dc, previous);
        ReleaseDC(control, dc);
        assert!(height > 0 && height <= bounds.bottom && needed.right <= bounds.right);
    }
}

/// Exercise only application-owned windows, never an OS sign-in dialog.
#[test]
#[ignore = "checks the hidden Hello owner and displays the Windows sign-in choice"]
fn detached_owner_dialog() {
    use windows_sys::Win32::System::Console::GetConsoleWindow;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GetDlgItem, GetWindow, GetWindowLongW, GetWindowThreadProcessId, IsWindow, IsWindowVisible,
        PostMessageW, GWL_EXSTYLE, GW_CHILD, IDCANCEL, IDOK, WM_CLOSE, WS_EX_APPWINDOW,
        WS_EX_TOOLWINDOW,
    };
    if !isolated("detached_owner_dialog", true) {
        return;
    }
    // SAFETY: GetConsoleWindow takes no parameters and returns a borrowed handle.
    assert!(unsafe { GetConsoleWindow() }.is_null());
    let baseline = windows_preflight(false).unwrap();
    assert!(baseline.interactive_desktop);
    assert!(!baseline.verified);
    for status in [HelloStatus::Available, HelloStatus::UnsupportedBuild] {
        let method = status.select().unwrap();
        let prompt = sign_in_prompt(super::super::reason(Purpose::Sudo), status, method);
        let sign_in = method == VerificationMethod::WindowsSignIn;
        assert_eq!(prompt.is_some(), sign_in);
        let owner =
            desktop::Owner::new(prompt.as_deref(), Instant::now() + Duration::from_secs(30))
                .unwrap();
        let window = owner.hwnd().0;
        let mut pid = 0;
        assert!(!owner.pump().unwrap());
        if let Some(text) = prompt {
            assert_text_fits(window, desktop::MESSAGE, &text);
            assert_text_fits(window, IDCANCEL, "Cancel");
            assert_text_fits(window, IDOK, "Verify with Windows sign-in");
        }
        // SAFETY: the modeless dialog and child buttons belong to this thread.
        unsafe {
            assert_ne!(GetWindowThreadProcessId(window, &mut pid), 0);
            assert_eq!(pid, std::process::id());
            assert_eq!(IsWindowVisible(window) != 0, sign_in);
            let style = GetWindowLongW(window, GWL_EXSTYLE) as u32;
            assert_eq!(style & WS_EX_APPWINDOW != 0, sign_in);
            if sign_in {
                assert_ne!(IsWindowVisible(GetDlgItem(window, IDCANCEL)), 0);
                assert_ne!(IsWindowVisible(GetDlgItem(window, IDOK)), 0);
            } else {
                assert_ne!(style & WS_EX_TOOLWINDOW, 0);
                assert!(GetWindow(window, GW_CHILD).is_null());
            }
            assert_ne!(PostMessageW(window, WM_CLOSE, 0, 0), 0);
        }
        assert_eq!(owner.pump(), Err(VaultError::Cancelled));
        // SAFETY: IsWindow checks an opaque handle without dereferencing it.
        assert_eq!(unsafe { IsWindow(window) }, 0);
    }
}
