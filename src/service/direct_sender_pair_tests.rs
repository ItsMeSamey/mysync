// Actual native SDK listeners over the original, genuinely enrolled same-account
// test services. No manual roster or peer state injection.
#[tokio::test(flavor = "current_thread")]
#[ignore = "owned enrolled encrypted Provider pair, explicit isolated runner"]
async fn native_direct_sender_waits_for_receiver_acceptance_and_saves_exact_bytes() {
    use centeral_sdk::Endpoint;
    use crate::service::loopback_goodput::GoodputSide;
    use std::time::Duration;
    let mut pair = SharingHistoryPair::new();
    let mut servers = Vec::new();
    let result = async {
        let seed: [u8;32] = rand::random();
        let account = hex::encode(peeroxide::KeyPair::from_seed(seed).public_key);
        // These exact existing helpers perform actual invite/approve/import/
        // commit, signed hello, replay and retained encrypted generation proof.
        tokio::time::timeout(Duration::from_secs(90),
            Box::pin(linked_device_setup(&mut pair,seed))).await.map_err(|_| "linked setup deadline")??;
        tokio::time::timeout(Duration::from_secs(30),
            Box::pin(bm_frame_ready(&mut pair,&account))).await.map_err(|_| "linked proof deadline")??;
        let mut sides = Vec::new();
        for index in 0..2 {
            let endpoint_path = pair.temp.path().join(format!("direct-sender-sdk-{index}/endpoint.json"));
            let server = Server::bind(endpoint_path.clone(),pair.nodes[index].service.clone())
                .await.map_err(|e|e.to_string())?;
            let (stop,stopped) = tokio::sync::oneshot::channel();
            // Retain original bound Server owner before reading its synthetic
            // endpoint or performing any external operation.
            let task = tokio::spawn(async move {
                server.run_until(async { let _ = stopped.await; }).await.map_err(|e|e.to_string())
            });
            servers.push((stop,task));
            let endpoint: Endpoint = serde_json::from_slice(&std::fs::read(&endpoint_path).map_err(|e|e.to_string())?)
                .map_err(|_| "fixture endpoint malformed")?;
            sides.push(GoodputSide { account_id:account.clone(),
                device_id:hex::encode(pair.swarms[index+1].local_public_key()),endpoint });
        }
        let right = sides.pop().unwrap();
        let left = sides.pop().unwrap();
        let root = pair.temp.path().to_path_buf();
        let actor = tokio::spawn(crate::direct_file_sender::tests::exercise_enrolled_pair(root,left,right));
        // Do not detach the original actor before returning. Even on a driver
        // fault, its bounded receiver wait stops the original work and joins.
        let mut drive_error = None;
        while !actor.is_finished() {
            if let Err(error) = pair.drive().await {
                drive_error.get_or_insert(error);
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        }
        let outcome = actor.await.map_err(|e|e.to_string())?;
        if let Some(error) = drive_error { return Err(error); }
        outcome
    }.await;
    let mut cleanup = Vec::new();
    for (stop,task) in servers {
        let _ = stop.send(());
        match task.await {
            Ok(Ok(())) => {},
            Ok(Err(error)) => cleanup.push(error),
            Err(error) => cleanup.push(error.to_string()),
        }
    }
    let paired_cleanup = pair.shutdown().await;
    result.unwrap();
    paired_cleanup.unwrap();
    assert!(cleanup.is_empty(), "{cleanup:?}");
}
