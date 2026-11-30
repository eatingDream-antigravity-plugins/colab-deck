#!/usr/bin/env node
// Shared Panel QA Gate enforcing Lucid Indigo theme tokens, CSP/size bounds, and i18n parity.

import { execFileSync } from "node:child_process";
import fs from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";
import vm from "node:vm";

export const DEFAULT_MAX_BYTES = 10 * 1024 * 1024;
export const WARN_BYTES = 5 * 1024 * 1024;
export const HARD_MAX_BYTES = 10 * 1024 * 1024;

export const DARK_BG_HEX = "#0B0D12";
export const LIGHT_BG_HEX = "#F8FAFD";
export const DARK_ACCENT_HEX = "#6895FF";
export const LIGHT_ACCENT_HEX = "#2952CC";
export const DARK_OK_HEX = "#34D399";
export const LIGHT_OK_HEX = "#059669";

const CJK_CHAR_RE = /[\u4E00-\u9FFF\u3400-\u4DBF\uF900-\uFAFF\u3000-\u303F\uFF00-\uFFEF]/g;
const PLACEHOLDER_RE = /\{([a-zA-Z0-9_.-]+)\}/g;

export const FAMILY_TOKENS = Object.freeze([
  "--bg", "--s1", "--s2", "--s3", "--s0",
  "--t1", "--t2", "--t3",
  "--ln", "--l2", "--ls", "--sh",
  "--ac", "--ah", "--as", "--ab", "--cb", "--ct",
  "--ok", "--wn", "--er", "--in",
] as const);

export interface PanelGuardOptions {
  maxBytes?: number;
  hardMaxBytes?: number;
  warnBytes?: number;
  bootPlaceholder?: string | null;
  skipJsParse?: boolean;
  allowEmptyAppRoot?: boolean;
  forbidParallelRpcBursts?: boolean;
}

export interface PanelGuardResult {
  ok: boolean;
  bytes: number;
  warnings: string[];
  errors: string[];
}

export interface RpcBurstViolation {
  line: number;
  combinator: "Promise.all" | "Promise.allSettled";
  method: string;
  snippet: string;
}

export interface RpcSerializationOptions {
  fileName?: string;
  methods?: Iterable<string>;
}

export interface RpcSerializationResult {
  ok: boolean;
  violations: RpcBurstViolation[];
  errors: string[];
}

export type I18nMap = ReadonlyMap<string, unknown> | Record<string, unknown>;

export interface I18nCheckResult {
  ok: boolean;
  checkedKeys: number;
  warnings: string[];
  errors: string[];
}

export interface EnNoCjkOptions {
  allowKeys?: Iterable<string>;
}

function extractAllCssBlocks(css: string, selectorRegex: RegExp): string | null {
  const blocks: string[] = [];
  for (const m of css.matchAll(selectorRegex)) {
    if (m[1]) blocks.push(m[1]);
  }
  return blocks.length > 0 ? blocks.join("\n") : null;
}

function redactUrlForLog(rawUrl: string): string {
  try {
    const u = new URL(rawUrl.startsWith("//") ? `https:${rawUrl}` : rawUrl);
    return `${u.protocol}//${u.host}${u.pathname}`;
  } catch {
    return rawUrl.split(/[?#]/)[0].replace(/\/\/[^/@]+@/, "//[redacted]@");
  }
}

function extractAppRootSubtreeBeforeScript(htmlNoComments: string): string | null {
  const bodyMatch = htmlNoComments.match(/<body\b[^>]*>([\s\S]*?)(?:<script\b|<\/body>)/i);
  if (!bodyMatch) return null;
  const preScript = bodyMatch[1];
  const appOpenMatch = /<div\b[^>]*(?:^|\s)id\s*=\s*(?:["']app["']|app(?=[\s/>]))[^>]*>/i.exec(
    preScript
  );
  if (!appOpenMatch || appOpenMatch[0].endsWith("/>")) return null;

  const rest = preScript.slice(appOpenMatch.index);
  const tagRe = /<div\b[^>]*>|<\s*\/\s*div\s*>/gi;
  let depth = 0;
  let m: RegExpExecArray | null;
  while ((m = tagRe.exec(rest)) !== null) {
    const tok = m[0];
    if (tok.startsWith("</") || /^<\s*\//.test(tok)) {
      depth -= 1;
      if (depth === 0) {
        return rest.slice(0, m.index + tok.length);
      }
    } else if (!tok.endsWith("/>")) {
      depth += 1;
    }
  }
  return depth > 0 ? rest : null;
}

function hasBootFrameInAppRoot(htmlNoComments: string): boolean {
  const appSubtree = extractAppRootSubtreeBeforeScript(htmlNoComments);
  if (!appSubtree) return false;
  const openTagMatch = appSubtree.match(/^<div\b[^>]*>/i);
  const inner = openTagMatch
    ? appSubtree.slice(openTagMatch[0].length).replace(/<\s*\/\s*div\s*>\s*$/i, "")
    : "";
  if (inner.trim().length === 0) return false;
  for (const tagMatch of appSubtree.matchAll(/<[a-z0-9-]+\b[^>]*>/gi)) {
    const classMatch = tagMatch[0].match(
      /(?:^|\s)class\s*=\s*(?:"([^"]*)"|'([^']*)'|([^\s"'=<>`]+))/i
    );
    if (!classMatch) continue;
    const rawClasses = classMatch[1] ?? classMatch[2] ?? classMatch[3] ?? "";
    if (rawClasses.split(/\s+/).includes("boot-frame")) return true;
  }
  return false;
}

function validateInlineScriptSyntax(jsBody: string, isModule: boolean): string | null {
  if (!isModule) {
    try {
      // Parse-only top-level script validation without executing the script body.
      new vm.Script(jsBody);
      return null;
    } catch (err) {
      return err instanceof Error ? err.message : String(err);
    }
  }
  try {
    execFileSync(process.execPath, ["--input-type=module", "--check"], {
      input: jsBody,
      encoding: "utf8",
      stdio: ["pipe", "pipe", "pipe"],
    });
    return null;
  } catch (err) {
    const execErr = err as { stderr?: Buffer | string; message?: string };
    const detail = String(execErr.stderr || execErr.message || err).trim();
    const lines = detail.split(/\r?\n/).map((l) => l.trim()).filter(Boolean);
    const syntaxLine = lines.find((l) => /^SyntaxError:/i.test(l));
    return syntaxLine ?? lines[0] ?? "Invalid ES module syntax";
  }
}

function extractAttrValue(tag: string, attrName: string): string | null {
  const re = new RegExp(
    `(?:^|\\s)${attrName}\\s*=\\s*(?:"([^"]*)"|'([^']*)'|([^\\s"'=<>\`]+))`,
    "i"
  );
  const m = tag.match(re);
  if (!m) return null;
  return m[1] ?? m[2] ?? m[3] ?? "";
}

function extractUncommentedScripts(html: string): string[] {
  const scripts: string[] = [];
  const tokenRe = /<!--[\s\S]*?-->|<style\b[^>]*>[\s\S]*?<\/style>|<script\b[^>]*>[\s\S]*?<\/script>/gi;
  for (const m of html.matchAll(tokenRe)) {
    if (/^<script\b/i.test(m[0])) {
      scripts.push(m[0]);
    }
  }
  return scripts;
}

/**
 * Evaluates all Lucid Indigo panel invariants against a compiled self-contained HTML string.
 * Returns `{ ok, bytes, warnings, errors }`.
 */
export function checkPanelInvariants(
  html: string,
  options: PanelGuardOptions = {}
): PanelGuardResult {
  const maxBytes = options.maxBytes ?? DEFAULT_MAX_BYTES;
  const hardMaxBytes = options.hardMaxBytes ?? HARD_MAX_BYTES;
  const warnBytes = options.warnBytes ?? WARN_BYTES;
  const bootPlaceholder = options.bootPlaceholder ?? null;
  const skipJsParse = options.skipJsParse === true;
  const allowEmptyAppRoot = options.allowEmptyAppRoot === true;
  const forbidParallelRpcBursts = options.forbidParallelRpcBursts === true;

  const errors: string[] = [];
  const warnings: string[] = [];

  if (typeof html !== "string" || html.length === 0) {
    return { ok: false, bytes: 0, warnings, errors: ["panel HTML must be a non-empty string"] };
  }

  const bytes = Buffer.byteLength(html, "utf8");
  if (bytes > hardMaxBytes) {
    errors.push(`hard size gate exceeded: ${bytes} B > ${hardMaxBytes} B`);
  } else if (bytes > maxBytes) {
    errors.push(`size budget exceeded: ${bytes} B > ${maxBytes} B`);
  }
  if (bytes > warnBytes) {
    warnings.push(`panel size warning: ${bytes} B > ${warnBytes} B`);
  }

  // Strip HTML comments before structural tag scanning so commented-out <meta>/<style>/<script> cannot spoof checks.
  const htmlNoComments = html.replace(/<!--[\s\S]*?-->/g, "");

  // CSP must be declared inside <head> via <meta http-equiv="Content-Security-Policy" ...>
  const headMatch = htmlNoComments.match(/<head\b[^>]*>([\s\S]*?)<\/head>/i);
  const headHtml = headMatch ? headMatch[1] : "";
  const cspMetaTags =
    headHtml.match(/<meta\b[^>]*http-equiv\s*=\s*(?:["']content-security-policy["']|content-security-policy(?=[\s/>]))[^>]*>/gi) ||
    [];
  const hasValidCsp = cspMetaTags.some((tag) => {
    const cm = tag.match(/\bcontent\s*=\s*(["'])([\s\S]*?)\1/i);
    if (!cm) return false;
    return /(?:^|;)\s*default-src\s+'none'\s*(?:;|$)/i.test(cm[2]);
  });
  if (!hasValidCsp) {
    errors.push("missing <head> CSP meta directive: default-src 'none'");
  }

  // Zero external URLs (allow standard XML SVG namespace only; redact query/userinfo in errors)
  const strippedSvgNs = html.replace(/http:\/\/www\.w3\.org\/2000\/svg/gi, "");
  const extUrl = strippedSvgNs.match(/(?:https?|wss?):\/\/[^"'\s<>)]+/i);
  if (extUrl) {
    errors.push(`forbidden external URL detected: ${redactUrlForLog(extUrl[0])}`);
  }
  const protoRelAttr = strippedSvgNs.match(
    /\b(?:src|href|action|poster|data)\s*=\s*(?:["'](\/\/[^"'\s<>]+)["']|(\/\/[^\s"'<>`]+))/i
  );
  if (protoRelAttr) {
    errors.push(`forbidden protocol-relative URL detected: ${redactUrlForLog(protoRelAttr[1] || protoRelAttr[2])}`);
  }
  const protoRelCssUrl = strippedSvgNs.match(/\burl\(\s*["']?(\/\/[^"'\s)]+)/i);
  if (protoRelCssUrl) {
    errors.push(`forbidden protocol-relative CSS url() detected: ${redactUrlForLog(protoRelCssUrl[1])}`);
  }
  const protoRelImport = strippedSvgNs.match(/@import\s+["'](\/\/[^"'\s]+)["']/i);
  if (protoRelImport) {
    errors.push(`forbidden protocol-relative @import detected: ${redactUrlForLog(protoRelImport[1])}`);
  }
  const protoRelQuotedHost = strippedSvgNs.match(
    /["'](\/\/[a-z0-9-]+(?:\.[a-z0-9-]+)+(?::\d+)?(?:\/[^"'\s<>]*)?)["']/i
  );
  if (protoRelQuotedHost) {
    errors.push(`forbidden protocol-relative URL string detected: ${redactUrlForLog(protoRelQuotedHost[1])}`);
  }

  // Byte-0 Frame-0 SSR root locks: canonical Dark (#0B0D12) OR canonical Light (data-theme="light" + #F8FAFD)
  const htmlTag = htmlNoComments.match(/<html\b[^>]*>/i)?.[0] || "";
  const bodyTag = htmlNoComments.match(/<body\b[^>]*>/i)?.[0] || "";
  const htmlDataThemeRaw = extractAttrValue(htmlTag, "data-theme");
  const htmlDataTheme = htmlDataThemeRaw;
  const htmlStyle = extractAttrValue(htmlTag, "style") ?? "";
  const bodyStyle = extractAttrValue(bodyTag, "style") ?? "";

  if (htmlDataTheme !== null && htmlDataTheme !== "dark" && htmlDataTheme !== "light") {
    errors.push(
      `invalid data-theme="${htmlDataThemeRaw}" on <html>: expected "light" or "dark" (or omit for dark default)`
    );
  } else if (htmlDataTheme === "light") {
    if (
      !/(?:^|;)\s*background(?:-color)?\s*:\s*#f8fafd(?:\s*!important)?\s*(?:;|$)/i.test(htmlStyle) ||
      !/(?:^|;)\s*color-scheme\s*:\s*light(?:\s*!important)?\s*(?:;|$)/i.test(htmlStyle)
    ) {
      errors.push(
        'missing light SSR inline lock on <html data-theme="light"> (background:#F8FAFD;color-scheme:light)'
      );
    }
    if (
      !/<meta\b[^>]*\bname=["']color-scheme["'][^>]*\bcontent=["']light["'][^>]*>/i.test(
        htmlNoComments
      ) &&
      !/<meta\b[^>]*\bcontent=["']light["'][^>]*\bname=["']color-scheme["'][^>]*>/i.test(
        htmlNoComments
      )
    ) {
      errors.push(
        'missing light-only <meta name="color-scheme" content="light"> for <html data-theme="light">'
      );
    }
    if (
      !/(?:^|;)\s*background(?:-color)?\s*:\s*#f8fafd(?:\s*!important)?\s*(?:;|$)/i.test(bodyStyle)
    ) {
      errors.push('missing light SSR inline lock on <body> (background:#F8FAFD)');
    }
  } else {
    if (
      !/(?:^|;)\s*background(?:-color)?\s*:\s*#0b0d12(?:\s*!important)?\s*(?:;|$)/i.test(htmlStyle) ||
      !/(?:^|;)\s*color-scheme\s*:\s*dark(?:\s*!important)?\s*(?:;|$)/i.test(htmlStyle)
    ) {
      errors.push('missing dark-first inline lock on <html> (background:#0B0D12;color-scheme:dark)');
    }
    if (
      !/<meta\b[^>]*\bname=["']color-scheme["'][^>]*\bcontent=["']dark["'][^>]*>/i.test(
        htmlNoComments
      ) &&
      !/<meta\b[^>]*\bcontent=["']dark["'][^>]*\bname=["']color-scheme["'][^>]*>/i.test(
        htmlNoComments
      )
    ) {
      errors.push('missing dark-only <meta name="color-scheme" content="dark">');
    }
    if (
      !/(?:^|;)\s*background(?:-color)?\s*:\s*#0b0d12(?:\s*!important)?\s*(?:;|$)/i.test(bodyStyle)
    ) {
      errors.push('missing dark-first inline lock on <body> (background:#0B0D12)');
    }
  }

  // Zero prefers-color-scheme
  if (/prefers-color-scheme/i.test(htmlNoComments)) {
    errors.push("forbidden prefers-color-scheme query found");
  }

  // Extract all <style> blocks and strip CSS comments once for keyframes & token checks
  const styleBlocks = [...htmlNoComments.matchAll(/<style\b[^>]*>([\s\S]*?)<\/style>/gi)].map((m) => m[1]);
  const combinedCss = styleBlocks.join("\n").replace(/\/\*[\s\S]*?\*\//g, "");

  // Reject host --color-background-primary on html/body/:root canvas (prevents #FFFFFF flash during webview hydration)
  const hostBgOnCanvas =
    /\bbackground(?:-color)?\s*:\s*[^"';>]*var\(\s*--color-background-primary\b/i.test(htmlTag) ||
    /\bbackground(?:-color)?\s*:\s*[^"';>]*var\(\s*--color-background-primary\b/i.test(bodyTag) ||
    [...combinedCss.matchAll(/([^{}]+)\{([^{}]*)\}/g)].some(
      ([, sel, decls]) =>
        /(?:\b(?:html|body)\b|:root\b)/i.test(sel) &&
        /\bbackground(?:-color)?\s*:\s*[^;{}]*var\(\s*--color-background-primary\b/i.test(decls)
    );
  if (hostBgOnCanvas) {
    errors.push(
      "forbidden --color-background-primary on html/body background — use var(--bg) so host hydration cannot flash #FFFFFF"
    );
  }

  // Require Frame-0 painted .boot-frame shell inside <div id="app"> before <script> unless allowEmptyAppRoot === true
  if (!allowEmptyAppRoot && !hasBootFrameInAppRoot(htmlNoComments)) {
    errors.push(
      'missing Frame-0 .boot-frame shell inside <div id="app"> before <script> — render <div class="boot-frame">...</div> inside #app (or pass allowEmptyAppRoot: true)'
    );
  }

  // Zero opacity:0 / 0% / 0 !important inside @keyframes / @-webkit-keyframes
  const keyframes =
    combinedCss.match(/@(?:-webkit-)?keyframes\s+[^{]+\{(?:[^{}]*\{[^{}]*\})*[^{}]*\}/gi) || [];
  for (const kf of keyframes) {
    if (/opacity\s*:\s*(?:0(?:\.0+)?|\.0+)%?(?:\s*!important)?(?:\s*[;}]|$)/i.test(kf)) {
      errors.push(`forbidden opacity:0 in @keyframes: ${kf.slice(0, 80)}`);
    }
  }

  // Zero innerHTML / outerHTML (= or +=, dot or bracket) / insertAdjacentHTML / document.write / createContextualFragment / parseFromString DOM sinks
  if (/(?:\.(?:innerHTML|outerHTML)|\[\s*["'`](?:innerHTML|outerHTML)["'`]\s*\])\s*\+?=/i.test(html)) {
    errors.push("forbidden innerHTML/outerHTML assignment detected");
  }
  if (
    /(?:\.(?:insertAdjacentHTML|write|writeln|createContextualFragment|parseFromString)|\[\s*["'`](?:insertAdjacentHTML|write|writeln|createContextualFragment|parseFromString)["'`]\s*\])\s*\(/i.test(
      html
    )
  ) {
    errors.push(
      "forbidden HTML string injection sink detected (insertAdjacentHTML/document.write/createContextualFragment/parseFromString)"
    );
  }

  // Zero --buncss-* declarations
  if (/--buncss-/i.test(htmlNoComments)) {
    errors.push("forbidden --buncss-* declaration detected");
  }

  // Exactly one inline <script> or <script type="module"> (extracted before stripping HTML comments inside <script>)
  const scripts = extractUncommentedScripts(html);
  if (scripts.length !== 1) {
    errors.push(`expected exactly 1 inline <script> tag, found ${scripts.length}`);
  } else {
    const openTag = scripts[0].match(/^<script\b[^>]*>/i)?.[0] || "";
    if (/\bsrc\s*=/i.test(openTag)) {
      errors.push("external <script src=...> is forbidden");
    }
    const rawType = extractAttrValue(openTag, "type");
    let isModuleScript = false;
    if (rawType !== null) {
      const scriptType = rawType.toLowerCase();
      if (scriptType === "module") {
        isModuleScript = true;
      } else {
        errors.push(
          `unsupported <script type="${rawType}">: expected <script> or <script type="module">`
        );
      }
    }
    if (bootPlaceholder && !scripts[0].includes(bootPlaceholder)) {
      errors.push(`missing SSR boot placeholder: ${bootPlaceholder}`);
    }
    const jsBody = scripts[0].replace(/^<script\b[^>]*>|<\/script>$/gi, "");
    if (!skipJsParse) {
      const syntaxErr = validateInlineScriptSyntax(jsBody, isModuleScript);
      if (syntaxErr) {
        errors.push(`inline <script> syntax error: ${syntaxErr}`);
      }
    }
    if (forbidParallelRpcBursts) {
      const rpcReport = checkRpcSerialization(jsBody, { fileName: "inline <script>" });
      for (const err of rpcReport.errors) errors.push(err);
    }
  }

  // All Lucid Indigo family tokens in BOTH dark (:root) and light (:root[data-theme="light"]) + canonical anchor values
  if (styleBlocks.length === 0) {
    errors.push("missing inline <style> block");
  } else {
    const darkBlock = extractAllCssBlocks(combinedCss, /:root\s*\{([^}]+)\}/gi);
    const lightBlock = extractAllCssBlocks(
      combinedCss,
      /:root\s*\[\s*data-theme\s*=\s*["']?light["']?\s*\]\s*\{([^}]+)\}/gi
    );

    if (!darkBlock) {
      errors.push("missing dark :root token block");
    }
    if (!lightBlock) {
      errors.push('missing light :root[data-theme="light"] token block');
    }
    if (darkBlock && lightBlock) {
      for (const tok of FAMILY_TOKENS) {
        const tokRe = new RegExp(`${tok}\\s*:`, "i");
        if (!tokRe.test(darkBlock)) errors.push(`missing dark family token: ${tok}`);
        if (!tokRe.test(lightBlock)) errors.push(`missing light family token: ${tok}`);
      }
      if (!/--bg\s*:\s*(?:var\([^,)]+,\s*)?#0b0d12\b/i.test(darkBlock)) {
        errors.push(`dark theme --bg must be ${DARK_BG_HEX}`);
      }
      if (!/--ac\s*:\s*#6895ff\b/i.test(darkBlock)) {
        errors.push(`dark theme --ac must be ${DARK_ACCENT_HEX}`);
      }
      if (!/--ok\s*:\s*#34d399\b/i.test(darkBlock)) {
        errors.push(`dark theme --ok must be ${DARK_OK_HEX}`);
      }
      if (!/--bg\s*:\s*(?:var\([^,)]+,\s*)?#f8fafd\b/i.test(lightBlock)) {
        errors.push(`light theme --bg must be ${LIGHT_BG_HEX}`);
      }
      if (!/--ac\s*:\s*#2952cc\b/i.test(lightBlock)) {
        errors.push(`light theme --ac must be ${LIGHT_ACCENT_HEX}`);
      }
      if (!/--ok\s*:\s*#059669\b/i.test(lightBlock)) {
        errors.push(`light theme --ok must be ${LIGHT_OK_HEX}`);
      }
    }
    if (!/prefers-reduced-motion\s*:\s*reduce/i.test(combinedCss)) {
      errors.push("missing @media (prefers-reduced-motion: reduce) rule");
    }
  }

  return { ok: errors.length === 0, bytes, warnings, errors };
}

/**
 * Throws an Error listing every failed invariant if `html` violates the Panel QA gate.
 */
export function assertPanelInvariants(
  html: string,
  options: PanelGuardOptions = {}
): PanelGuardResult {
  const report = checkPanelInvariants(html, options);
  if (!report.ok) {
    throw new Error(`Panel invariant gate failed (${report.bytes} B):\n- ${report.errors.join("\n- ")}`);
  }
  return report;
}

function isPlainObject(value: unknown): value is Record<string, unknown> {
  if (!value || typeof value !== "object" || Array.isArray(value)) return false;
  const proto = Object.getPrototypeOf(value);
  return proto === Object.prototype || proto === null;
}

function flattenI18nEntries(
  input: unknown,
  localeName: string
): { entries: Map<string, string>; errors: string[] } {
  const entries = new Map<string, string>();
  const errors: string[] = [];

  if (!(input instanceof Map) && !isPlainObject(input)) {
    errors.push(
      `Invalid ${localeName} translation map: expected a plain { key: string } object or Map (e.g., I18N.${localeName}).`
    );
    return { entries, errors };
  }

  const walk = (node: ReadonlyMap<unknown, unknown> | Record<string, unknown>, prefix: string): void => {
    const iter = node instanceof Map ? node.entries() : Object.entries(node);
    for (const [rawKey, val] of iter) {
      const key = String(rawKey);
      const fullKey = prefix ? `${prefix}.${key}` : key;
      if (typeof val === "string") {
        entries.set(fullKey, val);
      } else if (val instanceof Map || isPlainObject(val)) {
        walk(val, fullKey);
      } else {
        const kind = val === null ? "null" : Array.isArray(val) ? "array" : typeof val;
        errors.push(
          `Invalid ${localeName} value at "${fullKey}": expected string (got ${kind}) — replace with a string or nested object.`
        );
      }
    }
  };

  walk(input as ReadonlyMap<unknown, unknown> | Record<string, unknown>, "");
  return { entries, errors };
}

function extractPlaceholders(str: string): Map<string, number> {
  const counts = new Map<string, number>();
  for (const m of str.matchAll(PLACEHOLDER_RE)) {
    const token = `{${m[1]}}`;
    counts.set(token, (counts.get(token) || 0) + 1);
  }
  return counts;
}

function formatPlaceholders(counts: ReadonlyMap<string, number>): string {
  if (counts.size === 0) return "none";
  return [...counts.entries()]
    .sort(([a], [b]) => a.localeCompare(b))
    .map(([tok, n]) => (n > 1 ? `${tok} x${n}` : tok))
    .join(", ");
}

function placeholderCountsEqual(a: ReadonlyMap<string, number>, b: ReadonlyMap<string, number>): boolean {
  if (a.size !== b.size) return false;
  for (const [k, v] of a) {
    if (b.get(k) !== v) return false;
  }
  return true;
}

function previewText(str: string, maxLen = 48): string {
  const compact = str.replace(/\s+/g, " ").trim();
  return compact.length > maxLen ? `${compact.slice(0, maxLen - 3)}...` : compact;
}

/**
 * Verifies 1:1 key and `{placeholder}` parity between `enMap` and `zhMap`.
 * Returns `{ ok, checkedKeys, warnings, errors }` with actionable remediation errors.
 */
export function checkI18nParity(enMap: I18nMap, zhMap: I18nMap): I18nCheckResult {
  const warnings: string[] = [];
  const enParsed = flattenI18nEntries(enMap, "en");
  const zhParsed = flattenI18nEntries(zhMap, "zh");
  const errors = [...enParsed.errors, ...zhParsed.errors];

  for (const [key, enVal] of enParsed.entries) {
    const zhVal = zhParsed.entries.get(key);
    if (zhVal === undefined) {
      errors.push(
        `Missing zh translation for key "${key}" (en: "${previewText(enVal)}") — add "${key}" to your zh dictionary to restore 1:1 parity.`
      );
      continue;
    }
    const enEmpty = enVal.trim().length === 0;
    const zhEmpty = zhVal.trim().length === 0;
    if (enEmpty !== zhEmpty) {
      const emptyLocale = zhEmpty ? "zh" : "en";
      const nonEmptyVal = zhEmpty ? enVal : zhVal;
      errors.push(
        `Empty ${emptyLocale} translation for key "${key}" (other locale: "${previewText(nonEmptyVal)}") — provide translated copy instead of an empty string.`
      );
      continue;
    }
    const enPh = extractPlaceholders(enVal);
    const zhPh = extractPlaceholders(zhVal);
    if (!placeholderCountsEqual(enPh, zhPh)) {
      errors.push(
        `Placeholder mismatch for i18n key "${key}": en uses [${formatPlaceholders(enPh)}] but zh uses [${formatPlaceholders(zhPh)}] — keep identical {placeholder} tokens in both locales.`
      );
    }
  }

  for (const key of zhParsed.entries.keys()) {
    if (!enParsed.entries.has(key)) {
      errors.push(
        `Extra zh translation key "${key}" missing from en — add "${key}" to your en dictionary or remove the stale zh key.`
      );
    }
  }

  return { ok: errors.length === 0, checkedKeys: enParsed.entries.size, warnings, errors };
}

/**
 * Throws an Error listing every i18n parity violation if `enMap` and `zhMap` diverge.
 */
export function assertI18nParity(enMap: I18nMap, zhMap: I18nMap): I18nCheckResult {
  const report = checkI18nParity(enMap, zhMap);
  if (!report.ok) {
    throw new Error(`i18n parity gate failed (${report.checkedKeys} keys):\n- ${report.errors.join("\n- ")}`);
  }
  return report;
}

/**
 * Flags stray CJK characters or CJK punctuation in English UI copy (`enMap`).
 * Pass `{ allowKeys: ["langZh"] }` if specific keys intentionally render localized language labels.
 */
export function checkEnNoCjk(enMap: I18nMap, options: EnNoCjkOptions = {}): I18nCheckResult {
  const warnings: string[] = [];
  const allowKeys = new Set(
    Array.isArray(options.allowKeys) || options.allowKeys instanceof Set ? options.allowKeys : []
  );
  const parsed = flattenI18nEntries(enMap, "en");
  const errors = [...parsed.errors];

  for (const [key, val] of parsed.entries) {
    if (allowKeys.has(key)) continue;
    const matches = val.match(CJK_CHAR_RE);
    if (matches && matches.length > 0) {
      const uniqueChars = [...new Set(matches)].slice(0, 6).join("");
      errors.push(
        `Stray CJK character(s) [${uniqueChars}] in EN copy for key "${key}": "${previewText(val)}" — replace with English copy (or pass "${key}" in options.allowKeys if intentionally localized).`
      );
    }
  }

  return { ok: errors.length === 0, checkedKeys: parsed.entries.size, warnings, errors };
}

/**
 * Throws an Error if English UI copy contains unexpected CJK characters.
 */
export function assertEnNoCjk(enMap: I18nMap, options: EnNoCjkOptions = {}): I18nCheckResult {
  const report = checkEnNoCjk(enMap, options);
  if (!report.ok) {
    throw new Error(`EN no-CJK gate failed (${report.checkedKeys} keys):\n- ${report.errors.join("\n- ")}`);
  }
  return report;
}

export const DEFAULT_RPC_METHODS = Object.freeze([
  "callTool",
  "callServerTool",
  "callServerToolWithMetrics",
] as const);

const JS_IDENT_RE = /^[A-Za-z_$][A-Za-z0-9_$]*$/;
const CONTROL_FLOW_PAREN_KEYWORDS = new Set(["if", "while", "for", "with", "catch"]);
const REGEX_PRECEDING_KEYWORDS = new Set([
  "return",
  "throw",
  "case",
  "in",
  "of",
  "typeof",
  "void",
  "delete",
  "await",
  "yield",
  "else",
  "do",
]);
const REGEX_PRECEDING_PUNCT = new Set([
  "",
  "(",
  ")ctrl",
  "[",
  "{",
  ",",
  ";",
  ":",
  "?",
  "!",
  "=",
  "+",
  "-",
  "*",
  "%",
  "&",
  "|",
  "^",
  "~",
  "<",
  ">",
]);

function isJsLineTerminator(ch: string): boolean {
  return ch === "\n" || ch === "\r" || ch === "\u2028" || ch === "\u2029";
}

function maskChar(ch: string): string {
  return isJsLineTerminator(ch) ? ch : " ";
}

function escapeRegExp(str: string): string {
  return str.replace(/[.*+?^${}()|[\]\\]/g, "\\$&");
}

/**
 * Masks JS/TS comments, quoted strings, regex literals, and non-interpolated template text
 * with spaces while preserving exact UTF-16 offsets, line breaks, and `${...}` expressions.
 */
function maskJsNonCode(source: string): string {
  const n = source.length;
  const out = new Array<string>(n);
  const tplBraceDepths: number[] = [];
  const parenStack: boolean[] = [];
  let braceDepth = 0;
  let prevToken = "";
  let i = 0;

  const scanTemplateText = (): void => {
    while (i < n) {
      const ch = source[i];
      if (ch === "\\") {
        out[i] = maskChar(ch);
        i += 1;
        if (i < n) {
          out[i] = maskChar(source[i]);
          i += 1;
        }
        continue;
      }
      if (ch === "$" && source[i + 1] === "{") {
        out[i] = " ";
        out[i + 1] = " ";
        tplBraceDepths.push(braceDepth);
        braceDepth += 1;
        prevToken = "{";
        i += 2;
        return;
      }
      out[i] = maskChar(ch);
      i += 1;
      if (ch === "`") {
        prevToken = '"';
        return;
      }
    }
  };

  while (i < n) {
    const ch = source[i];
    const next = source[i + 1] ?? "";

    if (ch === "/" && next === "/") {
      out[i] = " ";
      out[i + 1] = " ";
      i += 2;
      while (i < n && !isJsLineTerminator(source[i])) {
        out[i] = " ";
        i += 1;
      }
      continue;
    }

    if (ch === "/" && next === "*") {
      out[i] = " ";
      out[i + 1] = " ";
      i += 2;
      while (i < n) {
        if (source[i] === "*" && source[i + 1] === "/") {
          out[i] = " ";
          out[i + 1] = " ";
          i += 2;
          break;
        }
        out[i] = maskChar(source[i]);
        i += 1;
      }
      continue;
    }

    if (ch === "'" || ch === '"') {
      const quote = ch;
      out[i] = " ";
      i += 1;
      while (i < n) {
        const c = source[i];
        if (c === "\\") {
          out[i] = maskChar(c);
          i += 1;
          if (i < n) {
            out[i] = maskChar(source[i]);
            i += 1;
          }
          continue;
        }
        out[i] = maskChar(c);
        i += 1;
        if (c === quote || isJsLineTerminator(c)) break;
      }
      prevToken = '"';
      continue;
    }

    if (ch === "`") {
      out[i] = " ";
      i += 1;
      scanTemplateText();
      continue;
    }

    if (
      ch === "/" &&
      (REGEX_PRECEDING_PUNCT.has(prevToken) || REGEX_PRECEDING_KEYWORDS.has(prevToken))
    ) {
      let j = i + 1;
      let inClass = false;
      let closed = false;
      while (j < n) {
        const rc = source[j];
        if (isJsLineTerminator(rc)) break;
        if (rc === "\\") {
          j += 2;
          continue;
        }
        if (rc === "[") inClass = true;
        else if (rc === "]") inClass = false;
        else if (rc === "/" && !inClass) {
          closed = true;
          j += 1;
          while (j < n && /[A-Za-z]/.test(source[j])) j += 1;
          break;
        }
        j += 1;
      }
      if (closed) {
        for (let k = i; k < j; k += 1) out[k] = maskChar(source[k]);
        prevToken = "/re/";
        i = j;
        continue;
      }
    }

    if (/[A-Za-z_$]/.test(ch)) {
      let j = i + 1;
      while (j < n && /[A-Za-z0-9_$]/.test(source[j])) j += 1;
      const ident = source.slice(i, j);
      for (let k = i; k < j; k += 1) out[k] = source[k];
      prevToken = prevToken === "." ? `.${ident}` : ident;
      i = j;
      continue;
    }

    if (/[0-9]/.test(ch)) {
      let j = i + 1;
      while (j < n && /[0-9A-Za-z_.]/.test(source[j])) j += 1;
      for (let k = i; k < j; k += 1) out[k] = source[k];
      prevToken = "0";
      i = j;
      continue;
    }

    if (ch === "(") {
      out[i] = ch;
      parenStack.push(CONTROL_FLOW_PAREN_KEYWORDS.has(prevToken));
      prevToken = "(";
      i += 1;
      continue;
    }

    if (ch === ")") {
      out[i] = ch;
      const isCtrl = parenStack.pop() === true;
      prevToken = isCtrl ? ")ctrl" : ")";
      i += 1;
      continue;
    }

    if (ch === "{") {
      out[i] = ch;
      braceDepth += 1;
      prevToken = "{";
      i += 1;
      continue;
    }

    if (ch === "}") {
      if (
        tplBraceDepths.length > 0 &&
        braceDepth - 1 === tplBraceDepths[tplBraceDepths.length - 1]
      ) {
        tplBraceDepths.pop();
        braceDepth -= 1;
        out[i] = " ";
        i += 1;
        scanTemplateText();
        continue;
      }
      out[i] = ch;
      braceDepth = Math.max(0, braceDepth - 1);
      prevToken = "}";
      i += 1;
      continue;
    }

    out[i] = ch;
    if (!/\s/.test(ch)) {
      if ((ch === "+" && next === "+") || (ch === "-" && next === "-")) {
        if (i + 1 < n) out[i + 1] = next;
        prevToken = `${ch}${next}`;
        i += 2;
        continue;
      }
      prevToken = ch;
    }
    i += 1;
  }

  return out.join("");
}

function skipOptionalTypeArgs(masked: string, start: number): number {
  let pos = start;
  while (pos < masked.length && /\s/.test(masked[pos])) pos += 1;
  if (masked[pos] !== "<") return pos;
  let angleDepth = 0;
  let braceDepth = 0;
  let parenDepth = 0;
  let bracketDepth = 0;
  while (pos < masked.length) {
    const ch = masked[pos];
    if (ch === "<") {
      angleDepth += 1;
    } else if (ch === ">" && masked[pos - 1] !== "=") {
      angleDepth -= 1;
      if (angleDepth === 0 && braceDepth === 0 && parenDepth === 0 && bracketDepth === 0) {
        pos += 1;
        while (pos < masked.length && /\s/.test(masked[pos])) pos += 1;
        return pos;
      }
    } else if (ch === "{") {
      braceDepth += 1;
    } else if (ch === "}") {
      if (braceDepth === 0) return start;
      braceDepth -= 1;
    } else if (ch === "(") {
      parenDepth += 1;
    } else if (ch === ")") {
      if (parenDepth === 0) return start;
      parenDepth -= 1;
    } else if (ch === "[") {
      bracketDepth += 1;
    } else if (ch === "]") {
      if (bracketDepth === 0) return start;
      bracketDepth -= 1;
    } else if (ch === ";" && braceDepth === 0 && parenDepth === 0 && bracketDepth === 0) {
      return start;
    }
    pos += 1;
  }
  return start;
}

function findMatchingCloseParen(masked: string, openParen: number): number {
  let depth = 0;
  for (let pos = openParen; pos < masked.length; pos += 1) {
    const ch = masked[pos];
    if (ch === "(") depth += 1;
    else if (ch === ")") {
      depth -= 1;
      if (depth === 0) return pos;
    }
  }
  return -1;
}

function lineNumberAt(source: string, index: number): number {
  let line = 1;
  const end = Math.min(index, source.length);
  for (let i = 0; i < end; i += 1) {
    const ch = source[i];
    if (ch === "\r") {
      line += 1;
      if (i + 1 < end && source[i + 1] === "\n") i += 1;
    } else if (ch === "\n" || ch === "\u2028" || ch === "\u2029") {
      line += 1;
    }
  }
  return line;
}

interface ScopedRpcBinding {
  ident: string;
  method: string | null;
  declOffset: number;
  blockStart: number;
  blockEnd: number;
}

function extractParamIdents(paramSlice: string): string[] {
  const idents: string[] = [];
  let pDepth = 0;
  let bDepth = 0;
  let kDepth = 0;
  let aDepth = 0;
  let segStart = 0;

  const collectSegment = (raw: string): void => {
    const trimmed = raw
      .trim()
      .replace(/^(?:(?:public|private|protected|readonly)\s+)+/, "")
      .replace(/^\.\.\.\s*/, "");
    const m = /^([A-Za-z_$][A-Za-z0-9_$]*)/.exec(trimmed);
    if (m && m[1] !== "this") {
      idents.push(m[1]);
    }
  };

  for (let i = 0; i < paramSlice.length; i += 1) {
    const ch = paramSlice[i];
    if (ch === "(") pDepth += 1;
    else if (ch === ")") pDepth = Math.max(0, pDepth - 1);
    else if (ch === "{") bDepth += 1;
    else if (ch === "}") bDepth = Math.max(0, bDepth - 1);
    else if (ch === "[") kDepth += 1;
    else if (ch === "]") kDepth = Math.max(0, kDepth - 1);
    else if (ch === "<") aDepth += 1;
    else if (ch === ">" && paramSlice[i - 1] !== "=") aDepth = Math.max(0, aDepth - 1);
    else if (ch === "," && pDepth === 0 && bDepth === 0 && kDepth === 0 && aDepth === 0) {
      collectSegment(paramSlice.slice(segStart, i));
      segStart = i + 1;
    }
  }
  collectSegment(paramSlice.slice(segStart));
  return idents;
}

function findExprEnd(masked: string, start: number): number {
  let pDepth = 0;
  let bDepth = 0;
  let kDepth = 0;
  for (let i = start; i < masked.length; i += 1) {
    const ch = masked[i];
    if (ch === "(") pDepth += 1;
    else if (ch === ")") {
      if (pDepth === 0) return i;
      pDepth -= 1;
    } else if (ch === "{") bDepth += 1;
    else if (ch === "}") {
      if (bDepth === 0) return i;
      bDepth -= 1;
    } else if (ch === "[") kDepth += 1;
    else if (ch === "]") {
      if (kDepth === 0) return i;
      kDepth -= 1;
    } else if ((ch === "," || ch === ";") && pDepth === 0 && bDepth === 0 && kDepth === 0) {
      return i;
    }
  }
  return masked.length;
}

function findFunctionBodyBrace(masked: string, afterCloseParen: number): number {
  let pos = afterCloseParen;
  let pDepth = 0;
  let kDepth = 0;
  let aDepth = 0;
  let sawColon = false;
  while (pos < masked.length) {
    const ch = masked[pos];
    if (ch === ":" && pDepth === 0 && kDepth === 0 && aDepth === 0) {
      sawColon = true;
      pos += 1;
      continue;
    }
    if (ch === "{") {
      if (!sawColon) return pos;
      // Inside return type annotation `{ a: string } { ... }`: skip type literal if followed by more type/brace
      let bDepth = 1;
      let endBrace = pos + 1;
      while (endBrace < masked.length && bDepth > 0) {
        if (masked[endBrace] === "{") bDepth += 1;
        else if (masked[endBrace] === "}") bDepth -= 1;
        endBrace += 1;
      }
      let look = endBrace;
      while (look < masked.length && /\s/.test(masked[look])) look += 1;
      if (masked[look] === "{" || masked[look] === "|" || masked[look] === "&" || masked[look] === "[") {
        pos = endBrace;
        continue;
      }
      return pos;
    }
    if (ch === "(") pDepth += 1;
    else if (ch === ")") pDepth = Math.max(0, pDepth - 1);
    else if (ch === "[") kDepth += 1;
    else if (ch === "]") kDepth = Math.max(0, kDepth - 1);
    else if (ch === "<") aDepth += 1;
    else if (ch === ">" && masked[pos - 1] !== "=") aDepth = Math.max(0, aDepth - 1);
    else if (ch === ";" && pDepth === 0 && kDepth === 0 && aDepth === 0) return -1;
    pos += 1;
  }
  return -1;
}

function collectScopedRpcBindings(masked: string, rpcCallRe: RegExp): ScopedRpcBinding[] {
  const blocks: Array<{ start: number; end: number }> = [{ start: 0, end: masked.length }];
  const braceToBlock = new Map<number, number>();
  const stack: number[] = [];
  for (let i = 0; i < masked.length; i += 1) {
    if (masked[i] === "{") {
      const idx = blocks.length;
      blocks.push({ start: i, end: masked.length });
      braceToBlock.set(i, idx);
      stack.push(idx);
    } else if (masked[i] === "}" && stack.length > 0) {
      const idx = stack.pop()!;
      blocks[idx].end = i;
    }
  }

  interface RawDecl {
    ident: string;
    method: string | null;
    declOffset: number;
  }
  const rawDecls: RawDecl[] = [];
  const declRe =
    /\b(?:const|let|var)\s+([A-Za-z_$][A-Za-z0-9_$]*)\s*(?::[^=;\r\n\u2028\u2029]+)?=\s*([^;\r\n\u2028\u2029]+)/g;
  for (const m of masked.matchAll(declRe)) {
    const ident = m[1];
    const rhs = m[2] ?? "";
    const declOffset = m.index ?? 0;
    let rpcMethod: string | null = null;
    if (!/=>|\bfunction\b/.test(rhs)) {
      rpcCallRe.lastIndex = 0;
      const callMatch = rpcCallRe.exec(rhs);
      if (callMatch && !/\bawait\b/.test(rhs.slice(0, callMatch.index))) {
        rpcMethod = callMatch[1] ?? null;
      }
    }
    rawDecls.push({ ident, method: rpcMethod, declOffset });
  }

  const bindings: ScopedRpcBinding[] = [];
  if (rawDecls.length > 0) {
    const activeStack: number[] = [0];
    let dIdx = 0;
    for (let i = 0; i < masked.length && dIdx < rawDecls.length; i += 1) {
      while (dIdx < rawDecls.length && rawDecls[dIdx].declOffset === i) {
        const blk = blocks[activeStack[activeStack.length - 1]];
        const d = rawDecls[dIdx];
        bindings.push({
          ident: d.ident,
          method: d.method,
          declOffset: d.declOffset,
          blockStart: blk.start,
          blockEnd: blk.end,
        });
        dIdx += 1;
      }
      if (masked[i] === "{") {
        const bIdx = braceToBlock.get(i);
        if (bIdx !== undefined) activeStack.push(bIdx);
      } else if (masked[i] === "}" && activeStack.length > 1) {
        activeStack.pop();
      }
    }
  }

  // Function declarations/expressions: bind parameters (`method: null`) to function body block
  const fnRe = /\bfunction\b\s*\*?\s*(?:[A-Za-z_$][A-Za-z0-9_$]*\s*)?/g;
  for (const m of masked.matchAll(fnRe)) {
    const afterFn = (m.index ?? 0) + m[0].length;
    const openParen = skipOptionalTypeArgs(masked, afterFn);
    if (masked[openParen] !== "(") continue;
    const closeParen = findMatchingCloseParen(masked, openParen);
    if (closeParen === -1) continue;
    const bodyBrace = findFunctionBodyBrace(masked, closeParen + 1);
    if (bodyBrace === -1) continue;
    const blkIdx = braceToBlock.get(bodyBrace);
    if (blkIdx === undefined) continue;
    const blk = blocks[blkIdx];
    for (const ident of extractParamIdents(masked.slice(openParen + 1, closeParen))) {
      bindings.push({
        ident,
        method: null,
        declOffset: openParen,
        blockStart: blk.start,
        blockEnd: blk.end,
      });
    }
  }

  // Arrow functions: `ident => ...` and `(...) => ...`
  for (const m of masked.matchAll(/=>/g)) {
    const arrowIdx = m.index ?? 0;
    let bodyPos = arrowIdx + 2;
    while (bodyPos < masked.length && /\s/.test(masked[bodyPos])) bodyPos += 1;
    let scopeStart = arrowIdx;
    let scopeEnd = masked.length;
    if (masked[bodyPos] === "{") {
      const blkIdx = braceToBlock.get(bodyPos);
      if (blkIdx !== undefined) {
        scopeStart = blocks[blkIdx].start;
        scopeEnd = blocks[blkIdx].end;
      }
    } else {
      scopeEnd = findExprEnd(masked, bodyPos);
    }

    let left = arrowIdx - 1;
    while (left >= 0 && /\s/.test(masked[left])) left -= 1;
    if (left >= 0 && /[A-Za-z0-9_$]/.test(masked[left])) {
      let idStart = left;
      while (idStart > 0 && /[A-Za-z0-9_$]/.test(masked[idStart - 1])) idStart -= 1;
      const ident = masked.slice(idStart, left + 1);
      if (JS_IDENT_RE.test(ident) && ident !== "async") {
        bindings.push({
          ident,
          method: null,
          declOffset: idStart,
          blockStart: idStart,
          blockEnd: scopeEnd,
        });
        continue;
      }
    }
    // Walk left past optional return type annotation to find `)` of `(params)`
    let closeParen = -1;
    let scan = left;
    let bDepth = 0;
    let kDepth = 0;
    let aDepth = 0;
    while (scan >= 0) {
      const ch = masked[scan];
      if (ch === ")" && bDepth === 0 && kDepth === 0 && aDepth === 0) {
        closeParen = scan;
        break;
      }
      if (ch === "}") bDepth += 1;
      else if (ch === "{") {
        if (bDepth === 0) break;
        bDepth -= 1;
      } else if (ch === "]") kDepth += 1;
      else if (ch === "[") {
        if (kDepth === 0) break;
        kDepth -= 1;
      } else if (ch === ">" && masked[scan - 1] !== "=") aDepth += 1;
      else if (ch === "<") {
        if (aDepth === 0) break;
        aDepth -= 1;
      } else if ((ch === ";" || ch === ",") && bDepth === 0 && kDepth === 0 && aDepth === 0) {
        break;
      }
      scan -= 1;
    }
    if (closeParen !== -1) {
      let depth = 0;
      let openParen = -1;
      for (let k = closeParen; k >= 0; k -= 1) {
        if (masked[k] === ")") depth += 1;
        else if (masked[k] === "(") {
          depth -= 1;
          if (depth === 0) {
            openParen = k;
            break;
          }
        }
      }
      if (openParen !== -1) {
        for (const ident of extractParamIdents(masked.slice(openParen + 1, closeParen))) {
          bindings.push({
            ident,
            method: null,
            declOffset: openParen,
            blockStart: Math.min(openParen, scopeStart),
            blockEnd: scopeEnd,
          });
        }
      }
    }
  }

  return bindings;
}

function splitSingleArrayArg(argSlice: string): string[] | null {
  let start = 0;
  let end = argSlice.length - 1;
  while (start <= end && /\s/.test(argSlice[start])) start += 1;
  while (end >= start && /\s/.test(argSlice[end])) end -= 1;
  if (start > end || argSlice[start] !== "[" || argSlice[end] !== "]") return null;

  let pDepth = 0;
  let bDepth = 0;
  let kDepth = 0;
  const elems: string[] = [];
  let elemStart = start + 1;
  for (let i = start; i <= end; i += 1) {
    const ch = argSlice[i];
    if (ch === "[") {
      kDepth += 1;
    } else if (ch === "]") {
      kDepth -= 1;
      if (kDepth === 0 && i < end) {
        // `[...]` closed before end of argument list (e.g. `[...].map(...)` or `[a], opts`)
        return null;
      }
    } else if (ch === "(") {
      pDepth += 1;
    } else if (ch === ")") {
      pDepth = Math.max(0, pDepth - 1);
    } else if (ch === "{") {
      bDepth += 1;
    } else if (ch === "}") {
      bDepth = Math.max(0, bDepth - 1);
    } else if (ch === "," && kDepth === 1 && pDepth === 0 && bDepth === 0) {
      const seg = argSlice.slice(elemStart, i).trim();
      if (seg.length > 0) elems.push(seg);
      elemStart = i + 1;
    }
  }
  const tail = argSlice.slice(elemStart, end).trim();
  if (tail.length > 0) elems.push(tail);
  return elems;
}

const STANDALONE_IDENT_RE = /(?<!(?:\?\.|\.)\s*)\b([A-Za-z_$][A-Za-z0-9_$]*)\b/g;
const AWAITED_RECEIVER_SUFFIX_RE =
  /\bawait\s*(?:\(\s*)*(?:(?:this|[A-Za-z_$][A-Za-z0-9_$]*)\s*(?:\([^()]*\)\s*)?(?:\?\.|\.)\s*)*(?:(?:this|[A-Za-z_$][A-Za-z0-9_$]*)\s*(?:\([^()]*\)\s*)?)?$/;

function resolveRpcAliasInSlice(
  slice: string,
  spanStart: number,
  scopedBindings: readonly ScopedRpcBinding[]
): string | null {
  if (scopedBindings.length === 0) return null;
  for (const idMatch of slice.matchAll(STANDALONE_IDENT_RE)) {
    const ident = idMatch[1];
    let best: ScopedRpcBinding | null = null;
    for (const b of scopedBindings) {
      if (
        b.ident === ident &&
        b.declOffset < spanStart &&
        b.blockStart <= spanStart &&
        spanStart <= b.blockEnd
      ) {
        if (
          !best ||
          b.blockEnd - b.blockStart < best.blockEnd - best.blockStart ||
          (b.blockEnd - b.blockStart === best.blockEnd - best.blockStart &&
            b.declOffset > best.declOffset)
        ) {
          best = b;
        }
      }
    }
    if (best?.method) return best.method;
  }
  return null;
}

function findCombinatorBurstMethod(
  argSlice: string,
  spanStart: number,
  rpcCallRe: RegExp,
  scopedBindings: readonly ScopedRpcBinding[],
  fallbackMethod: string
): string | null {
  const arrayElems = splitSingleArrayArg(argSlice);
  if (arrayElems === null) {
    rpcCallRe.lastIndex = 0;
    const directHit = rpcCallRe.exec(argSlice);
    if (directHit) return directHit[1] ?? fallbackMethod;
    return resolveRpcAliasInSlice(argSlice, spanStart, scopedBindings);
  }

  let inFlight = 0;
  let firstMethod: string | null = null;
  for (const elem of arrayElems) {
    const aliasHit = resolveRpcAliasInSlice(elem, spanStart, scopedBindings);
    if (aliasHit) return firstMethod ?? aliasHit;

    const isSpread = elem.startsWith("...");
    rpcCallRe.lastIndex = 0;
    const matches = [...elem.matchAll(rpcCallRe)];
    for (const m of matches) {
      const method = m[1] ?? fallbackMethod;
      if (!firstMethod) firstMethod = method;
      const prefix = elem.slice(0, m.index ?? 0);
      if (isSpread || /=>|\bfunction\b/.test(prefix)) {
        return firstMethod;
      }
      if (matches.length === 1 && AWAITED_RECEIVER_SUFFIX_RE.test(prefix)) {
        if (inFlight + 1 >= 2) return firstMethod;
      } else {
        inFlight += 1;
        if (inFlight >= 2) return firstMethod;
      }
    }
  }
  return null;
}

/**
 * Static source guard detecting unserialized parallel `Promise.all` / `Promise.allSettled`
 * bursts that invoke `.callTool(`, `.callServerTool(`, or `.callServerToolWithMetrics(`
 * concurrently instead of routing through a `maxInFlight = 1` single-flight queue.
 */
export function checkRpcSerialization(
  source: string,
  options: RpcSerializationOptions = {}
): RpcSerializationResult {
  if (typeof source !== "string") {
    return {
      ok: false,
      violations: [],
      errors: ["Invalid RPC serialization source: expected a string."],
    };
  }

  const methodList = [...(options.methods ?? DEFAULT_RPC_METHODS)];
  if (methodList.length === 0) {
    return {
      ok: false,
      violations: [],
      errors: ["Invalid RPC serialization options.methods: expected at least one method identifier."],
    };
  }
  for (const name of methodList) {
    if (typeof name !== "string" || !JS_IDENT_RE.test(name)) {
      return {
        ok: false,
        violations: [],
        errors: [`Invalid RPC method identifier "${String(name)}" in options.methods.`],
      };
    }
  }

  const labelPrefix = options.fileName ? `${options.fileName}:` : "line ";
  const masked = maskJsNonCode(source);

  interface PromiseCombinatorSpan {
    combinator: "Promise.all" | "Promise.allSettled";
    start: number;
    openParen: number;
    closeParen: number;
    children: number[];
  }

  const spans: PromiseCombinatorSpan[] = [];
  const spanStack: number[] = [];
  const combinatorRe = /\bPromise\s*\.\s*(allSettled|all)\b/g;
  for (const m of masked.matchAll(combinatorRe)) {
    const start = m.index ?? 0;
    const afterName = start + m[0].length;
    const openParen = skipOptionalTypeArgs(masked, afterName);
    if (masked[openParen] !== "(") continue;
    const closeParen = findMatchingCloseParen(masked, openParen);
    if (closeParen === -1) continue;
    while (spanStack.length > 0 && spans[spanStack[spanStack.length - 1]].closeParen < start) {
      spanStack.pop();
    }
    const idx = spans.length;
    spans.push({
      combinator: m[1] === "allSettled" ? "Promise.allSettled" : "Promise.all",
      start,
      openParen,
      closeParen,
      children: [],
    });
    if (spanStack.length > 0) {
      spans[spanStack[spanStack.length - 1]].children.push(idx);
    }
    spanStack.push(idx);
  }

  if (spans.length === 0) {
    return { ok: true, violations: [], errors: [] };
  }

  const methodAlt = methodList.map(escapeRegExp).join("|");
  const rpcCallRe = new RegExp(
    `(?<!\\bfunction\\s+)(?:(?:\\?\\.|\\.)\\s*|\\b)(${methodAlt})\\s*(?:<[^;{}()]*>\\s*)?\\(`,
    "g"
  );
  const scopedBindings = collectScopedRpcBindings(masked, rpcCallRe);

  const violations: RpcBurstViolation[] = [];
  const errors: string[] = [];

  for (let idx = 0; idx < spans.length; idx += 1) {
    const span = spans[idx];
    // Mask direct child Promise.all / Promise.allSettled spans in O(children) so nested bursts report at their innermost site.
    const chars = masked.slice(span.openParen + 1, span.closeParen).split("");
    for (const childIdx of span.children) {
      const inner = spans[childIdx];
      const relStart = inner.start - (span.openParen + 1);
      const relEnd = Math.min(chars.length, inner.closeParen + 1 - (span.openParen + 1));
      for (let k = Math.max(0, relStart); k < relEnd; k += 1) chars[k] = " ";
    }
    const argSlice = chars.join("");

    const hitMethod = findCombinatorBurstMethod(
      argSlice,
      span.start,
      rpcCallRe,
      scopedBindings,
      methodList[0]
    );

    if (hitMethod) {
      const line = lineNumberAt(source, span.start);
      const snippet = previewText(source.slice(span.start, Math.min(span.closeParen + 1, span.start + 120)), 72);
      violations.push({
        line,
        combinator: span.combinator,
        method: hitMethod,
        snippet,
      });
      errors.push(
        `Unserialized parallel RPC burst at ${labelPrefix}${line}: ${span.combinator}(...) invokes ${hitMethod}() concurrently ("${snippet}") — serialize host tool calls through a maxInFlight = 1 queue instead.`
      );
    }
  }

  return { ok: errors.length === 0, violations, errors };
}

/**
 * Throws an Error if `source` contains unserialized parallel `Promise.all` / `Promise.allSettled` RPC bursts.
 */
export function assertRpcSerialization(
  source: string,
  options: RpcSerializationOptions = {}
): RpcSerializationResult {
  const report = checkRpcSerialization(source, options);
  if (!report.ok) {
    throw new Error(`RPC serialization gate failed:\n- ${report.errors.join("\n- ")}`);
  }
  return report;
}

// CLI entrypoint: `node panel/guard.ts <panel.html> [--max-bytes 10485760] [--allow-empty-app-root] [--forbid-parallel-rpc]`
const isMain =
  typeof process !== "undefined" &&
  Boolean(process.argv[1]) &&
  path.resolve(process.argv[1]) === path.resolve(fileURLToPath(import.meta.url));

if (isMain) {
  const args = process.argv.slice(2);
  let filePath: string | null = null;
  let maxBytes = DEFAULT_MAX_BYTES;
  let allowEmptyAppRoot = false;
  let forbidParallelRpcBursts = false;
  for (let i = 0; i < args.length; i += 1) {
    if (args[i] === "--max-bytes") {
      if (!args[i + 1]) {
        console.error("Error: --max-bytes requires a positive integer value");
        process.exit(2);
      }
      const parsed = Number(args[i + 1]);
      if (!Number.isInteger(parsed) || parsed <= 0) {
        console.error(`Error: invalid --max-bytes value: ${args[i + 1]}`);
        process.exit(2);
      }
      maxBytes = parsed;
      i += 1;
    } else if (args[i] === "--allow-empty-app-root") {
      allowEmptyAppRoot = true;
    } else if (args[i] === "--forbid-parallel-rpc") {
      forbidParallelRpcBursts = true;
    } else if (args[i].startsWith("-")) {
      console.error(`Error: unknown option: ${args[i]}`);
      process.exit(2);
    } else {
      if (filePath !== null) {
        console.error(`Error: unexpected extra argument: ${args[i]}`);
        process.exit(2);
      }
      filePath = args[i];
    }
  }
  if (!filePath) {
    console.error("Usage: node panel/guard.ts <panel.html> [--max-bytes 10485760] [--allow-empty-app-root] [--forbid-parallel-rpc]");
    process.exit(2);
  }
  const html = fs.readFileSync(filePath, "utf8");
  const report = checkPanelInvariants(html, { maxBytes, allowEmptyAppRoot, forbidParallelRpcBursts });
  for (const w of report.warnings) console.warn(`[warn] ${w}`);
  if (!report.ok) {
    console.error(`FAIL ${filePath} (${report.bytes} B):`);
    for (const e of report.errors) console.error(`  - ${e}`);
    process.exit(1);
  }
  console.log(`PASS ${filePath} (${report.bytes} B <= ${maxBytes} B)`);
}
