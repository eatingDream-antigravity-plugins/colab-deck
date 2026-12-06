import type { ThemePreference, ToolCallResult } from "./kit/bridge.ts";
import { tr, fmtDur, fmtCu, fmtErr, projectChart, type BalancePoint, type Locale, type LocalizedText } from "./i18n.ts";
import { adaptPollDelay, canSchedulePoll, createHostRpcGate, createSingleFlightPoller, updateEwmaRtt, type HostRpcGate } from "./sync.ts";
import { nextRadioOption, syncRadioGroup } from "./a11y.ts";

export interface ColabAccount { id: string; label?: string; email?: string | null; auth_mode?: string; }
export interface ColabWatchdog { armed?: boolean; deadline_epoch?: number | null; remaining_secs?: number | null; }
export interface ColabGuardConcern { kind?: string; limit?: string; current?: number; threshold?: number; }
export interface ColabGuardDecision { decision?: string; concerns?: ColabGuardConcern[]; }
export interface ColabRegionCountry { en?: string; "zh-CN"?: string; }
export interface ColabExpectedRate { vram_gib?: number | null; high_mem?: boolean; cu_per_hour?: number | null; source?: string; measured_at_epoch?: number | null; }
export interface ColabSession {
  display_name?: string; endpoint?: string; hardware?: string; watchdog?: ColabWatchdog | null; is_orphan?: boolean;
  shape?: string; gpu?: string; vram_mib?: number; region?: string | null; country?: ColabRegionCountry | null;
  drive_connected_at_epoch?: number | null; rate_cu_per_hour?: number | null; rate_measured?: boolean;
  pending_stop?: boolean; state?: string; external_name?: string; started_at_epoch?: number | null;
  uptime_secs?: number | null; start_source?: string; spend_cu?: number | null; spend_estimated?: boolean;
  guard_decision?: ColabGuardDecision | null;
}
export interface ColabCodeRun {
  exec_id: string; session: string; endpoint?: string | null; language: string; code_bytes: number; state: string;
  output_file?: string | null; output?: string; output_skipped_bytes?: number; exit_code?: number | null;
  started_at_secs?: number; ended_at_secs?: number | null; error?: string | null;
}
export interface ColabPluginLoadError { dir: string; message: string; }
export interface ColabAccountSummarySession { display_name?: string; is_orphan?: boolean; endpoint?: string; hardware?: string; region?: string | null; country?: ColabRegionCountry | null; }
export interface ColabAccountSummary {
  id: string; label?: string; email?: string | null; auth_mode?: string; active?: boolean;
  balance_cu?: number | null; projected_balance_cu?: number | null; rate_cu_per_hour?: number | null;
  stale?: boolean; sampled_at_epoch?: number | null; session_count?: number;
  sessions?: ColabAccountSummarySession[]; error?: string | null;
}
export interface ColabMultiAccountTotals {
  account_count?: number; accounts_with_balance?: number; total_balance_cu?: number | null;
  total_projected_balance_cu?: number | null; total_rate_cu_per_hour?: number | null; total_sessions?: number;
}
export interface ColabPendingStop { endpoint?: string; session?: string; is_orphan?: boolean; status?: { last_error?: string } | null; }
export interface ColabProvisionJob { job_id: string; name?: string; accelerator?: string; done?: boolean; error?: unknown; last_status?: string; }
export interface ColabEndedSession { name?: string; hardware?: string; stop_reason?: string; ended_at_epoch?: number; duration_secs?: number; spend_cu?: number | null; }
export interface ColabTunnel { id: number | string; local_url: string; spec: { session: string; remote_port: number }; state?: { state?: string; error?: { ui_kind?: string; localized?: LocalizedText | null } | null } | null; healthy?: boolean | null; }
export interface ColabPluginInput { id: string; type?: string; label?: LocalizedText; help?: LocalizedText; default?: string | number | boolean; options?: string[]; required?: boolean; }
export interface ColabPluginStage { id: string; label?: LocalizedText; }
export interface ColabPluginItem { bundled?: boolean; manifest: { id: string; name?: LocalizedText; description?: LocalizedText; needs?: string[]; provision?: { accelerator?: string }; inputs?: ColabPluginInput[]; stages?: ColabPluginStage[]; }; }
export interface ColabPluginEndpoint { local_url?: string; path?: string; kind?: string; }
export interface ColabPluginRun { run_id: string; state?: string; stage?: string; progress?: number | null; session?: string; endpoint?: string; plugin_id?: string; message?: string; endpoints?: ColabPluginEndpoint[]; log_tail?: string[]; created?: boolean; drive_step?: string | null; drive_consent_url?: string | null; }
export interface ColabHfModel { id: string; downloads: number; }
export interface ColabHfFitItem { vram_gib: number; fits: boolean; quant?: string; kv?: string; }
export interface ColabHfFitResult { repo: string; fits?: ColabHfFitItem[]; }
export interface ColabSwitchPreviewData { closing_tunnels?: unknown[]; open_tunnels?: number; watched_sessions?: { name: string; remaining_secs?: number | null }[]; unwatched_sessions?: { name: string }[]; orphan_sessions?: { external_name?: string; hardware?: string; endpoint?: string }[]; }
export interface ColabGuardSettings { max_runtime_secs?: number | null; idle_timeout_secs?: number | null; max_spend_cu?: number | null; min_balance_cu?: number | null; }
export interface ColabSettings { locale?: string; theme?: string; last_host_theme?: string; disabled_plugins?: string[]; pinned_plugins?: string[]; defaults?: { accelerator?: string; min_vram_mib?: number | null; high_mem?: boolean; wait_for_capacity_secs?: number; max_concurrent_sessions?: number; poll_active_secs?: number; poll_idle_secs?: number; guard?: ColabGuardSettings; }; }
export interface ColabSnap {
  rev: number; bootTs?: number; partial?: boolean; unchanged?: boolean; syncing?: boolean; backend_mode?: string;
  guard_paused?: boolean; host_guard_paused?: boolean; settings_error?: string | null; last_error?: string | null;
  last_error_kind?: string | null; last_error_localized?: LocalizedText | null; active_account?: ColabAccount | null;
  accounts?: ColabAccount[]; settings?: ColabSettings; settings_path?: string;
  env?: { colab_found?: boolean; colab_version?: string; colab_version_ok?: boolean | null; adc_file_present?: boolean; ssh_key_ready?: boolean; colab_path?: string; unadopted_cli_sessions?: number; install_hint?: string; login_hint?: string } | null;
  usage?: { projected_balance_cu?: number | null; stale?: boolean; rate_cu_per_hour?: number | null; eta_secs?: number | null } | null;
  balance_history?: BalancePoint[]; sessions?: ColabSession[]; pending_stops?: ColabPendingStop[];
  provision_jobs?: ColabProvisionJob[]; ended_sessions?: ColabEndedSession[]; tunnels?: ColabTunnel[];
  plugins?: ColabPluginItem[]; plugin_runs?: ColabPluginRun[]; code_runs?: ColabCodeRun[];
  plugin_errors?: ColabPluginLoadError[]; plugins_dir?: string; community_plugins_url?: string;
  account_summaries?: ColabAccountSummary[]; multi_account_totals?: ColabMultiAccountTotals;
  hf_token_set?: boolean;
  hardware_rates?: Record<string, { cu_per_hour?: number; measured?: boolean; high_mem_cu_per_hour?: number | null; high_mem_measured?: boolean; tiers?: ColabExpectedRate[]; high_mem_tiers?: ColabExpectedRate[] }>;
  server_ms?: number; snapshot?: ColabSnap;
}
export interface ColabMcpToolResult extends ToolCallResult { isError?: boolean; content?: Array<{ type?: string; text?: string }>; }
export interface ColabHostAdapter {
  doc: Document;
  win?: Window;
  embedded: boolean;
  initialBoot?: ColabSnap | null;
  fromCache?: boolean;
  freshBoot?: boolean;
  initialLang?: Locale;
  initialTheme?: ThemePreference;
  initialReady?: boolean;
  initialCanCallTools?: boolean;
  canCallTools?: () => boolean;
  isHidden?: () => boolean;
  rpcGate?: HostRpcGate;
  callTool: (tool: string, args: Record<string, unknown>) => Promise<ColabMcpToolResult | undefined>;
  connectBridge?: () => Promise<boolean>;
  onSaveCache?: (snap: ColabSnap) => void;
  onThemeChange?: (pref: ThemePreference) => void;
  onPersistHostTheme?: (ht: "light" | "dark") => void;
  onRefresh?: () => void;
  notifyFlash?: (msg: string, tone?: "ok" | "er") => void;
  copyText?: (text: string, label?: string) => Promise<void> | void;
  openLink?: (url: string) => void;
}
export interface ColabViewHandle {
  setConnectionState: (opts: { ready: boolean; canCallTools: boolean; epochBump?: boolean }) => void;
  applyToolResult: (res: ColabMcpToolResult | ColabSnap | null | undefined) => void;
  setLang: (lang: Locale) => void;
  setTheme: (pref: ThemePreference) => void;
  persistHostTheme: (ht: "light" | "dark") => void;
  onHide: () => void;
  onReveal: () => void;
  bootPoll: () => void;
  setDown: () => void;
  destroy: () => void;
}

type RpcError = Error & { code?: string; loc?: LocalizedText | null };
type TabId = "overview" | "sessions" | "tunnels" | "deploy" | "settings";
type FieldKind = "acc" | "sel" | "chk" | "txt" | "number";
type FieldDef = readonly [string, string, FieldKind, (Record<string, unknown> | null)?, string?];
type DirtyForm = HTMLFormElement & { _d?: number };
type ElemAttrs = string | Record<string, unknown> | null | undefined;
type ElemChild = Node | string | number | boolean | null | undefined;

export function mountColabView(root: HTMLElement, host: ColabHostAdapter): ColabViewHandle {
  const DC = host.doc, win = host.win, embedded = host.embedded, rpcGate = host.rpcGate ?? createHostRpcGate();
  const ST = String, CT = clearTimeout, OA = Object.assign, OE = Object.entries;
  const { round: MR, max: MX, min: MN } = Math, NF = Number.isFinite, NI = Number.isInteger;
  const ACCS = "G4 A100 H100 L4 T4 NONE V5E1 V6E1".split(" "), GPU_ACCS = ACCS.slice(0, 5), NO_HM = new Set(["L4", "G4", "H100", "V5E1", "V6E1"]);
  const TABS: readonly TabId[] = ["overview", "sessions", "tunnels", "deploy", "settings"];
  const NS = "http://www.w3.org/2000/svg", CK = "checkbox", NM = "number", PW = "password";
  const CM = (x: string): string => `colab_${x}`, TS = CM("session_action"), TT = CM("tunnel_action"), TP = CM("app_plugins"), TA = CM("app_accounts"), TK = CM("app_settings"), TW = CM("app_watchdog"), LL = "llama-cpp";
  const RNG: readonly (readonly [number, string])[] = [[3600, "c1"], [21600, "c2"], [86400, "c3"], [604800, "c4"], [0, "c5"]], BNT = "bridge_no_tools", CLE = "cli_error";
  const AP = "aria-pressed", AS = "aria-selected", ACK = "aria-checked", OK = "ok", WN = "wn", ER = "er", IN0 = "in", AC = "ac", T3 = "t3", ZH: Locale = "zh-CN", MT = "mt", PL0 = "pl", LS = "ls", TT0 = "tt", MU = "mu", MN0 = "mn", BS0 = "b s";
  const isOff = (s: string | undefined): boolean => s === "stopped" || s === "failed";
  const GF: readonly FieldDef[] = [["ac", "accelerator", "acc", null], ["mr", "max_runtime_h", NM, { min: 0, step: 0.5 }], ["im", "idle_min", NM, { min: 0, step: 5 }], ["ms", "max_spend_cu", NM, { min: 0, step: 1 }], ["bf", "min_balance_cu", NM, { min: 0, step: 1 }]];
  const NK = GF.slice(1).map((x) => x[1]), KA = "__accelerator", KMC = "max_concurrent_sessions", KPA = "poll_active_secs", KPI = "poll_idle_secs";
  const THS: readonly ThemePreference[] = ["system", "light", "dark"], parseTh = (v: unknown): ThemePreference => (v === "light" || v === "dark" ? v : "system");

  const Q = <E extends Element = Element>(s: string, r: ParentNode): E | null => r.querySelector<E>(s);
  const T = (n: Element, v: unknown): void => { const s = v == null ? "" : ST(v); if (n.textContent !== s) n.textContent = s; };
  const L = (n: Element, k: string, v?: Record<string, unknown>): void => T(n, t(k, v));
  const H = (n: HTMLElement | SVGElement, h: unknown): void => { if ("hidden" in n) n.hidden = !!h; else n.style.display = h ? "none" : ""; };
  const HE = (e: HTMLElement, l: HTMLElement, n: unknown): void => { H(e, n); H(l, !n); };
  const D = (n: HTMLElement, k: string, v: unknown): void => { n.dataset[k] = v == null ? "" : ST(v); };
  const K = (n: HTMLElement, v: unknown): void => D(n, "k", v);
  const PT = (n: HTMLElement, v: unknown, k: string): void => { T(n, v); K(n, k); };
  const PK = (n: HTMLElement, k: string, c: string): void => PT(n, t(k), c);
  const PE = (n: HTMLElement, nm: unknown, ep: unknown): void => { D(n, "name", nm); D(n, "ep", ep); };
  const TG = (n: Element, c: string, v: unknown): void => { n.classList.toggle(c, !!v); };
  const A = (n: Element, k: string, v: unknown): void => { if (v == null) n.removeAttribute(k); else n.setAttribute(k, ST(v)); };

  const I18: [Element, string, string | undefined][] = [], R = <X extends Element>(n: X, k: string, a?: string): X => (I18.push([n, k, a]), n);
  function E<K0 extends keyof HTMLElementTagNameMap>(tag: K0, a?: ElemAttrs, ...ks: ElemChild[]): HTMLElementTagNameMap[K0] {
    const n = DC.createElement(tag);
    if (typeof a === "string") n.className = a;
    else if (a) for (const [k, v] of OE(a)) if (v != null && v !== false) {
      if (k === "c") n.className = ST(v);
      else if (k === "t") n.textContent = ST(v);
      else if (k === "h") n.hidden = !!v;
      else if (k === "v" && "value" in n) (n as HTMLInputElement).value = ST(v);
      else if (k === "ck" && "checked" in n) (n as HTMLInputElement).checked = !!v;
      else n.setAttribute(k, v === true ? "" : ST(v));
    }
    for (const c of ks) if (c != null && c !== false) n.append(typeof c === "object" ? c : ST(c));
    return n;
  }
  const DV = (c?: ElemAttrs, ...k: ElemChild[]): HTMLDivElement => E("div", c, ...k), DH = (c: string, ...k: ElemChild[]): HTMLDivElement => DV({ c, h: 1 }, ...k);
  const CD = (...k: ElemChild[]): HTMLDivElement => DV("cd", ...k), CK0 = (k: string, ...c: ElemChild[]): HTMLDivElement => DV({ c: "cd", "data-k": k, h: 1 }, ...c);
  const RW = (...k: ElemChild[]): HTMLDivElement => DV("rw", ...k), RL = (...k: ElemChild[]): HTMLDivElement => DV("rl", ...k), IT = (...k: ElemChild[]): HTMLDivElement => DV("hr-row", ...k);
  const SP = (c?: string, x?: string): HTMLSpanElement => E("span", x ? { c, t: x } : c), S3 = (n: number, c?: string): HTMLSpanElement[] => Array.from({ length: n }, () => SP(c)), PL = (k: string, x: string, h?: number): HTMLSpanElement => E("span", { c: PL0, "data-k": k, t: x, h });
  const IN = (o?: ElemAttrs, ph?: string): HTMLInputElement => { const n = E("input", o); return ph ? R(n, ph, "placeholder") : n; }, LB = (k?: string): HTMLLabelElement => { const n = E("label", "kl"); return k ? R(n, k) : n; };
  const SL = (o?: ElemAttrs, ...k: ElemChild[]): HTMLSelectElement => E("select", o, ...k), OP = (v?: string, x?: string): HTMLOptionElement => E("option", v != null ? { v, t: x } : null);
  const B = (c: string, a: string, k?: string | null, ex?: Record<string, unknown>): HTMLButtonElement => { const n = E("button", OA({ c, "data-a": a }, ex)); return k ? R(n, k) : n; }, BS = (x: string, a: string, k?: string | null, ex?: Record<string, unknown>): HTMLButtonElement => B(x ? `${BS0} ${x}` : BS0, a, k, ex);
  const S = <K0 extends keyof SVGElementTagNameMap>(tag: K0, a?: Record<string, unknown> | null, ...ks: ElemChild[]): SVGElementTagNameMap[K0] => { const n = DC.createElementNS(NS, tag); for (const [k, v] of OE(a || {})) if (v != null) n.setAttribute(k, ST(v)); for (const c of ks) if (c) n.append(typeof c === "object" ? c : ST(c)); return n; };

  const boltSvg = () => S("svg", { width: "14", height: "14", viewBox: "0 0 16 16" }, S("path", { d: "M9.5 1.5L3.5 9h4.2L6.5 14.5 12.5 7H8.3z" }));
  const d0El = SP("dt"), m0El = B("b p s", "gt", null, { "data-v": "settings", h: 1 }), s0El = B("hdr-acc el", "gt", null, { "data-v": "settings", h: 1 });
  const fbEl = SP("fb el"), alEl = SP(), abEl = E("button", { c: "ch", "data-a": "au" }, SP("sd"), alEl);
  const lgEn = E("button", { "data-a": "lg", "data-v": "en", t: "EN" }), lgZh = E("button", { "data-a": "lg", "data-v": "zh-CN", t: "中文", [AP]: "true" });
  const rbEl = R(E("button", { c: "b ib", "data-a": "rf" }, S("svg", { width: "14", height: "14", viewBox: "0 0 24 24" }, S("path", { d: "M21 12a9 9 0 1 1-2.6-6.4M21 3v6h-6" }))), "rf", "aria-label");
  const hdEl = embedded ? null : E("header", "hd", E("span", { c: "em", "aria-hidden": "true" }, boltSvg(), d0El), SP("wm", "Colab Deck"), m0El, s0El, DV("f1 ov", E("span", { c: "fb el", h: 1 })), DV("rl fs0", abEl, DV("seg", lgEn, lgZh), rbEl));
  const fbOut = hdEl ? Q<HTMLElement>(".fb", hdEl)! : fbEl;
  const swEl = DV({ c: "swp ov", "aria-hidden": "true" }, E("i")), btEl = SP("f1 wb"), bdEl = R(BS("", "bd", null, { h: 1 }), "dt"), baEl = R(BS("c", "rc", null, { h: 1 }), "ry"), bxEl = R(B("b bx", "xb", null, { t: "×" }), "cl", "aria-label"), brEl = E("pre", { c: "lg wb", h: 1 });
  const bnEl = DV({ c: "bnr", role: "status", h: 1 }, RW(btEl, DV("rl fs0", bdEl, baEl, bxEl)), brEl);
  const tbEl = E("nav", { c: "tabs", role: "tablist" }), mnEl = E("main");
  const tabBtns: HTMLButtonElement[] = [], panes = {} as Record<TabId, HTMLElement>;
  for (const n of TABS) { const btn = E("button", { c: "tb", role: "tab", "data-tab": n, [AS]: ST(n === TABS[0]) }), sec = E("section", { c: "vw", h: n !== TABS[0] }); tbEl.append(btn); mnEl.append(sec); tabBtns.push(btn); panes[n] = sec; }
  const apEl = DV({ c: "app", h: !embedded, "data-ps": "0" }, ...(hdEl ? [hdEl] : []), swEl, bnEl, tbEl, mnEl);
  const scopeEl = DV(embedded ? { c: "cb-scope", "data-embedded": "1" } : "cb-scope", apEl);
  root.replaceChildren(scopeEl);

  const syncMaps = new WeakMap<Element, Map<string, readonly [Element, ...Element[]]>>();
  function sync<X, R0 extends readonly [Element, ...Element[]]>(p: Element, items: readonly X[], keyFn: (it: X, i: number) => string | number, mk: (it: X) => R0, upd: (r: R0, it: X) => void): void {
    let map = syncMaps.get(p) as Map<string, R0> | undefined;
    if (!map) { map = new Map(); syncMaps.set(p, map); }
    const seen = new Set<string>();
    items.forEach((it, i) => { const k = ST(keyFn(it, i)); seen.add(k); let r = map.get(k); if (!r) map.set(k, r = mk(it)); upd(r, it); if (p.children[i] !== r[0]) p.insertBefore(r[0], p.children[i] || null); });
    for (const [k, r] of map) if (!seen.has(k)) { r[0].remove(); map.delete(k); }
  }

  const accLbl = (a?: string): string => a === "NONE" ? "CPU" : a === "V5E1" ? "TPU v5e" : a === "V6E1" ? "TPU v6e" : (a || "");
  const syncSel = (sel: HTMLSelectElement, items: readonly ColabSession[], z?: string): void => {
    const prev = sel.value, opts: readonly { display_name?: string; hardware?: string }[] = z ? [{}, ...items] : items.length ? items : [{}];
    sync(sel, opts, (x) => x.display_name || "_", () => [OP()] as const, (r, { display_name: d = "", hardware: h }) => { r[0].value = d; T(r[0], d ? `${d} (${accLbl(h)})` : (z || "—")); });
    if (prev && opts.some((x) => x.display_name === prev)) sel.value = prev;
  };
  const mkEmp = (k: string): HTMLDivElement => DV("cd ep", E("span", { c: "em", "aria-hidden": "true" }, boltSvg(), SP("dt")), R(SP(), k));
  const mkAcc = (name: string, list: readonly string[] = ACCS): HTMLSelectElement => SL({ name }, ...list.map((a) => OP(a, accLbl(a))));
  const mkFlds = (defs: readonly FieldDef[]): [HTMLDivElement, HTMLSelectElement | HTMLInputElement][] => defs.map(([lk, name, kind, opts, ph]) => {
    const ctl = kind === "acc" ? mkAcc(name) : kind === "sel" ? SL({ name }) : IN(OA({ name, type: kind === "chk" ? CK : kind === NM ? NM : "text" }, opts), ph), lb = LB(lk);
    return [kind === "chk" ? DV("rl ck", ctl, lb) : DV("fi", lb, ctl), ctl];
  });
  const mkFrm = (flds: readonly [HTMLDivElement, unknown][], cb?: () => void): DirtyForm => { const f: DirtyForm = E("form", "fg", ...flds.map((x) => x[0])); f.oninput = () => (f._d = 1); f.onchange = () => { f._d = 1; cb?.(); }; return f; };

  let snap: ColabSnap | null = null, snapAt = Date.now(), lastSync = 0, snapFromCache = false, tab: TabId = TABS[0], lang: Locale = host.initialLang ?? ZH, pickedLang = embedded, chartIdx = 2;
  let themePref: ThemePreference = host.initialTheme ?? "system", lastHostTheme: "light" | "dark" = "dark", themeLocked = embedded;
  let auto = true, busy = false, pollT: ReturnType<typeof setTimeout> | null = null, delayMs = 4e3, ewmaRttMs = 0, pollSeq = 0, failCount = 0, down = false, downGen = 0;
  let ready = host.initialReady ? 1 : 0, canTools = host.initialCanCallTools ? 1 : 0, connOk = !!(ready && canTools), epoch = 0, snapEp = -1, destroyed = false;
  let armed: string | null = null, newSessOpen = false, swPrev: { id: string; data: ColabSwitchPreviewData } | null = null, hfModels: ColabHfModel[] = [], hfFit: ColabHfFitResult | null = null;
  let selPlg = LL, builtPlg: string | null = null, builtPlgId: string | null = null, selRepo = "unsloth/Qwen3-32B-GGUF";
  let pendingDis: string[] | null = null, pendingPin: string[] | null = null, disSeq = 0, pinSeq = 0;
  let bnr: { k: string; m: string; r?: number; raw?: string | null; key: string } | null = null, bnrRaw = false, dimErr: string | null = null, fbT: ReturnType<typeof setTimeout> | undefined;

  const hst = (): boolean => (host.canCallTools ? host.canCallTools() : !!canTools);
  const hid = (): boolean => (host.isHidden ? host.isHidden() : !!DC.hidden);
  const emb = (): boolean => (embedded ? true : !!(win?.parent && win.parent !== win));
  const actA = (): ColabAccount | null | undefined => snap?.active_account;
  const openLink = (url?: string): void => { if (!url) return; if (host.openLink) host.openLink(url); else win?.open?.(url, "_blank", "noopener,noreferrer"); };
  const t = (k: string, v?: Record<string, unknown> | null): string => tr(lang, k, v), dur = (s: number | null | undefined): string => fmtDur(s, lang);
  const stL = (k: string): string => { const m = k === "user" ? "user_stop" : k, v = t(`s.${m}`); return v === `s.${m}` ? k : v; };
  const loc = (m?: LocalizedText | null): string => m?.[lang] || m?.en || Object.values(m || {})[0] || "";
  const accName = (a?: ColabAccount | null): string => !a ? "" : a.label === "Local ADC" ? t("gd") : (a.label || "");
  const isPs = (s?: ColabSnap | null): boolean => !!((s?.guard_paused || s?.host_guard_paused) && !s?.syncing);
  const optN = (v: unknown): number | null => v !== "" && v != null && NF(+v) ? +v : null, posN = (v: unknown): number | null => { const n = optN(v); return n != null && n > 0 ? n : null; };
  const chkN = (f: Record<string, unknown>, ks: readonly string[]): boolean => ks.every((k) => { const s = `${f[k] ?? ""}`.trim(); return !s || (+s >= 0 && NF(+s)); });
  const P = <O extends Record<string, unknown>>(o: O, ds?: DOMStringMap): O & Record<string, unknown> => OA(o, ds?.ep && { endpoint: ds.ep }, actA()?.id && { account_id: actA()!.id }, snap?.backend_mode && { expected_backend_mode: snap.backend_mode });
  const gd = (g: ColabGuardSettings): (string | number)[] => [g.max_runtime_secs ? g.max_runtime_secs / 3600 : "", g.idle_timeout_secs ? MR(g.idle_timeout_secs / 60) : "", g.max_spend_cu ?? "", g.min_balance_cu ?? ""];
  const flash = (m: string): void => { if (embedded) { host.notifyFlash?.(m, "ok"); return; } T(fbOut, m); H(fbOut, 0); CT(fbT); fbT = setTimeout(() => H(fbOut, 1), 2600); };

  function curBnr() {
    if (bnr) return bnr;
    const s = snap, se = s?.settings_error, le = s?.last_error;
    if (se && dimErr !== `s:${se}`) return { k: WN, m: t("fb"), raw: se, key: `s:${se}` };
    if (le && s) { const key = `e:${s.last_error_kind || ""}:${le}`; if (dimErr !== key) return { k: ER, m: fmtErr(lang, s.last_error_kind, s.last_error_localized), raw: le, key }; }
    if (down) return { k: WN, m: auto && emb() ? t("lo", { s: dur(MR(delayMs / 1e3)) }) : t("of"), r: 1, key: "down" };
    return undefined;
  }
  function syncBnr(): void {
    const p = curBnr();
    if (!p) { bnrRaw = false; H(bnEl, 1); return; }
    K(bnEl, p.k); T(btEl, p.m); H(bdEl, !p.raw); T(brEl, p.raw || ""); H(brEl, !p.raw || !bnrRaw); H(baEl, !p.r); H(bnEl, 0);
  }
  const showBnr = (m: string, k = WN, r = 0, raw: string | null = null): void => { dimErr = null; bnrRaw = false; bnr = { m, k, r, raw, key: `u:${m}` }; syncBnr(); };
  const showErr = (k: string, raw: string, locO?: LocalizedText | null, r = 0): void => showBnr(fmtErr(lang, k, locO), ER, r, raw || null);

  function parseR(r: ColabMcpToolResult | null | undefined): Partial<ColabSnap> & { error?: string; kind?: string; localized?: LocalizedText; snapshot?: ColabSnap; url?: string; fits?: ColabHfFitItem[]; repo?: string; models?: ColabHfModel[] } & ColabSwitchPreviewData | undefined {
    if (r?.structuredContent) return r.structuredContent as unknown as Partial<ColabSnap> & ColabSwitchPreviewData;
    try { const txt = r?.content?.find((c) => c.type === "text")?.text; return txt ? (JSON.parse(txt) as Partial<ColabSnap> & ColabSwitchPreviewData) : undefined; } catch { return undefined; }
  }
  const nowS = (): number => (Date.now() / 1e3) | 0, elap = (): number => MX(0, ((Date.now() - snapAt) / 1e3) | 0);
  const liveUp = (x: ColabSession): number | null => x.started_at_epoch != null ? MX(0, nowS() - x.started_at_epoch) : (x.uptime_secs != null ? x.uptime_secs + elap() : null);
  const liveRem = (w?: ColabWatchdog | null): number | null => !w?.armed ? null : (w.deadline_epoch != null ? MX(0, w.deadline_epoch - nowS()) : (w.remaining_secs != null ? MX(0, w.remaining_secs - elap()) : null));
  const extLbl = (hw?: string): string => hw ? t("eh", { hw: accLbl(hw) }) : t("eu"), isUnk = (v?: string | null): boolean => !v || /^\[\x3f\]$/.test(v);
  const sName = ({ is_orphan: o, external_name: e, display_name: d, hardware: h }: ColabSession): string => o ? (e || extLbl(h)) : (isUnk(d) ? extLbl(h) : d!);
  const upTxt = (x: ColabSession): string => { const d = dur(liveUp(x)); return `${t("up")} ${x.start_source === "first_seen" ? (lang === ZH ? `${d}以上` : `${d}+`) : d}`; };
  const spTxt = (x: ColabSession): string => `${t("sp")} ${x.spend_cu != null ? `${x.spend_estimated ? "≈ " : ""}${fmtCu(x.spend_cu)} CU` : "—"}`;
  const locRegion = (reg?: string | null, c?: ColabRegionCountry | null): string | null => { if (!reg) return null; const cn = c ? (c[lang] || c.en) : ""; return cn ? `${cn} (${reg})` : reg; };
  const rateTxt = (a: string, hi?: boolean, minVramMib?: number | null): string => {
    const r = snap?.hardware_rates?.[a]; if (!r) return "";
    const u = !!(hi && !NO_HM.has(a));
    const rawTiers = u && r.high_mem_tiers?.length ? r.high_mem_tiers : r.tiers;
    if (rawTiers && rawTiers.length > 1) {
      const minGib = minVramMib && minVramMib > 0 ? minVramMib / 1024 : 0;
      const filtered = minGib > 0 ? rawTiers.filter((x) => !x.vram_gib || x.vram_gib >= minGib) : rawTiers;
      const shown = filtered.length ? filtered : rawTiers;
      return shown.map((x) => {
        const pfx = x.vram_gib ? `${x.vram_gib} GB: ` : "";
        if (x.cu_per_hour == null) return `${pfx}${t("uk")}`;
        const meas = x.source === "measured";
        return `${pfx}${meas ? "" : "≈ "}${fmtCu(x.cu_per_hour)} CU/h (${t(meas ? "me" : "es")})`;
      }).join(" · ");
    }
    const useHi = u && r.high_mem_cu_per_hour != null;
    return `≈ ${fmtCu(useHi ? r.high_mem_cu_per_hour : r.cu_per_hour)} CU/h (${t((useHi ? r.high_mem_measured : r.measured) ? "me" : "es")})`;
  };
  const L0: Record<string, string> = { runtime: "r", spend: "s", balance: "b" };
  const fmtWarn = ({ kind: k, limit: l, current: c, threshold: h }: ColabGuardConcern): string => { const p = (l && L0[l]) || "b"; return k === "usage_unknown" ? t("wu", { l: t(`l${p}`) }) : t(`w${p}`, p === "r" ? { c: dur(c), t: dur(h) } : { c: fmtCu(c), t: fmtCu(h) }); };
  const fmtTick = (sec: number, isL: boolean): string => { const d = new Date(sec * 1e3), p = (n: number): string => ST(n).padStart(2, "0"); return isL ? `${p(d.getMonth() + 1)}-${p(d.getDate())}` : `${p(d.getHours())}:${p(d.getMinutes())}`; };

  function mkPsCard(): [HTMLDivElement, (ps: ColabPendingStop[], ss?: ColabSession[]) => void] {
    const ls = DV(LS), box = CK0(ER, R(DV(TT0), "sf"), ls);
    return [box, (ps, ss = []) => {
      H(box, !ps.length); if (!ps.length) return;
      sync(ls, ps, (p) => p.endpoint || p.session || "", () => { const a = SP(MN0), b = SP(MU), c = BS("d a", "rs"); return [IT(RW(RL(a, b), c)), a, b, c] as const; }, (r, p) => {
        const ep = p.endpoint || "", orp = p.is_orphan || isUnk(p.session), lv = ss.find((x) => x.endpoint === ep);
        T(r[1], orp ? (lv?.hardware ? t("ep", { hw: accLbl(lv.hardware) }) : t("eu")) : p.session);
        T(r[2], p.status?.last_error ? t("e.cli_error") : ep); H(r[3], !ep); PE(r[3], orp ? "" : p.session, ep); L(r[3], "ry");
      });
    }];
  }

  const ov = (() => {
    const cs = ["bl", "br", "rt", "cg"].map((k, i) => { const v = DV(i === 0 ? "hv hv-xl" : "hv"), s = DV("hm el"); return [DV("hc", R(DV("kl"), k), v, s), v, s] as const; });
    const [bN, rN, rtN, gT] = S3(4), [rtD, gD] = S3(2, "sd"), bU = E("small", { t: "CU" }), bS = R(PL(WN, "", 1), "sl"), rU = E("small", { t: "CU/h" });
    cs[0][1].append(bN, bU, bS); cs[1][1].append(rN, rU); cs[2][1].append(rtD, rtN); cs[3][1].className = "hvs"; cs[3][1].append(gD, gT);
    const suC = CK0(WN, RW(RL(R(DV(TT0), "st0"), R(DV(MU), "sh0")), BS("c", "gt", "t.settings", { "data-v": "settings" }))), [psEl, psR] = mkPsCard();
    const spD = SP(MT), spTitle = SP("kl"), rBtns = RNG.map(([, k], i) => R(E("button", { "data-a": "crg", "data-v": i, [AP]: ST(i === chartIdx) }), k));
    const ys = S3(3), xs = S3(3), yCol = DV("cy", ...ys), area = S("path", { fill: "var(--as)", stroke: "none" }), poly = S("polyline", { stroke: "var(--ac)", "stroke-width": "2", "vector-effect": "non-scaling-stroke" }), tip = S("title");
    const svg = S("svg", { class: "sp", viewBox: "0 0 320 68", preserveAspectRatio: "none" }, S("path", { d: "M0 6H320M0 34H320M0 62H320", stroke: "var(--l2)", "vector-effect": "non-scaling-stroke" }), area, poly, tip);
    const spEmp = R(DH("ce"), "ce"), xRow = DV("cx", ...xs), spC = DH("cd", RW(RL(spTitle, spD), DV("seg", ...rBtns)), DV("cg", yCol, DV("ov", svg, spEmp), xRow));
    const wL = DV(LS), wC = CK0(WN, R(DV(TT0), "gw"), wL), oL = DV(LS), oC = CK0(WN, R(DV(TT0), "ot"), R(DV(MU), "od"), oL);
    const ppL = RL(), ppC = DH("cd", R(DV(TT0), "pp"), ppL);
    const maT = SP(MT), maL = DV(LS), maC = DH("cd", RW(R(DV(TT0), "ma"), maT), maL);
    const ovMore = E("details", { c: "more more-s" }, E("summary", null, R(SP(), "mr2"), " ▾"), DV("more-pop", B("b", "gt", "fw", { "data-v": "tunnels" })));
    const ovActs = DV("ov-acts", SP(), RL(B("b p", "ng0", "ng"), B("b", "gt", "dg", { "data-v": "deploy" }), ovMore));
    panes.overview.append(ovActs, DV("cd hero", DV("hg", ...cs.map((c) => c[0]))), suC, psEl, ppC, spC, maC, wC, oC);
    return (s: ColabSnap): void => {
      const { usage: u, sessions: ss = [], pending_stops: pss = [], syncing: sy, backend_mode: bm, balance_history: bh = [], plugins: plgs = [], account_summaries: aSums = [], multi_account_totals: maTot } = s, env = s.env || {};
      const dis = new Set(pendingDis ?? s.settings?.disabled_plugins ?? []), pins = (pendingPin ?? s.settings?.pinned_plugins ?? []).map((id) => plgs.find((p) => p.manifest.id === id && !dis.has(id))).filter((p): p is ColabPluginItem => Boolean(p));
      H(ppC, !pins.length);
      if (pins.length) sync(ppL, pins, (p) => p.manifest.id, () => [BS("c", "gp0")] as const, (r, p) => { D(r[0], "id", p.manifest.id); T(r[0], loc(p.manifest.name) || p.manifest.id); });
      H(maC, aSums.length < 2);
      if (aSums.length >= 2) {
        const tb = maTot?.total_projected_balance_cu != null ? `${fmtCu(maTot.total_projected_balance_cu)} CU` : t("uk");
        const tr0 = maTot?.total_rate_cu_per_hour != null ? `${fmtCu(maTot.total_rate_cu_per_hour)} CU/h` : t("uk");
        T(maT, `${tb} · ${tr0} · ${maTot?.total_sessions ?? 0} ${t("rt")}`);
        sync(maL, aSums, (a) => a.id, () => {
          const nm = SP(TT0), acP = PL(OK, ""), st = SP(MT), erP = PL(ER, "", 1), sl = DV(LS);
          return [IT(RW(RL(nm, acP, erP), st), sl), nm, acP, st, erP, sl] as const;
        }, (r, a) => {
          T(r[1], accName(a)); L(r[2], "act"); H(r[2], !a.active);
          H(r[4], !a.error); T(r[4], a.error ? t("e.cli_error") : "");
          const bal = a.projected_balance_cu != null ? `${fmtCu(a.projected_balance_cu)} CU` : t("uk");
          const rt0 = a.rate_cu_per_hour != null ? `${fmtCu(a.rate_cu_per_hour)} CU/h` : "";
          T(r[3], [bal, rt0, `${a.session_count ?? 0} ${t("rt")}`].filter(Boolean).join(" · "));
          const asess = a.sessions || []; H(r[5], !asess.length);
          sync(r[5], asess, (x) => x.endpoint || x.display_name || "", () => { const sn = SP(MU), stp = BS("d-out", ""); return [RW(sn, stp), sn, stp] as const; }, (sr, x) => {
            const ep = x.endpoint || "", orp = !!x.is_orphan, dn = x.display_name || "", k = `x:${a.id}:${ep || dn}`, ar = armed === k;
            const reg = locRegion(x.region, x.country);
            T(sr[1], [orp ? extLbl(x.hardware) : `${dn} (${accLbl(x.hardware)})`, reg].filter(Boolean).join(" · "));
            D(sr[2], "a", orp ? "xrp" : "xst"); D(sr[2], "id", a.id); PE(sr[2], dn, ep);
            sr[2].className = `${BS0} ${ar ? "d a" : "d-out"}`; L(sr[2], ar ? "cs" : "stopBill");
          });
        });
      }
      const orp = ss.filter((x) => x.is_orphan), wrn = ss.filter((x) => x.guard_decision?.decision === "warn"), ps = isPs(s), arm = ss.filter((x) => x.watchdog?.armed).length, nk = t(sy ? "ld" : "uk");
      T(bN, fmtCu(u?.projected_balance_cu)); H(bU, !u); H(bS, !u?.stale); T(cs[0][2], u ? accName(actA()) : nk);
      T(rN, fmtCu(u?.rate_cu_per_hour)); H(rU, !u); T(cs[1][2], u ? (u.eta_secs != null ? `${t("et")} ${dur(u.eta_secs)}` : t("bz")) : nk);
      K(rtD, ss.length ? (orp.length ? WN : OK) : T3); T(rtN, ss.length); T(cs[2][2], orp.length ? `${orp.length} ${t("ex")}` : t("wn", { n: arm }));
      K(gD, sy ? T3 : ps ? WN : wrn.length || pss.length ? ER : arm ? OK : T3);
      L(gT, sy ? "ld" : ps ? "gp" : wrn.length || pss.length ? "gw" : arm ? "ga" : "gi"); T(cs[3][2], ss.length ? t("vn", { a: arm, n: ss.length }) : t("za"));
      H(suC, !(bm !== "mock" && s.env && (!env.colab_found || (actA()?.auth_mode !== "oauth2" && !env.adc_file_present))));
      psR(pss, ss);
      const ch = projectChart(bh, RNG[chartIdx][0], nowS());
      H(spC, !ch.visible);
      if (ch.visible) {
        T(spTitle, `${t("bt")} (CU)`); rBtns.forEach((b, i) => A(b, AP, ST(i === chartIdx)));
        [svg, yCol, xRow].forEach((n) => H(n, ch.sparse)); H(spEmp, !ch.sparse);
        if (ch.sparse) T(spD, "");
        else {
          const { delta, maxV, minV, coords, tMin, tMax } = ch;
          T(spD, `${delta > 0.005 ? "+" : ""}${fmtCu(delta)} CU`);
          [MR(maxV), MR((maxV + minV) / 2), MR(minV)].forEach((v, i) => T(ys[i], v.toLocaleString("en-US")));
          const pts = coords.map((c) => `${c.x},${c.y}`).join(" "), first = coords[0], last = coords[coords.length - 1];
          A(poly, "points", pts); A(area, "d", `M${first.x},62 L${pts} L${last.x},62 Z`); T(tip, `${fmtTick(last.at, false)} · ${fmtCu(last.v)} CU`);
          const isL = tMax - tMin > 129600;
          [fmtTick(tMin, isL), fmtTick(MR((tMin + tMax) / 2), isL), t("cn")].forEach((v, i) => T(xs[i], v));
        }
      }
      H(wC, !wrn.length);
      if (wrn.length) sync(wL, wrn, (w) => w.endpoint || w.display_name || "", () => { const a = SP("tt"), b = SP(MU); return [IT(RW(a, b)), a, b] as const; }, (r, w) => { T(r[1], sName(w)); T(r[2], (w.guard_decision?.concerns || []).map(fmtWarn).join(" · ")); });
      H(oC, !orp.length);
      if (orp.length) sync(oL, orp, (o) => o.endpoint || "", () => { const a = SP(TT0), b = SP(MT), c = BS("d-out", "rp"); return [IT(RW(RL(a, b), c)), a, b, c] as const; }, (r, o) => {
        const { endpoint: ep = "", external_name: en, hardware: hw } = o, a = armed === `rp:${ep}`;
        T(r[1], en ? `${en} · ${accLbl(hw)}` : extLbl(hw)); T(r[2], `${en ? "CLI" : t("bo")} · ${upTxt(o)} · ${spTxt(o)}`);
        D(r[3], "ep", ep); r[3].className = `${BS0} ${a ? "d a" : "d-out"}`; L(r[3], a ? "cs" : "stopBill");
      });
    };
  })();

  const sv = (() => {
    const flds = mkFlds([GF[0], ["mv", "min_vram_mib", NM, { min: 0, step: 1e3, placeholder: "70000" }], ...GF.slice(1), ["wc0", "wait_min", NM, { min: 0, max: 240, step: 5 }], ["sn", "name", "txt", null, "an"], ["hm", "high_mem", "chk"]]);
    const mvIn = flds[1][1] as HTMLInputElement, waitIn = flds[6][1] as HTMLInputElement, hmIn = flds[8][1] as HTMLInputElement;
    const updHint = (): void => { const a = flds[0][1].value, nh = NO_HM.has(a); hmIn.disabled = nh; if (nh) hmIn.checked = false; const rt = rateTxt(a, hmIn.checked, posN(mvIn.value)); T(hint, `${rt ? `${rt} · ` : ""}${t(a === "A100" ? "p1" : "pd")}`); };
    const form = mkFrm(flds, updHint), hint = SP("mt"), [psEl, psR] = mkPsCard(), jL = DH(LS), emp = mkEmp("nos"), sL = DV(LS), eL = DV(LS), eC = DH("cd", R(DV(TT0), "ed"), eL);
    const rxSel = SL({ name: "session" }), rxLang = SL({ name: "language" }, OP("python", "Python"), OP("bash", "Bash"));
    const rxCode = E("textarea", { name: "code", placeholder: "print('hello from colab')" });
    const rxForm = E("form", "ls", DV("g2", DV("fi", LB("se"), rxSel), DV("fi", LB("rxl"), rxLang)), DV("fi", LB("rxc"), rxCode));
    const rxBtn = B("b p", "rx", "rxb"), crL = DV(LS), rxC = DH("cd", R(DV(TT0), "rx"), rxForm, RW(SP(), rxBtn), crL);
    const newBtn = B("b p", "tns", "ns"), newCard = DH("cd", R(DV(TT0), "ns"), form, RW(hint, B("b p", "pv", "sv")));
    panes.sessions.append(RW(SP(), newBtn), newCard, psEl, jL, emp, sL, rxC, eC);
    return {
      form, rxForm, rxCode,
      r(s: ColabSnap): void {
        const { settings, sessions: ss = [], provision_jobs: pjs = [], ended_sessions: ended = [], pending_stops: pss = [], code_runs: crs = [] } = s, def = settings?.defaults || {}, g = def.guard || {}, jobs = pjs.filter((j) => !j.done || j.error);
        if (!form._d) { [def.accelerator || "G4", def.min_vram_mib || "", ...gd(g)].forEach((v, i) => (flds[i][1].value = ST(v))); waitIn.value = ST(def.wait_for_capacity_secs != null ? MR(def.wait_for_capacity_secs / 60) : 30); hmIn.checked = !!(def.high_mem && !NO_HM.has(def.accelerator || "")); }
        H(newCard, !newSessOpen); updHint(); psR(pss, ss); H(jL, !jobs.length);
        sync(jL, jobs, (j) => j.job_id, () => { const a = PL(AC, ""), b = SP(TT0), c = DV(MU), d = BS("d-out", "cv"); return [CD(RW(RL(a, b), d), c), b, c, d, a] as const; }, (r, j) => {
          PT(r[4], stL(j.error ? "failed" : "starting"), j.error ? ER : AC); T(r[1], `${j.name} (${accLbl(j.accelerator)})`); T(r[2], j.last_status || (j.error ? t("e.cli_error") : "")); D(r[3], "id", j.job_id); L(r[3], "cc"); H(r[3], j.done);
        });
        HE(emp, sL, ss.length);
        sync(sL, ss, (x) => x.endpoint || x.display_name || "", () => {
          const nm = SP(TT0), drvP = PL(WN, "", 1), stp = BS("d-out", ""), oc = BS("", "ou"), more = E("details", { c: "more more-s" }), sum = E("summary", null), pop = DV("more-pop");
          const bs = ["we", "", "qf", "rk"].map((a) => B("b", a)); pop.append(...bs); more.append(sum, pop);
          const dscT = SP(MT), dscId = E("code", "mn"), dsc = DV(MU, dscT, " · ", dscId);
          const mkSt = () => { const lb = SP("sess-st-lb"), vl = SP("sess-st-v"); return [DV("sess-st", lb, vl), lb, vl] as const; };
          const [uEl, uLb, uV] = mkSt(), [rEl, rLb, rV] = mkSt(), [sEl, sLb, sV] = mkSt();
          return [CD(RW(RL(nm, drvP), DV("rl", oc, more, stp)), dsc, DV("sess-stats", uEl, rEl, sEl)), nm, stp, oc, more, dscT, dscId, uLb, uV, rLb, rV, sLb, sV, bs[0], bs[1], bs[2], bs[3], sum, drvP] as const;
        }, (r, x) => {
          const { display_name: dn = "", endpoint: ep = "", hardware: hw, watchdog: wd, is_orphan: orp, shape, gpu, vram_mib: vm, rate_cu_per_hour: rph, rate_measured: rm0, pending_stop: ps0, state: st0, external_name: en, region, country, drive_connected_at_epoch: drvAt } = x;
          const k = ep || dn, a = armed === `${orp ? "rp" : "st"}:${k}`, ps = ps0 || st0 === "pending_stop";
          A(r[0], "data-k", orp || ps || !wd?.armed ? WN : null); T(r[1], sName(x)); T(r[17], `${t("mr2")} ▾`);
          H(r[18], drvAt == null); if (drvAt != null) { L(r[18], "drv"); A(r[18], "title", t("drw")); }
          D(r[2], "a", orp ? "rp" : "st"); PE(r[2], dn, ep); r[2].className = `${BS0} ${a ? "d a" : "d-out"}`; L(r[2], a ? "cs" : "stopBill");
          PE(r[3], dn, ep); L(r[3], "oc"); H(r[3], orp); H(r[4], orp);
          const shp = /high/i.test(shape || "") ? t("hm") : /standard/i.test(shape || "") ? t("std") : shape;
          const wdTxt = ps ? t("ps") : orp ? t(en ? "ec" : "bo") : wd?.armed ? (liveRem(wd) != null ? (lang === ZH ? `${dur(liveRem(wd))}后自动停止` : `${dur(liveRem(wd))} auto-stop`) : t("ar")) : t("un");
          T(r[5], [gpu || accLbl(hw), vm ? `${MR(vm / 1024)} GB` : null, shp, locRegion(region, country), wdTxt].filter(Boolean).join(" · ")); T(r[6], ep); H(r[6], !ep);
          T(r[7], t("up")); T(r[8], (() => { const d = dur(liveUp(x)); return x.start_source === "first_seen" ? (lang === ZH ? `${d}以上` : `${d}+`) : d; })());
          T(r[9], t("br")); T(r[10], rph != null ? `${rm0 ? "" : "≈ "}${fmtCu(rph)} CU/h` : t("uk"));
          T(r[11], t("sp")); T(r[12], x.spend_cu != null ? `${x.spend_estimated ? "≈ " : ""}${fmtCu(x.spend_cu)} CU` : "—");
          if (!orp) {
            const wA = armed === `wd:${k}`, rkA = armed === `rk:${k}`;
            D(r[14], "a", wd?.armed ? "wc" : "wa"); r[14].className = `b${wd?.armed && wA ? " d a" : ""}`; r[16].className = `b${rkA ? " d a" : ""}`;
            ["e2", wd?.armed ? (wA ? "cfw" : "cw") : "aw", "fw", rkA ? "cfrk" : "rk"].forEach((lk, i) => { const btn = r[(13 + i) as 13 | 14 | 15 | 16]; PE(btn, dn, ep); L(btn, lk); });
          }
        });
        const named = ss.filter((x) => !x.is_orphan);
        H(rxC, !named.length && !crs.length);
        syncSel(rxSel, named); rxSel.disabled = rxBtn.disabled = !named.length;
        H(crL, !crs.length);
        if (crs.length) sync(crL, [...crs].reverse(), (c) => c.exec_id, () => {
          const hd = SP("mn tt"), stP = SP(PL0), meta = SP(MT), cn = BS("d", "cx0"), out = E("pre", { c: "lg wb", h: 1 });
          return [IT(RW(RL(hd, stP, meta), cn), out), hd, stP, meta, cn, out] as const;
        }, (r, c) => {
          T(r[1], `${c.language} · ${c.session}`);
          PT(r[2], `${stL(c.state)}${c.exit_code != null ? ` (${c.exit_code})` : ""}`, c.state === "succeeded" ? OK : c.state === "failed" ? ER : c.state === "running" ? AC : T3);
          T(r[3], c.output_file || ""); D(r[4], "id", c.exec_id); L(r[4], "cc"); H(r[4], c.state !== "running");
          const body = [c.output, c.error].filter(Boolean).join("\n"); H(r[5], !body); T(r[5], body);
        });
        H(eC, !ended.length);
        if (ended.length) sync(eL, ended.slice(0, 10), (e, i) => `${e.name}:${e.ended_at_epoch}:${i}`, () => { const a = SP(TT0), b = SP(MT), c = SP(MT); return [IT(RW(RL(a, b), c)), a, b, c] as const; }, (r, { name: n, hardware: h, stop_reason: sr, duration_secs: ds0, spend_cu: sc }) => {
          T(r[1], isUnk(n) ? extLbl(h) : `${n} (${accLbl(h)})`); T(r[2], stL(sr || "stopped")); T(r[3], `${dur(ds0)} · ${sc != null ? `${fmtCu(sc)} CU` : "—"}`);
        });
      },
    };
  })();

  const tv = (() => {
    const flds = mkFlds([["se", "session", "sel", null], ["lp", "local_port", NM, { min: 1024, max: 65535, v: 8000 }], ["rp", "remote_port", NM, { min: 1, max: 65535, v: 8000 }], ["hp", "health_path", "txt", { v: "/health", placeholder: "/health" }]]);
    const form = E("form", "fg", ...flds.map((f) => f[0])), sel = flds[0][1] as HTMLSelectElement, op = B("b p", "ot", "op"), emp = mkEmp("not"), list = DV(LS);
    panes.tunnels.append(DV({ c: "bnr", "data-k": WN }, RW(R(SP(), "tn"))), CD(R(DV(TT0), "fw"), form, RW(SP(), op)), emp, list);
    return {
      sel, form,
      r(s: ColabSnap): void {
        const nm = (s.sessions || []).filter((x) => !x.is_orphan), ts = s.tunnels || [];
        syncSel(sel, nm); sel.disabled = op.disabled = !nm.length; HE(emp, list, ts.length);
        sync(list, ts, (u) => u.id, () => {
          const u = SP("mn tt"), tg = SP(MT), st = SP(PL0), hl = PL("", "", 1), bs = [["c", "ol"], ["", "cp"], ["d", "ct"], ["", "dt"]].map(([c, a]) => BS(c, a)), er = DH(MU);
          return [CD(RW(RL(u, tg, st, hl), DV("rl ag", ...bs)), er), u, tg, st, hl, bs[0], bs[1], bs[2], bs[3], er] as const;
        }, (r, { id, local_url: url, spec, state: stO, healthy: hl }) => {
          const st = stO?.state || "unknown", act = !isOff(st);
          T(r[1], url); T(r[2], `→ ${spec.session}:${spec.remote_port}`); PT(r[3], stL(st), st === "up" ? OK : st === "failed" ? ER : st === "stopped" ? T3 : WN);
          H(r[4], hl == null); if (hl != null) PK(r[4], hl ? "ho" : "he", hl ? OK : WN);
          D(r[5], "url", url); D(r[6], "v", url); D(r[7], "id", id); D(r[8], "id", id);
          H(r[5], !act); H(r[7], !act); H(r[8], act); ["ou", "cu", "cl", "cl"].forEach((k, i) => L(r[(5 + i) as 5 | 6 | 7 | 8], k));
          H(r[9], !stO?.error); if (stO?.error) T(r[9], fmtErr(lang, stO.error.ui_kind, stO.error.localized));
        });
      },
    };
  })();

  const dv = (() => {
    const pN = SP(TT0), pI = PL(IN0, ""), pS = SL({ style: "width:auto" }), pD = DV(MU);
    pS.onchange = () => { selPlg = pS.value; if (snap) dv.r(snap); };
    const hfQ = IN({ c: "f1", v: selRepo, placeholder: selRepo }), hfM = DH(LS);
    const fitR = SP(MN0), fitP = RL(), fitB = DH("hr-row", RW(fitR, fitP)), hfW = DH(LS, DV("hr"), RW(hfQ, BS("c", "hs", "sr"), BS("", "hi", "in")), hfM, fitB), fD = E("form", "fg");
    const dRt = SP(MT), tokIn = IN({ type: PW, c: "f1" }, "ht"), tokP = R(PL(OK, "", 1), "hs"), emp = mkEmp("nor"), rL = DV(LS), srcIn = IN("f1", "pl");
    const cplBtn = BS("", "ol", "cpl", { h: 1 }), peL = DV(LS), peC = CK0(WN, R(DV(TT0), "ple"), peL), mpL = DV(LS);
    panes.deploy.append(
      CD(RW(RL(pN, pI), pS), pD, hfW, fD, RW(DV("rl f1", tokIn, BS("", "tk", "st"), tokP, dRt), B("b p", "dp", "dp"))),
      emp,
      rL,
      CD(RW(R(DV(TT0), "ip"), RL(BS("", "rpl", "rld"), cplBtn)), RW(srcIn, BS("c", "ip", "ib")), peC, mpL)
    );
    let depFlds: [HTMLLabelElement, string | ColabPluginInput, HTMLSelectElement | HTMLInputElement | null][] = [], tSel: HTMLSelectElement | null = null, aSel: HTMLSelectElement | null = null, sofCk: HTMLInputElement | null = null;
    const updDep = (): void => { const ex = !!tSel?.value; if (aSel) aSel.disabled = ex; if (sofCk) sofCk.disabled = ex; T(dRt, ex ? "" : rateTxt(aSel?.value || "G4")); };
    function buildForm(mf: ColabPluginItem["manifest"], prev?: Record<string, unknown>): void {
      fD.replaceChildren(); depFlds = []; tSel = SL({ name: "__session" }); const [tl, al, sl] = [LB(), LB(), LB()];
      const accOpts = mf.id === LL ? GPU_ACCS : ACCS;
      aSel = mkAcc(KA, accOpts);
      const prevAcc = typeof prev?.[KA] === "string" && accOpts.includes(prev[KA] as string) ? (prev[KA] as string) : null;
      aSel.value = prevAcc || mf.provision?.accelerator || "G4";
      sofCk = IN({ name: "__sof", type: CK, ck: typeof prev?.__sof === "boolean" ? prev.__sof : true });
      tSel.onchange = aSel.onchange = updDep;
      fD.append(DV("fi", tl, tSel), DV("fi", al, aSel), DV("rl ck", sofCk, sl)); depFlds.push([tl, "ts", null], [al, "ac", null], [sl, "so", null]);
      for (const inp of mf.inputs || []) {
        const { id, type: ty, options: opts, required: req } = inp;
        const hasPrev = prev != null && Object.prototype.hasOwnProperty.call(prev, id);
        let v: unknown = hasPrev ? prev![id] : (id === "repo" ? selRepo : (inp.default ?? ""));
        if (ty === "select" && opts?.length && !opts.includes(ST(v))) v = inp.default ?? opts[0];
        const ctl = ty === "select" ? SL({ name: id }, ...(opts || []).map((o) => OP(o, o))) : ty === "bool" ? IN({ name: id, type: CK, ck: !!v }) : IN({ name: id, type: ty === NM ? NM : ty === "secret" ? PW : "text", v: ST(v), required: !!req });
        if (ty === "select") ctl.value = ST(v); const lb = LB(); fD.append(ty === "bool" ? DV("rl ck", ctl, lb) : DV("fi", lb, ctl)); depFlds.push([lb, inp, ctl]);
      }
    }
    return {
      hfQ, fD, tokIn, srcIn,
      r(s: ColabSnap): void {
        const { plugins: plgs = [], plugin_runs: runs = [], sessions: ss = [], plugin_errors: pErrs = [], community_plugins_url: cUrl0 } = s;
        const dis = new Set(pendingDis ?? s.settings?.disabled_plugins ?? []), pins = new Set(pendingPin ?? s.settings?.pinned_plugins ?? []);
        const enabledPlgs = plgs.filter((p) => !dis.has(p.manifest.id)), selList = enabledPlgs.length ? enabledPlgs : plgs;
        const cur = selList.find((p) => p.manifest.id === selPlg) || selList[0], mf = cur?.manifest;
        if (mf) selPlg = mf.id; sync(pS, selList, (p) => p.manifest.id, () => [OP()] as const, (r, { manifest: m }) => { r[0].value = m.id; T(r[0], loc(m.name)); });
        if (mf) pS.value = mf.id; T(pN, mf ? loc(mf.name) : t("t.deploy")); T(pI, mf ? mf.id : ""); H(pI, !mf); T(pD, mf ? loc(mf.description) : "");
        H(hfW, mf?.id !== LL); H(hfM, !hfModels.length);
        if (hfModels.length) sync(hfM, hfModels.slice(0, 5), (m) => m.id, () => { const a = SP("mn el"), b = SP(MT), c = BS("", "pr"); return [IT(RW(a, RL(b, c))), a, b, c] as const; }, (r, { id, downloads: dl }) => { T(r[1], id); T(r[2], `↓${dl.toLocaleString()}`); D(r[3], "v", id); L(r[3], "in"); });
        H(fitB, !hfFit); if (hfFit) { T(fitR, hfFit.repo); sync(fitP, hfFit.fits || [], (f) => f.vram_gib, () => [SP(PL0)] as const, (r, { vram_gib: g, fits, quant: q, kv }) => PT(r[0], `${g} GB → ${fits ? `${q} (${kv})` : t("om")}`, fits ? OK : ER)); }
        const plgSig = mf ? JSON.stringify([mf.id, mf.provision?.accelerator || "", (mf.inputs || []).map((x) => [x.id, x.type, !!x.required, x.default ?? null, x.options || null])]) : null;
        let savedSession = "";
        if (mf && plgSig && builtPlg !== plgSig) {
          const samePlg = builtPlgId === mf.id;
          const prevVals = samePlg ? formObj(fD) : undefined;
          savedSession = samePlg && tSel ? tSel.value : "";
          builtPlg = plgSig; builtPlgId = mf.id; buildForm(mf, prevVals);
        }
        if (tSel) {
          syncSel(tSel, ss.filter((x) => !x.is_orphan), t("ns"));
          if (savedSession && ss.some((x) => !x.is_orphan && x.display_name === savedSession)) tSel.value = savedSession;
        }
        for (const [lb, sp, ctl] of depFlds) { T(lb, typeof sp === "string" ? t(sp) : (loc(sp.label) || sp.id)); if (ctl && typeof sp !== "string" && sp.help) A(ctl, "title", loc(sp.help)); }
        updDep(); H(tokP, !s.hf_token_set); HE(emp, rL, runs.length);
        sync(rL, runs, (r) => r.run_id, () => {
          const id = SP("tt mn"), se = SP(MT), st = SP(PL0), cn = BS("d", "cr"), sb = BS("d", "st"), bar = E("i"), mg = DV(MU), eps = DH(LS), lg = E("pre", { c: "lg wb", h: 1 });
          const drH = SP(TT0), drW = DV(MU), drOpen = BS("c", "ol"), drOk = BS("p", "cdv"), drBox = DH("bnr", RW(drH, RL(drOpen, drOk)), drW);
          K(drBox, WN);
          return [CD(RW(RL(id, se, st), RL(sb, cn)), DV("pg", bar), mg, drBox, eps, lg), id, se, st, cn, bar, mg, eps, lg, sb, drBox, drOpen, drOk, drH, drW] as const;
        }, (r, { run_id: rid, state: st = "", stage, progress: prg, session: ses, endpoint: ep, plugin_id: pid, message: msg, endpoints: eps, log_tail: lgs, created, drive_consent_url: drUrl }) => {
          const pct = MX(0, MN(100, MR((prg ?? (st === "ready" || st === "succeeded" ? 1 : 0.15)) * 100))), liveS = created && ep ? ss.find((z) => z.endpoint === ep) : null;
          const stgLbl = stage === "tunnel" ? t("tu") : stage ? loc(plgs.find((p) => p.manifest.id === pid)?.manifest.stages?.find((z) => z.id === stage)?.label) || stage : "";
          T(r[1], pid); T(r[2], ses); PT(r[3], `${stL(st)}${stgLbl ? ` · ${stgLbl}` : ""}`, st === "ready" || st === "succeeded" ? OK : st === "failed" ? ER : AC);
          D(r[4], "id", rid); L(r[4], st === "ready" ? "stp" : "cc"); H(r[4], !["running", "ready", "cancel_failed"].includes(st));
          const showSb = !!(liveS && (st === "failed" || st === "cancel_failed")); H(r[9], !showSb);
          if (showSb) { PE(r[9], liveS.display_name, liveS.endpoint); TG(r[9], "a", armed === `st:${liveS.endpoint}`); L(r[9], "cs"); }
          r[5].style.width = `${pct}%`; T(r[6], msg);
          H(r[10], !drUrl); if (drUrl) { L(r[13], "drh"); L(r[14], "drw"); D(r[11], "url", drUrl); L(r[11], "drl"); PE(r[12], ses, ep); L(r[12], "drc"); }
          const live = (eps || []).filter((e): e is Required<Pick<ColabPluginEndpoint, "local_url">> & ColabPluginEndpoint => Boolean(e.local_url)); H(r[7], !live.length);
          sync(r[7], live, (e) => `${e.local_url}${e.path || ""}`, () => { const a = SP("mn el"), b = BS("c", "ol"), c = BS("", "cp"), d = BS("", "cp"); return [IT(RW(a, DV("rl ag", b, c, d))), a, b, c, d] as const; }, (er, { local_url: lu, path: pt = "", kind }) => {
            const f = `${lu}${pt === "/" ? "" : pt}`, cUrl = kind === "openai" && pt === "/v1" ? `${lu}/v1/models` : f;
            T(er[1], f); D(er[2], "url", lu); L(er[2], "ou"); D(er[3], "v", f); L(er[3], "cu"); D(er[4], "v", `curl -sS '${cUrl.replace(/'/g, "'\\''")}'`); L(er[4], "cr");
          });
          const logs = (lgs || []).join("\n"); H(r[8], !logs); T(r[8], logs);
        });
        H(cplBtn, !cUrl0); if (cUrl0) D(cplBtn, "url", cUrl0);
        H(peC, !pErrs.length);
        if (pErrs.length) sync(peL, pErrs, (e) => e.dir, () => { const a = SP("mn tt"), b = SP(MU); return [IT(RW(a, b)), a, b] as const; }, (r, e) => { T(r[1], e.dir); T(r[2], e.message); });
        sync(mpL, plgs, (p) => p.manifest.id, () => {
          const nm = SP(TT0), idP = PL(IN0, ""), enB = BS("", "tgd"), pinB = BS("", "tgp"), rmB = BS("d", "rmp");
          return [IT(RW(RL(nm, idP), RL(enB, pinB, rmB))), nm, idP, enB, pinB, rmB] as const;
        }, (r, p) => {
          const pid = p.manifest.id, isDis = dis.has(pid), isPin = pins.has(pid);
          T(r[1], loc(p.manifest.name) || pid); T(r[2], pid);
          D(r[3], "id", pid); L(r[3], isDis ? "ds0" : "en0"); r[3].className = `${BS0} ${isDis ? "" : "c"}`;
          D(r[4], "id", pid); L(r[4], isPin ? "pin" : "upn"); r[4].className = `${BS0} ${isPin ? "c" : ""}`;
          D(r[5], "id", pid); L(r[5], "rmp"); H(r[5], !!p.bundled);
        });
      },
    };
  })();

  const setv = (() => {
    const bmP = SP(PL0), bD = B("b", "bm", "sd", { "data-v": "mock" }), bR = B("b", "bm", "rl", { "data-v": "real" });
    const aL = DV(LS), swT = DV(TT0), swB = DV(LS), swC = DH("hr-row", swT, swB, DV("rl ag", BS("p", "swc", "cfs"), BS("", "swx", "cc")));
    const aId = IN(null, "ai"), aLb = IN(null, "al"), aEm = IN({ c: "ae", placeholder: "user@example.com" });
    const flds = mkFlds([...GF, ["wc0", "wait_min", NM, { min: 0, max: 240, step: 5 }], ["mc", KMC, NM, { min: 1, max: 8 }], ["p2", KPA, NM, { min: 10, max: 600, step: 5 }], ["p3", KPI, NM, { min: 30, max: 3600, step: 30 }]]), form = mkFrm(flds);
    const sP = SP("mt mn el"), sCp = BS("", "cp", "cu"), lAdc = SP(), [d1, d2, d3] = S3(3, PL0), d1v = PL(WN, "", 1), d4 = SP("mt mn el"), dUn = DH("mu"), dHintTx = E("code", "mn el"), dHintCp = BS("", "cp", "cu"), dHint = DH("hr-row", RW(dHintTx, dHintCp));
    const thBtns = THS.map((v, i) => B("", "th", `th${i}`, { type: "button", role: "radio", "data-v": v }));
    const syncTh = (): void => syncRadioGroup(thBtns, (b) => b.dataset.v === themePref);
    let thRow: HTMLElement | null = null;
    if (!embedded) {
      const thGrp = DV({ c: "seg", role: "radiogroup", "aria-labelledby": "cb-th-lb" }, ...thBtns);
      syncTh();
      thGrp.addEventListener("keydown", (ev) => {
        const tgt = (ev.target as Element | null)?.closest?.('[role="radio"]') ?? ev.target;
        const next = nextRadioOption(thBtns, { key: ev.key, altKey: ev.altKey, ctrlKey: ev.ctrlKey, metaKey: ev.metaKey, target: tgt }, (b) => b.getAttribute(ACK) === "true");
        if (!next) return;
        ev.preventDefault(); syncRadioGroup(thBtns, (b) => b === next); next.focus(); next.click();
      });
      thRow = RW(R(E("span", { c: "kl", id: "cb-th-lb" }), "th"), thGrp);
    }
    panes.settings.append(
      DV("g2", CD(RW(R(SP(TT0), "bm"), bmP), DV("rl ag", bD, bR)), CD(R(DV(TT0), "dc"), DV("g2 mu", RL("Colab CLI:", d1, d1v), RL(lAdc, d2), RL(R(SP(), "sk"), d3), RL(R(SP(), "pt"), d4)), dUn, dHint)),
      CD(R(DV(TT0), "acc"), R(DV(MU), "sww"), aL, swC, DV("af", aId, aLb, aEm, BS("c", "ad", "aa"))),
      CD(R(DV(TT0), "df"), ...(thRow ? [thRow] : []), form, RW(RL(R(SP("mt"), "fl"), sP, sCp), B("b p", "sv", "ss")))
    );
    const jn = <X>(a: readonly X[] | undefined, f: (x: X) => string): string => (a || []).map(f).join(", ") || "0";
    return {
      form, aId, aLb, aEm, syncTh,
      r(s: ColabSnap): void {
        const { settings, accounts: accs = [], backend_mode: bm, settings_path: spath = "" } = s, def = settings?.defaults || {}, g = def.guard || {}, env = s.env || {}, mock = bm === "mock";
        if (!embedded) syncTh();
        PK(bmP, mock ? "dm" : "rl", mock ? WN : OK); bD.className = `b${mock ? " c" : ""}`; bR.className = `b${!mock ? " c" : ""}`;
        sync(aL, accs, (a) => a.id, () => { const l = SP(TT0), m = SP(PL0), em = SP(MT), ac = PL(OK, ""), sw = BS("", "sw"), rm = BS("d", "rm", null, { t: "×" }); return [IT(RW(RL(l, m, em, ac), RL(sw, rm))), l, m, em, ac, sw, rm] as const; }, (r, a) => {
          const { id, auth_mode: am, email } = a, act = id === actA()?.id, rmA = armed === `rm:${id}`;
          T(r[1], accName(a)); PT(r[2], am === "adc" ? t("gs") : "OAuth2", am === "adc" ? IN0 : AC);
          T(r[3], email || ""); H(r[3], !email); L(r[4], "act"); H(r[4], !act); D(r[5], "id", id); H(r[5], act); L(r[5], "sw");
          D(r[6], "id", id); H(r[6], id === "adc-default"); TG(r[6], "a", rmA); T(r[6], rmA ? t("rc") : "×");
        });
        H(swC, !swPrev);
        if (swPrev) {
          const { closing_tunnels: ct, open_tunnels: ot, watched_sessions: ws, unwatched_sessions: uw = [], orphan_sessions: or = [] } = swPrev.data || {}, rows: readonly [string, string, string][] = [
            [t("s1"), ST(ct?.length ?? ot ?? 0), T3], [t("s2"), jn(ws, (x) => `${x.name}${x.remaining_secs != null ? ` (${dur(x.remaining_secs)})` : ""}`), OK],
            [t("s3"), jn(uw, (x) => x.name), uw.length ? ER : T3], [t("s4"), jn(or, (x) => x.external_name || (x.hardware ? extLbl(x.hardware) : x.endpoint) || ""), or.length ? WN : T3],
          ];
          T(swT, `${t("si")} → ${swPrev.id}`);
          sync(swB, rows, (x) => x[0], () => { const a = SP(MU), b = SP(PL0); return [RW(a, b), a, b] as const; }, (r, x) => { T(r[1], x[0]); PT(r[2], x[1], x[2]); });
        }
        if (!form._d) [def.accelerator || "G4", ...gd(g), def.wait_for_capacity_secs != null ? MR(def.wait_for_capacity_secs / 60) : 30, def[KMC] ?? 2, def[KPA] ?? 30, def[KPI] ?? 300].forEach((v, i) => (flds[i][1].value = ST(v)));
        T(sP, spath); D(sCp, "v", spath); H(sCp, !spath); T(lAdc, `${t("gs")}:`);
        PT(d1, env.colab_found ? (env.colab_version || t("gi")) : t("mg"), env.colab_found ? OK : ER);
        H(d1v, env.colab_version_ok !== false); if (env.colab_version_ok === false) PK(d1v, "vold", WN);
        PK(d2, env.adc_file_present ? "pr" : "nf", env.adc_file_present ? OK : WN);
        PK(d3, env.ssh_key_ready ? "gi" : "ar0", env.ssh_key_ready ? OK : WN); T(d4, env.colab_path || "—");
        const uc = env.unadopted_cli_sessions || 0; H(dUn, !uc); if (uc) T(dUn, t("ucli", { n: uc }));
        const hintCmd = (!env.colab_found || env.colab_version_ok === false) ? env.install_hint : !env.adc_file_present ? env.login_hint : "";
        H(dHint, !hintCmd); if (hintCmd) { T(dHintTx, hintCmd); D(dHintCp, "v", hintCmd); }
      },
    };
  })();

  function renderHeader(): void {
    if (!embedded) DC.getElementById("bf")?.remove();
    apEl.hidden = false;
    const s = snap, mock = s?.backend_mode === "mock", ss = s?.sessions || [], ps = isPs(s), aa = actA();
    if (!embedded) A(DC.documentElement, "lang", lang);
    D(apEl, "ps", ps ? "1" : "0");
    for (const [n, k, a] of I18) if (a) A(n, a, t(k)); else L(n, k);
    if (hdEl) {
      K(d0El, s?.last_error ? ER : down || ps ? WN : ss.length ? OK : T3);
      const signedIn = !mock && !!(aa?.email || aa?.auth_mode === "oauth2" || s?.env?.adc_file_present);
      H(m0El, signedIn); H(s0El, !signedIn);
      if (!signedIn) T(m0El, mock ? t("dm") : t("gs")); else T(s0El, aa?.email || accName(aa) || "Google");
      TG(abEl, "on", auto && !down); T(alEl, auto ? `${t("au")} · ${dur(MR(delayMs / 1e3))}` : t("pa"));
      if (lastSync) A(abEl, "title", t("ud", { t: new Date(lastSync).toLocaleTimeString([], { hour: "2-digit", minute: "2-digit" }) }));
      A(lgEn, AP, ST("en" === lang)); A(lgZh, AP, ST(ZH === lang));
    }
    const actT = (s?.tunnels || []).filter((x) => !isOff(x.state?.state)).length;
    tabBtns.forEach((b) => { const k = b.dataset.tab || "", n = k === "sessions" ? ss.length : k === "tunnels" ? actT : 0; T(b, `${t(`t.${k}`)}${n ? ` (${n})` : ""}`); A(b, AS, ST(k === tab)); });
    syncBnr();
  }

  const VIEWS: Record<TabId, (s: ColabSnap) => void> = { overview: ov, sessions: sv.r, tunnels: tv.r, deploy: dv.r, settings: setv.r };
  const renderAll = (): void => { renderHeader(); for (const n of TABS) H(panes[n], tab !== n); if (snap) VIEWS[tab](snap); };
  const nowMs = (): number => typeof performance !== "undefined" ? performance.now() : Date.now();
  const applySnap = (d: ColabSnap | null | undefined, epk = epoch, fromCache = false): void => {
    if (destroyed || !d || d.unchanged || epk < epoch || epk < snapEp || (!snapFromCache && snap && epk === snapEp && d.rev != null && d.rev < snap.rev)) return;
    if (embedded && !fromCache && connOk && (down || failCount > 0)) { failCount = 0; down = false; bnr = null; }
    snap = d; snapEp = epk; snapFromCache = fromCache; snapAt = lastSync = Date.now();
    if (!fromCache && !embedded) host.onSaveCache?.(d);
    if (d.settings?.last_host_theme === "light" || d.settings?.last_host_theme === "dark") lastHostTheme = d.settings.last_host_theme;
    if (!embedded && !themeLocked && d.settings?.theme) { const nt = parseTh(d.settings.theme); if (nt !== themePref) { themePref = nt; host.onThemeChange?.(nt); } }
    if (!embedded && d.settings?.locale && !pickedLang) lang = d.settings.locale === "en" ? "en" : ZH;
    renderAll();
  };
  const onSnap = (d: Partial<ColabSnap> | null | undefined, epk: number): void => { if (d?.snapshot) applySnap(d.snapshot, epk); else if (d?.rev != null) applySnap(d as ColabSnap, epk); };

  function schedulePoll(): void {
    if (embedded || destroyed) return;
    if (pollT !== null) { CT(pollT); pollT = null; }
    const a = (snap?.sessions?.length || 0) > 0 || (snap?.provision_jobs || []).some((j) => !j.done) || (snap?.plugin_runs || []).some((r) => r.state === "running") || (snap?.code_runs || []).some((r) => r.state === "running") || !!snap?.syncing;
    delayMs = adaptPollDelay(a ? 4e3 : 12e3, ewmaRttMs, down, failCount);
    renderHeader();
    if (canSchedulePoll(connOk, down, auto, hid(), emb())) pollT = setTimeout(() => { void poll(false); }, delayMs);
  }
  async function rpc(tool: string, args: Record<string, unknown>) {
    if (destroyed) throw OA(new Error(""), { code: BNT }) as RpcError;
    if (!emb()) throw OA(new Error(""), { code: BNT }) as RpcError;
    if (!hst() && host.connectBridge) { if (await host.connectBridge()) epoch += 1; }
    if (destroyed) throw OA(new Error(""), { code: BNT }) as RpcError;
    const epk = epoch;
    if (!(connOk = hst())) throw OA(new Error(""), { code: BNT, epk }) as RpcError;
    let res: ColabMcpToolResult | undefined;
    try { res = await host.callTool(tool, args); } catch (e) { throw OA(e instanceof Error ? e : new Error(ST(e)), { epk }); }
    const d = parseR(res);
    if (res?.isError) throw OA(new Error(d?.error || res.content?.[0]?.text || ""), { code: d?.kind || CLE, loc: d?.localized, epk }) as RpcError;
    return { d, epk };
  }
  const errCode = (e: RpcError, fb: string): string => e.code || (/^Timeout:/i.test(e.message || "") ? "bridge_timeout" : fb);
  const pollFlight = createSingleFlightPoller(async (force) => {
    if (embedded || destroyed) return;
    if (pollT !== null) { CT(pollT); pollT = null; }
    const seq = ++pollSeq, dg = downGen, reqEp = epoch; busy = true; swEl.classList.add("on"); const t0 = nowMs();
    try {
      const { d: p, epk } = await rpc(CM("app_poll"), { since_rev: (force || snapFromCache || !!snap?.partial) ? null : (snap?.rev ?? null), force });
      if (destroyed || seq !== pollSeq || dg !== downGen || epk !== epoch) return;
      ewmaRttMs = updateEwmaRtt(ewmaRttMs, nowMs() - t0, +(p?.server_ms ?? 0) || 0).ewmaRttMs;
      const wasDown = down; failCount = 0; down = false; lastSync = Date.now();
      if (p && !p.unchanged && p.rev != null) applySnap(p as ColabSnap, epk);
      if (wasDown) { bnr = null; dimErr = null; syncBnr(); flash(t("reconnected")); }
    } catch (e) {
      const err = e as RpcError & { epk?: number };
      if (destroyed || seq !== pollSeq || dg !== downGen || (err.epk ?? reqEp) !== epoch) return;
      failCount += 1; if (failCount >= 3) { down = true; dimErr = null; } else if (force) showErr(errCode(err, CLE), err.message || ST(err), err.loc, 1);
    } finally {
      if (seq === pollSeq) { busy = false; swEl.classList.remove("on"); }
    }
  }, schedulePoll, rpcGate);
  function poll(force = false): Promise<void> {
    if (destroyed || (embedded && !host.onRefresh)) return Promise.resolve();
    if (embedded) { if (force) host.onRefresh?.(); return Promise.resolve(); }
    if (!emb() || (!force && hid())) return Promise.resolve();
    return pollFlight.trigger(force);
  }
  async function act(tool: string, args: Record<string, unknown>, msgOk?: string) {
    try {
      return await rpcGate.runAction(async () => {
        const { d, epk } = await rpc(tool, args);
        if (destroyed) return null;
        bnr = null; dimErr = null; syncBnr(); onSnap(d, epk); if (msgOk) flash(msgOk); return d;
      });
    } catch (e) { if (!destroyed) { const err = e as RpcError; showErr(errCode(err, "bridge_rpc"), err.message || ST(err), err.loc); } return null; }
  }
  const A1 = (tl: string, ac: string, ex: Record<string, unknown>, m?: string) => act(tl, OA({ action: ac }, ex), m), okP = (n: number | null, lo: number): n is number => n != null && NI(n) && n >= lo && n <= 65535;
  const formObj = (f: HTMLFormElement): Record<string, unknown> => { const o: Record<string, unknown> = {}; for (const e of Array.from(f.querySelectorAll("input,select,textarea"))) { const c = e as HTMLInputElement; if (c.name) o[c.name] = c.tagName.toLowerCase() === "input" && c.type === CK ? c.checked : c.value; } return o; };
  const gArgs = (f: Record<string, unknown>) => { const mr = posN(f.max_runtime_h), im = posN(f.idle_min); return { accelerator: (f.accelerator as string) || "G4", max_runtime_secs: mr ? MR(mr * 3600) : null, idle_timeout_secs: im ? MR(im * 60) : null, max_spend_cu: posN(f.max_spend_cu), min_balance_cu: optN(f.min_balance_cu) }; };
  const armRun = <X>(k: string, fn: () => X): X | void => { if (armed !== k) { armed = k; return renderAll(); } armed = null; return fn(); };
  const doInsp = async (repo: string): Promise<void> => { selRepo = repo; dv.hfQ.value = repo; const ri = Q<HTMLInputElement>('[name="repo"]', dv.fD); if (ri) ri.value = repo; const d = await A1(TP, "inspect_hf", { repo, accelerator: Q<HTMLSelectElement>(`[name="${KA}"]`, dv.fD)?.value || "G4" }); if (d?.fits && snap) { hfFit = { repo: d.repo || repo, fits: d.fits }; dv.r(snap); } };

  scopeEl.addEventListener("click", async (ev) => {
    const tgt = ev.target && typeof (ev.target as Element).closest === "function" ? (ev.target as Element) : null; if (!tgt) return;
    const tb = tgt.closest<HTMLElement>("[data-tab]"); if (tb) { tab = (tb.dataset.tab as TabId) || TABS[0]; armed = swPrev = null; return renderAll(); }
    const b = tgt.closest<HTMLElement>("[data-a]"); if (!b) return;
    const ds = b.dataset, { a = "", id = "", name = "", ep = "", v = "", url } = ds;
    const mp: Record<string, [string, string, Record<string, unknown>, string, string?, number?] | undefined> = {
      cv: [TS, "cancel_provision", { job_id: id }, "dn"], we: [TW, "extend", { session: name, hours: 2 }, "e2"], wa: [TW, "arm", { session: name, hours: 2 }, "dn"],
      ct: [TT, "close", { tunnel_id: +id }, "cx", undefined, 1], dt: [TT, "dismiss", { tunnel_id: +id }, "rm", undefined, 1], cr: [TP, "cancel_run", { run_id: id }, "dn"],
      rs: [TS, name ? "stop" : "reap_orphan", name ? { session: name } : { endpoint: ep }, "wk"],
      st: [TS, "stop", { session: name }, "wk", `st:${ep || name}`], rp: [TS, "reap_orphan", { endpoint: ep }, "wk", `rp:${ep}`],
      wc: [TW, "cancel", { session: name }, "dn", `wd:${ep || name}`], rk: [TS, "restart_kernel", { session: name }, "dn", `rk:${ep || name}`], rm: [TA, "remove", { account_id: id }, "rm", `rm:${id}`, 1],
    };
    const actDef = mp[a];
    if (actDef) { const run = () => A1(actDef[0], actDef[1], actDef[5] ? actDef[2] : P(actDef[2], ds), t(actDef[3])); if (actDef[4]) armRun(actDef[4], run); else void run(); return; }
    switch (a) {
      case "xb": { const p = curBnr(); if (p?.key) dimErr = p.key; bnr = null; bnrRaw = false; return syncBnr(); }
      case "bd": return (bnrRaw = !bnrRaw, syncBnr());
      case "rc": return (bnr = dimErr = null, void poll(true));
      case "au": return (auto = !auto, schedulePoll());
      case "rf": return void poll(true);
      case "lg": pickedLang = true; lang = v === "en" ? "en" : ZH; renderAll(); if (hst()) void A1(TK, "update", { patch: { locale: lang } }); return;
      case "th": themeLocked = true; themePref = parseTh(v); host.onThemeChange?.(themePref); setv.syncTh(); renderAll(); if (hst()) void A1(TK, "update", { patch: { theme: themePref } }); return;
      case "crg": chartIdx = +v; if (snap) ov(snap); return;
      case "gt": tab = (v as TabId) || TABS[0]; return renderAll();
      case "gp0": if (id) selPlg = id; tab = "deploy"; return renderAll();
      case "ng0": newSessOpen = true; tab = "sessions"; return renderAll();
      case "tns": newSessOpen = !newSessOpen; return renderAll();
      case "ol": return openLink(url);
      case "cp": if (host.copyText) void host.copyText(v || "", t("cp")); else { try { await navigator.clipboard.writeText(v || ""); flash(t("cp")); } catch { flash(v || ""); } } return;
      case "qf": tab = "tunnels"; renderAll(); if (name) tv.sel.value = name; return;
      case "xst": armRun(`x:${id}:${ep || name}`, () => A1(TS, "stop", OA({ session: name, account_id: id, cross_account: true }, ep ? { endpoint: ep } : {}, snap?.backend_mode ? { expected_backend_mode: snap.backend_mode } : {}), t("wk"))); return;
      case "xrp": armRun(`x:${id}:${ep}`, () => A1(TS, "reap_orphan", OA({ endpoint: ep, account_id: id, cross_account: true }, snap?.backend_mode ? { expected_backend_mode: snap.backend_mode } : {}), t("wk"))); return;
      case "pv": {
        const f = formObj(sv.form);
        if (!chkN(f, [...NK, "min_vram_mib", "wait_min"])) return showBnr(t("bn"), ER);
        const wm = optN(f.wait_min);
        if (await A1(TS, "provision", P({ name: ST(f.name ?? "").trim() || null, high_mem: !!f.high_mem, min_vram_mib: posN(f.min_vram_mib), wait_for_capacity_secs: wm != null ? MX(0, MN(14400, MR(wm * 60))) : null, ...gArgs(f) }), t("wk"))) sv.form._d = 0;
        return;
      }
      case "rx": {
        const f = formObj(sv.rxForm), code = ST(f.code ?? "");
        if (!f.session || !code.trim()) return;
        const target = (snap?.sessions || []).find((x) => !x.is_orphan && x.display_name === f.session);
        const payload: Record<string, unknown> = { session: f.session, language: f.language || "python", code };
        if (target?.endpoint) payload.endpoint = target.endpoint;
        if (await A1(TS, "exec", P(payload), t("wk")) && sv.rxCode.value === code) sv.rxCode.value = "";
        return;
      }
      case "cx0": void A1(TS, "cancel_exec", P({ exec_id: id }), t("dn")); return;
      case "cdv": void A1(TP, "confirm_drive", P({ session: name }, ds), t("dn")); return;
      case "rpl": void A1(TP, "reload", {}, t("dn")); return;
      case "rmp": void A1(TP, "remove", { plugin_id: id }, t("rm")); return;
      case "tgd": {
        const cur = new Set(pendingDis ?? snap?.settings?.disabled_plugins ?? []);
        if (cur.has(id)) cur.delete(id); else cur.add(id);
        const next = [...cur], seq = ++disSeq;
        pendingDis = next;
        if (snap) renderAll();
        void A1(TK, "update", { patch: { disabled_plugins: next } }, t(OK)).then(() => {
          if (disSeq === seq) { pendingDis = null; if (snap) renderAll(); }
        });
        return;
      }
      case "tgp": {
        const cur = new Set(pendingPin ?? snap?.settings?.pinned_plugins ?? []);
        if (cur.has(id)) cur.delete(id); else cur.add(id);
        const next = [...cur], seq = ++pinSeq;
        pendingPin = next;
        if (snap) renderAll();
        void A1(TK, "update", { patch: { pinned_plugins: next } }, t(OK)).then(() => {
          if (pinSeq === seq) { pendingPin = null; if (snap) renderAll(); }
        });
        return;
      }
      case "ou": { const d = await A1(TS, "url", P({ session: name }, ds)); if (d?.url) openLink(d.url); return; }
      case "ot": { const f = formObj(tv.form), lp = optN(f.local_port), rp = optN(f.remote_port); if (!okP(lp, 1024) || !okP(rp, 1) || rp === 8080) return showBnr(t("pe"), ER); void A1(TT, "open", P({ session: f.session, local_port: lp, remote_port: rp, health_path: ST(f.health_path ?? "").trim() || null }), t("dn")); return; }
      case "hs": { selRepo = dv.hfQ.value.trim(); const d = await A1(TP, "search_hf", { query: selRepo }); if (d?.models && snap) { hfModels = d.models; dv.r(snap); } return; }
      case "hi": case "pr": return void doInsp(v || dv.hfQ.value.trim() || selRepo);
      case "tk": if (await A1(TA, "set_hf_token", { token: dv.tokIn.value.trim() }, t("dn"))) dv.tokIn.value = ""; return;
      case "dp": { const { __accelerator: acc = "G4", __session: sess, __sof: sof, ...inputs } = formObj(dv.fD); void A1(TP, "deploy", P({ plugin_id: selPlg, session: sess || null, accelerator: acc, stop_on_failure: !sess && !!sof, inputs }), t("wk")); return; }
      case "ip": { const s = dv.srcIn.value.trim(); if (!s) return; const g = s.includes("://") || s.includes("@") || s.endsWith(".git"); if (await A1(TP, g ? "install_git" : "install_dir", g ? { url: s } : { path: s }, t("is"))) dv.srcIn.value = ""; return; }
      case "bm": epoch += 1; if (await A1(TK, "update", { patch: { backend_mode: v } }, t(OK))) { sv.form._d = setv.form._d = 0; void poll(true); } return;
      case "sw": { const d = await A1(TA, "preview_switch", { account_id: id }); if (d && snap) { swPrev = { id, data: d }; setv.r(snap); } return; }
      case "swx": swPrev = null; if (snap) setv.r(snap); return;
      case "swc": if (!swPrev) return; { const tid = swPrev.id; swPrev = null; void A1(TA, "switch", { account_id: tid, confirm: true }, t("dn")); return; }
      case "ad": { const aid = setv.aId.value.trim(); if (!aid) return; if (await A1(TA, "add", { account_id: aid, label: setv.aLb.value.trim() || aid, email: setv.aEm.value.trim() || null, auth_mode: "oauth2" }, t(OK))) setv.aId.value = setv.aLb.value = setv.aEm.value = ""; return; }
      case "sv": {
        const f = formObj(setv.form), mc = optN(f[KMC]), paS = optN(f[KPA]), piS = optN(f[KPI]), wm = optN(f.wait_min);
        if (!chkN(f, [...NK, "wait_min"])) return showBnr(t("bn"), ER); if (mc != null && (!NI(mc) || mc < 1 || mc > 8)) return showBnr(t("bc"), ER);
        const patch: Record<string, unknown> = { ...gArgs(f), [KMC]: mc || 2 };
        if (wm != null) patch.wait_for_capacity_secs = MX(0, MN(14400, MR(wm * 60)));
        if (paS != null) patch[KPA] = MX(10, MN(600, MR(paS)));
        if (piS != null) patch[KPI] = MX(30, MN(3600, MR(piS)));
        if (await A1(TK, "update", { patch }, t(OK))) setv.form._d = 0;
      }
    }
  });

  if (host.initialBoot) applySnap(host.initialBoot, epoch, !!host.fromCache); else renderHeader();
  if (!embedded) host.onThemeChange?.(themePref);
  const tickId = setInterval(() => { if (!destroyed && !hid() && (tab === "sessions" || tab === "overview") && snap?.sessions?.length) VIEWS[tab](snap); }, 1e3);

  const persistHostTheme = (ht: "light" | "dark"): void => {
    if (destroyed || !connOk || ht === lastHostTheme) return;
    const prev = lastHostTheme; lastHostTheme = ht;
    if (embedded) return;
    void A1(TK, "update", { patch: { last_host_theme: ht } }).then((r) => { if (!r && lastHostTheme === ht) lastHostTheme = prev; }).catch(() => { if (lastHostTheme === ht) lastHostTheme = prev; });
  };
  const onHide = (): void => { if (pollT !== null) { CT(pollT); pollT = null; } };
  const onReveal = (): void => {
    if (!embedded && (connOk || down) && auto && emb()) {
      ewmaRttMs = 0; delayMs = (snap?.sessions?.length || 0) > 0 ? 4e3 : 12e3;
      onHide(); void poll(true);
    }
  };
  const onVis = (): void => { if (hid()) onHide(); else onReveal(); };
  if (!embedded) DC.addEventListener("visibilitychange", onVis);

  return {
    setConnectionState({ ready: r, canCallTools: c, epochBump }): void {
      if (epochBump) epoch += 1;
      ready = r ? 1 : 0; canTools = c ? 1 : 0; connOk = !!(r && c);
    },
    applyToolResult(res): void {
      if (!res) return;
      if ("rev" in res || "snapshot" in res) onSnap(res as ColabSnap, epoch);
      else onSnap(parseR(res as ColabMcpToolResult), epoch);
    },
    setLang(lg): void { if (lg !== lang) { lang = lg; renderAll(); } },
    setTheme(pref): void { themePref = pref; if (!embedded) setv.syncTh(); },
    persistHostTheme,
    onHide,
    onReveal,
    bootPoll(): void {
      if (embedded) return;
      connOk = true;
      if (host.freshBoot) schedulePoll();
      else if (!snap || snap.syncing || !host.freshBoot) void poll(false);
    },
    setDown(): void { failCount = 3; down = true; downGen += 1; schedulePoll(); },
    destroy(): void {
      if (destroyed) return;
      destroyed = true;
      clearInterval(tickId); onHide(); CT(fbT);
      if (!embedded) DC.removeEventListener("visibilitychange", onVis);
      if (embedded) scopeEl.remove();
    },
  };
}
