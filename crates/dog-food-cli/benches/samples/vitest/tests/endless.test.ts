import { expect, it } from "vitest";
import { halvings } from "../src/endless";

it("takes four steps from sixteen", () => {
  expect(halvings(16)).toBe(4);
});
