import { expect, it } from "vitest";
import { firstValue } from "../src/table";

it("reads the first value", () => {
  expect(firstValue()).toBe(6);
});
