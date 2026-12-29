import { act, render } from "@testing-library/react";
import { expect, it, vi } from "vitest";
import type { AppSettings } from "../types/contracts";
import App from "./App";
import { useAppStore } from "./store";

it("keeps the look it was opened with until the settings arrive", () => {
  const root = document.documentElement;
  Object.assign(root.dataset, { theme: "dark", accent: "pink" });
  root.classList.add("reduce-motion");
  useAppStore.setState({ initialize: vi.fn() });
  render(<App />);
  expect(root.dataset).toMatchObject({ theme: "dark", accent: "pink" });
  expect(root).toHaveClass("reduce-motion");

  const settings = { theme: "light", accent: "violet", reducedMotion: false } as AppSettings;
  act(() => useAppStore.setState({ settings }));
  expect(root.dataset).toMatchObject({ theme: "light", accent: "violet" });
  expect(root).not.toHaveClass("reduce-motion");
});
