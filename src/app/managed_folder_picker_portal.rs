//! Ordinary portal requests and typed result validation shared by folder flows.
//! Cancellation is explicit; backend failure never dispatches another chooser.
#![forbid(unsafe_code)]
#[cfg(target_os = "linux")]
use std::path::PathBuf;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ChooserFailure {
    category: &'static str,
    message: &'static str,
}

impl ChooserFailure {
    #[cfg(target_os = "linux")]
    pub(super) const fn new(category: &'static str, message: &'static str) -> Self {
        Self { category, message }
    }

    pub(crate) fn category(self) -> &'static str {
        self.category
    }

    pub(crate) fn message(self) -> &'static str {
        self.message
    }
}

/// Transfer pickers use the same ordinary portal and explicit cancellation boundary.
/// No portal failure may dispatch another backend or widen access.
#[cfg(target_os = "linux")]
pub(crate) async fn choose_portal(
    title: &str,
    directory: bool,
) -> Result<Option<PathBuf>, ChooserFailure> {
    use ashpd::desktop::file_chooser::OpenFileRequest;
    let mut request = OpenFileRequest::default().multiple(false).title(title);
    if directory {
        request = request.directory(true);
    }
    portal_result(request.send().await.and_then(|request| request.response()))
}

#[cfg(target_os = "linux")]
pub(super) fn selected_paths(uris: &[ashpd::url::Url]) -> Result<Vec<PathBuf>, ChooserFailure> {
    if uris.is_empty() {
        return Err(ChooserFailure::new(
            "missing-uri",
            "The system file chooser did not return any files.",
        ));
    }
    uris.iter().map(local_path).collect()
}

/// Shared folders use the same ordinary portal and typed failure boundary.
/// Neither entry retries with another backend after denial or a missing response.
#[cfg(target_os = "linux")]
/// Original one-file source picker for outbound new-file additions.
pub(crate) async fn choose_shared_upload() -> Result<Option<PathBuf>, ChooserFailure> {
    choose_portal("Choose one file to add", false)
        .await
        .map_err(file_failure)
}

#[cfg(target_os = "linux")]
pub(crate) async fn choose_shared_folder() -> Result<Option<PathBuf>, ChooserFailure> {
    choose_portal("Choose a folder to share", true)
        .await
        .map_err(transfer_folder_failure)
}

/// Read-only saved-recovery inspection uses the same ordinary folder portal.
#[cfg(target_os = "linux")]
pub(crate) async fn choose_shared_recovery() -> Result<Option<PathBuf>, ChooserFailure> {
    choose_portal("Choose the folder to inspect", true)
        .await
        .map_err(transfer_folder_failure)
}

#[cfg(target_os = "linux")]
pub(crate) async fn choose_shared_copy(name: &str) -> Result<Option<PathBuf>, ChooserFailure> {
    use ashpd::desktop::file_chooser::SaveFileRequest;
    let request = SaveFileRequest::default()
        .title("Save a copy")
        .current_name(name);
    portal_result(request.send().await.and_then(|request| request.response())).map_err(file_failure)
}

#[cfg(target_os = "linux")]
pub(crate) fn file_failure(failure: ChooserFailure) -> ChooserFailure {
    let message = match failure.category {
        "portal-not-allowed" => {
            "The desktop did not allow the file chooser request. No file was selected."
        }
        "portal-unavailable" => {
            "The system file chooser is unavailable. No file was selected. Try again when it is available."
        }
        "response-other" => {
            "The system file chooser ended without completing the selection. No file was selected."
        }
        "missing-uri" | "multiple-uris" => {
            "The system file chooser did not return one file. No file was selected."
        }
        "unsupported-location" => {
            "The selected location is not a local file Centeral can use. No file was selected."
        }
        _ => {
            "The system file chooser could not complete the request. No file was selected. Try again."
        }
    };
    ChooserFailure {
        category: failure.category,
        message,
    }
}

#[cfg(target_os = "linux")]
pub(crate) fn transfer_folder_failure(failure: ChooserFailure) -> ChooserFailure {
    let message = match failure.category {
        "portal-not-allowed" => {
            "The desktop did not allow the folder chooser request. No folder was selected."
        }
        "portal-unavailable" => {
            "The system folder chooser is unavailable. No folder was selected. Try again when it is available."
        }
        "response-other" => {
            "The system folder chooser ended without completing the selection. No folder was selected."
        }
        "missing-uri" | "multiple-uris" => {
            "The system folder chooser did not return one folder. No folder was selected."
        }
        "unsupported-location" => {
            "The selected location is not a local folder Centeral can use. No folder was selected."
        }
        _ => {
            "The system folder chooser could not complete the request. No folder was selected. Try again."
        }
    };
    ChooserFailure {
        category: failure.category,
        message,
    }
}

#[cfg(all(test, target_os = "linux"))]
pub(crate) fn shared_picker_error_fixture(
    folder: bool,
    error: ashpd::Error,
) -> Result<Option<PathBuf>, ChooserFailure> {
    portal_result(Err(error)).map_err(if folder {
        transfer_folder_failure
    } else {
        file_failure
    })
}

#[cfg(target_os = "linux")]
pub(crate) fn portal_result(
    response: Result<ashpd::desktop::file_chooser::SelectedFiles, ashpd::Error>,
) -> Result<Option<PathBuf>, ChooserFailure> {
    use ashpd::{Error, PortalError, desktop::ResponseError};

    let files = match response {
        Ok(files) => files,
        Err(
            Error::Response(ResponseError::Cancelled) | Error::Portal(PortalError::Cancelled(_)),
        ) => {
            return Ok(None);
        }
        Err(error) => {
            // Keep backend payloads out of both the UI and diagnostic logs.
            let (category, message) = match error {
                Error::Portal(PortalError::NotAllowed(_)) => (
                    "portal-not-allowed",
                    "The desktop did not allow the folder chooser request. No folder was selected. You can cancel this review.",
                ),
                Error::PortalNotFound(_) => (
                    "portal-unavailable",
                    "The system folder chooser is unavailable. No folder was selected. Try again when it is available, or cancel.",
                ),
                Error::Response(ResponseError::Other) => (
                    "response-other",
                    "The system folder chooser ended without completing the selection. Try again, or cancel.",
                ),
                other => (
                    match other {
                        Error::Portal(PortalError::Failed(_)) => "portal-failed",
                        Error::Portal(PortalError::InvalidArgument(_)) => "portal-invalid-argument",
                        Error::Portal(PortalError::NotFound(_)) => "portal-not-found",
                        Error::Portal(PortalError::Exist(_)) => "portal-exists",
                        Error::Portal(PortalError::WindowDestroyed(_)) => "portal-window-destroyed",
                        Error::Portal(PortalError::ZBus(_)) | Error::Zbus(_) => "portal-transport",
                        Error::NoResponse => "portal-no-response",
                        Error::IO(_) => "portal-io",
                        Error::RequiresVersion(_, _) => "portal-version",
                        Error::InvalidAppID | Error::NulTerminated(_) | Error::ParseError(_) => {
                            "portal-invalid-request"
                        }
                        _ => "portal-error",
                    },
                    "The system folder chooser could not complete the request. No folder was selected. Try again, or cancel.",
                ),
            };
            return Err(ChooserFailure { category, message });
        }
    };
    selected_path(files.uris())
}

#[cfg(target_os = "linux")]
pub(crate) fn selected_path(uris: &[ashpd::url::Url]) -> Result<Option<PathBuf>, ChooserFailure> {
    let [uri] = uris else {
        return Err(ChooserFailure {
            category: if uris.is_empty() {
                "missing-uri"
            } else {
                "multiple-uris"
            },
            message: "The system folder chooser did not return one folder. No folder was selected. Try again, or cancel.",
        });
    };
    local_path(uri).map(Some)
}

#[cfg(target_os = "linux")]
fn local_path(uri: &ashpd::url::Url) -> Result<PathBuf, ChooserFailure> {
    // url::Url::to_file_path checks the host, but not the scheme or query/fragment.
    // Do not silently discard location metadata or reinterpret another scheme.
    if uri.scheme() != "file" || uri.query().is_some() || uri.fragment().is_some() {
        return Err(ChooserFailure {
            category: "unsupported-location",
            message: "The system folder chooser returned an unsupported folder location. No folder was selected. Try again, or cancel.",
        });
    }
    uri.to_file_path().map_err(|_| ChooserFailure {
        category: "unsupported-location",
        message: "The selected location is not a local folder Centeral can use. Choose a folder on this device, or cancel.",
    })
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use ashpd::{Error, PortalError, desktop::ResponseError};
    #[test]
    fn multiple_files_preserve_order_and_reject_the_whole_selection_on_unsupported_location() {
        let a = ashpd::url::Url::parse("file:///tmp/first%0Aphoto.jpg").unwrap();
        let b = ashpd::url::Url::parse("file:///tmp/second.jpg").unwrap();
        assert_eq!(
            selected_paths(&[a.clone(), b]).unwrap(),
            [
                PathBuf::from("/tmp/first\nphoto.jpg"),
                PathBuf::from("/tmp/second.jpg"),
            ]
        );
        let remote = ashpd::url::Url::parse("https://example.org/photo.jpg").unwrap();
        assert_eq!(
            selected_paths(&[a, remote]).unwrap_err().category(),
            "unsupported-location"
        );
        assert_eq!(selected_paths(&[]).unwrap_err().category(), "missing-uri");
    }

    #[test]
    fn shared_choose_and_save_keep_cancel_denial_and_missing_response_distinct() {
        for folder in [true, false] {
            assert_eq!(
                shared_picker_error_fixture(folder, Error::Response(ResponseError::Cancelled)),
                Ok(None)
            );
            assert_eq!(
                shared_picker_error_fixture(
                    folder,
                    Error::Portal(PortalError::Cancelled("private-backend".into()))
                ),
                Ok(None)
            );
            let denied = shared_picker_error_fixture(
                folder,
                Error::Portal(PortalError::NotAllowed("private-backend".into())),
            )
            .unwrap_err();
            let missing = shared_picker_error_fixture(folder, Error::NoResponse).unwrap_err();
            assert_eq!(denied.category(), "portal-not-allowed");
            assert_eq!(missing.category(), "portal-no-response");
            for failure in [denied, missing] {
                assert!(!format!("{failure:?}").contains("private-backend"));
                assert!(failure.message().contains(if folder {
                    "No folder was selected."
                } else {
                    "No file was selected."
                }));
            }
        }
    }
}
