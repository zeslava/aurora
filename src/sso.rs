//! SSO-вход через OIDC-провайдер (zid). Схема — backend-mediated code flow:
//! `/api/auth/sso/start` уводит браузер на `/oauth/authorize` провайдера,
//! `/api/auth/sso/callback` обменивает код на токен (client_secret — только
//! здесь), запрашивает userinfo и выдаёт собственный JWT Aurora. Пароль в
//! Aurora при этом не используется: пользователю с нужным `preferred_username`
//! ставится случайный хеш (вход по паролю для него невозможен).
//!
//! CSRF: `state` генерирует сервер, хранит в памяти (одноразовый, TTL 10 мин)
//! и дублирует в HttpOnly-куке SameSite=Lax — колбэк принимается только если
//! state есть в карте И совпадает с кукой браузера. PKCE не нужен: обмен кода
//! защищён client_secret (confidential client).

use std::collections::HashMap;
use std::time::{Duration, Instant};

use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Redirect, Response};
use axum::Json;
use rand::Rng;
use serde::Deserialize;
use tokio::sync::{Mutex, OnceCell};
use tracing::{info, warn};

use crate::server::AppState;

/// TTL незавершённого входа: между start и callback — только редиректы провайдера
const PENDING_TTL: Duration = Duration::from_secs(10 * 60);
/// Имя куки с state (SameSite=Lax — доходит до колбэка при top-level переходе с провайдера)
const STATE_COOKIE: &str = "aurora_sso_state";

/// Настройки SSO из окружения (все три ключевых обязательны, иначе SSO выключен)
#[derive(Debug, Clone)]
pub struct SsoSettings {
    pub issuer: String,
    pub client_id: String,
    pub client_secret: String,
    /// Явный redirect_uri; None — выводится из X-Forwarded-Proto/Host запроса
    pub redirect_uri: Option<String>,
}

#[derive(Deserialize, Clone)]
struct Endpoints {
    authorization_endpoint: String,
    token_endpoint: String,
    userinfo_endpoint: Option<String>,
}

#[derive(Deserialize)]
struct TokenResponse {
    access_token: String,
}

#[derive(Deserialize)]
struct UserInfo {
    sub: Option<String>,
    name: Option<String>,
    preferred_username: Option<String>,
}

#[derive(Deserialize)]
pub struct CallbackQuery {
    code: Option<String>,
    state: Option<String>,
}

struct PendingLogin {
    redirect_uri: String,
    created: Instant,
}

/// Разделяемое состояние SSO: http-клиент, кэш discovery, карта незавершённых входов
pub struct SsoContext {
    settings: SsoSettings,
    http: reqwest::Client,
    discovery: OnceCell<Endpoints>,
    pending: Mutex<HashMap<String, PendingLogin>>,
}

impl SsoContext {
    pub fn new(settings: SsoSettings) -> Self {
        Self {
            settings,
            http: reqwest::Client::new(),
            discovery: OnceCell::new(),
            pending: Mutex::new(HashMap::new()),
        }
    }

    async fn endpoints(&self) -> Result<Endpoints, String> {
        if let Some(ep) = self.discovery.get() {
            return Ok(ep.clone());
        }
        let url = format!(
            "{}/.well-known/openid-configuration",
            self.settings.issuer.trim_end_matches('/')
        );
        let resp = self
            .http
            .get(&url)
            .send()
            .await
            .map_err(|e| format!("discovery {}: {}", url, e))?
            .error_for_status()
            .map_err(|e| format!("discovery {}: {}", url, e))?;
        let ep: Endpoints = resp
            .json()
            .await
            .map_err(|e| format!("discovery {}: {}", url, e))?;
        let _ = self.discovery.set(ep.clone());
        Ok(ep)
    }

    /// redirect_uri: явный из конфигурации, либо из forwarded-заголовков прокси
    /// (homedomains выставляет X-Forwarded-Proto/X-Forwarded-Host)
    fn redirect_uri(&self, headers: &HeaderMap) -> String {
        if let Some(uri) = &self.settings.redirect_uri {
            return uri.clone();
        }
        let proto = headers
            .get("x-forwarded-proto")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("http");
        let host = headers
            .get("x-forwarded-host")
            .or_else(|| headers.get(header::HOST))
            .and_then(|v| v.to_str().ok())
            .unwrap_or("localhost");
        format!("{}://{}/api/auth/sso/callback", proto.split(',').next().unwrap_or("http").trim(), host.split(',').next().unwrap_or("localhost").trim())
    }

    /// Одноразовое взятие state из карты; false — нет/просрочен/повторное использование
    async fn take_pending(&self, state: &str) -> Option<PendingLogin> {
        let mut pending = self.pending.lock().await;
        // просроченные чистим заодно
        let now = Instant::now();
        pending.retain(|_, p| now.duration_since(p.created) < PENDING_TTL);
        pending.remove(state)
    }
}

/// POST-редирект с Set-Cookie (axum-редирект куку не несёт)
fn redirect_with_cookie(location: String, cookie: String) -> Response {
    (
        StatusCode::FOUND,
        [
            (header::LOCATION, location),
            (header::SET_COOKIE, cookie),
        ],
    )
        .into_response()
}

fn cookie_value(headers: &HeaderMap, name: &str) -> Option<String> {
    let cookies = headers.get(header::COOKIE)?.to_str().ok()?;
    cookies.split(';').filter_map(|pair| pair.split_once('=')).find(|(k, _)| k.trim() == name).map(|(_, v)| v.trim().to_string())
}

/// Минимальный percent-encode (без unsafe-reserved символов RFC 3986)
fn urlencode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// GET /api/auth/sso/config — доступен ли SSO-вход (публичный, без авторизации)
pub async fn sso_config_handler(State(state): State<AppState>) -> Json<serde_json::Value> {
    Json(serde_json::json!({ "enabled": state.sso.is_some() }))
}

/// GET /api/auth/sso/start — редирект на страницу авторизации провайдера
pub async fn sso_start_handler(State(state): State<AppState>, headers: HeaderMap) -> Response {
    let Some(ctx) = state.sso.as_ref() else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let ep = match ctx.endpoints().await {
        Ok(ep) => ep,
        Err(e) => {
            warn!("SSO: discovery не удался: {}", e);
            return sso_error_response(&e, &headers);
        }
    };

    let sso_state: String = rand::thread_rng()
        .sample_iter(&rand::distributions::Alphanumeric)
        .take(32)
        .map(|b| b as char)
        .collect();
    let redirect_uri = ctx.redirect_uri(&headers);
    {
        let mut pending = ctx.pending.lock().await;
        pending.insert(sso_state.clone(), PendingLogin { redirect_uri: redirect_uri.clone(), created: Instant::now() });
    }

    let authorize = format!(
        "{}?response_type=code&client_id={}&redirect_uri={}&state={}&scope={}",
        ep.authorization_endpoint,
        urlencode(&ctx.settings.client_id),
        urlencode(&redirect_uri),
        urlencode(&sso_state),
        urlencode("openid profile"),
    );
    let cookie = format!("{STATE_COOKIE}={sso_state}; Path=/; HttpOnly; SameSite=Lax; Max-Age=600");
    redirect_with_cookie(authorize, cookie)
}

/// GET /api/auth/sso/callback — обмен кода и вход (или создание пользователя)
pub async fn sso_callback_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<CallbackQuery>,
) -> Response {
    let Some(ctx) = state.sso.as_ref() else {
        return StatusCode::NOT_FOUND.into_response();
    };

    let fail = |msg: &str| sso_error_response(msg, &headers);

    let (code, sso_state) = match (&q.code, &q.state) {
        (Some(c), Some(s)) => (c.clone(), s.clone()),
        _ => return fail("SSO: провайдер не вернул код"),
    };

    // state: одноразовый из карты + совпадение с кукой браузера (защита от login CSRF)
    let pending = match ctx.take_pending(&sso_state).await {
        Some(p) => p,
        None => return fail("SSO: недействительное состояние входа, начните заново"),
    };
    match cookie_value(&headers, STATE_COOKIE) {
        Some(v) if v == sso_state => {}
        _ => return fail("SSO: состояние входа не совпадает с браузером, начните заново"),
    }

    // Обмен кода на access_token
    let ep = match ctx.endpoints().await {
        Ok(ep) => ep,
        Err(e) => return fail(&e),
    };
    let token: TokenResponse = {
        let resp = ctx
            .http
            .post(&ep.token_endpoint)
            .form(&[
                ("grant_type", "authorization_code"),
                ("code", &code),
                ("redirect_uri", &pending.redirect_uri),
                ("client_id", &ctx.settings.client_id),
                ("client_secret", &ctx.settings.client_secret),
            ])
            .send()
            .await
            .and_then(|r| r.error_for_status())
            .map_err(|e| e.to_string());
        match resp {
            Ok(resp) => match resp.json::<TokenResponse>().await {
                Ok(t) => t,
                Err(e) => return fail(&format!("SSO: обмен кода не удался: {}", e)),
            },
            Err(e) => return fail(&format!("SSO: обмен кода не удался: {}", e)),
        }
    };

    // UserInfo: имя пользователя провайдера
    let userinfo_url = ep
        .userinfo_endpoint
        .clone()
        .unwrap_or_else(|| format!("{}/oauth/userinfo", ctx.settings.issuer.trim_end_matches('/')));
    let user: UserInfo = {
        let resp = ctx
            .http
            .get(&userinfo_url)
            .bearer_auth(&token.access_token)
            .send()
            .await
            .and_then(|r| r.error_for_status())
            .map_err(|e| e.to_string());
        match resp {
            Ok(resp) => match resp.json::<UserInfo>().await {
                Ok(u) => u,
                Err(e) => return fail(&format!("SSO: userinfo не удался: {}", e)),
            },
            Err(e) => return fail(&format!("SSO: userinfo не удался: {}", e)),
        }
    };

    let username = user
        .preferred_username
        .or(user.name)
        .or(user.sub)
        .unwrap_or_default()
        .trim()
        .to_string();
    if username.len() < 3 {
        return fail("SSO: провайдер не вернул корректное имя пользователя");
    }

    // Существующий пользователь с таким именем — входим под ним; иначе заводим
    // со случайным паролем (вход по паролю для SSO-пользователя невозможен)
    let user_id = match state.db.get_user_by_username(&username).await {
        Ok(Some((id, _))) => id,
        Ok(None) => {
            let password: String = rand::thread_rng()
                .sample_iter(&rand::distributions::Alphanumeric)
                .take(32)
                .map(|b| b as char)
                .collect();
            match crate::auth::hash_password(&password) {
                Ok(hash) => match state.db.create_user(&username, &hash).await {
                    Ok(id) => {
                        info!("SSO: создан пользователь {}", username);
                        id
                    }
                    Err(e) => return fail(&format!("SSO: не удалось создать пользователя: {}", e)),
                },
                Err(e) => return fail(&format!("SSO: не удалось создать пользователя: {}", e)),
            }
        }
        Err(e) => return fail(&format!("SSO: ошибка базы: {}", e)),
    };

    let jwt = match crate::auth::create_token(user_id, &username, &state.config) {
        Ok(t) => t,
        Err(e) => return fail(&format!("SSO: не удалось выдать токен: {}", e)),
    };

    // JWT URL-safe (base64url + точки), экранирование не нужно
    Redirect::to(&format!("/?sso_token={jwt}")).into_response()
}

/// Ошибка SSO — на страницу входа с сообщением
fn sso_error_response(msg: &str, _headers: &HeaderMap) -> Response {
    warn!("SSO: {}", msg);
    Redirect::to(&format!("/login?sso_error={}", urlencode(msg))).into_response()
}