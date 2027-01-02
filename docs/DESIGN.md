# Design principles

Pace keeps one quiet, rectilinear visual language across Layer 0 (tray, Waybar, tmux, Starship), Layer 1 (popover `<= 376px`, compact TUI), and Layer 2 (inline trace drawer and Settings window).

## Visual bar and typography

- Self-hosted bundled `Geist Sans` (`apps/gui/public/fonts/geist.woff2` with `OFL-geist.txt`, zero CDN requests) for names, filters, controls, and verdicts; self-hosted bundled `Paper Mono` (`apps/gui/public/fonts/paper.woff2` with `OFL.txt`, zero CDN requests) for right-hand quota and reset readings at weight `500` (primary `%`) and `400` (reset text). Keep terminal font user-controlled.
- Reserve column width for the longest value so meter, elapsed band, pace tick, and reading columns stay aligned when numbers update or reset timing disappears.
- Healthy activity stays neutral monochrome matching OS palettes. Reserve amber and crimson strictly for `BurningHot`, `Exhausted`, and `Degraded` paired with text or symbol markers.

## Layout and navigation rules

- Layer 0 shows one limiting allowance signal (`provider + % + reset`) plus degraded anomaly count when present.
- Layer 1 fits on one screen (`<= 376px` wide), at most 4 chunks per active provider (`plan`, `quota bar`, `% + reset`, `verdict`) in a continuous scrollable list. Quiet semantic dot in the header; colorful app mark reserved for app icon, Settings, and About. Compact filter rail shows connected providers only; unconfigured providers live in Settings.
- Rectilinear quota track against a subtle elapsed-time band and flush interior pace rule when reset timing is known; never fabricate elapsed bands when reset time is missing.
- Layer 2 holds interactive burn scrubbing, local project/model attribution, observation provenance (`account_label`, age, source, `observation_id`, `Copy ref`), setup hints, and appearance preferences.
- Early-window bursts below `50%` usage during warm-up stay neutral (`EarlyBurst`, no amber alarm), and `elapsed == 0` bursts at or above `50%` omit synthetic multipliers and zero-second ETAs.
- `OnPace` surfaces rounded headroom (`on pace (+N%)`) and conservative integer-ppm sustainable pace (`%/hr` or `%/d`, omitted when `< 1` unit remains or when reset timing is missing) inside the 4-chunk Layer 1 budget (`#89`).
- Planned design targets (not yet shipped): guarded recent burn slopes in Layer 2 that never interpolate across offline gaps or reset boundaries (`#92`).
- Preserve open drawers, highlighted windows, scrubbed buckets, and focus across background refreshes.

## Unacceptable friction

- Showing disconnected providers inside the Layer 1 workspace instead of Settings.
- Fabricating elapsed bars, percentages, or ETAs when reset timing is unknown.
- Collapsing open drawers, moving focus, or shifting reading columns during background refreshes.
- Displaying colour-only warning states without a text or symbol cue.
