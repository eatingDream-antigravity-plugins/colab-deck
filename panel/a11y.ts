export interface RadioButtonLike {
  disabled?: boolean;
  getAttribute(name: string): string | null;
  setAttribute(name: string, value: string): void;
  focus(): void;
  click(): void;
}

export interface RadioKeyEventLike {
  key: string;
  altKey?: boolean;
  ctrlKey?: boolean;
  metaKey?: boolean;
  target?: unknown;
}

export function syncRadioGroup<T extends Pick<RadioButtonLike, "setAttribute">>(
  radios: readonly T[],
  isChecked: (radio: T, index: number) => boolean
): void {
  let checkedCount = 0;
  for (let i = 0; i < radios.length; i += 1) {
    const checked = Boolean(isChecked(radios[i], i));
    if (checked) checkedCount += 1;
    radios[i].setAttribute("aria-checked", checked ? "true" : "false");
    radios[i].setAttribute("tabindex", checked ? "0" : "-1");
  }
  if (checkedCount === 0 && radios.length > 0) {
    radios[0].setAttribute("tabindex", "0");
  }
}

export function nextRadioOption<T extends RadioButtonLike>(
  radios: readonly T[],
  ev: RadioKeyEventLike,
  isChecked: (radio: T, index: number) => boolean = (r) => r.getAttribute("aria-checked") === "true"
): T | null {
  if (ev.altKey || ev.ctrlKey || ev.metaKey) return null;
  const enabled = radios.filter((r) => !r.disabled);
  if (!enabled.length) return null;

  let step = 0;
  let edge: "first" | "last" | null = null;
  switch (ev.key) {
    case "ArrowRight":
    case "ArrowDown":
      step = 1;
      break;
    case "ArrowLeft":
    case "ArrowUp":
      step = -1;
      break;
    case "Home":
      edge = "first";
      break;
    case "End":
      edge = "last";
      break;
    default:
      return null;
  }

  if (edge === "first") return enabled[0];
  if (edge === "last") return enabled[enabled.length - 1];

  let currentIdx = enabled.findIndex((r) => r === ev.target);
  if (currentIdx < 0) currentIdx = enabled.findIndex((r, i) => isChecked(r, i));
  if (currentIdx < 0) currentIdx = 0;
  const nextIdx = (currentIdx + step + enabled.length) % enabled.length;
  return enabled[nextIdx];
}
