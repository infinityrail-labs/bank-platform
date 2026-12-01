/* Shared building blocks for both web consoles (the operator console and the client portal).

   In plain words: this file knows how to draw the page frame (side menu, top bar, sign-in screen), tables, cards, forms,
   pop-ups and small icons. The two console files only say WHAT to show; this file decides HOW it looks.

   Safety rule that never changes: everything coming from the server is put on the page as TEXT, never as HTML, so
   nothing a server (or an attacker) sends can turn into a script. */
(function () {
  "use strict";
  const UI = (window.UI = {});

  /** h("div", {class: "x", onclick: fn}, child, "text", ...) builds one page element. */
  UI.h = function (tag, props, ...kids) {
    const el = document.createElement(tag);
    for (const [k, v] of Object.entries(props || {})) {
      if (v === null || v === undefined || v === false) continue;
      if (k === "class") el.className = v;
      else if (k === "text") el.textContent = v;
      else if (k.startsWith("on") && typeof v === "function") el.addEventListener(k.slice(2), v);
      else if (k === "value") el.value = v;
      else el.setAttribute(k, v === true ? "" : String(v));
    }
    for (const kid of kids.flat()) {
      if (kid === null || kid === undefined || kid === false) continue;
      el.append(kid instanceof Node ? kid : document.createTextNode(String(kid)));
    }
    return el;
  };
  const h = UI.h;

  // ---------- small pictures (icons) ----------

  // Each icon is a few lines drawn on a 24 by 24 grid. They are fixed shapes written here, never data from a server.
  const ICONS = {
    grid: "M3 3h7v7H3zM14 3h7v7h-7zM14 14h7v7h-7zM3 14h7v7H3z",
    users: "M17 21v-2a4 4 0 0 0-4-4H7a4 4 0 0 0-4 4v2M10 11a4 4 0 1 0 0-8 4 4 0 0 0 0 8zM21 21v-2a4 4 0 0 0-3-3.87M16 3.13a4 4 0 0 1 0 7.75",
    alert: "M12 9v4M12 17h.01M10.3 3.9 1.8 18a2 2 0 0 0 1.7 3h17a2 2 0 0 0 1.7-3L13.7 3.9a2 2 0 0 0-3.4 0z",
    wallet: "M20 12V8H6a2 2 0 0 1 0-4h12v4M4 6v12a2 2 0 0 0 2 2h14v-4M18 12a2 2 0 0 0 0 4h4v-4z",
    landmark: "M3 22h18M6 18v-7M10 18v-7M14 18v-7M18 18v-7M12 2 3 7h18z",
    card: "M2 5h20v14H2zM2 10h20",
    list: "M9 2h6v4H9zM8 4H6a2 2 0 0 0-2 2v14a2 2 0 0 0 2 2h12a2 2 0 0 0 2-2V6a2 2 0 0 0-2-2h-2M9 12h6M9 16h6",
    link: "M10 13a5 5 0 0 0 7.5.5l3-3a5 5 0 0 0-7-7l-1.7 1.7M14 11a5 5 0 0 0-7.5-.5l-3 3a5 5 0 0 0 7 7l1.7-1.7",
    up: "M7 17 17 7M7 7h10v10",
    down: "M17 7 7 17M17 17H7V7",
    bell: "M6 8a6 6 0 0 1 12 0c0 7 3 9 3 9H3s3-2 3-9M10.3 21a1.9 1.9 0 0 0 3.4 0",
    code: "m16 18 6-6-6-6M8 6l-6 6 6 6",
    sun: "M12 17a5 5 0 1 0 0-10 5 5 0 0 0 0 10zM12 1v2M12 21v2M4.2 4.2l1.4 1.4M18.4 18.4l1.4 1.4M1 12h2M21 12h2M4.2 19.8l1.4-1.4M18.4 5.6l1.4-1.4",
    moon: "M21 12.8A9 9 0 1 1 11.2 3a7 7 0 0 0 9.8 9.8z",
    copy: "M9 9h11v11H9zM5 15H4a1 1 0 0 1-1-1V4a1 1 0 0 1 1-1h10a1 1 0 0 1 1 1v1",
    logout: "M9 21H5a2 2 0 0 1-2-2V5a2 2 0 0 1 2-2h4M16 17l5-5-5-5M21 12H9",
    search: "M11 19a8 8 0 1 0 0-16 8 8 0 0 0 0 16zM21 21l-4.3-4.3",
    check: "M20 6 9 17l-5-5",
    x: "M18 6 6 18M6 6l12 12",
    inbox: "M22 12h-6l-2 3h-4l-2-3H2M5.5 5.1 2 12v6a2 2 0 0 0 2 2h16a2 2 0 0 0 2-2v-6l-3.5-6.9A2 2 0 0 0 16.8 4H7.2a2 2 0 0 0-1.7 1.1z",
    building: "M3 21h18M5 21V10M19 21V10M9 21v-6h6v6M12 3 2 9h20z",
    shield: "M12 22s8-4 8-10V5l-8-3-8 3v7c0 6 8 10 8 10z",
  };
  // Which icon goes with which page name in the side menu.
  const PAGE_ICONS = {
    Overview: "grid", Clients: "users", Customers: "users", Review: "alert", Owed: "wallet", Banks: "landmark", Billing: "card",
    Accounts: "wallet", Audit: "list", Ledger: "link", Payouts: "up", Collections: "down", Events: "bell", Developers: "code",
  };

  UI.icon = function (name, size) {
    const ns = "http://www.w3.org/2000/svg";
    const svg = document.createElementNS(ns, "svg");
    svg.setAttribute("viewBox", "0 0 24 24");
    svg.setAttribute("width", String(size || 18));
    svg.setAttribute("height", String(size || 18));
    svg.setAttribute("fill", "none");
    svg.setAttribute("stroke", "currentColor");
    svg.setAttribute("stroke-width", "2");
    svg.setAttribute("stroke-linecap", "round");
    svg.setAttribute("stroke-linejoin", "round");
    svg.setAttribute("aria-hidden", "true");
    svg.setAttribute("class", "icon");
    const path = document.createElementNS(ns, "path");
    path.setAttribute("d", ICONS[name] || ICONS.grid);
    svg.append(path);
    return svg;
  };

  // ---------- formatting ----------

  UI.money = function (minor, digits, currency) {
    if (minor === null || minor === undefined) return "";
    digits = digits === undefined ? 2 : digits;
    const sign = minor < 0 ? "-" : "";
    const abs = Math.abs(Number(minor));
    const text = (abs / Math.pow(10, digits)).toLocaleString(undefined, { minimumFractionDigits: digits, maximumFractionDigits: digits });
    return sign + text + (currency ? " " + currency : "");
  };

  UI.when = function (unix) {
    if (!unix) return "";
    return new Date(Number(unix) * 1000).toLocaleString();
  };

  /** The same exact time, but kept on one line (for table cells). */
  UI.whenCell = (unix) => (unix ? h("span", { class: "nowrap", text: UI.when(unix) }) : "");

  /** "3 min ago", with the exact time shown when you hover. */
  UI.ago = function (unix) {
    if (!unix) return "";
    const seconds = Math.max(0, Math.floor(Date.now() / 1000) - Number(unix));
    let text;
    if (seconds < 60) text = "just now";
    else if (seconds < 3600) text = Math.floor(seconds / 60) + " min ago";
    else if (seconds < 86400) text = Math.floor(seconds / 3600) + " h ago";
    else if (seconds < 7 * 86400) text = Math.floor(seconds / 86400) + " d ago";
    else text = new Date(Number(unix) * 1000).toLocaleDateString();
    return h("span", { class: "nowrap", title: UI.when(unix), text });
  };

  /** A coloured pill: green for good news, amber for waiting, red for trouble (colours come from the CSS). */
  UI.status = (s) => h("span", { class: "status " + String(s) }, h("i", { class: "dot" }), String(s));

  // ---------- messages and pop-ups ----------

  UI.toast = function (message, bad) {
    const el = h("div", { class: "toast" + (bad ? " bad" : ""), role: bad ? "alert" : "status" }, UI.icon(bad ? "alert" : "check", 18), h("span", { text: message }));
    document.body.append(el);
    setTimeout(() => el.remove(), bad ? 6500 : 3500);
  };

  /** A pop-up window. Closes with the X, with Esc, or by clicking outside it. */
  UI.modal = function (title, ...body) {
    const back = h("div", { class: "modal-back", onclick: (e) => e.target === back && back.remove() });
    const close = h("button", { class: "icon-btn", "aria-label": "Close", onclick: () => back.remove() }, UI.icon("x", 18));
    const box = h("div", { class: "modal", role: "dialog", "aria-modal": "true", "aria-label": title },
      h("div", { class: "modal-head" }, h("h2", { text: title }), close), h("div", { class: "modal-body" }, ...body));
    back.append(box);
    document.body.append(back);
    return back;
  };
  /** The same, but wider (for big tables and forms). */
  UI.modal.wide = function (title, ...body) {
    const back = UI.modal(title, ...body);
    back.querySelector(".modal").classList.add("wide");
    return back;
  };
  document.addEventListener("keydown", (e) => {
    if (e.key !== "Escape") return;
    const open = document.querySelectorAll(".modal-back");
    if (open.length) open[open.length - 1].remove();
  });

  /** Runs `onGone` once when a pop-up has been removed from the page, whichever way it was closed. */
  function whenRemoved(element, onGone) {
    const watcher = new MutationObserver(() => {
      if (!document.body.contains(element)) { watcher.disconnect(); onGone(); }
    });
    watcher.observe(document.body, { childList: true });
  }

  /** Ask a yes/no question in a pop-up instead of the browser's plain box. Resolves to true or false. */
  UI.confirm = function (title, text, okLabel, danger) {
    return new Promise((resolve) => {
      const answer = (value) => { back.remove(); resolve(value); };
      const back = UI.modal(title, h("p", { text }),
        h("div", { class: "row end" },
          h("button", { text: "Cancel", onclick: () => answer(false) }),
          h("button", { class: danger ? "danger-solid" : "primary", text: okLabel || "Yes", onclick: () => answer(true) })));
      whenRemoved(back, () => resolve(false)); // closing with X, Esc or a click outside means "no"
    });
  };

  /** Ask for a few typed answers in a pop-up. Resolves to {name: value}, or null if cancelled. */
  UI.ask = function (title, intro, fields, okLabel) {
    return new Promise((resolve) => {
      const inputs = {};
      const labels = fields.map((f) => {
        inputs[f.name] = f.options
          ? h("select", {}, f.options.map((o) => h("option", { value: o, text: o, selected: o === f.value })))
          : h("input", { type: f.type || "text", placeholder: f.placeholder || "", value: f.value === undefined || f.value === null ? "" : String(f.value), autocomplete: "off" });
        return h("label", {}, f.label, inputs[f.name]);
      });
      const finish = (result) => { back.remove(); resolve(result); };
      const submit = () => finish(Object.fromEntries(Object.entries(inputs).map(([k, el]) => [k, el.value.trim()])));
      const form = h("form", { class: "stack", onsubmit: (e) => { e.preventDefault(); submit(); } }, labels,
        h("div", { class: "row end" }, h("button", { type: "button", text: "Cancel", onclick: () => finish(null) }), h("button", { class: "primary", type: "submit", text: okLabel || "OK" })));
      const back = UI.modal(title, intro ? h("p", { class: "muted", text: intro }) : null, form);
      whenRemoved(back, () => resolve(null));
      const first = form.querySelector("input,select");
      if (first) first.focus();
    });
  };

  // ---------- copy to clipboard ----------

  /** Text with a small copy button next to it. */
  UI.copyable = function (text, shown) {
    const value = String(text === null || text === undefined ? "" : text);
    if (!value) return "";
    const button = h("button", { class: "icon-btn tiny", "aria-label": "Copy", title: "Copy", onclick: async () => {
      try { await navigator.clipboard.writeText(value); UI.toast("Copied"); } catch (_) { UI.toast("Could not copy. Select the text and copy it by hand.", true); }
    } }, UI.icon("copy", 14));
    return h("span", { class: "copyable" }, h("span", { class: "mono", title: value, text: shown || value }), button);
  };

  /** A box showing a secret (a key) once, with a Copy button. */
  UI.secretBox = function (text) {
    const copy = async () => {
      try { await navigator.clipboard.writeText(text); UI.toast("Copied"); } catch (_) { UI.toast("Could not copy. Select the text and copy it by hand.", true); }
    };
    return h("div", { class: "keybox" }, h("div", { class: "mono", text }), h("div", { class: "row mt-s" }, h("button", { class: "small", onclick: copy }, UI.icon("copy", 14), " Copy")));
  };

  // ---------- tables, cards, forms ----------

  /**
   table([{key|get|render, label, num, mono, copy}], rows, emptyText, {search: true})
   `copy: true` puts a copy button next to the value. `search` adds a filter box above the table.
  */
  UI.table = function (cols, rows, emptyText, options) {
    if (!rows || rows.length === 0) {
      return h("div", { class: "empty" }, UI.icon("inbox", 28), h("div", { text: emptyText || "Nothing here yet." }));
    }
    const head = h("tr", {}, cols.map((c) => h("th", { class: c.num ? "num" : "", text: c.label })));
    const bodyRows = rows.map((row) =>
      h("tr", {}, cols.map((c) => {
        const value = c.render ? c.render(row) : c.get ? c.get(row) : row[c.key];
        const cell = value === null || value === undefined ? "" : value;
        return h("td", { class: (c.num ? "num " : "") + (c.mono ? "mono" : "") }, c.copy && cell !== "" ? UI.copyable(cell) : cell);
      }))
    );
    const table = h("table", {}, h("thead", {}, head), h("tbody", {}, bodyRows));
    const wrap = h("div", { class: "scroll" }, table);
    if (!(options && options.search) || rows.length < 6) return wrap;

    // A filter box: type a few letters and only the rows containing them stay visible.
    const count = h("span", { class: "muted small", text: rows.length + " rows" });
    const box = h("input", { type: "search", placeholder: "Filter…", "aria-label": "Filter rows" });
    box.addEventListener("input", () => {
      const needle = box.value.trim().toLowerCase();
      let shown = 0;
      for (const tr of bodyRows) {
        const match = needle === "" || tr.textContent.toLowerCase().includes(needle);
        tr.classList.toggle("hidden", !match);
        if (match) shown++;
      }
      count.textContent = shown + " of " + rows.length + " rows";
    });
    return h("div", {}, h("div", { class: "table-tools" }, h("div", { class: "search" }, UI.icon("search", 16), box), count), wrap);
  };

  /** A number tile. `kind`: good (green), warn (amber), bad (red). `icon`: one of the names in ICONS. */
  UI.card = (n, l, kind, icon) =>
    h("div", { class: "card " + (kind || "") },
      h("div", { class: "card-top" }, h("span", { class: "chip-icon" }, UI.icon(icon || "grid", 18))),
      h("div", { class: "n", text: n }), h("div", { class: "l", text: l }));

  /** A grey shimmering placeholder shown while a page loads. */
  UI.skeleton = () =>
    h("div", { class: "skeleton-page", "aria-busy": "true", "aria-label": "Loading" },
      h("div", { class: "skeleton line title" }),
      h("div", { class: "cards" }, [1, 2, 3, 4].map(() => h("div", { class: "skeleton card-skel" }))),
      h("div", { class: "skeleton block" }));

  /** A form: fields = [{name, label, type, placeholder, value, options}] ; onsubmit(values) */
  UI.form = function (fields, submitLabel, onsubmit) {
    const inputs = {};
    const els = fields.map((f) => {
      const input = f.options
        ? h("select", {}, f.options.map((o) => h("option", { value: o, text: o, selected: o === f.value })))
        : h("input", { type: f.type || "text", placeholder: f.placeholder || "", value: f.value === undefined ? "" : f.value, autocomplete: "off" });
      inputs[f.name] = input;
      return h("label", {}, f.label, input);
    });
    const button = h("button", { class: "primary", type: "submit", text: submitLabel });
    const form = h("form", { class: "inline" }, els, button);
    form.addEventListener("submit", async (e) => {
      e.preventDefault();
      const values = {};
      for (const [k, el] of Object.entries(inputs)) values[k] = el.value.trim();
      button.disabled = true;
      try { await onsubmit(values); } catch (err) { UI.toast(err.message || String(err), true); }
      button.disabled = false;
    });
    return form;
  };

  /** Turn "1250.50" into 125050 (minor units). Returns null for anything that is not a plain amount. */
  UI.toMinor = function (text, digits) {
    digits = digits === undefined ? 2 : digits;
    if (!/^\d+(\.\d+)?$/.test(text)) return null;
    const [whole, frac = ""] = text.split(".");
    if (frac.length > digits) return null;
    return Number(whole) * Math.pow(10, digits) + Number((frac + "0".repeat(digits)).slice(0, digits) || 0);
  };

  // ---------- talking to the server ----------

  /** A tiny client for the API using a bearer token kept only in this tab. */
  UI.client = function (storageKey) {
    const get = () => sessionStorage.getItem(storageKey) || "";
    async function call(method, path, body, extra) {
      const headers = Object.assign({ Authorization: "Bearer " + get() }, extra || {});
      if (body !== undefined) headers["Content-Type"] = "application/json";
      const res = await fetch(path, { method, headers, body: body === undefined ? undefined : JSON.stringify(body) });
      const text = await res.text();
      let data = null;
      try { data = text ? JSON.parse(text) : null; } catch (_) { data = text; }
      if (!res.ok) {
        const err = new Error((data && data.error) || res.status + " " + res.statusText);
        err.status = res.status;
        throw err;
      }
      return data;
    }
    return {
      token: get,
      set: (t) => sessionStorage.setItem(storageKey, t),
      clear: () => sessionStorage.removeItem(storageKey),
      get: (p) => call("GET", p),
      post: (p, b, extra) => call("POST", p, b === undefined ? {} : b, extra),
      put: (p, b) => call("PUT", p, b),
      del: (p) => call("DELETE", p),
    };
  };

  // ---------- light and dark ----------

  /** "light", "dark", or "" (follow the computer). Remembered in this browser. */
  const savedTheme = () => { try { return localStorage.getItem("ui-theme") || ""; } catch (_) { return ""; } };
  const isDark = () => (savedTheme() ? savedTheme() === "dark" : window.matchMedia && window.matchMedia("(prefers-color-scheme: dark)").matches);
  function applyTheme() {
    const t = savedTheme();
    if (t) document.documentElement.setAttribute("data-theme", t);
    else document.documentElement.removeAttribute("data-theme");
  }
  applyTheme();

  // ---------- the page frame ----------

  /**
   The whole page: side menu, top bar, sign-in screen.
   pages = {Name: async (rootElement, api, render) => void}; title, tagline and points are used on the sign-in screen.
  */
  UI.app = function ({ title, storageKey, tokenLabel, check, pages, headerExtra, tagline, points }) {
    const api = UI.client(storageKey);
    const root = document.getElementById("app");
    let current = null;
    let showing = null; // redraws whatever is on screen (so the theme button can refresh the icons)

    function toggleTheme() {
      try { localStorage.setItem("ui-theme", isDark() ? "light" : "dark"); } catch (_) { /* private window: just do not remember it */ }
      applyTheme();
      if (showing) showing();
    }

    const brandMark = () => h("span", { class: "mark" }, UI.icon("building", 20));
    const themeButton = () =>
      h("button", { class: "icon-btn", "aria-label": "Switch light or dark", title: "Light or dark", onclick: toggleTheme }, UI.icon(isDark() ? "sun" : "moon", 18));

    function loginScreen(message) {
      showing = () => loginScreen(message);
      const form = UI.form([{ name: "token", label: tokenLabel, type: "password" }], "Sign in", async (v) => {
        api.set(v.token);
        try { await check(api); render(); } catch (e) { api.clear(); loginScreen(e.status === 401 ? "That is not a valid " + tokenLabel + "." : e.message); }
      });
      root.replaceChildren(
        h("div", { class: "auth" },
          h("section", { class: "auth-brand" },
            h("div", { class: "brand" }, brandMark(), h("span", { class: "brand-text" }, h("b", { text: "Infinity Rail" }))),
            h("h1", { text: tagline || title }),
            h("ul", { class: "points" }, (points || []).map((p) => h("li", {}, UI.icon("check", 16), h("span", { text: p })))),
            h("p", { class: "small", text: "Test mode uses fake money and a simulated bank." })),
          h("section", { class: "auth-card" },
            h("div", { class: "row end" }, themeButton()),
            h("h2", { text: title }),
            h("p", { class: "muted", text: "Paste your " + tokenLabel + ". It stays in this browser tab only and is cleared when you sign out or close the tab." }),
            message ? h("p", { class: "notice bad", role: "alert", text: message }) : null,
            form)));
      const field = root.querySelector(".auth-card input");
      if (field) field.focus();
    }

    async function render() {
      showing = () => render();
      const names = Object.keys(pages);
      const hash = (location.hash || "#" + names[0]).slice(1);
      current = names.includes(hash) ? hash : names[0];

      const nav = h("nav", { class: "nav", "aria-label": "Sections" }, names.map((n) =>
        h("a", { href: "#" + n, class: "nav-item" + (n === current ? " active" : ""), "aria-current": n === current ? "page" : null },
          UI.icon(PAGE_ICONS[n] || "grid", 18), h("span", { class: "label", text: n }))));
      const side = h("aside", { class: "side" },
        h("div", { class: "brand" }, brandMark(), h("span", { class: "brand-text" }, h("b", { text: "Infinity Rail" }), h("small", { text: title }))),
        nav,
        h("div", { class: "side-foot" }, themeButton(),
          h("button", { class: "icon-btn", "aria-label": "Sign out", title: "Sign out", onclick: () => { api.clear(); loginScreen(); } }, UI.icon("logout", 18))));

      const extra = headerExtra ? await headerExtra(api).catch(() => null) : null;
      const top = h("header", { class: "topbar" }, h("span", { class: "crumb", text: title + " / " + current }), h("span", { class: "spacer" }), extra);
      const main = h("main", {}, UI.skeleton());
      root.replaceChildren(h("div", { class: "shell" }, side, h("div", { class: "col" }, top, main)));
      try {
        const page = h("div", { class: "page" });
        await pages[current](page, api, render);
        main.replaceChildren(page);
      } catch (e) {
        if (e.status === 401 || e.status === 403) { api.clear(); loginScreen(e.message); return; }
        main.replaceChildren(h("div", { class: "panel" }, h("h2", { text: "Something went wrong" }), h("p", { text: e.message })));
      }
    }

    window.addEventListener("hashchange", () => api.token() && render());
    if (api.token()) check(api).then(render).catch((e) => { api.clear(); loginScreen(e.status === 401 ? "" : e.message); });
    else loginScreen();
    return { api, render };
  };
})();
