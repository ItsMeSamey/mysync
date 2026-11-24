//! The managed review needs cancellation to remain distinct from chooser failure.
#![forbid(unsafe_code)]

use std::path::PathBuf;

#[cfg(target_os = "linux")]
use iced_winit::winit;

const TITLE: &str = "Choose this application's sync folder";

#[path = "managed_folder_picker_portal.rs"]
pub(crate) mod portal;
pub use portal::ChooserFailure;
#[cfg(all(test, target_os = "linux"))]
use portal::file_failure;
#[cfg(target_os = "linux")]
use portal::{choose_portal, transfer_folder_failure};
#[cfg(all(test, target_os = "linux"))]
use portal::{portal_result, selected_path};

#[cfg(target_os = "linux")]
pub(crate) async fn choose() -> Result<Option<PathBuf>, ChooserFailure> {
    choose_portal(TITLE, true).await
}

#[cfg(not(target_os = "linux"))]
pub(crate) async fn choose() -> Result<Option<PathBuf>, ChooserFailure> {
    Ok(rfd::AsyncFileDialog::new()
        .set_title(TITLE)
        .pick_folder()
        .await
        .map(|handle| handle.path().to_path_buf()))
}

#[cfg(target_os = "linux")]
pub(crate) fn file_parent_failure() -> ChooserFailure {
    ChooserFailure::new(
        "window-parent-unavailable",
        "Could not open the file chooser for this window. No file was selected. Try again.",
    )
}

// Retain the compositor export through the corresponding portal response.
#[cfg(target_os = "linux")]
#[derive(Clone)]
pub struct SendFileParent(std::sync::Arc<std::sync::Mutex<Option<ParentExport>>>);

#[cfg(all(test, target_os = "linux"))]
pub(crate) fn inert_send_file_parent_fixture() -> SendFileParent {
    // No parent export exists, so this value cannot open a portal even if polled.
    SendFileParent(std::sync::Arc::new(std::sync::Mutex::new(None)))
}

#[cfg(target_os = "linux")]
struct ParentExport {
    identifier: ashpd::WindowIdentifierType,
    _wayland_lease: Option<winit::platform::wayland::PortalParentExport>,
}

#[cfg(target_os = "linux")]
impl std::fmt::Debug for SendFileParent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SendFileParent")
    }
}

#[cfg(target_os = "linux")]
pub(crate) async fn export_send_file_parent(
    window: std::sync::Arc<winit::window::Window>,
) -> Result<SendFileParent, ChooserFailure> {
    use ashpd::WindowIdentifierType;
    use iced::window::raw_window_handle::{HasWindowHandle, RawWindowHandle};
    use winit::platform::wayland::WindowExtWayland;

    // The only platform-specific work here is to initiate an asynchronous
    // export through the existing Winit Wayland dispatch queue.
    let xid = match window.window_handle().map(|handle| handle.as_raw()) {
        Ok(RawWindowHandle::Xlib(handle)) => Some(handle.window),
        Ok(RawWindowHandle::Xcb(handle)) => Some(handle.window.get().into()),
        Ok(RawWindowHandle::Wayland(_)) => None,
        _ => return Err(file_parent_failure()),
    };
    let export = if let Some(xid) = xid.filter(|xid| *xid != 0) {
        ParentExport {
            identifier: WindowIdentifierType::X11(xid),
            _wayland_lease: None,
        }
    } else {
        let (reply, handle) = tokio::sync::oneshot::channel();
        let lease = window
            .export_portal_parent(move |handle| {
                let _ = reply.send(handle);
            })
            .ok_or_else(file_parent_failure)?;
        let handle = tokio::time::timeout(std::time::Duration::from_secs(5), handle)
            .await
            .ok()
            .and_then(Result::ok)
            .filter(|handle| !handle.is_empty())
            .ok_or_else(file_parent_failure)?;
        ParentExport {
            identifier: WindowIdentifierType::Wayland(handle),
            _wayland_lease: Some(lease),
        }
    };
    Ok(SendFileParent(std::sync::Arc::new(std::sync::Mutex::new(
        Some(export),
    ))))
}

#[cfg(target_os = "linux")]
pub(crate) async fn choose_transfer_files(
    parent: SendFileParent,
) -> Result<Option<Vec<PathBuf>>, ChooserFailure> {
    use ashpd::desktop::file_chooser::OpenFileRequest;
    use portal::{file_failure, portal_result, selected_paths};
    let parent = parent
        .0
        .lock()
        .ok()
        .and_then(|mut parent| parent.take())
        .ok_or_else(file_parent_failure)?;
    let request = OpenFileRequest::default()
        .multiple(true)
        .title("Choose files");
    let response = request
        .send_with_exported_parent(&parent.identifier)
        .await
        .and_then(|request| request.response());
    match response {
        Ok(files) => selected_paths(files.uris()).map(Some).map_err(file_failure),
        Err(error) => portal_result(Err(error))
            .map(|_| None)
            .map_err(file_failure),
    }
}

#[cfg(not(target_os = "linux"))]
pub(crate) async fn choose_transfer_files() -> Result<Option<Vec<PathBuf>>, ChooserFailure> {
    Ok(rfd::AsyncFileDialog::new()
        .set_title("Choose files")
        .pick_files()
        .await
        .map(|files| {
            files
                .into_iter()
                .map(|file| file.path().to_path_buf())
                .collect()
        }))
}

pub(crate) async fn choose_transfer_folder() -> Result<Option<PathBuf>, ChooserFailure> {
    #[cfg(target_os = "linux")]
    {
        choose_portal("Choose where to save the received file", true)
            .await
            .map_err(transfer_folder_failure)
    }
    #[cfg(not(target_os = "linux"))]
    {
        Ok(rfd::AsyncFileDialog::new()
            .set_title("Choose where to save the received file")
            .pick_folder()
            .await
            .map(|folder| folder.path().to_path_buf()))
    }
}

#[cfg(all(test, target_os = "linux"))]
pub(crate) fn incomplete_file_selection_fixture() -> ChooserFailure {
    file_failure(
        portal_result(Err(ashpd::Error::Response(
            ashpd::desktop::ResponseError::Other,
        )))
        .unwrap_err(),
    )
}

#[cfg(all(test, target_os = "linux"))]
pub(crate) fn transfer_failure_fixture(folder: bool) -> ChooserFailure {
    let failure = portal_result(Err(ashpd::Error::NoResponse)).unwrap_err();
    if folder {
        transfer_folder_failure(failure)
    } else {
        file_failure(failure)
    }
}

#[cfg(all(test, target_os = "linux"))]
pub(crate) fn render_failures() -> [(&'static str, &'static str); 2] {
    [
        (
            "portal-denied",
            portal_result(Err(ashpd::Error::Portal(ashpd::PortalError::NotAllowed(
                String::new(),
            ))))
            .unwrap_err()
            .message(),
        ),
        (
            "portal-error",
            portal_result(Err(ashpd::Error::NoResponse))
                .unwrap_err()
                .message(),
        ),
    ]
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use ashpd::{Error, PortalError, desktop::ResponseError};

    #[test]
    fn only_explicit_portal_cancellation_is_no_selection() {
        for error in [
            Error::Response(ResponseError::Cancelled),
            Error::Portal(PortalError::Cancelled("backend cancellation detail".into())),
        ] {
            assert_eq!(portal_result(Err(error)), Ok(None));
        }
        for error in [
            Error::Response(ResponseError::Other),
            Error::Portal(PortalError::NotAllowed("denied".into())),
            Error::Portal(PortalError::WindowDestroyed("closed".into())),
            Error::NoResponse,
        ] {
            assert!(
                portal_result(Err(error)).is_err(),
                "a failed chooser is not cancellation"
            );
        }
    }

    #[test]
    fn backend_details_never_enter_failure_presentation_or_diagnostics() {
        const PRIVATE: &str = "/private/account-token/provider-request/folder";
        let failed =
            portal_result(Err(Error::Portal(PortalError::Failed(PRIVATE.into())))).unwrap_err();
        let denied =
            portal_result(Err(Error::Portal(PortalError::NotAllowed(PRIVATE.into())))).unwrap_err();
        assert_eq!(failed.category(), "portal-failed");
        assert_eq!(denied.category(), "portal-not-allowed");
        assert!(
            file_failure(failed)
                .message()
                .contains("No file was selected.")
        );
        assert!(
            transfer_folder_failure(failed)
                .message()
                .contains("No folder was selected.")
        );
        assert!(!file_failure(denied).message().contains("review"));
        assert!(!transfer_folder_failure(denied).message().contains("review"));
        for failure in [
            failed,
            denied,
            file_failure(failed),
            file_failure(denied),
            transfer_folder_failure(failed),
            transfer_folder_failure(denied),
        ] {
            assert!(!failure.message().contains(PRIVATE));
            assert!(!failure.category().contains(PRIVATE));
            assert!(!format!("{failure:?}").contains(PRIVATE));
        }
    }

    #[test]
    fn a_successful_portal_response_requires_exactly_one_local_location() {
        let local = ashpd::url::Url::parse("file:///tmp/owned%20folder").unwrap();
        assert_eq!(
            selected_path(std::slice::from_ref(&local)),
            Ok(Some(PathBuf::from("/tmp/owned folder")))
        );
        let encoded = ashpd::url::Url::parse("file:///tmp/owned%3Fname%23suffix").unwrap();
        assert_eq!(
            selected_path(&[encoded]),
            Ok(Some(PathBuf::from("/tmp/owned?name#suffix")))
        );
        assert_eq!(selected_path(&[]).unwrap_err().category(), "missing-uri");
        assert_eq!(
            selected_path(&[local.clone(), local])
                .unwrap_err()
                .category(),
            "multiple-uris"
        );
        for unsupported in [
            "https://example.invalid/folder",
            "https://localhost/folder",
            "file://other-host/private/folder",
            "file:///tmp/folder?private=metadata",
            "file:///tmp/folder#private-fragment",
            "file:///tmp/folder?",
            "file:///tmp/folder#",
        ] {
            let failure =
                selected_path(&[ashpd::url::Url::parse(unsupported).unwrap()]).unwrap_err();
            assert_eq!(failure.category(), "unsupported-location");
            assert!(!failure.message().contains(unsupported));
        }
    }
}
