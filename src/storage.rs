use std::{
    io,
    path::{Component, Path, PathBuf},
};

use axum::{
    body::{Body, Bytes},
    extract::{Path as AxumPath, State},
    http::{
        header::{self, HeaderMap, HeaderValue},
        StatusCode,
    },
    response::Response,
};
use tokio::{
    fs,
    io::{AsyncReadExt, AsyncSeekExt, SeekFrom},
};
use tokio_util::io::ReaderStream;
use tracing::info;

use crate::{
    app::{AppError, AppState},
    auth::{new_token, require_user},
    systems::{System, SystemRegistry},
};

pub(crate) async fn get_rom(
    State(state): State<AppState>,
    headers: HeaderMap,
    AxumPath(path): AxumPath<String>,
) -> Result<Response, AppError> {
    require_user(&state, &headers).await?;
    validate_play_path(&state.systems, &path)?;
    let rom_path = join_checked(&state.roms_path, &path)?;
    stream_file(rom_path, headers).await
}

pub(crate) async fn get_save(
    State(state): State<AppState>,
    headers: HeaderMap,
    AxumPath(path): AxumPath<String>,
) -> Result<Response, AppError> {
    let user = require_user(&state, &headers).await?;
    validate_system_path(&state.systems, &path)?;
    validate_save_path(&path)?;
    let save_path = user_save_path(&state, &user.username, &path)?;
    let mut response = stream_file(save_path, headers).await?;
    // Saves change under the same URL; never let a cache hand back an old one.
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    Ok(response)
}

pub(crate) async fn put_save(
    State(state): State<AppState>,
    headers: HeaderMap,
    AxumPath(path): AxumPath<String>,
    body: Bytes,
) -> Result<impl axum::response::IntoResponse, AppError> {
    let user = require_user(&state, &headers).await?;
    validate_system_path(&state.systems, &path)?;
    validate_save_path(&path)?;
    if body.is_empty() {
        return Err(AppError::BadRequest("refusing to write empty save".into()));
    }
    let save_path = user_save_path(&state, &user.username, &path)?;
    if let Some(parent) = save_path.parent() {
        fs::create_dir_all(parent).await.map_err(|err| {
            AppError::Internal(format!(
                "failed to create save directory {}: {err}",
                parent.display()
            ))
        })?;
    }
    let tmp = save_path.with_extension(format!(
        "{}.tmp.{}",
        save_path
            .extension()
            .and_then(|ext| ext.to_str())
            .unwrap_or("save"),
        new_token()
    ));
    fs::write(&tmp, &body).await.map_err(|err| {
        AppError::Internal(format!(
            "failed to write temporary save file {}: {err}",
            tmp.display()
        ))
    })?;
    if let Err(err) = fs::rename(&tmp, &save_path).await {
        let _ = fs::remove_file(&tmp).await;
        return Err(AppError::Internal(format!(
            "failed to commit save file {}: {err}",
            save_path.display()
        )));
    }
    info!(
        username = %user.username,
        save = %path,
        bytes = body.len(),
        "save stored"
    );
    Ok(StatusCode::NO_CONTENT)
}

pub(crate) fn validate_play_path<'a>(
    registry: &'a SystemRegistry,
    path: &str,
) -> Result<&'a System, AppError> {
    let system = validate_system_path(registry, path)?;
    let rom_path = join_checked(Path::new(""), path)?;
    if !system.supports_file(&rom_path) {
        return Err(AppError::BadRequest("unrecognized ROM extension".into()));
    }
    Ok(system)
}

pub(crate) fn encode_path(path: &str) -> String {
    path.split('/')
        .map(|segment| urlencoding::encode(segment).into_owned())
        .collect::<Vec<_>>()
        .join("/")
}

/// Top-level ROM folders are console roots; only recognized ones are listed.
/// Nested directories under a recognized system are always listed.
pub(crate) fn list_directory(registry: &SystemRegistry, browse_path: &str, name: &str) -> bool {
    if !browse_path.is_empty() {
        return true;
    }
    registry.for_folder(name).is_some()
}

pub(crate) fn validate_system_path<'a>(
    registry: &'a SystemRegistry,
    path: &str,
) -> Result<&'a System, AppError> {
    let segments = sanitize_segments(path)?;
    let first = segments
        .first()
        .ok_or_else(|| AppError::BadRequest("missing system".into()))?;
    registry
        .for_folder(first)
        .ok_or_else(|| AppError::BadRequest(format!("unrecognized system folder: {first}")))
}

pub(crate) fn join_checked(base: &Path, raw_path: &str) -> Result<PathBuf, AppError> {
    let mut path = base.to_path_buf();
    for segment in sanitize_segments(raw_path)? {
        path.push(segment);
    }
    Ok(path)
}

fn sanitize_segments(raw_path: &str) -> Result<Vec<String>, AppError> {
    if raw_path.contains('\\') {
        return Err(AppError::BadRequest("invalid path separator".into()));
    }
    let path = Path::new(raw_path);
    let mut segments = Vec::new();
    for component in path.components() {
        match component {
            Component::Normal(segment) => segments.push(segment.to_string_lossy().to_string()),
            Component::CurDir => {}
            _ => return Err(AppError::BadRequest("invalid path".into())),
        }
    }
    Ok(segments)
}

fn validate_save_path(path: &str) -> Result<(), AppError> {
    let name = sanitize_segments(path)?
        .last()
        .cloned()
        .ok_or_else(|| AppError::BadRequest("save path is empty".into()))?;
    let valid_state = name
        .rsplit_once(".state")
        .is_some_and(|(_, slot)| !slot.is_empty() && slot.chars().all(|c| c.is_ascii_digit()));
    if name.ends_with(".srm") || valid_state {
        Ok(())
    } else {
        Err(AppError::BadRequest(
            "save path must end in .srm or .stateN".into(),
        ))
    }
}

fn user_save_path(state: &AppState, username: &str, raw_path: &str) -> Result<PathBuf, AppError> {
    let mut base = (*state.saves_path).clone();
    base.push(username);
    join_checked(&base, raw_path)
}

pub(crate) async fn stream_file(path: PathBuf, headers: HeaderMap) -> Result<Response, AppError> {
    let metadata = fs::metadata(&path).await.map_err(|err| match err.kind() {
        io::ErrorKind::NotFound => AppError::NotFound,
        _ => err.into(),
    })?;
    if !metadata.is_file() {
        return Err(AppError::NotFound);
    }
    let len = metadata.len();
    let range = headers
        .get(header::RANGE)
        .and_then(|value| value.to_str().ok())
        .map(parse_range)
        .transpose()?;
    let (start, end, status) = match range {
        Some((start, end)) => {
            if start >= len {
                return Err(AppError::RangeNotSatisfiable);
            }
            (
                start,
                end.min(len.saturating_sub(1)),
                StatusCode::PARTIAL_CONTENT,
            )
        }
        None => (0, len.saturating_sub(1), StatusCode::OK),
    };
    let bytes_to_read = if len == 0 { 0 } else { end - start + 1 };
    let mut file = fs::File::open(&path).await?;
    file.seek(SeekFrom::Start(start)).await?;
    let body = Body::from_stream(ReaderStream::new(file.take(bytes_to_read)));

    let mut builder = Response::builder().status(status);
    builder = builder.header(header::ACCEPT_RANGES, "bytes");
    builder = builder.header(header::CONTENT_LENGTH, bytes_to_read.to_string());
    if status == StatusCode::PARTIAL_CONTENT {
        builder = builder.header(header::CONTENT_RANGE, format!("bytes {start}-{end}/{len}"));
    }
    if let Some(mime) = mime_guess::from_path(&path).first() {
        builder = builder.header(header::CONTENT_TYPE, mime.as_ref());
    }
    builder
        .body(body)
        .map_err(|err| AppError::Internal(err.to_string()))
}

fn parse_range(value: &str) -> Result<(u64, u64), AppError> {
    let range = value
        .strip_prefix("bytes=")
        .ok_or_else(|| AppError::BadRequest("unsupported range unit".into()))?;
    let (start, end) = range
        .split_once('-')
        .ok_or_else(|| AppError::BadRequest("invalid range".into()))?;
    if start.is_empty() {
        return Err(AppError::BadRequest(
            "suffix ranges are not supported".into(),
        ));
    }
    let start = start
        .parse::<u64>()
        .map_err(|_| AppError::BadRequest("invalid range start".into()))?;
    let end = if end.is_empty() {
        u64::MAX
    } else {
        end.parse::<u64>()
            .map_err(|_| AppError::BadRequest("invalid range end".into()))?
    };
    if end < start {
        return Err(AppError::BadRequest(
            "range end precedes range start".into(),
        ));
    }
    Ok((start, end))
}

pub(crate) fn save_path_for_rom(path: &str) -> String {
    Path::new(path)
        .with_extension("")
        .to_string_lossy()
        .into_owned()
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;

    #[test]
    fn rejects_path_traversal() {
        assert!(sanitize_segments("../secret").is_err());
        assert!(sanitize_segments("nes/../../secret").is_err());
        assert!(sanitize_segments("/nes/game.nes").is_err());
        assert!(sanitize_segments("nes\\game.nes").is_err());
    }

    #[test]
    fn accepts_nested_normal_paths() {
        assert_eq!(
            sanitize_segments("nes/Mario/game.nes").unwrap(),
            vec!["nes", "Mario", "game.nes"]
        );
    }

    #[test]
    fn rejects_unknown_system_folder() {
        let emulatorjs_path =
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/emulatorjs/data");
        let registry = SystemRegistry::new(&emulatorjs_path, &HashMap::new()).unwrap();
        assert!(validate_system_path(&registry, "unknown/sonic.bin").is_err());
        assert!(validate_system_path(&registry, "genesis/sonic.bin").is_ok());
    }

    #[test]
    fn root_browser_hides_unrecognized_system_folders() {
        let emulatorjs_path =
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/emulatorjs/data");
        let registry = SystemRegistry::new(&emulatorjs_path, &HashMap::new()).unwrap();
        assert!(list_directory(&registry, "", "nes"));
        assert!(list_directory(&registry, "", "genesis"));
        assert!(!list_directory(&registry, "", "Unknown Console"));
        assert!(!list_directory(&registry, "", "bios"));
        // Nested dirs under a recognized system stay visible.
        assert!(list_directory(&registry, "nes", "Homebrew"));
        assert!(list_directory(&registry, "nes", "anything"));
    }

    #[test]
    fn parses_simple_ranges() {
        assert_eq!(parse_range("bytes=10-20").unwrap(), (10, 20));
        assert_eq!(parse_range("bytes=10-").unwrap(), (10, u64::MAX));
        assert!(parse_range("items=10-20").is_err());
        assert!(parse_range("bytes=-20").is_err());
    }

    #[test]
    fn accepts_only_srm_and_numbered_state_paths() {
        assert!(validate_save_path("nes/Game.srm").is_ok());
        assert!(validate_save_path("nes/Game.state1").is_ok());
        assert!(validate_save_path("nes/Game.state10").is_ok());
        assert!(validate_save_path("nes/Game.state").is_err());
        assert!(validate_save_path("nes/Game.state-old").is_err());
        assert!(validate_save_path("nes/Game.state1.tmp").is_err());
    }

    #[test]
    fn save_path_replaces_the_rom_extension() {
        assert_eq!(
            save_path_for_rom("nes/Super Mario Bros.nes"),
            "nes/Super Mario Bros"
        );
        assert_eq!(
            save_path_for_rom("snes/Game (Rev 1).en.sfc"),
            "snes/Game (Rev 1).en"
        );
    }
}
