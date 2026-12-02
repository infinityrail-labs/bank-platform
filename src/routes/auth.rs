//! Customer sign-in: register, log in (with an optional second step), two-factor, MPIN, sign out.

use axum::{
    extract::State,
    http::StatusCode,
    routing::{get, post, put},
    Json, Router,
};
use serde::Deserialize;
use serde_json::json;

use super::caller::AuthUser;
use super::AppState;
use crate::auth::{LoginOutcome, LoginResult, User};
use crate::bank::now_secs;
use crate::errors::BankError;
use crate::security::{SecurityStatus, TwoFactorSetup};

/// The endpoints of this area.
pub(super) fn routes() -> Router<AppState> {
    Router::new()
        .route("/auth/register", post(register))
        .route("/auth/login", post(login))
        .route("/auth/password-reset/request", post(password_reset_request))
        .route("/auth/password-reset/confirm", post(password_reset_confirm))
        .route("/auth/logout", post(logout))
        .route("/auth/logout-all", post(logout_all))
        .route("/auth/login/2fa", post(login_two_factor))
        .route("/auth/security", get(security_status))
        .route("/auth/2fa/setup", post(two_factor_setup))
        .route("/auth/2fa/enable", post(two_factor_enable))
        .route("/auth/2fa/disable", post(two_factor_disable))
        .route("/auth/mpin", put(set_mpin))
        .route("/auth/mpin/verify", post(verify_mpin))
        .route("/me", get(me))
}

#[derive(Deserialize)]
struct CredentialsBody {
    email: String,
    password: String,
}

async fn register(
    State(state): State<AppState>,
    Json(body): Json<CredentialsBody>,
) -> Result<(StatusCode, Json<User>), BankError> {
    let user = state.auth.register(&body.email, &body.password, now_secs()).await?;
    Ok((StatusCode::CREATED, Json(user)))
}

async fn login(
    State(state): State<AppState>,
    Json(body): Json<CredentialsBody>,
) -> Result<Json<LoginOutcome>, BankError> {
    Ok(Json(state.auth.login_step(&body.email, &body.password, now_secs()).await?))
}

#[derive(Deserialize)]
struct TwoFactorLoginBody {
    mfa_token: String,
    code: String,
}

async fn login_two_factor(
    State(state): State<AppState>,
    Json(body): Json<TwoFactorLoginBody>,
) -> Result<Json<LoginResult>, BankError> {
    Ok(Json(state.auth.login_two_factor(&body.mfa_token, &body.code, now_secs()).await?))
}

async fn logout_all(State(state): State<AppState>, user: AuthUser) -> Result<StatusCode, BankError> {
    state.auth.logout_all(user.id).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn security_status(State(state): State<AppState>, user: AuthUser) -> Result<Json<SecurityStatus>, BankError> {
    Ok(Json(state.auth.security_status(user.id).await?))
}

async fn two_factor_setup(State(state): State<AppState>, user: AuthUser) -> Result<Json<TwoFactorSetup>, BankError> {
    Ok(Json(state.auth.two_factor_setup(user.id).await?))
}

#[derive(Deserialize)]
struct CodeBody {
    code: String,
}

async fn two_factor_enable(
    State(state): State<AppState>,
    user: AuthUser,
    Json(body): Json<CodeBody>,
) -> Result<Json<serde_json::Value>, BankError> {
    let codes = state.auth.two_factor_enable(user.id, &body.code, now_secs()).await?;
    Ok(Json(json!({ "recovery_codes": codes })))
}

#[derive(Deserialize)]
struct DisableBody {
    password: String,
    code: String,
}

async fn two_factor_disable(
    State(state): State<AppState>,
    user: AuthUser,
    Json(body): Json<DisableBody>,
) -> Result<StatusCode, BankError> {
    state.auth.two_factor_disable(user.id, &body.password, &body.code, now_secs()).await?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
struct SetMpinBody {
    password: String,
    mpin: String,
}

async fn set_mpin(
    State(state): State<AppState>,
    user: AuthUser,
    Json(body): Json<SetMpinBody>,
) -> Result<StatusCode, BankError> {
    state.auth.set_mpin(user.id, &body.password, &body.mpin).await?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
struct MpinBody {
    mpin: String,
}

/// Checks the MPIN (to unlock the app). Wrong tries count towards the lockout.
async fn verify_mpin(
    State(state): State<AppState>,
    user: AuthUser,
    Json(body): Json<MpinBody>,
) -> Result<StatusCode, BankError> {
    state.auth.verify_mpin(user.id, &body.mpin, now_secs()).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn logout(State(state): State<AppState>, user: AuthUser) -> Result<StatusCode, BankError> {
    state.auth.logout(&user.token).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn me(State(state): State<AppState>, user: AuthUser) -> Result<Json<User>, BankError> {
    Ok(Json(state.auth.user(user.id).await?))
}

#[derive(Deserialize)]
struct ResetRequestBody {
    email: String,
}

/// Always answers 202, whether or not the email has an account, so this cannot be used to find out who is a customer.
async fn password_reset_request(
    State(state): State<AppState>,
    Json(body): Json<ResetRequestBody>,
) -> Result<StatusCode, BankError> {
    if let Some((email, code)) = state.auth.request_password_reset(&body.email, now_secs()).await? {
        let text = format!("Your Infinity Rail password reset code is {code}. It works for 10 minutes. If you did not ask for it, ignore this message.");
        state.notifier.send("email", &email, "Your password reset code", &text).await;
    }
    Ok(StatusCode::ACCEPTED)
}

#[derive(Deserialize)]
struct ResetConfirmBody {
    email: String,
    code: String,
    new_password: String,
}

async fn password_reset_confirm(
    State(state): State<AppState>,
    Json(body): Json<ResetConfirmBody>,
) -> Result<StatusCode, BankError> {
    state.auth.confirm_password_reset(&body.email, &body.code, &body.new_password, now_secs()).await?;
    Ok(StatusCode::NO_CONTENT)
}
