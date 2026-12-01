/* Client portal: a company sees and runs its own customers, accounts, payouts and webhooks. */
(function () {
  "use strict";
  const { h, table, card, status, money, when, toast, modal, form, ask, confirm } = UI;
  let me = null; // who this key is (filled at sign-in)
  const test = () => me && !me.livemode;
  const run = (render) => async (fn) => { try { await fn(); await render(); } catch (e) { toast(e.message, true); } };
  const id8 = (id) => UI.copyable(id, String(id).slice(0, 8));
  const key = () => "ui-" + (crypto.randomUUID ? crypto.randomUUID() : Date.now() + "-" + Math.random());

  const pages = {
    Overview: async (root, api) => {
      const [accounts, payouts, collections] = await Promise.all([api.get("/v1/accounts?limit=200"), api.get("/v1/payouts?limit=200"), api.get("/v1/collections?limit=200")]);
      const inr = accounts.filter((a) => a.currency === "INR").reduce((s, a) => s + a.balance_minor, 0);
      const s = me.settings;
      root.append(h("h2", { text: s.name }),
        test() ? h("p", { class: "notice" }, "You are using a ", h("b", { text: "test" }), " key: fake money and a simulated bank. Nothing here is real.") : null,
        h("div", { class: "cards" },
          card(accounts.length, "accounts", "", "wallet"), card(money(inr), "held in INR accounts", "", "card"),
          card(payouts.filter((p) => p.status === "review").length, "payouts waiting on the bank", payouts.some((p) => p.status === "review") ? "bad" : "good", "alert"),
          card(payouts.filter((p) => p.status === "processing").length, "payouts processing", "", "up"),
          card(collections.filter((c) => c.status === "pending").length, "collect requests pending", "", "down"),
          card(accounts.filter((a) => a.status === "frozen").length, "frozen accounts", "", "shield")),
        h("div", { class: "panel" }, h("h3", { text: "Your limits and pricing" }), table([{ label: "Setting", key: "k" }, { label: "Value", key: "v" }], [
          { k: "Largest single payout", v: s.max_payout_minor === null ? "no client-wide limit" : money(s.max_payout_minor) },
          { k: "Payouts per 24 hours", v: s.daily_payout_limit_minor === null ? "no client-wide limit" : money(s.daily_payout_limit_minor) },
          { k: "Customers without KYC may send per 24 hours", v: s.unverified_daily_limit_minor === null ? "no special limit" : money(s.unverified_daily_limit_minor) },
          { k: "API requests per minute per key", v: s.api_rate_limit_per_min === null ? "1,200 (default)" : String(s.api_rate_limit_per_min) },
          { k: "Fees", v: s.fee_mode },
        ])));
    },

    Customers: async (root, api, render) => {
      const r = run(render);
      const list = await api.get("/v1/customers?limit=100");
      root.append(h("h2", { text: "Customers" }),
        h("div", { class: "panel" }, h("h3", { text: "Add a customer" }),
          form([{ name: "ref", label: "Your id for them" }, { name: "name", label: "Name" }], "Add", (v) => r(async () => { await api.post("/v1/customers", { external_ref: v.ref, name: v.name }); toast("Added"); }))),
        h("div", { class: "panel" }, table([
          { label: "Name", key: "name" }, { label: "Your id", key: "external_ref", mono: true }, { label: "KYC", render: (c) => status(c.kyc_status) },
          { label: "Set KYC", render: (c) => h("select", { onchange: (e) => r(async () => { await api.post("/v1/customers/" + c.id + "/kyc", { status: e.target.value }); toast("KYC updated"); }) },
              ["unverified", "pending", "verified", "rejected"].map((o) => h("option", { value: o, text: o, selected: o === c.kyc_status }))) },
          { label: "", render: (c) => h("button", { class: "small", text: "Open account", onclick: () => r(async () => {
              const answers = await ask("Open an account for " + c.name, "", [{ name: "currency", label: "Currency (for example INR)", value: "INR" }], "Open account");
              if (!answers || !answers.currency) return;
              await api.post("/v1/customers/" + c.id + "/accounts", { currency: answers.currency.toUpperCase() }); toast("Account opened"); }) }) },
        ], list, "No customers yet. Add your first one above.", { search: true })));
    },

    Accounts: async (root, api, render) => {
      const r = run(render);
      const list = await api.get("/v1/accounts?limit=200");
      root.append(h("h2", { text: "Accounts" }), h("div", { class: "panel" }, table([
        { label: "Account", render: (a) => id8(a.id) }, { label: "Holder", key: "owner" }, { label: "Status", render: (a) => status(a.status) },
        { label: "Balance", num: true, render: (a) => money(a.balance_minor, a.minor_unit_digits, a.currency) },
        { label: "Limits", render: (a) => (a.per_txn_limit_minor || a.daily_limit_minor) ? "≤ " + (a.per_txn_limit_minor ? money(a.per_txn_limit_minor, a.minor_unit_digits) : "∞") + " each, " + (a.daily_limit_minor ? money(a.daily_limit_minor, a.minor_unit_digits) : "∞") + " / day" : "none" },
        { label: "", render: (a) => h("div", { class: "row" },
          h("button", { class: "small", text: "Statement", onclick: () => statement(api, a) }),
          a.status === "active" ? h("button", { class: "small", text: "Freeze", onclick: () => r(async () => {
            const answers = await ask("Freeze this account?", "It can still receive money but cannot send any.", [{ name: "reason", label: "Reason" }], "Freeze");
            if (!answers) return;
            await api.post("/v1/accounts/" + a.id + "/freeze", { reason: answers.reason }); }) }) : null,
          a.status === "frozen" ? h("button", { class: "small", text: "Unfreeze", onclick: () => r(async () => { await api.post("/v1/accounts/" + a.id + "/unfreeze"); }) }) : null,
          a.status !== "closed" ? h("button", { class: "small", text: "Limits", onclick: () => r(async () => {
            const answers = await ask("Limits for " + a.owner, "Amounts in the smallest unit (paise). Leave blank for no limit.",
              [{ name: "per", label: "Largest single payment", value: a.per_txn_limit_minor }, { name: "day", label: "Largest total per 24 hours", value: a.daily_limit_minor }], "Save limits");
            if (!answers) return;
            await api.put("/v1/accounts/" + a.id + "/limits", { per_txn_limit_minor: answers.per === "" ? null : Number(answers.per), daily_limit_minor: answers.day === "" ? null : Number(answers.day) }); }) }) : null,
          a.status !== "closed" ? h("button", { class: "small danger", text: "Close", onclick: () => r(async () => {
            if (await confirm("Close this account?", "This cannot be undone. The balance must be zero.", "Close account", true)) await api.post("/v1/accounts/" + a.id + "/close"); }) }) : null) },
      ], list, "No accounts yet. Add a customer first.", { search: true })));
    },

    Payouts: async (root, api, render) => {
      const r = run(render);
      const [accounts, payouts] = await Promise.all([api.get("/v1/accounts?limit=200"), api.get("/v1/payouts?limit=100")]);
      const open = accounts.filter((a) => a.status === "active" && a.currency === "INR");
      const kind = h("select", {}, ["upi", "imps", "neft", "rtgs"].map((o) => h("option", { value: o, text: o })));
      const from = h("select", {}, open.map((a) => h("option", { value: a.id, text: a.owner + " · " + String(a.id).slice(0, 8) + " · " + money(a.balance_minor) })));
      const amount = h("input", { placeholder: "250.00" }), vpa = h("input", { placeholder: "asha@okbank" });
      const number = h("input", { placeholder: "account number" }), ifsc = h("input", { placeholder: "HDFC0001234" }), name = h("input", { placeholder: "beneficiary name" });
      const preview = h("div", { class: "muted small" });
      const dest = () => kind.value === "upi" ? { vpa: vpa.value.trim() } : { account_number: number.value.trim(), ifsc: ifsc.value.trim().toUpperCase(), name: name.value.trim() };
      const quote = async () => { const m = UI.toMinor(amount.value.trim()); if (!m) { preview.textContent = ""; return; }
        try { const q = await api.get("/v1/fees/quote?rail=" + kind.value + "&amount_minor=" + m); preview.textContent = q.fee_minor ? "Fee " + money(q.fee_minor) + " (" + q.mode + ")" : "No fee"; } catch (_) { preview.textContent = ""; } };
      amount.addEventListener("input", quote); kind.addEventListener("change", quote);
      const send = h("button", { class: "primary", text: "Send payout", onclick: () => r(async () => {
        const m = UI.toMinor(amount.value.trim()); if (!m) throw new Error("Enter an amount like 250.00");
        const p = await api.post("/v1/payouts", { account_id: from.value, amount_minor: m, rail: kind.value, destination: dest() }, { "Idempotency-Key": key() });
        toast("Payout " + p.status); }) });
      root.append(h("h2", { text: "Payouts" }), h("div", { class: "panel" }, h("h3", { text: "New payout" }),
        open.length ? h("div", { class: "row" }, h("label", {}, "From", from), h("label", {}, "Rail", kind), h("label", {}, "Amount (INR)", amount), h("label", {}, "UPI address", vpa),
          h("label", {}, "Account no. (IMPS/NEFT/RTGS)", number), h("label", {}, "IFSC", ifsc), h("label", {}, "Name", name), send) : h("div", { class: "empty", text: "You need an active INR account first." }),
        preview,
        test() ? h("p", { class: "muted small", text: "Sandbox tricks: a UPI address ending @fail is refused, @pending stays processing, @timeout never answers, @down looks like the bank being offline." }) : null),
        h("div", { class: "panel" }, table([
          { label: "Payout", render: (p) => id8(p.id) }, { label: "When", render: (p) => UI.ago(p.created_at) }, { label: "Rail", key: "rail" },
          { label: "Amount", num: true, render: (p) => money(p.amount_minor) }, { label: "Fee", num: true, render: (p) => p.fee_minor ? money(p.fee_minor) : "" },
          { label: "Status", render: (p) => status(p.status) }, { label: "Reference", key: "rail_reference", mono: true },
          { label: "", render: (p) => p.status === "processing" && test() ? h("div", { class: "row" },
            h("button", { class: "small", text: "Settle", onclick: () => r(async () => { await api.post("/v1/sandbox/payouts/" + p.id + "/settle"); }) }),
            h("button", { class: "small", text: "Fail", onclick: () => r(async () => { await api.post("/v1/sandbox/payouts/" + p.id + "/fail"); }) })) :
            p.status === "review" ? h("span", { class: "muted small", text: "The operator is checking with the bank" }) : null },
        ], payouts, "No payouts yet.", { search: true })));
    },

    Collections: async (root, api, render) => {
      const r = run(render);
      const [accounts, list] = await Promise.all([api.get("/v1/accounts?limit=200"), api.get("/v1/collections?limit=100")]);
      const open = accounts.filter((a) => a.status !== "closed" && a.currency === "INR");
      root.append(h("h2", { text: "Collections" }), h("div", { class: "panel" }, h("h3", { text: "Ask someone to pay (UPI collect request)" }),
        open.length ? form([{ name: "account", label: "Into account", options: open.map((a) => a.id) }, { name: "payer", label: "Payer UPI address", placeholder: "payer@okbank" }, { name: "amount", label: "Amount (INR)", placeholder: "500.00" }], "Send request", (v) =>
          r(async () => { const m = UI.toMinor(v.amount); if (!m) throw new Error("Enter an amount like 500.00");
            const c = await api.post("/v1/collections", { account_id: v.account, amount_minor: m, payer_vpa: v.payer }, { "Idempotency-Key": key() }); toast("Request " + c.status); }))
          : h("div", { class: "empty", text: "You need an INR account first." })),
        h("div", { class: "panel" }, table([
          { label: "Request", render: (c) => id8(c.id) }, { label: "When", render: (c) => UI.ago(c.created_at) }, { label: "Payer", render: (c) => c.payer.vpa },
          { label: "Amount", num: true, render: (c) => money(c.amount_minor) }, { label: "Fee", num: true, render: (c) => c.fee_minor ? money(c.fee_minor) : "" }, { label: "Status", render: (c) => status(c.status) },
          { label: "", render: (c) => c.status === "pending" && test() ? h("div", { class: "row" },
            h("button", { class: "small", text: "Payer approves", onclick: () => r(async () => { await api.post("/v1/sandbox/collections/" + c.id + "/succeed"); }) }),
            h("button", { class: "small", text: "Payer declines", onclick: () => r(async () => { await api.post("/v1/sandbox/collections/" + c.id + "/fail"); }) })) : null },
        ], list, "No collect requests yet.")));
    },

    Events: async (root, api) => {
      const events = await api.get("/v1/events?limit=100");
      root.append(h("h2", { text: "Events and webhook delivery" }),
        h("p", { class: "muted", text: "delivered = your server answered 2xx. pending = being retried. failed = gave up after 12 tries (read it here instead). skipped = you had no webhook URL." }),
        h("div", { class: "panel" }, table([
          { label: "#", key: "seq" }, { label: "When", render: (e) => UI.ago(e.created_at) }, { label: "Type", key: "type" }, { label: "Delivery", render: (e) => status(e.status) },
          { label: "Tries", num: true, key: "attempts" },
          { label: "", render: (e) => h("button", { class: "small", text: "Body", onclick: () => modal("Event " + e.id, h("pre", { class: "mono pre", text: JSON.stringify(e.payload, null, 2) })) }) },
        ], events, "Nothing has happened yet.", { search: true })));
    },

    Developers: async (root, api) => {
      const secretSlot = h("div", {}, h("div", { class: "keybox muted", text: "hidden" }));
      root.append(h("h2", { text: "Developers" }),
        h("div", { class: "panel" }, h("h3", { text: "Your key" }), h("p", {}, "Mode: ", h("span", { class: "badge " + (me.livemode ? "live" : "test"), text: me.livemode ? "live" : "test" }), "  Key id: ", h("span", { class: "mono", text: me.key_id }))),
        h("div", { class: "panel" }, h("h3", { text: "Webhook signing secret" }),
          h("p", { class: "muted small", text: "We sign every webhook with this secret. Check X-Bank-Signature before trusting a message (see docs/INTEGRATION.md)." }),
          secretSlot, h("button", { text: "Show secret", onclick: async () => { try { secretSlot.replaceChildren(UI.secretBox((await api.get("/v1/webhook-secret")).secret)); } catch (e) { toast(e.message, true); } } })),
        test() ? h("div", { class: "panel" }, h("h3", { text: "Sandbox: add pretend money" }),
          form([{ name: "id", label: "Account id" }, { name: "amount", label: "Amount", placeholder: "1000.00" }], "Add money", async (v) => {
            const m = UI.toMinor(v.amount); if (!m) throw new Error("Enter an amount like 1000.00");
            await api.post("/v1/sandbox/accounts/" + v.id + "/fund", { amount_minor: m }); toast("Added"); })) : null);
    },

    Billing: async (root, api) => {
      const [fees, lines] = await Promise.all([api.get("/v1/fees"), api.get("/v1/billing")]);
      root.append(h("h2", { text: "Fees and billing" }),
        h("div", { class: "panel" }, h("h3", { text: "Your fee schedule (mode: " + fees.mode + ")" }),
          table([{ label: "Rail", key: "rail" }, { label: "Fixed", num: true, key: "fixed_minor" }, { label: "Percent", num: true, render: (r) => r.bps / 100 + "%" }, { label: "Min", num: true, key: "min_minor" }, { label: "Max", num: true, render: (r) => r.max_minor === null ? "" : r.max_minor }],
            Object.entries(fees.rules).map(([rail, rule]) => Object.assign({ rail }, rule)), "No fees.")),
        h("div", { class: "panel" }, h("h3", { text: "Last 30 days" }),
          table([{ label: "Rail", key: "rail" }, { label: "Items", num: true, key: "count" }, { label: "Volume", num: true, render: (l) => money(l.volume_minor) },
                 { label: "Fees", num: true, render: (l) => money(l.fees_minor) }, { label: "Given back", num: true, render: (l) => money(l.reversed_minor) }], lines, "No fees charged in this period.")));
    },
  };

  async function statement(api, account) {
    const data = await api.get("/v1/accounts/" + account.id + "/transactions?limit=100");
    modal.wide("Statement: " + account.owner, table([
      { label: "When", render: (t) => UI.whenCell(t.created_at) }, { label: "Kind", key: "kind" },
      { label: "Amount", num: true, render: (t) => money(t.amount_minor, account.minor_unit_digits) }, { label: "Balance after", num: true, render: (t) => money(t.balance_after_minor, account.minor_unit_digits) },
    ], data.transactions, "No transactions yet."));
  }

  UI.app({
    title: "Client portal", storageKey: "portal-key", tokenLabel: "API key (bk_test_… or bk_live_…)",
    tagline: "Your bank, through an API",
    points: ["Customers, accounts and payouts in one place", "Test safely with a simulated bank", "Signed webhooks tell your server what happened"],
    check: async (api) => { me = await api.get("/v1/me"); },
    headerExtra: async () => me ? h("span", { class: "badge " + (me.livemode ? "live" : "test"), text: me.livemode ? "LIVE" : "TEST" }) : null,
    pages,
  });
})();
