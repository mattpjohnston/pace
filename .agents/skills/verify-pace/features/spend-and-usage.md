# Local usage and spend analytics

Usage and spend analytics aggregate local session logs into token counts, cache hit ratios, and API-equivalent USD estimates across providers, models, and projects in both the CLI (`pace spend` / `pace usage`) and the GUI `Usage & Spend` tab.

## Sub-features

- `spend-cli-groupings` summarizes token totals, cache hit rate, and daily activity by `provider`, `model`, or `project`, plus structured `--format json` (`--json`), `--format toon`, and the `pace usage` alias.
- `spend-gui-chart` opens `Usage & Spend`, displays token-first KPIs in Paper Mono and active burn rate, and scrubs individual days on the `Daily spend activity chart` via keyboard.
- `spend-gui-periods-and-breakdowns` switches lookback periods (`7d`, `30d`, `90d`) and breakdown groupings (`Providers`, `Models`, `Projects`).
- `spend-popover-strip` enables the opt-in `Show today's spend in popover` switch and displays the `Today` spend strip in the `376px` popover.

## How to get to it (user POV)

- Run `pace spend [--days 7|30|90] [--by provider|model|project] [--format text|json|toon | --json]` or `pace usage` in a terminal.
- In the GUI popover, expand a provider trace drawer and click `Usage ›`, or open Settings and choose the `Usage & Spend` tab (`/?window=settings&tab=spend`).
- Toggle `Show today's spend in popover` inside `Usage & Spend` (or `Appearance`) to display the compact footer strip on the popover.

## Driving it with verify-pace

Preconditions:

- Isolated instance launched with `--fixture full_active` and GUI enabled, verified with `verify-pace doctor --run-dir "$RUN_DIR"`.

- **CLI spend text, alias, and JSON.** Query provider, model, project breakdowns and structured JSON against the copied fixture. Run:
  ```sh
  .agents/skills/verify-pace/scripts/verify-pace cli \
    --run-dir "$RUN_DIR" --with-fixture --evidence spend-provider \
    --expect-contains "pace spend — last 30d" --expect-contains "Claude" --expect-contains "222K tok" \
    -- spend --days 30 --by provider

  .agents/skills/verify-pace/scripts/verify-pace cli \
    --run-dir "$RUN_DIR" --with-fixture --evidence spend-model \
    --expect-contains "claude-sonnet-4-6" \
    -- usage --days 30 --by model

  .agents/skills/verify-pace/scripts/verify-pace cli \
    --run-dir "$RUN_DIR" --with-fixture --evidence spend-json \
    --expect-json-eq window_days=30 --expect-json-eq today.total_tokens=221600 \
    -- spend --days 30 --json

  .agents/skills/verify-pace/scripts/verify-pace cli \
    --run-dir "$RUN_DIR" --with-fixture --evidence spend-toon \
    --expect-contains "window_days: 30" --expect-contains "today,221600,0.221675" --expect-contains "claude_pro,claude-sonnet-4-6,201700" \
    -- spend --days 30 --format toon

  .agents/skills/verify-pace/scripts/verify-pace cli \
    --run-dir "$RUN_DIR" --with-fixture --evidence usage-toon \
    --expect-contains "window_days: 30" --expect-contains "today,221600,0.221675" \
    -- usage --days 30 --format toon

  .agents/skills/verify-pace/scripts/verify-pace cli \
    --run-dir "$RUN_DIR" --with-fixture --expect-exit 2 --evidence spend-format-conflict \
    -- spend --days 30 --json --format toon
  ```
  The text, JSON, and TOON commands exit `0` and agree on totals and model attribution, while combining `--json` with `--format toon` fails with exit `2`.
- **GUI Usage & Spend chart, periods, breakdowns, and opt-in popover strip.** Navigate from the popover trace drawer (`Usage ›`) into `Usage & Spend`, scrub the daily chart via keyboard (`End`, `ArrowLeft`), switch lookback periods (`7d`, `90d`, `30d`) and breakdown tabs (`Models`, `Projects`), enable `Show today's spend in popover`, and return to the `376px` popover to confirm the strip appears. Run:
  ```sh
  .agents/skills/verify-pace/scripts/verify-pace browser \
    --run-dir "$RUN_DIR" \
    --route "/" \
    --viewport 376x540 \
    --evidence spend-gui-flow \
    --screenshot --aria \
    --expect-no-overflow \
    --actions-json '[
      {"op":"assert_count","testId":"popover-spend-strip","count":0},
      {"op":"click","role":"button","name":"Show Claude trace"},
      {"op":"resize","width":720,"height":560},
      {"op":"click","role":"button","name":"Usage ›"},
      {"op":"assert_visible","role":"heading","name":"Usage & Spend","level":1},
      {"op":"assert_text","testId":"spend-kpi-grid","value":"306M tok"},
      {"op":"focus","testId":"spend-daily-chart"},
      {"op":"press","key":"End"},
      {"op":"assert_text","testId":"spend-chart-readout","value":"Dec 6"},
      {"op":"press","key":"ArrowLeft"},
      {"op":"assert_text","testId":"spend-chart-readout","value":"Dec 5"},
      {"op":"click","within":{"role":"radiogroup","name":"Spend lookback period"},"role":"radio","name":"7d"},
      {"op":"assert_text","testId":"spend-kpi-grid","value":"112M tok"},
      {"op":"click","within":{"role":"radiogroup","name":"Spend lookback period"},"role":"radio","name":"90d"},
      {"op":"assert_count","selector":"[data-testid=\"spend-daily-chart\"] .pace-spend-bar-col","count":90},
      {"op":"click","within":{"role":"radiogroup","name":"Spend lookback period"},"role":"radio","name":"30d"},
      {"op":"assert_count","selector":"[data-testid=\"spend-daily-chart\"] .pace-spend-bar-col","count":30},
      {"op":"click","within":{"role":"radiogroup","name":"Spend breakdown grouping"},"role":"radio","name":"Models"},
      {"op":"assert_text","testId":"spend-breakdown-list","value":"claude-sonnet-4-6"},
      {"op":"click","within":{"role":"radiogroup","name":"Spend breakdown grouping"},"role":"radio","name":"Projects"},
      {"op":"assert_text","testId":"spend-breakdown-list","value":"dotfiles"},
      {"op":"screenshot","name":"spend-panel-active"},
      {"op":"click","role":"switch","name":"Show today\u0027s spend in popover"},
      {"op":"click","role":"button","name":"← Back to Popover"},
      {"op":"resize","width":376,"height":540},
      {"op":"assert_visible","testId":"popover-spend-strip"},
      {"op":"assert_text","testId":"popover-spend-strip","value":"Today 18.4M tok"}
    ]'
  ```
  Exit code `0`, with `spend-panel-active.png`, `spend-gui-flow.png`, and `spend-gui-flow.aria.txt` proving the chart, breakdowns, and opt-in popover strip.
- **Existing Playwright spend spec (including Paper Mono and forced-colors).** Run `.agents/skills/verify-pace/scripts/verify-pace suite --run-dir "$RUN_DIR" --target gui-e2e --filter "Usage & Spend tab" --evidence suite-spend-gui`.

## Gotchas

- CLI `pace spend --fixture-dir` reads actual JSONL logs in the copied fixture (`221,600` tokens in `full_active`), whereas browser preview uses the richer built-in `PREVIEW_SPEND_*` dataset (`305.8M` 30-day tokens, `18.4M` today). Do not compare raw totals across those two datasets.
- The `popover-spend-strip` is opt-in and hidden by default until `Show today's spend in popover` is toggled on.
- **Not covered locally:** live `opencode stats --days N --json --models --cost` external CLI execution and scanning real user session logs under `$HOME` are excluded.
