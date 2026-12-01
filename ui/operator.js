/* Operator dashboard: onboard clients, resolve what needs a person, watch the system. */
(function () {
  "use strict";
  const { h, table, card, status, money, when, toast, modal, form, ask, confirm } = UI;
  const RAILS = ["upi", "imps", "neft", "rtgs", "collect"];

  const reloadable = (render) => async (fn) => { try { await fn(); await render(); } catch (e) { toast(e.message, true); } };

  const pages = {
    Overview: async (root, api) => {
      const o = await api.get("/admin/overview");
      const chain = h("div", { class: "muted", text: "Ledger not checked yet." });
      root.append(
        h("h2", { text: "Overview" }),
        h("div", { class: "cards" },
          card(o.tenants_active, "active clients", "", "users"),
          card(o.tenants_suspended, "suspended clients", o.tenants_suspended ? "warn" : "", "alert"),
          card(o.payouts_in_review, "payouts waiting for a person", o.payouts_in_review ? "bad" : "good", "alert"),
          card(o.collections_pending, "collect requests pending", "", "down"),
          card(o.webhooks_pending, "webhooks queued", "", "bell"),
          card(o.webhooks_failed, "webhooks given up", o.webhooks_failed ? "bad" : "good", "bell"),
          card(o.accounts_frozen, "frozen accounts", o.accounts_frozen ? "warn" : "", "shield")),
        h("div", { class: "panel" }, h("h3", { text: "Payouts in the last 24 hours" }),
          table([{ label: "Status", render: (r) => status(r[0]) }, { label: "Count", num: true, get: (r) => r[1] }], Object.entries(o.payouts_24h), "No payouts in the last 24 hours.")),
        h("div", { class: "panel" }, h("h3", { text: "Ledger integrity" }), chain,
          h("button", { text: "Verify the whole ledger now", onclick: async () => {
            chain.textContent = "Checking...";
            try {
              const s = await api.get("/chain/verify");
              chain.textContent = (s.valid ? "VALID" : "BROKEN") + ": " + s.blocks + " blocks, " + s.anchors_checked + " anchors checked. Head " + s.head_hash;
              chain.className = "mono " + (s.valid ? "" : "status failed");
            } catch (e) { chain.textContent = e.message; }
          } })));
    },

    Clients: async (root, api, render) => {
      const run = reloadable(render);
      const tenants = await api.get("/admin/tenants");
      root.append(h("h2", { text: "Client companies" }),
        h("div", { class: "panel" }, h("h3", { text: "Onboard a client" }),
          form([{ name: "name", label: "Company name" }, { name: "url", label: "Webhook URL (https, optional)" }], "Create client", (v) =>
            run(async () => { await api.post("/admin/tenants", { name: v.name, webhook_url: v.url || null }); toast("Client created. Now create its API keys."); }))),
        h("div", { class: "panel" }, table([
          { label: "Name", key: "name" }, { label: "Status", render: (t) => status(t.status) },
          { label: "Webhook", key: "webhook_url", mono: true }, { label: "Id", key: "id", mono: true, copy: true },
          { label: "", render: (t) => h("button", { class: "small", text: "Manage", onclick: () => manage(api, t, render) }) },
        ], tenants, "No clients yet.", { search: true })));
    },

    Review: async (root, api, render) => {
      const run = reloadable(render);
      const items = await api.get("/admin/review");
      const ACTIONS = {
        payment: ["credit", "reject"], refund: ["confirm_processed", "mark_failed"], dispute: ["retry_hold", "dismiss"],
        upi_confirmation: ["credit", "dismiss"], payout: ["confirm_settled", "mark_failed"],
      };
      root.append(h("h2", { text: "Waiting for a person" }),
        h("p", { class: "muted", text: "Each item is money in an unclear state. Check the real outcome with the bank or provider BEFORE choosing. Every decision is written to the audit log." }),
        h("div", { class: "panel" }, table([
          { label: "Kind", key: "kind" }, { label: "Amount", num: true, render: (i) => money(i.amount_minor, 2, i.currency) },
          { label: "Reference", key: "provider_id", mono: true }, { label: "Why", key: "reason" },
          { label: "Decide", render: (i) => h("div", { class: "row" }, (ACTIONS[i.kind] || []).map((a) => h("button", { class: "small", text: a, onclick: () => run(async () => {
            // Ask for a reason (and, for one case, the account to credit) in a pop-up, then send the decision.
            const needsAccount = i.kind === "upi_confirmation" && a === "credit";
            const fields = (needsAccount ? [{ name: "account_id", label: "INR account (id) that should receive the money" }] : []).concat([{ name: "note", label: "Why? (kept in the audit log)" }]);
            const answers = await ask("Decide: " + a, "Check the real outcome with the bank or provider first. This cannot be undone.", fields, "Confirm");
            if (!answers || (needsAccount && !answers.account_id)) return;
            const body = { action: a, note: answers.note || "" };
            if (needsAccount) body.account_id = answers.account_id;
            await api.post("/admin/review/" + i.kind + "/" + i.id + "/resolve", body);
            toast("Resolved");
          }) }))) },
        ], items, "Nothing is waiting for a person.")));
    },

    Owed: async (root, api, render) => {
      const run = reloadable(render);
      const list = await api.get("/admin/receivables?open=true");
      root.append(h("h2", { text: "Money customers owe the bank" }),
        h("div", { class: "panel" }, table([
          { label: "Account", key: "account_id", mono: true, copy: true }, { label: "Owed", num: true, render: (r) => money(r.amount_minor - r.collected_minor) },
          { label: "Of", num: true, render: (r) => money(r.amount_minor) }, { label: "Source", key: "source" }, { label: "Why", key: "reason" },
          { label: "", render: (r) => h("div", { class: "row" },
            h("button", { class: "small", text: "Collect now", onclick: () => run(async () => { await api.post("/admin/receivables/" + r.id + "/collect"); toast("Collected what the balance allows"); }) }),
            h("button", { class: "small danger", text: "Write off", onclick: () => run(async () => {
              const answers = await ask("Write this off?", "The customer will no longer owe it. Say why; it is kept in the audit log.", [{ name: "note", label: "Why is this being written off?" }], "Write off");
              if (!answers || !answers.note) return;
              await api.post("/admin/receivables/" + r.id + "/write-off", { note: answers.note }); }) })) },
        ], list, "Nobody owes anything.")));
    },

    Banks: async (root, api, render) => {
      const run = reloadable(render);
      const status_ = await api.get("/admin/rails");
      root.append(h("h2", { text: "Bank connections and routing" }),
        h("p", { class: "muted", text: "Payments go to the cheapest healthy bank that accepts the amount. The next bank is tried ONLY when the first provably did not receive the payment." }),
        h("div", { class: "panel" }, table([
          { label: "Rail", key: "rail" }, { label: "Bank", key: "adapter" }, { label: "On", render: (r) => status(r.enabled ? "active" : "suspended") },
          { label: "Priority", num: true, key: "priority" }, { label: "Cost", num: true, render: (r) => r.cost_fixed_minor + " + " + (r.cost_bps / 100) + "%" },
          { label: "Range", render: (r) => money(r.min_minor) + " – " + (r.max_minor === null ? "no limit" : money(r.max_minor)) },
          { label: "Health", render: (r) => status(r.circuit_open ? "failed" : "active") },
        ], status_, "No live bank is connected. Only the sandbox works. See docs/RAILS.md.")),
        h("div", { class: "panel" }, h("h3", { text: "Change a route" }),
          form([{ name: "rail", label: "Rail", options: ["upi", "imps", "neft", "rtgs"] }, { name: "adapter", label: "Bank (adapter name)" },
                { name: "priority", label: "Priority (low first)", value: "100" }, { name: "enabled", label: "Enabled", options: ["yes", "no"] },
                { name: "min", label: "Min amount (paise)", value: "0" }, { name: "max", label: "Max amount (paise, blank = none)" },
                { name: "fixed", label: "Bank charges us: fixed (paise)", value: "0" }, { name: "bps", label: "…plus percent", value: "0" }], "Save route", (v) =>
            run(async () => {
              await api.put("/admin/rails/routes", { rail: v.rail, adapter: v.adapter, priority: Number(v.priority), enabled: v.enabled === "yes",
                min_minor: Number(v.min), max_minor: v.max === "" ? null : Number(v.max), cost_fixed_minor: Number(v.fixed), cost_bps: Math.round(Number(v.bps) * 100) });
              toast("Route saved");
            }))));
    },

    Billing: async (root, api) => {
      const out = h("div", {});
      const load = async (days) => {
        const to = Math.floor(Date.now() / 1000) + 1, from = to - days * 86400;
        const data = await api.get("/admin/billing?from=" + from + "&to=" + to);
        out.replaceChildren(...(data.length ? data.map((t) => h("div", { class: "panel" }, h("h3", { text: t.tenant }),
          table([{ label: "Rail", key: "rail" }, { label: "Currency", key: "currency" }, { label: "Items", num: true, key: "count" },
                 { label: "Volume", num: true, render: (l) => money(l.volume_minor) }, { label: "Fees", num: true, render: (l) => money(l.fees_minor) },
                 { label: "Given back", num: true, render: (l) => money(l.reversed_minor) }], t.lines))) : [h("div", { class: "empty", text: "No live fees in this period." })]));
      };
      root.append(h("h2", { text: "Fees to invoice (live mode)" }),
        h("div", { class: "row" }, [7, 30, 90].map((d) => h("button", { text: "Last " + d + " days", onclick: () => load(d).catch((e) => toast(e.message, true)) }))), out);
      await load(30);
    },

    Accounts: async (root, api) => {
      root.append(h("h2", { text: "Freeze or unfreeze an account" }),
        h("p", { class: "muted", text: "A frozen account still receives money but sends none. What you freeze here, the client cannot unfreeze." }),
        h("div", { class: "panel" }, form([{ name: "id", label: "Account id" }, { name: "reason", label: "Reason (for a freeze)" }], "Freeze", async (v) => {
          await api.post("/admin/accounts/" + v.id + "/freeze", { reason: v.reason }); toast("Frozen");
        }), form([{ name: "id", label: "Account id" }], "Unfreeze", async (v) => { await api.post("/admin/accounts/" + v.id + "/unfreeze"); toast("Unfrozen"); })));
    },

    Audit: async (root, api) => {
      const rows = await api.get("/admin/audit?limit=200");
      root.append(h("h2", { text: "Audit log (newest first)" }), h("div", { class: "panel" }, table([
        { label: "When", render: (r) => UI.whenCell(r.at) }, { label: "Who", key: "actor", mono: true }, { label: "Action", key: "action" },
        { label: "Target", key: "target", mono: true }, { label: "Detail", mono: true, render: (r) => JSON.stringify(r.detail) },
      ], rows, "Nothing recorded yet.", { search: true })));
    },

    Ledger: async (root, api, render) => {
      const anchors = await api.get("/chain/anchors?limit=50");
      root.append(h("h2", { text: "Ledger anchors" }),
        h("p", { class: "muted", text: "An anchor is the ledger's fingerprint at one moment. Copies kept OUTSIDE the bank (scripts/publish_anchors.py) make it impossible to rewrite history unnoticed." }),
        h("div", { class: "row" }, h("button", { class: "primary", text: "Record an anchor now", onclick: async () => { try { await api.post("/admin/chain/anchor"); await render(); } catch (e) { toast(e.message, true); } } })),
        h("div", { class: "panel" }, table([{ label: "#", key: "id" }, { label: "Block", num: true, key: "head_index" }, { label: "When", render: (a) => UI.whenCell(a.created_at) }, { label: "Hash", key: "head_hash", mono: true, copy: true }], anchors, "No anchors yet.", { search: true })));
    },
  };

  function manage(api, tenant, render) {
    const body = h("div", {});
    const reload = async () => { try { await fill(); } catch (e) { toast(e.message, true); } };

    async function fill() {
      const [keys, fees, settings] = await Promise.all([api.get("/admin/tenants/" + tenant.id + "/api-keys"), api.get("/admin/tenants/" + tenant.id + "/fees"), api.get("/admin/tenants/" + tenant.id)]);
      const rules = fees.rules || {};
      const feeInputs = {};
      const feeRows = RAILS.map((rail) => {
        const r = rules[rail] || { fixed_minor: 0, bps: 0, min_minor: 0, max_minor: null };
        const mk = (v) => h("input", { class: "narrow", value: v === null ? "" : String(v) });
        feeInputs[rail] = { fixed: mk(r.fixed_minor), pct: mk(r.bps / 100), min: mk(r.min_minor), max: mk(r.max_minor) };
        return h("tr", {}, h("td", { text: rail }), ...["fixed", "pct", "min", "max"].map((k) => h("td", {}, feeInputs[rail][k])));
      });
      const mode = h("select", {}, ["none", "deduct", "invoice"].map((m) => h("option", { value: m, text: m, selected: m === fees.mode })));
      const lim = {};
      const limField = (key, label) => h("label", {}, label, (lim[key] = h("input", { placeholder: "no limit", value: settings[key] === null || settings[key] === undefined ? "" : String(settings[key]) })));
      body.replaceChildren(
        h("p", {}, status(tenant.status), " ", UI.copyable(tenant.id)),
        h("div", { class: "row" },
          h("button", { text: tenant.status === "active" ? "Suspend client" : "Reactivate client", onclick: async () => {
            try { tenant.status = tenant.status === "active" ? "suspended" : "active"; await api.post("/admin/tenants/" + tenant.id + "/status", { status: tenant.status }); toast("Updated"); await reload(); } catch (e) { toast(e.message, true); } } }),
          h("button", { text: "Rotate webhook secret", onclick: async () => {
            if (!(await confirm("Rotate the webhook secret?", "The old secret stops working at once. The client must be given the new one.", "Rotate", true))) return;
            try { const r = await api.post("/admin/tenants/" + tenant.id + "/webhook-secret/rotate"); modal("New webhook secret", h("p", { text: "Give this to the client. It is shown once." }), UI.secretBox(r.secret)); } catch (e) { toast(e.message, true); } } })),
        h("h3", { text: "Webhook URL" }),
        form([{ name: "url", label: "https URL (blank removes it)", value: tenant.webhook_url || "" }], "Save", async (v) => { await api.put("/admin/tenants/" + tenant.id + "/webhook-url", { url: v.url || null }); tenant.webhook_url = v.url; toast("Saved"); }),
        h("h3", { text: "API keys" }),
        table([{ label: "Name", key: "name" }, { label: "Mode", render: (k) => h("span", { class: "badge " + k.mode, text: k.mode }) }, { label: "Prefix", key: "prefix", mono: true },
               { label: "Last used", render: (k) => when(k.last_used_at) },
               { label: "", render: (k) => k.revoked_at ? status("closed") : h("button", { class: "small danger", text: "Revoke", onclick: async () => { try { await api.del("/admin/tenants/" + tenant.id + "/api-keys/" + k.id); await reload(); } catch (e) { toast(e.message, true); } } }) }], keys),
        form([{ name: "name", label: "Key name", value: "backend" }, { name: "mode", label: "Mode", options: ["test", "live"] }], "Create key", async (v) => {
          const r = await api.post("/admin/tenants/" + tenant.id + "/api-keys", { name: v.name, mode: v.mode });
          modal("API key created", h("p", { text: "Copy it now: it is shown ONCE and cannot be recovered." }), UI.secretBox(r.key)); await reload(); }),
        h("h3", { text: "Limits" }),
        h("p", { class: "muted small", text: "Amounts in paise. Blank = no limit. Unverified-customer cap: what a customer who has not passed KYC may send in 24 hours (0 = nothing)." }),
        h("div", { class: "row" }, limField("max_payout_minor", "Largest single payout"), limField("daily_payout_limit_minor", "Payouts per 24 h (all accounts)"),
          limField("unverified_daily_limit_minor", "Unverified customer, per 24 h"), limField("api_rate_limit_per_min", "API requests per minute per key"),
          h("button", { class: "primary", text: "Save limits", onclick: async () => {
            const n = (k) => (lim[k].value.trim() === "" ? null : Number(lim[k].value));
            try { await api.put("/admin/tenants/" + tenant.id + "/limits", { max_payout_minor: n("max_payout_minor"), daily_payout_limit_minor: n("daily_payout_limit_minor"),
              unverified_daily_limit_minor: n("unverified_daily_limit_minor"), api_rate_limit_per_min: n("api_rate_limit_per_min") }); toast("Limits saved"); } catch (e) { toast(e.message, true); } } })),
        h("h3", { text: "Fees charged to this client" }),
        h("p", { class: "muted small", text: "none = free. deduct = taken from the account with the payment. invoice = recorded and billed. Fee = fixed + percent of the amount, then min/max (paise). Saving replaces the whole schedule." }),
        h("label", {}, "Mode", mode),
        h("div", { class: "scroll" }, h("table", {}, h("thead", {}, h("tr", {}, ["Rail", "Fixed (paise)", "Percent", "Min", "Max"].map((t) => h("th", { text: t })))), h("tbody", {}, feeRows))),
        h("div", { class: "row mt-s" }, h("button", { class: "primary", text: "Save fees", onclick: async () => {
          const rulesOut = {};
          for (const rail of RAILS) { const f = feeInputs[rail]; const fixed = Number(f.fixed.value || 0), pct = Number(f.pct.value || 0);
            if (fixed || pct || Number(f.min.value || 0) || f.max.value !== "") rulesOut[rail] = { fixed_minor: fixed, bps: Math.round(pct * 100), min_minor: Number(f.min.value || 0), max_minor: f.max.value === "" ? null : Number(f.max.value) }; }
          try { await api.put("/admin/tenants/" + tenant.id + "/fees", { mode: mode.value, rules: rulesOut }); toast("Fees saved"); } catch (e) { toast(e.message, true); } } })));
    }
    const dialog = modal.wide("Manage: " + tenant.name, body);
    fill().catch((e) => toast(e.message, true));
    dialog.addEventListener("click", (e) => { if (e.target === dialog) render(); });
  }

  UI.app({
    title: "Operator console", storageKey: "operator-token", tokenLabel: "operator (admin) token",
    tagline: "The bank's control room",
    points: ["See what needs a person, at a glance", "Onboard clients, set limits and fees", "Every action is written to the audit log first"],
    check: (api) => api.get("/admin/overview"), pages,
  });
})();
