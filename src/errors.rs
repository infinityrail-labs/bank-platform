//! Every failure the bank can report, and the HTTP status it maps to.

use axum::{http::StatusCode, response::IntoResponse, response::Response, Json};
use serde_json::json;
use std::fmt;

#[derive(Debug, PartialEq, Eq)]
pub enum BankError {
    AccountNotFound,
    InsufficientFunds,
    InvalidAmount,
    SameAccount,
    EmptyOwner,
    Overflow,
    UnsupportedCurrency,
    InvalidRate,
    RateUnavailable,
    // UPI / payments
    InvalidVpa,
    InvalidUtr,
    InvalidRequest,
    QrFailed,
    UpiRequiresInr,
    UpiNotConfigured,
    ConfirmationsDisabled,
    BadSignature,
    Unauthorized,
    /// A valid operator token whose role may not do this.
    InsufficientRole,
    AdminDisabled,
    SessionNotFound,
    SessionNotPending,
    AmountMismatch,
    DuplicateUtr,
    // login
    InvalidEmail,
    WeakPassword,
    EmailTaken,
    InvalidCredentials,
    TooManyAttempts,
    Unauthenticated,
    // two-factor and MPIN
    #[cfg_attr(not(test), allow(dead_code))]
    // only the test helper `Auth::login` reports it; the API returns a challenge
    MfaRequired,
    InvalidCode,
    TwoFactorAlreadyOn,
    TwoFactorNotSetUp,
    WeakMpin,
    MpinRequired,
    WrongMpin,
    MpinLocked,
    IdempotencyConflict,
    Internal,
    // cards
    CardsNotConfigured,
    ProviderError,
    OrderNotFound,
    NotRefundable,
    ItemNotFound,
    AlreadyResolved,
    InvalidAction,
    RateLimited,
    // platform
    PlatformDisabled,
    TenantSuspended,
    SandboxOnly,
    InvalidRail,
    InvalidDestination,
    InvalidWebhookUrl,
    IdempotencyKeyRequired,
    RailNotConfigured,
    // controls and routing
    AccountFrozen,
    AccountClosed,
    AccountNotEmpty,
    FrozenByOperator,
    LimitExceeded,
    KycRequired,
    RailUnavailable,
}

impl fmt::Display for BankError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let text = match self {
            BankError::AccountNotFound => "account not found",
            BankError::InsufficientFunds => "insufficient funds",
            BankError::InvalidAmount => "amount must be greater than zero",
            BankError::SameAccount => "cannot transfer to the same account",
            BankError::EmptyOwner => "owner name must not be empty",
            BankError::Overflow => "amount too large",
            BankError::UnsupportedCurrency => "unsupported currency code",
            BankError::InvalidRate => "rate must be a positive number with at most 6 decimals",
            BankError::RateUnavailable => "no exchange rate set for this currency",
            BankError::InvalidVpa => "invalid UPI address",
            BankError::InvalidUtr => "invalid bank reference number (UTR must be 12 digits)",
            BankError::InvalidRequest => "invalid request body",
            BankError::QrFailed => "could not create the QR code",
            BankError::UpiRequiresInr => "UPI payments need an INR account",
            BankError::UpiNotConfigured => "UPI is not configured on this server",
            BankError::ConfirmationsDisabled => "payment confirmations are not enabled on this server",
            BankError::BadSignature => "invalid signature",
            BankError::Unauthorized => "missing or wrong admin token",
            BankError::InsufficientRole => "your operator role is not allowed to do this",
            BankError::AdminDisabled => "admin endpoints are not enabled on this server",
            BankError::SessionNotFound => "payment session not found",
            BankError::SessionNotPending => "payment session is not pending",
            BankError::AmountMismatch => "amount does not match the payment session",
            BankError::DuplicateUtr => "this bank reference was already used",
            BankError::InvalidEmail => "invalid email address",
            BankError::WeakPassword => "password must be 12 to 128 characters",
            BankError::EmailTaken => "an account with this email already exists",
            BankError::InvalidCredentials => "wrong email or password",
            BankError::TooManyAttempts => "too many failed attempts, try again later",
            BankError::Unauthenticated => "login required",
            BankError::MfaRequired => "a one-time code is required to finish signing in",
            BankError::InvalidCode => "wrong or expired code",
            BankError::TwoFactorAlreadyOn => "two-factor sign-in is already on",
            BankError::TwoFactorNotSetUp => "start two-factor setup first",
            BankError::WeakMpin => "MPIN must be 6 digits and not an obvious pattern like 123456 or 000000",
            BankError::MpinRequired => "your MPIN is required for this action",
            BankError::WrongMpin => "wrong MPIN",
            BankError::MpinLocked => "MPIN locked after too many wrong tries, try again later",
            BankError::IdempotencyConflict => "this idempotency key was already used for a different request",
            BankError::Internal => "internal error",
            BankError::CardsNotConfigured => "card payments are not configured on this server",
            BankError::ProviderError => "the card payment provider is unavailable or refused the request",
            BankError::OrderNotFound => "card payment order not found",
            BankError::NotRefundable => "this payment cannot be refunded",
            BankError::ItemNotFound => "item not found",
            BankError::AlreadyResolved => "this item was already resolved",
            BankError::InvalidAction => "this action is not allowed for this item",
            BankError::RateLimited => "too many requests, slow down",
            BankError::PlatformDisabled => "the client platform is not enabled on this server",
            BankError::TenantSuspended => "this client account is suspended",
            BankError::SandboxOnly => "this action exists only in test mode",
            BankError::InvalidRail => "this rail is not valid for this amount or currency",
            BankError::InvalidDestination => "invalid destination for this rail",
            BankError::InvalidWebhookUrl => "webhook URL must be a public https address",
            BankError::IdempotencyKeyRequired => "an Idempotency-Key header (1 to 128 characters) is required",
            BankError::RailNotConfigured => "no live connection to this rail is configured",
            BankError::AccountFrozen => "this account is frozen: money can come in but not go out",
            BankError::AccountClosed => "this account is closed",
            BankError::AccountNotEmpty => "an account can only be closed with a zero balance and no payments in flight",
            BankError::FrozenByOperator => "the operator froze this account; only the operator can unfreeze it",
            BankError::LimitExceeded => "this would exceed a limit on the account or the client",
            BankError::KycRequired => "identity verification is required to send this amount",
            BankError::RailUnavailable => "every bank connection for this rail is down right now; nothing was sent",
        };
        write!(f, "{text}")
    }
}

impl IntoResponse for BankError {
    fn into_response(self) -> Response {
        let status = match self {
            BankError::AccountNotFound
            | BankError::SessionNotFound
            | BankError::OrderNotFound
            | BankError::ItemNotFound => StatusCode::NOT_FOUND,
            BankError::InsufficientFunds | BankError::RateUnavailable | BankError::LimitExceeded => {
                StatusCode::UNPROCESSABLE_ENTITY
            }
            BankError::BadSignature
            | BankError::Unauthorized
            | BankError::Unauthenticated
            | BankError::MfaRequired
            | BankError::InvalidCode
            | BankError::InvalidCredentials => StatusCode::UNAUTHORIZED,
            BankError::UpiNotConfigured
            | BankError::ConfirmationsDisabled
            | BankError::AdminDisabled
            | BankError::CardsNotConfigured
            | BankError::PlatformDisabled
            | BankError::RailNotConfigured
            | BankError::RailUnavailable => StatusCode::SERVICE_UNAVAILABLE,
            BankError::SessionNotPending
            | BankError::AmountMismatch
            | BankError::DuplicateUtr
            | BankError::NotRefundable
            | BankError::AlreadyResolved
            | BankError::AccountClosed
            | BankError::AccountNotEmpty
            | BankError::EmailTaken
            | BankError::TwoFactorAlreadyOn
            | BankError::TwoFactorNotSetUp
            | BankError::IdempotencyConflict => StatusCode::CONFLICT,
            BankError::TooManyAttempts | BankError::RateLimited | BankError::MpinLocked => {
                StatusCode::TOO_MANY_REQUESTS
            }
            BankError::Internal => StatusCode::INTERNAL_SERVER_ERROR,
            BankError::ProviderError => StatusCode::BAD_GATEWAY,
            BankError::TenantSuspended
            | BankError::SandboxOnly
            | BankError::AccountFrozen
            | BankError::FrozenByOperator
            | BankError::MpinRequired
            | BankError::WrongMpin
            | BankError::InsufficientRole
            | BankError::KycRequired => StatusCode::FORBIDDEN,
            _ => StatusCode::BAD_REQUEST,
        };
        (status, Json(json!({ "error": self.to_string() }))).into_response()
    }
}

/// Any database failure becomes a generic internal error. The details are
/// logged for operators but never shown to the caller.
impl From<sqlx::Error> for BankError {
    fn from(e: sqlx::Error) -> Self {
        tracing::error!("database error: {e}");
        BankError::Internal
    }
}

/// True when a database error is "this unique value already exists".
pub fn is_unique_violation(e: &sqlx::Error) -> bool {
    matches!(e, sqlx::Error::Database(d) if d.is_unique_violation())
}
