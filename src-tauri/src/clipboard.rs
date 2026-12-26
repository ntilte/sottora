//! Clipboard access and direct Win32 SendInput Unicode keyboard injection.

use arboard::Clipboard;
use std::thread;
use std::time::Duration;

#[cfg(target_os = "windows")]
use windows::Win32::UI::Input::KeyboardAndMouse::{
    SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYBD_EVENT_FLAGS, KEYEVENTF_KEYUP,
    KEYEVENTF_UNICODE, VIRTUAL_KEY, VK_RETURN, VK_TAB,
};

/// Copy text to the system clipboard.
pub fn copy_to_clipboard(text: &str) -> Result<(), String> {
    let mut clipboard =
        Clipboard::new().map_err(|e| format!("Ошибка доступа к буферу обмена: {}", e))?;
    clipboard
        .set_text(text)
        .map_err(|e| format!("Ошибка записи в буфер обмена: {}", e))
}

#[cfg(target_os = "windows")]
fn key_input(vk: VIRTUAL_KEY, scan: u16, flags: KEYBD_EVENT_FLAGS) -> INPUT {
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: vk,
                wScan: scan,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    }
}

#[cfg(target_os = "windows")]
fn push_vk(inputs: &mut Vec<INPUT>, vk: VIRTUAL_KEY) {
    inputs.push(key_input(vk, 0, KEYBD_EVENT_FLAGS(0)));
    inputs.push(key_input(vk, 0, KEYEVENTF_KEYUP));
}

#[cfg(target_os = "windows")]
fn push_unicode_unit(inputs: &mut Vec<INPUT>, code_unit: u16) {
    inputs.push(key_input(VIRTUAL_KEY(0), code_unit, KEYEVENTF_UNICODE));
    inputs.push(key_input(
        VIRTUAL_KEY(0),
        code_unit,
        KEYEVENTF_UNICODE | KEYEVENTF_KEYUP,
    ));
}

/// Build Win32 `SendInput` keyboard events for arbitrary UTF-8 text (including Cyrillic and
/// 4-byte emoji surrogate pairs), normalizing `\r\n`/`\r` to `VK_RETURN` and `\t` to `VK_TAB`.
#[cfg(target_os = "windows")]
pub fn build_keyboard_inputs(text: &str, press_enter: bool) -> Vec<INPUT> {
    let mut inputs = Vec::with_capacity(text.len() * 2 + if press_enter { 2 } else { 0 });
    let mut chars = text.chars().peekable();
    let mut utf16 = [0u16; 2];

    while let Some(ch) = chars.next() {
        match ch {
            '\0' => continue,
            '\r' => {
                if chars.peek() == Some(&'\n') {
                    chars.next();
                }
                push_vk(&mut inputs, VK_RETURN);
            }
            '\n' => push_vk(&mut inputs, VK_RETURN),
            '\t' => push_vk(&mut inputs, VK_TAB),
            other => {
                for unit in other.encode_utf16(&mut utf16).iter().copied() {
                    push_unicode_unit(&mut inputs, unit);
                }
            }
        }
    }

    if press_enter {
        push_vk(&mut inputs, VK_RETURN);
    }

    inputs
}

/// Compute the end index of the next `SendInput` batch without splitting a UTF-16 surrogate pair.
#[cfg(target_os = "windows")]
fn next_chunk_end(inputs: &[INPUT], offset: usize, max_chunk: usize) -> usize {
    let mut end = (offset + max_chunk).min(inputs.len());
    if end < inputs.len() && end - offset > 2 {
        let last_ki = unsafe { inputs[end - 1].Anonymous.ki };
        if last_ki.dwFlags.contains(KEYEVENTF_UNICODE) && (0xD800..=0xDBFF).contains(&last_ki.wScan)
        {
            end -= 2;
        }
    }
    end
}

/// Type text into the focused window via Win32 `SendInput` in bounded chunks.
#[cfg(target_os = "windows")]
pub fn type_text_to_active_field(text: &str, press_enter: bool) -> Result<(), String> {
    // Give the previously focused window time to regain input focus after Sottora hides.
    thread::sleep(Duration::from_millis(150));

    let inputs = build_keyboard_inputs(text, press_enter);
    if inputs.is_empty() {
        return Ok(());
    }

    // Send ~100 characters (200 down+up events) per batch so target app queues never overflow.
    const MAX_CHUNK: usize = 200;
    let cb_size = std::mem::size_of::<INPUT>() as i32;
    let mut offset = 0;

    while offset < inputs.len() {
        let end = next_chunk_end(&inputs, offset, MAX_CHUNK);
        let chunk = &inputs[offset..end];
        let sent = unsafe { SendInput(chunk, cb_size) };
        if sent as usize != chunk.len() {
            return Err("UIPI/SendInput blocked".to_string());
        }

        offset = end;
        if offset < inputs.len() {
            thread::sleep(Duration::from_millis(5));
        }
    }

    Ok(())
}

#[cfg(not(target_os = "windows"))]
pub fn type_text_to_active_field(_text: &str, _press_enter: bool) -> Result<(), String> {
    Err("Автоматический ввод текста поддерживается только в Windows".to_string())
}

#[cfg(all(test, target_os = "windows"))]
mod tests {
    use super::*;

    fn extract(input: &INPUT) -> (u16, u16, u32) {
        let ki = unsafe { input.Anonymous.ki };
        (ki.wVk.0, ki.wScan, ki.dwFlags.0)
    }

    #[test]
    fn encodes_ascii_cyrillic_and_emoji_surrogates() {
        let inputs = build_keyboard_inputs("AЯ🚀", false);
        // 'A' (1 unit) + 'Я' (1 unit) + '🚀' (2 UTF-16 units) = 4 units * 2 (down/up) = 8 events
        assert_eq!(inputs.len(), 8);

        assert_eq!(extract(&inputs[0]), (0, b'A' as u16, KEYEVENTF_UNICODE.0));
        assert_eq!(
            extract(&inputs[1]),
            (0, b'A' as u16, (KEYEVENTF_UNICODE | KEYEVENTF_KEYUP).0)
        );
        assert_eq!(extract(&inputs[2]), (0, 'Я' as u16, KEYEVENTF_UNICODE.0));

        // '🚀' (U+1F680) encodes to UTF-16 surrogate pair 0xD83D, 0xDE80
        assert_eq!(extract(&inputs[4]), (0, 0xD83D, KEYEVENTF_UNICODE.0));
        assert_eq!(
            extract(&inputs[5]),
            (0, 0xD83D, (KEYEVENTF_UNICODE | KEYEVENTF_KEYUP).0)
        );
        assert_eq!(extract(&inputs[6]), (0, 0xDE80, KEYEVENTF_UNICODE.0));
        assert_eq!(
            extract(&inputs[7]),
            (0, 0xDE80, (KEYEVENTF_UNICODE | KEYEVENTF_KEYUP).0)
        );
    }

    #[test]
    fn normalizes_newlines_tabs_nuls_and_press_enter() {
        let inputs = build_keyboard_inputs("a\r\nb\rc\nd\te\0", true);
        // 5 chars + 3 returns + 1 tab + 1 trailing enter = 10 keys * 2 = 20 events
        assert_eq!(inputs.len(), 20);

        // After 'a' (0..2), \r\n must produce a single VK_RETURN down+up (2..4)
        assert_eq!(extract(&inputs[2]), (VK_RETURN.0, 0, 0));
        assert_eq!(extract(&inputs[3]), (VK_RETURN.0, 0, KEYEVENTF_KEYUP.0));

        // Tab before 'e' is at index 14..16
        assert_eq!(extract(&inputs[14]), (VK_TAB.0, 0, 0));
        assert_eq!(extract(&inputs[15]), (VK_TAB.0, 0, KEYEVENTF_KEYUP.0));

        // Trailing press_enter is at 18..20
        assert_eq!(extract(&inputs[18]), (VK_RETURN.0, 0, 0));
        assert_eq!(extract(&inputs[19]), (VK_RETURN.0, 0, KEYEVENTF_KEYUP.0));
    }

    #[test]
    fn empty_text_without_enter_produces_no_inputs() {
        assert!(build_keyboard_inputs("", false).is_empty());
        assert!(build_keyboard_inputs("\0\0", false).is_empty());
        assert_eq!(build_keyboard_inputs("", true).len(), 2);
    }

    #[test]
    fn chunking_never_splits_utf16_surrogate_pair() {
        // 99 ASCII chars (198 events) + 1 emoji '🚀' (4 events: high+low surrogate) = 202 events
        let text = format!("{}🚀", "a".repeat(99));
        let inputs = build_keyboard_inputs(&text, false);
        assert_eq!(inputs.len(), 202);

        let first_end = next_chunk_end(&inputs, 0, 200);
        // Must back off to 198 so high surrogate (198..200) stays with low surrogate (200..202)
        assert_eq!(first_end, 198);
        assert_eq!(next_chunk_end(&inputs, first_end, 200), 202);
    }
}
