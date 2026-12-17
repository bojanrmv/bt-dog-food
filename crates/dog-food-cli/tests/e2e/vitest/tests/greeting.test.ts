import { expect, it } from "vitest";
import { greeting } from "../lib/greeting";

it("greets", () => {
  expect(greeting("Ada")).toBe("Hello, Ada");
});
