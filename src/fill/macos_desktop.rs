//! macOS desktop filling through the Accessibility API.
//!
//! The backend names a process (pid or bundle identifier) and either its
//! focused element or the single text input matching a window title, role,
//! and label. It never reads a text input's value; inspection uses role,
//! subrole, labels, enabled state, size, settability, and character count.
//!
//! Accessibility calls are synchronous IPC into the target process. Metadata
//! inspection runs on a blocking thread that receives no credential and stops
//! at the operation deadline or when the backend is released. The one
//! value-bearing call (the `AXValue` setter or the key-event posts) stays on
//! the owning operation, so dropping an expired or cancelled future cannot
//! leave a detached task holding the value.
//!
//! Permission belongs to the process macOS holds responsible. The CLI runs
//! this backend in a child that disclaims the launching host's
//! responsibility (`crate::macos::responsibility`), so the grant is the
//! signed `agentenv` executable's own.

use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use core_foundation::base::{CFType, CFTypeRef, TCFType};
use core_foundation::boolean::CFBoolean;
use core_foundation::number::CFNumber;
use core_foundation::string::{CFString, CFStringRef};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use zeroize::Zeroizing;

use super::{
    Backend, Deadline, Delivery, DesktopInput, DesktopProcess, DesktopRole, DesktopTarget, Effect,
    FillError, Reason,
};

/// Upper bound on accessibility elements visited by one search.
const SEARCH_LIMIT: usize = 20_000;
/// Longest single accessibility call; shorter when the deadline is closer.
const MESSAGING_TIMEOUT: Duration = Duration::from_secs(5);
/// UTF-16 units carried by one key event. A surrogate pair is never split.
const KEY_CHUNK: usize = 16;
/// Pause between posted key events. Events posted back to back, or by a
/// process that exits immediately afterwards, are dropped by the window
/// server.
const KEY_PACING: Duration = Duration::from_millis(5);
/// Time after the last key event before delivery is reported.
const KEY_SETTLE: Duration = Duration::from_millis(200);

type AXUIElementRef = *const c_void;
type AXError = i32;
type CGEventRef = *mut c_void;
type CGEventSourceRef = *mut c_void;

const AX_SUCCESS: AXError = 0;
const AX_ERROR_API_DISABLED: AXError = -25211;
const AX_VALUE_CG_SIZE: u32 = 2;
const AX_VALUE_CF_RANGE: u32 = 4;
const EVENT_SOURCE_PRIVATE: i32 = -1;
const EVENT_SOURCE_COMBINED_SESSION: i32 = 0;
/// Shift, Control, Option, and Command.
const MODIFIER_FLAGS: u64 = 0x0002_0000 | 0x0004_0000 | 0x0008_0000 | 0x0010_0000;

#[repr(C)]
#[derive(Default)]
struct CgSize {
    width: f64,
    height: f64,
}

#[repr(C)]
struct CfRange {
    location: isize,
    length: isize,
}

#[link(name = "ApplicationServices", kind = "framework")]
extern "C" {
    fn AXIsProcessTrusted() -> u8;
    fn AXIsProcessTrustedWithOptions(options: CFTypeRef) -> u8;
    fn AXUIElementCreateApplication(pid: i32) -> AXUIElementRef;
    fn AXUIElementCreateSystemWide() -> AXUIElementRef;
    fn AXUIElementCopyAttributeValue(
        element: AXUIElementRef,
        attribute: CFStringRef,
        value: *mut CFTypeRef,
    ) -> AXError;
    fn AXUIElementSetAttributeValue(
        element: AXUIElementRef,
        attribute: CFStringRef,
        value: CFTypeRef,
    ) -> AXError;
    fn AXUIElementIsAttributeSettable(
        element: AXUIElementRef,
        attribute: CFStringRef,
        settable: *mut u8,
    ) -> AXError;
    fn AXUIElementGetPid(element: AXUIElementRef, pid: *mut i32) -> AXError;
    fn AXUIElementSetMessagingTimeout(element: AXUIElementRef, seconds: f32) -> AXError;
    fn AXUIElementGetTypeID() -> usize;
    fn AXValueCreate(kind: u32, value: *const c_void) -> CFTypeRef;
    fn AXValueGetType(value: CFTypeRef) -> u32;
    fn AXValueGetValue(value: CFTypeRef, kind: u32, out: *mut c_void) -> u8;
    fn AXValueGetTypeID() -> usize;
    fn CGPreflightPostEventAccess() -> bool;
    fn CGRequestPostEventAccess() -> bool;
    fn CGEventSourceCreate(state: i32) -> CGEventSourceRef;
    fn CGEventSourceFlagsState(state: i32) -> u64;
    fn CGEventCreateKeyboardEvent(source: CGEventSourceRef, key: u16, down: bool) -> CGEventRef;
    fn CGEventKeyboardSetUnicodeString(event: CGEventRef, length: usize, text: *const u16);
    fn CGEventPostToPid(pid: i32, event: CGEventRef);
    fn CGSessionCopyCurrentDictionary() -> CFTypeRef;
}

extern "C" {
    /// libsystem_sandbox: nonzero when `pid` runs under an App Sandbox or
    /// seatbelt profile (operation NULL with SANDBOX_FILTER_NONE).
    fn sandbox_check(pid: i32, operation: *const std::ffi::c_char, filter: i32, ...) -> i32;
}

#[link(name = "CoreFoundation", kind = "framework")]
extern "C" {
    fn CFRelease(value: CFTypeRef);
    fn CFEqual(left: CFTypeRef, right: CFTypeRef) -> u8;
    fn CFGetTypeID(value: CFTypeRef) -> usize;
}

/// The permission state of the current process.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AccessState {
    /// Accessibility (inspect and set elements).
    pub accessibility: bool,
    /// Posting keyboard events to other processes.
    pub post_events: bool,
    /// The process runs inside a sandbox profile, such as a coding agent's
    /// command sandbox, where macOS withholds both permissions regardless of
    /// the user's grant.
    pub sandboxed: bool,
}

/// Whether the current process runs under a sandbox profile.
pub fn sandboxed() -> bool {
    // SAFETY: queries the sandbox state of this process; no operation name.
    unsafe { sandbox_check(std::process::id() as i32, std::ptr::null(), 0) != 0 }
}

/// Diagnostic for missing event-posting permission (`--input keys`).
fn key_permission_error() -> FillError {
    if sandboxed() {
        return permission_error();
    }
    fail_with(
        Reason::Permission,
        "agentenv may not post key events, which --input keys needs; run 'agentenv credential fill --setup' and allow agentenv in System Settings, or use --input value",
    )
}

/// Diagnostic for a missing permission, naming the sandbox when one applies.
fn permission_error() -> FillError {
    if sandboxed() {
        return fail_with(
            Reason::Permission,
            "agentenv is running inside a sandbox (such as a coding agent's command sandbox), where macOS withholds Accessibility; run this command outside the sandbox, for example by requesting the host's escalated permission for it",
        );
    }
    fail(Reason::Permission)
}

/// Diagnostic for a re-executed command that macOS still attributes to its
/// launcher, where checking or using permissions would exercise the
/// launcher's grants instead of agentenv's.
pub fn responsibility_refused() -> FillError {
    if sandboxed() {
        return permission_error();
    }
    fail_with(
        Reason::Permission,
        "macOS kept attributing agentenv to the application that launched it, so agentenv cannot check or use its own Accessibility permission; run the command from another launcher, such as Terminal",
    )
}

/// Whether the login session's screen is locked. While it is, applications
/// expose no windows to accessibility: `AXWindows` returns the application
/// element itself, so a search can never succeed.
pub fn screen_locked() -> bool {
    // SAFETY: the dictionary is owned (create rule) and released once.
    unsafe {
        let session = CGSessionCopyCurrentDictionary();
        if session.is_null() {
            return false;
        }
        let session =
            core_foundation::dictionary::CFDictionary::<CFString, CFType>::wrap_under_create_rule(
                session.cast(),
            );
        session
            .find(CFString::from_static_string("CGSSessionScreenIsLocked"))
            .and_then(|value| value.downcast::<CFBoolean>())
            .is_some_and(bool::from)
    }
}

/// Reports the current process's permission without prompting.
pub fn access_state() -> AccessState {
    // SAFETY: both functions take no arguments and only query TCC.
    unsafe {
        AccessState {
            accessibility: AXIsProcessTrusted() != 0,
            post_events: CGPreflightPostEventAccess(),
            sandboxed: sandboxed(),
        }
    }
}

/// Asks macOS to list this process for the missing permissions and returns
/// the resulting state, or `None` when a latched cancellation signal arrived
/// before or during the checks and requests. Each check or request is
/// followed by a latch check, so no request starts after a signal has been
/// recorded. The user grants access in System Settings; a grant
/// takes effect for later processes.
pub fn request_access() -> Option<AccessState> {
    if crate::cancel::signal_received().is_some() {
        return None;
    }
    let key = CFString::from_static_string("AXTrustedCheckOptionPrompt");
    let options = core_foundation::dictionary::CFDictionary::from_CFType_pairs(&[(
        key.as_CFType(),
        CFBoolean::true_value().as_CFType(),
    )]);
    // SAFETY: `options` is a valid CFDictionary for the duration of the call.
    let accessibility = unsafe { AXIsProcessTrustedWithOptions(options.as_CFTypeRef()) != 0 };
    if crate::cancel::signal_received().is_some() {
        return None;
    }
    // SAFETY: takes no arguments and only queries TCC.
    let mut post_events = unsafe { CGPreflightPostEventAccess() };
    if crate::cancel::signal_received().is_some() {
        return None;
    }
    if !post_events {
        // SAFETY: takes no arguments; may show a system prompt.
        post_events = unsafe { CGRequestPostEventAccess() };
        if crate::cancel::signal_received().is_some() {
            return None;
        }
    }
    Some(AccessState {
        accessibility,
        post_events,
        sandboxed: sandboxed(),
    })
}

fn fail(reason: Reason) -> FillError {
    FillError::new(
        reason,
        match reason {
            Reason::Permission => "agentenv does not have macOS Accessibility permission; run 'agentenv credential fill --setup' and enable agentenv under System Settings > Privacy & Security > Accessibility",
            Reason::TargetAbsent => "no matching text input was found; check --element-label, --element-role, and --window-title against the application's accessibility tree",
            Reason::TargetAmbiguous => "more than one text input matches; narrow the target with --element-label, --element-role, or --window-title",
            Reason::TargetChanged => "the target process or element changed between preparation and delivery; nothing was changed",
            Reason::TargetDisabled => "the target text input is disabled",
            Reason::TargetReadonly => "the target text input is not writable",
            Reason::TargetHidden => "the target text input has no visible size",
            Reason::TargetUnfillable => "the target is not a text field, secure text field, or text area",
            _ => "macOS desktop input is unavailable in this session",
        },
    )
}

fn fail_with(reason: Reason, message: &str) -> FillError {
    FillError::new(reason, message)
}

/// An owned accessibility element. Accessibility element references are
/// CoreFoundation objects; retain and release are thread-safe, and the
/// Accessibility API accepts calls from any thread.
struct Element(AXUIElementRef);

// SAFETY: see the type documentation; the reference is owned (+1) and only
// released once in `Drop`.
unsafe impl Send for Element {}

impl Drop for Element {
    fn drop(&mut self) {
        // SAFETY: the reference was obtained under the create or copy rule.
        unsafe { CFRelease(self.0) }
    }
}

impl Element {
    fn application(pid: i32) -> Self {
        // SAFETY: returns a new reference for any pid; validity is checked
        // by the first attribute call.
        Self(unsafe { AXUIElementCreateApplication(pid) })
    }

    fn same(&self, other: &Element) -> bool {
        // SAFETY: both references are live.
        unsafe { CFEqual(self.0, other.0) != 0 }
    }

    fn pid(&self) -> Option<i32> {
        let mut pid = 0;
        // SAFETY: `pid` is a valid out pointer.
        (unsafe { AXUIElementGetPid(self.0, &mut pid) } == AX_SUCCESS).then_some(pid)
    }

    /// Copies an attribute. `Err` carries the AX error; a missing attribute
    /// or value is `Ok(None)`.
    fn copy(&self, attribute: &str) -> Result<Option<CFType>, AXError> {
        let name = CFString::new(attribute);
        let mut value: CFTypeRef = std::ptr::null();
        // SAFETY: valid element, attribute name, and out pointer; a returned
        // value follows the copy rule and is wrapped once.
        let error = unsafe {
            AXUIElementCopyAttributeValue(self.0, name.as_concrete_TypeRef(), &mut value)
        };
        if error != AX_SUCCESS {
            return if value.is_null() && is_missing(error) {
                Ok(None)
            } else {
                Err(error)
            };
        }
        Ok((!value.is_null()).then(|| unsafe { CFType::wrap_under_create_rule(value) }))
    }

    fn string(&self, attribute: &str) -> Result<Option<String>, AXError> {
        Ok(self
            .copy(attribute)?
            .and_then(|value| value.downcast::<CFString>().map(|text| text.to_string())))
    }

    fn boolean(&self, attribute: &str) -> Result<Option<bool>, AXError> {
        Ok(self
            .copy(attribute)?
            .and_then(|value| value.downcast::<CFBoolean>().map(bool::from)))
    }

    fn number(&self, attribute: &str) -> Result<Option<i64>, AXError> {
        Ok(self.copy(attribute)?.and_then(|value| {
            value
                .downcast::<CFNumber>()
                .and_then(|number| number.to_i64())
        }))
    }

    fn element(&self, attribute: &str) -> Result<Option<Element>, AXError> {
        Ok(self.copy(attribute)?.and_then(into_element))
    }

    fn elements(&self, attribute: &str) -> Result<Vec<Element>, AXError> {
        let Some(value) = self.copy(attribute)? else {
            return Ok(Vec::new());
        };
        let Some(array) = value.downcast::<core_foundation::array::CFArray>() else {
            return Ok(Vec::new());
        };
        Ok(array
            .iter()
            // SAFETY: array items are live CF objects; the get rule retains.
            .filter_map(|item| into_element(unsafe { CFType::wrap_under_get_rule(*item) }))
            .collect())
    }

    fn size(&self) -> Result<Option<CgSize>, AXError> {
        let Some(value) = self.copy("AXSize")? else {
            return Ok(None);
        };
        let raw = value.as_CFTypeRef();
        let mut size = CgSize::default();
        // SAFETY: `raw` is live; the type is checked before the typed read.
        Ok(unsafe {
            (CFGetTypeID(raw) == AXValueGetTypeID()
                && AXValueGetType(raw) == AX_VALUE_CG_SIZE
                && AXValueGetValue(raw, AX_VALUE_CG_SIZE, (&mut size as *mut CgSize).cast()) != 0)
                .then_some(size)
        })
    }

    fn settable(&self, attribute: &str) -> Result<bool, AXError> {
        let name = CFString::new(attribute);
        let mut settable = 0;
        // SAFETY: valid element, attribute name, and out pointer.
        let error = unsafe {
            AXUIElementIsAttributeSettable(self.0, name.as_concrete_TypeRef(), &mut settable)
        };
        match error {
            AX_SUCCESS => Ok(settable != 0),
            error if is_missing(error) => Ok(false),
            error => Err(error),
        }
    }

    fn set(&self, attribute: &str, value: CFTypeRef) -> AXError {
        let name = CFString::new(attribute);
        // SAFETY: valid element, attribute name, and CF value.
        unsafe { AXUIElementSetAttributeValue(self.0, name.as_concrete_TypeRef(), value) }
    }
}

fn is_missing(error: AXError) -> bool {
    // kAXErrorAttributeUnsupported, kAXErrorNoValue.
    matches!(error, -25205 | -25212)
}

fn into_element(value: CFType) -> Option<Element> {
    let raw = value.as_CFTypeRef();
    // SAFETY: `raw` is live; ownership moves from `value` to the element.
    unsafe {
        if CFGetTypeID(raw) != AXUIElementGetTypeID() {
            return None;
        }
        std::mem::forget(value);
        Some(Element(raw))
    }
}

/// Maps an AX error from the application element to a reason.
fn application_error(error: AXError) -> FillError {
    if error == AX_ERROR_API_DISABLED {
        return permission_error();
    }
    fail_with(
        Reason::TargetAbsent,
        "the target application is not running or does not answer accessibility requests",
    )
}

/// An accessibility request failed while searching, so the search cannot
/// establish that its match is the only one.
fn incomplete_search(error: AXError) -> FillError {
    if error == AX_ERROR_API_DISABLED {
        return permission_error();
    }
    fail_with(
        Reason::TargetAmbiguous,
        "an accessibility request failed during the search, so a unique target could not be established; nothing was changed",
    )
}

/// An accessibility request failed while checking the target's state.
fn unreadable_target(error: AXError) -> FillError {
    if error == AX_ERROR_API_DISABLED {
        return permission_error();
    }
    fail_with(
        Reason::TargetUnfillable,
        "the target's accessibility state could not be read; nothing was changed",
    )
}

/// The operation budget seen by accessibility work: the deadline, and the
/// flag the backend raises when the operation is abandoned.
struct Budget<'a> {
    deadline: &'a Deadline,
    abandon: &'a AtomicBool,
}

impl Budget<'_> {
    /// Fails once the operation is abandoned or out of time, and otherwise
    /// bounds the next accessibility calls by the remaining time.
    fn check(&self) -> Result<(), FillError> {
        if crate::cancel::signal_received().is_some() {
            return Err(fail_with(
                Reason::Cancelled,
                "the operation was cancelled before delivery; nothing was changed",
            ));
        }
        if self.abandon.load(Ordering::SeqCst) || self.deadline.expired() {
            return Err(fail_with(
                Reason::Timeout,
                "the deadline expired while inspecting the target; nothing was changed",
            ));
        }
        set_messaging_timeout(self.deadline);
        Ok(())
    }
}

fn set_messaging_timeout(deadline: &Deadline) {
    let seconds = deadline
        .remaining()
        .min(MESSAGING_TIMEOUT)
        .as_secs_f32()
        .max(0.01);
    // SAFETY: the system-wide element sets the process-wide timeout.
    unsafe {
        let system = AXUIElementCreateSystemWide();
        AXUIElementSetMessagingTimeout(system, seconds);
        CFRelease(system);
    }
}

fn resolve_pid(process: &DesktopProcess) -> Result<i32, FillError> {
    match process {
        DesktopProcess::Pid(pid) => i32::try_from(*pid)
            .map_err(|_| fail_with(Reason::TargetAbsent, "the process id is out of range")),
        DesktopProcess::BundleId(identifier) => {
            let name = objc2_foundation::NSString::from_str(identifier);
            let running =
                objc2_app_kit::NSRunningApplication::runningApplicationsWithBundleIdentifier(&name);
            let pids: Vec<i32> = running
                .iter()
                .filter(|application| !application.isTerminated())
                .map(|application| application.processIdentifier())
                .filter(|pid| *pid > 0)
                .collect();
            match pids.as_slice() {
                [pid] => Ok(*pid),
                [] => Err(fail_with(
                    Reason::TargetAbsent,
                    "no running application has the given bundle identifier",
                )),
                _ => Err(fail_with(
                    Reason::TargetAmbiguous,
                    "several running applications have the given bundle identifier; pass --expect-pid",
                )),
            }
        }
    }
}

/// The element and process a target named when last inspected.
struct Located {
    pid: i32,
    element: Element,
}

type Role = (Option<String>, Option<String>);

fn role_of(element: &Element) -> Result<Role, AXError> {
    Ok((element.string("AXRole")?, element.string("AXSubrole")?))
}

/// The role class of a text input, or `None` for any other element.
fn text_input_role(role: Option<&str>, subrole: Option<&str>) -> Option<DesktopRole> {
    match (role?, subrole) {
        ("AXTextField", Some("AXSecureTextField")) => Some(DesktopRole::SecureTextField),
        ("AXTextField" | "AXComboBox", _) => Some(DesktopRole::TextField),
        ("AXTextArea", _) => Some(DesktopRole::TextArea),
        _ => None,
    }
}

/// Whether one of the element's labels equals `label`. Reads the value of a
/// static-text title element only; never the value of a text input.
fn has_label(element: &Element, label: &str) -> Result<bool, AXError> {
    for attribute in [
        "AXTitle",
        "AXDescription",
        "AXPlaceholderValue",
        "AXIdentifier",
    ] {
        if element.string(attribute)?.as_deref() == Some(label) {
            return Ok(true);
        }
    }
    let Some(title) = element.element("AXTitleUIElement")? else {
        return Ok(false);
    };
    let text = if title.string("AXRole")?.as_deref() == Some("AXStaticText") {
        title.string("AXValue")?
    } else {
        title.string("AXTitle")?
    };
    Ok(text.as_deref() == Some(label))
}

fn search(
    application: &Element,
    target: &DesktopTarget,
    budget: &Budget<'_>,
) -> Result<Element, FillError> {
    let windows = application
        .elements("AXWindows")
        .map_err(application_error)?;
    let mut stack = Vec::new();
    for window in windows {
        budget.check()?;
        let selected = match &target.window_title {
            Some(title) => {
                window
                    .string("AXTitle")
                    .map_err(incomplete_search)?
                    .as_deref()
                    == Some(title.as_str())
            }
            None => true,
        };
        if selected {
            stack.push(window);
        }
    }
    if stack.is_empty() {
        return Err(fail_with(
            Reason::TargetAbsent,
            "the application has no matching window on this desktop",
        ));
    }
    let mut visited = 0usize;
    let mut found: Option<Element> = None;
    while let Some(element) = stack.pop() {
        budget.check()?;
        visited += 1;
        if visited > SEARCH_LIMIT {
            return Err(fail_with(
                Reason::TargetAmbiguous,
                "the search stopped before covering the whole window; narrow it with --window-title",
            ));
        }
        let (role, subrole) = role_of(&element).map_err(incomplete_search)?;
        if let Some(class) = text_input_role(role.as_deref(), subrole.as_deref()) {
            let role_matches = target.role.is_none_or(|wanted| wanted == class);
            let label_matches = match target.label.as_deref() {
                Some(label) => has_label(&element, label).map_err(incomplete_search)?,
                None => true,
            };
            if role_matches && label_matches {
                if found.is_some() {
                    return Err(fail(Reason::TargetAmbiguous));
                }
                found = Some(element);
            }
            // A text input's children are its own rendering; never a target.
            continue;
        }
        let mut children = element.elements("AXChildren").map_err(incomplete_search)?;
        children.reverse();
        stack.extend(children);
    }
    found.ok_or_else(|| fail(Reason::TargetAbsent))
}

fn validate(element: &Element, pid: i32, budget: &Budget<'_>) -> Result<(), FillError> {
    budget.check()?;
    if element.pid() != Some(pid) {
        return Err(fail_with(
            Reason::TargetUnfillable,
            "the target element belongs to another process",
        ));
    }
    let (role, subrole) = role_of(element).map_err(unreadable_target)?;
    if text_input_role(role.as_deref(), subrole.as_deref()).is_none() {
        return Err(fail(Reason::TargetUnfillable));
    }
    budget.check()?;
    if element.boolean("AXEnabled").map_err(unreadable_target)? == Some(false) {
        return Err(fail(Reason::TargetDisabled));
    }
    if !element.settable("AXValue").map_err(unreadable_target)? {
        return Err(fail(Reason::TargetReadonly));
    }
    budget.check()?;
    if element
        .size()
        .map_err(unreadable_target)?
        .is_some_and(|size| size.width <= 0.0 || size.height <= 0.0)
    {
        return Err(fail(Reason::TargetHidden));
    }
    Ok(())
}

/// Resolves the process and element a target names, and checks that the
/// element can take a value. Metadata only.
fn locate(target: &DesktopTarget, budget: &Budget<'_>) -> Result<Located, FillError> {
    // SAFETY: takes no arguments and only queries TCC.
    if unsafe { AXIsProcessTrusted() } == 0 {
        return Err(permission_error());
    }
    budget.check()?;
    if screen_locked() {
        return Err(fail_with(
            Reason::BackendUnavailable,
            "the screen is locked, so applications expose no windows to accessibility; unlock it and run again; nothing was changed",
        ));
    }
    let pid = resolve_pid(&target.process)?;
    let application = Element::application(pid);
    let element = if target.searches() {
        search(&application, target, budget)?
    } else {
        application
            .element("AXFocusedUIElement")
            .map_err(application_error)?
            .ok_or_else(|| {
                fail_with(
                    Reason::TargetUnfillable,
                    "the application has no focused element",
                )
            })?
    };
    validate(&element, pid, budget)?;
    Ok(Located { pid, element })
}

/// Whether the process's focused element is still the target.
fn holds_focus(located: &Located) -> bool {
    Element::application(located.pid)
        .element("AXFocusedUIElement")
        .ok()
        .flatten()
        .is_some_and(|focused| focused.same(&located.element))
}

/// Moves keyboard focus to the element and selects its existing content so
/// typed text replaces it. Changes focus and selection, never content. Each
/// accessibility request is preceded by a cancellation and deadline check
/// and bounded by the remaining time.
fn focus_and_select(located: &Located, delivery: &Delivery) -> Result<(), FillError> {
    let step = || {
        delivery.check()?;
        set_messaging_timeout(delivery.deadline());
        Ok::<(), FillError>(())
    };
    let changed = || {
        fail_with(
            Reason::TargetChanged,
            "keyboard focus could not be moved to the target; nothing was changed",
        )
    };
    step()?;
    if located
        .element
        .set("AXFocused", CFBoolean::true_value().as_CFTypeRef())
        != AX_SUCCESS
    {
        return Err(changed());
    }
    step()?;
    if !holds_focus(located) {
        return Err(changed());
    }
    step()?;
    let length = located
        .element
        .number("AXNumberOfCharacters")
        .map_err(unreadable_target)?
        .ok_or_else(|| {
            fail_with(
                Reason::TargetUnfillable,
                "the target does not report its length, so existing content cannot be replaced; use --input value",
            )
        })?;
    let range = CfRange {
        location: 0,
        length: length.try_into().unwrap_or(isize::MAX),
    };
    // SAFETY: `range` matches kAXValueCFRangeType; the result is owned.
    let value = unsafe { AXValueCreate(AX_VALUE_CF_RANGE, (&range as *const CfRange).cast()) };
    if value.is_null() {
        return Err(fail(Reason::TargetUnfillable));
    }
    // SAFETY: `value` is a new reference and released once.
    let value = unsafe { CFType::wrap_under_create_rule(value) };
    step()?;
    if located
        .element
        .set("AXSelectedTextRange", value.as_CFTypeRef())
        != AX_SUCCESS
    {
        return Err(fail_with(
            Reason::TargetUnfillable,
            "existing content of the target could not be selected; use --input value",
        ));
    }
    Ok(())
}

fn modifiers_held() -> bool {
    // SAFETY: reads the combined session's modifier state.
    unsafe { CGEventSourceFlagsState(EVENT_SOURCE_COMBINED_SESSION) & MODIFIER_FLAGS != 0 }
}

/// Posts one chunk as a key-down and key-up pair with the chunk as their
/// Unicode string. Returns false when an event could not be created.
fn post_chunk(pid: i32, chunk: &[u16]) -> bool {
    // SAFETY: every created object is released once; `chunk` outlives the
    // calls that read it, and CGEventKeyboardSetUnicodeString copies it.
    unsafe {
        let source = CGEventSourceCreate(EVENT_SOURCE_PRIVATE);
        if source.is_null() {
            return false;
        }
        let mut posted = true;
        for down in [true, false] {
            let event = CGEventCreateKeyboardEvent(source, 0, down);
            if event.is_null() {
                posted = false;
                break;
            }
            CGEventKeyboardSetUnicodeString(event, chunk.len(), chunk.as_ptr());
            CGEventPostToPid(pid, event);
            CFRelease(event);
        }
        CFRelease(source);
        posted
    }
}

/// Encodes the value as UTF-16 into a zeroizing buffer allocated once: the
/// UTF-8 length bounds the UTF-16 length, so encoding never reallocates and
/// leaves no stale copy behind.
fn utf16(value: &str) -> Zeroizing<Vec<u16>> {
    let mut units = Zeroizing::new(Vec::with_capacity(value.len()));
    units.extend(value.encode_utf16());
    units
}

/// Splits UTF-16 text into chunks of at most [`KEY_CHUNK`] units without
/// separating a surrogate pair.
fn chunks(units: &[u16]) -> Vec<&[u16]> {
    let mut result = Vec::new();
    let mut start = 0;
    while start < units.len() {
        let mut end = (start + KEY_CHUNK).min(units.len());
        if end < units.len() && (0xD800..0xDC00).contains(&units[end - 1]) {
            end -= 1;
        }
        result.push(&units[start..end]);
        start = end;
    }
    result
}

pub struct DesktopBackend {
    target: DesktopTarget,
    username: Option<super::Username>,
    prepared_user: Option<Located>,
    policy: Option<super::FillPolicy>,
    prepared: Option<Located>,
    abandon: Arc<AtomicBool>,
    inspection: Option<JoinHandle<()>>,
}

impl DesktopBackend {
    pub fn new(target: DesktopTarget) -> Self {
        Self {
            target,
            prepared: None,
            prepared_user: None,
            username: None,
            policy: None,
            abandon: Arc::new(AtomicBool::new(false)),
            inspection: None,
        }
    }

    pub fn with_username(mut self, username: Option<super::Username>) -> Self {
        self.username = username;
        self
    }

    fn user_target(&self, user: &super::Username) -> DesktopTarget {
        DesktopTarget {
            role: Some(DesktopRole::TextField),
            label: Some(user.field.clone()),
            input: DesktopInput::Value,
            ..self.target.clone()
        }
    }

    async fn locate_allowed(
        &mut self,
        target: DesktopTarget,
        deadline: Deadline,
        previous: Option<Located>,
    ) -> Result<Located, FillError> {
        let policy = self.policy.clone();
        self.inspect(deadline, move |budget| {
            let current = locate(&target, budget)?;
            if let Some(policy) = policy {
                let bundle =
                    objc2_app_kit::NSRunningApplication::runningApplicationWithProcessIdentifier(
                        current.pid,
                    )
                    .and_then(|app| app.bundleIdentifier())
                    .ok_or_else(super::destination_denied)?;
                if !policy.allows_app(&bundle.to_string()) {
                    return Err(super::destination_denied());
                }
            }
            if previous
                .is_some_and(|old| current.pid != old.pid || !current.element.same(&old.element))
            {
                return Err(fail(Reason::TargetChanged));
            }
            Ok(current)
        })
        .await
    }

    /// Runs read-only inspection on a blocking thread. A dropped waiter
    /// leaves the thread to stop at its next budget check, which fails once
    /// the deadline passes or the backend is released.
    async fn inspect<T: Send + 'static>(
        &mut self,
        deadline: Deadline,
        work: impl FnOnce(&Budget<'_>) -> Result<T, FillError> + Send + 'static,
    ) -> Result<T, FillError> {
        let (reply, response) = oneshot::channel();
        let abandon = Arc::clone(&self.abandon);
        self.inspection = Some(tokio::task::spawn_blocking(move || {
            let budget = Budget {
                deadline: &deadline,
                abandon: &abandon,
            };
            let _ = reply.send(work(&budget));
        }));
        response
            .await
            .map_err(|_| fail(Reason::BackendUnavailable))?
    }
}

impl Backend for DesktopBackend {
    fn restrict(&mut self, policy: &super::FillPolicy) -> Result<(), FillError> {
        if policy.bundle_ids.is_empty()
            || matches!(&self.target.process, DesktopProcess::BundleId(id) if !policy.allows_app(id))
        {
            return Err(super::destination_denied());
        }
        self.policy = Some(policy.clone());
        Ok(())
    }

    fn name(&self) -> &'static str {
        "desktop"
    }

    async fn prepare(&mut self, deadline: &Deadline) -> Result<(), FillError> {
        if self.target.input == DesktopInput::Keys && !access_state().post_events {
            return Err(key_permission_error());
        }
        let located = self
            .locate_allowed(self.target.clone(), *deadline, None)
            .await?;
        if let Some(user) = &self.username {
            let other = self
                .locate_allowed(self.user_target(user), *deadline, None)
                .await?;
            if other.pid != located.pid || other.element.same(&located.element) {
                return Err(fail(Reason::TargetAmbiguous));
            }
            self.prepared_user = Some(other);
        }
        self.prepared = Some(located);
        Ok(())
    }

    async fn deliver(&mut self, delivery: &Delivery) -> Result<Effect, FillError> {
        let prepared = self
            .prepared
            .take()
            .ok_or_else(|| fail(Reason::BackendUnavailable))?;
        let deadline = delivery.deadline();
        let mut located = self
            .locate_allowed(self.target.clone(), *deadline, Some(prepared))
            .await?;
        if let Some(user) = self.username.clone() {
            let previous = self
                .prepared_user
                .take()
                .ok_or_else(|| fail(Reason::TargetChanged))?;
            let field = self
                .locate_allowed(self.user_target(&user), *deadline, Some(previous))
                .await?;
            set_messaging_timeout(deadline);
            {
                let value = CFString::new(&user.text);
                delivery.begin_mutation()?;
                if field.element.set("AXValue", value.as_CFTypeRef()) != AX_SUCCESS {
                    return Err(FillError::uncertain(
                        Reason::DeliveryFailed,
                        "the application rejected the username",
                    ));
                }
            }
            located = self
                .locate_allowed(self.target.clone(), *deadline, Some(located))
                .await?;
        }
        match self.target.input {
            DesktopInput::Value => {
                delivery.check()?;
                set_messaging_timeout(deadline);
                // After the gate only the CFString copy precedes the setter,
                // which is bounded by the remaining time.
                let accepted = {
                    let value = CFString::new(delivery.begin_mutation()?.as_str());
                    located.element.set("AXValue", value.as_CFTypeRef()) == AX_SUCCESS
                };
                if !accepted {
                    // A setter cut short by cancellation or the deadline
                    // reports that cause.
                    delivery.check()?;
                    return Err(FillError::uncertain(
                        Reason::DeliveryFailed,
                        "the application rejected the value; inspect the field before retrying",
                    ));
                }
                // A signal or expiry during the synchronous setter is
                // reported before success, independent of task scheduling.
                delivery.check()?;
                Ok(if self.username.is_some() {
                    Effect::FieldsFilled
                } else {
                    Effect::FieldFilled
                })
            }
            DesktopInput::Keys => {
                // Focus and selection change on the owning operation, never
                // in abandonable inspection, and send no content.
                focus_and_select(&located, delivery)?;
                if modifiers_held() {
                    return Err(fail_with(
                        Reason::TargetUnfillable,
                        "release modifier keys and run again; nothing was changed",
                    ));
                }
                delivery.check()?;
                set_messaging_timeout(deadline);
                if !holds_focus(&located) {
                    return Err(fail(Reason::TargetChanged));
                }
                // The gate rechecks cancellation and the deadline after the
                // focus reply, immediately before the first post.
                let units = utf16(delivery.begin_mutation()?.as_str());
                for (index, chunk) in chunks(&units).into_iter().enumerate() {
                    // Before every later chunk: stop on cancellation or
                    // expiry, bound the focus request by the remaining time,
                    // and check again after its reply. The window between
                    // the last check and event dispatch remains.
                    if index > 0 {
                        delivery.check()?;
                        set_messaging_timeout(deadline);
                        if !holds_focus(&located) {
                            return Err(FillError::uncertain(
                                Reason::TargetChanged,
                                "keyboard focus left the target while typing; part of the value may have been typed",
                            ));
                        }
                        delivery.check()?;
                    }
                    if !post_chunk(located.pid, chunk) {
                        return Err(FillError::uncertain(
                            Reason::DeliveryFailed,
                            "a key event could not be created; inspect the field before retrying",
                        ));
                    }
                    tokio::time::sleep(KEY_PACING).await;
                }
                drop(units);
                tokio::time::sleep(KEY_SETTLE).await;
                Ok(Effect::InputSent)
            }
        }
    }

    async fn release(&mut self, grace: &Deadline) -> Result<(), FillError> {
        self.prepared = None;
        self.abandon.store(true, Ordering::SeqCst);
        if let Some(inspection) = self.inspection.take() {
            if tokio::time::timeout(grace.remaining(), inspection)
                .await
                .is_err()
            {
                return Err(fail_with(
                    Reason::CleanupUnconfirmed,
                    "an accessibility inspection did not stop within the cleanup deadline",
                ));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn utf16_buffer_is_allocated_once() {
        for text in ["plain", " 密码🔑 ", "🔑🔑🔑", "\u{e9}t\u{e9}"] {
            let units = utf16(text);
            assert_eq!(units.as_slice(), text.encode_utf16().collect::<Vec<_>>());
            assert_eq!(units.capacity(), text.len(), "no reallocation for {text:?}");
        }
    }

    #[test]
    fn chunks_never_split_a_surrogate_pair() {
        let text: Vec<u16> = "abcdefghijklmno🔑pqrs".encode_utf16().collect();
        let parts = chunks(&text);
        assert_eq!(parts.concat(), text);
        for part in &parts {
            assert!(part.len() <= KEY_CHUNK);
            assert!(!(0xD800..0xDC00).contains(part.last().expect("non-empty chunk")));
        }
        assert_eq!(parts[0].len(), 15, "the pair moves to the next chunk");
    }

    #[test]
    fn text_input_roles_are_classified() {
        assert_eq!(
            text_input_role(Some("AXTextField"), Some("AXSecureTextField")),
            Some(DesktopRole::SecureTextField)
        );
        assert_eq!(
            text_input_role(Some("AXTextField"), None),
            Some(DesktopRole::TextField)
        );
        assert_eq!(
            text_input_role(Some("AXTextArea"), None),
            Some(DesktopRole::TextArea)
        );
        assert_eq!(text_input_role(Some("AXButton"), None), None);
    }
}
