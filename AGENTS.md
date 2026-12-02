# AGENTS.md: bank-platform

Instructions for any coding agent or contributor (Claude, GPT/Codex, Gemini, Copilot, Cursor, or a person). This file is the single source of truth; `CLAUDE.md`, `GEMINI.md` and `.github/copilot-instructions.md` only point here.

## What this is
A multi-tenant banking service in Rust (axum, sqlx, PostgreSQL). Tenants (client companies) call a small API; a bank-rail adapter trait sits behind payouts and collections; a sandbox simulates the bank. Read `README.md` first, then the handbook in the `bank-docs` repo (`developer/`).

## Commands (CI runs exactly these)
```bash
cargo fmt --check
cargo clippy --all-targets --locked -- -D warnings
DATABASE_URL=postgres://postgres:PASSWORD@localhost:5432/postgres cargo test --locked   # needs a real PostgreSQL 17
```
No local Rust? Run them in Docker: `rust:1` for cargo and `postgres:17-alpine` for the database, on one Docker network.
Tests use `#[sqlx::test]`, so each test gets its own fresh database.

## The six rules the code never breaks
1. Money is a whole number of the smallest unit (`amount_minor`). Never a float or decimal.
2. A money change is one database transaction: all or nothing.
3. Retrying is safe: the same idempotency key gives the same result once.
4. Staff actions are written to the audit log *before* they happen.
5. Test and live are separate worlds. Test mode can never touch real money.
6. Nobody trusts the client. The server re-checks everything.
Also: the ledger (hash chain) is append-only. Never add an UPDATE or DELETE on it.

## Where things are
`src/routes/` HTTP layer (one file per area) | `src/bank.rs`, `src/chain.rs` ledger | `src/auth.rs`, `src/security.rs`, `src/reset.rs` sign-in, two-factor, MPIN, password reset | `src/tenant/`, `src/rails/` platform and bank adapters | `migrations/` schema (add a new numbered file; never edit an applied one) | `ui/` plain-JS consoles under a strict CSP (no inline scripts).

## Conventions
- New endpoint: handler in `src/routes/<area>.rs`, register it in that file's `routes()`, add a rate-limit bucket if it is public (`src/ratelimit.rs`), add tests, update `docs/`.
- New failure: add a `BankError` variant, its message, and its HTTP status in `src/errors.rs`.
- Public endpoints must answer the same whether or not an account exists (no user enumeration).
- Keep functions short with a plain-words comment on what and why. Follow `rustfmt.toml`.

## Ground rules for every contributor, human or AI agent

- **Be honest about limits.** No real bank is connected. Live mode moves no money. Never write or say a feature works, is "production ready", or is "secure" unless it was run and tested. Say what was not verified.
- **Explain for a layman.** Docs and comments use plain words and the three recurring characters: **Ramu** (a customer), **Somu** (a shopkeeper whose company uses the API, a "tenant") and **Hari** (the bank clerk / staff). Define every new word once.
- **No personal details.** This project is published under the organisation name only. Never put a real person's name, email, username, phone number or machine path in code, docs, commits or screenshots. Commits use the repo's configured author; do not change it, and do not add `Co-Authored-By` trailers.
- **No secrets.** Never commit keys, tokens, `.env` files or real customer data. Use `.env.example`.
- **Small, tested changes.** Add or update a test with every behaviour change. Do not skip or weaken tests to make them pass; fix the cause.
- **Ask before anything irreversible or outward-facing:** deleting or recreating repositories, force-pushing, changing branch protection, publishing, sending messages, spending money.
- **Security problems** go to the process in `SECURITY.md`, never into public issues or pull requests.

