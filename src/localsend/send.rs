use super::*;
use anyhow::{bail, ensure};
use tokio::io::AsyncReadExt;

fn route(path: &str, params: &[(&str, &str)]) -> String {
    let query = form_urlencoded::Serializer::new(String::new())
        .extend_pairs(params.iter().copied())
        .finish();
    format!("{path}?{query}")
}

pub(super) async fn upload(
    net: Rc<Network>,
    id: String,
    mut cancel: watch::Receiver<bool>,
    peer: Peer,
    paths: Vec<PathBuf>,
) {
    let mut session = None;
    let result = tokio::select! {
        biased;
        _=cancel.changed()=>Err(anyhow::anyhow!("Transfer cancelled")),
        res=send(&net,&id,&peer,paths,&mut session)=>res,
    };
    if result.is_err() {
        if let Some(remote) = session {
            let path = route("cancel", &[("sessionId", &remote)]);
            let _ = timeout(
                Duration::from_secs(3),
                net.tls.post(&peer, &path, Body::empty(), 0, false),
            )
            .await;
        }
    }
    net.finish(&id, result.err().map(|e| e.to_string()));
}

async fn send(
    net: &Network,
    id: &str,
    peer: &Peer,
    paths: Vec<PathBuf>,
    session: &mut Option<String>,
) -> Result<()> {
    let mut files = HashMap::new();
    let mut local = Vec::new();
    for path in paths {
        let meta = tokio::fs::metadata(&path)
            .await
            .with_context(|| format!("Cannot read {}", path.display()))?;
        ensure!(meta.is_file(), "Select regular files");
        let key = token();
        let file_name = path
            .file_name()
            .context("Missing file name")?
            .to_string_lossy()
            .into_owned();
        files.insert(
            key.clone(),
            FileInfo {
                id: key.clone(),
                file_name,
                size: meta.len(),
                file_type: "application/octet-stream".into(),
                sha256: None,
            },
        );
        local.push((key, path, meta.len()));
    }
    ensure!(!files.is_empty(), "No files selected");
    let payload = serde_json::to_vec(&Offer {
        info: net.tls.info.clone(),
        files,
    })?;
    let size = payload.len();
    let reply = timeout(
        IDLE,
        net.tls.post(
            peer,
            "prepare-upload",
            Body::from(payload),
            size as u64,
            false,
        ),
    )
    .await??;
    match reply.status().as_u16() {
        204 => return Ok(()),
        403 => bail!("{} declined", peer.info.alias),
        401 => bail!("{} requires a PIN", peer.info.alias),
        409 => bail!("{} is busy", peer.info.alias),
        200 => (),
        code => bail!("Device returned HTTP {code}"),
    }
    let grant: Grant = serde_json::from_slice(reply.body())?;
    *session = Some(grant.session_id.clone());
    local.retain(|(key, _, _)| grant.files.contains_key(key));
    ensure!(!local.is_empty(), "No files accepted");
    net.job.borrow_mut().as_mut().context("Cancelled")?.total =
        local.iter().map(|(_, _, n)| *n).sum();
    net.advance(id, 0);
    for (key, path, size) in local {
        {
            let mut guard = net.display.lock().unwrap();
            if let Some(t) = guard.transfer.as_mut() {
                t.detail = path
                    .file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .into_owned();
                guard.wake();
            }
        }
        let mut file = tokio::fs::File::open(&path).await?;
        let (mut tx, body) = Body::channel();
        let path = route(
            "upload",
            &[
                ("sessionId", &grant.session_id),
                ("fileId", &key),
                ("token", &grant.files[&key]),
            ],
        );
        let request = async {
            let reply = net.tls.post(peer, &path, body, size, true).await?;
            ensure!(
                reply.status().is_success(),
                "Upload failed ({})",
                reply.status()
            );
            anyhow::Ok(())
        };
        let stream = async move {
            let mut remaining = size;
            let mut buf = vec![0; 64 * 1024];
            while remaining > 0 {
                let limit = remaining.min(buf.len() as u64) as usize;
                let n = file.read(&mut buf[..limit]).await?;
                ensure!(n != 0, "Source file changed during transfer");
                timeout(
                    IDLE,
                    tx.send_data(hyper::body::Bytes::copy_from_slice(&buf[..n])),
                )
                .await??;
                remaining -= n as u64;
                net.advance(id, n as u64);
            }
            anyhow::Ok(())
        };
        tokio::try_join!(request, stream)?;
    }
    Ok(())
}
