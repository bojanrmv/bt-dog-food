import { expect, it } from "vitest";
import { edges, name, span } from "../src/limits";

it("starts with red", () => {
  expect(name(0)).toBe("red");
});

it("spans a week", () => {
  expect(span(0)).toBe(178);
});

it("has a low edge", () => {
  expect(edges.low).toBe(6);
});
