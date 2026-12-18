use super::*;
fn network(home: &std::path::Path, port: u16) -> Rc<Network> {
    Rc::new(Network {
        home: home.into(),
        tls: Transport::new(port, &home.join("identity")).unwrap(),
        display: Default::default(),
        peers: Default::default(),
        job: Default::default(),
    })
}

#[tokio::test]
async fn encrypted_transfer_accept_decline_and_cancel() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let home = tempfile::tempdir().unwrap();
            let files = tempfile::tempdir().unwrap();
            let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
            let addr = listener.local_addr().unwrap();
            let receiver = network(home.path(), addr.port());
            let sender = network(files.path(), PORT);
            let server = receiver.clone();
            tokio::task::spawn_local(async move {
                loop {
                    let (tcp, addr) = listener.accept().await.unwrap();
                    let net = server.clone();
                    tokio::task::spawn_local(async move {
                        serve_peer(net, tcp, addr.ip()).await;
                    });
                }
            });
            let peer = Peer {
                info: receiver.tls.info.clone(),
                addr,
            };
            assert!(register(sender.clone(), peer.clone()).await);
            assert_eq!(
                receiver.display.lock().unwrap().peers[0].info,
                sender.tls.info
            );
            let paths = [
                files.path().join("work.txt"),
                files.path().join("empty.txt"),
            ];
            let contents = vec![42u8; 180_000];
            std::fs::write(&paths[0], &contents).unwrap();
            std::fs::write(&paths[1], []).unwrap();
            for decision in [false, true] {
                let (id, rx) = sender.begin("Send".into(), "".into(), 0, None);
                let transfer = tokio::task::spawn_local(send::upload(
                    sender.clone(),
                    id,
                    rx,
                    peer.clone(),
                    paths.to_vec(),
                ));
                timeout(Duration::from_secs(5), async {
                    loop {
                        if receiver.job.borrow().is_some() {
                            break;
                        }
                        tokio::task::yield_now().await;
                    }
                })
                .await
                .unwrap();
                assert!(!home.path().join("Downloads").exists());
                let request = receiver.display.lock().unwrap().transfer.clone().unwrap();
                assert!(request.pending);
                act(&receiver, Command::Decide(request.id, decision));
                timeout(Duration::from_secs(5), transfer)
                    .await
                    .unwrap()
                    .unwrap();
                assert!(receiver.job.borrow().is_none());
                if !decision {
                    assert!(
                        sender
                            .display
                            .lock()
                            .unwrap()
                            .error
                            .as_deref()
                            .unwrap()
                            .contains("declined")
                    );
                }
            }
            assert_eq!(
                std::fs::read(home.path().join("Downloads/work.txt")).unwrap(),
                contents
            );
            assert_eq!(
                std::fs::metadata(home.path().join("Downloads/empty.txt"))
                    .unwrap()
                    .len(),
                0
            );

            // Cancel a live, partially written upload and ensure its temporary file is discarded.
            let (id, _) = receiver.begin("Receive".into(), "".into(), 8, None);
            let info = FileInfo {
                id: "f".into(),
                file_name: "unfinished".into(),
                size: 8,
                file_type: String::new(),
                sha256: None,
            };
            receiver.job.borrow_mut().as_mut().unwrap().incoming = Some(receive::Incoming {
                ip: addr.ip(),
                directory: home.path().join("Downloads"),
                remaining: 1,
                files: HashMap::from([("f".into(), (info, "t".into()))]),
            });
            let (mut writer, body) = Body::channel();
            let req = hyper::Request::post(format!(
                "{}upload?sessionId={id}&fileId=f&token=t",
                transport::API
            ))
            .body(body)
            .unwrap();
            let upload =
                tokio::task::spawn_local(receive::handle(receiver.clone(), addr.ip(), req));
            writer.send_data("part".into()).await.unwrap();
            receiver.finish(&id, None);
            assert_eq!(upload.await.unwrap().unwrap().status(), 409);
            assert_eq!(
                std::fs::read_dir(home.path().join("Downloads"))
                    .unwrap()
                    .count(),
                2
            );
        })
        .await;
}
