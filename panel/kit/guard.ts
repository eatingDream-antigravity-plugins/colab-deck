#!/usr/bin/env node
// Shared Panel QA Gate enforcing Lucid Indigo tokens, CSP/size bounds,
// single-flight RPC serialization, and i18n parity via a single-pass scanner pipeline.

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

export const FAMILY_TOKENS = Object.freeze([
  "--bg", "--s1", "--s2", "--s3", "--s0", "--t1", "--t2", "--t3",
  "--ln", "--l2", "--ls", "--sh", "--ac", "--ah", "--as", "--ab",
  "--cb", "--ct", "--ok", "--wn", "--er", "--in",
] as const);

export const DEFAULT_RPC_METHODS = Object.freeze([
  "callTool", "callServerTool", "callServerToolWithMetrics",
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
export interface EnNoCjkOptions { allowKeys?: Iterable<string>; }

const CJK_RE = /[\u4E00-\u9FFF\u3400-\u4DBF\uF900-\uFAFF\u3000-\u303F\uFF00-\uFFEF]/g;
const PLACEHOLDER_RE = /\{([a-zA-Z0-9_.-]+)\}/g;
const SVG_NS_LOWER = "http://www.w3.org/2000/svg";
const HOST_BG_VAR_RE = /\bbackground(?:-color)?\s*:\s*[^"';>{}]*var\(\s*--color-background-primary\b/i;
const INNER_OUTER_HINT = /(?:inner|outer)html/i;
const INNER_OUTER_ASSIGN =
  /(?:\.(?:innerHTML|outerHTML)|\[\s*["'`](?:innerHTML|outerHTML)["'`]\s*\])\s*\+?=/i;
const HTML_SINK_NAMES = "insertAdjacentHTML|write|writeln|createContextualFragment|parseFromString";
const HTML_SINK_HINT = /(?:insertadjacenthtml|createcontextualfragment|parsefromstring|\bwriteln?\b)/i;
const HTML_SINK_CALL = new RegExp(
  `(?:\\.(?:${HTML_SINK_NAMES})|\\[\\s*["'\`](?:${HTML_SINK_NAMES})["'\`]\\s*\\])\\s*\\(`,
  "i"
);

function redactUrl(rawUrl: string): string {
  try {
    const u = new URL(rawUrl.startsWith("//") ? `https:${rawUrl}` : rawUrl);
    return `${u.protocol}//${u.host}${u.pathname}`;
  } catch {
    return rawUrl.split(/[?#]/)[0].replace(/\/\/[^/@]+@/, "//[redacted]@");
  }
}

function extractAttr(tag: string, name: string): string | null {
  const re = new RegExp(`(?:^|\\s)${name}\\s*=\\s*(?:"([^"]*)"|'([^']*)'|([^\\s"'=<>\`]+))`, "i");
  const m = re.exec(tag);
  return m ? (m[1] ?? m[2] ?? m[3] ?? "") : null;
}

function validateInlineScriptSyntax(jsBody: string, isModule: boolean): string | null {
  if (!isModule) {
    try {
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
    const e = err as { stderr?: Buffer | string; message?: string };
    const lines = String(e.stderr || e.message || err)
      .trim()
      .split(/\r?\n/)
      .map((l) => l.trim())
      .filter(Boolean);
    return lines.find((l) => /^SyntaxError:/i.test(l)) ?? lines[0] ?? "Invalid ES module syntax";
  }
}

interface HtmlScan {
  htmlTag: string;
  bodyTag: string;
  hasHeadCsp: boolean;
  metaSchemes: string[];
  styles: string[];
  scripts: Array<{ openTag: string; body: string }>;
  unclosedTags: string[];
  hasBootFrame: boolean;
  hasPrefersColorScheme: boolean;
  hasBunCss: boolean;
}

const isAsciiAlpha = (c: number): boolean => (c >= 65 && c <= 90) || (c >= 97 && c <= 122);

function findTagEnd(html: string, start: number): number {
  let quote = 0;
  for (let i = start; i < html.length; i += 1) {
    const c = html.charCodeAt(i);
    if (quote !== 0) {
      if (c === quote) quote = 0;
    } else if (c === 34 || c === 39) quote = c;
    else if (c === 62) return i;
  }
  return -1;
}

function scanHtml(html: string): HtmlScan {
  const res: HtmlScan = {
    htmlTag: "",
    bodyTag: "",
    hasHeadCsp: false,
    metaSchemes: [],
    styles: [],
    scripts: [],
    unclosedTags: [],
    hasBootFrame: false,
    hasPrefersColorScheme: false,
    hasBunCss: false,
  };
  let pos = 0;
  let inHead = false;
  let inBody = false;
  let beforeScript = true;
  let appDepth = 0;
  let sawBoot = false;
  let appInner = false;

  const checkText = (chunk: string): void => {
    if (!chunk) return;
    if (!res.hasPrefersColorScheme && /prefers-color-scheme/i.test(chunk)) {
      res.hasPrefersColorScheme = true;
    }
    if (!res.hasBunCss && /--buncss-/i.test(chunk)) res.hasBunCss = true;
  };
  const hasBootClass = (tag: string): boolean => {
    const cls = extractAttr(tag, "class");
    return Boolean(cls && cls.split(/\s+/).includes("boot-frame"));
  };

  while (pos < html.length) {
    const lt = html.indexOf("<", pos);
    if (lt === -1) {
      const tail = html.slice(pos);
      if (appDepth > 0 && tail.trim().length > 0) appInner = true;
      checkText(tail);
      break;
    }
    if (lt > pos) {
      const text = html.slice(pos, lt);
      if (appDepth > 0 && text.trim().length > 0) appInner = true;
      checkText(text);
    }
    if (html.startsWith("<!--", lt)) {
      const end = html.indexOf("-->", lt + 4);
      pos = end === -1 ? html.length : end + 3;
      continue;
    }
    const nextC = lt + 1 < html.length ? html.charCodeAt(lt + 1) : 0;
    if (nextC === 33 || nextC === 63) {
      // Declaration (<!DOCTYPE ...>) or processing instruction (<?...?>): scan to '>' directly.
      const gt = html.indexOf(">", lt + 2);
      if (gt === -1) {
        checkText(html.slice(lt));
        break;
      }
      checkText(html.slice(lt, gt + 1));
      pos = gt + 1;
      continue;
    }
    const isMarkupOpen =
      isAsciiAlpha(nextC) ||
      (nextC === 47 && lt + 2 < html.length && isAsciiAlpha(html.charCodeAt(lt + 2)));
    if (!isMarkupOpen) {
      // Bare '<' in text (e.g. "RTT < 5ms" or "1 < 2") per WHATWG HTML5 §13.2.5.6.
      if (appDepth > 0) appInner = true;
      pos = lt + 1;
      continue;
    }
    const gt = findTagEnd(html, lt + 1);
    if (gt === -1) {
      checkText(html.slice(lt));
      break;
    }
    const tag = html.slice(lt, gt + 1);
    checkText(tag);
    pos = gt + 1;

    const nm = /^<(\/?)([a-z][a-z0-9-]*)/i.exec(tag);
    if (!nm) continue;
    const isClose = nm[1] === "/";
    const name = nm[2].toLowerCase();
    const selfClose = tag.endsWith("/>");

    if ((name === "script" || name === "style") && !isClose) {
      if (name === "script") {
        beforeScript = false;
        appDepth = 0;
      }
      const closeRe = name === "script" ? /<\/script\s*>/gi : /<\/style\s*>/gi;
      closeRe.lastIndex = pos;
      const cm = closeRe.exec(html);
      if (cm) {
        const body = html.slice(pos, cm.index);
        checkText(body);
        if (name === "script") res.scripts.push({ openTag: tag, body });
        else res.styles.push(body);
        pos = cm.index + cm[0].length;
      } else {
        const body = html.slice(pos);
        checkText(body);
        if (name === "script") res.scripts.push({ openTag: tag, body });
        else res.styles.push(body);
        res.unclosedTags.push(name);
        pos = html.length;
      }
      continue;
    }

    if (name === "html" && !isClose && !res.htmlTag) res.htmlTag = tag;
    else if (name === "head") inHead = !isClose;
    else if (name === "body") {
      if (!isClose) {
        inHead = false;
        if (!res.bodyTag) res.bodyTag = tag;
      }
      inBody = !isClose;
      if (isClose) appDepth = 0;
    } else if (name === "meta" && !isClose) {
      if (inHead && !res.hasHeadCsp) {
        const he = extractAttr(tag, "http-equiv");
        const ct = he?.toLowerCase() === "content-security-policy" ? extractAttr(tag, "content") : null;
        if (ct && /(?:^|;)\s*default-src\s+'none'\s*(?:;|$)/i.test(ct)) res.hasHeadCsp = true;
      }
      if (extractAttr(tag, "name")?.toLowerCase() === "color-scheme") {
        const ct = extractAttr(tag, "content");
        if (ct !== null) res.metaSchemes.push(ct.toLowerCase());
      }
    }

    if (inBody && beforeScript) {
      if (appDepth > 0) {
        if (isClose && name === "div") {
          if (--appDepth === 0 && sawBoot && appInner) res.hasBootFrame = true;
        } else if (!isClose) {
          appInner = true;
          if (name === "div" && !selfClose) appDepth += 1;
          if (hasBootClass(tag)) sawBoot = true;
        }
      } else if (!isClose && name === "div" && !selfClose && extractAttr(tag, "id")?.toLowerCase() === "app") {
        appDepth = 1;
        appInner = false;
        sawBoot = hasBootClass(tag);
      }
    }
  }
  if (appDepth > 0 && sawBoot && appInner) res.hasBootFrame = true;
  return res;
}

function stripLeadingCssStatements(raw: string): string {
  if (!raw.includes(";")) return raw;
  let quote = 0;
  let paren = 0;
  let bracket = 0;
  let lastSemi = -1;
  for (let i = 0; i < raw.length; i += 1) {
    const c = raw.charCodeAt(i);
    if (quote !== 0) {
      if (c === 92) i += 1;
      else if (c === quote) quote = 0;
    } else if (c === 34 || c === 39) quote = c;
    else if (c === 40) paren += 1;
    else if (c === 41 && paren > 0) paren -= 1;
    else if (c === 91) bracket += 1;
    else if (c === 93 && bracket > 0) bracket -= 1;
    else if (c === 59 && paren === 0 && bracket === 0) lastSemi = i;
  }
  return lastSemi === -1 ? raw : raw.slice(lastSemi + 1);
}

function analyzeCss(styles: readonly string[], errors: string[]): boolean {
  const css = styles.join("\n").replace(/\/\*[\s\S]*?\*\//g, "");
  let hostBg = false;
  let hasDark = false;
  let hasLight = false;
  const darkVars = new Map<string, string>();
  const lightVars = new Map<string, string>();

  const collect = (body: string, map: Map<string, string>): void => {
    for (const part of body.split(";")) {
      const idx = part.indexOf(":");
      if (idx === -1) continue;
      const k = part.slice(0, idx).trim().toLowerCase();
      if (k.startsWith("--")) map.set(k, part.slice(idx + 1).trim());
    }
  };

  const scanBlocks = (src: string, allowRootTokens: boolean): void => {
    for (let i = 0; i < src.length; ) {
      const open = src.indexOf("{", i);
      if (open === -1) break;
      const header = stripLeadingCssStatements(src.slice(i, open)).trim();
      let depth = 1;
      let j = open + 1;
      while (j < src.length && depth > 0) {
        const c = src.charCodeAt(j++);
        if (c === 123) depth += 1;
        else if (c === 125) depth -= 1;
      }
      const bodyEnd = depth === 0 ? j - 1 : j;
      const body = src.slice(open + 1, bodyEnd);
      const block = `${header} {${body}${depth === 0 ? "}" : ""}`;
      i = j;

      if (/^@(?:-webkit-)?keyframes\b/i.test(header)) {
        if (/opacity\s*:\s*(?:0(?:\.0+)?|\.0+)%?(?:\s*!important)?(?:\s*[;}]|$)/i.test(body)) {
          errors.push(`forbidden opacity:0 in @keyframes: ${block.trim().slice(0, 80)}`);
        }
        continue;
      }
      if (header.startsWith("@")) {
        if (body.includes("{")) {
          scanBlocks(body, allowRootTokens && /^@layer\b/i.test(header));
        }
        continue;
      }
      if (!hostBg && /(?:\b(?:html|body)\b|:root\b)/i.test(header) && HOST_BG_VAR_RE.test(body)) {
        hostBg = true;
      }
      if (allowRootTokens) {
        if (/^:root$/i.test(header)) {
          hasDark = true;
          collect(body, darkVars);
        } else if (/^:root\s*\[\s*data-theme\s*=\s*["']?light["']?\s*\]$/i.test(header)) {
          hasLight = true;
          collect(body, lightVars);
        }
      }
    }
  };

  scanBlocks(css, true);

  if (!hasDark) errors.push("missing dark :root token block");
  if (!hasLight) errors.push('missing light :root[data-theme="light"] token block');
  if (hasDark && hasLight) {
    for (const tok of FAMILY_TOKENS) {
      if (!darkVars.has(tok)) errors.push(`missing dark family token: ${tok}`);
      if (!lightVars.has(tok)) errors.push(`missing light family token: ${tok}`);
    }
    const anchors: ReadonlyArray<[Map<string, string>, string, string, string, boolean]> = [
      [darkVars, "--bg", DARK_BG_HEX, "dark theme", true],
      [darkVars, "--ac", DARK_ACCENT_HEX, "dark theme", false],
      [darkVars, "--ok", DARK_OK_HEX, "dark theme", false],
      [lightVars, "--bg", LIGHT_BG_HEX, "light theme", true],
      [lightVars, "--ac", LIGHT_ACCENT_HEX, "light theme", false],
      [lightVars, "--ok", LIGHT_OK_HEX, "light theme", false],
    ];
    for (const [map, tok, hex, label, allowVar] of anchors) {
      const re = new RegExp(allowVar ? `^(?:var\\([^,)]+,\\s*)?${hex}\\b` : `^${hex}\\b`, "i");
      if (!re.test(map.get(tok) ?? "")) errors.push(`${label} ${tok} must be ${hex}`);
    }
  }
  if (!/prefers-reduced-motion\s*:\s*reduce/i.test(css)) {
    errors.push("missing @media (prefers-reduced-motion: reduce) rule");
  }
  return hostBg;
}

function checkUrlsAndSinks(html: string, errors: string[]): void {
  let flags = 0; // bitmask: 1=ext, 2=attr, 4=css, 8=import, 16=quoted
  for (let pos = 0; (pos = html.indexOf("//", pos)) !== -1; pos += 2) {
    const before = html.slice(Math.max(0, pos - 64), pos);
    const scheme = /(?:https?|wss?):$/i.exec(before);
    if (scheme) {
      const rest = /^[^"'\s<>)]+/.exec(html.slice(pos));
      if (rest) {
        const full = `${scheme[0]}${rest[0]}`;
        if (full.toLowerCase() !== SVG_NS_LOWER && !(flags & 1)) {
          flags |= 1;
          errors.push(`forbidden external URL detected: ${redactUrl(full)}`);
        }
      }
      continue;
    }
    const tail = html.slice(pos, Math.min(html.length, pos + 2048));
    if (!(flags & 2) && /\b(?:src|href|action|poster|data)\s*=\s*["']?$/i.test(before)) {
      const u = /^\/\/[^"'\s<>`]+/.exec(tail);
      if (u) {
        flags |= 2;
        errors.push(`forbidden protocol-relative URL detected: ${redactUrl(u[0])}`);
      }
    } else if (!(flags & 4) && /\burl\(\s*["']?$/i.test(before)) {
      const u = /^\/\/[^"'\s)]+/.exec(tail);
      if (u) {
        flags |= 4;
        errors.push(`forbidden protocol-relative CSS url() detected: ${redactUrl(u[0])}`);
      }
    } else if (!(flags & 8) && /@import\s+["']$/i.test(before)) {
      const u = /^\/\/[^"'\s]+/.exec(tail);
      if (u) {
        flags |= 8;
        errors.push(`forbidden protocol-relative @import detected: ${redactUrl(u[0])}`);
      }
    } else if (!(flags & 16) && /["']$/.test(before)) {
      const q = before[before.length - 1];
      const pat = new RegExp(`^(\\/\\/[a-z0-9-]+(?:\\.[a-z0-9-]+)+(?::\\d+)?(?:\\/[^"'\\s<>]*)?)${q}`, "i");
      const u = pat.exec(tail);
      if (u) {
        flags |= 16;
        errors.push(`forbidden protocol-relative URL string detected: ${redactUrl(u[1])}`);
      }
    }
  }
  if (INNER_OUTER_HINT.test(html) && INNER_OUTER_ASSIGN.test(html)) {
    errors.push("forbidden innerHTML/outerHTML assignment detected");
  }
  if (HTML_SINK_HINT.test(html) && HTML_SINK_CALL.test(html)) {
    errors.push(
      "forbidden HTML string injection sink detected " +
        "(insertAdjacentHTML/document.write/createContextualFragment/parseFromString)"
    );
  }
}

export function checkPanelInvariants(
  html: string,
  options: PanelGuardOptions = {}
): PanelGuardResult {
  const maxBytes = options.maxBytes ?? DEFAULT_MAX_BYTES;
  const hardMaxBytes = options.hardMaxBytes ?? HARD_MAX_BYTES;
  const warnBytes = options.warnBytes ?? WARN_BYTES;
  const bootPlaceholder = options.bootPlaceholder ?? null;
  const errors: string[] = [];
  const warnings: string[] = [];

  if (typeof html !== "string" || html.length === 0) {
    return { ok: false, bytes: 0, warnings, errors: ["panel HTML must be a non-empty string"] };
  }
  const bytes = Buffer.byteLength(html, "utf8");
  if (bytes > hardMaxBytes) errors.push(`hard size gate exceeded: ${bytes} B > ${hardMaxBytes} B`);
  else if (bytes > maxBytes) errors.push(`size budget exceeded: ${bytes} B > ${maxBytes} B`);
  if (bytes > warnBytes) warnings.push(`panel size warning: ${bytes} B > ${warnBytes} B`);

  const scan = scanHtml(html);
  if (!scan.hasHeadCsp) errors.push("missing <head> CSP meta directive: default-src 'none'");
  checkUrlsAndSinks(html, errors);

  const htmlTheme = extractAttr(scan.htmlTag, "data-theme");
  const htmlStyle = extractAttr(scan.htmlTag, "style") ?? "";
  const bodyStyle = extractAttr(scan.bodyTag, "style") ?? "";
  if (htmlTheme !== null && htmlTheme !== "dark" && htmlTheme !== "light") {
    errors.push(`invalid data-theme="${htmlTheme}" on <html>: expected "light" or "dark"`);
  } else {
    const isLight = htmlTheme === "light";
    const bgHex = isLight ? LIGHT_BG_HEX : DARK_BG_HEX;
    const scheme = isLight ? "light" : "dark";
    const bgRe = new RegExp(`(?:^|;)\\s*background(?:-color)?\\s*:\\s*${bgHex}(?:\\s*!important)?\\s*(?:;|$)`, "i");
    const csRe = new RegExp(`(?:^|;)\\s*color-scheme\\s*:\\s*${scheme}(?:\\s*!important)?\\s*(?:;|$)`, "i");
    if (!bgRe.test(htmlStyle) || !csRe.test(htmlStyle)) {
      errors.push(
        isLight
          ? 'missing light SSR inline lock on <html data-theme="light"> (background:#F8FAFD;color-scheme:light)'
          : "missing dark-first inline lock on <html> (background:#0B0D12;color-scheme:dark)"
      );
    }
    if (!scan.metaSchemes.includes(scheme)) {
      errors.push(
        isLight
          ? 'missing light-only <meta name="color-scheme" content="light"> for <html data-theme="light">'
          : 'missing dark-only <meta name="color-scheme" content="dark">'
      );
    }
    if (!bgRe.test(bodyStyle)) {
      errors.push(
        isLight
          ? "missing light SSR inline lock on <body> (background:#F8FAFD)"
          : "missing dark-first inline lock on <body> (background:#0B0D12)"
      );
    }
  }

  for (const tag of scan.unclosedTags) {
    errors.push(`unclosed <${tag}> tag detected`);
  }
  if (scan.hasPrefersColorScheme) errors.push("forbidden prefers-color-scheme query found");
  if (options.allowEmptyAppRoot !== true && !scan.hasBootFrame) {
    errors.push(
      'missing Frame-0 .boot-frame shell inside <div id="app"> before <script> — ' +
        'render <div class="boot-frame">...</div> inside #app (or pass allowEmptyAppRoot: true)'
    );
  }
  if (scan.hasBunCss) errors.push("forbidden --buncss-* declaration detected");

  let hostBg = HOST_BG_VAR_RE.test(scan.htmlTag) || HOST_BG_VAR_RE.test(scan.bodyTag);
  if (scan.styles.length === 0) errors.push("missing inline <style> block");
  else if (analyzeCss(scan.styles, errors)) hostBg = true;
  if (hostBg) {
    errors.push(
      "forbidden --color-background-primary on html/body background — use var(--bg) " +
        "so host hydration cannot flash #FFFFFF"
    );
  }

  if (scan.scripts.length !== 1) {
    errors.push(`expected exactly 1 inline <script> tag, found ${scan.scripts.length}`);
  } else {
    const { openTag, body: jsBody } = scan.scripts[0];
    if (/\bsrc\s*=/i.test(openTag)) errors.push("external <script src=...> is forbidden");
    const rawType = extractAttr(openTag, "type");
    let isModule = false;
    if (rawType !== null) {
      if (rawType.toLowerCase() === "module") isModule = true;
      else errors.push(`unsupported <script type="${rawType}">: expected <script> or <script type="module">`);
    }
    if (bootPlaceholder && !openTag.includes(bootPlaceholder) && !jsBody.includes(bootPlaceholder)) {
      errors.push(`missing SSR boot placeholder: ${bootPlaceholder}`);
    }
    if (options.skipJsParse !== true) {
      const syntaxErr = validateInlineScriptSyntax(jsBody, isModule);
      if (syntaxErr) errors.push(`inline <script> syntax error: ${syntaxErr}`);
    }
    if (options.forbidParallelRpcBursts === true) {
      for (const err of checkRpcSerialization(jsBody, { fileName: "inline <script>" }).errors) {
        errors.push(err);
      }
    }
  }
  return { ok: errors.length === 0, bytes, warnings, errors };
}

export function assertPanelInvariants(html: string, options: PanelGuardOptions = {}): PanelGuardResult {
  const r = checkPanelInvariants(html, options);
  if (!r.ok) throw new Error(`Panel invariant gate failed (${r.bytes} B):\n- ${r.errors.join("\n- ")}`);
  return r;
}

function isPlainObject(v: unknown): v is Record<string, unknown> {
  if (!v || typeof v !== "object" || Array.isArray(v)) return false;
  const proto = Object.getPrototypeOf(v);
  return proto === Object.prototype || proto === null;
}

function flattenI18n(input: unknown, locale: string): { entries: Map<string, string>; errors: string[] } {
  const entries = new Map<string, string>();
  const errors: string[] = [];
  if (!(input instanceof Map) && !isPlainObject(input)) {
    errors.push(`Invalid ${locale} translation map: expected a plain { key: string } object or Map.`);
    return { entries, errors };
  }
  const walk = (node: ReadonlyMap<unknown, unknown> | Record<string, unknown>, prefix: string): void => {
    for (const [rawKey, val] of node instanceof Map ? node.entries() : Object.entries(node)) {
      const fullKey = prefix ? `${prefix}.${String(rawKey)}` : String(rawKey);
      if (typeof val === "string") entries.set(fullKey, val);
      else if (val instanceof Map || isPlainObject(val)) walk(val, fullKey);
      else {
        const kind = val === null ? "null" : Array.isArray(val) ? "array" : typeof val;
        errors.push(`Invalid ${locale} value at "${fullKey}": expected string (got ${kind}).`);
      }
    }
  };
  walk(input as ReadonlyMap<unknown, unknown> | Record<string, unknown>, "");
  return { entries, errors };
}

function extractPlaceholders(str: string): Map<string, number> {
  const counts = new Map<string, number>();
  PLACEHOLDER_RE.lastIndex = 0;
  let m: RegExpExecArray | null;
  while ((m = PLACEHOLDER_RE.exec(str)) !== null) {
    const tok = `{${m[1]}}`;
    counts.set(tok, (counts.get(tok) || 0) + 1);
  }
  return counts;
}

const fmtPh = (counts: ReadonlyMap<string, number>): string =>
  counts.size === 0
    ? "none"
    : [...counts.entries()]
        .sort(([a], [b]) => a.localeCompare(b))
        .map(([tok, n]) => (n > 1 ? `${tok} x${n}` : tok))
        .join(", ");

const preview = (str: string, maxLen = 48): string => {
  const compact = str.replace(/\s+/g, " ").trim();
  return compact.length > maxLen ? `${compact.slice(0, maxLen - 3)}...` : compact;
};

export function checkI18nParity(enMap: I18nMap, zhMap: I18nMap): I18nCheckResult {
  const en = flattenI18n(enMap, "en");
  const zh = flattenI18n(zhMap, "zh");
  const errors = [...en.errors, ...zh.errors];

  for (const [key, enVal] of en.entries) {
    const zhVal = zh.entries.get(key);
    if (zhVal === undefined) {
      errors.push(
        `Missing zh translation for key "${key}" (en: "${preview(enVal)}") — ` +
          `add "${key}" to your zh dictionary to restore 1:1 parity.`
      );
      continue;
    }
    const enEmpty = enVal.trim().length === 0;
    const zhEmpty = zhVal.trim().length === 0;
    if (enEmpty !== zhEmpty) {
      const loc = zhEmpty ? "zh" : "en";
      errors.push(`Empty ${loc} translation for key "${key}" (other locale: "${preview(zhEmpty ? enVal : zhVal)}").`);
      continue;
    }
    if (enVal.includes("{") || zhVal.includes("{")) {
      const enPh = extractPlaceholders(enVal);
      const zhPh = extractPlaceholders(zhVal);
      let same = enPh.size === zhPh.size;
      if (same) {
        for (const [k, v] of enPh) {
          if (zhPh.get(k) !== v) {
            same = false;
            break;
          }
        }
      }
      if (!same) {
        errors.push(
          `Placeholder mismatch for i18n key "${key}": en uses [${fmtPh(enPh)}] ` +
            `but zh uses [${fmtPh(zhPh)}] — keep identical {placeholder} tokens in both locales.`
        );
      }
    }
  }
  for (const key of zh.entries.keys()) {
    if (!en.entries.has(key)) {
      errors.push(
        `Extra zh translation key "${key}" missing from en — ` +
          `add "${key}" to your en dictionary or remove the stale zh key.`
      );
    }
  }
  return { ok: errors.length === 0, checkedKeys: en.entries.size, warnings: [], errors };
}

export function assertI18nParity(enMap: I18nMap, zhMap: I18nMap): I18nCheckResult {
  const r = checkI18nParity(enMap, zhMap);
  if (!r.ok) throw new Error(`i18n parity gate failed (${r.checkedKeys} keys):\n- ${r.errors.join("\n- ")}`);
  return r;
}

export function checkEnNoCjk(enMap: I18nMap, options: EnNoCjkOptions = {}): I18nCheckResult {
  const allow = new Set(
    Array.isArray(options.allowKeys) || options.allowKeys instanceof Set ? options.allowKeys : []
  );
  const parsed = flattenI18n(enMap, "en");
  const errors = [...parsed.errors];
  for (const [key, val] of parsed.entries) {
    if (allow.has(key)) continue;
    const matches = val.match(CJK_RE);
    if (matches && matches.length > 0) {
      const chars = [...new Set(matches)].slice(0, 6).join("");
      errors.push(
        `Stray CJK character(s) [${chars}] in EN copy for key "${key}": "${preview(val)}" — ` +
          `replace with English copy (or pass "${key}" in options.allowKeys if intentionally localized).`
      );
    }
  }
  return { ok: errors.length === 0, checkedKeys: parsed.entries.size, warnings: [], errors };
}

export function assertEnNoCjk(enMap: I18nMap, options: EnNoCjkOptions = {}): I18nCheckResult {
  const r = checkEnNoCjk(enMap, options);
  if (!r.ok) throw new Error(`EN no-CJK gate failed (${r.checkedKeys} keys):\n- ${r.errors.join("\n- ")}`);
  return r;
}

// --- Zero-Copy Typed-Array Lexer & Scoped Parallel-RPC Burst Guard ---

const JS_IDENT_RE = /^[A-Za-z_$][A-Za-z0-9_$]*$/;
const CTRL_KW = new Set(["if", "while", "for", "with", "catch"]);
const REGEX_KW = new Set([
  "return", "throw", "case", "in", "of", "typeof", "void", "delete", "await", "yield", "else", "do",
]);
const STANDALONE_IDENT_RE = /(?<!(?:\?\.|\.)\s*)\b([A-Za-z_$][A-Za-z0-9_$]*)\b/g;
const AWAITED_RECV_RE =
  /\bawait\s*(?:\(\s*)*(?:(?:this|[A-Za-z_$][A-Za-z0-9_$]*)\s*(?:\([^()]*\)\s*)?(?:\?\.|\.)\s*)*(?:(?:this|[A-Za-z_$][A-Za-z0-9_$]*)\s*(?:\([^()]*\)\s*)?)?$/;

const PK_OTHER = 0;
const PK_REGEX = 1;
const PK_CTRL = 2;
const PK_DOT = 3;

const isLineTerm = (c: number): boolean => c === 10 || c === 13 || c === 0x2028 || c === 0x2029;
const isIdStart = (c: number): boolean =>
  (c >= 65 && c <= 90) || (c >= 97 && c <= 122) || c === 95 || c === 36;
const isIdCont = (c: number): boolean => isIdStart(c) || (c >= 48 && c <= 57);
const isWs = (c: number): boolean => c === 32 || c === 9 || c === 10 || c === 13 || c === 12 || c === 11;

interface LexOut {
  masked: string;
  blocks: Array<{ start: number; end: number }>;
  braceToBlock: Map<number, number>;
  sawPromise: boolean;
}

/**
 * In-place typed-array JS/TS masker & brace-block collector.
 * Uses Latin-1 Buffer for pure-ASCII inputs (1 B/char) and UTF-16LE Uint16Array otherwise,
 * avoiding thousands of intermediate string slice allocations.
 */
function lexJsMaskAndBlocks(source: string): LexOut {
  const n = source.length;
  const isAscii = Buffer.byteLength(source, "utf8") === n;
  const buf = Buffer.from(source, isAscii ? "latin1" : "utf16le");
  const arr: Uint8Array | Uint16Array = isAscii
    ? buf
    : new Uint16Array(buf.buffer, buf.byteOffset, n);

  const blocks: Array<{ start: number; end: number }> = [{ start: 0, end: n }];
  const braceToBlock = new Map<number, number>();
  const blockStack: number[] = [0];
  const tplDepths: number[] = [];
  const parenStack: boolean[] = [];
  let braceDepth = 0;
  let prevKind = PK_REGEX;
  let sawPromise = false;
  let i = 0;

  const maskChar = (idx: number): void => {
    if (!isLineTerm(arr[idx])) arr[idx] = 32;
  };

  const scanTemplate = (): void => {
    while (i < n) {
      const c = arr[i];
      if (c === 92) {
        maskChar(i++);
        if (i < n) maskChar(i++);
        continue;
      }
      if (c === 36 && i + 1 < n && arr[i + 1] === 123) {
        arr[i++] = 32;
        arr[i++] = 32;
        tplDepths.push(braceDepth++);
        prevKind = PK_REGEX;
        return;
      }
      maskChar(i++);
      if (c === 96) {
        prevKind = PK_OTHER;
        return;
      }
    }
  };

  while (i < n) {
    const c = arr[i];
    if (c === 47) {
      const next = i + 1 < n ? arr[i + 1] : 0;
      if (next === 47) {
        arr[i++] = 32;
        arr[i++] = 32;
        while (i < n && !isLineTerm(arr[i])) arr[i++] = 32;
        continue;
      }
      if (next === 42) {
        arr[i++] = 32;
        arr[i++] = 32;
        while (i < n) {
          if (arr[i] === 42 && i + 1 < n && arr[i + 1] === 47) {
            arr[i++] = 32;
            arr[i++] = 32;
            break;
          }
          maskChar(i++);
        }
        continue;
      }
      if (prevKind === PK_REGEX) {
        let j = i + 1;
        let inClass = false;
        let closed = false;
        while (j < n) {
          const rc = arr[j];
          if (isLineTerm(rc)) break;
          if (rc === 92) { j += 2; continue; }
          if (rc === 91) inClass = true;
          else if (rc === 93) inClass = false;
          else if (rc === 47 && !inClass) {
            closed = true;
            j += 1;
            while (j < n && ((arr[j] >= 65 && arr[j] <= 90) || (arr[j] >= 97 && arr[j] <= 122))) j += 1;
            break;
          }
          j += 1;
        }
        if (closed) {
          for (let k = i; k < j; k += 1) maskChar(k);
          prevKind = PK_OTHER;
          i = j;
          continue;
        }
      }
      prevKind = PK_REGEX;
      i += 1;
      continue;
    }
    if (c === 39 || c === 34) {
      arr[i++] = 32;
      while (i < n) {
        const sc = arr[i];
        if (sc === 92) {
          maskChar(i++);
          if (i < n) maskChar(i++);
          continue;
        }
        maskChar(i++);
        if (sc === c || isLineTerm(sc)) break;
      }
      prevKind = PK_OTHER;
      continue;
    }
    if (c === 96) {
      arr[i++] = 32;
      scanTemplate();
      continue;
    }
    if (isIdStart(c)) {
      let j = i + 1;
      while (j < n && isIdCont(arr[j])) j += 1;
      const len = j - i;
      if (len === 7 && c === 80 && source.startsWith("Promise", i)) sawPromise = true;
      if (prevKind === PK_DOT || len < 2 || len > 6) {
        prevKind = PK_OTHER;
      } else {
        const kw = source.slice(i, j);
        prevKind = CTRL_KW.has(kw) ? PK_CTRL : REGEX_KW.has(kw) ? PK_REGEX : PK_OTHER;
      }
      i = j;
      continue;
    }
    if (c >= 48 && c <= 57) {
      let j = i + 1;
      while (j < n && (isIdCont(arr[j]) || arr[j] === 46)) j += 1;
      prevKind = PK_OTHER;
      i = j;
      continue;
    }
    if (c === 40) {
      parenStack.push(prevKind === PK_CTRL);
      prevKind = PK_REGEX;
      i += 1;
      continue;
    }
    if (c === 41) {
      prevKind = parenStack.pop() === true ? PK_REGEX : PK_OTHER;
      i += 1;
      continue;
    }
    if (c === 123) {
      const idx = blocks.length;
      blocks.push({ start: i, end: n });
      braceToBlock.set(i, idx);
      blockStack.push(idx);
      braceDepth += 1;
      prevKind = PK_REGEX;
      i += 1;
      continue;
    }
    if (c === 125) {
      if (tplDepths.length > 0 && braceDepth - 1 === tplDepths[tplDepths.length - 1]) {
        tplDepths.pop();
        braceDepth -= 1;
        arr[i++] = 32;
        scanTemplate();
        continue;
      }
      if (blockStack.length > 1) blocks[blockStack.pop()!].end = i;
      braceDepth = Math.max(0, braceDepth - 1);
      prevKind = PK_OTHER;
      i += 1;
      continue;
    }
    if (!isWs(c) && !isLineTerm(c)) {
      const next = i + 1 < n ? arr[i + 1] : 0;
      if ((c === 43 && next === 43) || (c === 45 && next === 45)) {
        prevKind = PK_OTHER;
        i += 2;
        continue;
      }
      prevKind = c === 46 ? PK_DOT : c === 93 ? PK_OTHER : PK_REGEX;
    }
    i += 1;
  }

  return { masked: buf.toString(isAscii ? "latin1" : "utf16le"), blocks, braceToBlock, sawPromise };
}

function findMatchingClose(s: string, openPos: number, openCode: number, closeCode: number): number {
  let d = 0;
  for (let i = openPos; i < s.length; i += 1) {
    const c = s.charCodeAt(i);
    if (c === openCode) d += 1;
    else if (c === closeCode && --d === 0) return i;
  }
  return -1;
}

function skipTypeArgs(masked: string, start: number): number {
  let pos = start;
  while (pos < masked.length && isWs(masked.charCodeAt(pos))) pos += 1;
  if (masked.charCodeAt(pos) !== 60) return pos;
  for (let a = 0, b = 0, p = 0, k = 0; pos < masked.length; pos += 1) {
    const c = masked.charCodeAt(pos);
    if (c === 60) a += 1;
    else if (c === 62 && masked.charCodeAt(pos - 1) !== 61) {
      if (--a === 0 && b === 0 && p === 0 && k === 0) {
        pos += 1;
        while (pos < masked.length && isWs(masked.charCodeAt(pos))) pos += 1;
        return pos;
      }
    } else if (c === 123) b += 1;
    else if (c === 125) { if (b-- === 0) return start; }
    else if (c === 40) p += 1;
    else if (c === 41) { if (p-- === 0) return start; }
    else if (c === 91) k += 1;
    else if (c === 93) { if (k-- === 0) return start; }
    else if (c === 59 && b === 0 && p === 0 && k === 0) return start;
  }
  return start;
}

function splitTopCommas(slice: string, angles: boolean): string[] {
  const parts: string[] = [];
  let seg = 0;
  for (let i = 0, p = 0, b = 0, k = 0, a = 0; i < slice.length; i += 1) {
    const c = slice.charCodeAt(i);
    if (c === 40) p += 1;
    else if (c === 41) p = Math.max(0, p - 1);
    else if (c === 123) b += 1;
    else if (c === 125) b = Math.max(0, b - 1);
    else if (c === 91) k += 1;
    else if (c === 93) k = Math.max(0, k - 1);
    else if (angles && c === 60) a += 1;
    else if (angles && c === 62 && slice.charCodeAt(i - 1) !== 61) a = Math.max(0, a - 1);
    else if (c === 44 && p === 0 && b === 0 && k === 0 && a === 0) {
      parts.push(slice.slice(seg, i));
      seg = i + 1;
    }
  }
  parts.push(slice.slice(seg));
  return parts;
}

function paramIdents(paramSlice: string): string[] {
  const out: string[] = [];
  for (const raw of splitTopCommas(paramSlice, true)) {
    const s = raw.trim().replace(/^(?:(?:public|private|protected|readonly)\s+)+/, "").replace(/^\.\.\.\s*/, "");
    const m = /^([A-Za-z_$][A-Za-z0-9_$]*)/.exec(s);
    if (m && m[1] !== "this") out.push(m[1]);
  }
  return out;
}

function findEnclosingBlock(
  blocks: ReadonlyArray<{ start: number; end: number }>,
  offset: number
): { start: number; end: number } {
  let lo = 0;
  let hi = blocks.length - 1;
  while (lo < hi) {
    const mid = (lo + hi + 1) >> 1;
    if (blocks[mid].start <= offset) lo = mid;
    else hi = mid - 1;
  }
  for (let idx = lo; idx >= 0; idx -= 1) {
    if (blocks[idx].end >= offset) return blocks[idx];
  }
  return blocks[0];
}

interface ScopedBinding {
  ident: string;
  method: string | null;
  declOffset: number;
  blockStart: number;
  blockEnd: number;
}

function collectScopedBindings(lex: LexOut, rpcCallRe: RegExp): Map<string, ScopedBinding[]> {
  const { masked, blocks, braceToBlock } = lex;
  const byIdent = new Map<string, ScopedBinding[]>();
  const aliasIdents = new Set<string>();
  const rpcDeclByOffset = new Map<number, string>();
  const declLeadRe = /\b(?:const|let|var)\s+([A-Za-z_$][A-Za-z0-9_$]*)\s*(?::[^=;\r\n\u2028\u2029]+)?=\s*/g;

  // Phase 1: walk only actual RPC call sites (not every unrelated const/let/var in a 300 KB bundle).
  rpcCallRe.lastIndex = 0;
  let cm: RegExpExecArray | null;
  while ((cm = rpcCallRe.exec(masked)) !== null) {
    const callIdx = cm.index;
    const method = cm[1] ?? null;
    if (!method) continue;
    let stmtStart = callIdx;
    while (stmtStart > 0) {
      const ch = masked.charCodeAt(stmtStart - 1);
      if (ch === 59 || ch === 123 || ch === 125) break;
      if (isLineTerm(ch)) {
        // Cross newline only when the statement explicitly continues (e.g. `const p =\n callTool()` or `\n  .callTool()`).
        let prev = stmtStart - 2;
        while (prev >= 0 && (masked.charCodeAt(prev) === 32 || masked.charCodeAt(prev) === 9 || isLineTerm(masked.charCodeAt(prev)))) {
          prev -= 1;
        }
        let next = stmtStart;
        while (next < callIdx && (masked.charCodeAt(next) === 32 || masked.charCodeAt(next) === 9)) {
          next += 1;
        }
        const prevCh = prev >= 0 ? masked.charCodeAt(prev) : 0;
        const nextCh = next < callIdx ? masked.charCodeAt(next) : 0;
        const continues =
          prevCh === 61 || // '='
          prevCh === 40 || // '('
          prevCh === 46 || // '.'
          prevCh === 63 || // '?'
          prevCh === 58 || // ':'
          prevCh === 38 || // '&'
          prevCh === 124 || // '|'
          nextCh === 46; // '.'
        if (!continues) break;
      }
      stmtStart -= 1;
    }
    const lead = masked.slice(stmtStart, callIdx);
    declLeadRe.lastIndex = 0;
    let lastDecl: RegExpExecArray | null = null;
    let dm: RegExpExecArray | null;
    while ((dm = declLeadRe.exec(lead)) !== null) lastDecl = dm;
    if (!lastDecl) continue;
    const rhsPrefix = lead.slice(lastDecl.index + lastDecl[0].length);
    if (!/=>|\bfunction\b|\bawait\b/.test(rhsPrefix)) {
      const declOffset = stmtStart + lastDecl.index;
      aliasIdents.add(lastDecl[1]);
      if (!rpcDeclByOffset.has(declOffset)) rpcDeclByOffset.set(declOffset, method);
    }
  }
  if (aliasIdents.size === 0) return byIdent;

  const push = (b: ScopedBinding): void => {
    if (!aliasIdents.has(b.ident)) return;
    const list = byIdent.get(b.ident);
    if (list) list.push(b);
    else byIdent.set(b.ident, [b]);
  };

  // Phase 2: collect all declarations (both RPC aliases and non-RPC shadows) ONLY for aliasIdents.
  const aliasAlt = [...aliasIdents]
    .map((s) => s.replace(/[.*+?^${}()|[\]\\]/g, "\\$&"))
    .join("|");
  const shadowDeclRe = new RegExp(
    `\\b(?:const|let|var)\\s+(${aliasAlt})\\b\\s*(?::[^=;\\r\\n\\u2028\\u2029]+)?=`,
    "g"
  );
  for (const m of masked.matchAll(shadowDeclRe)) {
    const declOffset = m.index ?? 0;
    const blk = findEnclosingBlock(blocks, declOffset);
    push({
      ident: m[1],
      method: rpcDeclByOffset.get(declOffset) ?? null,
      declOffset,
      blockStart: blk.start,
      blockEnd: blk.end,
    });
  }

  for (const m of masked.matchAll(/\bfunction\b\s*\*?\s*(?:[A-Za-z_$][A-Za-z0-9_$]*\s*)?/g)) {
    const open = skipTypeArgs(masked, (m.index ?? 0) + m[0].length);
    if (masked.charCodeAt(open) !== 40) continue;
    const close = findMatchingClose(masked, open, 40, 41);
    if (close === -1) continue;
    let bodyBrace = -1;
    let sawColon = false;
    for (let pos = close + 1, p = 0, k = 0, a = 0; pos < masked.length; pos += 1) {
      const c = masked.charCodeAt(pos);
      if (c === 58 && p === 0 && k === 0 && a === 0) sawColon = true;
      else if (c === 123) {
        if (!sawColon) { bodyBrace = pos; break; }
        const end = findMatchingClose(masked, pos, 123, 125);
        if (end === -1) break;
        let look = end + 1;
        while (look < masked.length && isWs(masked.charCodeAt(look))) look += 1;
        const lc = masked.charCodeAt(look);
        if (lc === 123 || lc === 124 || lc === 38 || lc === 91) { pos = end; continue; }
        bodyBrace = pos;
        break;
      } else if (c === 40) p += 1;
      else if (c === 41) p = Math.max(0, p - 1);
      else if (c === 91) k += 1;
      else if (c === 93) k = Math.max(0, k - 1);
      else if (c === 60) a += 1;
      else if (c === 62 && masked.charCodeAt(pos - 1) !== 61) a = Math.max(0, a - 1);
      else if (c === 59 && p === 0 && k === 0 && a === 0) break;
    }
    const blkIdx = bodyBrace === -1 ? undefined : braceToBlock.get(bodyBrace);
    if (blkIdx === undefined) continue;
    const blk = blocks[blkIdx];
    for (const ident of paramIdents(masked.slice(open + 1, close))) {
      push({ ident, method: null, declOffset: open, blockStart: blk.start, blockEnd: blk.end });
    }
  }

  for (let arrow = 0; (arrow = masked.indexOf("=>", arrow)) !== -1; arrow += 2) {
    let bodyPos = arrow + 2;
    while (bodyPos < masked.length && isWs(masked.charCodeAt(bodyPos))) bodyPos += 1;
    const blkIdx = masked.charCodeAt(bodyPos) === 123 ? braceToBlock.get(bodyPos) : undefined;
    const scopeStart = blkIdx !== undefined ? blocks[blkIdx].start : arrow;
    let scopeEnd = blkIdx !== undefined ? blocks[blkIdx].end : masked.length;
    if (blkIdx === undefined) {
      for (let i = bodyPos, p = 0, b = 0, k = 0; i < masked.length; i += 1) {
        const c = masked.charCodeAt(i);
        if (c === 40) p += 1;
        else if (c === 41) { if (p-- === 0) { scopeEnd = i; break; } }
        else if (c === 123) b += 1;
        else if (c === 125) { if (b-- === 0) { scopeEnd = i; break; } }
        else if (c === 91) k += 1;
        else if (c === 93) { if (k-- === 0) { scopeEnd = i; break; } }
        else if ((c === 44 || c === 59) && p === 0 && b === 0 && k === 0) { scopeEnd = i; break; }
      }
    }
    let left = arrow - 1;
    while (left >= 0 && isWs(masked.charCodeAt(left))) left -= 1;
    if (left >= 0 && isIdCont(masked.charCodeAt(left))) {
      let idStart = left;
      while (idStart > 0 && isIdCont(masked.charCodeAt(idStart - 1))) idStart -= 1;
      const ident = masked.slice(idStart, left + 1);
      if (JS_IDENT_RE.test(ident) && ident !== "async") {
        push({ ident, method: null, declOffset: idStart, blockStart: idStart, blockEnd: scopeEnd });
        continue;
      }
    }
    let close = -1;
    for (let s = left, b = 0, k = 0, a = 0; s >= 0; s -= 1) {
      const c = masked.charCodeAt(s);
      if (c === 41 && b === 0 && k === 0 && a === 0) { close = s; break; }
      if (c === 125) b += 1;
      else if (c === 123) { if (b-- === 0) break; }
      else if (c === 93) k += 1;
      else if (c === 91) { if (k-- === 0) break; }
      else if (c === 62 && masked.charCodeAt(s - 1) !== 61) a += 1;
      else if (c === 60) { if (a-- === 0) break; }
      else if ((c === 59 || c === 44) && b === 0 && k === 0 && a === 0) break;
    }
    if (close !== -1) {
      let open = -1;
      for (let s = close, d = 0; s >= 0; s -= 1) {
        const c = masked.charCodeAt(s);
        if (c === 41) d += 1;
        else if (c === 40 && --d === 0) { open = s; break; }
      }
      if (open !== -1) {
        for (const ident of paramIdents(masked.slice(open + 1, close))) {
          push({ ident, method: null, declOffset: open, blockStart: Math.min(open, scopeStart), blockEnd: scopeEnd });
        }
      }
    }
  }
  return byIdent;
}

function resolveAlias(
  slice: string,
  spanStart: number,
  byIdent: ReadonlyMap<string, readonly ScopedBinding[]>
): string | null {
  if (byIdent.size === 0) return null;
  for (const m of slice.matchAll(STANDALONE_IDENT_RE)) {
    const list = byIdent.get(m[1]);
    if (!list) continue;
    let best: ScopedBinding | null = null;
    for (const b of list) {
      if (b.declOffset < spanStart && b.blockStart <= spanStart && spanStart <= b.blockEnd) {
        const span = b.blockEnd - b.blockStart;
        const bestSpan = best ? best.blockEnd - best.blockStart : Infinity;
        if (!best || span < bestSpan || (span === bestSpan && b.declOffset > best.declOffset)) best = b;
      }
    }
    if (best?.method) return best.method;
  }
  return null;
}

function analyzeCombinatorArgs(
  argSlice: string,
  spanStart: number,
  rpcCallRe: RegExp,
  byIdent: ReadonlyMap<string, readonly ScopedBinding[]>,
  fallback: string
): { burst: string | null; singleRpc: string | null } {
  const trimmed = argSlice.trim();
  const isSingleArr =
    trimmed.length >= 2 &&
    trimmed.charCodeAt(0) === 91 &&
    trimmed.charCodeAt(trimmed.length - 1) === 93 &&
    findMatchingClose(trimmed, 0, 91, 93) === trimmed.length - 1;
  if (!isSingleArr) {
    rpcCallRe.lastIndex = 0;
    const hit = rpcCallRe.exec(argSlice);
    const burst = hit ? (hit[1] ?? fallback) : resolveAlias(argSlice, spanStart, byIdent);
    return { burst, singleRpc: burst };
  }
  const elems = splitTopCommas(trimmed.slice(1, -1), false).map((e) => e.trim()).filter(Boolean);
  let inFlight = 0;
  let first: string | null = null;
  for (const elem of elems) {
    const aliasHit = resolveAlias(elem, spanStart, byIdent);
    if (aliasHit) return { burst: first ?? aliasHit, singleRpc: first ?? aliasHit };
    if (!elem.includes("(")) continue;
    const isSpread = elem.startsWith("...");
    rpcCallRe.lastIndex = 0;
    const matches = [...elem.matchAll(rpcCallRe)];
    for (const m of matches) {
      const method = m[1] ?? fallback;
      if (!first) first = method;
      const prefix = elem.slice(0, m.index ?? 0);
      if (isSpread || /=>|\bfunction\b/.test(prefix)) return { burst: first, singleRpc: first };
      if (matches.length === 1 && AWAITED_RECV_RE.test(prefix)) {
        if (inFlight + 1 >= 2) return { burst: first, singleRpc: first };
      } else if (++inFlight >= 2) return { burst: first, singleRpc: first };
    }
  }
  return { burst: null, singleRpc: inFlight === 1 ? first : null };
}

function lineNumberAt(source: string, index: number): number {
  let line = 1;
  const end = Math.min(index, source.length);
  for (let i = 0; i < end; i += 1) {
    const c = source.charCodeAt(i);
    if (c === 13) {
      line += 1;
      if (i + 1 < end && source.charCodeAt(i + 1) === 10) i += 1;
    } else if (c === 10 || c === 0x2028 || c === 0x2029) line += 1;
  }
  return line;
}

export function checkRpcSerialization(
  source: string,
  options: RpcSerializationOptions = {}
): RpcSerializationResult {
  if (typeof source !== "string") {
    return { ok: false, violations: [], errors: ["Invalid RPC serialization source: expected a string."] };
  }
  const methodList = [...(options.methods ?? DEFAULT_RPC_METHODS)];
  if (methodList.length === 0) {
    return { ok: false, violations: [], errors: ["Invalid RPC serialization options.methods: expected at least one method identifier."] };
  }
  for (const name of methodList) {
    if (typeof name !== "string" || !JS_IDENT_RE.test(name)) {
      return { ok: false, violations: [], errors: [`Invalid RPC method identifier "${String(name)}" in options.methods.`] };
    }
  }
  if (!source.includes("Promise")) return { ok: true, violations: [], errors: [] };

  const lex = lexJsMaskAndBlocks(source);
  if (!lex.sawPromise) return { ok: true, violations: [], errors: [] };
  const { masked } = lex;
  const spans: Array<{
    combinator: "Promise.all" | "Promise.allSettled";
    start: number;
    openParen: number;
    closeParen: number;
    children: number[];
  }> = [];
  const stack: number[] = [];

  for (const m of masked.matchAll(/\bPromise\s*\.\s*(allSettled|all)\b/g)) {
    const start = m.index ?? 0;
    const openParen = skipTypeArgs(masked, start + m[0].length);
    if (masked.charCodeAt(openParen) !== 40) continue;
    const closeParen = findMatchingClose(masked, openParen, 40, 41);
    if (closeParen === -1) continue;
    while (stack.length > 0 && spans[stack[stack.length - 1]].closeParen < start) stack.pop();
    const idx = spans.length;
    spans.push({
      combinator: m[1] === "allSettled" ? "Promise.allSettled" : "Promise.all",
      start,
      openParen,
      closeParen,
      children: [],
    });
    if (stack.length > 0) spans[stack[stack.length - 1]].children.push(idx);
    stack.push(idx);
  }
  if (spans.length === 0) return { ok: true, violations: [], errors: [] };

  const methodAlt = methodList.map((s) => s.replace(/[.*+?^${}()|[\]\\]/g, "\\$&")).join("|");
  const rpcCallRe = new RegExp(
    `(?<!\\bfunction\\s+)(?:(?:\\?\\.|\\.)\\s*|\\b)(${methodAlt})\\s*(?:<[^;{}()]*>\\s*)?\\(`,
    "g"
  );
  const byIdent = collectScopedBindings(lex, rpcCallRe);
  const labelPrefix = options.fileName ? `${options.fileName}:` : "line ";
  const violations: RpcBurstViolation[] = [];
  const errors: string[] = [];

  const results = new Array<{ burst: string | null; singleRpc: string | null }>(spans.length);

  // Evaluate inner-to-outer so single-RPC nested combinators propagate outstanding in-flight RPCs to parents.
  for (let idx = spans.length - 1; idx >= 0; idx -= 1) {
    const span = spans[idx];
    let argSlice: string;
    if (span.children.length === 0) {
      argSlice = masked.slice(span.openParen + 1, span.closeParen);
    } else {
      const parts: string[] = [];
      let cur = span.openParen + 1;
      for (const childIdx of span.children) {
        const inner = spans[childIdx];
        if (inner.start > cur) parts.push(masked.slice(cur, inner.start));
        const end = Math.min(span.closeParen, inner.closeParen + 1);
        const childRes = results[childIdx];
        if (end > inner.start) {
          if (!childRes.burst && childRes.singleRpc) {
            parts.push(`${childRes.singleRpc}()`);
          } else {
            parts.push(" ".repeat(end - inner.start));
          }
        }
        cur = Math.max(cur, end);
      }
      if (cur < span.closeParen) parts.push(masked.slice(cur, span.closeParen));
      argSlice = parts.join("");
    }
    results[idx] = analyzeCombinatorArgs(argSlice, span.start, rpcCallRe, byIdent, methodList[0]);
  }

  for (let idx = 0; idx < spans.length; idx += 1) {
    const hitMethod = results[idx].burst;
    if (hitMethod) {
      const span = spans[idx];
      const line = lineNumberAt(source, span.start);
      const snippet = preview(source.slice(span.start, Math.min(span.closeParen + 1, span.start + 120)), 72);
      violations.push({ line, combinator: span.combinator, method: hitMethod, snippet });
      errors.push(
        `Unserialized parallel RPC burst at ${labelPrefix}${line}: ${span.combinator}(...) ` +
          `invokes ${hitMethod}() concurrently ("${snippet}") — serialize host tool calls ` +
          "through a maxInFlight = 1 queue instead."
      );
    }
  }
  return { ok: errors.length === 0, violations, errors };
}

export function assertRpcSerialization(
  source: string,
  options: RpcSerializationOptions = {}
): RpcSerializationResult {
  const r = checkRpcSerialization(source, options);
  if (!r.ok) throw new Error(`RPC serialization gate failed:\n- ${r.errors.join("\n- ")}`);
  return r;
}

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
      const raw = args[i + 1];
      const parsed = raw ? Number(raw) : NaN;
      if (!raw || !Number.isInteger(parsed) || parsed <= 0) {
        console.error(raw ? `Error: invalid --max-bytes value: ${raw}` : "Error: --max-bytes requires a positive integer value");
        process.exit(2);
      }
      maxBytes = parsed;
      i += 1;
    } else if (args[i] === "--allow-empty-app-root") allowEmptyAppRoot = true;
    else if (args[i] === "--forbid-parallel-rpc") forbidParallelRpcBursts = true;
    else if (args[i].startsWith("-")) {
      console.error(`Error: unknown option: ${args[i]}`);
      process.exit(2);
    } else if (filePath !== null) {
      console.error(`Error: unexpected extra argument: ${args[i]}`);
      process.exit(2);
    } else filePath = args[i];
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
