import assert from "node:assert/strict";
import test from "node:test";
import { loadModule } from "./load-module.mjs";

const { parsePrintRanges, formatPrintRanges, pageAtPrintIndex, printPageCount } =
  await loadModule("src/services/pdf/printRanges.ts", {});

test("normalizes duplicate, adjacent, and out-of-order ranges", () => {
  const ranges = parsePrintRanges("190, 15 – 17, 19, 16, 18", 200);
  assert.equal(formatPrintRanges(ranges), "15-19, 190");
  assert.equal(printPageCount(ranges), 6);
});

test("rejects malformed and out-of-bounds range selections", () => {
  for (const input of ["", "0", "1,", "2-1", "2-201", "1e2", "-5", "1,,2", "1.5"]) {
    assert.equal(parsePrintRanges(input, 200), null, input);
  }
  assert.equal(parsePrintRanges(Array(65).fill("1").join(","), 200), null);
});

test("navigates between selected pages without expanding the gaps", () => {
  const ranges = parsePrintRanges("2-3, 10000", 10000);
  assert.equal(pageAtPrintIndex(ranges, 0), 2);
  assert.equal(pageAtPrintIndex(ranges, 1), 3);
  assert.equal(pageAtPrintIndex(ranges, 2), 10000);
  assert.equal(pageAtPrintIndex(ranges, 3), undefined);
});
