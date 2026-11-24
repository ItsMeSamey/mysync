//! One retained pump for the exact reviewed export. Metadata selects a route;
//! actual session/peer/resource authorization stays in the Provider admission.
use super::*;
use centeral_sdk::live_folder_request::{FolderMessage, RequestDecoder};

// Constructed only inside the original retained pump. The private field binds
// cleanup continuation to its exact Owner; public Export callers cannot mint it.
pub(super) struct SessionRetirement {
    owner: Arc<Owner>,
}
impl SessionRetirement {
    pub(super) fn owns(&self, owner: &Arc<Owner>) -> bool {
        Arc::ptr_eq(&self.owner, owner)
    }
}

pub(super) async fn run(export: Export, mut cursor: u64) -> Result<()> {
    let retirement = SessionRetirement {
        owner: export.owner.clone(),
    };
    let mut stopped = export.owner.signal.subscribe();
    let mut sessions = BTreeMap::<String, RequestDecoder>::new();
    let mut uploads = BTreeMap::<String, centeral_sdk::live_folder_upload::Decoder>::new();
    loop {
        let response = tokio::select! {
            biased;
            _ = cancelled(&mut stopped) => return Ok(()),
            response = export.service.handle(&export.owner.approved.app, Request::WaitEvents {
                after_sequence: cursor, limit: 128, timeout_ms: 30_000,
            }) => response,
        };
        let Response::Events(events) = response else {
            return Err("Original folder event stream unavailable".into());
        };
        for event in events {
            cursor = cursor.max(event.sequence);
            if export.owner.stop.load(Ordering::Acquire) {
                return Ok(());
            }
            match event.event {
                Event::SessionRequested(requested)
                    if selects(&requested, &export.owner.approved) =>
                {
                    if sessions.contains_key(&requested.id) || uploads.contains_key(&requested.id) {
                        continue;
                    }
                    if sessions.len() + uploads.len() >= wire::MAX_TICKETS {
                        export
                            .service
                            .reject_folder_session(&export.owner.approved, &requested)
                            .await?;
                        continue;
                    }
                    match export
                        .service
                        .accept_folder_session(&export.owner.approved, &requested)
                        .await
                    {
                        Ok(()) => {
                            if requested.protocol == centeral_sdk::live_folder_upload::PROTOCOL {
                                let profile = export
                                    .service
                                    .folder_upload_profile(&export.owner.approved, &requested.id)
                                    .await?;
                                uploads.insert(
                                    requested.id.clone(),
                                    centeral_sdk::live_folder_upload::Decoder::for_profile(profile)
                                        .map_err(|_| "Invalid upload decoder profile")?,
                                );
                            } else {
                                sessions.insert(requested.id.clone(), RequestDecoder::default());
                            }
                        }
                        Err(_) => {
                            // Accept may already own durable Open if its exact send
                            // failed. Close that claim; otherwise reject only the
                            // still-identical Requested row, never a replacement.
                            if export
                                .service
                                .validate_folder_cleanup_session(
                                    &export.owner.approved,
                                    &requested.id,
                                )
                                .await
                                .is_ok()
                            {
                                export
                                    .service
                                    .close_folder_adapter_session(
                                        &export.owner.approved,
                                        &requested.id,
                                    )
                                    .await?;
                                export
                                    .release_closed_session(&requested.id, Some(&retirement))
                                    .await?;
                            } else {
                                export
                                    .service
                                    .reject_folder_session(&export.owner.approved, &requested)
                                    .await?;
                            }
                        }
                    }
                }
                Event::SessionData {
                    session_id,
                    payload,
                } if uploads.contains_key(&session_id) => {
                    let requests = uploads
                        .get_mut(&session_id)
                        .ok_or("Original upload decoder unavailable")?
                        .requests(&payload);
                    let mut failed = requests.is_err();
                    if let Ok(requests) = requests {
                        for request in requests {
                            if export.dispatch_upload(&session_id, request).await.is_err() {
                                failed = true;
                                break;
                            }
                        }
                    }
                    if failed {
                        export
                            .service
                            .close_folder_adapter_session(&export.owner.approved, &session_id)
                            .await?;
                        export
                            .release_closed_session(&session_id, Some(&retirement))
                            .await?;
                        uploads.remove(&session_id);
                    }
                }
                Event::SessionData {
                    session_id,
                    payload,
                } if sessions.contains_key(&session_id) => {
                    let messages = sessions
                        .get_mut(&session_id)
                        .ok_or("Original folder decoder unavailable")?
                        .push(&payload);
                    let mut failed = messages.is_err();
                    if let Ok(messages) = messages {
                        for message in messages {
                            let closing = matches!(&message, FolderMessage::Close { .. });
                            if export
                                .dispatch_hosted(&session_id, message, &retirement)
                                .await
                                .is_err()
                            {
                                failed = true;
                                break;
                            }
                            if closing {
                                sessions.remove(&session_id);
                                break;
                            }
                        }
                    }
                    if failed {
                        export
                            .service
                            .close_folder_adapter_session(&export.owner.approved, &session_id)
                            .await?;
                        export
                            .release_closed_session(&session_id, Some(&retirement))
                            .await?;
                        sessions.remove(&session_id);
                        if let Ok(mut view) = export.owner.projection.lock() {
                            view.issue = Some(FolderReadFailure::Unavailable);
                        }
                    }
                }
                Event::SessionChanged(session)
                    if sessions.contains_key(&session.id)
                        && matches!(
                            session.status,
                            SessionStatus::Closed | SessionStatus::Rejected
                        ) =>
                {
                    export
                        .release_closed_session(&session.id, Some(&retirement))
                        .await?;
                    sessions.remove(&session.id);
                }
                Event::SessionChanged(session)
                    if uploads.contains_key(&session.id)
                        && matches!(
                            session.status,
                            SessionStatus::Closed | SessionStatus::Rejected
                        ) =>
                {
                    export
                        .release_closed_session(&session.id, Some(&retirement))
                        .await?;
                    uploads.remove(&session.id);
                }
                _ => {}
            }
        }
    }
}

fn selects(session: &SessionRecord, approved: &ApprovedExport) -> bool {
    session.owner_app == approved.app
        && matches!(
            session.protocol.as_str(),
            wire::PROTOCOL | centeral_sdk::live_folder_upload::PROTOCOL
        )
        && session.transport == SessionTransport::ReliableStream
        && session.metadata.get("centeral.live_folder.export_id") == Some(&approved.id)
        && session.metadata.get("centeral.live_folder.export_revision")
            == Some(&approved.revision.to_string())
}
