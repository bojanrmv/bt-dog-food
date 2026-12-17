export interface Page {
  start: number;
}

export function add(a: number, b: number): number {
  return a + b;
}

/** No test tries exactly 18. */
export function isAdult(age: number): boolean {
  return age >= 18;
}

/** No test calls it. */
export function half(value: number): number {
  return value / 2;
}

/** `{}` is not a Page: the compiler rejects that mutant. */
export function firstPage(): Page {
  return { start: 0 };
}
