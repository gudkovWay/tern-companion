//! Local, owner-only pairing grants. No control route exists over HTTP.
use crate::{App, auth::Pairing};
use std::{
    fs, io,
    os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt},
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{UnixListener, UnixStream},
};

pub async fn bind(app: &App) -> io::Result<UnixListener> {
    let dir = app.home.join(".config/tern-companion");
    let uid = fs::metadata("/proc/self")?.uid();
    let meta = dir.symlink_metadata()?;
    if !meta.is_dir() || meta.uid() != uid || meta.mode() & 0o777 != 0o700 {
        return Err(io::Error::other("private companion directory required"));
    }
    let path = dir.join("control.sock");
    if let Ok(meta) = path.symlink_metadata() {
        if !meta.file_type().is_socket() || meta.uid() != uid {
            return Err(io::Error::other("unsafe control socket path"));
        }
        match UnixStream::connect(&path).await {
            Err(e) if e.kind() == io::ErrorKind::ConnectionRefused => fs::remove_file(&path)?,
            _ => return Err(io::Error::other("control socket in use")),
        }
    }
    let listener = UnixListener::bind(&path)?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    Ok(listener)
}

async fn open(app: &App, mut stream: UnixStream, uid: u32) -> io::Result<()> {
    if stream.peer_cred()?.uid() != uid {
        return Ok(());
    }
    // One fixed-length frame, followed by SHUT_WR. Never echo the code.
    let mut frame = [0; 12];
    stream.read_exact(&mut frame).await?;
    if !frame.starts_with(b"PAIR ") || frame[11] != b'\n' || stream.read(&mut [0]).await? != 0 {
        return Ok(());
    }
    let Ok(code) = std::str::from_utf8(&frame[5..11]) else {
        return Ok(());
    };
    let Ok(grant) = Pairing::new(None, Some(code)) else {
        return Ok(());
    };
    *app.pairing
        .lock()
        .map_err(|_| io::Error::other("pairing unavailable"))? = grant;
    stream.write_all(b"OK\n").await
}

pub async fn serve(app: App, listener: UnixListener) -> io::Result<()> {
    let uid = fs::metadata("/proc/self")?.uid();
    loop {
        let (stream, _) = listener.accept().await?;
        // Bound both pending work and the time a broken client can occupy the socket.
        let _ = tokio::time::timeout(Duration::from_secs(2), open(&app, stream, uid)).await;
    }
}
