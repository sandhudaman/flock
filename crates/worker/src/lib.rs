use flock_core::Direction;
use serde::Deserialize;
use serde::Serialize;
use serde_json::{json, Value};
use worker::*;

mod auth;
mod db;
mod providers;
mod run;

const INDEX_HTML: &str = include_str!("../../../public/index.html");

#[event(fetch)]
pub async fn main(req: Request, env: Env, _ctx: Context) -> Result<Response> {
    Router::new()
        .get_async("/", home)
        .post_async("/login", login)
        .post_async("/logout", logout)
        .get_async("/api/accounts", get_accounts)
        .post_async("/api/accounts/caldav", post_caldav)
        .post_async("/api/accounts/ics", post_ics)
        .delete_async("/api/accounts/:id", delete_account)
        .post_async("/api/accounts/:id/discover", post_discover)
        .get_async("/oauth/google/start", oauth_google_start)
        .get_async("/oauth/microsoft/start", oauth_microsoft_start)
        .get_async("/oauth/google/callback", oauth_google_callback)
        .get_async("/oauth/microsoft/callback", oauth_microsoft_callback)
        .get_async("/api/calendars", get_calendars)
        .get_async("/api/flows", get_flows)
        .post_async("/api/flows", post_flow)
        .delete_async("/api/flows/:id", delete_flow)
        .post_async("/api/flows/:id/preview", post_preview)
        .post_async("/api/flows/:id/apply", post_apply)
        .post_async("/api/flows/:id/run", post_run)
        .get_async("/api/activity", get_activity)
        .run(req, env)
        .await
}

#[event(scheduled)]
pub async fn scheduled(_event: ScheduledEvent, env: Env, _ctx: ScheduleContext) {
    if run::cron(&env).await.is_err() {
        worker::console_error!("scheduled run failed");
    }
}

fn fail(error: &str, status: u16) -> Result<Response> {
    Ok(Response::from_json(&json!({ "error": error }))?.with_status(status))
}

fn fail_json(body: &impl Serialize, status: u16) -> Result<Response> {
    Ok(Response::from_json(body)?.with_status(status))
}

fn denied(req: &Request, env: &Env) -> Result<Option<Response>> {
    let Ok(token_key) = auth::read_secret(env, "TOKEN_KEY") else {
        return fail("request failed", 500).map(Some);
    };
    if auth::session_valid(req, &token_key) {
        Ok(None)
    } else {
        fail("unauthorized", 401).map(Some)
    }
}

fn with_cookie(mut response: Response, cookie: &str) -> Result<Response> {
    if response.headers_mut().append("Set-Cookie", cookie).is_err() {
        return fail("request failed", 500);
    }
    Ok(response)
}

fn redirect_to(url: &Url, cookies: &[&str]) -> Result<Response> {
    let headers = Headers::new();
    if headers.set("Location", url.as_str()).is_err() {
        return fail("request failed", 500);
    }
    for cookie in cookies {
        if headers.append("Set-Cookie", cookie).is_err() {
            return fail("request failed", 500);
        }
    }
    Ok(Response::empty()?.with_status(302).with_headers(headers))
}

fn param_id(ctx: &RouteContext<()>) -> Option<String> {
    ctx.param("id").filter(|id| !id.is_empty()).cloned()
}

fn origin_of(req: &Request) -> Result<String> {
    let url = req.url()?;
    auth::origin(&url)
}

async fn home(_req: Request, _ctx: RouteContext<()>) -> Result<Response> {
    Response::from_html(INDEX_HTML)
}

async fn login(mut req: Request, ctx: RouteContext<()>) -> Result<Response> {
    let body: LoginBody = match req.json().await {
        Ok(body) => body,
        Err(_) => return fail("invalid json", 400),
    };
    let app_password = match auth::read_secret(&ctx.env, "APP_PASSWORD") {
        Ok(value) => value,
        Err(_) => return fail("request failed", 500),
    };
    let token_key = match auth::read_secret(&ctx.env, "TOKEN_KEY") {
        Ok(value) => value,
        Err(_) => return fail("request failed", 500),
    };
    let matches = match auth::passwords_match(&body.password, &app_password, &token_key) {
        Ok(matches) => matches,
        Err(_) => return fail("request failed", 500),
    };
    if !matches {
        return fail("unauthorized", 401);
    }
    let secure = match auth::is_https(&req) {
        Ok(secure) => secure,
        Err(_) => return fail("request failed", 500),
    };
    let cookie = match auth::session_cookie(&token_key, secure) {
        Ok(cookie) => cookie,
        Err(_) => return fail("request failed", 500),
    };
    let response = Response::from_json(&json!({ "ok": true }))?;
    with_cookie(response, &cookie)
}

async fn logout(req: Request, _ctx: RouteContext<()>) -> Result<Response> {
    let secure = match auth::is_https(&req) {
        Ok(secure) => secure,
        Err(_) => return fail("request failed", 500),
    };
    let response = Response::from_json(&json!({ "ok": true }))?;
    with_cookie(response, &auth::clear_session_cookie(secure))
}

async fn get_accounts(req: Request, ctx: RouteContext<()>) -> Result<Response> {
    if let Some(response) = denied(&req, &ctx.env)? {
        return Ok(response);
    }
    let db = match db::open(&ctx.env) {
        Ok(db) => db,
        Err(_) => return fail("request failed", 500),
    };
    match db::list_accounts(&db).await {
        Ok(rows) => Response::from_json(&rows),
        Err(_) => fail("request failed", 500),
    }
}

async fn post_caldav(mut req: Request, ctx: RouteContext<()>) -> Result<Response> {
    if let Some(response) = denied(&req, &ctx.env)? {
        return Ok(response);
    }
    let body: CaldavBody = match req.json().await {
        Ok(body) => body,
        Err(_) => return fail("invalid json", 400),
    };
    let label = body.label.trim();
    if label.is_empty() {
        return fail("label required", 400);
    }
    let server_url = body.server_url.trim();
    if server_url.is_empty() {
        return fail("server_url required", 400);
    }
    let username = body.username.trim();
    if username.is_empty() {
        return fail("username required", 400);
    }
    if body.password.is_empty() {
        return fail("password required", 400);
    }
    let secret = match providers::caldav_login(server_url, username, &body.password).await {
        Ok(secret) => secret,
        Err(_) => return fail("provider request failed", 502),
    };
    match connect_and_store(&ctx.env, "caldav", label, secret).await {
        Ok(account) => Response::from_json(&account),
        Err(_) => fail("request failed", 500),
    }
}

async fn post_ics(mut req: Request, ctx: RouteContext<()>) -> Result<Response> {
    if let Some(response) = denied(&req, &ctx.env)? {
        return Ok(response);
    }
    let body: IcsBody = match req.json().await {
        Ok(body) => body,
        Err(_) => return fail("invalid json", 400),
    };
    let label = body.label.trim();
    if label.is_empty() {
        return fail("label required", 400);
    }
    let url = body.url.trim();
    if url.is_empty() {
        return fail("url required", 400);
    }
    let secret = json!({ "url": url });
    match connect_and_store(&ctx.env, "ics", label, secret).await {
        Ok(account) => Response::from_json(&account),
        Err(_) => fail("request failed", 500),
    }
}

async fn delete_account(req: Request, ctx: RouteContext<()>) -> Result<Response> {
    if let Some(response) = denied(&req, &ctx.env)? {
        return Ok(response);
    }
    let Some(id) = param_id(&ctx) else {
        return fail("not found", 404);
    };
    let db = match db::open(&ctx.env) {
        Ok(db) => db,
        Err(_) => return fail("request failed", 500),
    };
    match db::delete_account(&db, &id).await {
        Ok(true) => Response::from_json(&json!({ "ok": true })),
        Ok(false) => fail("not found", 404),
        Err(_) => fail("request failed", 500),
    }
}

async fn post_discover(req: Request, ctx: RouteContext<()>) -> Result<Response> {
    if let Some(response) = denied(&req, &ctx.env)? {
        return Ok(response);
    }
    let Some(id) = param_id(&ctx) else {
        return fail("not found", 404);
    };
    let token_key = match auth::read_secret(&ctx.env, "TOKEN_KEY") {
        Ok(value) => value,
        Err(_) => return fail("request failed", 500),
    };
    let db = match db::open(&ctx.env) {
        Ok(db) => db,
        Err(_) => return fail("request failed", 500),
    };
    let account = match db::get_account(&db, &id).await {
        Ok(Some(account)) => account,
        Ok(None) => return fail("not found", 404),
        Err(_) => return fail("request failed", 500),
    };
    let mut secret = match auth::decrypt_json(&token_key, &account.secret_blob) {
        Ok(secret) => secret,
        Err(_) => return fail("request failed", 500),
    };
    match refresh_calendars(&db, &token_key, &id, &account.provider, &mut secret).await {
        Ok(calendars) => Response::from_json(&calendars),
        Err(_) => fail("provider request failed", 502),
    }
}

async fn oauth_google_start(req: Request, ctx: RouteContext<()>) -> Result<Response> {
    oauth_start(req, ctx, "google").await
}

async fn oauth_microsoft_start(req: Request, ctx: RouteContext<()>) -> Result<Response> {
    oauth_start(req, ctx, "microsoft").await
}

async fn oauth_google_callback(req: Request, ctx: RouteContext<()>) -> Result<Response> {
    oauth_callback(req, ctx, "google").await
}

async fn oauth_microsoft_callback(req: Request, ctx: RouteContext<()>) -> Result<Response> {
    oauth_callback(req, ctx, "microsoft").await
}

async fn oauth_start(req: Request, ctx: RouteContext<()>, provider: &str) -> Result<Response> {
    if let Some(response) = denied(&req, &ctx.env)? {
        return Ok(response);
    }
    let secure = match auth::is_https(&req) {
        Ok(secure) => secure,
        Err(_) => return fail("request failed", 500),
    };
    let origin = match origin_of(&req) {
        Ok(origin) => origin,
        Err(_) => return fail("request failed", 500),
    };
    let redirect_uri = format!("{origin}/oauth/{provider}/callback");
    let state = match auth::random_hex(16) {
        Ok(state) => state,
        Err(_) => return fail("request failed", 500),
    };
    let secret_name = match provider {
        "google" => "GOOGLE_CLIENT_ID",
        "microsoft" => "MICROSOFT_CLIENT_ID",
        _ => return fail("request failed", 500),
    };
    let client_id = match auth::read_secret(&ctx.env, secret_name) {
        Ok(value) => value,
        Err(_) => return fail("request failed", 500),
    };
    let raw = match provider {
        "google" => providers::google_authorize_url(&client_id, &redirect_uri, &state),
        "microsoft" => providers::microsoft_authorize_url(&client_id, &redirect_uri, &state),
        _ => return fail("request failed", 500),
    };
    let Ok(target) = Url::parse(&raw) else {
        return fail("provider request failed", 502);
    };
    let cookie = auth::oauth_state_cookie(&state, secure);
    redirect_to(&target, &[&cookie])
}

async fn oauth_callback(req: Request, ctx: RouteContext<()>, provider: &str) -> Result<Response> {
    if let Some(response) = denied(&req, &ctx.env)? {
        return Ok(response);
    }
    let secure = match auth::is_https(&req) {
        Ok(secure) => secure,
        Err(_) => return fail("request failed", 500),
    };
    let origin = match origin_of(&req) {
        Ok(origin) => origin,
        Err(_) => return fail("request failed", 500),
    };
    let Ok(home) = Url::parse(&format!("{origin}/")) else {
        return fail("request failed", 500);
    };
    let Ok(failed) = Url::parse(&format!("{origin}/?error=oauth")) else {
        return fail("request failed", 500);
    };
    let clear = auth::clear_state_cookie(secure);
    let query: OAuthQuery = match req.query() {
        Ok(query) => query,
        Err(_) => return redirect_to(&failed, &[&clear]),
    };
    if query.error.is_some() {
        return redirect_to(&failed, &[&clear]);
    }
    let (Some(code), Some(state)) = (query.code, query.state) else {
        return redirect_to(&failed, &[&clear]);
    };
    let Some(cookie_state) = auth::oauth_state(&req) else {
        return redirect_to(&failed, &[&clear]);
    };
    if !auth::state_matches(&cookie_state, &state) {
        return redirect_to(&failed, &[&clear]);
    }
    let redirect_uri = format!("{origin}/oauth/{provider}/callback");
    let (id_name, secret_name, label) = match provider {
        "google" => ("GOOGLE_CLIENT_ID", "GOOGLE_CLIENT_SECRET", "Google"),
        "microsoft" => (
            "MICROSOFT_CLIENT_ID",
            "MICROSOFT_CLIENT_SECRET",
            "Microsoft",
        ),
        _ => return redirect_to(&failed, &[&clear]),
    };
    let client_id = match auth::read_secret(&ctx.env, id_name) {
        Ok(value) => value,
        Err(_) => return redirect_to(&failed, &[&clear]),
    };
    let client_secret = match auth::read_secret(&ctx.env, secret_name) {
        Ok(value) => value,
        Err(_) => return redirect_to(&failed, &[&clear]),
    };
    let exchanged = match provider {
        "google" => {
            providers::google_exchange_code(&client_id, &client_secret, &redirect_uri, &code).await
        }
        "microsoft" => {
            providers::microsoft_exchange_code(&client_id, &client_secret, &redirect_uri, &code)
                .await
        }
        _ => return redirect_to(&failed, &[&clear]),
    };
    let Ok(secret) = exchanged else {
        return redirect_to(&failed, &[&clear]);
    };
    if connect_and_store(&ctx.env, provider, label, secret)
        .await
        .is_err()
    {
        return redirect_to(&failed, &[&clear]);
    }
    redirect_to(&home, &[&clear])
}

async fn get_calendars(req: Request, ctx: RouteContext<()>) -> Result<Response> {
    if let Some(response) = denied(&req, &ctx.env)? {
        return Ok(response);
    }
    let db = match db::open(&ctx.env) {
        Ok(db) => db,
        Err(_) => return fail("request failed", 500),
    };
    match db::list_calendars(&db).await {
        Ok(rows) => Response::from_json(&rows),
        Err(_) => fail("request failed", 500),
    }
}

async fn get_flows(req: Request, ctx: RouteContext<()>) -> Result<Response> {
    if let Some(response) = denied(&req, &ctx.env)? {
        return Ok(response);
    }
    let db = match db::open(&ctx.env) {
        Ok(db) => db,
        Err(_) => return fail("request failed", 500),
    };
    match db::list_flows(&db).await {
        Ok(rows) => Response::from_json(&rows),
        Err(_) => fail("request failed", 500),
    }
}

async fn post_flow(mut req: Request, ctx: RouteContext<()>) -> Result<Response> {
    if let Some(response) = denied(&req, &ctx.env)? {
        return Ok(response);
    }
    let body: FlowBody = match req.json().await {
        Ok(body) => body,
        Err(_) => return fail("invalid json", 400),
    };
    let name = body.name.trim();
    if name.is_empty() {
        return fail("name required", 400);
    }
    if body.interval_minutes == 0 || body.interval_minutes > i32::MAX as u32 {
        return fail("invalid interval", 400);
    }
    if body.calendar_a == body.calendar_b {
        return fail("calendars must differ", 400);
    }
    let direction = match db::direction_from(&body.direction) {
        Ok(direction) => direction,
        Err(_) => return fail("invalid direction", 400),
    };
    let db = match db::open(&ctx.env) {
        Ok(db) => db,
        Err(_) => return fail("request failed", 500),
    };
    let cal_a = match db::calendar_account(&db, &body.calendar_a).await {
        Ok(Some(calendar)) => calendar,
        Ok(None) => return fail("calendar not found", 400),
        Err(_) => return fail("request failed", 500),
    };
    let cal_b = match db::calendar_account(&db, &body.calendar_b).await {
        Ok(Some(calendar)) => calendar,
        Ok(None) => return fail("calendar not found", 400),
        Err(_) => return fail("request failed", 500),
    };
    let writable = match direction {
        Direction::AToB => cal_b.writable,
        Direction::BToA => cal_a.writable,
        Direction::Both => cal_a.writable && cal_b.writable,
    };
    if !writable {
        return fail("destination is read-only", 400);
    }
    let id = match auth::random_id() {
        Ok(id) => id,
        Err(_) => return fail("request failed", 500),
    };
    let inserted = db::insert_flow(
        &db,
        &id,
        name,
        &body.calendar_a,
        &body.calendar_b,
        &direction,
        body.busy_only,
        body.propagate_deletes,
        body.ignore_all_day,
        body.interval_minutes as i32,
    )
    .await;
    if inserted.is_err() {
        return fail("request failed", 500);
    }
    match db::get_flow(&db, &id).await {
        Ok(Some(record)) => match db::flow_out(record) {
            Ok(row) => Response::from_json(&row),
            Err(_) => fail("request failed", 500),
        },
        Ok(None) => fail("request failed", 500),
        Err(_) => fail("request failed", 500),
    }
}

async fn delete_flow(req: Request, ctx: RouteContext<()>) -> Result<Response> {
    if let Some(response) = denied(&req, &ctx.env)? {
        return Ok(response);
    }
    let Some(id) = param_id(&ctx) else {
        return fail("not found", 404);
    };
    let db = match db::open(&ctx.env) {
        Ok(db) => db,
        Err(_) => return fail("request failed", 500),
    };
    match db::delete_flow(&db, &id).await {
        Ok(true) => Response::from_json(&json!({ "ok": true })),
        Ok(false) => fail("not found", 404),
        Err(_) => fail("request failed", 500),
    }
}

async fn post_preview(req: Request, ctx: RouteContext<()>) -> Result<Response> {
    if let Some(response) = denied(&req, &ctx.env)? {
        return Ok(response);
    }
    let Some(id) = param_id(&ctx) else {
        return fail("not found", 404);
    };
    let token_key = match auth::read_secret(&ctx.env, "TOKEN_KEY") {
        Ok(value) => value,
        Err(_) => return fail("request failed", 500),
    };
    let db = match db::open(&ctx.env) {
        Ok(db) => db,
        Err(_) => return fail("request failed", 500),
    };
    match run::preview(&db, &token_key, &id).await {
        Ok(None) => fail("not found", 404),
        Ok(Some(preview)) => Response::from_json(&json!({
            "creates": preview.creates,
            "updates": preview.updates,
            "deletes": preview.deletes,
            "actions": preview.actions,
        })),
        Err(_) => fail("provider request failed", 502),
    }
}

async fn post_apply(req: Request, ctx: RouteContext<()>) -> Result<Response> {
    flow_execute(req, ctx, run::Kind::Apply).await
}

async fn post_run(req: Request, ctx: RouteContext<()>) -> Result<Response> {
    flow_execute(req, ctx, run::Kind::Run).await
}

async fn flow_execute(req: Request, ctx: RouteContext<()>, kind: run::Kind) -> Result<Response> {
    if let Some(response) = denied(&req, &ctx.env)? {
        return Ok(response);
    }
    let Some(id) = param_id(&ctx) else {
        return fail("not found", 404);
    };
    let token_key = match auth::read_secret(&ctx.env, "TOKEN_KEY") {
        Ok(value) => value,
        Err(_) => return fail("request failed", 500),
    };
    let db = match db::open(&ctx.env) {
        Ok(db) => db,
        Err(_) => return fail("request failed", 500),
    };
    match run::execute(&db, &token_key, &id, kind).await {
        Ok(run::Outcome::NotFound) => fail("not found", 404),
        Ok(run::Outcome::Disabled) => fail("disabled", 409),
        Ok(run::Outcome::NeedsReview { deletes }) => {
            fail_json(&json!({ "error": "needs review", "deletes": deletes }), 409)
        }
        Ok(run::Outcome::ProviderFailed) => fail("provider request failed", 502),
        Ok(run::Outcome::Applied {
            creates,
            updates,
            deletes,
            applied,
            partial,
        }) => Response::from_json(&json!({
            "creates": creates,
            "updates": updates,
            "deletes": deletes,
            "applied": applied,
            "partial": partial,
        })),
        Err(_) => fail("request failed", 500),
    }
}

async fn get_activity(req: Request, ctx: RouteContext<()>) -> Result<Response> {
    if let Some(response) = denied(&req, &ctx.env)? {
        return Ok(response);
    }
    let db = match db::open(&ctx.env) {
        Ok(db) => db,
        Err(_) => return fail("request failed", 500),
    };
    match db::list_activity(&db).await {
        Ok(rows) => Response::from_json(&rows),
        Err(_) => fail("request failed", 500),
    }
}

async fn connect_and_store(
    env: &Env,
    provider: &str,
    label: &str,
    secret: Value,
) -> Result<ConnectedAccount> {
    let token_key = auth::read_secret(env, "TOKEN_KEY")?;
    let db = db::open(env)?;
    let id = auth::random_id()?;
    let blob = auth::encrypt_json(&token_key, &secret)?;
    let created = auth::unix_now().to_string();
    db::insert_account(&db, &id, provider, label, &blob, &created).await?;
    let mut secret = secret;
    let (calendars, discover_error) =
        match refresh_calendars(&db, &token_key, &id, provider, &mut secret).await {
            Ok(calendars) => (calendars, None),
            Err(_) => {
                let calendars = db::list_calendars_for_account(&db, &id)
                    .await
                    .unwrap_or_default();
                (calendars, Some("discover failed".to_string()))
            }
        };
    Ok(ConnectedAccount {
        id,
        provider: provider.to_string(),
        label: label.to_string(),
        calendars,
        discover_error,
    })
}

async fn refresh_calendars(
    db: &worker::d1::D1Database,
    token_key: &str,
    account_id: &str,
    provider: &str,
    secret: &mut Value,
) -> Result<Vec<db::CalendarOut>> {
    let (remotes, update) = providers::discover(provider, secret)
        .await
        .map_err(|_| Error::RustError("provider request failed".into()))?;
    if let Some(update) = update.as_ref() {
        auth::merge_secret(secret, update);
        let blob = auth::encrypt_json(token_key, secret)?;
        db::update_secret(db, account_id, &blob).await?;
    }
    let rows: Vec<db::RemoteCalendarIn> = remotes
        .into_iter()
        .map(|item| db::RemoteCalendarIn {
            remote_id: item.remote_id,
            title: item.title,
            writable: item.writable,
            extra_json: item.extra_json,
        })
        .collect();
    db::upsert_calendars(db, account_id, &rows).await
}

#[derive(Deserialize)]
struct LoginBody {
    password: String,
}

#[derive(Deserialize)]
struct CaldavBody {
    label: String,
    server_url: String,
    username: String,
    password: String,
}

#[derive(Deserialize)]
struct IcsBody {
    label: String,
    url: String,
}

#[derive(Deserialize)]
struct FlowBody {
    name: String,
    calendar_a: String,
    calendar_b: String,
    direction: String,
    busy_only: bool,
    propagate_deletes: bool,
    ignore_all_day: bool,
    interval_minutes: u32,
}

#[derive(Deserialize)]
struct OAuthQuery {
    code: Option<String>,
    state: Option<String>,
    error: Option<String>,
}

#[derive(Serialize)]
struct ConnectedAccount {
    id: String,
    provider: String,
    label: String,
    calendars: Vec<db::CalendarOut>,
    #[serde(skip_serializing_if = "Option::is_none")]
    discover_error: Option<String>,
}
