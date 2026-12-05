import { ocrEngine, ocrLanguage, paddleModel } from '$lib/stores.svelte';
import type { OcrResult } from '$lib/types';
import { invoke } from '@tauri-apps/api/core';

/**
 * Recognize text in a pinned screenshot.
 *
 * @param captureId - pinned capture; fails if it has been closed or replaced
 * @returns recognized text, one detected line per row, and the position of each line
 */
export async function recognizeCapture(captureId: number): Promise<OcrResult> {
  await Promise.all([ocrEngine.ready, ocrLanguage.ready, paddleModel.ready]);
  const engine = ocrEngine.current === 'paddle_builtin' ? 'paddle_builtin' : 'system';
  return invoke<OcrResult>('recognize_captured_image', {
    engine,
    captureId,
    // only Windows OCR takes a language; Apple Vision and PaddleOCR detect it automatically
    language: engine === 'system' ? ocrLanguage.current || null : null,
    model: paddleModel.current
  });
}
