/** A loop that never ends when its step changes. */
export function halvings(value: number): number {
  let count = 0;
  while (value > 0) {
    value -= 4;
    count++;
  }
  return count;
}
