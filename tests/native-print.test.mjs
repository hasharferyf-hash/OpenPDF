import assert from "node:assert/strict";
import test from "node:test";
import { loadModule } from "./load-module.mjs";

const document = { title: "Sample.pdf", pageCount: 200, currentPage: 15 };
const selection = {
  id: 0, ranges: [{ first: 15, last: 15 }], paperWidthMm: 210, paperHeightMm: 297,
};

test("previews the snapshot before submitting the explicitly confirmed ranges", async () => {
  const calls = [];
  const bytes = new Uint8Array([37, 80, 68, 70]);
  let confirm;
  const settings = new Promise((resolve) => { confirm = resolve; });
  const finalRanges = [{ first: 15, last: 18 }, { first: 190, last: 190 }];
  const { printWithWindows } = await loadModule("src/services/pdf/nativePrint.ts", {
    "@tauri-apps/api/core": { invoke(command, payload, options) {
      calls.push(command);
      if (command === "choose_native_print") {
        assert.deepEqual({ ...payload }, document);
        return settings;
      }
      if (command === "prepare_native_print") {
        assert.equal(payload, bytes);
        assert.equal(options.headers["x-print-job"], "0");
      }
      if (command === "submit_native_print") assert.deepEqual({ ...payload }, { id: 0, ranges: finalRanges });
    } },
  });
  const job = printWithWindows(document, async () => {
    calls.push("serialize annotations");
    return bytes;
  }, new AbortController().signal, async (jobSelection) => {
    assert.equal(jobSelection, selection);
    calls.push("show preview");
    return { action: "print", ranges: finalRanges };
  }, () => calls.push("show progress"));
  assert.deepEqual(calls, ["choose_native_print"]);
  confirm(selection);
  await job;
  assert.deepEqual(calls, [
    "choose_native_print", "serialize annotations", "prepare_native_print", "show preview",
    "show progress", "submit_native_print",
  ]);
});

test("dismissed print dialog never prepares document bytes", async () => {
  const commands = [];
  const { printWithWindows } = await loadModule("src/services/pdf/nativePrint.ts", {
    "@tauri-apps/api/core": { invoke: async (command) => { commands.push(command); return null; } },
  });
  await printWithWindows(
    document, () => assert.fail("serialize after cancel"),
    new AbortController().signal, () => assert.fail("preview after cancel"), () => assert.fail("progress after cancel"),
  );
  assert.deepEqual(commands, ["choose_native_print"]);
});

test("a failed snapshot releases the accepted printer job", async () => {
  const commands = [];
  const { printWithWindows } = await loadModule("src/services/pdf/nativePrint.ts", {
    "@tauri-apps/api/core": { invoke: async (command, options) => {
      commands.push(command);
      if (command === "choose_native_print") return { ...selection, id: 123 };
      assert.equal(options.id, 123);
    } },
  });
  await assert.rejects(
    printWithWindows(document, async () => { throw new Error("snapshot failed"); },
      new AbortController().signal, () => assert.fail("preview after snapshot error"), () => {}),
    /snapshot failed/,
  );
  assert.deepEqual(commands, ["choose_native_print", "cancel_native_print"]);
});

test("reopening Windows settings keeps the same snapshot and cancelling it restores the preview", async () => {
  const commands = [];
  const ranges = [{ first: 22, last: 25 }];
  const bytes = new Uint8Array([1]);
  let settingsCount = 0;
  let previews = 0;
  const { printWithWindows } = await loadModule("src/services/pdf/nativePrint.ts", {
    "@tauri-apps/api/core": { invoke: async (command, options, request) => {
      commands.push(command);
      if (command === "choose_native_print") return selection;
      if (command === "prepare_native_print") {
        assert.equal(options, bytes);
        assert.equal(request.headers["x-print-job"], "0");
      }
      if (command === "change_native_print_settings") {
        assert.deepEqual({ ...options }, { id: 0, ranges });
        return settingsCount++ ? { ...selection, ranges, paperWidthMm: 297, paperHeightMm: 210 } : null;
      }
      if (command === "cancel_native_print") assert.equal(options.id, 0);
    } },
  });
  await printWithWindows(document, async () => {
    commands.push("snapshot");
    return bytes;
  }, new AbortController().signal, async ({ id, ranges: previewRanges, paperWidthMm, paperHeightMm }) => {
    assert.equal(id, 0);
    if (previews++ === 0) return { action: "settings", ranges };
    assert.equal(previewRanges, ranges);
    if (previews === 2) {
      assert.deepEqual([paperWidthMm, paperHeightMm], [210, 297]);
      return { action: "settings", ranges };
    }
    assert.deepEqual([paperWidthMm, paperHeightMm], [297, 210]);
    return { action: "cancel" };
  }, () => assert.fail("printed without final confirmation"));
  assert.deepEqual(commands, [
    "choose_native_print", "snapshot", "prepare_native_print",
    "change_native_print_settings", "change_native_print_settings", "cancel_native_print",
  ]);
});

test("requests only the displayed preview page and returns the raw PNG response", async () => {
  const png = new ArrayBuffer(8);
  const { previewNativePage } = await loadModule("src/services/pdf/nativePrint.ts", {
    "@tauri-apps/api/core": { invoke: async (command, payload) => {
      assert.equal(command, "preview_native_print");
      assert.deepEqual({ ...payload }, { id: 2, page: 190 });
      return png;
    } },
  });
  assert.equal(await previewNativePage(2, 190), png);
});
