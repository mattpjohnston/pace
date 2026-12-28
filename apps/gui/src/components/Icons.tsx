import type { ProviderId } from "../generated";
import type { AppIconVariant, SettingsTab } from "../lib/bridge";

export function PaceMark(props: { variant?: AppIconVariant; size?: "sm" | "md" | "lg" }) {
  const variant = () => props.variant ?? "bright";
  const boxStyle = () => {
    if (props.size === "lg") {
      return { width: "52px", height: "52px", "border-radius": "14px" };
    }
    if (props.size === "md") {
      return { width: "38px", height: "38px", "border-radius": "10px" };
    }
    return { width: "22px", height: "22px", "border-radius": "6px" };
  };
  const svgSize = () => (props.size === "lg" ? 30 : props.size === "md" ? 21 : 13);

  return (
    <span class="pace-mark" data-variant={variant()} style={boxStyle()} aria-hidden="true">
      <svg
        width={svgSize()}
        height={svgSize()}
        viewBox="0 0 24 24"
        fill="none"
        stroke="currentColor"
        stroke-width="2.1"
        stroke-linecap="round"
        stroke-linejoin="round"
      >
        <path d="M4.5 16.5a8.5 8.5 0 1 1 15 0" />
        <path d="M12 12l4.8-4.8" />
        <circle cx="12" cy="12" r="1.4" fill="currentColor" />
        <path d="M7.5 18.5h9" />
      </svg>
    </span>
  );
}

export function ProviderGlyph(props: { id: ProviderId | "all"; class?: string }) {
  const cls = () => props.class ?? "h-3.5 w-3.5 shrink-0";
  const renderIcon = () => {
    switch (props.id) {
      case "all":
        return (
          <svg
            class={cls()}
            viewBox="0 0 24 24"
            fill="none"
            stroke="currentColor"
            stroke-width="1.9"
            aria-hidden="true"
          >
            <rect x="3.5" y="3.5" width="7" height="7" rx="1.6" />
            <rect x="13.5" y="3.5" width="7" height="7" rx="1.6" />
            <rect x="3.5" y="13.5" width="7" height="7" rx="1.6" />
            <rect x="13.5" y="13.5" width="7" height="7" rx="1.6" />
          </svg>
        );
      case "claude_pro":
        return (
          <svg
            class={cls()}
            viewBox="0 0 24 24"
            fill="none"
            stroke="currentColor"
            stroke-width="1.9"
            stroke-linecap="round"
            aria-hidden="true"
          >
            <path d="M12 3v18M4.5 7.5l15 9M19.5 7.5l-15 9" />
          </svg>
        );
      case "google_ultra":
        return (
          <svg
            class={cls()}
            viewBox="0 0 24 24"
            fill="none"
            stroke="currentColor"
            stroke-width="1.9"
            stroke-linejoin="round"
            aria-hidden="true"
          >
            <path d="M12 3c1.6 5.2 3.8 7.4 9 9-5.2 1.6-7.4 3.8-9 9-1.6-5.2-3.8-7.4-9-9 5.2-1.6 7.4-3.8 9-9z" />
          </svg>
        );
      case "chat_gpt_plus":
        return (
          <svg
            class={cls()}
            viewBox="0 0 24 24"
            fill="none"
            stroke="currentColor"
            stroke-width="1.9"
            stroke-linecap="round"
            stroke-linejoin="round"
            aria-hidden="true"
          >
            <polyline points="8 7 3 12 8 17" />
            <polyline points="16 7 21 12 16 17" />
            <line x1="13.5" y1="5" x2="10.5" y2="19" />
          </svg>
        );
      case "grok_ultra":
        return (
          <svg
            class={cls()}
            viewBox="0 0 24 24"
            fill="none"
            stroke="currentColor"
            stroke-width="1.9"
            stroke-linecap="round"
            aria-hidden="true"
          >
            <circle cx="12" cy="12" r="8" />
            <path d="M7 17L17 7" />
          </svg>
        );
      case "open_code_go":
        return (
          <svg
            class={cls()}
            viewBox="0 0 24 24"
            fill="none"
            stroke="currentColor"
            stroke-width="1.9"
            stroke-linecap="round"
            stroke-linejoin="round"
            aria-hidden="true"
          >
            <rect x="4" y="4" width="16" height="16" rx="3" />
            <path d="M9 10l2.5 2L9 14m4.5 0h2" />
          </svg>
        );
      case "git_hub_copilot":
        return (
          <svg
            class={cls()}
            viewBox="0 0 24 24"
            fill="none"
            stroke="currentColor"
            stroke-width="1.9"
            stroke-linecap="round"
            stroke-linejoin="round"
            aria-hidden="true"
          >
            <path d="M5 10.5a7 7 0 0 1 14 0v1.5a4.5 4.5 0 0 1-4.5 4.5h-5A4.5 4.5 0 0 1 5 12v-1.5z" />
            <path d="M3 11.5h2m14 0h2" />
            <path d="M9.5 11.2v1.6m5-1.6v1.6" />
          </svg>
        );
      case "openrouter":
        return (
          <svg
            class={cls()}
            viewBox="0 0 24 24"
            fill="none"
            stroke="currentColor"
            stroke-width="1.9"
            stroke-linecap="round"
            stroke-linejoin="round"
            aria-hidden="true"
          >
            <circle cx="5.5" cy="12" r="2.2" />
            <circle cx="18.5" cy="6.5" r="2.2" />
            <circle cx="18.5" cy="17.5" r="2.2" />
            <path d="M7.7 11.2l8.6-3.8M7.7 12.8l8.6 3.8" />
          </svg>
        );
      case "kimi":
        return (
          <svg
            class={cls()}
            viewBox="0 0 24 24"
            fill="none"
            stroke="currentColor"
            stroke-width="1.9"
            stroke-linecap="round"
            stroke-linejoin="round"
            aria-hidden="true"
          >
            <path d="M19.5 14.5A8 8 0 0 1 9.5 4.5a8.5 8.5 0 1 0 10 10z" />
          </svg>
        );
      case "deepseek":
        return (
          <svg
            class={cls()}
            viewBox="0 0 24 24"
            fill="none"
            stroke="currentColor"
            stroke-width="1.9"
            stroke-linecap="round"
            stroke-linejoin="round"
            aria-hidden="true"
          >
            <path d="M3.5 9.5c2.5-2.5 5 2.5 8.5 0s6-2.5 8.5 0" />
            <path d="M3.5 15c2.5-2.5 5 2.5 8.5 0s6-2.5 8.5 0" />
          </svg>
        );
      case "cursor":
        return (
          <svg
            class={cls()}
            viewBox="0 0 24 24"
            fill="none"
            stroke="currentColor"
            stroke-width="1.9"
            stroke-linecap="round"
            stroke-linejoin="round"
            aria-hidden="true"
          >
            <path d="M5 4l14 6.5-6.2 2.2L10.5 19 5 4z" />
          </svg>
        );
      case "aider":
        return (
          <svg
            class={cls()}
            viewBox="0 0 24 24"
            fill="none"
            stroke="currentColor"
            stroke-width="1.9"
            stroke-linecap="round"
            stroke-linejoin="round"
            aria-hidden="true"
          >
            <path d="M12 19.5h8.5" />
            <path d="M16 4a2.1 2.1 0 0 1 3 3L8.2 17.8 4 19l1.2-4.2L16 4z" />
          </svg>
        );
      default:
        return (
          <svg
            class={cls()}
            viewBox="0 0 24 24"
            fill="none"
            stroke="currentColor"
            stroke-width="1.9"
            stroke-linecap="round"
            stroke-linejoin="round"
            aria-hidden="true"
          >
            <polygon points="12 3 20 7.5 20 16.5 12 21 4 16.5 4 7.5 12 3" />
            <circle cx="12" cy="12" r="2.2" />
          </svg>
        );
    }
  };
  return <>{renderIcon()}</>;
}

export function SettingsCategoryIcon(props: { tab: SettingsTab }) {
  const renderIcon = () => {
    switch (props.tab) {
      case "appearance":
        return (
          <span class="pace-cat-icon" style={{ "--cat-hue": "#007aff" }} aria-hidden="true">
            <svg
              width="12.5"
              height="12.5"
              viewBox="0 0 24 24"
              fill="none"
              stroke="currentColor"
              stroke-width="2"
            >
              <rect x="3" y="4" width="18" height="16" rx="3" />
              <path d="M9 4v16" />
            </svg>
          </span>
        );
      case "menubar":
        return (
          <span class="pace-cat-icon" style={{ "--cat-hue": "#0d9488" }} aria-hidden="true">
            <svg
              width="12.5"
              height="12.5"
              viewBox="0 0 24 24"
              fill="none"
              stroke="currentColor"
              stroke-width="2"
            >
              <rect x="3" y="5" width="18" height="5" rx="2.5" />
              <rect x="3" y="14" width="12" height="5" rx="2.5" />
            </svg>
          </span>
        );
      case "providers":
        return (
          <span class="pace-cat-icon" style={{ "--cat-hue": "#7c3aed" }} aria-hidden="true">
            <svg
              width="12.5"
              height="12.5"
              viewBox="0 0 24 24"
              fill="none"
              stroke="currentColor"
              stroke-width="2"
              stroke-linecap="round"
            >
              <path d="M12 22v-5" />
              <path d="M9 8V2" />
              <path d="M15 8V2" />
              <path d="M18 8v5a6 6 0 0 1-12 0V8z" />
            </svg>
          </span>
        );
      case "spend":
        return (
          <span class="pace-cat-icon" style={{ "--cat-hue": "#16a34a" }} aria-hidden="true">
            <svg
              width="12.5"
              height="12.5"
              viewBox="0 0 24 24"
              fill="none"
              stroke="currentColor"
              stroke-width="2"
              stroke-linecap="round"
            >
              <path d="M5 19v-5" />
              <path d="M10 19V9" />
              <path d="M15 19v-8" />
              <path d="M20 19V5" />
            </svg>
          </span>
        );
      case "general":
        return (
          <span class="pace-cat-icon" style={{ "--cat-hue": "#64748b" }} aria-hidden="true">
            <svg
              width="12.5"
              height="12.5"
              viewBox="0 0 24 24"
              fill="none"
              stroke="currentColor"
              stroke-width="2"
            >
              <circle cx="12" cy="12" r="3" />
              <path d="M12 2v3m0 14v3M4.93 4.93l2.12 2.12m9.9 9.9 2.12 2.12M2 12h3m14 0h3M4.93 19.07l2.12-2.12m9.9-9.9 2.12-2.12" />
            </svg>
          </span>
        );
    }
  };
  return <>{renderIcon()}</>;
}

export function RefreshIcon(props: { spinning?: boolean }) {
  return (
    <svg
      width="13.5"
      height="13.5"
      viewBox="0 0 24 24"
      fill="none"
      stroke="currentColor"
      stroke-width="2"
      stroke-linecap="round"
      stroke-linejoin="round"
      class={props.spinning ? "animate-spin" : undefined}
      aria-hidden="true"
    >
      <path d="M21 12a9 9 0 1 1-2.64-6.36" />
      <path d="M21 3v6h-6" />
    </svg>
  );
}

export function GearIcon() {
  return (
    <svg
      width="14"
      height="14"
      viewBox="0 0 24 24"
      fill="none"
      stroke="currentColor"
      stroke-width="1.8"
      stroke-linecap="round"
      stroke-linejoin="round"
      aria-hidden="true"
    >
      <circle cx="12" cy="12" r="3" />
      <path d="M19.4 15a1.65 1.65 0 0 0 .33 1.82l.06.06a2 2 0 1 1-2.83 2.83l-.06-.06a1.65 1.65 0 0 0-1.82-.33 1.65 1.65 0 0 0-1 1.51V21a2 2 0 1 1-4 0v-.09a1.65 1.65 0 0 0-1-1.51 1.65 1.65 0 0 0-1.82.33l-.06.06a2 2 0 1 1-2.83-2.83l.06-.06a1.65 1.65 0 0 0 .33-1.82 1.65 1.65 0 0 0-1.51-1H3a2 2 0 1 1 0-4h.09a1.65 1.65 0 0 0 1.51-1 1.65 1.65 0 0 0-.33-1.82l-.06-.06a2 2 0 1 1 2.83-2.83l.06.06a1.65 1.65 0 0 0 1.82.33h.01a1.65 1.65 0 0 0 .99-1.51V3a2 2 0 1 1 4 0v.09a1.65 1.65 0 0 0 1 1.51h.01a1.65 1.65 0 0 0 1.82-.33l.06-.06a2 2 0 1 1 2.83 2.83l-.06.06a1.65 1.65 0 0 0-.33 1.82v.01a1.65 1.65 0 0 0 1.51.99H21a2 2 0 1 1 0 4h-.09a1.65 1.65 0 0 0-1.51 1z" />
    </svg>
  );
}
