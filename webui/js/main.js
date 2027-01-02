// Console shell: boot, login, navigation and shared data loading.
import { api, setCsrf, clearCsrf, setUnauthorizedHandler } from "./api.js";
import { refreshMonitor, loadConfig, loadDebugModels } from "./data.js";
import * as i18n from "./i18n.js";
import * as store from "./store.js";
import { $, $$, closeDialogs, toast } from "./ui.js";
import * as logstream from "./logstream.js";
import { init as initTheme } from "./theme.js";

import overview from "./pages/overview.js";
import diagnostics from "./pages/diagnostics.js";
import access from "./pages/access.js";
import apiKeys from "./pages/api-keys.js";
import quotas from "./pages/model-quotas.js";
import rotation from "./pages/rotation.js";
import configPage from "./pages/config.js";
import account from "./pages/account.js";

const PAGES = [overview, diagnostics, access, apiKeys, quotas, rotation, configPage, account];
const byId = new Map(PAGES.map((page) => [page.id, page]));

// Hrefs from the previous 13-page layout keep working.
const HASH_ALIASES = {
  guide: "overview",
  usage: "overview",
  playground: "diagnostics",
  logs: "diagnostics",
  availability: "model-quotas",
};

let current = null;
let monitorTimer = null;
let navigationPending = false;
let refreshing = false;

function renderPageHeader(page) {
  if (!page) return;
  $("#page-title").textContent = i18n.t(page.title, `page.${page.id}.title`);
  $("#page-sub").textContent = i18n.t(page.sub, `page.${page.id}.sub`);
}

function resolveHash(hash = location.hash) {
  const value = hash.replace(/^#/, "");
  if (byId.has(value)) return { id: value, alias: false };
  const alias = HASH_ALIASES[value];
  if (alias && byId.has(alias)) return { id: alias, alias: true };
  return null;
}

function scrollNavIntoView(button) {
  const nav = button.closest(".nav");
  if (!nav || nav.scrollWidth <= nav.clientWidth) return;
  const navBox = nav.getBoundingClientRect();
  const buttonBox = button.getBoundingClientRect();
  const left =
    nav.scrollLeft + (buttonBox.left - navBox.left) - (nav.clientWidth - buttonBox.width) / 2;
  nav.scrollTo({
    left: Math.max(0, left),
    behavior: window.matchMedia("(prefers-reduced-motion: reduce)").matches ? "auto" : "smooth",
  });
}

function syncNav(id) {
  let activeButton = null;
  $$(".nav-item").forEach((button) => {
    const active = button.dataset.page === id;
    button.classList.toggle("active", active);
    if (active) {
      button.setAttribute("aria-current", "page");
      activeButton = button;
    } else {
      button.removeAttribute("aria-current");
    }
  });
  if (activeButton) scrollNavIntoView(activeButton);
}

async function openPage(id, { historyMode = "push" } = {}) {
  const page = byId.get(id);
  if (!page) return false;
  if (current === page) {
    const hash = `#${id}`;
    if (historyMode === "replace" || (historyMode === "push" && location.hash !== hash)) {
      history.replaceState(null, "", hash);
    }
    if (historyMode === "push" || historyMode === "replace") window.scrollTo(0, 0);
    return true;
  }
  if (navigationPending) return false;
  navigationPending = true;
  try {
    if (current?.beforeLeave) {
      const allowed = await current.beforeLeave();
      if (!allowed) return false;
    }
    current?.hide?.();
    if (historyMode === "push") history.pushState(null, "", `#${id}`);
    else if (historyMode === "replace") history.replaceState(null, "", `#${id}`);
    $$(".page").forEach((node) => node.classList.toggle("hidden", node.id !== `page-${id}`));
    renderPageHeader(page);
    current = page;
    syncNav(id);
    await page.show?.();
    window.scrollTo(0, 0);
    return true;
  } finally {
    navigationPending = false;
  }
}

function stopMonitorTimer() {
  if (monitorTimer !== null) {
    clearInterval(monitorTimer);
    monitorTimer = null;
  }
}

function startMonitorTimer() {
  stopMonitorTimer();
  if (!current || document.hidden) return;
  monitorTimer = setInterval(refreshMonitor, 3000);
}

function syncRefreshButton() {
  const button = $("#refresh-now");
  button.disabled = refreshing;
  button.setAttribute("aria-busy", refreshing ? "true" : "false");
  button.textContent = refreshing
    ? i18n.t("刷新中…", "topbar.refreshing")
    : i18n.t("刷新", "topbar.refresh");
}

function showLogin() {
  clearCsrf();
  store.clear();
  closeDialogs();
  $$("input[type='password']").forEach((input) => (input.value = ""));
  current?.hide?.();
  current = null;
  $("#app").classList.add("hidden");
  $("#login").classList.remove("hidden");
  stopMonitorTimer();
  logstream.disconnect();
  for (const page of PAGES) page.reset?.();
}

async function enterConsole(session) {
  setCsrf(session.csrf_token);
  await loadConfig();
  await Promise.all([refreshMonitor(), loadDebugModels()]);
  $("#login").classList.add("hidden");
  $("#app").classList.remove("hidden");
  logstream.connect();
  const resolved = resolveHash();
  await openPage(resolved?.id || "overview", { historyMode: "replace" });
  startMonitorTimer();
}

async function boot() {
  try {
    const session = await api("/api/auth/session");
    if (session?.authenticated === true && session.csrf_token) {
      await enterConsole(session);
      return;
    }
  } catch {}
  showLogin();
}

setUnauthorizedHandler(showLogin);

store.on("monitor", (data) => {
  const version = String(data.version || "");
  $("#version").textContent = version.startsWith("v") || version === "dev" ? version : `v${version}`;
});

for (const page of PAGES) page.init?.();
initTheme();

$$(".nav-item").forEach((button) => {
  button.addEventListener("click", () => {
    openPage(button.dataset.page, { historyMode: "push" });
  });
});

function syncFromLocation() {
  if (!current || navigationPending) return;
  const resolved = resolveHash();
  if (!resolved) return;
  const previousId = current.id;
  openPage(resolved.id, { historyMode: resolved.alias ? "replace" : "none" }).then((allowed) => {
    if (!allowed && current && current.id === previousId) {
      history.replaceState(null, "", `#${previousId}`);
    }
  });
}

window.addEventListener("popstate", syncFromLocation);
window.addEventListener("hashchange", syncFromLocation);

window.addEventListener("beforeunload", (event) => {
  if (!current?.isDirty?.()) return;
  event.preventDefault();
  event.returnValue = "";
});

document.addEventListener("visibilitychange", () => {
  if (document.hidden) {
    stopMonitorTimer();
    return;
  }
  if (!current) return;
  refreshMonitor();
  startMonitorTimer();
});

$("#refresh-now").addEventListener("click", async () => {
  if (refreshing) return;
  const page = current;
  refreshing = true;
  syncRefreshButton();
  try {
    if (page?.prepareRefresh) {
      const allowed = await page.prepareRefresh();
      if (!allowed) return;
    }
    await Promise.all([refreshMonitor(), loadConfig(), loadDebugModels()]);
    await page?.refresh?.();
    toast(i18n.t("状态已刷新", "toast.refreshed"));
  } catch (error) {
    toast(error.message || i18n.t("刷新失败", "toast.refreshFailed"), true);
  } finally {
    refreshing = false;
    syncRefreshButton();
  }
});

$("#logout").addEventListener("click", async () => {
  if (navigationPending) return;
  navigationPending = true;
  try {
    if (current?.beforeLeave) {
      const allowed = await current.beforeLeave();
      if (!allowed) return;
    }
    try {
      await api("/api/auth/logout", { method: "POST", body: "{}" });
    } finally {
      showLogin();
    }
  } finally {
    navigationPending = false;
  }
});

$("#login-form").addEventListener("submit", async (event) => {
  event.preventDefault();
  const submit = event.currentTarget.querySelector("button[type='submit']");
  $("#login-error").textContent = "";
  submit.disabled = true;
  try {
    const session = await api("/api/auth/login", {
      method: "POST",
      body: JSON.stringify({ username: $("#login-user").value, password: $("#login-pass").value }),
    });
    $("#login-pass").value = "";
    await enterConsole(session);
  } catch (error) {
    $("#login-error").textContent = error.message;
  } finally {
    submit.disabled = false;
  }
});

$("#login-form").addEventListener("input", () => {
  $("#login-error").textContent = "";
});

i18n.onChange(() => {
  renderPageHeader(current);
  syncRefreshButton();
  logstream.syncPauseButton();
  logstream.render();
});

i18n.init();
syncRefreshButton();
boot();
