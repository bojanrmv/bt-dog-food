/** Tests reach all of it and check little: most of its mutants survive. */
export function quote(amount: number, items: number): number {
  let quote = (amount * 3) / 100 + items * 2;
  if (amount > 1000) {
    quote -= amount / 200;
  }
  return quote + 4;
}
