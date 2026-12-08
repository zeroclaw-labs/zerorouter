//! OIDC relying party for portal login: `/auth/login`, `/auth/callback`, and
//! `/auth/logout`.
//!
//! Login is the authorization-code flow with PKCE against the configured
//! identity provider. The state, nonce, and PKCE verifier for an in-flight
//! login live in the single-use `oidc_states` table (not in a cookie), so any
//! task instance can complete a callback started by another. Users are keyed
//! by `(oidc_issuer, oidc_subject)`; an admin-provisioned user with a matching
//! email and no OIDC identity is claimed on first login, and brand-new users
//! receive the configured signup credit as a `promo` ledger entry.

use axum::{
    Json, Router,
    extract::{Query, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{IntoResponse, Redirect, Response},
    routing::{get, post},
};
use openidconnect::{
    AuthorizationCode, ClientId, ClientSecret, CsrfToken, EndpointMaybeSet, EndpointNotSet,
    EndpointSet, IssuerUrl, Nonce, PkceCodeChallenge, PkceCodeVerifier, RedirectUrl,
    RequestTokenError, Scope, TokenResponse,
    core::{CoreAuthenticationFlow, CoreClient, CoreProviderMetadata},
};
use rust_decimal::Decimal;
use serde::Deserialize;
use tokio::sync::OnceCell;
use uuid::Uuid;

use crate::{
    session::{
        PortalUser, clear_session_cookie_header, create_session, prune_sessions, revoke_session,
        session_cookie_header,
    },
    sqlx::{self, PgPool},
    web::{OidcSettings, WebCtx},
};

/// HTTP client used for provider discovery and the code exchange.
type HttpClient = openidconnect::reqwest::Client;

/// The client typestate produced by [`CoreClient::from_provider_metadata`]:
/// the authorization endpoint is guaranteed, the token and user-info
/// endpoints are present only if the discovery document advertised them.
type RelyingParty = CoreClient<
    EndpointSet,      // authorization endpoint
    EndpointNotSet,   // device authorization endpoint
    EndpointNotSet,   // introspection endpoint
    EndpointNotSet,   // revocation endpoint
    EndpointMaybeSet, // token endpoint
    EndpointMaybeSet, // user-info endpoint
>;

#[derive(Debug)]
pub enum OidcError {
    Unavailable,
    DiscoveryFailed,
    Misconfigured,
    StateInvalid,
    CodeMissing,
    CodeRejected,
    ExchangeFailed,
    IdTokenInvalid,
    EmailRequired,
    EmailUnverified,
    EmailConflict,
    DatabaseUnavailable,
}

impl OidcError {
    fn response_parts(&self) -> (StatusCode, &'static str, &'static str) {
        match self {
            Self::Unavailable => (
                StatusCode::SERVICE_UNAVAILABLE,
                "OIDC login is not configured on this deployment.",
                "oidc_unavailable",
            ),
            Self::DiscoveryFailed => (
                StatusCode::BAD_GATEWAY,
                "The identity provider discovery document could not be fetched.",
                "oidc_discovery_failed",
            ),
            Self::Misconfigured => (
                StatusCode::INTERNAL_SERVER_ERROR,
                "The OIDC relying party is misconfigured.",
                "oidc_misconfigured",
            ),
            Self::StateInvalid => (
                StatusCode::BAD_REQUEST,
                "The login state is missing, expired, or already used; restart the sign-in.",
                "login_state_invalid",
            ),
            Self::CodeMissing => (
                StatusCode::BAD_REQUEST,
                "The identity provider did not return an authorization code.",
                "login_failed",
            ),
            Self::CodeRejected => (
                StatusCode::BAD_REQUEST,
                "The identity provider rejected the authorization code; restart the sign-in.",
                "login_code_rejected",
            ),
            Self::ExchangeFailed => (
                StatusCode::BAD_GATEWAY,
                "The authorization code could not be exchanged with the identity provider.",
                "oidc_exchange_failed",
            ),
            Self::IdTokenInvalid => (
                StatusCode::BAD_REQUEST,
                "The identity token could not be verified.",
                "id_token_invalid",
            ),
            Self::EmailRequired => (
                StatusCode::FORBIDDEN,
                "The identity provider did not supply an email address.",
                "email_required",
            ),
            Self::EmailUnverified => (
                StatusCode::FORBIDDEN,
                "The email address is not verified with the identity provider.",
                "email_unverified",
            ),
            Self::EmailConflict => (
                StatusCode::CONFLICT,
                "The email address is already linked to a different sign-in identity.",
                "email_conflict",
            ),
            Self::DatabaseUnavailable => (
                StatusCode::SERVICE_UNAVAILABLE,
                "Sign-in is temporarily unavailable.",
                "database_unavailable",
            ),
        }
    }
}

impl IntoResponse for OidcError {
    fn into_response(self) -> Response {
        let (status, message, code) = self.response_parts();
        (
            status,
            Json(serde_json::json!({
                "error": { "message": message, "type": "portal_error", "code": code }
            })),
        )
            .into_response()
    }
}

pub fn router() -> Router<WebCtx> {
    Router::new()
        .route("/auth/login", get(login))
        .route("/auth/callback", get(callback))
        .route("/auth/logout", post(logout))
}

/// Begin the authorization-code + PKCE flow: persist the single-use login
/// state and redirect the browser to the provider's authorization endpoint.
async fn login(
    State(ctx): State<WebCtx>,
    headers: HeaderMap,
    uri: axum::http::Uri,
) -> Result<Response, OidcError> {
    let Some(settings) = ctx.config.oidc.as_ref() else {
        return Err(OidcError::Unavailable);
    };
    let http = http_client()?;
    let metadata = discovered_metadata(&settings.issuer_url, &http).await?;
    let client = relying_party(
        metadata,
        settings,
        ctx.config.absolute_url("/auth/callback"),
    )?;

    let (pkce_challenge, pkce_verifier) = PkceCodeChallenge::new_random_sha256();
    let (authorize_url, state, nonce) = client
        .authorize_url(
            CoreAuthenticationFlow::AuthorizationCode,
            CsrfToken::new_random,
            Nonce::new_random,
        )
        // The `openid` scope is added automatically by the client; `profile`
        // is deliberately not requested because nothing here uses it.
        .add_scope(Scope::new("email".to_owned()))
        .set_pkce_challenge(pkce_challenge)
        .url();

    // Opportunistic cleanup: an expired row can never be consumed, so a
    // failure here only delays garbage collection.
    if let Err(error) = sqlx::query("DELETE FROM oidc_states WHERE expires_at <= NOW()")
        .execute(&ctx.pool)
        .await
    {
        tracing::debug!(error = %error, "expired OIDC state cleanup failed");
    }

    let (signup_source, source_cookie) = crate::signup_source::for_login(&ctx, &headers, &uri);

    // The lifetime is bound, not written inline, so the row and the cookie
    // below cannot drift apart. Expiry is measured on the database clock,
    // which is also the clock the callback's `expires_at > NOW()` reads.
    sqlx::query(
        r#"
        INSERT INTO oidc_states (state, nonce, pkce_verifier, expires_at, signup_source)
        VALUES ($1, $2, $3, NOW() + make_interval(secs => $4), $5)
        "#,
    )
    .bind(state.secret().as_str())
    .bind(nonce.secret().as_str())
    .bind(pkce_verifier.secret().as_str())
    .bind(OIDC_STATE_TTL_SECS as f64)
    .bind(signup_source)
    .execute(&ctx.pool)
    .await
    .map_err(|_| OidcError::DatabaseUnavailable)?;

    // Bind the flow to the initiating browser: the callback must present this
    // cookie matching the `state` query parameter, so a login-CSRF or session
    // fixation attempt that replays a stolen authorization response fails even
    // though the DB state row is globally visible to every task instance.
    let mut response = Redirect::to(authorize_url.as_str()).into_response();
    if let Some(cookie) = source_cookie {
        response.headers_mut().append(header::SET_COOKIE, cookie);
    }
    response.headers_mut().append(
        header::SET_COOKIE,
        oidc_state_cookie_header(state.secret(), ctx.config.secure_cookies),
    );
    Ok(response)
}

// No `Debug` derive: the authorization code must never reach a log line.
#[derive(Deserialize)]
struct CallbackParams {
    state: Option<String>,
    code: Option<String>,
    error: Option<String>,
}

/// Complete the flow: consume the single-use state, exchange the code,
/// verify the identity token, resolve the user, and establish a session.
async fn callback(
    State(ctx): State<WebCtx>,
    headers: HeaderMap,
    Query(params): Query<CallbackParams>,
) -> Result<Response, OidcError> {
    let Some(settings) = ctx.config.oidc.as_ref() else {
        return Err(OidcError::Unavailable);
    };
    let secure_cookies = ctx.config.secure_cookies;
    let Some(state) = params
        .state
        .as_deref()
        .map(str::trim)
        .filter(|state| !state.is_empty())
    else {
        return Ok(restart_sign_in(&headers, secure_cookies));
    };

    // The browser that began the login must present the matching state cookie;
    // a callback lacking it (or carrying a different value) is not the browser
    // that initiated this flow.
    let Some(cookie_state) = oidc_cookie_value(&headers, OIDC_STATE_COOKIE) else {
        return Ok(restart_sign_in(&headers, secure_cookies));
    };
    if !constant_time_eq(cookie_state.as_bytes(), state.as_bytes()) {
        return Ok(restart_sign_in(&headers, secure_cookies));
    }

    // Single use: consume the login state before anything else, so a replayed
    // callback can never be exchanged twice.
    let consumed = sqlx::query_as::<_, (String, String, Option<serde_json::Value>)>(
        r#"
        DELETE FROM oidc_states
        WHERE state = $1 AND expires_at > NOW()
        RETURNING nonce, pkce_verifier, signup_source
        "#,
    )
    .bind(state)
    .fetch_optional(&ctx.pool)
    .await
    .map_err(|_| OidcError::DatabaseUnavailable)?;
    // Expired, already consumed, or never ours. Whichever it was, the state is
    // unusable and the user is standing at a dead end — restart them instead
    // of explaining. A replay lands here too, and lands here empty-handed: the
    // row is gone, so nothing below runs and no session can be minted.
    let Some((stored_nonce, stored_pkce_verifier, signup_source)) = consumed else {
        return Ok(restart_sign_in(&headers, secure_cookies));
    };

    if params.error.is_some() {
        // The provider reported a failure (for example the user denied
        // consent); the state above is already spent, so this login is over.
        return Err(OidcError::CodeMissing);
    }
    let code = params
        .code
        .filter(|code| !code.trim().is_empty())
        .ok_or(OidcError::CodeMissing)?;

    let http = http_client()?;
    let metadata = discovered_metadata(&settings.issuer_url, &http).await?;
    let client = relying_party(
        metadata,
        settings,
        ctx.config.absolute_url("/auth/callback"),
    )?;

    let token_response = client
        .exchange_code(AuthorizationCode::new(code))
        .map_err(|_| {
            tracing::error!("the discovered OIDC provider metadata has no token endpoint");
            OidcError::Misconfigured
        })?
        .set_pkce_verifier(PkceCodeVerifier::new(stored_pkce_verifier))
        .request_async(&http)
        .await
        .map_err(|error| match error {
            RequestTokenError::ServerResponse(_) => OidcError::CodeRejected,
            other => {
                tracing::warn!(error = %other, "OIDC code exchange failed");
                OidcError::ExchangeFailed
            }
        })?;

    let id_token = token_response.id_token().ok_or(OidcError::IdTokenInvalid)?;
    let expected_nonce = Nonce::new(stored_nonce);
    // Zitadel (and the Keycloak family) append the PROJECT id to `aud`
    // alongside the client id, and the crate's default verifier rejects any
    // token carrying audiences it was not told about. Accepting the extras
    // is safe: the verifier still requires OUR client id to be present in
    // `aud`, so a token minted for a different application can never pass —
    // the additional entries are informational.
    let verifier = client
        .id_token_verifier()
        .set_other_audience_verifier_fn(|_| true);
    let claims = id_token
        .claims(&verifier, &expected_nonce)
        .map_err(|error| {
            tracing::warn!(error = %error, "OIDC identity token verification failed");
            OidcError::IdTokenInvalid
        })?;

    let issuer = claims.issuer().as_str().to_owned();
    let subject = claims.subject().as_str().to_owned();
    let email = normalize_email(claims.email().ok_or(OidcError::EmailRequired)?.as_str());
    if email.is_empty() {
        return Err(OidcError::EmailRequired);
    }
    // Fail closed on unknown verification status: an absent `email_verified`
    // claim (`None`) is treated as unverified, not verified, so a provider
    // that omits the claim cannot be used to claim an admin-provisioned row.
    if claims.email_verified() != Some(true) {
        return Err(OidcError::EmailUnverified);
    }

    let (user_id, is_new) =
        upsert_user(&ctx.pool, &issuer, &subject, &email, signup_source).await?;

    if is_new && ctx.config.signup_credit_usd > Decimal::ZERO {
        // A failed grant must not fail the login: the account exists, and the
        // credit can be granted out of band.
        if let Err(error) = crate::billing::grant_promo(
            &ctx.pool,
            user_id,
            ctx.config.signup_credit_usd,
            "signup credit",
        )
        .await
        {
            tracing::warn!(user_id = %user_id, error = %error, "signup credit grant failed");
        }
    }

    let (token, _expires_at) = create_session(&ctx.pool, user_id, ctx.config.session_ttl)
        .await
        .map_err(|_| OidcError::DatabaseUnavailable)?;
    if let Err(error) = prune_sessions(&ctx.pool).await {
        tracing::debug!(error = %error, "opportunistic session pruning failed");
    }

    tracing::info!(user_id = %user_id, new_user = is_new, "portal login completed");

    let mut response = Redirect::to("/").into_response();
    response.headers_mut().append(
        header::SET_COOKIE,
        session_cookie_header(
            &token,
            ctx.config.session_ttl.as_secs(),
            ctx.config.secure_cookies,
        ),
    );
    response.headers_mut().append(
        header::SET_COOKIE,
        clear_oidc_state_cookie_header(secure_cookies),
    );
    response.headers_mut().append(
        header::SET_COOKIE,
        crate::signup_source::clear(secure_cookies),
    );
    // This login worked, so any earlier restart is spent: drop the marker or a
    // later, unrelated failure would be denied its own one restart.
    response.headers_mut().append(
        header::SET_COOKIE,
        clear_oidc_restart_cookie_header(secure_cookies),
    );
    Ok(response)
}

/// The answer to a callback whose login state is missing, expired, or already
/// used: send the browser back to `/auth/login` so the flow restarts, rather
/// than showing an error to a user who has done nothing wrong. A user who has
/// just finished registering still holds a provider session, so the restarted
/// authorization returns immediately and the error is never seen.
///
/// Bounded to one bounce. A browser that cannot keep the state cookie would
/// otherwise fail the same way on the restarted flow and be sent around again
/// forever, so the second consecutive failure answers with the error instead.
/// The other loop is closed by `/auth/login` itself: when it cannot mint a
/// fresh state (a database outage) it fails with `database_unavailable` rather
/// than redirecting anywhere.
fn restart_sign_in(headers: &HeaderMap, secure_cookies: bool) -> Response {
    if oidc_cookie_value(headers, OIDC_RESTART_COOKIE).is_some() {
        let mut response = OidcError::StateInvalid.into_response();
        // Clear the marker: this attempt is over, and the next one deserves
        // its own restart.
        response.headers_mut().append(
            header::SET_COOKIE,
            clear_oidc_restart_cookie_header(secure_cookies),
        );
        response.headers_mut().append(
            header::SET_COOKIE,
            clear_oidc_state_cookie_header(secure_cookies),
        );
        return response;
    }

    let mut response = Redirect::to(SIGN_IN_RESTART_URL).into_response();
    response.headers_mut().append(
        header::SET_COOKIE,
        oidc_restart_cookie_header(secure_cookies),
    );
    response
}

/// Revoke the current session and clear the cookie.
async fn logout(State(ctx): State<WebCtx>, user: PortalUser) -> Result<Response, OidcError> {
    revoke_session(&ctx.pool, user.session_id)
        .await
        .map_err(|_| OidcError::DatabaseUnavailable)?;
    let mut response = Json(serde_json::json!({ "ok": true })).into_response();
    response.headers_mut().append(
        header::SET_COOKIE,
        clear_session_cookie_header(ctx.config.secure_cookies),
    );
    Ok(response)
}

/// Resolve a verified OIDC identity to a local user in one transaction:
/// (a) an existing `(issuer, subject)` user, else (b) claim an
/// admin-provisioned user with the same email and no OIDC identity, else
/// (c) insert a new user. Returns the user id and whether it was inserted.
async fn upsert_user(
    pool: &PgPool,
    issuer: &str,
    subject: &str,
    email: &str,
    signup_source: Option<serde_json::Value>,
) -> Result<(Uuid, bool), OidcError> {
    let mut transaction = pool
        .begin()
        .await
        .map_err(|_| OidcError::DatabaseUnavailable)?;

    let existing = sqlx::query_scalar::<_, Uuid>(
        "SELECT id FROM users WHERE oidc_issuer = $1 AND oidc_subject = $2",
    )
    .bind(issuer)
    .bind(subject)
    .fetch_optional(&mut *transaction)
    .await
    .map_err(|_| OidcError::DatabaseUnavailable)?;
    if let Some(user_id) = existing {
        transaction
            .commit()
            .await
            .map_err(|_| OidcError::DatabaseUnavailable)?;
        return Ok((user_id, false));
    }

    let claimed = sqlx::query_scalar::<_, Uuid>(
        r#"
        UPDATE users
        SET oidc_issuer = $1, oidc_subject = $2
        WHERE email = $3 AND oidc_issuer IS NULL
        RETURNING id
        "#,
    )
    .bind(issuer)
    .bind(subject)
    .bind(email)
    .fetch_optional(&mut *transaction)
    .await
    .map_err(|_| OidcError::DatabaseUnavailable)?;
    if let Some(user_id) = claimed {
        transaction
            .commit()
            .await
            .map_err(|_| OidcError::DatabaseUnavailable)?;
        return Ok((user_id, false));
    }

    // `ON CONFLICT (email) DO NOTHING` turns the one expected conflict — the
    // email already belonging to a different OIDC identity — into "no row"
    // without parsing database error codes. Any other failure (including a
    // concurrent `(issuer, subject)` insert) stays a retryable 503.
    let inserted = sqlx::query_scalar::<_, Uuid>(
        r#"
        INSERT INTO users (id, email, oidc_issuer, oidc_subject, signup_source)
        VALUES ($1, $2, $3, $4, $5)
        ON CONFLICT (email) DO NOTHING
        RETURNING id
        "#,
    )
    .bind(Uuid::new_v4())
    .bind(email)
    .bind(issuer)
    .bind(subject)
    .bind(signup_source)
    .fetch_optional(&mut *transaction)
    .await
    .map_err(|_| OidcError::DatabaseUnavailable)?;
    let Some(user_id) = inserted else {
        if let Err(error) = transaction.rollback().await {
            tracing::debug!(error = %error, "rollback after an email conflict failed");
        }
        return Err(OidcError::EmailConflict);
    };
    transaction
        .commit()
        .await
        .map_err(|_| OidcError::DatabaseUnavailable)?;
    Ok((user_id, true))
}

/// Provider metadata cache: discovery runs once per process for the
/// configured issuer. The issuer is stored alongside the metadata so that a
/// mismatch (impossible while the configuration is immutable, but checked
/// anyway) falls back to a fresh, uncached discovery instead of trusting
/// metadata from a different issuer.
static DISCOVERED: OnceCell<(String, CoreProviderMetadata)> = OnceCell::const_new();

async fn discovered_metadata(
    issuer: &str,
    http: &HttpClient,
) -> Result<CoreProviderMetadata, OidcError> {
    let (cached_issuer, metadata) = DISCOVERED
        .get_or_try_init(|| async {
            discover(issuer, http)
                .await
                .map(|metadata| (issuer.to_owned(), metadata))
        })
        .await?;
    if cached_issuer == issuer {
        Ok(metadata.clone())
    } else {
        tracing::info!("OIDC issuer differs from the cached discovery; re-discovering");
        discover(issuer, http).await
    }
}

async fn discover(issuer: &str, http: &HttpClient) -> Result<CoreProviderMetadata, OidcError> {
    let issuer_url = IssuerUrl::new(issuer.to_owned()).map_err(|_| {
        tracing::error!("the configured OIDC issuer is not a valid URL");
        OidcError::Misconfigured
    })?;
    CoreProviderMetadata::discover_async(issuer_url, http)
        .await
        .map_err(|error| {
            tracing::warn!(error = %error, "OIDC provider discovery failed");
            OidcError::DiscoveryFailed
        })
}

fn relying_party(
    metadata: CoreProviderMetadata,
    settings: &OidcSettings,
    redirect_uri: String,
) -> Result<RelyingParty, OidcError> {
    let redirect_url = RedirectUrl::new(redirect_uri).map_err(|_| {
        tracing::error!("the OIDC redirect URI derived from the public base URL is invalid");
        OidcError::Misconfigured
    })?;
    Ok(CoreClient::from_provider_metadata(
        metadata,
        ClientId::new(settings.client_id.clone()),
        Some(ClientSecret::new(settings.client_secret.clone())),
    )
    .set_redirect_uri(redirect_url))
}

fn http_client() -> Result<HttpClient, OidcError> {
    openidconnect::reqwest::ClientBuilder::new()
        // Never follow provider redirects: discovery and token responses must
        // come from the configured endpoints themselves (SSRF hardening, per
        // the openidconnect documentation).
        .redirect(openidconnect::reqwest::redirect::Policy::none())
        .timeout(std::time::Duration::from_secs(10))
        .build()
        .map_err(|error| {
            tracing::error!(error = %error, "failed to build the OIDC HTTP client");
            OidcError::Misconfigured
        })
}

/// Trim surrounding whitespace and lowercase, so the same mailbox written
/// with different casing maps to a single account.
fn normalize_email(raw: &str) -> String {
    raw.trim().to_lowercase()
}

const OIDC_STATE_COOKIE: &str = "zr_oidc_state";

/// How long an in-flight login may take to arrive back at `/auth/callback`.
///
/// Not a round-trip budget: a brand-new user's first sign-in is registration,
/// then passkey enrolment, then *email verification* — which means leaving for
/// an inbox and possibly waiting on a resend. A real signup measured about
/// twenty-five minutes end to end, so at the previous ten minutes the state
/// row was already gone when the provider redirected back, and the first thing
/// a new customer saw from the product was an error.
///
/// Widening the window is cheap: the state is an unguessable random value,
/// single-use (consumed by `DELETE ... RETURNING` before anything is
/// exchanged), bound to a PKCE verifier, and bound to the initiating browser
/// through the state cookie. Forty-five minutes covers the observed detour
/// with margin.
///
/// This governs **both** the `oidc_states` row and the state cookie's
/// `Max-Age`. They have to expire together: whichever half dies first fails
/// the callback on its own.
const OIDC_STATE_TTL_SECS: u64 = 45 * 60;

/// Marks a browser that has already been bounced back through `/auth/login`
/// by [`restart_sign_in`], so the bounce can happen at most once per attempt.
const OIDC_RESTART_COOKIE: &str = "zr_oidc_restart";

/// Long enough to survive the restarted authorization (including a provider
/// that asks the user to re-authenticate), short enough that it cannot silence
/// an unrelated failure hours later.
const OIDC_RESTART_TTL_SECS: u64 = 600;

/// Where an unusable login state sends the browser. The query parameter is a
/// hint only — nothing on the server reads it — so the SPA (or a log) can tell
/// an automatic retry from a fresh sign-in during the moment it is on screen.
const SIGN_IN_RESTART_URL: &str = "/auth/login?restart=login_state_invalid";

fn oidc_state_cookie_header(state: &str, secure: bool) -> HeaderValue {
    let secure_attr = if secure { "; Secure" } else { "" };
    let cookie = format!(
        "{OIDC_STATE_COOKIE}={state}; Path=/auth; HttpOnly; SameSite=Lax; Max-Age={OIDC_STATE_TTL_SECS}{secure_attr}"
    );
    HeaderValue::from_str(&cookie).unwrap_or_else(|_| {
        HeaderValue::from_static("zr_oidc_state=; Path=/auth; HttpOnly; Max-Age=0")
    })
}

fn clear_oidc_state_cookie_header(secure: bool) -> HeaderValue {
    let secure_attr = if secure { "; Secure" } else { "" };
    let cookie =
        format!("{OIDC_STATE_COOKIE}=; Path=/auth; HttpOnly; SameSite=Lax; Max-Age=0{secure_attr}");
    HeaderValue::from_str(&cookie).unwrap_or_else(|_| {
        HeaderValue::from_static("zr_oidc_state=; Path=/auth; HttpOnly; Max-Age=0")
    })
}

fn oidc_restart_cookie_header(secure: bool) -> HeaderValue {
    let secure_attr = if secure { "; Secure" } else { "" };
    let cookie = format!(
        "{OIDC_RESTART_COOKIE}=1; Path=/auth; HttpOnly; SameSite=Lax; Max-Age={OIDC_RESTART_TTL_SECS}{secure_attr}"
    );
    HeaderValue::from_str(&cookie).unwrap_or_else(|_| {
        HeaderValue::from_static("zr_oidc_restart=; Path=/auth; HttpOnly; Max-Age=0")
    })
}

fn clear_oidc_restart_cookie_header(secure: bool) -> HeaderValue {
    let secure_attr = if secure { "; Secure" } else { "" };
    let cookie = format!(
        "{OIDC_RESTART_COOKIE}=; Path=/auth; HttpOnly; SameSite=Lax; Max-Age=0{secure_attr}"
    );
    HeaderValue::from_str(&cookie).unwrap_or_else(|_| {
        HeaderValue::from_static("zr_oidc_restart=; Path=/auth; HttpOnly; Max-Age=0")
    })
}

pub(crate) fn oidc_cookie_value(headers: &HeaderMap, name: &str) -> Option<String> {
    for header_value in headers.get_all(header::COOKIE) {
        let raw = header_value.to_str().ok()?;
        for pair in raw.split(';') {
            let mut split = pair.trim().splitn(2, '=');
            let cookie_name = split.next()?.trim();
            if cookie_name == name {
                let value = split.next()?.trim();
                if !value.is_empty() {
                    return Some(value.to_owned());
                }
            }
        }
    }
    None
}

/// Length-checked constant-time byte comparison.
fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_returning_account_keeps_its_original_signup_source() {
        let Ok(url) = std::env::var("DATABASE_URL") else {
            return;
        };
        let pool = PgPool::connect(&url).await.unwrap();
        crate::db::migrate(&pool).await.unwrap();
        let subject = Uuid::new_v4().to_string();
        let email = format!("{subject}@example.invalid");
        let original = serde_json::json!({"utm_source":"docs"});
        let (user, new) = upsert_user(
            &pool,
            "https://issuer.example",
            &subject,
            &email,
            Some(original.clone()),
        )
        .await
        .unwrap();
        assert!(new);
        let (same, new) = upsert_user(
            &pool,
            "https://issuer.example",
            &subject,
            &email,
            Some(serde_json::json!({"utm_source":"other"})),
        )
        .await
        .unwrap();
        assert_eq!(same, user);
        assert!(!new);
        let source = sqlx::query_scalar::<_, serde_json::Value>(
            "SELECT signup_source FROM users WHERE id = $1",
        )
        .bind(user)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(source, original);
    }

    #[test]
    fn email_normalization_trims_and_lowercases() {
        assert_eq!(
            normalize_email("  Jordan@Example.COM \n"),
            "jordan@example.com"
        );
        assert_eq!(normalize_email("already@lower.dev"), "already@lower.dev");
        assert_eq!(normalize_email(" \t "), "");
    }

    #[test]
    fn error_responses_fail_closed() {
        assert_eq!(
            OidcError::Unavailable.response_parts().0,
            StatusCode::SERVICE_UNAVAILABLE
        );
        assert_eq!(
            OidcError::DiscoveryFailed.response_parts().0,
            StatusCode::BAD_GATEWAY
        );
        assert_eq!(
            OidcError::StateInvalid.response_parts().0,
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            OidcError::EmailRequired.response_parts().0,
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            OidcError::EmailUnverified.response_parts().0,
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            OidcError::EmailConflict.response_parts().0,
            StatusCode::CONFLICT
        );
        assert_eq!(
            OidcError::DatabaseUnavailable.response_parts().0,
            StatusCode::SERVICE_UNAVAILABLE
        );
    }

    #[test]
    fn error_codes_match_the_contract() {
        assert_eq!(
            OidcError::Unavailable.response_parts().2,
            "oidc_unavailable"
        );
        assert_eq!(
            OidcError::DiscoveryFailed.response_parts().2,
            "oidc_discovery_failed"
        );
        assert_eq!(
            OidcError::StateInvalid.response_parts().2,
            "login_state_invalid"
        );
        assert_eq!(
            OidcError::EmailRequired.response_parts().2,
            "email_required"
        );
        assert_eq!(
            OidcError::EmailUnverified.response_parts().2,
            "email_unverified"
        );
        assert_eq!(
            OidcError::EmailConflict.response_parts().2,
            "email_conflict"
        );
    }

    #[test]
    fn constant_time_eq_matches_only_identical_slices() {
        assert!(constant_time_eq(b"abc123", b"abc123"));
        assert!(!constant_time_eq(b"abc123", b"abc124"));
        assert!(!constant_time_eq(b"abc", b"abcd"));
        assert!(!constant_time_eq(b"", b"x"));
        assert!(constant_time_eq(b"", b""));
    }

    #[test]
    fn state_cookie_round_trips_and_is_scoped_to_auth() {
        let header = oidc_state_cookie_header("state-value", true);
        let text = header.to_str().expect("cookie header should be ascii");
        assert!(text.contains("HttpOnly"));
        assert!(text.contains("SameSite=Lax"));
        assert!(text.contains("Path=/auth"));
        assert!(text.contains("Secure"));

        let mut headers = HeaderMap::new();
        headers.append(
            header::COOKIE,
            "zr_oidc_restart=1; zr_oidc_state=state-value"
                .parse()
                .unwrap(),
        );
        assert_eq!(
            oidc_cookie_value(&headers, OIDC_STATE_COOKIE).as_deref(),
            Some("state-value")
        );
        assert_eq!(
            oidc_cookie_value(&headers, OIDC_RESTART_COOKIE).as_deref(),
            Some("1")
        );
        assert!(oidc_cookie_value(&HeaderMap::new(), OIDC_STATE_COOKIE).is_none());
        assert!(oidc_cookie_value(&headers, "zr_session").is_none());
    }

    #[test]
    fn the_state_row_and_its_cookie_share_one_lifetime() {
        // The row's expiry is bound from this same constant (see `login`), so
        // a cookie that outlives the row — or the reverse — is a drift bug.
        // The value itself is load-bearing: ten minutes is shorter than a real
        // signup's email-verification detour, which is the bug this fixes.
        assert_eq!(OIDC_STATE_TTL_SECS, 2_700);
        let header = oidc_state_cookie_header("state-value", false);
        let text = header.to_str().expect("cookie header should be ascii");
        assert!(
            text.contains("Max-Age=2700"),
            "state cookie must carry the row's lifetime: {text}"
        );
    }

    #[test]
    fn the_restart_marker_is_scoped_and_clearable() {
        let set = oidc_restart_cookie_header(true);
        let text = set.to_str().expect("cookie header should be ascii");
        assert!(text.starts_with("zr_oidc_restart=1"));
        assert!(text.contains("Path=/auth"));
        assert!(text.contains("HttpOnly"));
        assert!(text.contains("SameSite=Lax"));
        assert!(text.contains("Secure"));
        assert!(text.contains(&format!("Max-Age={OIDC_RESTART_TTL_SECS}")));

        let cleared = clear_oidc_restart_cookie_header(false);
        let text = cleared.to_str().expect("cookie header should be ascii");
        assert!(text.contains("Max-Age=0"));
        assert!(!text.contains("Secure"));
    }
}
