use super::{AppState, HttpReply};
use crate::security::{self, RequestAuthorization};
use axum::{
    extract::{
        multipart::MultipartError, DefaultBodyLimit, Extension, Json, Multipart, Path, Query, State,
    },
    http::StatusCode,
    response::{IntoResponse, Response},
};
use percent_encoding::{utf8_percent_encode, AsciiSet, NON_ALPHANUMERIC};
use rpi_extcore::{
    reply::{failure, IntoReply, ReplyKind},
    resources::ResourceScope,
    service::{
        self, CreateProjectRequest, FileQuery, ProjectFoldersQuery, ProjectMetadataRequest,
        RenameProjectRequest,
    },
    workspace::UPLOAD_LIMIT,
};
use serde::Deserialize;
use serde_json::json;

// The body includes the multipart delimiters and part headers in addition to
// the file bytes. Core separately enforces its limit on the decoded payload.
const UPLOAD_BODY_LIMIT: usize = UPLOAD_LIMIT + 64 * 1024;

/// Read-only resource catalog. `scope` is mandatory so the UI cannot request an
/// implicit (and possibly surprising) default scope.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ResourceCatalogQuery {
    #[serde(default)]
    scope: Option<String>,
}

pub(super) async fn project_resources(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Query(query): Query<ResourceCatalogQuery>,
) -> Response {
    let scope = match query.scope.as_deref() {
        Some("project") => ResourceScope::Project,
        Some("global") => ResourceScope::Global,
        _ => {
            return HttpReply(
                (
                    ReplyKind::InvalidInput,
                    json!({"error": "scope must be project or global"}),
                )
                    .into_reply(),
            )
            .into_response();
        }
    };
    HttpReply(state.backend.resource_catalog(id, scope).await.into_reply()).into_response()
}

pub(super) async fn project_metadata(
    State(state): State<AppState>,
    Extension(authorization): Extension<RequestAuthorization>,
    Path(id): Path<String>,
    Json(request): Json<ProjectMetadataRequest>,
) -> Response {
    let Some(_commit_fence) = security::commit_fence(&state.security, &authorization).await else {
        return security::unauthorized_response();
    };
    HttpReply(
        service::project_metadata(&state.backend, id, request)
            .await
            .into_reply(),
    )
    .into_response()
}

pub(super) async fn upload_project_file(
    State(state): State<AppState>,
    Extension(authorization): Extension<RequestAuthorization>,
    Path(id): Path<String>,
    mut multipart: Multipart,
) -> Response {
    let field = match multipart.next_field().await {
        Ok(Some(field)) => field,
        Ok(None) => {
            return HttpReply(failure(ReplyKind::InvalidInput, "file is required").into_reply())
                .into_response();
        }
        Err(error) => return multipart_error(error, "invalid upload"),
    };
    let filename = field.file_name().unwrap_or("upload").to_string();
    let bytes = match field.bytes().await {
        Ok(bytes) => bytes,
        Err(error) => return multipart_error(error, "cannot read upload"),
    };
    let Some(_commit_fence) = security::commit_fence(&state.security, &authorization).await else {
        return security::unauthorized_response();
    };
    HttpReply(
        service::upload_project_file(&state.backend, id, filename, bytes.into())
            .await
            .into_reply(),
    )
    .into_response()
}

fn multipart_error(error: MultipartError, invalid_message: &'static str) -> Response {
    let (kind, message) = if error.status() == StatusCode::PAYLOAD_TOO_LARGE {
        (ReplyKind::LimitExceeded, "upload request is too large")
    } else {
        (ReplyKind::InvalidInput, invalid_message)
    };
    HttpReply(failure(kind, message).into_reply()).into_response()
}

pub(super) async fn list_projects(State(state): State<AppState>) -> axum::response::Response {
    HttpReply(service::list_projects(&state.backend).await.into_reply()).into_response()
}

pub(super) async fn list_project_folders(
    State(state): State<AppState>,
    Query(query): Query<ProjectFoldersQuery>,
) -> axum::response::Response {
    HttpReply(
        service::list_project_folders(&state.backend, query)
            .await
            .into_reply(),
    )
    .into_response()
}

pub(super) async fn create_project(
    State(state): State<AppState>,
    Extension(authorization): Extension<RequestAuthorization>,
    Json(request): Json<CreateProjectRequest>,
) -> axum::response::Response {
    let Some(_commit_fence) = security::commit_fence(&state.security, &authorization).await else {
        return security::unauthorized_response();
    };
    HttpReply(
        service::create_project(&state.backend, request)
            .await
            .into_reply(),
    )
    .into_response()
}

pub(super) async fn rename_project(
    State(state): State<AppState>,
    Extension(authorization): Extension<RequestAuthorization>,
    Path(id): Path<String>,
    Json(request): Json<RenameProjectRequest>,
) -> axum::response::Response {
    let Some(_commit_fence) = security::commit_fence(&state.security, &authorization).await else {
        return security::unauthorized_response();
    };
    HttpReply(
        service::rename_project(&state.backend, id, request)
            .await
            .into_reply(),
    )
    .into_response()
}

pub(super) async fn project_files(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Query(query): Query<FileQuery>,
) -> axum::response::Response {
    HttpReply(
        service::project_files(&state.backend, id, query)
            .await
            .into_reply(),
    )
    .into_response()
}

pub(super) async fn project_file(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Query(query): Query<FileQuery>,
) -> axum::response::Response {
    HttpReply(
        service::project_file(&state.backend, id, query)
            .await
            .into_reply(),
    )
    .into_response()
}

pub(super) async fn project_image(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Query(query): Query<FileQuery>,
) -> axum::response::Response {
    match service::project_image(&state.backend, id, query).await {
        Ok(image) => (
            [(axum::http::header::CONTENT_TYPE, image.media_type)],
            image.bytes,
        )
            .into_response(),
        Err(error) => HttpReply(error.into_reply()).into_response(),
    }
}

pub(super) async fn project_download(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Query(query): Query<FileQuery>,
) -> axum::response::Response {
    match service::project_download(&state.backend, id, query).await {
        Ok(download) => {
            // An opaque attachment: the browser must never render these bytes.
            let disposition = attachment_disposition(&download.file_name);
            (
                [
                    (axum::http::header::CONTENT_TYPE, "application/octet-stream"),
                    (
                        axum::http::header::CONTENT_DISPOSITION,
                        disposition.as_str(),
                    ),
                    (axum::http::header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
                ],
                download.bytes,
            )
                .into_response()
        }
        Err(error) => HttpReply(error.into_reply()).into_response(),
    }
}

fn attachment_disposition(file_name: &str) -> String {
    const FILENAME_ENCODE_SET: &AsciiSet = &NON_ALPHANUMERIC.remove(b'.');
    let file_name = file_name.replace(
        |character: char| character.is_control() || matches!(character, '"' | '\\'),
        "_",
    );
    let ascii_name = file_name.replace(|character: char| !character.is_ascii(), "_");
    let disposition = format!("attachment; filename=\"{ascii_name}\"");
    if file_name.is_ascii() {
        disposition
    } else {
        let encoded = utf8_percent_encode(&file_name, FILENAME_ENCODE_SET);
        format!("{disposition}; filename*=UTF-8''{encoded}")
    }
}

pub(super) async fn project_document(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Query(query): Query<FileQuery>,
) -> axum::response::Response {
    match service::project_document(&state.backend, id, query).await {
        Ok(document) => (
            [
                (axum::http::header::CONTENT_TYPE, document.media_type),
                (axum::http::header::CONTENT_DISPOSITION, "inline"),
                (axum::http::header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
            ],
            document.bytes,
        )
            .into_response(),
        Err(error) => HttpReply(error.into_reply()).into_response(),
    }
}

pub(super) async fn project_status(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> axum::response::Response {
    HttpReply(
        service::project_status(&state.backend, id)
            .await
            .into_reply(),
    )
    .into_response()
}

pub(super) async fn project_diff(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Query(query): Query<FileQuery>,
) -> axum::response::Response {
    HttpReply(
        service::project_diff(&state.backend, id, query)
            .await
            .into_reply(),
    )
    .into_response()
}

pub(super) fn routes() -> axum::Router<AppState> {
    axum::Router::new()
        .route(
            "/api/v1/projects",
            axum::routing::get(list_projects).post(create_project),
        )
        .route(
            "/api/v1/project-folders",
            axum::routing::get(list_project_folders),
        )
        .route(
            "/api/v1/projects/{id}/rename",
            axum::routing::post(rename_project),
        )
        .route(
            "/api/v1/projects/{id}/metadata",
            axum::routing::post(project_metadata),
        )
        .route(
            "/api/v1/projects/{id}/files",
            axum::routing::get(project_files),
        )
        .route(
            "/api/v1/projects/{id}/upload",
            axum::routing::post(upload_project_file)
                .layer(DefaultBodyLimit::max(UPLOAD_BODY_LIMIT)),
        )
        .route(
            "/api/v1/projects/{id}/file",
            axum::routing::get(project_file),
        )
        .route(
            "/api/v1/projects/{id}/image",
            axum::routing::get(project_image),
        )
        .route(
            "/api/v1/projects/{id}/document",
            axum::routing::get(project_document),
        )
        .route(
            "/api/v1/projects/{id}/download",
            axum::routing::get(project_download),
        )
        .route(
            "/api/v1/projects/{id}/resources",
            axum::routing::get(project_resources),
        )
        .route(
            "/api/v1/projects/{id}/git/status",
            axum::routing::get(project_status),
        )
        .route(
            "/api/v1/projects/{id}/git/diff",
            axum::routing::get(project_diff),
        )
}

#[cfg(test)]
mod tests {
    use super::super::{app_state, secured_routes};
    use crate::{config::AppConfig, security::Security};
    use axum::{body::Body, http::StatusCode};
    use rpi_extcore::service::{list_projects, BackendConfig, Service};
    use std::sync::Arc;
    use tower::ServiceExt;

    #[test]
    fn download_disposition_preserves_safe_names_and_encodes_unicode() {
        for (file_name, expected) in [
            ("plain text.txt", "attachment; filename=\"plain text.txt\""),
            ("line\nbreak.txt", "attachment; filename=\"line_break.txt\""),
            ("quotes\".txt", "attachment; filename=\"quotes_.txt\""),
            (
                "预算 2026.txt",
                "attachment; filename=\"__ 2026.txt\"; filename*=UTF-8''%E9%A2%84%E7%AE%97%202026.txt",
            ),
        ] {
            let disposition = super::attachment_disposition(file_name);
            assert_eq!(axum::http::HeaderValue::from_str(&disposition).unwrap(), expected);
        }
    }

    #[tokio::test]
    async fn upload_distinguishes_the_file_limit_from_multipart_framing() {
        const FILE_LIMIT: usize = 20 * 1024 * 1024;
        let root = std::env::temp_dir().join(format!("rpi-upload-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let config = AppConfig {
            project: root.clone(),
            registry: root.join("registry.json"),
            ..AppConfig::default()
        };
        let core = Service::new(BackendConfig {
            project: config.project.clone(),
            registry: config.registry.clone(),
            ..Default::default()
        })
        .unwrap();
        let projects = list_projects(&core).await;
        let id = projects["projects"][0]["id"].as_str().unwrap();
        let (_shutdown, receiver) = tokio::sync::watch::channel(false);
        let mut state = app_state(core, &config, receiver);
        state.security = Arc::new(Security::new(vec!["localhost:3030".into()], None));
        let router = secured_routes(state, None);

        for (size, expected) in [
            (FILE_LIMIT, StatusCode::OK),
            (FILE_LIMIT + 1, StatusCode::PAYLOAD_TOO_LARGE),
            (FILE_LIMIT + 128 * 1024, StatusCode::PAYLOAD_TOO_LARGE),
        ] {
            let mut body = b"--upload\r\nContent-Disposition: form-data; name=\"file\"; filename=\"sample.bin\"\r\n\r\n".to_vec();
            body.resize(body.len() + size, b'a');
            body.extend_from_slice(b"\r\n--upload--\r\n");
            let request = axum::http::Request::post(format!("/api/v1/projects/{id}/upload"))
                .header("Host", "localhost:3030")
                .header("X-Rpi-Web", "1")
                .header("Content-Type", "multipart/form-data; boundary=upload")
                .body(Body::from(body))
                .unwrap();
            let response = router.clone().oneshot(request).await.unwrap();
            let status = response.status();
            let body = axum::body::to_bytes(response.into_body(), 4096)
                .await
                .unwrap();
            assert_eq!(status, expected, "{size} file bytes: {body:?}");
            if status == StatusCode::OK {
                let reply: serde_json::Value = serde_json::from_slice(&body).unwrap();
                let stored = root.join(reply["path"].as_str().unwrap());
                assert_eq!(std::fs::metadata(stored).unwrap().len(), size as u64);
            }
        }
        let uploads = std::fs::read_dir(root.join(".rpi/uploads")).unwrap();
        assert_eq!(uploads.count(), 1);
        std::fs::remove_dir_all(root).unwrap();
    }
}
