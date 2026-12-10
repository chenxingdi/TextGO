import type { SelectionContext } from '$lib/types';

/**
 * Derive the application name from a platform identifier.
 *
 * @param appId - executable path on Windows or bundle identifier on macOS
 * @returns bare application name, or an empty string when the identifier is missing
 */
export function appName(appId?: string): string {
  const value = appId?.trim();
  if (!value) {
    return '';
  }
  // executable paths end with the file name; bundle identifiers end with the application name
  const name =
    value
      .replace(/\.exe$/i, '')
      .split(/[\\/]/)
      .at(-1) ?? '';
  return name.includes('.') ? (name.split('.').at(-1) ?? name) : name;
}

/**
 * Read the surrounding text out of a captured context.
 *
 * @param context - captured context
 * @returns trimmed surrounding text, or an empty string when none was captured
 */
export function contextParagraph(context?: SelectionContext | null): string {
  return context?.paragraph?.trim() ?? '';
}
