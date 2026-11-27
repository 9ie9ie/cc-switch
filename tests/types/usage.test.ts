import { describe, expect, it } from "vitest";
import { APP_IDS } from "@/config/appSpecs";
import {
  KNOWN_APP_TYPES,
  getCacheWriteAvailability,
  hasUsageTokens,
  isUnpricedUsage,
  omitsCacheWrites,
} from "@/types/usage";

describe("KNOWN_APP_TYPES", () => {
  it("matches the default app order in APP_IDS", () => {
    expect(KNOWN_APP_TYPES).toEqual(
      APP_IDS.filter((app) =>
        (KNOWN_APP_TYPES as readonly string[]).includes(app),
      ),
    );
  });
});

describe("getCacheWriteAvailability", () => {
  it("distinguishes cache-write support across fixed protocols", () => {
    expect(getCacheWriteAvailability(["claude"])).toBe("ok");
    expect(getCacheWriteAvailability(["codex"])).toBe("ok");
    expect(getCacheWriteAvailability(["claude", "codex"])).toBe("ok");
    expect(getCacheWriteAvailability(["pi"])).toBe("partial");
    expect(getCacheWriteAvailability(["codex", "gemini"])).toBe("partial");
    expect(getCacheWriteAvailability(["gemini", "grokbuild"])).toBe("na");
    expect(getCacheWriteAvailability([])).toBe("ok");
  });

  it("treats a zero cache write as unreported only for Gemini and Grok Build", () => {
    expect(omitsCacheWrites("codex")).toBe(false);
    expect(omitsCacheWrites("claude")).toBe(false);
    expect(omitsCacheWrites("gemini")).toBe(true);
    expect(omitsCacheWrites("grokbuild")).toBe(true);
  });
});

describe("reasoning-only usage", () => {
  it.each([undefined, 0, 516])(
    "preserves reasoning count %s when detecting unpriced usage",
    (reasoningOutputTokens) => {
      const log = {
        inputTokens: 0,
        outputTokens: 0,
        cacheReadTokens: 0,
        cacheCreationTokens: 0,
        reasoningOutputTokens,
        totalCostUsd: "0",
        statusCode: 200,
      };
      expect(hasUsageTokens(log)).toBe(reasoningOutputTokens === 516);
      expect(isUnpricedUsage(log)).toBe(reasoningOutputTokens === 516);
    },
  );
});
