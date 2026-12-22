import { describe, expect, it, vi } from "vitest";
import { add, count, firstPage, isAdult, notify } from "../src/calc";

describe("calc", () => {
  it("adds", () => {
    expect(add(2, 3)).toBe(5);
  });

  it("knows adults", () => {
    expect(isAdult(30)).toBe(true);
    expect(isAdult(10)).toBe(false);
  });

  it("starts at zero", () => {
    expect(firstPage().start).toBe(0);
  });

  it("counts steps", () => {
    expect(count(4, 2)).toBe(2);
  });

  const send = vi.fn();
  it("sends the double, once", () => {
    notify(send, 4);
    expect(send).toHaveBeenCalledTimes(1);
    expect(send).toHaveBeenCalledWith(8);
  });
});
