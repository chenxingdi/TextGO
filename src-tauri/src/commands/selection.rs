use crate::clipboard_context;
use crate::clipboard_watch;
use crate::commands::clipboard::{
    capture_automatic_clipboard, get_clipboard_text, with_clipboard_backup, CopyGuard,
};
use crate::commands::keyboard::{configured_copy_insert, send_copy_keys_with};
use crate::commands::shortcut::ShortcutHandlerGuard;
use crate::error::AppError;
use crate::platform::{self, SelectionContext};
use crate::selection_profile;
use crate::{
    CONTEXT_CLIPBOARD, CONTEXT_CLIPBOARD_AGE_MAX, CONTEXT_CLIPBOARD_AGE_MIN,
    CONTEXT_CLIPBOARD_MAX_AGE_SECS, CONTEXT_FINISHED, CONTEXT_GENERATION, CONTEXT_LIMIT,
    CONTEXT_SOURCE, CONTEXT_SOURCE_ACCESSIBILITY, CONTEXT_SOURCE_CLIPBOARD, FORCE_GET_SELECTION,
    SELECTION_CONTEXT_CACHE,
};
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

// how long a selection waits for its context before the popup opens without it; only covers the
// moment the capture thread needs to record the foreground window and reach the accessibility tree
const CONTEXT_INLINE_BUDGET: Duration = Duration::from_millis(50);

// how long reading the context waits for a capture that is still running
const CONTEXT_READ_BUDGET: Duration = Duration::from_millis(1500);

// poll interval while waiting for a capture to finish
const CONTEXT_WAIT_INTERVAL: Duration = Duration::from_millis(5);

// how often a copy waits for the clipboard counter to move
const CLIPBOARD_CHECK_INTERVAL: Duration = Duration::from_millis(10);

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

    // the moment the user selected, used to decide whether a copy is still fresh enough
    let selection_at = Instant::now();

    // everything this capture writes (the selection copy and the restore) advances the counter and
    // must not be mistaken for a copy the user made
    let _observation = clipboard_watch::suspend_observation();

    // the clipboard channel is only read when it is the selected context source
    let clipboard_allowed = CONTEXT_SOURCE.load(Ordering::Relaxed) == CONTEXT_SOURCE_CLIPBOARD
        && CONTEXT_CLIPBOARD.load(Ordering::Relaxed)
        && CONTEXT_LIMIT.load(Ordering::Relaxed) > 0;

    // Ordinary reads keep the existing suspension. An automatic read must still see
    // the physical third click while a double-click copy is being processed.
    let _guard = (!guard.is_automatic()).then(ShortcutHandlerGuard::suspend);
    if !guard.can_read() {
        return Ok(Some(String::new()));
    }

    // drop the context of the previous selection before looking up the new one
    if let Ok(mut cache) = SELECTION_CONTEXT_CACHE.lock() {
        *cache = None;
    }

    // try using platform native API to get selected text first
    let automatic = guard.is_automatic();
    if let Some(text) = native_result(platform::get_selection(automatic).ok().flatten(), automatic)
    {
        guard.cache_selection(None);
        // Read the old clipboard before an automatic copy replaces it with the selection, so a
        // clipboard-context capture can still find the paragraph the user copied earlier.
        let previous_text = clipboard_allowed.then(get_clipboard_text).and_then(Result::ok);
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

        // Capturing the surrounding text must not depend on how the selection was triggered.
        // An ordinary keyboard read uses CopyGuard::ordinary(), so gating this on
        // should_copy_selection would skip accessibility's paragraph and leave the popup without
        // context.
        if text.is_empty() {
            return Ok(Some(text));
        }
        let app_id = platform::get_frontmost_app_id().unwrap_or_default();
        let text = with_context(text, previous_text, selection_at, clipboard_allowed, &app_id).await;
        return Ok(Some(text));
    }

    // if force get selection is disabled, skip clipboard fallback
    if !FORCE_GET_SELECTION.load(Ordering::Relaxed) {
        return Err("Native API failed and clipboard fallback is disabled".into());
    }

    // if native API fails, fall back to clipboard method
    warn!("Failed to get selection natively, fallback to clipboard method");

    // the application identifier decides how long its copies have to be waited for and which
    // surrounding-text channels are worth trying; the lookup costs well under a millisecond
    let app_id = platform::get_frontmost_app_id().unwrap_or_default();
    let previous_text = get_clipboard_text().ok().filter(|text| !text.is_empty());
    let Some(text) = get_selection_fallback(app, mouse, &app_id, guard).await? else {
        return Ok(None);
    };
    let text = confirmed_fallback(text, || guard.can_read());
    Ok(Some(
        with_context(text, previous_text, selection_at, clipboard_allowed, &app_id).await,
    ))
}

fn confirmed_fallback(text: String, source_allowed: impl FnOnce() -> bool) -> String {
    if text.is_empty() || source_allowed() {
        text
    } else {
        String::new()
    }
}

/// Start capturing the context of the current selection and wait a short budget for it.
///
/// The capture runs on its own thread: the surrounding text is read through the accessibility
/// tree, and a single call there can block for hundreds of milliseconds or longer. The toolbar must
/// not wait for that, so the selected text is returned as soon as the budget passes; the popup
/// reads the result through `get_selection_context`, which waits for the capture to finish. The
/// source application still owns focus when the thread starts, which the window title and the
/// focused element both depend on.
///
/// @param text - selected text that was just obtained
/// @param previous_text - text the clipboard held before the selection copy, if any
/// @param selection_at - moment the user made the selection
/// @param clipboard_allowed - whether the clipboard channel is enabled by the settings
/// @param app_id - identifier of the application the selection came from
/// @returns the same text, unchanged
async fn with_context(
    text: String,
    previous_text: Option<String>,
    selection_at: Instant,
    clipboard_allowed: bool,
    app_id: &str,
) -> String {
    let generation =
        start_context_capture(&text, previous_text, selection_at, clipboard_allowed, app_id);
    wait_for_context(generation, inline_budget(app_id)).await;
    text
}

/// How long this selection may wait for its context before the toolbar opens without it.
///
/// The wait only helps an application whose capture finishes almost immediately. A Qt4 reader needs
/// hundreds of milliseconds for the same capture, so waiting for it on every selection would add
/// the whole budget to every toolbar for a result that never arrives in time. Once a capture has
/// overrun the budget for an application, its next selection does not wait at all: the popup still
/// reads the finished capture through `get_selection_context`.
///
/// @param app_id - identifier of the application the selection came from
/// @returns the longest time to wait for the capture
fn inline_budget(app_id: &str) -> Duration {
    if selection_profile::capture_is_slow(app_id) {
        Duration::ZERO
    } else {
        CONTEXT_INLINE_BUDGET
    }
}

/// Start the background capture of the surrounding context.
///
/// Older captures are superseded: their result is dropped instead of overwriting the cache, and the
/// generation advances so the popup only waits for the newest one.
///
/// @param selection - selected text, used by the fallbacks that locate it in the application
/// @param previous_text - text the clipboard held before the selection copy, if any
/// @param selection_at - moment the user made the selection
/// @param clipboard_allowed - whether the clipboard channel is enabled by the settings
/// @param app_id - identifier of the application, used to remember how slow its capture is
/// @returns generation of the started capture
fn start_context_capture(
    selection: &str,
    previous_text: Option<String>,
    selection_at: Instant,
    clipboard_allowed: bool,
    app_id: &str,
) -> u64 {
    let generation = CONTEXT_GENERATION
        .fetch_add(1, Ordering::AcqRel)
        .wrapping_add(1);
    if let Ok(mut cache) = SELECTION_CONTEXT_CACHE.lock() {
        *cache = None;
    }

    // context capture disabled: the cache stays empty and no thread is started
    if CONTEXT_LIMIT.load(Ordering::Relaxed) == 0 {
        CONTEXT_FINISHED.fetch_max(generation, Ordering::AcqRel);
        return generation;
    }

    let selection = selection.to_string();
    let app_id = app_id.to_string();
    std::thread::spawn(move || {
        // records the finish even when the capture panics, so the popup stops waiting
        let _finished = ContextCompletion(generation);
        let started_at = Instant::now();
        let context = capture_context(&selection, previous_text, selection_at, clipboard_allowed);
        // remember whether this application can answer inside the inline budget, so its next
        // selection does not wait for a capture that is known to overrun it
        selection_profile::record_capture_speed(
            &app_id,
            started_at.elapsed() > CONTEXT_INLINE_BUDGET,
        );
        // a newer selection, or turning the channel off, has already cleared the cache; its owner
        // writes the entry now
        if CONTEXT_GENERATION.load(Ordering::Acquire) == generation
            && CONTEXT_LIMIT.load(Ordering::Relaxed) > 0
        {
            if let Ok(mut cache) = SELECTION_CONTEXT_CACHE.lock() {
                *cache = Some(context);
            }
        }
    });

    generation
}

/// Mark a capture as finished, including when it panics.
struct ContextCompletion(u64);

impl Drop for ContextCompletion {
    fn drop(&mut self) {
        CONTEXT_FINISHED.fetch_max(self.0, Ordering::AcqRel);
    }
}

/// Wait for a capture to finish, up to the given budget.
///
/// @param generation - capture generation to wait for
/// @param budget - longest time to wait
async fn wait_for_context(generation: u64, budget: Duration) {
    let deadline = Instant::now() + budget;
    while CONTEXT_FINISHED.load(Ordering::Acquire) < generation {
        if Instant::now() >= deadline {
            return;
        }
        tokio::time::sleep(CONTEXT_WAIT_INTERVAL).await;
    }
}

/// Capture the surrounding context of the focused selection while the source application still
/// owns focus, and return it for the popup that is about to open.
///
/// Only the selected source is read: accessibility (UIA on Windows, AX on macOS) or the clipboard.
/// The two channels are never mixed and no capability detection is performed - an application that
/// cannot answer the selected channel simply yields no context.
///
/// The capture is best-effort: failures only leave the context empty and never block the selection.
///
/// @param selection - selected text, used by the fallbacks that locate it in the application
/// @param previous_text - text the clipboard held before the selection copy, if any
/// @param selection_at - moment the user made the selection
/// @param clipboard_allowed - whether clipboard context is enabled and selected in the settings
/// @returns captured context, with empty fields when nothing could be read
fn capture_context(
    selection: &str,
    previous_text: Option<String>,
    selection_at: Instant,
    clipboard_allowed: bool,
) -> SelectionContext {
    let limit = CONTEXT_LIMIT.load(Ordering::Relaxed);
    if limit == 0 {
        return SelectionContext::default();
    }

    if CONTEXT_SOURCE.load(Ordering::Relaxed) == CONTEXT_SOURCE_CLIPBOARD {
        return capture_clipboard_context(selection, previous_text, selection_at, limit, clipboard_allowed);
    }

    // Accessibility is the other source. It is used as-is, with no attempt to detect whether the
    // source application supports it.
    let context = match platform::get_selection_context(limit, selection) {
        Ok(context) => context,
        Err(error) => {
            debug!("Failed to capture selection context: {}", error);
            return SelectionContext::default();
        }
    };

    debug!("Captured selection context from {:?}", context.app_id);
    context
}

/// Capture surrounding text from a copy the user made shortly before the selection.
///
/// A fresh copy that contains the selection is the exact text the user had on the clipboard, so a
/// usable copy is the only source of surrounding text here. When no usable copy exists the
/// paragraph stays empty.
///
/// @param selection - selected text, used to locate it inside the copy
/// @param previous_text - text the clipboard held before the selection copy, if any
/// @param selection_at - moment the user made the selection
/// @param limit - maximum characters kept from the copied text
/// @param clipboard_allowed - whether the clipboard channel is enabled by the settings
/// @returns captured context, with empty fields when nothing could be read
fn capture_clipboard_context(
    selection: &str,
    previous_text: Option<String>,
    selection_at: Instant,
    limit: usize,
    clipboard_allowed: bool,
) -> SelectionContext {
    let mut context = SelectionContext {
        app_id: platform::get_frontmost_app_id().unwrap_or_default(),
        ..SelectionContext::default()
    };

    if !clipboard_allowed {
        return context;
    }

    let max_age = Duration::from_secs(CONTEXT_CLIPBOARD_MAX_AGE_SECS.load(Ordering::Relaxed));
    match clipboard_watch::fresh_change(selection_at, max_age) {
        // the recorded moment belongs to the text it copied; anything written afterwards leaves
        // content on the clipboard that the moment does not describe
        Some(change) if !clipboard_watch::holds_copy(change) => debug!(
            "Clipboard changed after copy #{}, not used as context",
            change.sequence
        ),
        Some(change) => {
            // prefer the text this selection already read back as a backup; reading again is
            // only needed when the selection came from the native path
            let copied = previous_text
                .or_else(|| get_clipboard_text().ok())
                .filter(|copied| !copied.trim().is_empty());

            if let Some(copied) = copied {
                if let Some(paragraph) = clipboard_context::paragraph_in(&copied, selection, limit) {
                    debug!("Context recovered from clipboard change #{}", change.sequence);
                    context.paragraph = paragraph;
                } else {
                    debug!(
                        "Clipboard copy #{} cannot locate the selection, not used as context",
                        change.sequence
                    );
                }
            } else {
                debug!(
                    "Clipboard copy #{} carries no text, not used as context",
                    change.sequence
                );
            }
        }
        None => debug!(
            "No clipboard copy within {}s, not used as context",
            max_age.as_secs()
        ),
    }

    context
}

#[cfg(test)]
mod context_tests {
    use super::*;

    #[test]
    fn a_usable_copy_is_found_even_when_the_selection_came_from_native_api() {
        let copied = "A longer copied sentence that contains the selected words along with context";
        let selection = "selected words";
        let paragraph = clipboard_context::paragraph_in(copied, selection, 60);

        assert!(
            paragraph.as_deref().is_some_and(|text| text.contains(selection)),
            "a copied sentence must still be usable as context from the native selection path"
        );
    }
}

/// Get the context captured together with the current selection.
///
/// The capture starts as soon as the selection is made and may still be running; this waits for it
/// within a bounded time, so a slow accessibility provider cannot hold the request forever.
///
/// @returns captured context, or empty fields when nothing was captured
#[tauri::command]
pub async fn get_selection_context() -> Result<SelectionContext, AppError> {
    let generation = CONTEXT_GENERATION.load(Ordering::Acquire);
    wait_for_context(generation, CONTEXT_READ_BUDGET).await;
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

/// Select where surrounding text comes from.
///
/// Accessibility and clipboard are exclusive: choosing one stops reading the other, and no attempt
/// is made to detect whether the source application supports the chosen source.
///
/// @param source - "accessibility" (UIA/AX) or "clipboard"
#[tauri::command]
pub fn set_context_source(source: String) -> Result<(), AppError> {
    let source = if source == "clipboard" {
        CONTEXT_SOURCE_CLIPBOARD
    } else {
        CONTEXT_SOURCE_ACCESSIBILITY
    };
    CONTEXT_SOURCE.store(source, Ordering::Relaxed);
    // switch away from the clipboard channel must not leave an observed copy behind
    if source != CONTEXT_SOURCE_CLIPBOARD {
        clipboard_watch::clear();
    }
    Ok(())
}

/// Enable or disable using clipboard copies as surrounding text.
///
/// @param enabled - whether copies made just before a selection may provide context
#[tauri::command]
pub fn set_context_clipboard(enabled: bool) -> Result<(), AppError> {
    CONTEXT_CLIPBOARD.store(enabled, Ordering::Relaxed);
    if !enabled {
        // turning the channel off must not leave an observed copy behind
        clipboard_watch::clear();
    }
    Ok(())
}

/// Set how long a clipboard copy stays usable as surrounding text.
///
/// @param seconds - validity window in seconds, clamped to the supported range
#[tauri::command]
pub fn set_context_clipboard_max_age(seconds: u64) -> Result<(), AppError> {
    let seconds = seconds.clamp(CONTEXT_CLIPBOARD_AGE_MIN, CONTEXT_CLIPBOARD_AGE_MAX);
    CONTEXT_CLIPBOARD_MAX_AGE_SECS.store(seconds, Ordering::Relaxed);
    Ok(())
}

/// Get selected text through clipboard.
async fn get_selection_fallback(
    app: AppHandle,
    mouse: bool,
    app_id: &str,
    guard: CopyGuard,
) -> Result<Option<String>, AppError> {
    guard.cache_selection(None);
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

    let app_id = app_id.to_string();
    with_clipboard_backup(true, move || {
        let app_id = app_id.clone();
        async move {
        // Qt4 based readers such as GoldenDict ignore Ctrl+C and copy with Ctrl+Insert only, so an
        // ordinary read tries both combinations. The one that worked last time goes first: starting
        // with the combination the application ignores costs a full timeout on every selection.
        let max_wait_ms = MAX_WAIT_TIME.load(Ordering::Relaxed);
        let timeout = Duration::from_millis(max_wait_ms);
        let insert = preferred_copy_insert();
        let configured = copy_selection(&app, mouse, insert, timeout, &app_id, &guard).await;

        #[cfg(target_os = "macos")]
        let selected_text = configured;

        #[cfg(not(target_os = "macos"))]
        let selected_text = if configured.is_empty() && guard.can_read() {
            debug!("Preferred copy shortcut produced no text, retrying with the other one");
            let other = !insert;
            let text = copy_selection(&app, mouse, other, SECOND_ATTEMPT_WAIT, &app_id, &guard).await;
            if !text.is_empty() {
                COPY_COMBINATION.store(u8::from(other), Ordering::Relaxed);
            }
            text
        } else {
            configured
        };

        if selected_text.is_empty() {
            warn!(
                "Clipboard did not change within {} ms, possibly no text selected",
                max_wait_ms
            );
        } else {
            guard.cache_selection(Some(&selected_text));
            // adjust max wait time for next time
            MAX_WAIT_TIME
                .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |current| {
                    if current > 200 {
                        Some((current - 100).max(200))
                    } else {
                        Some(current)
                    }
                })
                .ok();
        }

        Ok(selected_text)
        }
    })
    .await
    .map(Some)
}

// A sent system shortcut cannot be recalled. Keep the backup until the target
// publishes its text or the normal copy timeout expires, even if the switch changes.
pub(super) async fn wait_for_copied_text(
    max_wait_ms: u64,
    mut read: impl FnMut() -> Result<String, AppError>,
    accept: impl FnOnce() -> bool,
) -> String {
    const INTERVAL_MS: u64 = 5;
    for _ in 0..max_wait_ms / INTERVAL_MS {
        tokio::time::sleep(Duration::from_millis(INTERVAL_MS)).await;
        if let Ok(text) = read() {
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

/// Send one copy combination and wait for the clipboard to publish the selection.
///
/// @param app - application handle, used to send the keys on the main thread
/// @param mouse - whether the selection came from a mouse gesture
/// @param insert - send Ctrl+Insert instead of Ctrl+C; ignored on macOS
/// @param timeout - how long the clipboard may take to publish the copied text
/// @param guard - guard describing the current copy generation
/// @returns copied text, or an empty string when the combination copied nothing
async fn copy_selection(
    app: &AppHandle,
    mouse: bool,
    insert: bool,
    timeout: Duration,
    app_id: &str,
    guard: &CopyGuard,
) -> String {
    // Windows: wait for the clipboard counter to move instead of opening the clipboard. Reading
    // while a Qt4 reader (GoldenDict) is still publishing is what crashes it, so the sequence
    // number - a plain Win32 counter that never opens the clipboard - decides when the copy landed.
    #[cfg(target_os = "windows")]
    let baseline = platform::clipboard_change_count();

    let _ = app.run_on_main_thread(move || {
        // mouse-triggered selections don't need to release modifier keys
        let _ = send_copy_keys_with(insert, Some(false), Some(!mouse));
    });

    #[cfg(target_os = "windows")]
    {
        let deadline = Instant::now() + timeout;
        let mut published = false;
        while Instant::now() < deadline {
            tokio::time::sleep(CLIPBOARD_CHECK_INTERVAL).await;
            if platform::clipboard_change_count() != baseline {
                published = true;
                break;
            }
        }
        if !published {
            return String::new();
        }

        // the counter moves before the owner finishes publishing; a browser is readable almost
        // immediately, a Qt4 reader needs the full wait
        tokio::time::sleep(Duration::from_millis(selection_profile::settle_ms(app_id))).await;
    }

    // other platforms keep the older behaviour: poll the clipboard until the selection appears
    #[cfg(not(target_os = "windows"))]
    let _ = app_id;

    let max_wait_ms = timeout.as_millis().max(1) as u64;
    wait_for_copied_text(max_wait_ms, get_clipboard_text, || guard.can_read()).await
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
