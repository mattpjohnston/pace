import { createEffect, createSignal, onCleanup } from "solid-js";
import type { AppIconVariant, EffectivePlatformTheme } from "../lib/bridge";
import { PaceMark } from "./Icons";

export interface AboutDialogProps {
  open: boolean;
  version: string;
  hostPlatform: EffectivePlatformTheme;
  appIcon: AppIconVariant;
  onClose: () => void;
}

function platformLabel(platform: EffectivePlatformTheme): string {
  switch (platform) {
    case "macos":
      return "macOS";
    case "windows":
      return "Windows";
    case "linux":
      return "Linux";
  }
}

export function AboutDialog(props: AboutDialogProps) {
  let dialogRef: HTMLDialogElement | undefined;
  const [copyState, setCopyState] = createSignal<"idle" | "copied" | "failed">("idle");
  let copyTimer: number | undefined;

  onCleanup(() => {
    if (copyTimer !== undefined) {
      window.clearTimeout(copyTimer);
    }
  });

  createEffect(
    () => props.open,
    (isOpen) => {
      const dlg = dialogRef;
      if (!dlg) return;
      if (isOpen) {
        if (!dlg.open) {
          if (typeof dlg.showModal === "function") {
            dlg.showModal();
          } else {
            dlg.setAttribute("open", "");
          }
        }
      } else if (dlg.open) {
        if (typeof dlg.close === "function") {
          dlg.close();
        } else {
          dlg.removeAttribute("open");
        }
      }
    },
  );

  const handleCopy = async () => {
    const summary = `Pace ${props.version} (${platformLabel(props.hostPlatform)})`;
    let ok = false;
    if (typeof navigator !== "undefined" && navigator.clipboard?.writeText) {
      try {
        await navigator.clipboard.writeText(summary);
        ok = true;
      } catch {
        ok = false;
      }
    }
    setCopyState(ok ? "copied" : "failed");
    if (copyTimer !== undefined) {
      window.clearTimeout(copyTimer);
    }
    copyTimer = window.setTimeout(() => {
      setCopyState("idle");
    }, 1_400);
  };

  return (
    <dialog
      ref={(el) => {
        dialogRef = el;
      }}
      aria-label="About Pace"
      class="pace-about-dlg"
      onCancel={(e) => {
        e.preventDefault();
        props.onClose();
      }}
      onClick={(e) => {
        if (e.target === e.currentTarget) {
          props.onClose();
        }
      }}
    >
      <div class="mb-3 flex justify-end">
        <button
          type="button"
          onClick={() => props.onClose()}
          aria-label="Close About"
          class="pace-icon-btn cursor-pointer text-xs"
        >
          ×
        </button>
      </div>
      <div class="mb-3 flex justify-center">
        <PaceMark variant={props.appIcon} size="lg" />
      </div>
      <h2 class="m-0 text-base font-semibold tracking-tight" style={{ color: "var(--ink)" }}>
        Pace
      </h2>
      <p class="mt-1 text-xs" style={{ color: "var(--muted)" }}>
        Version {props.version}
      </p>
      <p class="mt-0.5 text-[11.5px]" style={{ color: "var(--muted)" }}>
        Local AI quota pacing instrument
      </p>
      <button
        type="button"
        onClick={() => {
          void handleCopy();
        }}
        class="pace-btn-subtle mt-4 cursor-pointer px-3 py-1.5 text-xs font-medium"
      >
        {copyState() === "copied"
          ? "Copied!"
          : copyState() === "failed"
            ? "Copy unavailable"
            : "Copy Version Info"}
      </button>
    </dialog>
  );
}
