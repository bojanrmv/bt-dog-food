import { expect, it } from "vitest";
import { price } from "../src/price";

it("prices an order", () => {
  expect(price(20, true, "SAVE")).toBe(59);
  expect(price(10, true, "SPRING")).toBe(33);
  expect(price(20, false, "")).toBe(67);
  expect(price(50, false, "none")).toBe(100);
});
