import { cleanup, render } from "@solidjs/testing-library";
import { afterEach, describe, expect, test } from "vitest";
import type { ProviderId } from "../generated";
import { providerShortName } from "../lib/format";
import { ProviderGlyph } from "./Icons";

describe("extensible providers GUI helpers", () => {
  afterEach(cleanup);

  test("renders distinct monochrome glyphs for all 11 built-ins and fallback for custom:*", () => {
    const builtins: readonly ProviderId[] = [
      "claude_pro",
      "google_ultra",
      "chat_gpt_plus",
      "open_code_go",
      "grok_ultra",
      "git_hub_copilot",
      "openrouter",
      "kimi",
      "deepseek",
      "cursor",
      "aider",
    ];
    const markup = new Set<string>();
    for (const id of builtins) {
      const { container } = render(() => <ProviderGlyph id={id} />);
      const svg = container.querySelector("svg");
      expect(svg, `expected SVG glyph for ${id}`).not.toBeNull();
      markup.add(svg?.innerHTML ?? "");
      cleanup();
    }
    expect(markup.size).toBe(builtins.length);

    const { container: customA } = render(() => <ProviderGlyph id="custom:my-api" />);
    const svgA = customA.querySelector("svg");
    expect(svgA).not.toBeNull();
    const htmlA = svgA?.innerHTML ?? "";
    expect(markup.has(htmlA)).toBe(false);
    cleanup();

    const { container: customB } = render(() => <ProviderGlyph id="custom:other-tool" />);
    expect(customB.querySelector("svg")?.innerHTML).toBe(htmlA);
  });

  test("maps short names for all 11 built-ins and strips custom: prefix", () => {
    const expected: ReadonlyArray<readonly [ProviderId, string]> = [
      ["claude_pro", "Claude"],
      ["google_ultra", "Gemini"],
      ["chat_gpt_plus", "Codex"],
      ["open_code_go", "OpenCode"],
      ["grok_ultra", "Grok"],
      ["git_hub_copilot", "Copilot"],
      ["openrouter", "OpenRouter"],
      ["kimi", "Kimi"],
      ["deepseek", "DeepSeek"],
      ["cursor", "Cursor"],
      ["aider", "Aider"],
      ["custom:my-api", "my-api"],
      ["custom:acme_llm", "acme_llm"],
    ];
    for (const [id, name] of expected) {
      expect(providerShortName(id)).toBe(name);
    }
  });
});
