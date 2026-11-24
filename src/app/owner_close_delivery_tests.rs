// Included inside the existing feature_lifecycle_tests module. Uses its retained
// temporary Provider; the test never runs a window-close effect or OS-user logout.
#[tokio::test(flavor = "current_thread")]
#[ignore = "owned local Provider lifecycle; sole selected runtime only"]
async fn normal_close_drains_exact_device_and_subnet_completions_before_provider_shutdown() {
    use futures::FutureExt;

    async fn owner_completion(task: Task<Message>) -> Message {
        let mut stream = iced_runtime::task::into_stream(task).expect("original owner Task");
        let replies = tokio::time::timeout(Duration::from_secs(5), async move {
            let mut replies = Vec::new();
            while let Some(action) = stream.next().await {
                match action {
                    iced_runtime::Action::Output(reply) => replies.push(reply),
                    _ => panic!("owner Task must only deliver its original result"),
                }
            }
            replies
        }).await.expect("finite original owner Task completes");
        assert_eq!(replies.len(), 1);
        replies.into_iter().next().unwrap()
    }
    for subnet_last in [false, true] {
        let mut fixture = fixture().await;
        let exercise = std::panic::AssertUnwindSafe(async {
            let account = fixture.state.public_key.clone();
            let generation = fixture.state.feature_generation;
            let mesh_task = fixture.state.device_mesh.begin_close_stop_test(
                fixture.observed.device_mesh_controller(), account.clone(), generation).map(Message::DeviceMesh);
            let (subnet_task, stale_subnet) = fixture.state.subnets.begin_close_recovery_test(
                fixture.observed.device_mesh_controller(), account.clone(), generation);
            assert!(!device_mesh_app::is_quiescent(&fixture.state.device_mesh));
            assert!(!subnet_app::is_quiescent(&fixture.state.subnets));
            assert!(!features_quiescent(&fixture.state));

            let window = iced::window::Id::unique();
            let close = update(&mut fixture.state, Message::WindowCloseRequested(window));
            assert_eq!(close.units(), 0, "entered owner Tasks already own their Stop/recovery work");
            assert_eq!(fixture.state.closing_window, Some(window));
            assert_eq!(fixture.state.feature_retirement, Some(FeatureRetirement::ExitAccount));
            assert!(fixture.state.service_runtime.is_some() && fixture.state.runtime_stops.is_empty());
            assert_eq!(fixture.observed.retirement_status(), service::RetirementStatus::Active);
            assert!(!fixture.state.final_close_started);

            // Let the real finite controller Tasks return, withholding only their
            // reducer delivery. No fabricated service completion clears an owner.
            let mesh = owner_completion(mesh_task).await;
            let subnet = owner_completion(subnet_task.map(Message::Subnets)).await;
            let Message::DeviceMesh(device_mesh_app::Message::Finished(value)) = &mesh else { panic!("original Stop reply"); };
            assert!(matches!(&value.1, Ok(device_mesh_app::Outcome::Stopped)));
            let stale_mesh = Message::DeviceMesh(device_mesh_app::Message::Finished(Box::new((value.0 + 1, value.1.clone()))));
            let Message::Subnets(subnet_app::Message::Mutated(stamp, result, true)) = &subnet else { panic!("original recovery reply"); };
            assert!(result.is_ok(), "the actual empty-session recovery must complete");
            let binding = DeviceDetailsBinding { account_id: account.clone(), generation,
                device_id: "owned-cleanup-test".into(), origin: Tab::Overview };
            let new_subnet_actions = [
                subnet_app::Message::Open(binding.clone()),
                subnet_app::Message::Action(subnet_app::Action::ReviewSetup(stamp.clone())),
                subnet_app::Message::Action(subnet_app::Action::Confirm(stamp.clone())),
                subnet_app::Message::Tick,
            ];
            for action in new_subnet_actions {
                assert!(!action.is_close_completion());
                assert_eq!(update(&mut fixture.state, Message::Subnets(action)).units(), 0);
            }
            for action in [
                device_mesh_app::Message::ReviewSet(binding.clone(), value.0),
                device_mesh_app::Message::ConfirmSet(binding.clone(), value.0),
                device_mesh_app::Message::ReviewNative(binding.clone(), value.0),
                device_mesh_app::Message::ConfirmNative(binding.clone(), value.0),
                device_mesh_app::Message::Tick,
            ] {
                assert!(!action.is_close_completion());
                assert_eq!(update(&mut fixture.state, Message::DeviceMesh(action)).units(), 0);
            }
            assert_eq!(update(&mut fixture.state, stale_mesh).units(), 0);
            assert_eq!(update(&mut fixture.state, Message::Subnets(stale_subnet)).units(), 0);
            assert!(!device_mesh_app::is_quiescent(&fixture.state.device_mesh));
            assert!(!subnet_app::is_quiescent(&fixture.state.subnets));
            assert!(fixture.state.service_runtime.is_some() && fixture.state.runtime_stops.is_empty());
            assert_eq!(fixture.observed.retirement_status(), service::RetirementStatus::Active);

            let (first, last) = if subnet_last { (mesh.clone(), subnet.clone()) } else { (subnet.clone(), mesh.clone()) };
            assert_eq!(update(&mut fixture.state, first).units(), 0);
            assert_eq!(device_mesh_app::is_quiescent(&fixture.state.device_mesh), subnet_last);
            assert_eq!(subnet_app::is_quiescent(&fixture.state.subnets), !subnet_last);
            assert!(fixture.state.service_runtime.is_some(), "one remaining owner still blocks retirement");
            let stop = update(&mut fixture.state, last);
            assert!(features_quiescent(&fixture.state));
            assert!(fixture.state.feature_retirement.is_none());
            assert!(fixture.state.service_runtime.is_none());
            assert_eq!(fixture.state.runtime_stops.len(), 1);
            let joined = stopped(stop).await;
            assert!(fixture.observed.is_ipc_finished());
            assert!(!fixture.root.path().join("endpoint.json").exists());
            let final_close = update(&mut fixture.state, joined);
            assert!(fixture.state.runtime_stops.is_empty());
            assert!(fixture.state.final_close_started && !fixture.state.logout_in_flight);
            assert!(final_close.units() > 0);
            drop(final_close); // Never close a real window from this reducer test.
            assert_eq!(update(&mut fixture.state, mesh).units(), 0);
            assert_eq!(update(&mut fixture.state, subnet).units(), 0);
            assert!(features_quiescent(&fixture.state) && fixture.state.runtime_stops.is_empty());
        }).catch_unwind().await;
        let cleanup = tokio::time::timeout(Duration::from_secs(5), fixture.observed.clone().shutdown()).await;
        if cleanup.is_err() {
            eprintln!("original Provider cleanup is unresolved; retained fixture {}", fixture.root.path().display());
            std::mem::forget(fixture);
        }
        match exercise {
            Ok(()) => assert!(cleanup.is_ok(), "original owned Provider cleanup joins"),
            Err(panic) => {
                eprintln!("original owned Provider cleanup joined={}", cleanup.is_ok());
                std::panic::resume_unwind(panic);
            }
        }
    }
}
