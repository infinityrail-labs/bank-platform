# Customer sign-in security: two-factor and MPIN

These apply to the direct-to-customer path (the Flutter app). Client companies use API keys instead.

## Two-factor sign-in (authenticator app)
Standard one-time codes (RFC 6238: SHA-1, 6 digits, 30 seconds). Works with Google Authenticator, Authy,
1Password and others.

| Step | Call | Notes |
|---|---|---|
| Start setup | `POST /auth/2fa/setup` | Returns `secret` and an `otpauth_uri` (show it as a QR code). Nothing changes yet. |
| Turn on | `POST /auth/2fa/enable {"code"}` | Proves the app works. Returns 10 one-time `recovery_codes`, shown once. |
| Sign in | `POST /auth/login` | If two-factor is on, returns `{"mfa_required": true, "mfa_token"}` instead of a session. |
| Finish | `POST /auth/login/2fa {"mfa_token","code"}` | Code is a current authenticator code or an unused recovery code. Returns the session token. |
| Turn off | `POST /auth/2fa/disable {"password","code"}` | Needs the password and a code. |
| Status | `GET /auth/security` | `two_factor_enabled`, `mpin_set`, `recovery_codes_left`. |

Rules: a code works **once** (the same 30-second code cannot be used twice); the challenge lasts 5 minutes and dies
after 5 wrong codes (sign in again with the password); codes are accepted one step either side for clock drift.

## MPIN
A 6-digit PIN, stored only as an Argon2id hash.

- `PUT /auth/mpin {"password","mpin"}` sets or changes it (needs the account password; obvious PINs such as 123456,
  000000, 121212 are refused).
- Once set, **`POST /transfers` and `POST /accounts/:id/withdraw` need `"mpin"` in the body**. Without it: 403.
- `POST /auth/mpin/verify {"mpin"}` checks it (the app uses this for its lock screen).
- **5 wrong tries lock it for 30 minutes.** The count is kept in the database, so restarting the server does not reset it.

The Flutter app asks for the MPIN before sending money, covers itself with a lock screen when it returns from the
background, and when it is opened with a saved session.

## Sign out everywhere
`POST /auth/logout-all` ends every session of the signed-in customer.

## Limits (honest)
- A 6-digit PIN is weak on its own; the lockout is the protection. Do not treat it as a replacement for two-factor.
- TOTP secrets are locked with AES-256-GCM when `SECRET_ENCRYPTION_KEY` is set (each secret has its own nonce and is
  tied to its user id). With no key they are plain text, and the server warns at start-up. Old plain secrets keep
  working and are locked the next time they are used. Keep the key apart from the database backups: losing it means
  people must set two-factor up again; a leaked key plus a leaked database makes the secrets readable. This is an
  application-held key, not a hardware-protected one; moving it into a key manager (KMS/HSM) is still to do.
  Keys can be **rotated** without signing anyone out (see docs/DEPLOY.md): each locked secret records which key locked
  it, `SECRET_ENCRYPTION_KEY_PREVIOUS` keeps the old key for unlocking, and `bank_backend rotate-secrets` re-locks the rest.
- The MPIN lock screen is a gate in the app; the server enforces the MPIN only for money-moving calls.
- Password reset by emailed code **is** built (`/auth/password-reset/request` and `/confirm`): 6 digits, 10 minutes, 5 tries,
  one request per minute, the same answer whether or not the email exists, and every session ends when it succeeds.
  Two-factor and the MPIN stay on, so a reset cannot switch off a second lock. Real email needs `NOTIFY_URL`
  (see docs/DEPLOY.md); without it the code is only written to the server log.
- Biometric unlock and SMS codes are **not** built. SMS needs a provider; the same `NOTIFY_URL` hook can carry it.
