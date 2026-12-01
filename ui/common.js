/* Shared helpers for both dashboards. Everything is built with textContent and
   createElement: data from the server is NEVER put into the page as HTML. */
(function () {
  "use strict";
  const UI = (window.UI = {});

  /** h("div", {class: "x", onclick: fn}, child, "text", ...) */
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

  UI.status = (s) => h("span", { class: "status " + String(s), text: s });

  UI.toast = function (message, bad) {
    const el = h("div", { class: "toast" + (bad ? " bad" : ""), text: message });
    document.body.append(el);
    setTimeout(() => el.remove(), bad ? 6000 : 3500);
  };

  UI.modal = function (title, ...body) {
    const back = h("div", { class: "modal-back", onclick: (e) => e.target === back && back.remove() });
    const box = h("div", { class: "modal" }, h("h2", { text: title }), ...body, h("div", { class: "row mt" }, h("button", { text: "Close", onclick: () => back.remove() })));
    back.append(box);
    document.body.append(back);
    return back;
  };

  /** table([{key|get, label, num, mono, render}], rows, empty text) */
  UI.table = function (cols, rows, emptyText) {
    if (!rows || rows.length === 0) return h("div", { class: "empty", text: emptyText || "Nothing here yet." });
    const head = h("tr", {}, cols.map((c) => h("th", { class: c.num ? "num" : "", text: c.label })));
    const body = rows.map((row) =>
      h("tr", {}, cols.map((c) => {
        const value = c.render ? c.render(row) : c.get ? c.get(row) : row[c.key];
        return h("td", { class: (c.num ? "num " : "") + (c.mono ? "mono" : "") }, value === null || value === undefined ? "" : value);
      }))
    );
    return h("div", { class: "scroll" }, h("table", {}, h("thead", {}, head), h("tbody", {}, body)));
  };

  UI.card = (n, l, kind) => h("div", { class: "card " + (kind || "") }, h("div", { class: "n", text: n }), h("div", { class: "l", text: l }));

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

  /** Page frame: header, tabs, login. `pages` = {name: async (root) => void}. */
  UI.app = function ({ title, storageKey, tokenLabel, check, pages, headerExtra }) {
    const api = UI.client(storageKey);
    const root = document.getElementById("app");
    let current = null;

    function loginScreen(message) {
      root.replaceChildren(
        h("div", { class: "login panel" },
          h("h2", { text: title }),
          h("p", { text: "Paste your " + tokenLabel + ". It stays in this browser tab only and is cleared when you sign out or close the tab." }),
          message ? h("p", { class: "status failed", text: message }) : null,
          UI.form([{ name: "token", label: tokenLabel, type: "password" }], "Sign in", async (v) => {
            api.set(v.token);
            try { await check(api); render(); } catch (e) { api.clear(); loginScreen(e.status === 401 ? "That is not a valid " + tokenLabel + "." : e.message); }
          })
        )
      );
    }

    async function render() {
      const names = Object.keys(pages);
      const hash = (location.hash || "#" + names[0]).slice(1);
      current = names.includes(hash) ? hash : names[0];
      const tabs = h("nav", { class: "tabs" }, names.map((n) => h("a", { href: "#" + n, class: n === current ? "active" : "", text: n })));
      const extra = headerExtra ? await headerExtra(api).catch(() => null) : null;
      const top = h("header", { class: "top" }, h("h1", { text: title }), extra, h("span", { class: "spacer" }),
        h("button", { class: "small", text: "Sign out", onclick: () => { api.clear(); loginScreen(); } }));
      const main = h("main", {}, h("div", { class: "empty", text: "Loading..." }));
      root.replaceChildren(top, tabs, main);
      try {
        const page = h("div", {});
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
