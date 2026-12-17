/** Runs once, while the module loads. */
function build(): number[] {
  const first = 2 * 3;
  const second = 10 - 4;
  return [first, second];
}

const table = build();

/** The tests read only the first value. */
export function firstValue(): number {
  return table[0];
}
