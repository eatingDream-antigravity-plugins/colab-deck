import test from "node:test";
import assert from "node:assert/strict";
import fs from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";
import { STRINGS, tr, fmtDur, fmtCu, fmtErr, projectChart } from "../i18n.ts";
import { App, applyHostContext, LATEST_PROTOCOL_VERSION } from "../kit/bridge.ts";
import {
  adaptPollDelay,
  canSchedulePoll,
  createHostRpcGate,
  createSingleFlightPoller,
  readCachedSnap,
  selectBootHydration,
  SNAP_CACHE_KEY,
  updateEwmaRtt,
  writeCachedSnap,
  type StorageLike,
} from "../sync.ts";
import { nextRadioOption, syncRadioGroup, type RadioButtonLike } from "../a11y.ts";
import {
  assertPanelInvariants,
  assertI18nParity,
  assertEnNoCjk,
  DEFAULT_MAX_BYTES,
  WARN_BYTES,
} from "../kit/guard.ts";

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const panelDir = path.join(__dirname, "..");
const panelHtmlPath = path.join(panelDir, "dist", "panel.html");

test("i18n catalogs satisfy 1:1 parity, EN no-CJK, and human copy invariants", () => {
  assertI18nParity(STRINGS.en, STRINGS["zh-CN"]);
  assertEnNoCjk(STRINGS.en);

  assert.equal(tr("zh-CN", "stopBill"), "停止并结束计费");
  assert.equal(tr("en", "stopBill"), "Stop & end billing");
  assert.equal(tr("en", "reconnected"), "✓ Reconnected");
  assert.equal(tr("zh-CN", "reconnected"), "✓ 已重新连接");
  assert.equal(tr("en", "bo"), "Browser");
  assert.equal(tr("zh-CN", "bo"), "浏览器");
  assert.equal(tr("en", "ec"), "External CLI");
  assert.equal(tr("zh-CN", "ec"), "外部 CLI");
  assert.equal(tr("en", "ex"), "external");
  assert.equal(tr("zh-CN", "ex"), "外部");

  for (const reason of [
    "user_stop",
    "guard_spend",
    "guard_runtime",
    "guard_balance",
    "watchdog_idle",
    "watchdog_deadline",
    "provision",
    "vanished",
  ]) {
    assert.ok(STRINGS.en[`s.${reason}`], `missing en stop reason s.${reason}`);
    assert.ok(STRINGS["zh-CN"][`s.${reason}`], `missing zh-CN stop reason s.${reason}`);
  }
  for (const l of ["en", "zh-CN"] as const) {
    for (const [k, v] of Object.entries(STRINGS[l])) {
      assert.ok(!v.includes("[?]"), `i18n key ${l}.${k} must not expose raw [?]`);
    }
  }
});

test("fmtDur handles 64-bit durations, days, and localized EN/ZH output", () => {
  assert.equal(fmtDur(null, "en"), "—");
  assert.equal(fmtDur(-5, "en"), "—");
  assert.equal(fmtDur(42, "en"), "42s");
  assert.equal(fmtDur(42, "zh-CN"), "42 秒");
  assert.equal(fmtDur(5400, "en"), "1h 30m");
  assert.equal(fmtDur(5400, "zh-CN"), "1 小时 30 分");
  assert.equal(fmtDur(3 * 86400 + 4 * 3600, "en"), "3d 4h");
  assert.equal(fmtDur(3 * 86400 + 4 * 3600, "zh-CN"), "3 天 4 小时");
  assert.equal(fmtDur(3_000_000_000, "en"), "34722d 5h");
  assert.equal(fmtCu(8.9), "8.90");
  assert.equal(fmtCu(null), "—");
});

test("fmtErr prefers Rust localized payload and falls back to bridge/CLI copy", () => {
  const loc = { en: "Install the Colab CLI.", "zh-CN": "未找到 Colab CLI。" };
  assert.equal(fmtErr("zh-CN", "cli_missing", loc), "未找到 Colab CLI。");
  assert.equal(fmtErr("en", "cli_missing", loc), "Install the Colab CLI.");
  assert.equal(fmtErr("zh-CN", "bridge_timeout", null), STRINGS["zh-CN"]["e.bridge_timeout"]);
  assert.equal(fmtErr("en", "unknown_kind", null), STRINGS.en["e.cli_error"]);
});

test("projectChart uses real timestamps for X coordinates and supports range filtering", () => {
  const empty = projectChart([], 86400, 10000);
  assert.equal(empty.visible, false);

  const now = 7 * 86400;
  const pts = [
    { at_secs: now - 6 * 86400, balance_cu: 100 },
    { at_secs: now - 3600, balance_cu: 80 },
    { at_secs: now - 3000, balance_cu: 78 },
    { at_secs: now, balance_cu: 70 },
  ];

  // Unevenly spaced timestamps within 1h: middle point is 1/6 across, NOT 1/2 (array index)
  const h1 = projectChart(pts, 3600, now);
  assert.equal(h1.visible, true);
  assert.ok(h1.visible && !h1.sparse);
  assert.equal(h1.filtered.length, 3);
  assert.equal(h1.coords[0].x, 0);
  assert.equal(h1.coords[2].x, 320);
  assert.ok(h1.coords[1].x > 45 && h1.coords[1].x < 65, `expected ~53.3 for 600/3600, got ${h1.coords[1].x}`);
  assert.equal(h1.delta, -10);

  // 7d window includes all 4 points
  const d7 = projectChart(pts, 604800, now);
  assert.ok(d7.visible && !d7.sparse);
  assert.equal(d7.filtered.length, 4);
  assert.equal(d7.minV, 70);
  assert.equal(d7.maxV, 100);

  // Sparse range (< 2 points in window) keeps chart card visible with sparse flag
  const sparse = projectChart([{ at_secs: now - 7200, balance_cu: 50 }, { at_secs: now - 10, balance_cu: 49 }], 3600, now);
  assert.equal(sparse.visible, true);
  assert.ok(sparse.visible && sparse.sparse);
});

test("packed panel.html passes Panel Kit Lucid Indigo invariants and security/UX regressions", () => {
  assert.ok(fs.existsSync(panelHtmlPath), "dist/panel.html must exist");
  const html = fs.readFileSync(panelHtmlPath, "utf8");
  const report = assertPanelInvariants(html, {
    maxBytes: DEFAULT_MAX_BYTES,
    hardMaxBytes: DEFAULT_MAX_BYTES,
    warnBytes: WARN_BYTES,
    bootPlaceholder: "/*__COLAB_MCP_BOOT__*/",
  });
  assert.ok(report.bytes <= DEFAULT_MAX_BYTES, `panel size ${report.bytes} B exceeds ${DEFAULT_MAX_BYTES} B`);
  assert.ok(html.includes("Colab Deck"), "panel must carry Colab Deck brand name");

  // Bridge security invariants (SSOT panel/kit/bridge.ts)
  assert.equal(LATEST_PROTOCOL_VERSION, "2026-01-26");
  assert.equal(typeof App, "function");
  assert.equal(typeof applyHostContext, "function");
  assert.ok(!fs.existsSync(path.join(panelDir, "bridge.js")), "duplicate panel/bridge.js must be deleted");
  assert.ok(!fs.existsSync(path.join(panelDir, "bridge.ts")), "duplicate panel/bridge.ts must not exist");
  const bridgeSrc = fs.readFileSync(path.join(panelDir, "kit", "bridge.ts"), "utf8");
  assert.ok(bridgeSrc.includes("ev.source !== target"), "bridge must check ev.source === window.parent");
  assert.ok(bridgeSrc.includes('LATEST_PROTOCOL_VERSION = "2026-01-26"'), "bridge must validate protocolVersion 2026-01-26");
  assert.ok(bridgeSrc.includes("serverTools"), "bridge must gate calls on hostCaps.serverTools");
  assert.ok(bridgeSrc.includes("return null;"), "bridge must fail closed on unknown colors");

  // App state-machine & bug-fix invariants
  const appSrc = fs.readFileSync(path.join(panelDir, "app.ts"), "utf8");
  const viewSrc = fs.readFileSync(path.join(panelDir, "colab-view.ts"), "utf8");
  assert.ok(appSrc.includes('./kit/bridge.ts"') && appSrc.includes("mountColabView("), "app.ts must import SSOT ./kit/bridge.ts and mountColabView");
  assert.ok(!appSrc.includes('from "./bridge.js"') && !appSrc.includes('from "./bridge.ts"'), "app.ts must not import duplicate ./bridge");
  assert.ok(!/\b(?:innerHTML|outerHTML)\b/.test(viewSrc) && !/\b(?:innerHTML|outerHTML)\b/.test(appSrc), "view/app must not use innerHTML/outerHTML");
  assert.ok(viewSrc.includes('D(apEl, "ps"'), "colab-view must wire real data-ps paused state");
  assert.ok(viewSrc.includes("failCount >= 3"), "colab-view must trigger disconnected banner after 3 failures");
  assert.ok(!/name\s*:\s*["']colab_path["']/.test(viewSrc), "panel must not expose writable colab_path input");
  assert.ok(viewSrc.includes("d.rev < snap.rev"), "panel must reject out-of-order stale snapshots");
  assert.ok(viewSrc.includes("epk < snapEp"), "panel must track request epoch across mode switches");
  assert.ok(viewSrc.includes("!snap || snap.syncing"), "cold-start connect must poll immediately while syncing");
  assert.ok(viewSrc.includes("dimErr !== key"), "banner dismiss must only suppress matching error key");
  assert.ok(viewSrc.includes("expected_backend_mode"), "panel must send expected_backend_mode on billing actions");
  assert.ok(viewSrc.includes("created && ep"), "failed-deploy stop CTA must pin created + endpoint");
  assert.ok(viewSrc.includes("s.env || {}"), "panel must handle env: null on cold start without throwing");
  assert.ok(viewSrc.includes("endpoint: ds.ep"), "panel must pin endpoint on session actions");
  assert.ok(viewSrc.includes("cancel_failed"), "panel must keep cancel available on ready/cancel_failed runs");
  assert.ok(viewSrc.includes("preview_switch"), "panel must preview account switch impact before switching");
  assert.ok(viewSrc.includes("stop_on_failure"), "panel must expose deploy stop_on_failure");
  assert.ok(viewSrc.includes("external_name"), "panel must render external_name/uptime");
  assert.ok(viewSrc.includes("poll_active_secs") && viewSrc.includes("poll_idle_secs"), "settings must expose poll intervals");
  assert.ok(viewSrc.includes("settings_path") && viewSrc.includes("settings_error"), "settings hot-reload path/error wired");
  assert.ok(viewSrc.includes("/v1/models"), "OpenAI endpoint curl must target /v1/models");
  assert.ok(viewSrc.includes("`curl -sS '${cUrl.replace(/'/g, \"'\\\\''\")}'`"), "Copy curl must POSIX-single-quote URL");
  assert.ok(viewSrc.includes("GPU_ACCS"), "llama-cpp deploy must restrict accelerator options to GPUs");
  assert.ok(viewSrc.includes('${orp.length} ${t("ex")}'), "overview KPI must use i18n external count");
  assert.ok(viewSrc.includes('en ? "CLI" : t("bo")'), "overview external row must use CLI/Browser badge");
  assert.ok(viewSrc.includes('en ? "ec" : "bo"'), "sessions card must use External CLI/Browser badge");
  assert.ok(!html.includes('class="cd"></span>'), "auto chip dot must not collide with .cd card class");
  assert.ok(html.includes("max-width:520px"), "narrow breakpoint must be 520px");
  assert.ok(html.includes("max-width:539px"), "2x2 KPI breakpoint must be 539px");
  assert.ok(html.includes("1360px"), "wide desktop breakpoint must expand up to 1360px");
  assert.ok(viewSrc.includes("pollSeq"), "colab-view must drop stale replies with monotonic pollSeq");
  assert.ok(viewSrc.includes("snapFromCache"), "colab-view must clear snapFromCache on live poll");
  assert.ok(viewSrc.includes("snap?.partial"), "colab-view must force full poll when SSR boot was trimmed");
  assert.ok(
    viewSrc.includes("ewmaRttMs = 0;") &&
      !viewSrc.includes("failCount = 0; down = false; ewmaRttMs = 0;") &&
      viewSrc.includes("onHide(); void poll(true);"),
    "visibilitychange visible must preserve down/failCount until poll(true) succeeds and trigger immediate fresh poll"
  );
  assert.ok(viewSrc.includes('NO_HM = new Set(["L4", "G4", "H100", "V5E1", "V6E1"])'), "G4 and H100 must be excluded from high_mem");
  assert.ok(viewSrc.includes("wait_for_capacity_secs"), "panel must wire wait_for_capacity_secs");
  assert.ok(viewSrc.includes("cross_account: true"), "multi-account overview must wire cross_account stop");
  assert.ok(viewSrc.includes("confirm_drive"), "panel must wire explicit Drive consent confirmation");
  assert.ok(viewSrc.includes("disabled_plugins") && viewSrc.includes("pinned_plugins"), "panel must wire plugin disable & pin toggles");
  assert.ok(viewSrc.includes("code_runs") && viewSrc.includes('"exec"') && viewSrc.includes('"cancel_exec"'), "panel must wire detached code execution");
});

test("localStorage SWR hydration compacts history, strips hf_token, and overrides stale SSR boot", () => {
  const store = new Map<string, string>();
  const storage: StorageLike = {
    getItem: (k) => store.get(k) ?? null,
    setItem: (k, v) => { store.set(k, v); },
  };
  const history = Array.from({ length: 100 }, (_, i) => ({ at_secs: 1000 + i, balance_cu: 100 - i }));
  const syntheticTok = ["hf_", "test", "_fixture"].join("");
  const saved = writeCachedSnap(storage, { rev: 42, hf_token: syntheticTok, balance_history: history }, 2000);
  assert.equal(saved, true);
  const raw = store.get(SNAP_CACHE_KEY)!;
  assert.ok(!raw.includes(syntheticTok), "localStorage must never persist hf_token");

  const cached = readCachedSnap<{ rev: number; bootTs?: number; balance_history?: unknown[] }>(storage);
  assert.ok(cached);
  assert.equal(cached.v, 1);
  assert.equal(cached.savedAt, 2000);
  assert.equal(cached.data.rev, 42);
  assert.equal(cached.data.balance_history?.length, 64);

  // Reopen with newer localStorage than SSR bootTs -> hydrates from localStorage
  const fromCachePick = selectBootHydration({ rev: 2, bootTs: 1500 }, cached, 2100);
  assert.equal(fromCachePick.fromCache, true);
  assert.equal(fromCachePick.freshBoot, false);
  assert.equal(fromCachePick.snap?.rev, 42);

  // Reopen with no SSR boot -> hydrates from localStorage
  const noBootPick = selectBootHydration(null, cached, 2100);
  assert.equal(noBootPick.fromCache, true);
  assert.equal(noBootPick.snap?.rev, 42);

  // Failing storage never throws
  const broken: StorageLike = {
    getItem: () => { throw new Error("SecurityError"); },
    setItem: () => { throw new Error("QuotaExceededError"); },
  };
  assert.equal(writeCachedSnap(broken, { rev: 1 }), false);
  assert.equal(readCachedSnap(broken), null);
});

test("fresh-boot poll coalescing, RTT EWMA backoff, and document.hidden pause", () => {
  const cached: { v: number; savedAt: number; data: { rev: number; bootTs?: number } } = { v: 1, savedAt: 1000, data: { rev: 10 } };
  const fresh = selectBootHydration({ rev: 12, bootTs: 2000 }, cached, 3200);
  assert.equal(fresh.fromCache, false);
  assert.equal(fresh.freshBoot, true);

  const stale = selectBootHydration({ rev: 12, bootTs: 2000 }, cached, 5000);
  assert.equal(stale.fromCache, false);
  assert.equal(stale.freshBoot, false);

  const first = updateEwmaRtt(0, 3200, 200);
  assert.equal(first.netRttMs, 3000);
  assert.equal(first.ewmaRttMs, 3000);
  const next = updateEwmaRtt(first.ewmaRttMs, 1020, 20);
  assert.equal(next.netRttMs, 1000);
  assert.equal(next.ewmaRttMs, 2400);

  assert.equal(adaptPollDelay(4000, 100, false, 0), 4000);
  assert.equal(adaptPollDelay(4000, 3000, false, 0), 9000);
  assert.equal(adaptPollDelay(4000, 8000, false, 0), 15_000);
  assert.equal(adaptPollDelay(12_000, 4500, false, 0), 13_500);
  assert.equal(adaptPollDelay(4000, 100, true, 4), 10_000);

  assert.equal(canSchedulePoll(true, false, true, true, true), false);
  assert.equal(canSchedulePoll(true, false, true, false, true), true);
});

test("2-column .g2 grid stretches paired cards to identical row height without align-items:start", () => {
  const stylesCss = fs.readFileSync(path.join(panelDir, "styles.css"), "utf8");
  const gridRule = stylesCss.match(/@media \(min-width:580px\)\{\.g2\{[^}]*\}/)?.[0] || "";
  assert.ok(gridRule.includes("grid-template-columns:repeat(2,minmax(0,1fr))"));
  assert.equal(gridRule.includes("align-items:start"), false, ".g2 must not set align-items:start");
  assert.ok(stylesCss.includes(".g2>.cd{height:100%;display:flex;flex-direction:column;justify-content:space-between}"));
});

test("theme radiogroup implements WAI-ARIA arrow navigation, roving tabindex, and mobile touch targets", () => {
  const mkBtn = (value: string): RadioButtonLike & { value: string; attrs: Map<string, string>; focused: number; clicked: number } => {
    const attrs = new Map<string, string>();
    const btn = {
      value,
      attrs,
      focused: 0,
      clicked: 0,
      getAttribute: (name: string) => attrs.get(name) ?? null,
      setAttribute: (name: string, val: string) => { attrs.set(name, val); },
      focus: () => { btn.focused += 1; },
      click: () => { btn.clicked += 1; },
    };
    return btn;
  };
  const radios = [mkBtn("system"), mkBtn("light"), mkBtn("dark")];
  let selected = "system";
  const sync = (): void => syncRadioGroup(radios, (r) => r.value === selected);
  sync();
  assert.deepEqual(radios.map((r) => r.getAttribute("aria-checked")), ["true", "false", "false"]);
  assert.deepEqual(radios.map((r) => r.getAttribute("tabindex")), ["0", "-1", "-1"]);

  const press = (key: string, target: unknown, mods: { altKey?: boolean; ctrlKey?: boolean; metaKey?: boolean } = {}): string => {
    const next = nextRadioOption(radios, { key, target, ...mods });
    if (next) {
      selected = next.value;
      sync();
      next.focus();
      next.click();
    }
    return selected;
  };

  assert.equal(press("ArrowRight", radios[0]), "light");
  assert.deepEqual(radios.map((r) => r.getAttribute("tabindex")), ["-1", "0", "-1"]);
  assert.equal(radios[1].focused, 1);
  assert.equal(radios[1].clicked, 1);

  assert.equal(press("ArrowDown", radios[1]), "dark");
  assert.equal(press("ArrowRight", radios[2]), "system");
  assert.equal(press("ArrowLeft", radios[0]), "dark");
  assert.equal(press("ArrowUp", radios[2]), "light");
  assert.equal(press("Home", radios[1]), "system");
  assert.equal(press("End", radios[0]), "dark");

  // Modifier keys and unrelated keys must not hijack navigation
  assert.equal(press("ArrowLeft", radios[2], { altKey: true }), "dark");
  assert.equal(press("Tab", radios[2]), "dark");

  const viewSrc = fs.readFileSync(path.join(panelDir, "colab-view.ts"), "utf8");
  assert.ok(viewSrc.includes('role: "radiogroup"'), "theme wrapper must expose role=radiogroup");
  assert.ok(viewSrc.includes('role: "radio"'), "theme buttons must expose role=radio");
  assert.ok(viewSrc.includes("nextRadioOption") && viewSrc.includes("syncRadioGroup"), "theme radiogroup must wire roving tabindex & arrow navigation");

  const stylesCss = fs.readFileSync(path.join(panelDir, "styles.css"), "utf8");
  assert.ok(stylesCss.includes("[aria-checked=true]"), "styles.css must style [aria-checked=true] active radio");
  const mobileBlock = stylesCss.split("@media (max-width:520px)")[1] || "";
  const touchRule = mobileBlock.match(/[^{}]*\{[^}]*min-height:34px[^}]*\}/)?.[0] || "";
  assert.ok(touchRule.includes(".ch") && touchRule.includes(".tb"), "mobile touch-target min-height:34px must include .ch and .tb");
});

test("single-flight host RPC gate enforces maxInFlight === 1 across concurrent act() and poller.trigger()", async (t) => {
  let inFlight = 0;
  let maxInFlight = 0;
  let settledCount = 0;
  const calls: string[] = [];
  const gates: Array<() => void> = [];
  const rpcGate = createHostRpcGate();

  const poller = createSingleFlightPoller(
    async (force) => {
      calls.push(`poll:${force}`);
      inFlight += 1;
      maxInFlight = Math.max(maxInFlight, inFlight);
      assert.equal(rpcGate.inFlightCount(), 1);
      await new Promise<void>((resolve) => {
        gates.push(resolve);
      });
      inFlight -= 1;
    },
    () => {
      settledCount += 1;
    },
    rpcGate
  );
  const act = (label: string): Promise<string> =>
    rpcGate.runAction(async () => {
      calls.push(`act:${label}`);
      inFlight += 1;
      maxInFlight = Math.max(maxInFlight, inFlight);
      assert.equal(rpcGate.inFlightCount(), 1);
      await new Promise<void>((resolve) => {
        gates.push(resolve);
      });
      inFlight -= 1;
      return label;
    });

  // 1. Start background poll(false); concurrent non-force is dropped, concurrent act() + forced polls never overlap!
  const p1 = poller.trigger(false);
  assert.equal(poller.isBusy(), true);
  assert.equal(poller.hasQueuedForce(), false);

  void poller.trigger(false);
  assert.equal(calls.length, 1);
  assert.equal(poller.hasQueuedForce(), false);

  const a1 = act("stop");
  void poller.trigger(true);
  void poller.trigger(true);
  assert.equal(calls.length, 1, "concurrent act() and forced poll must wait while poll(false) is in flight");
  assert.equal(poller.hasQueuedForce(), true);
  assert.equal(maxInFlight, 1);

  // Release first poll -> priority action lane runs act("stop") BEFORE queued forced poll!
  gates.shift()!();
  await new Promise<void>((resolve) => setTimeout(resolve, 0));
  assert.equal(settledCount, 0);
  assert.deepEqual(calls, ["poll:false", "act:stop"]);
  assert.equal(maxInFlight, 1);
  assert.equal(inFlight, 1);

  // Release act("stop") -> queued forced poll runs once!
  gates.shift()!();
  await a1;
  await p1;
  await new Promise<void>((resolve) => setTimeout(resolve, 0));
  assert.deepEqual(calls, ["poll:false", "act:stop", "poll:true"]);
  assert.equal(maxInFlight, 1);
  assert.equal(poller.isBusy(), true);
  assert.equal(poller.hasQueuedForce(), false);

  // Release queued forced poll -> onSettled fires once.
  gates.shift()!();
  await new Promise<void>((resolve) => setTimeout(resolve, 0));
  assert.equal(poller.isBusy(), false);
  assert.equal(settledCount, 1);
  assert.equal(maxInFlight, 1);

  // 2. Reverse order: act() starts first, then poller.trigger(false) + poller.trigger(true) + second act() fire concurrently!
  const a2 = act("provision");
  assert.equal(inFlight, 1);
  const p2 = poller.trigger(false);
  void poller.trigger(true);
  assert.equal(poller.hasQueuedForce(), true, "forced trigger while waiting on gate upgrades pending poll in place");
  const a3 = act("extend");
  assert.equal(maxInFlight, 1);
  assert.deepEqual(calls.slice(3), ["act:provision"]);

  gates.shift()!();
  await a2;
  await new Promise<void>((resolve) => setTimeout(resolve, 0));
  assert.equal(maxInFlight, 1);
  assert.deepEqual(calls.slice(3), ["act:provision", "act:extend"]);

  gates.shift()!();
  await a3;
  await new Promise<void>((resolve) => setTimeout(resolve, 0));
  assert.equal(maxInFlight, 1);
  assert.deepEqual(calls.slice(3), ["act:provision", "act:extend", "poll:true"]);

  gates.shift()!();
  await p2;
  await new Promise<void>((resolve) => setTimeout(resolve, 0));
  assert.equal(inFlight, 0);
  assert.equal(rpcGate.isBusy(), false);
  assert.equal(settledCount, 2);
  assert.equal(maxInFlight, 1);

  // 3. End-to-end standalone mountColabView check: act() mutation + bootPoll()/refresh never overlap over callTool!
  const { mountColabView } = await import("../colab-view.ts");
  type El = { tagName: string; className: string; textContent: string; value: string; checked: boolean; hidden: boolean; name: string; type: string; style: Record<string, string>; dataset: Record<string, string>; attrs: Map<string, string>; children: El[]; listeners: Map<string, Array<(e?: any) => void>>; parent: El | null; append(...ns: any[]): void; replaceChildren(...ns: any[]): void; insertBefore(n: any, r: any): any; remove(): void; focus(): void; click(): void; setAttribute(k: string, v: string): void; getAttribute(k: string): string | null; removeAttribute(k: string): void; classList: { add(c: string): void; remove(c: string): void; toggle(c: string, f?: boolean): void }; addEventListener(e: string, fn: (ev?: any) => void): void; removeEventListener(e: string, fn: (ev?: any) => void): void; querySelector(s: string): El | null; querySelectorAll(s: string): El[]; closest(s: string): El | null; };
  const mk = (tag: string): El => {
    const attrs = new Map<string, string>(), ls = new Map<string, Array<(e?: any) => void>>(), cls = new Set<string>();
    const el: El = {
      tagName: tag.toLowerCase(), value: "", checked: false, hidden: false, name: "", type: "", textContent: "", style: {}, dataset: {}, attrs, children: [], listeners: ls, parent: null,
      get className() { return [...cls].join(" "); }, set className(v: string) { cls.clear(); String(v || "").split(/\s+/).filter(Boolean).forEach((c) => cls.add(c)); },
      classList: { add(c) { cls.add(c); }, remove(c) { cls.delete(c); }, toggle(c, f) { (f ?? !cls.has(c)) ? cls.add(c) : cls.delete(c); } },
      focus() {}, click() {},
      setAttribute(k, v) { attrs.set(k, String(v)); if (k.startsWith("data-")) el.dataset[k.slice(5).replace(/-([a-z])/g, (_, ch) => ch.toUpperCase())] = String(v); },
      getAttribute(k) { return attrs.get(k) ?? null; }, removeAttribute(k) { attrs.delete(k); },
      append(...ns) { for (const n of ns) if (n && typeof n === "object") { n.parent = el; el.children.push(n); } },
      replaceChildren(...ns) { el.children.length = 0; el.append(...ns); },
      insertBefore(n, r) { n.parent = el; const i = r ? el.children.indexOf(r) : -1; i < 0 ? el.children.push(n) : el.children.splice(i, 0, n); return n; },
      remove() { if (el.parent) el.parent.children = el.parent.children.filter((c) => c !== el); },
      addEventListener(e, fn) { if (!ls.has(e)) ls.set(e, []); ls.get(e)!.push(fn); },
      removeEventListener(e, fn) { ls.set(e, (ls.get(e) || []).filter((f) => f !== fn)); },
      closest(s) { let c: El | null = el; const m = s.match(/^\[([a-z-]+)\]$/i); while (c) { if (m && (c.getAttribute(m[1]) != null || (m[1].startsWith("data-") && m[1].slice(5) in c.dataset))) return c; c = c.parent; } return null; },
      querySelector(s) { return el.querySelectorAll(s)[0] || null; },
      querySelectorAll(s) {
        const res: El[] = [], want = s.split(",").map((x) => x.trim().toLowerCase());
        const walk = (n: El) => { for (const c of n.children) { if (want.includes(c.tagName) || (s === ".fb" && c.className.split(/\s+/).includes("fb"))) res.push(c); walk(c); } };
        walk(el); return res;
      },
    };
    return el;
  };
  let viewInFlight = 0;
  let viewMaxInFlight = 0;
  const viewCalls: Array<{ tool: string; args: Record<string, unknown>; resolve: (rev: number) => void }> = [];
  const root = mk("div");
  const standaloneGate = createHostRpcGate();
  const view = mountColabView(root as unknown as HTMLElement, {
    doc: { hidden: false, documentElement: mk("html"), createElement: mk, createElementNS: (_: string, tg: string) => mk(tg), getElementById: () => null, addEventListener() {}, removeEventListener() {} } as unknown as Document,
    win: { parent: {} } as unknown as Window,
    embedded: false,
    rpcGate: standaloneGate,
    initialLang: "zh-CN",
    initialReady: true,
    initialCanCallTools: true,
    initialBoot: { rev: 5, backend_mode: "mock", usage: { projected_balance_cu: 90 }, sessions: [] },
    callTool: (tool, args) => {
      viewInFlight += 1;
      viewMaxInFlight = Math.max(viewMaxInFlight, viewInFlight);
      return new Promise((resolve) => {
        viewCalls.push({
          tool,
          args,
          resolve: (rev) => {
            viewInFlight -= 1;
            resolve({ structuredContent: { rev, backend_mode: "mock", sessions: [] } });
          },
        });
      });
    },
  });
  t.after(() => view.destroy());

  // Start background bootPoll -> colab_app_poll is in flight; fire EN locale act() + manual refresh concurrently!
  view.bootPoll();
  assert.equal(viewCalls.length, 1);
  assert.equal(viewCalls[0].tool, "colab_app_poll");
  assert.equal(viewInFlight, 1);

  const scope = root.children[0];
  const enBtn = scope.querySelectorAll("button").find((b) => b.dataset.a === "lg" && b.dataset.v === "en")!;
  const rfBtn = scope.querySelectorAll("button").find((b) => b.dataset.a === "rf")!;
  scope.listeners.get("click")?.[0]({ target: enBtn });
  scope.listeners.get("click")?.[0]({ target: rfBtn });
  assert.equal(viewCalls.length, 1, "act() and forced poll must wait while bootPoll is in flight");
  assert.equal(viewMaxInFlight, 1);

  viewCalls[0].resolve(6);
  await new Promise<void>((r) => setTimeout(r, 0));
  assert.equal(viewCalls.length, 2);
  assert.equal(viewCalls[1].tool, "colab_app_settings", "act() mutation must run ahead of queued forced poll");
  assert.equal(viewMaxInFlight, 1);

  viewCalls[1].resolve(7);
  await new Promise<void>((r) => setTimeout(r, 0));
  assert.equal(viewCalls.length, 3);
  assert.equal(viewCalls[2].tool, "colab_app_poll");
  assert.equal(viewCalls[2].args.force, true);
  assert.equal(viewMaxInFlight, 1);

  viewCalls[2].resolve(7);
  await new Promise<void>((r) => setTimeout(r, 0));
  assert.equal(viewInFlight, 0);
  assert.equal(viewMaxInFlight, 1);
  view.destroy();

  // Verify colab-view.ts and app.ts wire createHostRpcGate + createSingleFlightPoller
  const appSrc = fs.readFileSync(path.join(panelDir, "app.ts"), "utf8");
  const viewSrc = fs.readFileSync(path.join(panelDir, "colab-view.ts"), "utf8");
  assert.ok(appSrc.includes("createHostRpcGate("), "app.ts must instantiate shared createHostRpcGate");
  assert.ok(viewSrc.includes("createHostRpcGate(") && viewSrc.includes("rpcGate.runAction("), "colab-view must gate act() via rpcGate.runAction");
  assert.ok(viewSrc.includes("createSingleFlightPoller("), "colab-view must serialize polls via createSingleFlightPoller");
  assert.ok(!viewSrc.includes("if (!busy) void poll(true)"), "backend_mode switch must queue poll(true) rather than dropping it when busy");
});

test("mountColabView embedded mode mounts .cb-scope[data-embedded], omits standalone header/theme, and cleans up", async (t) => {
  const { mountColabView } = await import("../colab-view.ts");
  type El = { tagName: string; className: string; textContent: string; value: string; checked: boolean; hidden: boolean; name: string; type: string; style: Record<string, string>; dataset: Record<string, string>; attrs: Map<string, string>; children: El[]; listeners: Map<string, Array<(e?: any) => void>>; parent: El | null; append(...ns: any[]): void; replaceChildren(...ns: any[]): void; insertBefore(n: any, r: any): any; remove(): void; setAttribute(k: string, v: string): void; getAttribute(k: string): string | null; removeAttribute(k: string): void; classList: { add(c: string): void; remove(c: string): void; toggle(c: string, f?: boolean): void }; addEventListener(e: string, fn: (ev?: any) => void): void; removeEventListener(e: string, fn: (ev?: any) => void): void; querySelector(s: string): El | null; querySelectorAll(s: string): El[]; closest(s: string): El | null; };
  const mk = (tag: string): El => {
    const attrs = new Map<string, string>(), ls = new Map<string, Array<(e?: any) => void>>(), cls = new Set<string>();
    const el: El = {
      tagName: tag.toLowerCase(), value: "", checked: false, hidden: false, name: "", type: "", textContent: "", style: {}, dataset: {}, attrs, children: [], listeners: ls, parent: null,
      get className() { return [...cls].join(" "); }, set className(v: string) { cls.clear(); String(v || "").split(/\s+/).filter(Boolean).forEach((c) => cls.add(c)); },
      classList: { add(c) { cls.add(c); }, remove(c) { cls.delete(c); }, toggle(c, f) { (f ?? !cls.has(c)) ? cls.add(c) : cls.delete(c); } },
      setAttribute(k, v) { attrs.set(k, String(v)); if (k.startsWith("data-")) el.dataset[k.slice(5).replace(/-([a-z])/g, (_, ch) => ch.toUpperCase())] = String(v); },
      getAttribute(k) { return attrs.get(k) ?? null; }, removeAttribute(k) { attrs.delete(k); },
      append(...ns) { for (const n of ns) if (n && typeof n === "object") { n.parent = el; el.children.push(n); } },
      replaceChildren(...ns) { el.children.length = 0; el.append(...ns); },
      insertBefore(n, r) { n.parent = el; const i = r ? el.children.indexOf(r) : -1; i < 0 ? el.children.push(n) : el.children.splice(i, 0, n); return n; },
      remove() { if (el.parent) el.parent.children = el.parent.children.filter((c) => c !== el); },
      addEventListener(e, fn) { if (!ls.has(e)) ls.set(e, []); ls.get(e)!.push(fn); },
      removeEventListener(e, fn) { ls.set(e, (ls.get(e) || []).filter((f) => f !== fn)); },
      closest(s) { let c: El | null = el; const m = s.match(/^\[([a-z-]+)\]$/i); while (c) { if (m && (c.getAttribute(m[1]) != null || (m[1].startsWith("data-") && m[1].slice(5) in c.dataset))) return c; c = c.parent; } return null; },
      querySelector(s) { return el.querySelectorAll(s)[0] || null; },
      querySelectorAll(s) {
        const res: El[] = [], want = s.split(",").map((x) => x.trim().toLowerCase());
        const walk = (n: El) => { for (const c of n.children) { if (want.includes(c.tagName) || (s === ".fb" && cls.has("fb"))) res.push(c); walk(c); } };
        walk(el); return res;
      },
    };
    return el;
  };
  const calls: Array<{ tool: string; args: Record<string, unknown> }> = [];
  const root = mk("div");
  const view = mountColabView(root as unknown as HTMLElement, {
    doc: { hidden: false, documentElement: mk("html"), createElement: mk, createElementNS: (_: string, t: string) => mk(t), getElementById: () => null, addEventListener() {}, removeEventListener() {} } as unknown as Document,
    embedded: true, initialLang: "en", initialReady: true, initialCanCallTools: true,
    initialBoot: { rev: 5, backend_mode: "mock", usage: { projected_balance_cu: 90 }, sessions: [{ display_name: "g4", hardware: "G4", endpoint: "ep1" }] },
    callTool: async (tool, args) => { calls.push({ tool, args }); return { structuredContent: { rev: 6 } }; },
  });
  t.after(() => view.destroy());
  const scope = root.children[0];
  assert.equal(scope.className, "cb-scope");
  assert.equal(scope.getAttribute("data-embedded"), "1");
  assert.equal(root.querySelectorAll("header").length, 0);
  const newGpu = scope.querySelectorAll("button").find((b) => b.dataset.a === "ng0");
  assert.ok(newGpu);
  scope.listeners.get("click")?.[0]({ target: newGpu });
  const startBtn = scope.querySelectorAll("button").find((b) => b.dataset.a === "pv");
  assert.ok(startBtn);
  scope.listeners.get("click")?.[0]({ target: startBtn });
  await new Promise((r) => setTimeout(r, 0));
  assert.equal(calls[0]?.tool, "colab_session_action");
  assert.equal(calls[0]?.args.action, "provision");
  view.destroy();
  assert.equal(root.children.length, 0);
});

test("I5 PBT: randomized HostRpcGate + SingleFlightPoller interleavings preserve inFlight<=1, action priority, and queued force", async () => {
  // Deterministic xorshift32 PRNG
  let seed = 0x51a7_c0de >>> 0;
  const nextU32 = (): number => {
    seed ^= (seed << 13) >>> 0;
    seed ^= seed >>> 17;
    seed ^= (seed << 5) >>> 0;
    return seed >>> 0;
  };
  const rand = (n: number): number => nextU32() % n;

  const TRIALS = 160;
  let totalSteps = 0;
  let totalActions = 0;
  let totalPolls = 0;
  let totalErrors = 0;

  for (let trial = 0; trial < TRIALS; trial += 1) {
    const gate = createHostRpcGate();
    let inFlight = 0;
    let maxInFlight = 0;
    let settled = 0;
    const pendingResolvers: Array<{ kind: "action" | "poll"; finish: () => void }> = [];
    const startedKinds: Array<"action" | "poll:false" | "poll:true"> = [];
    let activeActions = 0;
    let activePolls = 0;

    const poller = createSingleFlightPoller(
      async (force) => {
        inFlight += 1;
        activePolls += 1;
        maxInFlight = Math.max(maxInFlight, inFlight);
        assert.equal(inFlight, 1, `trial ${trial}: poll overlapped (inFlight=${inFlight})`);
        assert.equal(gate.inFlightCount(), 1, `trial ${trial}: gate inFlight mismatch`);
        startedKinds.push(force ? "poll:true" : "poll:false");
        totalPolls += 1;
        const shouldFail = rand(7) === 0;
        await new Promise<void>((resolve, reject) => {
          pendingResolvers.push({
            kind: "poll",
            finish: () => {
              inFlight -= 1;
              activePolls -= 1;
              if (shouldFail) {
                totalErrors += 1;
                reject(new Error("simulated poll err"));
              } else {
                resolve();
              }
            },
          });
        });
      },
      () => {
        settled += 1;
      },
      gate
    );

    const promises: Array<Promise<unknown>> = [];
    const steps = 12 + rand(20);
    for (let step = 0; step < steps; step += 1) {
      totalSteps += 1;
      const op = rand(5);
      if (op === 0) {
        promises.push(poller.trigger(false).catch(() => {}));
      } else if (op === 1) {
        promises.push(poller.trigger(true).catch(() => {}));
      } else if (op === 2) {
        promises.push(
          gate
            .runAction(async () => {
              inFlight += 1;
              activeActions += 1;
              maxInFlight = Math.max(maxInFlight, inFlight);
              assert.equal(inFlight, 1, `trial ${trial}: action overlapped (inFlight=${inFlight})`);
              assert.equal(gate.inFlightCount(), 1);
              startedKinds.push("action");
              totalActions += 1;
              const shouldFail = rand(6) === 0;
              await new Promise<void>((resolve, reject) => {
                pendingResolvers.push({
                  kind: "action",
                  finish: () => {
                    inFlight -= 1;
                    activeActions -= 1;
                    if (shouldFail) {
                      totalErrors += 1;
                      reject(new Error("simulated action err"));
                    } else {
                      resolve();
                    }
                  },
                });
              });
            })
            .catch(() => {})
        );
      } else if (pendingResolvers.length > 0) {
        // Complete the currently running RPC and yield microtasks
        assert.equal(pendingResolvers.length, 1, `trial ${trial}: >1 concurrent resolver`);
        pendingResolvers.shift()!.finish();
        await new Promise<void>((r) => setTimeout(r, 0));
      }
      assert.ok(inFlight <= 1, `trial ${trial} step ${step}: inFlight=${inFlight}`);
      assert.ok(activeActions + activePolls <= 1);
    }

    // Drain all remaining queued RPCs (including queued forced poll replays)
    let guard = 0;
    while (pendingResolvers.length > 0 || gate.isBusy() || poller.isBusy()) {
      guard += 1;
      assert.ok(guard < 500, `trial ${trial}: deadlock draining RPC gate`);
      if (pendingResolvers.length > 0) {
        assert.equal(pendingResolvers.length, 1);
        pendingResolvers.shift()!.finish();
      }
      await new Promise<void>((r) => setTimeout(r, 0));
    }
    await Promise.allSettled(promises);
    assert.equal(maxInFlight <= 1, true, `trial ${trial}: maxInFlight=${maxInFlight}`);
    assert.equal(inFlight, 0);
    assert.equal(gate.isBusy(), false);
    assert.equal(poller.isBusy(), false);
    assert.equal(poller.hasQueuedForce(), false);
    assert.ok(settled >= 0);
  }
  assert.ok(totalSteps >= 2000 && totalActions > 100 && totalPolls > 100 && totalErrors > 20);
});

test("B15 PBT: WAI-ARIA radiogroup navigation preserves wrap-around, disabled-skip, and single roving tabindex", () => {
  let seed = 0x15b1_a11e >>> 0;
  const nextU32 = (): number => {
    seed ^= (seed << 13) >>> 0;
    seed ^= seed >>> 17;
    seed ^= (seed << 5) >>> 0;
    return seed >>> 0;
  };
  const keys = ["ArrowRight", "ArrowDown", "ArrowLeft", "ArrowUp", "Home", "End", "Tab", "Enter"];

  for (let trial = 0; trial < 120; trial += 1) {
    const len = 2 + (nextU32() % 5);
    const radios = Array.from({ length: len }, (_, i) => {
      const attrs = new Map<string, string>();
      return {
        idx: i,
        disabled: i > 0 && nextU32() % 4 === 0,
        attrs,
        getAttribute: (k: string) => attrs.get(k) ?? null,
        setAttribute: (k: string, v: string) => { attrs.set(k, v); },
        focus() {},
        click() {},
      };
    });
    let active = radios.find((r) => !r.disabled)!.idx;
    syncRadioGroup(radios, (r) => r.idx === active);

    for (let step = 0; step < 15; step += 1) {
      const key = keys[nextU32() % keys.length];
      const mod = nextU32() % 10 === 0;
      const cur = radios[active];
      const next = nextRadioOption(radios, { key, target: cur, altKey: mod });
      if (mod || key === "Tab" || key === "Enter") {
        assert.equal(next, null);
      } else {
        assert.ok(next && !next.disabled, `trial ${trial}: must select enabled radio for ${key}`);
        active = next.idx;
        syncRadioGroup(radios, (r) => r.idx === active);
      }
      const tabZero = radios.filter((r) => r.getAttribute("tabindex") === "0");
      assert.equal(tabZero.length, 1, "roving tabindex must keep exactly one tabindex=0");
      assert.equal(tabZero[0].idx, active);
    }
  }
});
