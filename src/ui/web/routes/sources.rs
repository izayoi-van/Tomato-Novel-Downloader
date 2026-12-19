use super::super::{request_policy::ClientAddress, state::AppState};
use crate::sources;
use axum::{Extension, Json, extract::State, http::StatusCode};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::Semaphore;

type Error = (StatusCode, Json<Value>);
type Response = Result<Json<Value>, Error>;
static SLOTS: Semaphore = Semaphore::const_new(2);

fn local_or_authenticated(state: &AppState, client: &ClientAddress) -> Result<(), Error> {
    if state.auth.is_none() && !client.direct_loopback {
        return Err((
            StatusCode::FORBIDDEN,
            Json(json!({"error":"远程管理书源请先启用 Web 密码"})),
        ));
    }
    Ok(())
}

pub(super) async fn run(f: impl FnOnce() -> anyhow::Result<Value> + Send + 'static) -> Response {
    let permit = SLOTS.try_acquire().map_err(|_| {
        (
            StatusCode::TOO_MANY_REQUESTS,
            Json(json!({"error":"书源任务繁忙，请稍后重试"})),
        )
    })?;
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        f().map(Json).map_err(|e| {
            (
                StatusCode::BAD_REQUEST,
                Json(json!({"error":format!("{e:#}")})),
            )
        })
    })
    .await
    .map_err(|_| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error":"书源任务失败"})),
        )
    })?
}

pub(crate) async fn list() -> Response {
    run(sources::list).await
}

#[derive(Deserialize)]
pub(crate) struct Import {
    data: Option<String>,
    url: Option<String>,
    example: Option<String>,
}

pub(crate) async fn import(
    State(state): State<AppState>,
    Extension(client): Extension<ClientAddress>,
    Json(req): Json<Import>,
) -> Response {
    local_or_authenticated(&state, &client)?;
    run(move || match (req.data, req.url, req.example.as_deref()) {
        (Some(data), None, None) => sources::import(&data),
        (None, Some(url), None) => sources::import_url(url.trim()),
        (None, None, Some("offline")) => {
            sources::import(include_str!("../../../../examples/offline-demo.json"))
        }
        (None, None, Some("wiki")) => sources::import(include_str!(
            "../../../../examples/wikisource-zh-classics.json"
        )),
        _ => anyhow::bail!("请选择一种导入方式"),
    })
    .await
}

#[derive(Deserialize)]
pub(crate) struct Manage {
    id: String,
    action: String,
}

pub(crate) async fn manage(
    State(state): State<AppState>,
    Extension(client): Extension<ClientAddress>,
    Json(req): Json<Manage>,
) -> Response {
    local_or_authenticated(&state, &client)?;
    run(move || sources::manage(&req.id, &req.action)).await
}
