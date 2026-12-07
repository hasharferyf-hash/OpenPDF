import { invoke } from "@tauri-apps/api/core";
import type { PageRange } from "./printRanges";

export interface NativePrintDocument {
  title: string;
  pageCount: number;
  currentPage: number;
}

export interface NativePrintSelection {
  id: number;
  ranges: PageRange[];
  paperWidthMm: number;
  paperHeightMm: number;
}

export type PreviewDecision =
  | { action: "print" | "settings"; ranges: PageRange[] }
  | { action: "cancel" };

export function previewNativePage(id: number, page: number): Promise<ArrayBuffer> {
  return invoke("preview_native_print", { id, page });
}

/** Use the same snapshot for the preview and the final print job. */
export async function printWithWindows(
  document: NativePrintDocument,
  getBytes: () => Promise<Uint8Array>,
  signal: AbortSignal,
  showPreview: (selection: NativePrintSelection) => Promise<PreviewDecision>,
  onPrinting: () => void,
): Promise<void> {
  if (signal.aborted) return;
  let selection = await invoke<NativePrintSelection | null>("choose_native_print", { ...document });
  if (!selection) return;
  const { id } = selection;
  let cancellation: Promise<unknown> | undefined;
  const cancel = () => cancellation ??= invoke("cancel_native_print", { id }).catch(console.error);
  let complete = false;
  signal.addEventListener("abort", cancel, { once: true });
  try {
    if (signal.aborted) return;
    const bytes = await getBytes();
    if (signal.aborted) return;
    await invoke("prepare_native_print", bytes, { headers: { "x-print-job": String(id) } });
    while (!signal.aborted) {
      const decision = await showPreview(selection);
      if (signal.aborted || decision.action === "cancel") return;
      if (decision.action === "settings") {
        const updated = await invoke<NativePrintSelection | null>("change_native_print_settings", {
          id, ranges: decision.ranges,
        });
        selection = updated ?? { ...selection, ranges: decision.ranges };
        continue;
      }
      onPrinting();
      await invoke("submit_native_print", { id, ranges: decision.ranges });
      complete = true;
      return;
    }
  } finally {
    signal.removeEventListener("abort", cancel);
    if (!complete) await cancel();
  }
}
