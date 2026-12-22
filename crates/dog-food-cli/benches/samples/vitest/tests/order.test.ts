import { expect, it } from "vitest";
import { quote } from "../src/order";

it("costs something", () => {
  expect(quote(100, 1)).not.toBe(0);
});
