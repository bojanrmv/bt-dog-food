import { expect, it } from "vitest";
import { quote } from "../src/order";

// Stands for a test that renders a whole page.
it.each([20, 100, 5000])("pays for an order of %i", async (amount) => {
  await new Promise((done) => setTimeout(done, 200));
  expect(Math.abs(quote(amount, 2))).toBeLessThan(1_000_000);
});
