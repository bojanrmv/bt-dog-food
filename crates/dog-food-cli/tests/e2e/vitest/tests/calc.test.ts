import { describe, expect, it } from "vitest";
import { add, count, firstPage, isAdult } from "../src/calc";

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
});
