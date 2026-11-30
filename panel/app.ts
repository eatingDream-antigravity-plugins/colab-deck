import { App, type ThemePreference } from "./kit/bridge.ts";
import { createHostRpcGate, readCachedSnap, selectBootHydration, writeCachedSnap, type StorageLike } from "./sync.ts";
import { mountColabView, type ColabMcpToolResult, type ColabSnap } from "./colab-view.ts";

const doc = document, win = window;
const getStorage = (): StorageLike | null => { try { return typeof localStorage !== "undefined" ? localStorage : null; } catch { return null; } };
const bridge = App({ name: "colab-mcp", version: "0.2.3" });
const rpcGate = createHostRpcGate();
const emb = (): boolean => !!(win.parent && win.parent !== win);
const bootSnap = (win as Window & { __COLAB_BOOT__?: ColabSnap }).__COLAB_BOOT__;
const bootPick = selectBootHydration(bootSnap, readCachedSnap<ColabSnap>(getStorage()));
const root = doc.getElementById("app") as HTMLElement;

const view = mountColabView(root, {
  doc,
  win,
  embedded: false,
  rpcGate,
  initialBoot: bootPick.snap,
  fromCache: bootPick.fromCache,
  freshBoot: bootPick.freshBoot,
  canCallTools: () => bridge.hasServerTools(),
  callTool: async (name, args) => bridge.callServerTool<ColabMcpToolResult>({ name, arguments: args }),
  connectBridge: async () => { await bridge.connect(); return bridge.hasServerTools(); },
  onSaveCache: (snap) => { writeCachedSnap(getStorage(), snap); },
  onThemeChange: (pref: ThemePreference) => { bridge.setThemePreference?.(pref); },
  openLink: (url) => {
    if (bridge.isConnected() && bridge.getHostCapabilities()?.openLinks) void bridge.request("ui/open-link", { url }, { timeoutMs: 1e4 }).catch(() => {});
    else win.open(url, "_blank", "noopener,noreferrer");
  },
});

bridge.onhostthemechanged = (ht) => view.persistHostTheme(ht);
bridge.ontoolresult = (res) => view.applyToolResult(res as ColabMcpToolResult);
bridge.onteardown = () => { view.destroy(); return {}; };

if (emb()) {
  bridge.connect().then(() => {
    if (!bridge.isConnected() || !bridge.hasServerTools()) return view.setDown();
    view.setConnectionState({ ready: true, canCallTools: true });
    const ht = bridge.getResolvedHostTheme?.();
    if (ht) view.persistHostTheme(ht);
    view.bootPoll();
  }).catch(() => view.setDown());
}
