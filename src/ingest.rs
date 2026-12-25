//! Write-only local ingest Unix socket (`$XDG_RUNTIME_DIR/tern-companion-ingest.sock`).
//! Enforces `0600` socket permissions and `SO_PEERCRED` same-UID verification on every
//! connection, exposing strictly least-privilege ingest routes with zero master Bearer
//! token requirement and zero access to `/v1/gitlab/*`, `/v1/system/*`, or `/v1/voice/*`.
use crate::{App, Error, handoff, health, rewrite, ring, workspace};
use axum::{
    Router,
    extract::{DefaultBodyLimit, Request},
    http::header,
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use std::{
    env, fs, io,
    os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use tokio::net::{UnixListener, UnixStream};

pub const SOCKET_NAME: &str = "tern-companion-ingest.sock";

pub fn current_uid() -> io::Result<u32> {
    Ok(fs::metadata("/proc/self")?.uid())
}

pub fn default_socket_path() -> io::Result<PathBuf> {
    if let Some(explicit) = env::var_os("TERN_COMPANION_INGEST_SOCK")
        && !explicit.is_empty()
    {
        return Ok(PathBuf::from(explicit));
    }
    let uid = current_uid()?;
    let runtime_dir = env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .unwrap_or_else(|| PathBuf::from(format!("/run/user/{uid}")));
    Ok(runtime_dir.join(SOCKET_NAME))
}

pub struct PeerCredUnixListener {
    listener: UnixListener,
    expected_uid: u32,
}

impl PeerCredUnixListener {
    pub fn new(listener: UnixListener, expected_uid: u32) -> Self {
        Self {
            listener,
            expected_uid,
        }
    }
}

impl axum::serve::Listener for PeerCredUnixListener {
    type Io = UnixStream;
    type Addr = tokio::net::unix::SocketAddr;

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        loop {
            match self.listener.accept().await {
                Ok((stream, addr)) => {
                    if let Ok(cred) = stream.peer_cred()
                        && cred.uid() == self.expected_uid
                    {
                        return (stream, addr);
                    }
                    // Fail closed on SO_PEERCRED mismatch or error before HTTP parsing.
                    drop(stream);
                }
                Err(e) => {
                    if !matches!(
                        e.kind(),
                        io::ErrorKind::ConnectionRefused
                            | io::ErrorKind::ConnectionAborted
                            | io::ErrorKind::ConnectionReset
                    ) {
                        tokio::time::sleep(Duration::from_millis(200)).await;
                    }
                }
            }
        }
    }

    fn local_addr(&self) -> io::Result<Self::Addr> {
        self.listener.local_addr()
    }
}

pub async fn bind_at(path: &Path, expected_uid: u32) -> io::Result<PeerCredUnixListener> {
    let uid = current_uid()?;
    let parent = path
        .parent()
        .ok_or_else(|| io::Error::other("ingest socket requires parent directory"))?;
    match parent.symlink_metadata() {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.is_dir() || meta.uid() != uid {
                return Err(io::Error::other("unsafe ingest socket directory"));
            }
            if meta.mode() & 0o022 != 0 {
                return Err(io::Error::other("ingest socket directory must not be group/world writable"));
            }
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(parent)?;
            fs::set_permissions(parent, fs::Permissions::from_mode(0o700))?;
        }
        Err(e) => return Err(e),
    }

    if let Ok(meta) = path.symlink_metadata() {
        if !meta.file_type().is_socket() || meta.uid() != uid {
            return Err(io::Error::other("unsafe ingest socket path"));
        }
        match UnixStream::connect(path).await {
            Err(e) if e.kind() == io::ErrorKind::ConnectionRefused => fs::remove_file(path)?,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Ok(_) => return Err(io::Error::other("ingest socket already in use")),
            Err(_) => {
                let _ = fs::remove_file(path);
            }
        }
    }

    let listener = UnixListener::bind(path)?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    Ok(PeerCredUnixListener::new(listener, expected_uid))
}

pub async fn bind() -> io::Result<(PathBuf, PeerCredUnixListener)> {
    let path = default_socket_path()?;
    let uid = current_uid()?;
    let listener = bind_at(&path, uid).await?;
    Ok((path, listener))
}

async fn ingest_access(req: Request, next: Next) -> Response {
    if req.headers().contains_key(header::ORIGIN) {
        return Error(403, "forbidden").into_response();
    }
    let mut response = next.run(req).await;
    if response.status().is_client_error()
        && !response
            .headers()
            .get(header::CONTENT_TYPE)
            .is_some_and(|v| v == "application/json")
    {
        response = match response.status().as_u16() {
            404 => Error(404, "not_found"),
            405 => Error(405, "method_not_allowed"),
            413 => Error(413, "request_too_large"),
            _ => Error(400, "invalid_request"),
        }
        .into_response();
    }
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        header::HeaderValue::from_static("no-store"),
    );
    response
}

/// Strictly least-privilege router exposed ONLY on `tern-companion-ingest.sock`.
pub fn router(
    app: App,
    gateway: Option<Arc<rewrite::Gateway>>,
    enhancer: Option<Arc<rewrite::Enhancer>>,
) -> Router {
    Router::new()
        .route(
            "/v1/health",
            get(health).with_state((app.clone(), gateway, enhancer)),
        )
        .route("/v1/workspace/targets", get(workspace::targets))
        .route(
            "/v1/handoff",
            post(handoff::create).layer(DefaultBodyLimit::max(256 * 1024)),
        )
        .route(
            "/v1/handoff/{id}/attachments",
            post(handoff::upload_attachment)
                .layer(DefaultBodyLimit::max(handoff::MAX_ATTACHMENT_BYTES)),
        )
        .route(
            "/v1/ring/push",
            post(ring::push).layer(DefaultBodyLimit::max(2 * 1024 * 1024)),
        )
        .layer(middleware::from_fn(ingest_access))
        .with_state(app)
}
