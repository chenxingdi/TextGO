use crate::clipboard_watch;
use crate::commands::clipboard::{
    capture_automatic_clipboard, read_clipboard_selection, CopyGuard, ReadStart,
};
use crate::commands::keyboard::{configured_copy_insert, send_copy_keys_with};
use crate::commands::shortcut::ShortcutHandlerGuard;
use crate::error::AppError;
use crate::platform::{self, SelectionContext};
use crate::selection_profile;
use crate::{CONTEXT_LIMIT, FORCE_GET_SELECTION, MANUAL_CONTEXT, SELECTION_CONTEXT_CACHE};
use clipboard_rs::Clipboard;
use log::{debug, warn};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering};
use std::time::{Duration, Instant};
use tauri::AppHandle;

// maximum wait time in milliseconds for clipboard to update
const COPY_TIMEOUT_MS: u64 = 1000;
static MAX_WAIT_TIME: AtomicU64 = AtomicU64::new(COPY_TIMEOUT_MS);

// time the second copy combination may take: the first one already proved the application ignores
// it, so this attempt only has to cover a copy that works
#[cfg(not(target_os = "macos"))]
const SECOND_ATTEMPT_WAIT: Duration = Duration::from_millis(400);

// copy combination that produced text last, so it is tried first on the next selection
const COPY_COMBINATION_UNKNOWN: u8 = u8::MAX;
static COPY_COMBINATION: AtomicU8 = AtomicU8::new(COPY_COMBINATION_UNKNOWN);

fn should_copy_selection(enabled: bool, text: &str) -> bool {
    enabled && !text.is_empty()
}

// An empty result from the focused control is authoritative for automatic copies.
fn native_result(text: Option<String>, automatic: bool) -> Option<String> {
    text.filter(|text| automatic || !text.is_empty())
}

/// Get selected text.
#[tauri::command]
pub async fn get_selection(app: AppHandle, mouse: Option<bool>) -> Result<String, AppError> {
    let mouse = mouse.unwrap_or(false);
    // An ordinary read always has its clipboard fallback.
    Ok(read_selection(app, mouse, CopyGuard::ordinary())
        .await?
        .unwrap_or_default())
}

/// Returns `None` when an automatic capture cannot back up the clipboard. Its caller
/// then lets the frontend read the selection as it does with the feature off.
pub(crate) async fn read_selection(
    app: AppHandle,
    mouse: bool,
    guard: CopyGuard,
) -> Result<Option<String>, AppError> {
    // catch a copy the monitor has not polled yet; the monitor runs every 250 ms, and looking once
    // here keeps a copy made moments before the selection from being missed
    clipboard_watch::observe_now();

    // everything this capture writes (the selection copy and the restore) advances the counter and
    // must not be mistaken for a copy the user made
    let _observation = clipboard_watch::suspend_observation();

    // Manual context is consumed by exactly one selection. Take it before any clipboard work so
    // the popup for this selection can show it and the AI request can inject it. When context is
    // disabled the saved text is left in place instead of being silently wasted.
    let manual_context = if CONTEXT_LIMIT.load(Ordering::Relaxed) > 0 {
        take_manual_context()
    } else {
        None
    };

    // Ordinary reads keep the existing suspension. An automatic read must still see
    // the physical third click while a double-click copy is being processed.
    let _guard = (!guard.is_automatic()).then(ShortcutHandlerGuard::suspend);
    // A manual copy from here on is of the selection being read, and a fallback keeps it.
    // Automatic reads track manual copies in their own capture.
    let start = (!guard.is_automatic()).then(ReadStart::now);
    if !guard.can_read() {
        return Ok(Some(String::new()));
    }

    // Drop the context of the previous selection before looking up the new one. A manual context
    // stays in the cache as the context for this selection.
    if manual_context.is_none() {
        if let Ok(mut cache) = SELECTION_CONTEXT_CACHE.lock() {
            *cache = None;
        }
    } else if let Ok(mut cache) = SELECTION_CONTEXT_CACHE.lock() {
        *cache = manual_context.clone();
    }

    // The platform selection API is still used to read the selected text. What is removed is the
    // automatic UIA context lookup: text around the selection now comes only from the manual slot.
    let automatic = guard.is_automatic();
    if let Some(text) =
        native_result(platform::get_selection(automatic).ok().flatten(), automatic)
    {
        guard.forget_selection();
        if should_copy_selection(automatic, &text) {
            let selected = text.clone();
            match guard
                .update_clipboard(move |clipboard| Ok(clipboard.set_text(selected)?))
                .await
            {
                Ok(false) => return Ok(Some(String::new())),
                Err(e) => warn!("Failed to copy selected text to clipboard: {e}"),
                Ok(true) => (),
            }
        }

        if text.is_empty() {
            return Ok(Some(text));
        }
        return Ok(Some(text));
    }

    // if force get selection is disabled, skip clipboard fallback
    if !FORCE_GET_SELECTION.load(Ordering::Relaxed) {
        return Err("Native API failed and clipboard fallback is disabled".into());
    }

    // if native API fails, fall back to clipboard method
    warn!("Failed to get selection natively, fallback to clipboard method");

    // the application identifier decides how long its copies have to be waited for
    let app_id = platform::get_frontmost_app_id().unwrap_or_default();
    let Some(text) = get_selection_fallback(app, mouse, &app_id, guard, start).await? else {
        return Ok(None);
    };
    Ok(Some(confirmed_fallback(text, || guard.can_read())))
}

fn confirmed_fallback(text: String, source_allowed: impl FnOnce() -> bool) -> String {
    if text.is_empty() || source_allowed() {
        text
    } else {
        String::new()
    }
}

/// Get the context used by the current selection.
///
/// Context is now manual only. The toolbar action stores text in the manual slot; the next
/// selection consumes it and places it in the cache, where the popup and AI requests read it.
///
/// @returns captured context, or empty fields when the selection had no manual context
#[tauri::command]
pub fn get_selection_context() -> Result<SelectionContext, AppError> {
    Ok(SELECTION_CONTEXT_CACHE
        .lock()
        .ok()
        .and_then(|cache| cache.as_ref().cloned())
        .unwrap_or_default())
}

/// Set the maximum number of characters captured from around the selection.
///
/// @param limit - character limit; zero disables context capture
#[tauri::command]
pub fn set_context_limit(limit: usize) -> Result<(), AppError> {
    let limit = limit.clamp(0, platform::CONTEXT_TEXT_LIMIT_MAX);
    CONTEXT_LIMIT.store(limit, Ordering::Relaxed);
    Ok(())
}

/// Save the selected text as the context for the next selection.
///
/// Text is clipped to the configured surrounding-text limit. A new save replaces the old one.
/// The context is consumed by the next selection and does not persist after that.
///
/// @param text - text to keep as manual context
#[tauri::command]
pub fn set_manual_context(text: String) -> Result<(), AppError> {
    let limit = CONTEXT_LIMIT.load(Ordering::Relaxed);
    let clipped = if limit == 0 || text.chars().count() <= limit {
        text.trim().to_owned()
    } else {
        let clipped: String = text.trim().chars().take(limit).collect();
        format!("{clipped}…")
    };
    if let Ok(mut slot) = MANUAL_CONTEXT.lock() {
        *slot = (!clipped.is_empty()).then_some(clipped);
    }
    Ok(())
}

/// Read whether a manual context is waiting for the next selection.
///
/// @returns the saved context text, or an empty string when none is saved
#[tauri::command]
pub fn get_manual_context() -> Result<String, AppError> {
    Ok(MANUAL_CONTEXT
        .lock()
        .ok()
        .and_then(|slot| slot.clone())
        .unwrap_or_default())
}

/// Take the manual context, leaving the slot empty for later selections.
fn take_manual_context() -> Option<SelectionContext> {
    let text = MANUAL_CONTEXT
        .lock()
        .ok()
        .and_then(|mut slot| slot.take())?;
    Some(SelectionContext {
        paragraph: Some(text),
        ..SelectionContext::default()
    })
}

/// Get selected text through clipboard.
async fn get_selection_fallback(
    app: AppHandle,
    mouse: bool,
    app_id: &str,
    guard: CopyGuard,
    start: Option<ReadStart>,
) -> Result<Option<String>, AppError> {
    guard.forget_selection();
    if let CopyGuard::Automatic(_, source) = guard {
        // A normal Shift+click often releases Shift just after mouse-up. Give it
        // time before using WM_COPY for controls whose modifiers remain held.
        #[cfg(target_os = "windows")]
        for _ in 0..20 {
            if !platform::copy_modifier_down() || !guard.is_current() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
        return capture_automatic_clipboard(
            guard,
            Duration::from_millis(COPY_TIMEOUT_MS),
            move |allowed| async move {
                let (sender, receiver) = tokio::sync::oneshot::channel();
                app.run_on_main_thread(move || {
                    let _ = sender.send(platform::send_automatic_copy(source, allowed));
                })?;
                receiver.await.map_err(|error| error.to_string())?
            },
        )
        .await;
    }

    let start = start.unwrap_or_else(ReadStart::now);
    let max_wait_ms = MAX_WAIT_TIME.load(Ordering::Relaxed);
    let settle = Duration::from_millis(selection_profile::settle_ms(app_id));

    // Qt4 based readers such as GoldenDict ignore Ctrl+C and copy with Ctrl+Insert only, so an
    // ordinary read tries both combinations. The one that worked last time goes first: starting
    // with the combination the application ignores costs a full timeout on every selection.
    let insert = preferred_copy_insert();
    let selected_text = read_clipboard_selection(guard, start, max_wait_ms, settle, false, || {
        let _ = app.run_on_main_thread(move || {
            let _ = send_copy_keys_with(insert, Some(false), Some(!mouse));
        });
    })
    .await?;

    #[cfg(not(target_os = "macos"))]
    let selected_text = if selected_text.is_empty() && guard.can_read() {
        debug!("Preferred copy shortcut produced no text, retrying with the other one");
        let other = !insert;
        let text = read_clipboard_selection(
            guard,
            ReadStart::now(),
            SECOND_ATTEMPT_WAIT.as_millis() as u64,
            settle,
            false,
            || {
                let _ = app.run_on_main_thread(move || {
                    let _ = send_copy_keys_with(other, Some(false), Some(!mouse));
                });
            },
        )
        .await?;
        if !text.is_empty() {
            COPY_COMBINATION.store(u8::from(other), Ordering::Relaxed);
        }
        text
    } else {
        selected_text
    };
    if selected_text.is_empty() {
        warn!(
            "Clipboard did not change within {} ms, possibly no text selected",
            max_wait_ms
        );
    } else {
        MAX_WAIT_TIME
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |current| {
                (current > 200).then(|| (current - 100).max(200))
            })
            .ok();
    }
    Ok(Some(selected_text))
}

// A sent system shortcut cannot be recalled. Keep the backup until the target
// publishes its text or the normal copy timeout expires, even if the switch changes.
pub(super) async fn wait_for_copied_text(
    max_wait_ms: u64,
    check_in_place: bool,
    mut read: impl FnMut(bool) -> Result<String, AppError>,
    accept: impl FnOnce() -> bool,
) -> String {
    const INTERVAL_MS: u64 = 5;
    const IN_PLACE_INTERVAL_MS: u64 = 40;
    let attempts = max_wait_ms / INTERVAL_MS;
    for attempt in 0..attempts {
        tokio::time::sleep(Duration::from_millis(INTERVAL_MS)).await;
        // AppKit can update text in place. On Windows leave the clipboard free
        // for the source, then request delayed rendering once before timing out.
        let probe_unchanged = attempt + 1 == attempts
            || (check_in_place && attempt % (IN_PLACE_INTERVAL_MS / INTERVAL_MS) == 0);
        if let Ok(text) = read(probe_unchanged) {
            if !text.is_empty() {
                return if accept() { text } else { String::new() };
            }
        }
    }
    String::new()
}

// Automatic fallbacks are serialized by the clipboard transaction.
pub(crate) static AUTOMATIC_COPY_KEYS: AtomicBool = AtomicBool::new(false);

pub(super) struct AutomaticCopyKeys;

impl AutomaticCopyKeys {
    pub(super) fn start() -> Self {
        AUTOMATIC_COPY_KEYS.store(true, Ordering::Relaxed);
        Self
    }
}

impl Drop for AutomaticCopyKeys {
    fn drop(&mut self) {
        AUTOMATIC_COPY_KEYS.store(false, Ordering::Relaxed);
    }
}

/// Whether the next copy attempt should send Ctrl+Insert.
///
/// The combination that produced text last time goes first: applications implement one of the two,
/// and starting with the one the source application ignores costs a full timeout.
///
/// @returns whether Ctrl+Insert is tried first
fn preferred_copy_insert() -> bool {
    match COPY_COMBINATION.load(Ordering::Relaxed) {
        COPY_COMBINATION_UNKNOWN => configured_copy_insert(),
        known => known == 1,
    }
}

#[cfg(test)]
#[test]
fn auto_copy_preserves_whitespace_and_ignores_empty_selections() {
    for selection in [" ", "\t", "\r\n", "  word\n"] {
        assert!(should_copy_selection(true, selection));
        assert!(!should_copy_selection(false, selection));
    }
    assert!(!should_copy_selection(true, ""));
}

#[cfg(test)]
#[test]
fn only_nonempty_fallbacks_recheck_the_source_before_dispatch() {
    assert!(confirmed_fallback(String::new(), || panic!("no result to dispatch")).is_empty());
    assert_eq!(confirmed_fallback(" text ".into(), || true), " text ");
    assert!(confirmed_fallback(" text ".into(), || false).is_empty());
}

#[cfg(test)]
#[test]
fn only_automatic_reads_treat_a_confirmed_empty_selection_as_final() {
    for automatic in [true, false] {
        assert_eq!(native_result(None, automatic), None);
        assert_eq!(
            native_result(Some(" ".into()), automatic).as_deref(),
            Some(" ")
        );
        assert_eq!(
            native_result(Some(String::new()), automatic).as_deref(),
            automatic.then_some("")
        );
    }
}
