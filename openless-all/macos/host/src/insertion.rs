use crate::types::{InsertStatus, PasteShortcut};

pub(crate) use openless_desktop_host::insertion::clipboard_delivery;

pub(crate) use openless_desktop_host::insertion::material_delivery;

#[path = "insertion/owned_clipboard.rs"]
pub(crate) mod owned_clipboard;

pub fn copy_text_to_clipboard(text: &str) -> Result<(), String> {
    copy_text_to_clipboard_guarded(text, || true)
        .map(|_| ())
        .map_err(|error| {
            log::warn!("[insertion] clipboard write failed: {error}");
            "clipboard write failed".to_string()
        })
}

pub(crate) fn clipboard_sequence() -> Option<u64> {
    {
        unsafe {
            use objc2::{
                msg_send,
                runtime::{AnyClass, AnyObject},
            };
            let cls = AnyClass::get("NSPasteboard")?;
            let board: *mut AnyObject = msg_send![cls, generalPasteboard];
            if board.is_null() {
                return None;
            }
            let count: isize = msg_send![board, changeCount];
            u64::try_from(count).ok()
        }
    }
}

pub struct TextInserter;

impl TextInserter {
    pub(crate) fn insert_materials(
        &self,
        parts: &[openless_core::dictation_references::DeliveryPart],
        restore: bool,
        shortcut: PasteShortcut,
        target: impl material_delivery::MaterialTarget,
    ) -> InsertStatus {
        let Ok(mut clipboard) = NativeClipboardDelivery::new(shortcut) else {
            return InsertStatus::Failed;
        };
        material_delivery::deliver(&mut clipboard, parts, restore, target)
    }
    pub fn new() -> Self {
        Self
    }

    #[allow(dead_code)]
    pub(crate) fn insert_confirmed(
        &self,
        text: &str,
        restore: bool,
        shortcut: PasteShortcut,
        confirm: impl FnOnce() -> bool,
    ) -> InsertStatus {
        let mut clipboard = match NativeClipboardDelivery::new(shortcut) {
            Ok(clipboard) => clipboard,
            Err(error) => {
                log::warn!("clipboard preparation failed: {error}");
                return InsertStatus::Failed;
            }
        };
        clipboard_delivery::insert_with_confirmation(
            &mut clipboard,
            text,
            restore,
            None,
            || true,
            Some(confirm),
        )
    }

    pub(crate) fn insert_selection_guarded(
        &self,
        text: &str,
        expected_clipboard: Option<u64>,
        still_current: impl FnMut() -> bool,
        confirm: impl FnOnce() -> bool,
    ) -> InsertStatus {
        let mut clipboard = match NativeClipboardDelivery::new(PasteShortcut::CtrlV) {
            Ok(clipboard) => clipboard,
            Err(_) => return InsertStatus::Failed,
        };
        clipboard_delivery::insert_with_confirmation(
            &mut clipboard,
            text,
            false,
            expected_clipboard,
            still_current,
            Some(confirm),
        )
    }

    pub(crate) fn insert_guarded(
        &self,
        text: &str,
        restore: bool,
        shortcut: PasteShortcut,
        expected_clipboard: Option<u64>,
        still_current: impl FnMut() -> bool,
    ) -> InsertStatus {
        let mut clipboard = match NativeClipboardDelivery::new(shortcut) {
            Ok(clipboard) => clipboard,
            Err(error) => {
                log::warn!("clipboard preparation failed: {error}");
                return InsertStatus::Failed;
            }
        };
        clipboard_delivery::insert_with(
            &mut clipboard,
            text,
            restore,
            expected_clipboard,
            still_current,
        )
    }

    #[allow(dead_code)]
    pub fn insert(
        &self,
        text: &str,
        restore_clipboard_after_paste: bool,
        _paste_shortcut: PasteShortcut,
    ) -> InsertStatus {
        if text.is_empty() {
            return InsertStatus::CopiedFallback;
        }
        self.insert_guarded(
            text,
            restore_clipboard_after_paste,
            _paste_shortcut,
            None,
            || true,
        )
    }

    pub fn copy_fallback(&self, text: &str) -> InsertStatus {
        if text.is_empty() {
            return InsertStatus::CopiedFallback;
        }
        if copy_text_to_clipboard(text).is_ok() {
            InsertStatus::CopiedFallback
        } else {
            InsertStatus::Failed
        }
    }
}

impl Default for TextInserter {
    fn default() -> Self {
        Self::new()
    }
}

struct PendingRestore {
    generation: u64,
    receipt: owned_clipboard::Receipt,
    snapshot: owned_clipboard::PasteboardSnapshot,
}

static PENDING_RESTORE: parking_lot::Mutex<Option<PendingRestore>> =
    parking_lot::Mutex::new(None);
static NEXT_RESTORE_GENERATION: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(1);

const DEFERRED_RESTORE_DELAY: std::time::Duration = std::time::Duration::from_millis(180);
const MATERIAL_CONSUMPTION_DELAY: std::time::Duration = std::time::Duration::from_millis(200);
const SECURE_INPUT_RETRY_COUNT: usize = 3;
const SECURE_INPUT_RETRY_DELAY: std::time::Duration = std::time::Duration::from_millis(40);

fn take_pending_restore_if_owned() -> Option<owned_clipboard::PasteboardSnapshot> {
    let pending = PENDING_RESTORE.lock().take()?;
    if owned_clipboard::owns(&pending.receipt) {
        Some(pending.snapshot)
    } else {
        None
    }
}

fn cancel_pending_restore_state() {
    PENDING_RESTORE.lock().take();
}

fn schedule_restore_worker(
    receipt: owned_clipboard::Receipt,
    snapshot: owned_clipboard::PasteboardSnapshot,
) {
    let generation = NEXT_RESTORE_GENERATION.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    *PENDING_RESTORE.lock() = Some(PendingRestore {
        generation,
        receipt,
        snapshot,
    });
    if let Err(error) = std::thread::Builder::new()
        .name("openless-clipboard-restore".into())
        .spawn(move || {
            std::thread::sleep(DEFERRED_RESTORE_DELAY);
            let _delivery = clipboard_delivery::lock();
            let pending = {
                let mut slot = PENDING_RESTORE.lock();
                if slot
                    .as_ref()
                    .is_some_and(|pending| pending.generation == generation)
                {
                    slot.take()
                } else {
                    None
                }
            };
            let Some(pending) = pending else {
                return;
            };
            if !owned_clipboard::owns(&pending.receipt) {
                return;
            }
            let own_write = crate::dictation_references::self_write();
            match owned_clipboard::restore_snapshot_if_current(&pending.snapshot, &pending.receipt)
            {
                Ok(true) => own_write.commit_revision(clipboard_sequence()),
                Ok(false) => {}
                Err(error) => {
                    log::warn!("[insertion] deferred clipboard restore failed: {error}");
                }
            }
        })
    {
        log::warn!("[insertion] failed to spawn deferred clipboard restore: {error}");
    }
}

struct NativeClipboardDelivery {
    clipboard: arboard::Clipboard,
    shortcut: PasteShortcut,

    receipt: Option<owned_clipboard::Receipt>,
}

impl material_delivery::MaterialClipboard for NativeClipboardDelivery {
    fn set_image(&mut self, path: &std::path::Path) -> Result<(), String> {
        let own_write = crate::dictation_references::self_write();
        let receipt = owned_clipboard::write_image(path)?;
        own_write.commit_revision(Some(receipt.revision));
        self.receipt = Some(receipt);
        Ok(())
    }
}

impl NativeClipboardDelivery {
    fn new(shortcut: PasteShortcut) -> Result<Self, String> {
        Ok(Self {
            clipboard: arboard::Clipboard::new().map_err(|error| error.to_string())?,
            shortcut,

            receipt: None,
        })
    }
}

impl clipboard_delivery::ClipboardDelivery for NativeClipboardDelivery {
    fn text(&mut self) -> Result<Option<String>, String> {
        match self.clipboard.get_text() {
            Ok(text) => Ok(Some(text)),
            Err(arboard::Error::ContentNotAvailable) => Ok(None),
            Err(error) => Err(error.to_string()),
        }
    }

    fn set_text(&mut self, text: &str) -> Result<(), String> {
        clipboard_delivery::ClipboardDelivery::set_text_if_revision(self, text, None)?
            .then_some(())
            .ok_or_else(|| "clipboard ownership changed".into())
    }
    fn set_text_if_revision(&mut self, text: &str, expected: Option<u64>) -> Result<bool, String> {
        let own_write = crate::dictation_references::self_write();

        {
            let receipt = match owned_clipboard::write_text(text, expected) {
                Ok(receipt) => receipt,
                Err(_) if expected.is_some() && expected != clipboard_sequence() => {
                    return Ok(false)
                }
                Err(error) => return Err(error),
            };
            own_write.commit_revision(Some(receipt.revision));
            self.receipt = Some(receipt);
            Ok(true)
        }
    }

    fn owned_sequence(&self) -> Option<u64> {
        {
            self.receipt.as_ref().map(|r| r.revision)
        }
    }
    fn owns_write(&mut self, revision: Option<u64>) -> bool {
        {
            self.receipt
                .as_ref()
                .is_some_and(|r| Some(r.revision) == revision && owned_clipboard::owns(r))
        }
    }

    fn sequence(&self) -> Option<u64> {
        clipboard_sequence()
    }

    fn paste(&mut self) -> Result<(), clipboard_delivery::DispatchError> {
        let result = {
            let _ = self.shortcut;
            simulate_paste()
        };

        result.map_err(|error| {
            log::warn!("[insertion] simulated paste failed: {error}");
            clipboard_delivery::DispatchError::NotSent
        })
    }

    fn wait_for_consumption(&mut self) {
        std::thread::sleep(MATERIAL_CONSUMPTION_DELAY);
    }

    fn wait_for_confirmation(&mut self) {
        std::thread::sleep(MATERIAL_CONSUMPTION_DELAY);
    }

    fn backup_snapshot(&mut self) -> Result<Option<Box<dyn std::any::Any + Send>>, String> {
        if let Some(snapshot) = take_pending_restore_if_owned() {
            return Ok(Some(Box::new(snapshot)));
        }
        owned_clipboard::backup_snapshot()
            .map(|snapshot| Some(Box::new(snapshot) as Box<dyn std::any::Any + Send>))
    }

    fn restore_snapshot_if_revision(
        &mut self,
        snapshot: Box<dyn std::any::Any + Send>,
        expected: Option<u64>,
    ) -> Result<bool, String> {
        let Ok(snapshot) = snapshot.downcast::<owned_clipboard::PasteboardSnapshot>() else {
            return Ok(false);
        };
        let Some(receipt) = self.receipt.as_ref() else {
            return Ok(false);
        };
        if expected.is_some_and(|rev| rev != receipt.revision) {
            return Ok(false);
        }
        let own_write = crate::dictation_references::self_write();
        let restored = owned_clipboard::restore_snapshot_if_current(&snapshot, receipt)?;
        if restored {
            own_write.commit_revision(clipboard_sequence());
        }
        Ok(restored)
    }

    fn schedule_deferred_restore(
        &mut self,
        snapshot: Box<dyn std::any::Any + Send>,
        expected: Option<u64>,
    ) -> bool {
        let Ok(snapshot) = snapshot.downcast::<owned_clipboard::PasteboardSnapshot>() else {
            return false;
        };
        let Some(receipt) = self.receipt.clone() else {
            return false;
        };
        if expected.is_some_and(|rev| rev != receipt.revision) || !owned_clipboard::owns(&receipt) {
            return false;
        }
        schedule_restore_worker(receipt, *snapshot);
        true
    }

    fn cancel_pending_restore(&mut self) {
        cancel_pending_restore_state();
    }

    fn skips_sync_consumption_wait(&self) -> bool {
        true
    }
}

pub(crate) fn copy_text_to_clipboard_guarded(
    text: &str,
    still_current: impl FnOnce() -> bool,
) -> Result<Option<u64>, String> {
    {
        clipboard_delivery::copy_with(
            &mut NativeClipboardDelivery::new(PasteShortcut::CtrlV)?,
            text,
            still_current,
        )
    }
}

pub(crate) fn copy_text_to_clipboard_if_current(
    text: &str,
    expected: Option<u64>,
    still_current: impl FnOnce() -> bool,
) -> Result<bool, String> {
    clipboard_delivery::copy_if_current_with(
        &mut NativeClipboardDelivery::new(PasteShortcut::CtrlV)?,
        text,
        expected,
        still_current,
    )
}

#[allow(dead_code)]
pub(crate) fn clipboard_revision_matches(expected: Option<u64>, current: Option<u64>) -> bool {
    expected.is_some() && expected == current
}

fn simulate_macos_paste_with<P>(
    accessibility_granted: bool,
    secure_input_active: bool,
    post_cmd_v: P,
) -> Result<(), String>
where
    P: FnOnce() -> Result<(), String>,
{
    simulate_macos_paste_with_retry(
        accessibility_granted,
        || secure_input_active,
        |_| {},
        post_cmd_v,
    )
}

fn simulate_macos_paste_with_retry<P>(
    accessibility_granted: bool,
    mut is_secure_input: impl FnMut() -> bool,
    mut sleep: impl FnMut(std::time::Duration),
    post_cmd_v: P,
) -> Result<(), String>
where
    P: FnOnce() -> Result<(), String>,
{
    if !accessibility_granted {
        log::warn!("[insertion] copiedFallback: accessibility permission is not granted");
        return Err("accessibility permission is not granted".into());
    }
    if is_secure_input() {
        for _ in 0..SECURE_INPUT_RETRY_COUNT {
            sleep(SECURE_INPUT_RETRY_DELAY);
            if !is_secure_input() {
                return post_cmd_v();
            }
        }
        log::warn!("[insertion] copiedFallback: secure input remained active after transient retry");
        return Err("secure input is active".into());
    }
    post_cmd_v()
}

struct MacosSelectionClipboardCapture {
    clipboard: arboard::Clipboard,
    restored_sequence: Option<u64>,
    backup_snapshot: Option<owned_clipboard::PasteboardSnapshot>,
}

impl MacosSelectionClipboardCapture {
    fn new() -> Result<Self, String> {
        Ok(Self {
            clipboard: arboard::Clipboard::new().map_err(|error| error.to_string())?,
            restored_sequence: None,
            backup_snapshot: None,
        })
    }

    fn read_text(&mut self) -> Result<Option<String>, String> {
        match self.clipboard.get_text() {
            Ok(text) => Ok(Some(text)),
            Err(arboard::Error::ContentNotAvailable) => Ok(None),
            Err(error) => Err(error.to_string()),
        }
    }
}

impl openless_desktop_host::selection::clipboard_capture::ClipboardCapture
    for MacosSelectionClipboardCapture
{
    type Error = String;

    fn backup_text(&mut self) -> Result<Option<String>, Self::Error> {
        self.backup_snapshot = take_pending_restore_if_owned()
            .or_else(|| owned_clipboard::backup_snapshot().ok());
        self.read_text()
    }

    fn copy_selection(
        &mut self,
    ) -> (
        bool,
        openless_desktop_host::selection::clipboard_capture::ClipboardPollOutcome,
        u64,
    ) {
        use openless_desktop_host::selection::clipboard_capture::ClipboardPollOutcome;

        let before = self.sequence();
        if simulate_copy().is_err() {
            return (false, ClipboardPollOutcome::Unchanged, before);
        }
        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(220);
        while std::time::Instant::now() < deadline {
            let current = self.sequence();
            if current != before {
                return match self.read_text() {
                    Ok(Some(text)) if !text.is_empty() => {
                        (true, ClipboardPollOutcome::Captured(text), current)
                    }
                    _ => (true, ClipboardPollOutcome::Unreadable, current),
                };
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        (true, ClipboardPollOutcome::Unchanged, before)
    }

    fn sequence(&self) -> u64 {
        clipboard_sequence().unwrap_or(0)
    }

    fn restore_text(&mut self, text: &str) {
        if let Ok(receipt) = owned_clipboard::write_text(text, None) {
            crate::dictation_references::self_write().commit_revision(Some(receipt.revision));
        }
    }

    fn restore_text_if_current(&mut self, text: &str, expected: u64) -> bool {
        if let Some(snapshot) = self.backup_snapshot.take() {
            let own_write = crate::dictation_references::self_write();
            if let Ok(true) = owned_clipboard::restore_snapshot_if_sequence(&snapshot, expected) {
                let seq = clipboard_sequence();
                own_write.commit_revision(seq);
                self.restored_sequence = seq;
                return true;
            }
            return false;
        }
        match owned_clipboard::write_text(text, Some(expected)) {
            Ok(receipt) => {
                crate::dictation_references::self_write().commit_revision(Some(receipt.revision));
                self.restored_sequence = Some(receipt.revision);
                true
            }
            Err(_) => false,
        }
    }
}

pub(crate) fn capture_selection_via_clipboard_with_receipt() -> Result<(Option<String>, Option<u64>), String> {
    use openless_desktop_host::selection::clipboard_capture::{
        capture_with_restore, ClipboardPollOutcome,
    };

    let _delivery = clipboard_delivery::lock();
    let mut capture = MacosSelectionClipboardCapture::new()?;
    let (post_ok, outcome) = capture_with_restore(&mut capture)?;
    if !post_ok {
        return Err("failed to dispatch copy shortcut".into());
    }
    let text = match outcome {
        ClipboardPollOutcome::Captured(text) if !text.is_empty() => Some(text),
        _ => None,
    };
    Ok((text, capture.restored_sequence))
}

pub(crate) fn capture_selection_via_clipboard() -> Result<Option<String>, String> {
    capture_selection_via_clipboard_with_receipt().map(|(text, _)| text)
}

fn simulate_copy() -> Result<(), String> {
    simulate_macos_paste_with(
        matches!(
            crate::permissions::check_accessibility(),
            crate::permissions::PermissionStatus::Granted
        ),
        crate::unicode_keystroke::is_secure_input_enabled(),
        macos::post_cmd_c,
    )
}

fn simulate_paste() -> Result<(), String> {
    simulate_macos_paste_with_retry(
        matches!(
            crate::permissions::check_accessibility(),
            crate::permissions::PermissionStatus::Granted
        ),
        crate::unicode_keystroke::is_secure_input_enabled,
        std::thread::sleep,
        macos::post_cmd_v,
    )
}

mod macos {
    use std::ffi::c_void;

    #[repr(C)]
    struct OpaqueCGEvent(c_void);
    type CGEventRef = *mut OpaqueCGEvent;

    #[repr(C)]
    struct OpaqueCGEventSource(c_void);
    type CGEventSourceRef = *mut OpaqueCGEventSource;

    type CGEventTapLocation = u32;
    type CGEventSourceStateID = i32;
    type CGKeyCode = u16;
    type CGEventFlags = u64;

    const KCG_HID_EVENT_TAP: CGEventTapLocation = 0;
    const KCG_EVENT_SOURCE_STATE_PRIVATE: CGEventSourceStateID = -1;
    const KCG_EVENT_SOURCE_STATE_HID_SYSTEM_STATE: CGEventSourceStateID = 1;
    const KCG_EVENT_FLAG_MASK_SHIFT: CGEventFlags = 0x0002_0000;
    const KCG_EVENT_FLAG_MASK_CONTROL: CGEventFlags = 0x0004_0000;
    const KCG_EVENT_FLAG_MASK_ALTERNATE: CGEventFlags = 0x0008_0000;
    const KCG_EVENT_FLAG_MASK_COMMAND: CGEventFlags = 0x0010_0000;
    const MODIFIER_MASK: CGEventFlags = KCG_EVENT_FLAG_MASK_SHIFT
        | KCG_EVENT_FLAG_MASK_CONTROL
        | KCG_EVENT_FLAG_MASK_ALTERNATE
        | KCG_EVENT_FLAG_MASK_COMMAND;
    const KEY_C: CGKeyCode = 8;
    const KEY_V: CGKeyCode = 9;

    #[link(name = "CoreGraphics", kind = "framework")]
    extern "C" {
        fn CGEventSourceCreate(state_id: CGEventSourceStateID) -> CGEventSourceRef;
        fn CGEventSourceFlagsState(state_id: CGEventSourceStateID) -> CGEventFlags;
        fn CGEventCreateKeyboardEvent(
            source: CGEventSourceRef,
            virtual_key: CGKeyCode,
            key_down: bool,
        ) -> CGEventRef;
        fn CGEventSetFlags(event: CGEventRef, flags: CGEventFlags);
        fn CGEventPost(tap: CGEventTapLocation, event: CGEventRef);
    }

    #[link(name = "CoreFoundation", kind = "framework")]
    extern "C" {
        fn CFRelease(cf: *const c_void);
    }

    fn wait_for_modifiers_clear(max_wait: std::time::Duration) {
        let deadline = std::time::Instant::now() + max_wait;
        while std::time::Instant::now() < deadline {
            let flags = unsafe { CGEventSourceFlagsState(KCG_EVENT_SOURCE_STATE_HID_SYSTEM_STATE) };
            if (flags & MODIFIER_MASK) == 0 {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }

    fn post_cmd_key(key: CGKeyCode) -> Result<(), String> {
        unsafe {
            let source = CGEventSourceCreate(KCG_EVENT_SOURCE_STATE_PRIVATE);
            let down = CGEventCreateKeyboardEvent(source, key, true);
            let up = CGEventCreateKeyboardEvent(source, key, false);
            if down.is_null() || up.is_null() {
                if !source.is_null() {
                    CFRelease(source as *const c_void);
                }
                if !down.is_null() {
                    CFRelease(down as *const c_void);
                }
                if !up.is_null() {
                    CFRelease(up as *const c_void);
                }
                return Err("CGEventCreateKeyboardEvent returned null".into());
            }
            CGEventSetFlags(down, KCG_EVENT_FLAG_MASK_COMMAND);
            CGEventSetFlags(up, KCG_EVENT_FLAG_MASK_COMMAND);
            CGEventPost(KCG_HID_EVENT_TAP, down);
            CGEventPost(KCG_HID_EVENT_TAP, up);

            CFRelease(down as *const c_void);
            CFRelease(up as *const c_void);
            if !source.is_null() {
                CFRelease(source as *const c_void);
            }
        }
        Ok(())
    }

    pub fn post_cmd_c() -> Result<(), String> {
        wait_for_modifiers_clear(std::time::Duration::from_millis(180));
        post_cmd_key(KEY_C)
    }

    pub fn post_cmd_v() -> Result<(), String> {
        post_cmd_key(KEY_V)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_insertions_never_touch_clipboard_or_paste_path() {
        let inserter = TextInserter::new();

        assert_eq!(
            inserter.insert("", true, PasteShortcut::CtrlV),
            InsertStatus::CopiedFallback
        );

        assert_eq!(inserter.copy_fallback(""), InsertStatus::CopiedFallback);
    }

    #[test]
    fn clipboard_ownership_rejects_a_new_copy_even_when_text_is_identical() {
        assert!(clipboard_revision_matches(Some(11), Some(11)));
        assert!(!clipboard_revision_matches(Some(11), Some(12)));
        assert!(!clipboard_revision_matches(None, None));
    }

    #[test]
    fn macos_paste_preflight_rejects_missing_accessibility_before_posting() {
        let mut posted = false;
        let result = simulate_macos_paste_with(false, false, || {
            posted = true;
            Ok(())
        });

        assert_eq!(
            result.unwrap_err(),
            "accessibility permission is not granted"
        );
        assert!(!posted);
    }

    #[test]
    fn macos_paste_preflight_rejects_secure_input_before_posting() {
        let mut posted = false;
        let result = simulate_macos_paste_with(true, true, || {
            posted = true;
            Ok(())
        });

        assert_eq!(result.unwrap_err(), "secure input is active");
        assert!(!posted);
    }

    #[test]
    fn macos_paste_preflight_posts_when_guards_are_clear() {
        let mut posted = false;
        let result = simulate_macos_paste_with(true, false, || {
            posted = true;
            Ok(())
        });

        assert_eq!(result, Ok(()));
        assert!(posted);
    }

    #[test]
    fn clipboard_fallback_guard_never_pastes_when_window_changes_inside_transaction() {
        struct FakeClipboard {
            text: Option<String>,
            seq: u64,
            paste_calls: usize,
        }
        impl clipboard_delivery::ClipboardDelivery for FakeClipboard {
            fn text(&mut self) -> Result<Option<String>, String> {
                Ok(self.text.clone())
            }
            fn set_text(&mut self, text: &str) -> Result<(), String> {
                self.text = Some(text.to_string());
                self.seq += 1;
                Ok(())
            }
            fn sequence(&self) -> Option<u64> {
                Some(self.seq)
            }
            fn paste(&mut self) -> Result<(), clipboard_delivery::DispatchError> {
                self.paste_calls += 1;
                Ok(())
            }
            fn wait_for_consumption(&mut self) {}
        }

        let mut board = FakeClipboard {
            text: Some("before".into()),
            seq: 1,
            paste_calls: 0,
        };
        let mut checks = 0usize;
        let status = clipboard_delivery::insert_with(&mut board, "hello", true, None, || {
            checks += 1;
            checks == 1
        });
        assert_eq!(status, InsertStatus::CopiedFallback);
        assert_eq!(board.paste_calls, 0);
        assert_eq!(board.text.as_deref(), Some("hello"));
    }

    #[test]
    fn transient_secure_input_retry_succeeds_without_copied_fallback() {
        let mut checks = 0usize;
        let mut sleeps = 0usize;
        let mut posted = false;
        let result = simulate_macos_paste_with_retry(
            true,
            || {
                checks += 1;
                checks < 3
            },
            |_| sleeps += 1,
            || {
                posted = true;
                Ok(())
            },
        );
        assert_eq!(result, Ok(()));
        assert!(posted);
        assert_eq!(sleeps, 2);
    }

    #[test]
    fn deferred_restore_skips_sync_750ms_blocking_and_inherits_original_snapshot() {
        struct NonBlockingClipboard {
            text: Option<String>,
            snapshot: String,
            seq: u64,
            waited: bool,
            scheduled: Vec<(String, Option<u64>)>,
        }
        impl clipboard_delivery::ClipboardDelivery for NonBlockingClipboard {
            fn text(&mut self) -> Result<Option<String>, String> {
                Ok(self.text.clone())
            }
            fn set_text(&mut self, text: &str) -> Result<(), String> {
                self.text = Some(text.to_string());
                self.seq += 1;
                Ok(())
            }
            fn sequence(&self) -> Option<u64> {
                Some(self.seq)
            }
            fn paste(&mut self) -> Result<(), clipboard_delivery::DispatchError> {
                Ok(())
            }
            fn wait_for_consumption(&mut self) {
                self.waited = true;
            }
            fn backup_snapshot(
                &mut self,
            ) -> Result<Option<Box<dyn std::any::Any + Send>>, String> {
                Ok(Some(Box::new(self.snapshot.clone())))
            }
            fn schedule_deferred_restore(
                &mut self,
                snapshot: Box<dyn std::any::Any + Send>,
                expected: Option<u64>,
            ) -> bool {
                let snap = snapshot.downcast::<String>().unwrap();
                self.scheduled.push((*snap, expected));
                true
            }
            fn skips_sync_consumption_wait(&self) -> bool {
                true
            }
        }

        let mut board = NonBlockingClipboard {
            text: Some("orig".into()),
            snapshot: "rich-png-snapshot".into(),
            seq: 5,
            waited: false,
            scheduled: Vec::new(),
        };
        let status = clipboard_delivery::insert_with(&mut board, "dictated", true, None, || true);
        assert_eq!(status, InsertStatus::PasteSent);
        assert!(!board.waited, "must not synchronously sleep 750ms on paste");
        assert_eq!(board.scheduled, vec![("rich-png-snapshot".into(), Some(6))]);

        // Also verify real macOS pending restore inheritance preserves original screenshot across back-to-back dictations.
        let _lock = clipboard_delivery::lock();
        cancel_pending_restore_state();
        let original = owned_clipboard::PasteboardSnapshot {
            items: vec![owned_clipboard::PasteboardItemSnapshot {
                entries: vec![("public.png".into(), b"png-bytes".to_vec())],
            }],
        };
        let seed = owned_clipboard::write_text("seed", None).unwrap();
        assert!(owned_clipboard::restore_snapshot_if_current(&original, &seed).unwrap());
        let mut delivery1 = NativeClipboardDelivery::new(PasteShortcut::CtrlV).unwrap();
        let snap1 = clipboard_delivery::ClipboardDelivery::backup_snapshot(&mut delivery1)
            .unwrap()
            .unwrap();
        assert!(clipboard_delivery::ClipboardDelivery::set_text_if_revision(
            &mut delivery1,
            "first dictation",
            None
        )
        .unwrap());
        let seq1 = clipboard_delivery::ClipboardDelivery::owned_sequence(&delivery1);
        assert!(clipboard_delivery::ClipboardDelivery::schedule_deferred_restore(
            &mut delivery1,
            snap1,
            seq1,
        ));

        let mut delivery2 = NativeClipboardDelivery::new(PasteShortcut::CtrlV).unwrap();
        let snap2 = clipboard_delivery::ClipboardDelivery::backup_snapshot(&mut delivery2)
            .unwrap()
            .unwrap()
            .downcast::<owned_clipboard::PasteboardSnapshot>()
            .unwrap();
        assert_eq!(*snap2, original);
        cancel_pending_restore_state();
    }
}
