use arboard::Clipboard;
use enigo::{Direction, Enigo, Key, Keyboard, Settings};
use std::thread;
use std::time::Duration;

/// Copy text to the system clipboard
pub fn copy_to_clipboard(text: &str) -> Result<(), String> {
    let mut clipboard = Clipboard::new().map_err(|e| format!("Clipboard error: {}", e))?;
    clipboard
        .set_text(text)
        .map_err(|e| format!("Clipboard set error: {}", e))
}

/// Type text into the currently focused input field using keyboard simulation.
/// Optionally press Enter if press_enter is true.
pub fn type_text_to_active_field(text: &str, press_enter: bool) -> Result<(), String> {
    // Small delay to let the user's window regain focus
    thread::sleep(Duration::from_millis(150));

    let mut enigo =
        Enigo::new(&Settings::default()).map_err(|e| format!("Enigo init error: {}", e))?;

    enigo
        .text(text)
        .map_err(|e| format!("Enigo type error: {}", e))?;

    if press_enter {
        enigo
            .key(Key::Return, Direction::Click)
            .map_err(|e| format!("Enigo enter error: {}", e))?;
    }

    Ok(())
}
