// Family floor contract for the vendored pre-paint loader.
//
// `res/theme-loader.js` is plana's static fork of hikari's
// `res/theme-loader.js` (plana carries NO hikari dependency — the sync is
// value-level and manual). Its floor triplet is the FLASH-PREVENTION
// contract: it must be byte-equal to the family stock floors, because the
// loader paints the canvas before any app bundle exists, and a divergence
// makes the first frame a different color than the theme applied a moment
// later (the 2026-11-29 family direction: the floors sit just off the
// scale's extremes — light paper gray / dark lifted ink — instead of pure
// white / pure black; hikari #1652).
//
// This file is standalone on purpose: the script under test is plain,
// dependency-free JS (no imports, no exports), so the harness only has to
// provide `window`, `document` and `localStorage` and can read the table
// exactly as the browser sees it.
import { readFileSync } from "node:fs";
import { dirname, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import { describe, expect, it } from "vitest";

const loaderPath = resolve(
  dirname(fileURLToPath(import.meta.url)),
  "../../res/theme-loader.js",
);
const loaderSource = readFileSync(loaderPath, "utf8");

/** The softened family floor pairing (hikari #1652 / plana #614 baseline). */
const DARK_FLOOR = [21, 24, 29]; // #15181D
const LIGHT_FLOOR = [246, 247, 249]; // #F6F7F9

interface RunResult {
  storage: Record<string, string>;
  vars: Map<string, string>;
}

/** Execute the vendored loader against a minimal DOM, exactly as a browser
 * would in the pre-paint phase: no theme globals declared by the page, so
 * the stock table is the one that gets painted. */
function runLoader(options: { mode?: string } = {}): RunResult {
  const storage: Record<string, string> = {};
  if (options.mode) storage["celestia-theme-mode"] = options.mode;
  const vars = new Map<string, string>();
  const documentElement = {
    style: {
      setProperty: (name: string, value: string) => {
        vars.set(name, value);
      },
    },
  };
  const fakeDocument = { documentElement };
  const fakeWindow = {} as Record<string, unknown>;
  const fakeLocalStorage = {
    getItem: (key: string) => (key in storage ? storage[key] : null),
  };
  // The loader is a browser script: it reaches for bare `window`,
  // `document` and `localStorage`. Provide them for the duration of the
  // call and restore whatever was there before.
  const previous = {
    window: (globalThis as Record<string, unknown>).window,
    document: (globalThis as Record<string, unknown>).document,
    localStorage: (globalThis as Record<string, unknown>).localStorage,
  };
  Object.assign(globalThis, {
    window: fakeWindow,
    document: fakeDocument,
    localStorage: fakeLocalStorage,
  });
  try {
    new Function(loaderSource)();
  } finally {
    Object.assign(globalThis, previous);
  }
  return { storage, vars };
}

/** Read the stock `default` theme's `bg` triplet out of the source table, so
 * the pin fails on the literal values even if the DOM run is stubbed away. */
function sourceFloor(mode: "dark" | "light"): string {
  const match = new RegExp(`${mode}:\\s*\\{[^}]*bg:\\s*\\[([^\\]]*)\\]`).exec(
    loaderSource,
  );
  if (!match) throw new Error(`no ${mode} bg triplet in res/theme-loader.js`);
  return match[1].split(",").map((part) => part.trim()).join(", ");
}

const rgb = (triplet: number[]) => `rgb(${triplet.join(",")})`;

describe("vendored loader floors = the softened family pairing", () => {
  it("pins the dark floor to the lifted-ink triplet #15181D", () => {
    expect(sourceFloor("dark")).toBe(DARK_FLOOR.join(", "));
  });

  it("pins the light floor to the paper-gray triplet #F6F7F9", () => {
    expect(sourceFloor("light")).toBe(LIGHT_FLOOR.join(", "));
  });

  it("keeps surfaces and primaries on their own slots (floors only move)", () => {
    // Surfaces and accents are NOT floor slots: soft surfaces stay #FFFFFF
    // in the light scheme and the navy surface stays in the dark scheme.
    expect(loaderSource).toContain("surface: [34, 40, 54]");
    expect(loaderSource).toContain("surface: [255, 255, 255]");
    expect(loaderSource).toContain("primary: [136, 192, 208]");
    expect(loaderSource).toContain("primary: [214, 51, 132]");
  });

  it("paints the dark floor before the app bundle exists", () => {
    const { vars } = runLoader({ mode: "dark" });
    expect(vars.get("--loader-bg")).toBe(rgb(DARK_FLOOR));
  });

  it("paints the light floor before the app bundle exists", () => {
    const { vars } = runLoader({ mode: "light" });
    expect(vars.get("--loader-bg")).toBe(rgb(LIGHT_FLOOR));
  });

  it("never lets a pure white or pure black floor back in", () => {
    const pure = ["rgb(0,0,0)", "rgb(255,255,255)"];
    for (const mode of ["dark", "light"] as const) {
      const { vars } = runLoader({ mode });
      expect(pure).not.toContain(vars.get("--loader-bg"));
    }
  });
});
