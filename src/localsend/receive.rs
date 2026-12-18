use super::*;
use hyper::{Method, Request, body::HttpBody};
use std::{convert::Infallible, path::Path};
use tempfile::NamedTempFile;
use tokio::io::AsyncWriteExt;
use transport::{API, limited_body};

pub(super) struct Incoming {
    pub(super) ip: IpAddr,
    pub(super) files: HashMap<String, (FileInfo, String)>,
    pub(super) remaining: usize,
    pub(super) directory: PathBuf,
}

// Hyper can drop a request future when the sender disconnects during approval or upload.
struct Cleanup<'a> {
    net: &'a Network,
    id: &'a str,
    armed: bool,
}
impl Drop for Cleanup<'_> {
    fn drop(&mut self) {
        if self.armed {
            self.net.finish(self.id, Some("Sender disconnected".into()));
        }
    }
}

fn downloads(home: &Path) -> std::io::Result<PathBuf> {
    for name in ["Downloads", "downloads", "download", "Download"] {
        let path = home.join(name);
        if path.is_dir() {
            return Ok(path);
        }
    }
    let path = home.join("Downloads");
    std::fs::create_dir_all(&path)?;
    Ok(path)
}

fn basename(name: &str) -> Option<&str> {
    name.rsplit(['/', '\\'])
        .next()
        .filter(|n| !matches!(*n, "" | "." | "..") && !n.chars().any(char::is_control))
}

fn commit(file: NamedTempFile, dir: &Path, name: &str) -> std::io::Result<()> {
    let path = Path::new(name);
    let stem = path.file_stem().unwrap_or_default().to_string_lossy();
    let ext = path
        .extension()
        .map(|s| format!(".{}", s.to_string_lossy()))
        .unwrap_or_default();
    let mut file = file;
    for n in 0.. {
        let dest = if n == 0 {
            dir.join(name)
        } else {
            dir.join(format!("{stem} ({n}){ext}"))
        };
        match file.persist_noclobber(dest) {
            Ok(_) => return Ok(()),
            Err(e) if e.error.kind() == std::io::ErrorKind::AlreadyExists => file = e.file,
            Err(e) => return Err(e.error),
        }
    }
    unreachable!()
}

pub(super) async fn handle(
    net: Rc<Network>,
    ip: IpAddr,
    mut req: Request<Body>,
) -> Result<Response<Body>, Infallible> {
    let query: HashMap<_, _> = form_urlencoded::parse(req.uri().query().unwrap_or("").as_bytes())
        .into_owned()
        .collect();
    let route = req.uri().path().strip_prefix(API).unwrap_or("");
    let res = match (req.method(), route) {
        (&Method::GET, "info") => response(200, json!(net.tls.info).to_string()),
        (&Method::POST, "register") => {
            match limited_body(req.body_mut())
                .await
                .ok()
                .and_then(|b| serde_json::from_slice(&b).ok())
            {
                Some(info) => {
                    net.remember(info, ip);
                    response(200, json!(net.tls.info).to_string())
                }
                None => response(400, "Invalid device"),
            }
        }
        (&Method::POST, "prepare-upload") => prepare(&net, ip, req.into_body()).await,
        (&Method::POST, "upload") => upload(&net, ip, &query, req.into_body()).await,
        (&Method::POST, "cancel") => {
            let id = query.get("sessionId").map(String::as_str).unwrap_or("");
            if net
                .job
                .borrow()
                .as_ref()
                .is_some_and(|j| j.id == id && j.incoming.as_ref().is_some_and(|s| s.ip == ip))
            {
                net.finish(id, None);
                response(200, "")
            } else {
                response(403, "Unknown session")
            }
        }
        _ => response(404, "Unknown route"),
    };
    Ok(res)
}

async fn prepare(net: &Network, ip: IpAddr, mut body: Body) -> Response<Body> {
    let Some(offer) = limited_body(&mut body)
        .await
        .ok()
        .and_then(|b| serde_json::from_slice::<Offer>(&b).ok())
    else {
        return response(400, "Invalid offer");
    };
    if net.job.borrow().is_some() {
        return response(409, "Busy");
    }
    if offer.files.is_empty()
        || offer.files.len() > 10000
        || offer
            .files
            .iter()
            .any(|(id, f)| id.is_empty() || *id != f.id || basename(&f.file_name).is_none())
    {
        return response(400, "Invalid files");
    }
    let Some(total) = offer
        .files
        .values()
        .try_fold(0u64, |sum, f| sum.checked_add(f.size))
    else {
        return response(400, "Invalid size");
    };
    let count = offer.files.len();
    let first = offer
        .files
        .values()
        .map(|f| f.file_name.as_str())
        .min()
        .unwrap();
    let summary = if count == 1 {
        first.to_string()
    } else {
        format!("{count} files · {first}")
    };
    let (tx, rx) = oneshot::channel();
    let (id, _) = net.begin(
        format!("File request from {}", offer.info.alias),
        format!("{summary} · {}", gtk::glib::format_size(total)),
        total,
        Some(tx),
    );
    let mut guard = Cleanup {
        net,
        id: &id,
        armed: true,
    };
    if !matches!(timeout(IDLE, rx).await, Ok(Ok(true))) {
        net.finish(&id, None);
        return response(403, "Declined");
    }
    let dir = downloads(&net.home);
    let dir = match dir {
        Ok(d) => d,
        Err(e) => {
            net.finish(&id, Some(e.to_string()));
            return response(500, "Downloads unavailable");
        }
    };
    let mut grants = HashMap::new();
    let mut files = HashMap::new();
    for (key, file) in offer.files {
        let auth = token();
        grants.insert(key.clone(), auth.clone());
        files.insert(key, (file, auth));
    }
    let mut job = net.job.borrow_mut();
    let Some(j) = job.as_mut().filter(|j| j.id == id) else {
        return response(403, "Cancelled");
    };
    j.incoming = Some(Incoming {
        ip,
        files,
        remaining: count,
        directory: dir,
    });
    j.touched = Instant::now();
    {
        let mut guard = net.display.lock().unwrap();
        if let Some(t) = guard.transfer.as_mut() {
            t.pending = false;
            t.progress = Some(0.0);
            t.title = format!("Receiving from {}", offer.info.alias);
            guard.wake();
        }
    }
    guard.armed = false;
    response(
        200,
        json!(Grant {
            session_id: id.clone(),
            files: grants
        })
        .to_string(),
    )
}

async fn upload(
    net: &Network,
    ip: IpAddr,
    query: &HashMap<String, String>,
    mut body: Body,
) -> Response<Body> {
    let (Some(id), Some(key), Some(auth)) = (
        query.get("sessionId"),
        query.get("fileId"),
        query.get("token"),
    ) else {
        return response(400, "Missing parameters");
    };
    let (file, dir, mut cancel) = {
        let mut current = net.job.borrow_mut();
        let Some(j) = current.as_mut().filter(|j| &j.id == id) else {
            return response(409, "No session");
        };
        let Some(s) = j.incoming.as_mut().filter(|s| s.ip == ip) else {
            return response(403, "Unknown sender");
        };
        if s.files.get(key).is_none_or(|(_, token)| token != auth) {
            return response(403, "Invalid token");
        }
        (
            s.files.remove(key).unwrap().0,
            s.directory.clone(),
            j.cancel.subscribe(),
        )
    };
    let mut guard = Cleanup {
        net,
        id,
        armed: true,
    };
    let receive = async {
        let tmp = NamedTempFile::new_in(&dir)?;
        let mut writer = tokio::fs::File::from_std(tmp.reopen()?);
        let mut written = 0u64;
        let mut hash = openssl::sha::Sha256::new();
        while let Some(chunk) = timeout(IDLE, body.data()).await? {
            let bytes = chunk?;
            written += bytes.len() as u64;
            anyhow::ensure!(written <= file.size, "File exceeds offered size");
            writer.write_all(&bytes).await?;
            if file.sha256.is_some() {
                hash.update(&bytes);
            }
            net.advance(id, bytes.len() as u64);
        }
        writer.flush().await?;
        anyhow::ensure!(written == file.size, "Incomplete file");
        anyhow::Ok((tmp, transport::hex(&hash.finish())))
    };
    let result = tokio::select! {
        biased;
        _ = cancel.changed() => Err((409, "Cancelled".to_owned())),
        bytes = receive => bytes.map_err(|e| (500, e.to_string())),
    };
    let result = result.and_then(|(tmp, digest)| {
        if file
            .sha256
            .is_some_and(|expected| !digest.eq_ignore_ascii_case(&expected))
        {
            return Err((422, "Checksum mismatch".into()));
        }
        commit(tmp, &dir, basename(&file.file_name).unwrap()).map_err(|e| (500, e.to_string()))
    });
    guard.armed = false;
    match result {
        Err((code, error)) => {
            net.finish(id, Some(error.clone()));
            response(code, error)
        }
        Ok(()) => {
            let last = net
                .job
                .borrow_mut()
                .as_mut()
                .and_then(|j| j.incoming.as_mut())
                .is_some_and(|s| {
                    s.remaining -= 1;
                    s.remaining == 0
                });
            if last {
                net.finish(id, None);
            }
            response(200, "")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn download_directory_priority_and_collision_safe_names() {
        let home = tempfile::tempdir().unwrap();
        for name in ["Download", "download", "downloads", "Downloads"] {
            let path = home.path().join(name);
            std::fs::create_dir(&path).unwrap();
            assert_eq!(downloads(home.path()).unwrap(), path);
        }
        let other = tempfile::tempdir().unwrap();
        let dir = downloads(other.path()).unwrap();
        assert_eq!(dir, other.path().join("Downloads"));
        assert_eq!(basename("../a.txt"), Some("a.txt"));
        assert_eq!(basename("dir/.."), None);
        std::fs::write(dir.join("a.txt"), b"existing").unwrap();
        commit(NamedTempFile::new_in(&dir).unwrap(), &dir, "a.txt").unwrap();
        assert_eq!(std::fs::read(dir.join("a.txt")).unwrap(), b"existing");
        assert!(dir.join("a (1).txt").is_file());
    }
}
