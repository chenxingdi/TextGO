#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "macos")]
mod macos_pasteboard;
#[cfg(target_os = "macos")]
pub(crate) use macos_pasteboard::{write_clipboard_text_if, ClipboardSnapshot};
#[cfg(target_os = "windows")]
mod windows;
#[cfg(target_os = "windows")]
mod windows_clipboard;
#[cfg(target_os = "windows")]
pub(crate) use windows_clipboard::{
    init_clipboard_window, write_clipboard_text_if, ClipboardSnapshot,
};

#[cfg(target_os = "macos")]
pub use macos::{
    activate_focus_target, clipboard_change_count, get_app_id, get_cursor_location,
    get_focus_target, get_frontmost_app_id, get_frontmost_url, get_paste_anchor, get_selection,
    get_selection_context, is_focus_target_active, is_focus_target_ready, is_ibeam_cursor,
    is_own_focus_target, select_pasted_text, FocusTarget, PasteAnchor,
};
#[cfg(target_os = "windows")]
pub use windows::{
    activate_focus_target, clipboard_change_count, get_app_id, get_cursor_location,
    get_focus_target, get_frontmost_app_id, get_frontmost_url, get_paste_anchor, get_selection,
    get_selection_context, get_text_scale_factor, is_focus_target_active, is_focus_target_ready,
    is_ibeam_cursor, is_own_focus_target, select_pasted_text, FocusTarget, PasteAnchor,
};

#[cfg(target_os = "macos")]
pub(crate) use macos::{
    automatic_website, clipboard_revision, copy_modifiers, get_selection_window,
    mouse_press_window, send_automatic_copy, PressedWindow,
};
#[cfg(target_os = "windows")]
pub(crate) use windows::{
    automatic_website, clipboard_revision, copy_modifier_down, copy_modifiers,
    get_selection_window, mouse_press_window, send_automatic_copy, windows_terminal_focused,
    PressedWindow,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct SelectionWindow {
    pub process: u32,
    pub window: isize,
}

/// Only an identified browser needs to reject a selection when its active URL is unavailable.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Website {
    BrowserUrl(String),
    UnknownBrowserPage,
    Other(Option<String>),
}

impl Website {
    pub(crate) fn browser_document(url: Option<String>) -> Self {
        url.and_then(|value| tauri::Url::parse(&value).ok())
            .filter(|url| matches!(url.scheme(), "http" | "https") && url.has_host())
            .map_or(Self::UnknownBrowserPage, |url| Self::BrowserUrl(url.into()))
    }
}

impl From<Option<String>> for Website {
    fn from(url: Option<String>) -> Self {
        Self::Other(url)
    }
}

/// Progress of a paste into the focused text element.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PasteProgress {
    /// The element still reports the selection captured before the paste.
    Pending,
    /// The pasted text has been selected.
    Selected,
    /// The paste has landed, but the element rejected the new selection.
    Unselectable,
}

/// Smallest selectable surrounding text limit.
pub const CONTEXT_TEXT_LIMIT_MIN: usize = 20;

/// Default surrounding text limit used when the setting is missing.
pub const CONTEXT_TEXT_LIMIT_DEFAULT: usize = 200;

/// Largest selectable surrounding text limit.
pub const CONTEXT_TEXT_LIMIT_MAX: usize = 200;

/// Number of characters read on each side of the selection before clipping.
///
/// This is the floor used when the configured limit is at its minimum; larger limits read a
/// proportionally wider window, otherwise the limit would only ever trim text the platform had
/// already reported and raising it could not add any context.
pub const CONTEXT_WINDOW_RADIUS: usize = 900;

/// Characters read on each side of the selection for a given limit.
///
/// The window must be wider than the limit so the clipping step still has text to center on and
/// trim: reading exactly `limit` characters would leave a window that is off-center or truncated.
///
/// @param limit - maximum number of characters kept from the captured text
/// @returns radius in characters for the platform-specific text lookup
pub fn context_window_radius(limit: usize) -> usize {
    CONTEXT_WINDOW_RADIUS.max(limit)
}

/// Length accepted as an enclosing paragraph for a given limit.
///
/// A control that reports the whole document as its paragraph would otherwise hand back a wall of
/// text; anything at or above this cap is treated as ignored paragraph units.
///
/// @param limit - maximum number of characters kept from the captured text
/// @returns cap in characters
pub fn context_paragraph_cap(limit: usize) -> usize {
    (limit.saturating_mul(4)).max(CONTEXT_WINDOW_RADIUS * 2)
}

/// Text captured around a selection so the model can disambiguate wording.
#[derive(Clone, Debug, Default, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SelectionContext {
    /// Identifier of the application containing the selection.
    pub app_id: String,
    /// Title of the window that owned focus.
    pub title: String,
    /// Website URL when the source application is a browser.
    pub url: String,
    /// Text surrounding the selection, already clipped to the configured limit.
    pub paragraph: String,
}

/// Shrink the text around a selection to a bounded window centered on it.
///
/// Ellipses mark clipped ends, so the model can tell the paragraph is partial.
///
/// @param text - full surrounding text as reported by the platform
/// @param selection - selected text used to center the window
/// @param limit - maximum number of characters to keep
/// @returns clipped text without leading or trailing whitespace
pub fn clip_around_selection(text: &str, selection: &str, limit: usize) -> String {
    let trimmed = text.trim();
    let total = trimmed.chars().count();
    if total <= limit {
        return trimmed.to_string();
    }

    // center the window on the selection when it can be located in the captured text
    let needle = selection.trim();
    let offset = if needle.is_empty() {
        None
    } else {
        trimmed
            .find(needle)
            .map(|byte_index| trimmed[..byte_index].chars().count())
    };
    let (start, end) = match offset {
        Some(offset) => {
            let half = limit.saturating_sub(needle.chars().count()) / 2;
            let start = offset.saturating_sub(half);
            (start, (start + limit).min(total))
        }
        None => (0, limit.min(total)),
    };

    let mut clipped: String = trimmed.chars().skip(start).take(end - start).collect();
    if start > 0 {
        clipped.insert(0, '…');
    }
    if end < total {
        clipped.push('…');
    }
    clipped
}

/// Keep a bounded window of text around a known position.
///
/// The clipboard channel knows exactly where the selection sits in the copied text, so it does not
/// need to search for it again and cannot fail on a whitespace difference.
///
/// @param text - text the selection was found in
/// @param byte_offset - byte offset of the selection inside `text`, on a character boundary
/// @param selection_chars - length of the selection in characters
/// @param limit - maximum number of characters kept
/// @returns clipped text with ellipses where an end was cut
pub fn clip_at(text: &str, byte_offset: usize, selection_chars: usize, limit: usize) -> String {
    let trimmed = text.trim();
    let total = trimmed.chars().count();
    if total <= limit {
        return trimmed.to_string();
    }

    // the offset was measured on the untrimmed text, so move it into the trimmed coordinates
    let leading = text
        .chars()
        .take_while(|character| character.is_whitespace())
        .count();
    let offset = text
        .get(..byte_offset)
        .map(|head| head.chars().count())
        .unwrap_or(0)
        .saturating_sub(leading);

    let half = limit.saturating_sub(selection_chars) / 2;
    let start = offset.saturating_sub(half).min(total.saturating_sub(limit));
    let end = (start + limit).min(total);

    let mut clipped: String = trimmed.chars().skip(start).take(end - start).collect();
    if start > 0 {
        clipped.insert(0, '…');
    }
    if end < total {
        clipped.push('…');
    }
    clipped
}

/// Shrink the text around a selection to one paragraph and bound its length.
///
/// Platforms without a paragraph text unit report a character window instead, so the window is
/// trimmed back to blank-line boundaries before clipping.
///
/// @param text - text around the selection
/// @param selection - selected text used to locate the paragraph
/// @param limit - maximum number of characters to keep
/// @returns paragraph text around the selection without leading or trailing whitespace
pub fn paragraph_around(text: &str, selection: &str, limit: usize) -> String {
    let needle = selection.trim();
    let offset = if needle.is_empty() {
        0
    } else {
        text.find(needle).unwrap_or(0)
    };

    // blank lines separate paragraphs in every plain-text representation used here
    let start = text[..offset]
        .rfind("\n\n")
        .map(|index| index + 2)
        .or_else(|| text[..offset].rfind("\r\n\r\n").map(|index| index + 4))
        .unwrap_or(0);
    let end = text[offset..]
        .find("\n\n")
        .map(|index| offset + index)
        .or_else(|| text[offset..].find("\r\n\r\n").map(|index| offset + index))
        .unwrap_or(text.len());

    clip_around_selection(&text[start.min(end)..end], selection, limit)
}

/// Check whether an application identifier belongs to a web browser.
///
/// Address bar lookups are expensive, so the surrounding text capture only reads a URL from
/// applications that are known browsers.
///
/// @param app_id - executable path on Windows or bundle identifier on macOS
/// @returns whether the identifier looks like a browser
pub fn is_browser(app_id: &str) -> bool {
    const BROWSER_IDS: &[&str] = &[
        "chrome",
        "chromium",
        "msedge",
        "firefox",
        "brave",
        "opera",
        "vivaldi",
        "safari",
        "librewolf",
        "waterfox",
        // Arc and Zen expose their name inside the bundle identifier only
        "thebrowser",
        "zen-browser",
    ];

    // identifiers are split into path segments and bundle identifiers: "chrome.exe" becomes
    // "chrome" and "com.google.Chrome" keeps a "chrome" segment, so exact matches are enough
    app_id
        .to_lowercase()
        .split(['/', '\\', '.'])
        .any(|segment| BROWSER_IDS.contains(&segment))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn short_text_is_returned_without_ellipses() {
        let text = "  The container is running.  ";
        assert_eq!(
            clip_around_selection(text, "container", 100),
            "The container is running."
        );
    }

    #[test]
    fn long_text_is_centered_on_the_selection() {
        let text = format!("{}middle{}", "a".repeat(100), "b".repeat(100));
        let clipped = clip_around_selection(&text, "middle", 40);
        assert!(clipped.starts_with('…'));
        assert!(clipped.ends_with('…'));
        assert!(clipped.contains("middle"));
        assert_eq!(clipped.chars().count(), 42);
    }

    #[test]
    fn missing_selection_is_clipped_from_the_start() {
        let text = "x".repeat(100);
        assert_eq!(
            clip_around_selection(&text, "absent", 10),
            format!("{}…", "x".repeat(10))
        );
    }

    #[test]
    fn paragraph_is_trimmed_to_blank_line_boundaries() {
        let text = "First paragraph.\n\nThe container is ready.\n\nLast paragraph.";
        assert_eq!(
            paragraph_around(text, "container", 200),
            "The container is ready."
        );
    }

    #[test]
    fn paragraph_without_separators_keeps_the_whole_text() {
        let text = "no blank line here";
        assert_eq!(paragraph_around(text, "blank", 200), text);
    }

    #[test]
    fn multi_byte_text_is_clipped_on_character_boundaries() {
        let text = "中文".repeat(50);
        let clipped = clip_around_selection(&text, "中文中文", 11);
        assert!(clipped.chars().all(|c| c == '中' || c == '文' || c == '…'));
        assert_eq!(clipped.chars().count(), 12);
    }

    #[test]
    fn clip_at_keeps_the_window_around_a_known_offset() {
        let text = format!("{}needle{}", "前".repeat(100), "后".repeat(100));
        let offset = text.find("needle").expect("needle");
        let clipped = clip_at(&text, offset, 6, 40);
        assert!(clipped.starts_with('…'));
        assert!(clipped.ends_with('…'));
        assert!(clipped.contains("needle"));
        assert_eq!(clipped.chars().count(), 42);
    }

    #[test]
    fn clip_at_ignores_leading_whitespace() {
        let text = format!("   {}needle{}", "前".repeat(100), "后".repeat(100));
        let offset = text.find("needle").expect("needle");
        let clipped = clip_at(&text, offset, 6, 40);
        // the trimmed text starts after the blank prefix, so the window must still be centered
        let needle_at = clipped.chars().position(|c| c == 'n').expect("needle start");
        assert!(needle_at <= 20, "window is off-centre: {clipped}");
    }

    #[test]
    fn clip_at_short_text_is_returned_trimmed() {
        assert_eq!(clip_at("  text with needle  ", 12, 6, 200), "text with needle");
    }

    #[test]
    fn clip_at_handles_a_selection_longer_than_the_limit() {
        let text = format!("{}target{}", "a".repeat(50), "b".repeat(50));
        let offset = text.find("target").expect("target");
        let clipped = clip_at(&text, offset, 300, 100);
        // the selection does not fit, so the window starts at the selection and runs to the limit
        assert!(clipped.starts_with('…'));
        assert!(clipped.contains("target"));
        assert_eq!(clipped.chars().count(), 101);
    }

    #[test]
    fn read_window_covers_the_configured_limit() {
        // the platform lookup stays at least as wide as the limit so clipping still has text on
        // both sides; with the current 20-200 range the fixed floor covers every limit
        for limit in [CONTEXT_TEXT_LIMIT_MIN, CONTEXT_TEXT_LIMIT_DEFAULT, CONTEXT_TEXT_LIMIT_MAX] {
            assert!(context_window_radius(limit) >= limit);
            assert!(context_window_radius(limit) >= CONTEXT_WINDOW_RADIUS);
        }
    }

    #[test]
    fn paragraph_cap_stays_above_the_limit() {
        for limit in [CONTEXT_TEXT_LIMIT_MIN, CONTEXT_TEXT_LIMIT_DEFAULT, CONTEXT_TEXT_LIMIT_MAX] {
            assert!(context_paragraph_cap(limit) > limit);
        }
    }

    #[test]
    fn browsers_are_recognized_across_platform_identifiers() {
        assert!(is_browser("C:\\Program Files\\Google\\Chrome\\chrome.exe"));
        assert!(is_browser("com.google.Chrome"));
        assert!(is_browser("org.mozilla.firefox"));
        assert!(!is_browser("C:\\Code\\VSCode\\Code.exe"));
        assert!(!is_browser("com.apple.TextEdit"));
    }
}
