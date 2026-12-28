import { PROMPT_MARK, SCRIPT_MARK, SEARCHER_MARK } from '$lib/constants';
import { appName } from '$lib/context';
import { isMouseShortcut } from '$lib/helpers';
import { ModelContextProtocol } from '$lib/icons';
import { guessNaturalLanguage, NATURAL_CASES } from '$lib/matcher';
import { m } from '$lib/paraglide/messages';
import {
  denoPath,
  entries,
  historySize,
  nodePath,
  prompts,
  pythonPath,
  scripts,
  searchers,
  smartContext
} from '$lib/stores.svelte';
import type {
  ActionFailure,
  Entry,
  Processor,
  Rule,
  Script,
  SelectionContext,
  TranslationPrompt,
  WindowPlacement
} from '$lib/types';
import { invoke } from '@tauri-apps/api/core';
import { openPath, openUrl } from '@tauri-apps/plugin-opener';
import { type } from '@tauri-apps/plugin-os';
import { memoize } from 'es-toolkit/function';
import {
  camelCase,
  constantCase,
  deburr,
  escape,
  kebabCase,
  lowerCase,
  pascalCase,
  reverseString,
  snakeCase,
  startCase,
  trim,
  trimEnd,
  trimStart,
  unescape,
  upperCase,
  words
} from 'es-toolkit/string';
import BrowsersIcon from 'phosphor-svelte/lib/BrowsersIcon';
import CopyIcon from 'phosphor-svelte/lib/CopyIcon';
import FolderOpenIcon from 'phosphor-svelte/lib/FolderOpenIcon';
import FunctionIcon from 'phosphor-svelte/lib/FunctionIcon';
import ScissorsIcon from 'phosphor-svelte/lib/ScissorsIcon';
import SelectionBackgroundIcon from 'phosphor-svelte/lib/SelectionBackgroundIcon';
import SwapIcon from 'phosphor-svelte/lib/SwapIcon';
import TrashIcon from 'phosphor-svelte/lib/TrashIcon';

/**
 * Executor function type.
 * Returns true if the action was handled, false otherwise.
 */
type Executor = (
  rule: Rule,
  entry: Entry,
  placement: WindowPlacement | undefined,
  request: { isCurrent: () => boolean; canApplyResult: () => boolean; onFailure?: FailureHandler }
) => Promise<boolean | string>;

/**
 * Receives why an action left no result.
 */
type FailureHandler = (failure: ActionFailure) => void | Promise<void>;

/**
 * Start a request shared across windows, invalidating earlier shortcut matching and prompt detection.
 *
 * @param automaticSelection - discard unfinished action output when a new automatic mouse capture begins
 * @returns synchronous check that becomes false when a newer request starts in any window
 * @throws if shared browser storage is unavailable
 */
export function createExecutionGuard(automaticSelection = false): () => boolean {
  const requestId = crypto.randomUUID();
  localStorage.setItem('executionRequestId', requestId);
  if (automaticSelection) localStorage.setItem('automaticSelectionId', requestId);
  return () => localStorage.getItem('executionRequestId') === requestId;
}

/**
 * Script execution result type.
 */
type Result = {
  // result text
  text: string;
  // error message
  error?: boolean;
  // error to show the user, when the message alone could mislead
  detail?: string;
};

// regular expressions to match URLs and file paths
const URL_REGEX =
  /https?:\/\/(?:www\.)?[-a-zA-Z0-9@:%._+~#=]{1,256}\.[a-zA-Z0-9()]{1,6}\b[-a-zA-Z0-9()@:%_+.~#?&/=]*/gm;
const PATH_REGEX =
  /(?:[a-zA-Z]:\\[^<>:"|?*\n\r/]+(?:\\[^<>:"|?*\n\r/]+)*|~?\/[^<>:"|?*\n\r\\]+(?:\/[^<>:"|?*\n\r\\]+)*)/gm;

/**
 * Check whether JavaScript code references the keyboard API.
 */
async function usesKeyboardApi(code: string): Promise<boolean> {
  const { javascriptLanguage } = await import('@codemirror/lang-javascript');
  const cursor = javascriptLanguage.parser.parse(code).cursor();

  while (cursor.next()) {
    if (cursor.name === 'VariableName' && code.slice(cursor.from, cursor.to) === '_keyboard') {
      return true;
    }
  }

  return false;
}

/**
 * Key that removes the current selection on this platform.
 *
 * The key labelled delete on a Mac keyboard reports as backspace, while the forward delete needs the
 * function key, so only Windows and Linux send the dedicated delete key.
 */
const DELETE_SELECTION_KEY = type() === 'macos' ? 'Backspace' : 'Delete';

/**
 * Default actions.
 */
export const DEFAULT_ACTIONS: Processor[] = [
  {
    value: 'copy',
    label: m.copy(),
    icon: CopyIcon,
    process: (text: string) => {
      if (text) {
        invoke('copy_text', { text });
      }
      return '';
    },
    builtIn: true,
    noResult: true
  },
  {
    value: 'cut',
    label: m.cut(),
    icon: ScissorsIcon,
    process: () => {
      invoke('send_cut_keys', { suspendShortcuts: true });
      return '';
    },
    builtIn: true,
    noResult: true
  },
  {
    value: 'paste',
    label: m.paste(),
    icon: SelectionBackgroundIcon,
    process: () => {
      invoke('send_paste_keys', { suspendShortcuts: true });
      return '';
    },
    builtIn: true,
    noResult: true
  },
  {
    value: 'set_context',
    label: m.set_context(),
    icon: ModelContextProtocol,
    process: (text: string) => {
      if (text) {
        invoke('set_manual_context', { text });
      }
      return '';
    },
    builtIn: true,
    noResult: true
  },
  {
    value: 'delete_text',
    label: m.delete_text(),
    icon: TrashIcon,
    process: (text: string) => {
      // deleting must not touch the clipboard, so send a key instead of cutting the selection;
      // without a selection the same key would remove the character after the cursor
      if (text) {
        invoke('send_key', { key: DELETE_SELECTION_KEY, modifiers: [] });
      }
      return '';
    },
    builtIn: true,
    noResult: true
  }
];

/**
 * General actions.
 */
export const GENERAL_ACTIONS: Processor[] = [
  {
    value: 'open_urls',
    label: m.open_urls(),
    icon: BrowsersIcon,
    process: (text: string) => {
      // extract all URLs in text
      const urls = text.match(URL_REGEX) || [];
      // open each URL
      urls.forEach((url) => {
        openUrl(url).catch((error) => {
          console.error(`Failed to open URL ${url}: ${error}`);
        });
      });
      return '';
    },
    builtIn: true,
    noResult: true
  },
  {
    value: 'open_paths',
    label: m.open_paths(),
    icon: FolderOpenIcon,
    process: (text: string) => {
      // extract all file paths in text
      const paths = text.match(PATH_REGEX) || [];
      // open each file path
      paths.forEach((path) => {
        openPath(path).catch((error) => {
          console.error(`Failed to open path ${path}: ${error}`);
        });
      });
      return '';
    },
    builtIn: true,
    noResult: true
  }
];

/**
 * Naming convention conversion actions.
 */
export const CONVERT_ACTIONS: Processor[] = [
  {
    value: 'camel_case',
    label: m.camel_case(),
    process: camelCase
  },
  {
    value: 'pascal_case',
    label: m.pascal_case(),
    process: pascalCase
  },
  {
    value: 'lower_case',
    label: m.lower_case(),
    process: lowerCase
  },
  {
    value: 'start_case',
    label: m.start_case(),
    process: startCase
  },
  {
    value: 'upper_case',
    label: m.upper_case(),
    process: upperCase
  },
  {
    value: 'snake_case',
    label: m.snake_case(),
    process: snakeCase
  },
  {
    value: 'kebab_case',
    label: m.kebab_case(),
    process: kebabCase
  },
  {
    value: 'constant_case',
    label: m.constant_case(),
    process: constantCase
  }
].map((a) => ({ ...a, icon: SwapIcon, builtIn: true }));

/**
 * Text processing actions.
 */
export const PROCESS_ACTIONS: Processor[] = [
  {
    value: 'words',
    label: m.words(),
    process: (text: string) => words(text).join(' ')
  },
  {
    value: 'reverse',
    label: m.reverse(),
    process: reverseString
  },
  {
    value: 'trim',
    label: m.trim(),
    process: trim
  },
  {
    value: 'ltrim',
    label: m.ltrim(),
    process: trimStart
  },
  {
    value: 'rtrim',
    label: m.rtrim(),
    process: trimEnd
  },
  {
    value: 'deburr',
    label: m.deburr(),
    process: deburr
  },
  {
    value: 'escape',
    label: m.escape(),
    process: escape
  },
  {
    value: 'unescape',
    label: m.unescape(),
    process: unescape
  }
].map((a) => ({ ...a, icon: FunctionIcon, builtIn: true }));

// memoized lookup function
const findBuiltinAction = memoize((action: string) =>
  [...DEFAULT_ACTIONS, ...GENERAL_ACTIONS, ...CONVERT_ACTIONS, ...PROCESS_ACTIONS].find((a) => a.value === action)
);

/**
 * Default executor - shows main window when no action is specified.
 */
const defaultExecutor: Executor = async (rule) => {
  if (rule.action === '') {
    await invoke('show_main_window');
    return true;
  }
  return false;
};

/**
 * Find the script an action runs.
 *
 * @param action - action ID
 * @returns script, or undefined for another kind of action or a deleted script
 */
function findScript(action: string): Script | undefined {
  if (!action.startsWith(SCRIPT_MARK)) {
    return undefined;
  }
  const scriptId = action.substring(SCRIPT_MARK.length);
  return scripts.current.find((s) => s.id === scriptId);
}

/**
 * Script executor - executes user-defined scripts.
 */
const scriptExecutor: Executor = async (rule, entry, placement, { canApplyResult, onFailure }) => {
  const script = findScript(rule.action);
  if (!script) {
    return false;
  }
  const scriptId = script.id;

  // keyboard scripts are side-effectful and must not run while generating previews
  if (rule.preview && script.lang === 'javascript' && (await usesKeyboardApi(script.script))) {
    return true;
  }

  console.debug(`Executing script: ${scriptId}`);
  const result = await executeScript(script, entry);
  if (!canApplyResult()) return true;
  // save history record
  entry.actionType = 'script';
  entry.actionLabel = scriptId;
  entry.result = result.text;
  entry.scriptLang = script.lang;
  if (rule.history) {
    saveHistory(entry);
  }
  if (!result.error) {
    // return result text in preview mode
    if (rule.preview) {
      return result.text;
    }
    if (rule.outputMode === 'replace') {
      // directly replace selected text
      await invoke('enter_text', {
        text: result.text,
        clipboard: rule.clipboard
      });
    } else if (rule.outputMode === 'popup') {
      // show popup window
      entry.copyOnPopup = rule.clipboard;
      await showPopup(entry, placement);
    } else if (rule.outputMode === undefined && rule.clipboard) {
      // copy result to clipboard
      await invoke('set_clipboard_text', { text: result.text });
    }
  } else {
    await onFailure?.({ kind: 'failed', detail: result.detail ?? result.text });
  }
  return true;
};

/**
 * Prompt executor - awaits language detection, then shows the popup if the request is still current.
 *
 * @param rule - action and history settings
 * @param entry - record to populate with rendered prompts
 * @param placement - optional popup window placement
 * @param isCurrent - checks whether the triggering selection has been superseded
 * @returns promise resolving to whether the prompt action was handled, including cancelled requests
 */
const promptExecutor: Executor = async (rule, entry, placement, { isCurrent }) => {
  if (!rule.action.startsWith(PROMPT_MARK)) {
    return false;
  }

  await prompts.ready;
  if (!isCurrent()) {
    return true;
  }
  const promptId = rule.action.substring(PROMPT_MARK.length);
  const prompt = prompts.current.find((p) => p.id === promptId);
  if (!prompt) {
    return false;
  }

  console.debug(`Generating prompt: ${promptId}`);
  if (smartContext.current) {
    entry.context = await captureContext();
  } else {
    entry.context = undefined;
  }
  if (!isCurrent()) {
    return true;
  }
  entry.contextVariable = /\{\{context\}\}/.test(prompt.prompt) || /\{\{context\}\}/.test(prompt.systemPrompt || '');
  if (prompt.targetLanguage) {
    entry.translation = {
      prompt: prompt.prompt,
      systemPrompt: prompt.systemPrompt,
      targetLanguage: prompt.targetLanguage
    };
    Object.assign(entry, await renderTranslationPrompt(entry, entry.translation));
  } else {
    entry.result = renderPrompt(prompt.prompt, entry);
    entry.systemPrompt = renderPrompt(prompt.systemPrompt || '', entry);
  }
  if (!isCurrent()) {
    return true;
  }
  // save history record
  entry.actionType = 'prompt';
  entry.actionLabel = promptId;
  entry.provider = prompt.provider;
  entry.model = prompt.model;
  entry.maxTokens = prompt.maxTokens;
  entry.temperature = prompt.temperature;
  entry.topP = prompt.topP;
  entry.customParams = prompt.customParams;
  if (rule.history) {
    saveHistory(entry);
  }
  // show popup window
  await showPopup(entry, placement);
  return true;
};

/**
 * Searcher executor - opens search URLs in specified browser.
 */
const searcherExecutor: Executor = async (rule, entry) => {
  if (!rule.action.startsWith(SEARCHER_MARK)) {
    return false;
  }

  const searcherId = rule.action.substring(SEARCHER_MARK.length);
  const searcher = searchers.current.find((s) => s.id === searcherId);
  if (!searcher) {
    return false;
  }

  console.debug(`Opening URLs for searcher: ${searcherId}`);
  // replace template parameters and split newline-separated URLs
  const urls = searcher.url
    .replace(/\{\{selection\}\}/g, encodeURIComponent(entry.selection.trim()))
    .replace(/\{\{clipboard\}\}/g, encodeURIComponent(entry.clipboard.trim()))
    .split(/\r\n?|\n/)
    .map((url) => url.trim())
    .filter(Boolean);
  // save history record
  entry.actionType = 'searcher';
  entry.actionLabel = searcherId;
  entry.result = urls.join('\n');
  if (rule.history) {
    saveHistory(entry);
  }
  // start every URL request so one failure does not prevent the others from opening
  await Promise.all(urls.map((url) => openUrl(url, searcher.browser)));
  return true;
};

/**
 * Builtin executor - executes built-in text processing actions.
 */
const builtinExecutor: Executor = async (rule, entry, placement) => {
  const builtin = findBuiltinAction(rule.action);
  if (!builtin) {
    return false;
  }

  console.debug(`Executing builtin action: ${rule.action}`);
  const result = builtin.process(entry.selection);
  // save history record
  entry.actionType = 'builtin';
  entry.actionLabel = builtin.label;
  entry.result = result;
  if (rule.history) {
    saveHistory(entry);
  }
  // return result text in preview mode
  if (rule.preview) {
    return result;
  }
  if (rule.outputMode === 'replace') {
    // directly replace selected text
    await invoke('enter_text', {
      text: result,
      clipboard: rule.clipboard
    });
  } else if (rule.outputMode === 'popup') {
    // show popup window
    entry.copyOnPopup = rule.clipboard;
    await showPopup(entry, placement);
  } else if (rule.outputMode === undefined && rule.clipboard) {
    // copy result to clipboard
    await invoke('set_clipboard_text', { text: result });
  }
  return true;
};

/**
 * Chain of executors to try.
 */
const EXECUTORS: Executor[] = [defaultExecutor, scriptExecutor, promptExecutor, searcherExecutor, builtinExecutor];

/**
 * Execute action.
 *
 * @param rule - rule object
 * @param selection - selected text
 * @param placement - optional placement for popup window
 * @param isCurrent - validity check from the triggering action; defaults to a new request except for background previews
 * @param onFailure - told why the action left no result, instead of rejecting or only logging it
 * @returns promise resolving to preview text, or an empty string when handled or superseded
 */
export async function execute(
  rule: Rule,
  selection: string,
  placement?: WindowPlacement,
  isCurrent: () => boolean = rule.preview ? () => true : createExecutionGuard(),
  onFailure?: FailureHandler
): Promise<string> {
  // Preserve ordinary in-flight actions. An automatic gesture explicitly supersedes
  // their output, including scripts that started before the switch was enabled.
  const captureId = localStorage.getItem('automaticSelectionId');
  const fromCapture = captureId !== null && captureId === localStorage.getItem('executionRequestId');
  const canApplyResult = () =>
    localStorage.getItem('automaticSelectionId') === captureId && (!fromCapture || isCurrent());
  const datetime = new Date().toISOString();
  const clipboard = await invoke<string>('get_clipboard_text');

  // generate record
  const entry: Entry = {
    id: crypto.randomUUID(),
    shortcut: rule.shortcut,
    caseLabel: rule.caseLabel,
    datetime: datetime,
    clipboard: clipboard,
    selection: selection
  };

  // execute executors in chain until one succeeds
  try {
    for (const executor of EXECUTORS) {
      if (!canApplyResult()) return '';
      const result = await executor(rule, entry, placement, { isCurrent, canApplyResult, onFailure });
      if (result) {
        return typeof result === 'string' ? result : '';
      }
    }
  } catch (error) {
    if (!onFailure) throw error;
    console.error(`Failed to execute ${rule.action}: ${error}`);
    await onFailure({ kind: 'failed', detail: String(error) });
    return '';
  }
  await onFailure?.({ kind: 'missing' });
  return '';
}

/**
 * Check whether an action only copies its result, leaving every application alone.
 *
 * Such an action can run while something else has the keyboard focus. Scripts for external runtimes
 * may simulate input on their own, and JavaScript through the keyboard API.
 *
 * @param rule - action and output settings
 * @returns promise resolving to whether the action does nothing but copy its result
 */
export async function onlyCopies(rule: Rule): Promise<boolean> {
  if (rule.outputMode !== undefined || !rule.clipboard) {
    return false;
  }
  const script = findScript(rule.action);
  if (script) {
    return script.lang === 'javascript' && !(await usesKeyboardApi(script.script));
  }
  return !!findBuiltinAction(rule.action);
}

/**
 * Show why an action left no result in the popup, above the text it was meant for.
 *
 * Text recognized in a screenshot is gone with its pin, unlike text selected in an application.
 *
 * @param rule - action that left no result
 * @param text - text the action was meant for
 * @param failure - what went wrong
 * @param placement - optional popup window placement
 */
export async function showFailure(
  rule: Rule,
  text: string,
  failure: ActionFailure,
  placement?: WindowPlacement
): Promise<void> {
  const action = describeAction(rule.action);
  let title = m.action_not_run(action);
  let detail: string;
  if (failure.kind === 'failed') {
    title = m.action_failed(action);
    detail = readableError(failure.detail);
  } else if (failure.kind === 'unfocused') {
    detail = m.action_unfocused();
  } else {
    detail = m.action_missing({ type: action.type });
  }
  const entry: Entry = {
    id: crypto.randomUUID(),
    shortcut: rule.shortcut,
    datetime: new Date().toISOString(),
    clipboard: '',
    selection: text,
    result: text,
    failure: { title, reason: summarizeError(detail), detail }
  };
  await showPopup(entry, placement);
}

/**
 * Name an action and its kind the way the settings do.
 *
 * @param action - action ID
 * @returns kind and name of the action
 */
function describeAction(action: string): { type: string; name: string } {
  const types: [string, string][] = [
    [SCRIPT_MARK, m.script()],
    [PROMPT_MARK, m.prompt()],
    [SEARCHER_MARK, m.search_action()]
  ];
  for (const [mark, type] of types) {
    if (action.startsWith(mark)) {
      return { type, name: action.substring(mark.length) };
    }
  }
  return { type: m.action(), name: findBuiltinAction(action)?.label ?? action };
}

/**
 * Get an error as plain text.
 *
 * Deno colors its errors, and Windows PowerShell wraps them in XML when its output is captured.
 *
 * @param error - error reported by a script runtime or the native side
 * @returns text without terminal colors and markup
 */
function readableError(error: string): string {
  let text = error;
  if (text.includes('#< CLIXML')) {
    const lines = [...text.matchAll(/<S S="Error">([^<]*)<\/S>/g)].map(([, line]) => line);
    if (lines.length > 0) {
      text = unescape(lines.join('')).replace(/_x([0-9A-F]{4})_/g, (_, code) =>
        String.fromCharCode(parseInt(code, 16))
      );
    }
  }
  return (
    text
      // eslint-disable-next-line no-control-regex
      .replace(/\x1b\[[0-9;]*m/g, '')
      // the popup already says that the script failed
      .replace(
        /^(?:Error: )?(?:JavaScript|Python|Shell script|PowerShell script) execution failed(?: in WebView)?:\s*/gm,
        ''
      )
      .trim()
  );
}

/**
 * Pick the line of an error that says what went wrong.
 *
 * JavaScript runtimes print it above the stack trace, Python below it, and PowerShell first, so
 * a line that starts with the name of an error is preferred to any position.
 *
 * @param detail - whole error text
 * @returns one line to show, or an empty string for an empty error
 */
function summarizeError(detail: string): string {
  const lines = detail
    .split(/\r\n?|\n/)
    .map((line) => line.trim())
    // stack frames and the notes Node.js ends its errors with
    .filter((line) => line && !/^(?:at |Node\.js v\d|\(Use `node )/.test(line));
  const line =
    lines.findLast((line) => /^(?:error: |[\w.]*(?:Error|Exception)\b)/.test(line)) ??
    // PowerShell quotes the code it stopped at in lines that start with a plus sign
    lines.at(lines.some((line) => line.startsWith('+ ')) ? 0 : -1) ??
    '';
  return line.replace(/^(?:error: )?(?:Uncaught )?(?:\(in promise\) )?/, '');
}

/**
 * Render translation templates asynchronously without mutating the entry.
 *
 * @param entry - snapshot of the source text and prompt variables
 * @param translation - original templates and selected target language
 * @param sourceLanguage - explicit source language; empty means detect with Lingua
 * @returns rendered prompts, or empty prompts for blank source text; native errors use the unknown fallback
 */
export async function renderTranslationPrompt(
  entry: Entry,
  translation: TranslationPrompt,
  sourceLanguage = ''
): Promise<{ result: string; systemPrompt: string }> {
  if (!entry.selection.trim()) {
    return { result: '', systemPrompt: '' };
  }
  const sourceCode = sourceLanguage || (await guessNaturalLanguage(entry.selection));
  const sourceValue =
    NATURAL_CASES.find(({ value }) => value === sourceCode)?.promptValue || 'Unknown (infer from source text)';
  const targetValue = NATURAL_CASES.find(({ value }) => value === translation.targetLanguage)?.promptValue || '';
  return {
    result: renderPrompt(translation.prompt, entry, sourceValue, targetValue),
    systemPrompt: renderPrompt(translation.systemPrompt || '', entry, sourceValue, targetValue)
  };
}

/**
 * Execute input script asynchronously, loading the WebView evaluator only when needed.
 *
 * @param script - script object
 * @param entry - record object
 * @returns promise resolving to the result or an error result if loading or execution fails
 */
async function executeScript(script: Script, entry: Entry): Promise<Result> {
  let webViewError: unknown;
  try {
    // get script language and code
    const { lang: language, script: code } = script;
    // prepare input data
    const data = {
      datetime: entry.datetime,
      clipboard: entry.clipboard,
      selection: entry.selection
    };

    if (language === 'javascript') {
      // keyboard simulation is only available in the WebView environment
      const hasKeyboardApi = await usesKeyboardApi(code);
      const useWebView = hasKeyboardApi || (!nodePath.current && !denoPath.current);

      if (useWebView) {
        try {
          // load the script environment only when executing JavaScript in the WebView
          const { evaluateAction } = await import('$lib/evaluator');
          console.debug('Executing JavaScript in WebView');
          return { text: await evaluateAction(data, code) };
        } catch (error) {
          if (hasKeyboardApi) {
            throw new Error(`JavaScript execution failed in WebView: ${String(error)}`, { cause: error });
          }
          console.error(`Failed to execute JavaScript in WebView: ${error}`);
          webViewError = error;
        }
      }

      // execute JavaScript in backend
      const result = await invoke<string>('execute_javascript', {
        code: code,
        data: JSON.stringify(data),
        nodePath: nodePath.current,
        denoPath: denoPath.current
      });
      return { text: result };
    } else if (language === 'python') {
      // execute Python in backend
      const result = await invoke<string>('execute_python', {
        code: code,
        data: JSON.stringify(data),
        pythonPath: pythonPath.current
      });
      return { text: result };
    } else if (language.endsWith('shell')) {
      // execute Shell/PowerShell in backend
      const result = await invoke<string>(`execute_${language}`, {
        code: code,
        data: JSON.stringify(data)
      });
      return { text: result };
    } else {
      throw new Error(`unsupported script language: ${language}`);
    }
  } catch (error) {
    let detail: string | undefined;
    if (webViewError instanceof ReferenceError || webViewError instanceof SyntaxError) {
      // the script may be written for the runtime tried next, so that one's error matters as well
      detail = `${webViewError}\n\n${error}`;
    } else if (webViewError !== undefined) {
      // the script itself failed, even if the runtime tried next is only reported missing
      detail = String(webViewError);
    }
    return { text: String(error), error: true, detail };
  }
}

/**
 * Read the context captured by the backend when the selection was made.
 *
 * @returns captured context, or undefined when nothing usable was captured
 */
async function captureContext(): Promise<SelectionContext | undefined> {
  try {
    const context = await invoke<SelectionContext>('get_selection_context');
    const empty = !context || (!context.title && !context.url && !context.paragraph);
    // kept even when it carries only a title or URL: the prompt variables may still use them, while
    // the automatic context block and the popup chip go by the surrounding text alone
    return empty ? undefined : context;
  } catch (error) {
    console.error(`Failed to read selection context: ${error}`);
    return undefined;
  }
}

/**
 * Render the input prompt and return the result.
 *
 * @param template - prompt template
 * @param entry - record object
 * @param sourceLanguage - detected source language
 * @param targetLanguage - selected target language
 * @returns rendering result
 */
export function renderPrompt(template: string, entry: Entry, sourceLanguage = '', targetLanguage = ''): string {
  let result = template;

  // use regular expression to replace template parameters
  result = result.replace(/\{\{clipboard\}\}/g, entry.clipboard);
  result = result.replace(/\{\{selection\}\}/g, entry.selection);
  result = result.replace(/\{\{datetime\}\}/g, entry.datetime);
  result = result.replace(/\{\{sourceLanguage\}\}/g, sourceLanguage);
  result = result.replace(/\{\{targetLanguage\}\}/g, targetLanguage);
  result = result.replace(/\{\{context\}\}/g, entry.context?.paragraph ?? '');
  result = result.replace(/\{\{title\}\}/g, entry.context?.title ?? '');
  result = result.replace(/\{\{url\}\}/g, entry.context?.url ?? '');
  result = result.replace(/\{\{app\}\}/g, appName(entry.context?.appId));

  return result;
}

/**
 * Save entry to history.
 *
 * The captured context is deliberately left out: window titles and surrounding text can contain
 * private information and are not needed to replay a record.
 *
 * @param entry - record object to save
 */
function saveHistory(entry: Entry): void {
  // eslint-disable-next-line @typescript-eslint/no-unused-vars
  const { context: _context, contextVariable: _contextVariable, ...record } = entry;
  entries.current.unshift(record);
  // remove excess records
  if (entries.current.length > historySize.current) {
    entries.current = entries.current.slice(0, historySize.current);
  }
}

/**
 * Show popup window.
 *
 * @param entry - record object to display
 * @param placement - optional placement for popup window
 */
async function showPopup(entry: Entry, placement?: WindowPlacement): Promise<void> {
  try {
    if (placement) {
      await invoke('show_popup_sameplace', {
        payload: JSON.stringify(entry),
        placement: placement
      });
    } else {
      await invoke('show_popup', {
        payload: JSON.stringify(entry),
        mouse: isMouseShortcut(entry.shortcut)
      });
    }
  } catch (error) {
    console.error(`Failed to show popup window: ${error}`);
  }
}
