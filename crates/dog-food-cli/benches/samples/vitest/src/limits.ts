/** Worked out once, while the module loads. */
export const names = ["red", "green", "blue", "cyan"];
export const hours = [24 * 7, 24 * 30, 24 * 365];
export const edges = { low: 10 - 4, high: 10 + 4, open: 3 < 4, closed: false };
const step = 5 * 2;

export function name(index: number): string {
  return names[index];
}

export function span(index: number): number {
  return hours[index] + step;
}
