use super::*;
use objc2::{
    msg_send,
    rc::autoreleasepool,
    runtime::{AnyClass, AnyObject, Bool},
};
use objc2_foundation::NSString;
#[link(name = "AppKit", kind = "framework")]
extern "C" {}
unsafe fn board() -> Option<*mut AnyObject> {
    let board: *mut AnyObject = msg_send![AnyClass::get("NSPasteboard")?, generalPasteboard];
    (!board.is_null()).then_some(board)
}
unsafe fn marker_token(board: *mut AnyObject) -> Option<String> {
    let data: *mut AnyObject = msg_send![board, dataForType: &*NSString::from_str(MARKER)];
    if data.is_null() {
        return None;
    }
    let length: usize = msg_send![data, length];
    if length > 4096 {
        return None;
    }
    let token: *mut NSString = msg_send![board, stringForType: &*NSString::from_str(MARKER)];
    (!token.is_null()).then(|| (&*token).to_string())
}
unsafe fn inspect(board: *mut AnyObject, receipt: &Receipt) -> bool {
    let before: isize = msg_send![board, changeCount];
    if before < 0 || before as u64 != receipt.revision {
        return false;
    }
    if marker_token(board).as_deref() != Some(receipt.token.as_str()) {
        return false;
    }
    let value: *mut AnyObject =
        msg_send![board, dataForType: &*NSString::from_str(&receipt.format)];
    if value.is_null() {
        return false;
    }
    let size: usize = msg_send![value, length];
    let bytes: *const std::ffi::c_void = msg_send![value, bytes];
    if size != receipt.size || bytes.is_null() && size != 0 {
        return false;
    }
    let payload = if size == 0 {
        &[][..]
    } else {
        std::slice::from_raw_parts(bytes.cast::<u8>(), size)
    };
    let matches = digest(payload) == receipt.digest;
    let after: isize = msg_send![board, changeCount];
    matches && before == after
}
fn write(format: &str, bytes: &[u8], expected: Option<u64>) -> Result<Receipt, String> {
    write_after(format, bytes, expected, || {})
}
fn write_after(
    format: &str,
    bytes: &[u8],
    expected: Option<u64>,
    after_native_write: impl FnOnce(),
) -> Result<Receipt, String> {
    autoreleasepool(|_| unsafe {
        let board = board().ok_or("pasteboard unavailable")?;
        let token = marker(format, bytes);
        let item: *mut AnyObject = msg_send![
            AnyClass::get("NSPasteboardItem").ok_or("pasteboard item unavailable")?,
            new
        ];
        if item.is_null() {
            return Err("pasteboard item unavailable".into());
        }
        let result = (|| {
            let data: *mut AnyObject = msg_send![AnyClass::get("NSData").ok_or("data unavailable")?, dataWithBytes: bytes.as_ptr().cast::<std::ffi::c_void>(), length: bytes.len()];
            let value_ok: Bool =
                msg_send![item, setData: data, forType: &*NSString::from_str(format)];
            let marker_ok: Bool = msg_send![item, setString: &*NSString::from_str(&token), forType: &*NSString::from_str(MARKER)];
            if !value_ok.as_bool() {
                return Err("clipboard payload type preparation failed".into());
            }
            if !marker_ok.as_bool() {
                return Err("clipboard ownership marker preparation failed".into());
            }
            let objects: *mut AnyObject = msg_send![AnyClass::get("NSArray").ok_or("array unavailable")?, arrayWithObject: item];
            let before: isize = msg_send![board, changeCount];
            if expected.is_some_and(|revision| before < 0 || revision != before as u64) {
                return Err("clipboard ownership changed".into());
            }
            let _: isize = msg_send![board, clearContents];
            let written: Bool = msg_send![board, writeObjects: objects];
            if !written.as_bool() {
                return Err("clipboard write failed".into());
            }
            after_native_write();
            let revision: isize = msg_send![board, changeCount];
            if revision < 0 {
                return Err("clipboard revision unavailable".into());
            }
            let receipt = Receipt {
                revision: revision as u64,
                token,
                format: format.into(),
                digest: digest(bytes),
                size: bytes.len(),
            };
            if !inspect(board, &receipt) {
                return Err("clipboard ownership changed".into());
            }
            Ok(receipt)
        })();
        let _: () = msg_send![item, release];
        result
    })
}
pub(super) fn write_text(text: &str, expected: Option<u64>) -> Result<Receipt, String> {
    write("public.utf8-plain-text", text.as_bytes(), expected)
}
pub(super) fn write_image(path: &Path, bytes: Vec<u8>) -> Result<Receipt, String> {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    write(
        match ext.as_str() {
            "tif" | "tiff" => "public.tiff",
            "jpg" | "jpeg" => "public.jpeg",
            _ => "public.png",
        },
        &bytes,
        None,
    )
}
pub(super) fn owns(receipt: &Receipt) -> bool {
    autoreleasepool(|_| unsafe { board().is_some_and(|b| inspect(b, receipt)) })
}
pub(super) fn is_own_offer() -> bool {
    autoreleasepool(|_| unsafe {
        let Some(board) = board() else {
            return false;
        };
        let revision: isize = msg_send![board, changeCount];
        if revision < 0 {
            return false;
        }
        marker_token(board)
            .and_then(|token| from_marker(token, revision as u64))
            .is_some_and(|receipt| inspect(board, &receipt))
    })
}

const MAX_SNAPSHOT_BYTES: usize = 64 * 1024 * 1024;

pub(super) fn backup_snapshot() -> Result<PasteboardSnapshot, String> {
    autoreleasepool(|_| unsafe {
        let board = board().ok_or("pasteboard unavailable")?;
        let items: *mut AnyObject = msg_send![board, pasteboardItems];
        if items.is_null() {
            return Ok(PasteboardSnapshot::default());
        }
        let item_count: usize = msg_send![items, count];
        let mut snapshot = PasteboardSnapshot {
            items: Vec::with_capacity(item_count),
        };
        let mut total_bytes: usize = 0;

        for idx in 0..item_count {
            let item: *mut AnyObject = msg_send![items, objectAtIndex: idx];
            if item.is_null() {
                continue;
            }
            let types: *mut AnyObject = msg_send![item, types];
            if types.is_null() {
                continue;
            }
            let type_count: usize = msg_send![types, count];
            let mut entries = Vec::with_capacity(type_count);
            for t_idx in 0..type_count {
                let uti_obj: *mut NSString = msg_send![types, objectAtIndex: t_idx];
                if uti_obj.is_null() {
                    continue;
                }
                let uti = (&*uti_obj).to_string();
                if uti == MARKER {
                    continue;
                }
                let data: *mut AnyObject = msg_send![item, dataForType: uti_obj];
                if data.is_null() {
                    continue;
                }
                let size: usize = msg_send![data, length];
                if size > MAX_SNAPSHOT_BYTES || total_bytes.saturating_add(size) > MAX_SNAPSHOT_BYTES
                {
                    log::warn!(
                        "[insertion] skipping oversized pasteboard type during backup: uti={uti} size={size}"
                    );
                    continue;
                }
                let bytes = if size == 0 {
                    Vec::new()
                } else {
                    let ptr: *const std::ffi::c_void = msg_send![data, bytes];
                    if ptr.is_null() {
                        continue;
                    }
                    std::slice::from_raw_parts(ptr.cast::<u8>(), size).to_vec()
                };
                total_bytes = total_bytes.saturating_add(bytes.len());
                entries.push((uti, bytes));
            }
            if !entries.is_empty() {
                snapshot.items.push(PasteboardItemSnapshot { entries });
            }
        }
        Ok(snapshot)
    })
}

pub(super) fn restore_snapshot_if_current(
    snapshot: &PasteboardSnapshot,
    receipt: &Receipt,
) -> Result<bool, String> {
    restore_snapshot_when(snapshot, |board| unsafe { inspect(board, receipt) })
}

pub(super) fn restore_snapshot_if_sequence(
    snapshot: &PasteboardSnapshot,
    expected: u64,
) -> Result<bool, String> {
    restore_snapshot_when(snapshot, |board| unsafe {
        let current: isize = msg_send![board, changeCount];
        current >= 0 && current as u64 == expected
    })
}

fn restore_snapshot_when(
    snapshot: &PasteboardSnapshot,
    still_matches: impl Fn(*mut AnyObject) -> bool,
) -> Result<bool, String> {
    autoreleasepool(|_| unsafe {
        let board = board().ok_or("pasteboard unavailable")?;
        if !still_matches(board) {
            return Ok(false);
        }
        if snapshot.items.is_empty() {
            let _: isize = msg_send![board, clearContents];
            return Ok(true);
        }
        let item_cls = AnyClass::get("NSPasteboardItem").ok_or("pasteboard item unavailable")?;
        let data_cls = AnyClass::get("NSData").ok_or("data unavailable")?;
        let array_cls = AnyClass::get("NSMutableArray").ok_or("array unavailable")?;
        let objects: *mut AnyObject =
            msg_send![array_cls, arrayWithCapacity: snapshot.items.len()];
        if objects.is_null() {
            return Err("pasteboard restore array unavailable".into());
        }

        let mut allocated_items: Vec<*mut AnyObject> = Vec::with_capacity(snapshot.items.len());
        let result = (|| -> Result<bool, String> {
            for item_snap in &snapshot.items {
                let item: *mut AnyObject = msg_send![item_cls, new];
                if item.is_null() {
                    return Err("pasteboard item allocation failed".into());
                }
                allocated_items.push(item);
                let mut wrote_any = false;
                for (uti, bytes) in &item_snap.entries {
                    let data: *mut AnyObject = msg_send![
                        data_cls,
                        dataWithBytes: bytes.as_ptr().cast::<std::ffi::c_void>(),
                        length: bytes.len()
                    ];
                    if data.is_null() {
                        continue;
                    }
                    let ok: Bool =
                        msg_send![item, setData: data, forType: &*NSString::from_str(uti)];
                    if ok.as_bool() {
                        wrote_any = true;
                    } else {
                        log::warn!("[insertion] failed to stage pasteboard UTI during restore: {uti}");
                    }
                }
                if wrote_any {
                    let _: () = msg_send![objects, addObject: item];
                }
            }
            if !still_matches(board) {
                return Ok(false);
            }
            let _: isize = msg_send![board, clearContents];
            let written: Bool = msg_send![board, writeObjects: objects];
            if !written.as_bool() {
                return Err("clipboard snapshot restore failed".into());
            }
            Ok(true)
        })();

        for item in allocated_items {
            let _: () = msg_send![item, release];
        }
        result
    })
}

#[cfg(test)]
mod receipt_tests {
    use super::*;
    fn external_copy(text: &str) {
        autoreleasepool(|_| unsafe {
            let board = board().unwrap();
            let _: isize = msg_send![board, clearContents];
            let written: Bool = msg_send![board, setString: &*NSString::from_str(text), forType: &*NSString::from_str("public.utf8-plain-text")];
            assert!(written.as_bool());
        });
    }
    #[test]
    fn references_native_receipt_never_claims_external_B_in_the_write_to_receipt_window() {
        let result = write_after("public.utf8-plain-text", b"application A", None, || {
            external_copy("external B")
        });
        assert!(
            result.is_err(),
            "B must not acquire a receipt for A's write"
        );
        assert!(!is_own_offer());
        let receipt = write_text("application A", None).unwrap();
        assert!(owns(&receipt));
        external_copy("application A");
        assert!(!owns(&receipt));
        assert!(!is_own_offer());
    }

    #[test]
    fn pasteboard_snapshot_preserves_multi_uti_contents_and_respects_external_changes() {
        let _lock = crate::insertion::clipboard_delivery::lock();
        let original = PasteboardSnapshot {
            items: vec![PasteboardItemSnapshot {
                entries: vec![
                    ("public.png".into(), b"\x89PNG\r\n\x1a\nfake-png-payload".to_vec()),
                    (
                        "public.rtf".into(),
                        br#"{\rtf1\ansi {\b bold}}"#.to_vec(),
                    ),
                    ("public.utf8-plain-text".into(), b"bold".to_vec()),
                ],
            }],
        };
        // Seed pasteboard with multi-UTI contents via a temporary receipt.
        let seed = write_text("seed", None).unwrap();
        assert!(restore_snapshot_if_current(&original, &seed).unwrap());

        let backed_up = backup_snapshot().unwrap();
        assert_eq!(backed_up.items.len(), 1);
        for (uti, expected_bytes) in &original.items[0].entries {
            let found = backed_up.items[0]
                .entries
                .iter()
                .find(|(k, _)| k == uti)
                .map(|(_, v)| v.as_slice());
            assert_eq!(found, Some(expected_bytes.as_slice()), "missing UTI {uti}");
        }

        // Write dictated text, verify restore recovers full multi-UTI snapshot.
        let receipt = write_text("dictated speech", None).unwrap();
        assert!(restore_snapshot_if_current(&backed_up, &receipt).unwrap());
        let after_restore = backup_snapshot().unwrap();
        for (uti, expected_bytes) in &original.items[0].entries {
            let found = after_restore.items[0]
                .entries
                .iter()
                .find(|(k, _)| k == uti)
                .map(|(_, v)| v.as_slice());
            assert_eq!(found, Some(expected_bytes.as_slice()), "lost UTI {uti}");
        }

        // If user copies externally before restore fires, restore must NOT clobber it.
        let receipt2 = write_text("dictated speech 2", None).unwrap();
        external_copy("user new copy");
        assert!(!restore_snapshot_if_current(&backed_up, &receipt2).unwrap());
        let current = backup_snapshot().unwrap();
        let plain = current.items[0]
            .entries
            .iter()
            .find(|(k, _)| k == "public.utf8-plain-text")
            .map(|(_, v)| v.as_slice());
        assert_eq!(plain, Some(b"user new copy".as_slice()));
    }
}
