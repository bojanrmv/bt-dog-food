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

/** Never ends when the step is added. */
export function count(distance: number, step: number): number {
  let steps = 0;
  while (distance > 0) {
    distance -= step;
    steps += 1;
  }
  return steps;
}

/** Its test shares a spy between its runs, so it passes once per load. */
export function notify(send: (value: number) => void, value: number): void {
  if (value > 0) {
    send(value * 2);
  }
}
