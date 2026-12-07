export interface PageRange {
  first: number;
  last: number;
}

export function parsePrintRanges(input: string, count: number): PageRange[] | null {
  const parts = input.split(",");
  if (parts.length > 64) return null;
  const ranges: PageRange[] = [];
  for (const part of parts) {
    const match = /^(\d+)\s*(?:[-–—]\s*(\d+))?$/.exec(part.trim());
    if (!match) return null;
    const first = Number(match[1]);
    const last = Number(match[2] ?? match[1]);
    if (first < 1 || last < first || last > count) return null;
    ranges.push({ first, last });
  }
  ranges.sort((a, b) => a.first - b.first);
  const merged: PageRange[] = [];
  for (const range of ranges) {
    const last = merged.at(-1);
    if (last && range.first <= last.last + 1) last.last = Math.max(last.last, range.last);
    else merged.push(range);
  }
  return merged;
}

export const formatPrintRanges = (ranges: PageRange[]) =>
  ranges.map(({ first, last }) => first === last ? String(first) : `${first}-${last}`).join(", ");

export const printPageCount = (ranges: PageRange[]) =>
  ranges.reduce((total, { first, last }) => total + last - first + 1, 0);

export function pageAtPrintIndex(ranges: PageRange[], index: number): number | undefined {
  for (const { first, last } of ranges) {
    const length = last - first + 1;
    if (index < length) return first + index;
    index -= length;
  }
}
