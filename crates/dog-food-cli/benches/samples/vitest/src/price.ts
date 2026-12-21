/** Many mutants on few tests. */
export function price(amount: number, member: boolean, code: string): number {
  let total = amount * 3 + 7;
  if (member && amount > 10) {
    total = total - amount / 5;
  }
  if (code === "SAVE" || code === "SPRING") {
    total = total - 4;
  }
  return total > 100 ? 100 : total;
}
