mod accounts;
mod agents;
mod mini;
mod readiness;
mod routine_webhook;
mod state;

use crate::App;
use accounts::import_codex;
use axum::{
    Json, Router,
    extract::Query,
    http::{HeaderMap, HeaderValue, StatusCode, header},
    middleware::{self, Next},
    response::{Html, Response},
};
use laravel::{
    container::Inject,
    http::{
        IntoResponse,
        middleware::{
            ConvertEmptyStringsToNull, LimitBody, LimitUploads, SpoofMethods, TrimStrings,
        },
    },
};
pub(crate) use mini::chief_operation;
use mini::mini;
use serde_json::{Value, json};
use std::{collections::HashMap, sync::Arc};

pub async fn router(app: Arc<App>) -> anyhow::Result<Router> {
    let origin = url::Url::parse(&app.origin)?;
    let host = origin
        .host_str()
        .ok_or_else(|| anyhow::anyhow!("missing TinyBot host"))?
        .to_owned();
    let application = laravel::Application::configure()
        .with_env("APP_URL", app.origin.clone())
        .with_config(|config, _| config.cors.paths.clear())
        .with_middleware(move |middleware, _| {
            // Keep the method and signed input exactly as submitted.
            middleware
                .remove::<SpoofMethods>()
                .remove::<TrimStrings>()
                .remove::<ConvertEmptyStringsToNull>();
            middleware
                .append(LimitBody::bytes(96_000))
                .append(LimitUploads::bytes(96_000));
            middleware.trust_hosts([host.as_str(), "localhost", "127.0.0.1", "[::1]"]);
        })
        .with_services(move |services| {
            services.instance_as(app);
        })
        .with_routing(|routing, _| {
            routing.routes(routes);
        })
        .try_create()?;
    application
        .boot()
        .await
        .map_err(|error| anyhow::anyhow!("Laravel boot failed: {error}"))?;
    Ok(application
        .into_router()
        .layer(middleware::from_fn(headers)))
}

fn routes(route: &mut laravel::routing::Router) {
    route.get("/", mini_page);
    route.get("/health", health);
    route.get("/ready", readiness::ready);
    route.get("/mini", mini_page);
    route.post("/api/mini", mini);
    route.post("/hooks/routine/{id}", routine_webhook::receive);
    route.post("/api/codex/import", import_codex);
    route.get("/oauth/mcp", oauth);
    route.get("/oauth/mcp-client.json", mcp_client_metadata);
    route.get("/app.css", || async {
        asset("text/css; charset=utf-8", include_str!("../../web/app.css"))
    });
    route.get("/mini.js", || async {
        asset(
            "application/javascript; charset=utf-8",
            include_str!("../../web/mini.js"),
        )
    });
    route.get("/mini-ui.js", || async {
        asset(
            "application/javascript; charset=utf-8",
            include_str!("../../web/mini-ui.js"),
        )
    });
    route.get("/mini-tasks.js", || async {
        asset(
            "application/javascript; charset=utf-8",
            include_str!("../../web/mini-tasks.js"),
        )
    });
    route.get("/mini-artifacts.js", || async {
        asset(
            "application/javascript; charset=utf-8",
            include_str!("../../web/mini-artifacts.js"),
        )
    });
    route.get("/mini-docblock-save.js", || async {
        asset(
            "application/javascript; charset=utf-8",
            include_str!("../../web/mini-docblock-save.js"),
        )
    });
    route.get("/mini-onboarding.js", || async {
        asset(
            "application/javascript; charset=utf-8",
            include_str!("../../web/mini-onboarding.js"),
        )
    });
    route.get("/mini-mail.js", || async {
        asset(
            "application/javascript; charset=utf-8",
            include_str!("../../web/mini-mail.js"),
        )
    });
    route.get("/mini-agents.js", || async {
        asset(
            "application/javascript; charset=utf-8",
            include_str!("../../web/mini-agents.js"),
        )
    });
    route.get("/mini-connectors.js", || async {
        asset(
            "application/javascript; charset=utf-8",
            include_str!("../../web/mini-connectors.js"),
        )
    });
    route.get("/mini-settings-history.js", || async {
        asset(
            "application/javascript; charset=utf-8",
            include_str!("../../web/mini-settings-history.js"),
        )
    });
    route.get("/mini-settings.js", || async {
        asset(
            "application/javascript; charset=utf-8",
            include_str!("../../web/mini-settings.js"),
        )
    });
    route.get("/mini-audit.js", || async {
        asset(
            "application/javascript; charset=utf-8",
            include_str!("../../web/mini-audit.js"),
        )
    });
    route.get("/mini-memory.js", || async {
        asset(
            "application/javascript; charset=utf-8",
            include_str!("../../web/mini-memory.js"),
        )
    });
    route.get("/mini-projects.js", || async {
        asset(
            "application/javascript; charset=utf-8",
            include_str!("../../web/mini-projects.js"),
        )
    });
    route.get("/mini-invites.js", || async {
        asset(
            "application/javascript; charset=utf-8",
            include_str!("../../web/mini-invites.js"),
        )
    });
}

async fn mini_page() -> Html<&'static str> {
    Html(include_str!("../../web/mini.html"))
}

fn asset(kind: &'static str, body: &'static str) -> impl IntoResponse {
    ([(header::CONTENT_TYPE, kind)], body)
}

async fn headers(request: axum::extract::Request, next: Next) -> Response {
    let is_mini = matches!(request.uri().path(), "/" | "/mini");
    let mut response = next.run(request).await;
    let csp = if is_mini {
        "default-src 'none'; script-src 'self' https://telegram.org; style-src 'self'; connect-src 'self'; base-uri 'none'; form-action 'self'; frame-ancestors 'self' https://web.telegram.org"
    } else {
        "default-src 'none'; script-src 'self'; style-src 'self'; connect-src 'self'; base-uri 'none'; form-action 'self'; frame-ancestors 'none'"
    };
    let headers = response.headers_mut();
    for (key, value) in [
        ("content-security-policy", csp),
        ("cache-control", "no-store"),
        ("referrer-policy", "no-referrer"),
        ("x-content-type-options", "nosniff"),
        ("strict-transport-security", "max-age=31536000"),
    ] {
        headers.insert(key, HeaderValue::from_static(value));
    }
    response
}

async fn health(app: Inject<App>) -> impl IntoResponse {
    if sqlx::query_scalar::<_, i64>("SELECT 1")
        .fetch_one(&app.db)
        .await
        .is_ok()
    {
        (StatusCode::OK, "ok")
    } else {
        (StatusCode::SERVICE_UNAVAILABLE, "database unavailable")
    }
}

type Api = std::result::Result<Json<Value>, ApiError>;
struct ApiError(StatusCode, &'static str);
impl IntoResponse for ApiError {
    fn into_response(self) -> laravel::http::Response {
        (self.0, Json(json!({"error":self.1}))).into_response()
    }
}

fn invalid(_: anyhow::Error) -> ApiError {
    ApiError(
        StatusCode::BAD_REQUEST,
        "TinyBot couldn’t complete this request. Check the settings and try again.",
    )
}
fn forbidden() -> ApiError {
    ApiError(
        StatusCode::FORBIDDEN,
        "This request is expired or unavailable to your account.",
    )
}
fn origin(app: &App, headers: &HeaderMap) -> std::result::Result<(), ApiError> {
    if headers
        .get(header::ORIGIN)
        .is_some_and(|value| value.as_bytes() == app.origin.as_bytes())
    {
        Ok(())
    } else {
        Err(forbidden())
    }
}

async fn oauth(
    app: Inject<App>,
    Query(query): Query<HashMap<String, String>>,
) -> Html<&'static str> {
    let state = query.get("state").filter(|state| state.len() == 43);
    let code = query.get("code").filter(|code| code.len() < 8192);
    let issuer = query.get("iss").filter(|issuer| issuer.len() <= 2048);
    match state {
        Some(state)
            if app
                .mcp
                .oauth_finish(state, code.map(String::as_str), issuer.map(String::as_str))
                .await
                .is_ok()
                && code.is_some() =>
        {
            Html(
                "<!doctype html><meta charset=utf-8><title>TinyBot</title><p>Connector verified. You can return to Telegram.</p>",
            )
        }
        _ => Html(
            "<!doctype html><meta charset=utf-8><title>TinyBot</title><p>Connection wasn’t completed. Return to TinyBot in Telegram to retry or enter an API token.</p>",
        ),
    }
}

async fn mcp_client_metadata(app: Inject<App>) -> Json<Value> {
    Json(json!({
        "client_id":format!("{}/oauth/mcp-client.json",app.origin),
        "client_name":"TinyBot",
        "redirect_uris":[format!("{}/oauth/mcp",app.origin)],
        "token_endpoint_auth_method":"none",
        "grant_types":["authorization_code","refresh_token"],
        "response_types":["code"]
    }))
}
