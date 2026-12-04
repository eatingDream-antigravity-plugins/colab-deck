// Canonical SEP-1865 (2026-01-26) MCP Apps PostMessage bridge.
// Explicit epoch state machine (idle <-> connecting <-> connected) with strict
// ev.source/origin locking, 3-mode host theme sync, serialized host-context delivery,
// async onteardown epoch isolation, and same-instance reconnect after close().

export const LATEST_PROTOCOL_VERSION = "2026-01-26";

const BG_VAR = "--color-background-primary";
const VSCODE_BG_VAR = "--vscode-editor-background";
const JSONRPC_VER = "2.0";
const UI_NOTIF_PREFIX = "ui/notifications/";
const DEFAULT_PROBES: readonly number[] = [120, 350, 800, 1_600, 3_200];
const LOAD_PROBE_GRACE_MS = 25;
const STRICT_NUM_RE = /^(?:\d+\.?\d*|\.\d+)$/;
const STYLE_ROOT_KEYS = new Set(["styles"]);
const STYLE_SUB_KEYS = new Set(["variables", "css"]);

export type DocumentTheme = "light" | "dark";
export type ThemePreference = "system" | "light" | "dark";
export type AppCapabilities = Record<string, unknown>;
export interface AppInfo {
  name: string;
  version: string;
  [key: string]: unknown;
}
export interface HostCapabilities {
  serverTools?: Record<string, unknown>;
  [key: string]: unknown;
}
export interface HostStylesCss {
  fonts?: string;
  [key: string]: unknown;
}
export interface HostStyles {
  variables?: Record<string, string | number | null | undefined>;
  css?: HostStylesCss;
  [key: string]: unknown;
}
export interface ContainerDimensions {
  maxHeight?: number | null;
  maxWidth?: number | null;
  height?: number | null;
  width?: number | null;
  [key: string]: unknown;
}
export interface HostContext {
  theme?: string;
  colorScheme?: string;
  appearance?: string;
  styles?: HostStyles;
  containerDimensions?: ContainerDimensions;
  [key: string]: unknown;
}
export interface BridgeStyleTarget {
  style?: {
    colorScheme?: string;
    backgroundColor?: string;
    height?: string;
    minHeight?: string;
    setProperty(name: string, value: string): void;
  } | null;
}
export interface BridgeRootElement extends BridgeStyleTarget {
  getAttribute(name: string): string | null;
  setAttribute(name: string, value: string): void;
  getBoundingClientRect(): { height: number; width?: number };
  appendChild?(node: unknown): unknown;
  removeChild?(node: unknown): unknown;
}
export interface BridgeMetaElement {
  getAttribute(name: string): string | null;
  setAttribute(name: string, value: string): void;
}
export interface BridgeStyleElement {
  id: string;
  textContent: string | null;
  style?: {
    color?: string;
    backgroundColor?: string;
    display?: string;
    setProperty?(n: string, v: string): void;
  } | null;
  remove?(): void;
}
export interface BridgeBodyTarget {
  style?: {
    backgroundColor?: string;
    height?: string;
    minHeight?: string;
  } | null;
  appendChild?(node: unknown): unknown;
  removeChild?(node: unknown): unknown;
}
export interface BridgeComputedStyle {
  color?: string;
  backgroundColor?: string;
  getPropertyValue?(prop: string): string;
}
export interface BridgeDocument {
  readyState?: string;
  documentElement?: BridgeRootElement | null;
  body?: BridgeBodyTarget | null;
  defaultView?: BridgeWindowLike | null;
  head?: { appendChild(node: never): unknown } | null;
  querySelector?(selector: string): BridgeMetaElement | null;
  getElementById?(id: string): BridgeStyleElement | null;
  createElement?(tagName: string): BridgeStyleElement;
}
export type BridgeDocLike = Document | BridgeDocument;
export interface BridgeTargetWindow {
  postMessage(message: unknown, targetOrigin: string): void;
}
export interface BridgeMessageEvent {
  source?: unknown;
  origin?: string;
  data?: unknown;
}
export interface BridgeWindow {
  parent?: BridgeTargetWindow | null;
  innerWidth?: number;
  requestAnimationFrame?: (callback: () => void) => unknown;
  getComputedStyle?: (elt: unknown) => BridgeComputedStyle;
  addEventListener?(type: "message" | "load", listener: (ev: BridgeMessageEvent) => void): void;
  removeEventListener?(type: "message" | "load", listener: (ev: BridgeMessageEvent) => void): void;
}
export type BridgeWindowLike = Window | BridgeWindow;
export interface ResizeObserverLike {
  observe(target: unknown): void;
  disconnect(): void;
}
export type ResizeObserverConstructor = new (callback: () => void) => ResizeObserverLike;
export interface AppOptions {
  window?: BridgeWindowLike | null;
  document?: BridgeDocLike | null;
  perfNow?: () => number;
  autoResize?: boolean;
  targetOrigin?: string;
  target?: BridgeTargetWindow | null;
  ResizeObserver?: ResizeObserverConstructor | null;
  themePreference?: ThemePreference;
}
export interface ConnectOptions {
  retries?: number;
  retryDelayMs?: number;
  timeoutMs?: number;
  initProbeDelaysMs?: readonly number[];
}
export interface RequestOptions {
  timeoutMs?: number;
  maxTimeoutMs?: number;
}
export interface ToolCallOptions {
  timeout?: number;
  maxTimeout?: number;
}
export interface ToolCallParams {
  name: string;
  arguments?: Record<string, unknown>;
  _meta?: { progressToken?: string | number; [key: string]: unknown };
  [key: string]: unknown;
}
export interface ToolCallResult {
  structuredContent?: { serverMs?: number; [key: string]: unknown };
  serverMs?: number;
  [key: string]: unknown;
}
export interface ToolCallMetrics<T = ToolCallResult> {
  result: T;
  totalMs: number;
  serverMs: number;
  netRttMs: number;
}
export interface BridgeApp {
  onteardown?: (params: Record<string, unknown>) => unknown | Promise<unknown>;
  onhostcontextchanged?: (delta: Partial<HostContext>, merged: HostContext) => unknown | Promise<unknown>;
  onhostthemechanged?: (hostTheme: DocumentTheme) => unknown | Promise<unknown>;
  ontoolinput?: (params: Record<string, unknown>) => unknown | Promise<unknown>;
  ontoolresult?: (params: Record<string, unknown>) => unknown | Promise<unknown>;
  ontoolcancelled?: (params: Record<string, unknown>) => unknown | Promise<unknown>;
  setThemePreference(pref: ThemePreference): DocumentTheme;
  getThemePreference(): ThemePreference;
  getResolvedHostTheme(): DocumentTheme | null;
  isConnected(): boolean;
  hasServerTools(): boolean;
  getHostCapabilities(): HostCapabilities | null;
  getHostContext(): HostContext | null;
  getLastRttMs(): number | null;
  request<T = unknown>(method: string, params?: unknown, opts?: RequestOptions): Promise<T>;
  notification(method: string, params?: unknown): void;
  close(): void;
  connect(connectOpts?: ConnectOptions): Promise<void>;
  callServerTool<T = ToolCallResult>(params: ToolCallParams, opts?: ToolCallOptions): Promise<T>;
  callServerToolWithMetrics<T = ToolCallResult>(
    params: ToolCallParams, opts?: ToolCallOptions
  ): Promise<ToolCallMetrics<T>>;
}

interface PendingEntry {
  resolve: (value: unknown) => void;
  reject: (reason: Error) => void;
  isInit: boolean;
  progressToken: string | number | null;
  clearTimers(): void;
  reset(): void;
}
type ConnState =
  | { tag: "idle"; closeEpoch: number; attemptEpoch: number }
  | { tag: "connecting"; closeEpoch: number; attemptEpoch: number; promise: Promise<void> }
  | { tag: "connected"; closeEpoch: number; attemptEpoch: number };

const isRecord = (v: unknown): v is Record<string, unknown> =>
  Boolean(v && typeof v === "object" && !Array.isArray(v));
const isThenable = (v: unknown): v is PromiseLike<unknown> =>
  Boolean(v && typeof (v as PromiseLike<unknown>).then === "function");
const posNum = (v: unknown, def: number, zeroOk = false): number => {
  const n = Number(v);
  return Number.isFinite(n) && (zeroOk ? n >= 0 : n > 0) ? n : def;
};
const rgbLum = (r: number, g: number, b: number): number =>
  (0.2126 * r + 0.7152 * g + 0.0722 * b) / 255;

function parseBounded(raw: unknown, max: number): number | null {
  const s = String(raw ?? "").trim();
  const isPct = s.endsWith("%");
  const numPart = isPct ? s.slice(0, -1) : s;
  if (!numPart || !STRICT_NUM_RE.test(numPart)) return null;
  const n = Number(numPart);
  return Number.isFinite(n) ? Math.max(0, Math.min(max, isPct ? (n / 100) * max : n)) : null;
}

function parseColorAlphaLum(
  raw: unknown, allowSrgbLum = false
): { a: number; lum: number | null } | null {
  const s = String(raw || "").trim();
  const low = s.toLowerCase();
  if (!s || /^(transparent|none|initial|unset)$/.test(low)) return null;

  let m = s.match(/^#([0-9a-f]{3,4}|[0-9a-f]{6}|[0-9a-f]{8})$/i);
  if (m) {
    const h = m[1];
    const short = h.length <= 4;
    const ch = (i: number): number => parseInt(short ? h[i] + h[i] : h.slice(i * 2, i * 2 + 2), 16);
    const a = h.length === 4 || h.length === 8 ? ch(3) / 255 : 1;
    const lum = rgbLum(ch(0), ch(1), ch(2));
    return Number.isFinite(a) && Number.isFinite(lum) ? { a, lum } : null;
  }

  const rgbMatch = s.match(/^rgba?\(\s*([^\s,/]+)[,\s]+([^\s,/]+)[,\s]+([^\s,/]+)(?:\s*[,/]\s*([^)]*))?\s*\)$/i);
  const srgbMatch =
    !rgbMatch && allowSrgbLum
      ? s.match(/^color\(\s*srgb\s+([^\s,/]+)\s+([^\s,/]+)\s+([^\s,/]+)(?:\s*\/\s*([^)]*))?\s*\)$/i)
      : null;
  if (rgbMatch || srgbMatch) {
    const tm = (rgbMatch || srgbMatch)!;
    const max = rgbMatch ? 255 : 1;
    const r = parseBounded(tm[1], max);
    const g = parseBounded(tm[2], max);
    const b = parseBounded(tm[3], max);
    const a = tm[4] !== undefined ? parseBounded(tm[4], 1) : 1;
    if (r === null || g === null || b === null || a === null) return null;
    const sc = rgbMatch ? 1 : 255;
    const lum = rgbLum(r * sc, g * sc, b * sc);
    return Number.isFinite(lum) ? { a, lum } : null;
  }

  m = low.match(/^(hsla?|hwb|lab|lch|oklab|oklch|color)\(([^()]*)\)$/);
  if (m) {
    const body = m[2].trim();
    if (!body) return null;
    if (body.includes("/")) {
      const parts = body.split("/");
      const a = parts.length === 2 ? parseBounded(parts[1], 1) : null;
      return a === null ? null : { a, lum: null };
    }
    if ((m[1] === "hsl" || m[1] === "hsla") && body.includes(",")) {
      const parts = body.split(",");
      if (parts.length === 4) {
        const a = parseBounded(parts[3], 1);
        return a === null ? null : { a, lum: null };
      }
      return parts.length === 3 ? { a: 1, lum: null } : null;
    }
    return /\bnone\b/i.test(body) ? null : { a: 1, lum: null };
  }
  return low === "black" ? { a: 1, lum: 0 } : low === "white" ? { a: 1, lum: 1 } : null;
}

function getComputedStyleFn(
  doc: BridgeDocLike | null | undefined, win: BridgeWindowLike | null | undefined
): ((el: unknown) => BridgeComputedStyle) | null {
  const view =
    win ?? (doc as BridgeDocument | null)?.defaultView ?? (typeof window !== "undefined" ? window : null);
  if (typeof view?.getComputedStyle === "function") return (el) => (view as BridgeWindow).getComputedStyle!(el);
  return typeof getComputedStyle === "function"
    ? (el) => getComputedStyle(el as Element) as BridgeComputedStyle
    : null;
}

function extractDirectLum(s: string): number | null {
  const p = parseColorAlphaLum(s, true);
  return p && p.a >= 0.5 && p.lum !== null && Number.isFinite(p.lum) ? p.lum : null;
}

export function parseColorLum(
  raw: unknown,
  doc: BridgeDocLike | null = typeof document !== "undefined" ? document : null,
  win: BridgeWindowLike | null = typeof window !== "undefined" ? window : null
): number | null {
  const s = String(raw ?? "").trim();
  if (!s || /^(transparent|none|initial|unset|inherit|currentcolor|revert|revert-layer)$/i.test(s)) {
    return null;
  }
  const direct = extractDirectLum(s);
  if (direct !== null) return direct;
  if (/[;{}]|url\s*\(/i.test(s) || !doc?.createElement) return null;
  const getCS = getComputedStyleFn(doc, win);
  const probe = getCS ? doc.createElement("span") : null;
  if (!getCS || !probe?.style) return null;

  probe.style.display = "none";
  probe.style.backgroundColor = "";
  probe.style.color = "";
  if (typeof probe.style.setProperty === "function") {
    probe.style.setProperty("background-color", s);
    probe.style.setProperty("color", s);
  } else {
    probe.style.backgroundColor = s;
    probe.style.color = s;
  }
  if (!probe.style.backgroundColor && !probe.style.color) return null;

  const parent = (doc.body ?? doc.documentElement) as
    | { appendChild?(n: unknown): unknown; removeChild?(n: unknown): unknown } | null | undefined;
  const canMount =
    Boolean(parent?.appendChild) &&
    (typeof probe.remove === "function" || typeof parent?.removeChild === "function");
  try {
    if (canMount) parent!.appendChild!(probe);
    const cs = getCS(probe);
    const computed = String(cs?.backgroundColor || cs?.color || "").trim();
    return computed ? extractDirectLum(computed) : null;
  } catch {
    return null;
  } finally {
    if (canMount) {
      try {
        if (typeof probe.remove === "function") probe.remove();
        else parent!.removeChild!(probe);
      } catch { /* ignore detach error */ }
    }
  }
}

export function measureNetRttMs(totalMs: number, serverMs = 0): number {
  const t = Number.isFinite(totalMs) ? totalMs : 0;
  const s = Number.isFinite(serverMs) ? serverMs : 0;
  return Math.max(0, Math.round(t - s));
}

const desiredThemeByDoc = new WeakMap<object, DocumentTheme>();

function sameCanvasBg(cur: string | undefined, theme: DocumentTheme): boolean {
  const norm = String(cur ?? "").trim().toLowerCase();
  return theme === "light"
    ? norm === "#f8fafd" || /^rgb\(\s*248[\s,]+250[\s,]+253\s*\)$/.test(norm)
    : norm === "#0b0d12" || /^rgb\(\s*11[\s,]+13[\s,]+18\s*\)$/.test(norm);
}

function commitDocumentTheme(theme: DocumentTheme, doc: BridgeDocLike): void {
  const el = doc.documentElement;
  if (!el) return;
  const bg = theme === "light" ? "#F8FAFD" : "#0B0D12";
  if (el.getAttribute("data-theme") !== theme) el.setAttribute("data-theme", theme);
  if (el.style) {
    if (el.style.colorScheme !== theme) el.style.colorScheme = theme;
    if (!sameCanvasBg(el.style.backgroundColor, theme)) el.style.backgroundColor = bg;
  }
  if (doc.body?.style && !sameCanvasBg(doc.body.style.backgroundColor, theme)) doc.body.style.backgroundColor = bg;
  const meta = doc.querySelector?.('meta[name="color-scheme"]');
  if (meta && meta.getAttribute("content") !== theme) meta.setAttribute("content", theme);
}

export function applyDocumentTheme(
  theme: unknown,
  doc: BridgeDocLike | null = typeof document !== "undefined" ? document : null,
  win: BridgeWindowLike | null = typeof window !== "undefined" ? window : null
): void {
  const el = doc?.documentElement;
  if ((theme !== "light" && theme !== "dark") || !doc || !el) return;
  desiredThemeByDoc.set(doc as object, theme);
  const meta = doc.querySelector?.('meta[name="color-scheme"]');
  if (
    el.getAttribute("data-theme") === theme &&
    (!el.style?.colorScheme || el.style.colorScheme === theme) &&
    (!el.style?.backgroundColor || sameCanvasBg(el.style.backgroundColor, theme)) &&
    (!doc.body?.style?.backgroundColor || sameCanvasBg(doc.body.style.backgroundColor, theme)) &&
    (!meta || meta.getAttribute("content") === theme)
  ) return;
  if (theme === "light" && doc.querySelector?.(".boot-frame")) {
    const view =
      win ?? (doc as BridgeDocument).defaultView ?? (typeof window !== "undefined" ? window : null);
    const schedule =
      typeof view?.requestAnimationFrame === "function"
        ? (cb: () => void) => view.requestAnimationFrame!(cb)
        : typeof requestAnimationFrame === "function"
          ? (cb: () => void) => requestAnimationFrame(cb)
          : (cb: () => void) => setTimeout(cb, 0);
    schedule(() => {
      if (desiredThemeByDoc.get(doc as object) === "light") commitDocumentTheme("light", doc);
    });
    return;
  }
  commitDocumentTheme(theme, doc);
}

export function applyHostStyleVariables(
  vars: Record<string, unknown> | null | undefined,
  target: BridgeStyleTarget | null = typeof document !== "undefined" ? document.documentElement : null
): void {
  if (!vars || typeof vars !== "object" || !target?.style) return;
  for (const [k, v] of Object.entries(vars)) {
    if (!k.startsWith("--") || v == null) continue;
    const val = String(v).trim();
    if (!val) continue;
    if (k === BG_VAR) {
      const parsed = parseColorAlphaLum(val);
      if (!parsed || parsed.a < 0.9 || parsed.lum === null) continue;
    }
    target.style.setProperty(k, val);
  }
}

export function applyHostFonts(
  css: string | null | undefined,
  doc: BridgeDocLike | null = typeof document !== "undefined" ? document : null
): void {
  if (!css || !doc?.head) return;
  const id = "__mcp-host-fonts";
  let el = doc.getElementById?.(id) ?? null;
  if (!el && doc.createElement) {
    el = doc.createElement("style");
    el.id = id;
    (doc.head as { appendChild(node: BridgeStyleElement): unknown }).appendChild(el);
  }
  if (el && el.textContent !== css) el.textContent = css;
}

function applyHostStyles(styles: HostStyles | undefined, doc: BridgeDocLike | null): void {
  if (styles?.variables && doc?.documentElement) applyHostStyleVariables(styles.variables, doc.documentElement);
  if (styles?.css?.fonts) applyHostFonts(styles.css.fonts, doc);
}

function parseThemeKeyword(raw: unknown): DocumentTheme | null {
  if (typeof raw !== "string") return null;
  const low = raw.trim().toLowerCase();
  const d = /dark|night|black/.test(low);
  const l = /light|day|white/.test(low);
  return d !== l ? (d ? "dark" : "light") : null;
}

function resolveThemeSignal(
  ctx: HostContext | null | undefined,
  doc: BridgeDocLike | null,
  win: BridgeWindowLike | null
): DocumentTheme | null {
  if (!ctx || typeof ctx !== "object") return null;
  const fromKeyword =
    parseThemeKeyword(ctx.theme) ??
    parseThemeKeyword(ctx.colorScheme) ??
    parseThemeKeyword(ctx.appearance);
  if (fromKeyword) return fromKeyword;
  const vars = ctx.styles?.variables;
  if (!vars) return null;
  const bgLum = vars[BG_VAR] !== undefined ? parseColorLum(vars[BG_VAR], doc, win) : null;
  if (bgLum !== null) return bgLum < 0.45 ? "dark" : "light";
  const vsLum = vars[VSCODE_BG_VAR] !== undefined ? parseColorLum(vars[VSCODE_BG_VAR], doc, win) : null;
  return vsLum !== null ? (vsLum < 0.45 ? "dark" : "light") : null;
}

export function resolveHostTheme(
  ctx: HostContext | null | undefined,
  doc: BridgeDocLike | null = typeof document !== "undefined" ? document : null,
  win: BridgeWindowLike | null = typeof window !== "undefined" ? window : null
): DocumentTheme | null {
  const signal = resolveThemeSignal(ctx, doc, win);
  if (signal || !ctx || typeof ctx !== "object") return signal;
  const getCS = getComputedStyleFn(doc, win);
  if (getCS && doc?.documentElement) {
    try {
      const cs = getCS(doc.documentElement);
      if (typeof cs?.getPropertyValue === "function") {
        const bgLum = parseColorLum(cs.getPropertyValue(BG_VAR), doc, win);
        if (bgLum !== null) return bgLum < 0.45 ? "dark" : "light";
        const vsLum = parseColorLum(cs.getPropertyValue(VSCODE_BG_VAR), doc, win);
        if (vsLum !== null) return vsLum < 0.45 ? "dark" : "light";
      }
    } catch {
      /* ignore partial mock errors */
    }
  }
  return null;
}

export function applyHostContext(
  ctx: HostContext | null | undefined,
  doc: BridgeDocLike | null = typeof document !== "undefined" ? document : null,
  win: BridgeWindowLike | null = typeof window !== "undefined" ? window : null
): DocumentTheme | null {
  if (!ctx || typeof ctx !== "object") return null;
  applyHostStyles(ctx.styles, doc);
  const theme = resolveHostTheme(ctx, doc, win);
  if (theme) applyDocumentTheme(theme, doc, win);
  return theme;
}

function isKeysSuperseded(
  source: Record<string, unknown>,
  laters: ReadonlyArray<Record<string, unknown> | undefined>,
  nestedKeys: ReadonlySet<string> | null
): boolean {
  const keys = Object.keys(source).filter((k) => source[k] !== undefined);
  if (keys.length === 0) return false;
  return keys.every((k) => {
    const val = source[k];
    if (nestedKeys?.has(k) && isRecord(val) && Object.keys(val).some((sk) => val[sk] !== undefined)) {
      return isKeysSuperseded(
        val,
        laters.map((l) => (l && isRecord(l[k]) ? (l[k] as Record<string, unknown>) : undefined)),
        k === "styles" ? STYLE_SUB_KEYS : null
      );
    }
    return laters.some(
      (l) => l !== undefined && Object.prototype.hasOwnProperty.call(l, k) && l[k] !== undefined
    );
  });
}

function mergeHostContext(prevCtx: HostContext | null, delta: Partial<HostContext>): HostContext {
  const prev: HostContext = isRecord(prevCtx) ? prevCtx : {};
  const patch: Partial<HostContext> = isRecord(delta) ? delta : {};
  const ps = prev.styles;
  const ds = patch.styles;
  if (!ps && !ds) return { ...prev, ...patch };
  const styles: HostStyles = { ...(ps || {}), ...(ds || {}) };
  if (ps?.variables || ds?.variables) styles.variables = { ...(ps?.variables || {}), ...(ds?.variables || {}) };
  if (ps?.css || ds?.css) styles.css = { ...(ps?.css || {}), ...(ds?.css || {}) };
  return { ...prev, ...patch, styles };
}

export function App(
  this: unknown,
  appInfo: AppInfo,
  appCapabilities: AppCapabilities = {},
  options: AppOptions = {}
): BridgeApp {
  const win: BridgeWindowLike | null = options.window ?? (typeof window !== "undefined" ? window : null);
  const doc: BridgeDocLike | null = options.document ?? (typeof document !== "undefined" ? document : null);
  const perfNow: () => number =
    options.perfNow ?? (() => (typeof performance !== "undefined" ? performance.now() : Date.now()));
  const caps = appCapabilities || {};
  const autoResize = options.autoResize === true;
  const configuredOrigin =
    typeof options.targetOrigin === "string" && options.targetOrigin.trim() ? options.targetOrigin.trim() : "*";
  const target: BridgeTargetWindow | null =
    options.target !== undefined ? options.target : win && win.parent && win.parent !== win ? win.parent : null;

  const self: Partial<BridgeApp> =
    this && typeof this === "object" && Object.getPrototypeOf(this) === App.prototype
      ? (this as Partial<BridgeApp>) : {};

  let state: ConnState = { tag: "idle", closeEpoch: 0, attemptEpoch: 0 };
  let activeOrigin = configuredOrigin;
  let hostCaps: HostCapabilities | null = null;
  let hostCtx: HostContext | null = null;
  let themePref: ThemePreference =
    options.themePreference === "light" || options.themePreference === "dark"
      ? options.themePreference : "system";
  let resolvedHostTheme: DocumentTheme | null = null;
  const initialDocTheme: DocumentTheme =
    doc?.documentElement?.getAttribute("data-theme") === "light" ? "light" : "dark";
  if (themePref !== "system") applyDocumentTheme(themePref, doc, win);

  const pending = new Map<string | number, PendingEntry>();
  let nextId = 1;
  let lastRttMs: number | null = null;
  let listening = false;
  let resizeObserver: ResizeObserverLike | null = null;
  let retryTimer: ReturnType<typeof setTimeout> | null = null;
  let retryCancel: (() => void) | null = null;
  let cancelActiveInit: ((reason: string) => void) | null = null;
  let hostCtxSeq = 0;
  let hostCtxQueue: Array<{ seq: number; epoch: number; delta: Partial<HostContext> }> = [];
  let hostCtxChain: Promise<void> | null = null;
  let hostCtxRunning = false;
  let activeSyncGate: { promise: Promise<void>; release: () => void } | null = null;
  let stylesHydrated = false;

  const isConnected = (): boolean => state.tag === "connected";
  const hasServerTools = (): boolean =>
    Boolean(hostCaps?.serverTools && typeof hostCaps.serverTools === "object");

  const post = (payload: unknown): void => {
    if (!target || typeof target.postMessage !== "function") throw new Error("MCP host parent window unavailable");
    target.postMessage(payload, activeOrigin);
  };
  const reply = (id: string | number, result: unknown, error?: { code?: number; message?: string }): void =>
    post(error ? { jsonrpc: JSONRPC_VER, id, error } : { jsonrpc: JSONRPC_VER, id, result });

  const syncHostContext = (ctx: HostContext | null, delta?: Partial<HostContext>): DocumentTheme | null => {
    if (!ctx || typeof ctx !== "object") return null;
    const stylesToApply = !stylesHydrated || delta === undefined ? ctx.styles : delta.styles;
    if (stylesToApply) {
      applyHostStyles(stylesToApply, doc);
      if (doc?.documentElement) stylesHydrated = true;
    }
    const deltaHasTheme =
      isRecord(delta) &&
      (delta.theme !== undefined ||
        delta.colorScheme !== undefined ||
        delta.appearance !== undefined ||
        delta.styles?.variables?.[BG_VAR] !== undefined ||
        delta.styles?.variables?.[VSCODE_BG_VAR] !== undefined);
    const nextTheme =
      (deltaHasTheme
        ? resolveThemeSignal(delta as HostContext, doc, win) ??
          resolveThemeSignal(ctx, doc, win) ??
          resolvedHostTheme
        : resolvedHostTheme) ?? resolveHostTheme(ctx, doc, win);
    const changed = nextTheme !== null && nextTheme !== resolvedHostTheme ? nextTheme : null;
    if (nextTheme !== null) resolvedHostTheme = nextTheme;
    const effective = themePref === "system" ? nextTheme : themePref;
    if (effective) applyDocumentTheme(effective, doc, win);
    return changed;
  };

  function setThemePreference(pref: ThemePreference): DocumentTheme {
    themePref = pref === "light" || pref === "dark" ? pref : "system";
    const effective: DocumentTheme =
      themePref === "system"
        ? resolvedHostTheme ?? (hostCtx ? resolveHostTheme(hostCtx, doc, win) : null) ?? initialDocTheme
        : themePref;
    applyDocumentTheme(effective, doc, win);
    return effective;
  }

  const messageListener = (ev: BridgeMessageEvent): void => { void onMessage(ev); };

  const setListening = (want: boolean): void => {
    if (want && !listening && win?.addEventListener) {
      (win as BridgeWindow).addEventListener?.("message", messageListener);
      listening = true;
    } else if (!want && listening && win?.removeEventListener) {
      (win as BridgeWindow).removeEventListener?.("message", messageListener);
      listening = false;
    }
  };

  const resetAttempt = (
    reason: string,
    bumpClose: boolean,
    retryPromise: Promise<void> | null = null
  ): void => {
    const closeEpoch = state.closeEpoch + (bumpClose ? 1 : 0);
    const attemptEpoch = state.attemptEpoch + 1;
    const keepPromise = retryPromise ?? (state.tag === "connecting" ? state.promise : null);
    state =
      !bumpClose && keepPromise
        ? { tag: "connecting", closeEpoch, attemptEpoch, promise: keepPromise }
        : { tag: "idle", closeEpoch, attemptEpoch };
    hostCaps = null;
    hostCtx = null;
    resolvedHostTheme = null;
    stylesHydrated = false;
    hostCtxQueue = [];
    hostCtxChain = null;
    hostCtxRunning = false;
    const staleGate = activeSyncGate;
    activeSyncGate = null;
    staleGate?.release();
    activeOrigin = configuredOrigin;
    setListening(false);
    resizeObserver?.disconnect();
    resizeObserver = null;
    const cancel = cancelActiveInit;
    cancelActiveInit = null;
    cancel?.(reason);
    for (const entry of pending.values()) {
      entry.clearTimers();
      entry.reject(new Error(reason));
    }
    pending.clear();
  };

  const finishHostCtx = (
    myEpoch: number,
    mySeq: number,
    delta: Partial<HostContext>,
    params: Record<string, unknown>,
    mergedCtx: HostContext
  ): Promise<void> | void => {
    if (myEpoch !== state.attemptEpoch) return;
    if (hostCtxQueue.length > 1) {
      const laters: Array<Record<string, unknown>> = [];
      for (const e of hostCtxQueue) {
        if (e.epoch === myEpoch && e.seq > mySeq) {
          laters.push(e.delta as Record<string, unknown>);
        }
      }
      if (laters.length > 0 && isKeysSuperseded(delta as Record<string, unknown>, laters, STYLE_ROOT_KEYS)) {
        return;
      }
    }
    if (typeof self.onhostcontextchanged === "function") {
      try {
        const r = self.onhostcontextchanged(params as Partial<HostContext>, mergedCtx);
        if (isThenable(r)) {
          return Promise.resolve(r).then(
            () => undefined,
            () => undefined
          );
        }
      } catch {
        /* isolate callback */
      }
    }
  };

  const pruneHostCtxQueue = (myEpoch: number, mySeq: number): void => {
    if (myEpoch !== state.attemptEpoch) return;
    if (hostCtxQueue.length <= 1) hostCtxQueue.length = 0;
    else hostCtxQueue = hostCtxQueue.filter((e) => e.epoch === myEpoch && e.seq > mySeq);
  };

  const finishIdleHostCtx = (myEpoch: number, mySeq: number, doneP: Promise<void> | null): void => {
    const sameEpoch = myEpoch === state.attemptEpoch;
    const gate = sameEpoch ? activeSyncGate : null;
    if (sameEpoch) activeSyncGate = null;
    if (!doneP) {
      pruneHostCtxQueue(myEpoch, mySeq);
      if (myEpoch === state.attemptEpoch) hostCtxRunning = false;
      gate?.release();
      return;
    }
    if (!sameEpoch) {
      gate?.release();
      return;
    }
    const tracked = doneP.finally(() => {
      pruneHostCtxQueue(myEpoch, mySeq);
      if (myEpoch === state.attemptEpoch) hostCtxRunning = false;
      gate?.release();
      if (hostCtxChain === tracked) hostCtxChain = null;
    });
    if (!gate) hostCtxChain = tracked;
  };

  /** Zero-Promise sync fast-path when idle & non-reentrant; strict FIFO chain when async or re-entrant. */
  const dispatchHostContext = (params: Record<string, unknown>): void => {
    const myEpoch = state.attemptEpoch;
    const delta = (isRecord(params) ? params : {}) as Partial<HostContext>;
    hostCtx = mergeHostContext(hostCtx, delta);
    const mergedCtx = hostCtx;
    const changedTheme = syncHostContext(mergedCtx, delta);
    const mySeq = ++hostCtxSeq;

    if (!hostCtxChain && !hostCtxRunning) {
      hostCtxRunning = true;
      hostCtxQueue.push({ seq: mySeq, epoch: myEpoch, delta });
      let themeP: PromiseLike<unknown> | null = null;
      if (changedTheme && typeof self.onhostthemechanged === "function") {
        try {
          const r = self.onhostthemechanged(changedTheme);
          if (isThenable(r)) themeP = r;
        } catch {
          /* isolate callback */
        }
      }
      if (!themeP) {
        const ctxP = finishHostCtx(myEpoch, mySeq, delta, params, mergedCtx);
        finishIdleHostCtx(myEpoch, mySeq, ctxP ?? null);
        return;
      }
      const runAfterTheme = (): Promise<void> | void =>
        finishHostCtx(myEpoch, mySeq, delta, params, mergedCtx);
      const doneP = Promise.resolve(themeP).then(runAfterTheme, runAfterTheme);
      finishIdleHostCtx(myEpoch, mySeq, doneP);
      return;
    }

    hostCtxQueue.push({ seq: mySeq, epoch: myEpoch, delta });
    if (!hostCtxChain) {
      // Event 1 is inside its sync prefix; install a lazy gate so re-entrant events strictly follow it.
      let release!: () => void;
      const gatePromise = new Promise<void>((resolve) => {
        release = resolve;
      });
      activeSyncGate = { promise: gatePromise, release };
      hostCtxChain = gatePromise;
    }
    const runQueued = async (): Promise<void> => {
      try {
        if (myEpoch !== state.attemptEpoch) return;
        if (changedTheme && typeof self.onhostthemechanged === "function") {
          try {
            const r = self.onhostthemechanged(changedTheme);
            if (isThenable(r)) await r;
          } catch {
            /* isolate callback */
          }
        }
        const ctxP = finishHostCtx(myEpoch, mySeq, delta, params, mergedCtx);
        if (ctxP) await ctxP;
      } finally {
        pruneHostCtxQueue(myEpoch, mySeq);
      }
    };
    const tracked = hostCtxChain.then(runQueued, runQueued).finally(() => {
      if (hostCtxChain === tracked) hostCtxChain = null;
    });
    hostCtxChain = tracked;
  };

  function onMessage(ev: BridgeMessageEvent): void {
    if (!target || !ev || ev.source !== target) return;
    if (activeOrigin !== "*" && ev.origin !== activeOrigin) return;
    if (!ev.data || typeof ev.data !== "object") return;
    const msg = ev.data as {
      jsonrpc?: string; id?: string | number; method?: string;
      params?: Record<string, unknown>; result?: unknown;
      error?: { code?: number; message?: string };
    };
    if (msg.jsonrpc !== JSONRPC_VER) return;

    const { id, method } = msg;
    if (id !== undefined && !method) {
      const entry = pending.get(id);
      if (!entry) return;
      pending.delete(id);
      entry.clearTimers();
      if (msg.error) entry.reject(new Error(msg.error.message || "RPC error"));
      else {
        if (entry.isInit && activeOrigin === "*" && typeof ev.origin === "string" && ev.origin && ev.origin !== "null") {
          activeOrigin = ev.origin;
        }
        entry.resolve(msg.result);
      }
      return;
    }

    if (id !== undefined && typeof method === "string") {
      if (method === "ping") {
        try { reply(id, {}); } catch { /* host gone */ }
        return;
      }
      if (method === "ui/resource-teardown") {
        const myEpoch = state.attemptEpoch;
        void (async () => {
          try {
            const res = self.onteardown ? (await self.onteardown(msg.params || {})) ?? {} : {};
            if (myEpoch !== state.attemptEpoch) return;
            reply(id, res);
          } catch (err) {
            if (myEpoch !== state.attemptEpoch) return;
            try { reply(id, null, { code: -32603, message: String(err) }); } catch { /* host gone */ }
          }
        })();
        return;
      }
      try { reply(id, null, { code: -32601, message: "Method not found" }); } catch { /* host gone */ }
      return;
    }

    if (typeof method !== "string") return;
    const params = msg.params || {};
    if (method.startsWith(UI_NOTIF_PREFIX)) {
      const key = method.slice(UI_NOTIF_PREFIX.length);
      if (key === "host-context-changed") {
        dispatchHostContext(params);
        return;
      }
      const fn =
        key === "tool-input" ? self.ontoolinput
          : key === "tool-result" ? self.ontoolresult
            : key === "tool-cancelled" ? self.ontoolcancelled : undefined;
      if (typeof fn === "function") {
        try {
          const r = fn(params);
          if (isThenable(r)) void Promise.resolve(r).catch(() => undefined);
        } catch { /* isolate callback */ }
      }
    } else if (method === "notifications/progress" && params.progressToken != null) {
      for (const entry of pending.values()) {
        if (entry.progressToken === params.progressToken) entry.reset();
      }
    }
  }

  function request<T = unknown>(method: string, params?: unknown, opts: RequestOptions = {}): Promise<T> {
    if (!isConnected() && method !== "ui/initialize") {
      return Promise.reject(new Error("MCP bridge is not connected"));
    }
    const timeoutMs = posNum(opts?.timeoutMs, 75_000);
    const hardCapMs = Math.max(timeoutMs, posNum(opts?.maxTimeoutMs, timeoutMs * 4));
    const id = nextId++;
    const rawTok = (params as { _meta?: { progressToken?: unknown } } | undefined)?._meta?.progressToken;
    const progressToken =
      typeof rawTok === "string" || (typeof rawTok === "number" && Number.isFinite(rawTok)) ? rawTok : null;

    return new Promise<T>((resolve, reject) => {
      const expire = (): void => {
        if (!pending.delete(id)) return;
        entry.clearTimers();
        reject(new Error(`Timeout: ${method}`));
      };
      let timer = setTimeout(expire, timeoutMs);
      const hardTimer = setTimeout(expire, hardCapMs);
      const entry: PendingEntry = {
        resolve: resolve as (v: unknown) => void, reject, isInit: method === "ui/initialize", progressToken,
        clearTimers() { clearTimeout(timer); clearTimeout(hardTimer); },
        reset() { clearTimeout(timer); timer = setTimeout(expire, timeoutMs); },
      };
      pending.set(id, entry);
      try {
        post({ jsonrpc: JSONRPC_VER, id, method, params });
      } catch (err) {
        entry.clearTimers();
        pending.delete(id);
        reject(err);
      }
    });
  }

  function requestInitializeAttempt(
    myAttemptEpoch: number, timeoutMs: number, probeDelays: readonly number[], allowLoadProbe: boolean
  ): Promise<{ protocolVersion?: string; hostCapabilities?: HostCapabilities; hostContext?: HostContext }> {
    return new Promise((resolve, reject) => {
      const initIds = new Set<number>();
      const timers: Array<ReturnType<typeof setTimeout>> = [];
      let loadAttached = false;
      let settled = false;

      const detachLoad = (): void => {
        if (loadAttached && win?.removeEventListener) {
          (win as BridgeWindow).removeEventListener?.("load", onWindowLoad);
          loadAttached = false;
        }
      };
      const onWindowLoad = (): void => {
        detachLoad();
        if (settled || myAttemptEpoch !== state.attemptEpoch) return;
        timers.push(setTimeout(sendProbe, Math.min(LOAD_PROBE_GRACE_MS, Math.max(0, Math.floor(timeoutMs / 4)))));
      };
      const settle = (err: Error | null, val?: { protocolVersion?: string; hostCapabilities?: HostCapabilities; hostContext?: HostContext }): void => {
        if (settled) return;
        settled = true;
        for (const t of timers) clearTimeout(t);
        timers.length = 0;
        detachLoad();
        for (const id of initIds) { pending.get(id)?.clearTimers(); pending.delete(id); }
        initIds.clear();
        if (cancelActiveInit === abort) cancelActiveInit = null;
        if (err) reject(err);
        else resolve(val || {});
      };
      const abort = (reason: string): void => settle(new Error(reason));
      const sendProbe = (): void => {
        if (settled || myAttemptEpoch !== state.attemptEpoch) return;
        const id = nextId++;
        initIds.add(id);
        pending.set(id, {
          resolve: (val) => settle(null, val as { protocolVersion?: string }),
          reject: (err) => settle(err),
          isInit: true, progressToken: null, clearTimers() {}, reset() {},
        });
        try {
          post({
            jsonrpc: JSONRPC_VER, id, method: "ui/initialize",
            params: { appInfo, appCapabilities: caps, protocolVersion: LATEST_PROTOCOL_VERSION },
          });
        } catch (err) {
          pending.delete(id);
          initIds.delete(id);
          settle(err instanceof Error ? err : new Error(String(err)));
        }
      };

      cancelActiveInit = abort;
      timers.push(setTimeout(() => settle(new Error("Timeout: ui/initialize")), timeoutMs));
      sendProbe();
      if (settled) return;
      const rs = (doc as { readyState?: unknown } | null)?.readyState;
      if (allowLoadProbe && (rs === "loading" || rs === "interactive") && win?.addEventListener) {
        (win as BridgeWindow).addEventListener?.("load", onWindowLoad);
        loadAttached = true;
      }
      for (const d of probeDelays) timers.push(setTimeout(sendProbe, d));
    });
  }

  function notification(method: string, params?: unknown): void {
    post(params !== undefined ? { jsonrpc: JSONRPC_VER, method, params } : { jsonrpc: JSONRPC_VER, method });
  }

  function close(): void {
    if (retryTimer !== null) { clearTimeout(retryTimer); retryTimer = null; }
    const cancel = retryCancel;
    retryCancel = null;
    cancel?.();
    resetAttempt("Closed", true);
  }

  async function callServerToolWithMetrics<T = ToolCallResult>(
    params: ToolCallParams, opts: ToolCallOptions = {}
  ): Promise<ToolCallMetrics<T>> {
    if (!isConnected()) throw new Error("MCP bridge is not connected");
    if (!hasServerTools()) throw new Error("MCP host does not advertise serverTools capability");
    const t0 = perfNow();
    const result = await request<T>("tools/call", params, {
      timeoutMs: opts.timeout ?? 75_000, maxTimeoutMs: opts.maxTimeout,
    });
    const totalMs = Math.max(0, perfNow() - t0);
    const typed = result as ToolCallResult | null | undefined;
    const rawServerMs = typed?.structuredContent?.serverMs ?? typed?.serverMs;
    const serverMs = Number.isFinite(rawServerMs) ? Number(rawServerMs) : 0;
    const netRttMs = measureNetRttMs(totalMs, serverMs);
    lastRttMs = netRttMs;
    return { result, totalMs, serverMs, netRttMs };
  }

  function startAutoResizeIfInline(myEpoch: number): void {
    const RO =
      options.ResizeObserver ??
      (typeof ResizeObserver !== "undefined" ? (ResizeObserver as unknown as ResizeObserverConstructor) : null);
    if (!autoResize || hostCtx?.containerDimensions?.maxHeight == null || !RO || !doc?.documentElement) return;
    let queued = false;
    let lastW = 0;
    let lastH = 0;
    const root = doc.documentElement;
    const raf = win?.requestAnimationFrame
      ? (fn: () => void) => win.requestAnimationFrame!(fn)
      : (fn: () => void) => setTimeout(fn, 0);
    const measure = (): void => {
      if (queued) return;
      queued = true;
      raf(() => {
        queued = false;
        if (myEpoch !== state.attemptEpoch || !root.style) return;
        const styles = [root.style, doc.body?.style ?? null].filter(
          (s): s is { height?: string; minHeight?: string } => Boolean(s)
        );
        const saved = styles.map((s) => [s.height ?? "", s.minHeight ?? ""] as const);
        for (const s of styles) { s.height = "max-content"; s.minHeight = "0"; }
        let h = 0;
        let w = 0;
        try {
          h = Math.ceil(root.getBoundingClientRect().height);
          w = Math.ceil(win?.innerWidth || 0);
        } finally {
          styles.forEach((s, idx) => { s.height = saved[idx][0]; s.minHeight = saved[idx][1]; });
        }
        if (w !== lastW || h !== lastH) {
          lastW = w;
          lastH = h;
          notification(`${UI_NOTIF_PREFIX}size-changed`, { width: w, height: h });
        }
      });
    };
    measure();
    resizeObserver = new RO(measure);
    resizeObserver.observe(root);
    if (doc.body) resizeObserver.observe(doc.body);
  }

  function connect(connectOpts: ConnectOptions = {}): Promise<void> {
    if (state.tag === "connected") return Promise.resolve();
    if (state.tag === "connecting") return state.promise;
    const myCloseEpoch = state.closeEpoch;
    const maxRetries = Math.floor(posNum(connectOpts.retries, 0, true));
    const retryDelayMs = posNum(connectOpts.retryDelayMs, 200, true);
    const timeoutMs = posNum(connectOpts.timeoutMs, 20_000);
    const probeDelays = [...(connectOpts.initProbeDelaysMs ?? DEFAULT_PROBES)]
      .map(Number)
      .filter((n) => Number.isFinite(n) && n > 0 && n < timeoutMs);
    const allowLoadProbe = connectOpts.initProbeDelaysMs === undefined || probeDelays.length > 0;

    let resolveConn!: () => void;
    let rejectConn!: (err: unknown) => void;
    const p = new Promise<void>((resolve, reject) => {
      resolveConn = resolve;
      rejectConn = reject;
    });
    // Transition to "connecting" BEFORE running synchronous sendProbe()/postMessage so
    // a synchronous close() or re-entrant connect() inside postMessage sees the live state.
    state = { tag: "connecting", closeEpoch: myCloseEpoch, attemptEpoch: state.attemptEpoch, promise: p };

    void (async () => {
      let lastErr: unknown = null;
      for (let attempt = 0; attempt <= maxRetries; attempt += 1) {
        if (myCloseEpoch !== state.closeEpoch) throw new Error("Closed");
        const myAttemptEpoch: number = state.attemptEpoch;
        setListening(true);
        try {
          const res = await requestInitializeAttempt(myAttemptEpoch, timeoutMs, probeDelays, allowLoadProbe);
          if (myCloseEpoch !== state.closeEpoch) throw new Error("Closed");
          if (!res || typeof res !== "object" || res.protocolVersion !== LATEST_PROTOCOL_VERSION) {
            throw new Error(`Unsupported protocol version: ${res?.protocolVersion ?? "missing"}`);
          }
          hostCaps = res.hostCapabilities || {};
          hostCtx = res.hostContext || null;
          state = { tag: "connected", closeEpoch: myCloseEpoch, attemptEpoch: myAttemptEpoch };
          const changedTheme = syncHostContext(hostCtx);
          if (changedTheme && typeof self.onhostthemechanged === "function") {
            hostCtxRunning = true;
            try {
              await self.onhostthemechanged(changedTheme);
            } catch {
              /* isolate callback */
            } finally {
              if (myAttemptEpoch === state.attemptEpoch) {
                const gate = activeSyncGate;
                activeSyncGate = null;
                hostCtxRunning = false;
                gate?.release();
              }
            }
          }
          if (myCloseEpoch !== state.closeEpoch) throw new Error("Closed");
          notification(`${UI_NOTIF_PREFIX}initialized`);
          startAutoResizeIfInline(myAttemptEpoch);
          return;
        } catch (err) {
          lastErr = err;
          if (myCloseEpoch !== state.closeEpoch) throw new Error("Closed");
          resetAttempt("Handshake retry", false, p);
          if (attempt < maxRetries) {
            await new Promise<void>((resolve, reject) => {
              retryCancel = () => reject(new Error("Closed"));
              retryTimer = setTimeout(() => { retryTimer = null; retryCancel = null; resolve(); }, retryDelayMs);
            });
            if (myCloseEpoch !== state.closeEpoch) throw new Error("Closed");
          }
        }
      }
      throw lastErr;
    })()
      .finally(() => {
        if (state.tag === "connecting" && state.promise === p) {
          state = { tag: "idle", closeEpoch: state.closeEpoch, attemptEpoch: state.attemptEpoch };
        }
      })
      .then(resolveConn, rejectConn);

    return p;
  }

  return Object.assign(self, {
    setThemePreference,
    getThemePreference: () => themePref,
    getResolvedHostTheme: () => resolvedHostTheme,
    isConnected,
    hasServerTools,
    getHostCapabilities: () => hostCaps,
    getHostContext: () => hostCtx,
    getLastRttMs: () => lastRttMs,
    request,
    notification,
    close,
    connect,
    callServerTool: <T = ToolCallResult>(params: ToolCallParams, opts: ToolCallOptions = {}) =>
      callServerToolWithMetrics<T>(params, opts).then((r) => r.result),
    callServerToolWithMetrics,
  });
}
