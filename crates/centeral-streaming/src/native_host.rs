#![forbid(unsafe_code)]

//! Main desktop backend. Construction does not enumerate sources or start
//! capture; a local sharing action selects the platform source first.

use crate::backend::{
    BoxFuture, Capabilities, CaptureSource, Description, InputReleaseReport, MediaBackend,
    ShutdownReport, StartContext, StartFailure, StartedHost, StartedViewer, VideoFormat,
};
use crate::input_cleanup::InputCleanupRegistry;
use crate::types::ProviderContext;
use crate::viewer_backend::ViewerBackend;
use std::sync::Arc;
#[cfg(target_os = "macos")]
use std::sync::Mutex;

pub struct NativeBackend {
    viewer: ViewerBackend,
    cleanup: Arc<InputCleanupRegistry>,
    #[cfg(target_os = "windows")]
    windows: Arc<crate::windows_catalog::WindowsSourceCatalog>,
    #[cfg(target_os = "macos")]
    mac: Arc<Mutex<crate::mac_catalog::MacSourceCatalog>>,
}

impl Default for NativeBackend {
    fn default() -> Self {
        Self::new()
    }
}

impl NativeBackend {
    pub fn new() -> Self {
        Self {
            viewer: ViewerBackend::new(),
            cleanup: Arc::new(InputCleanupRegistry::new()),
            #[cfg(target_os = "windows")]
            windows: Arc::new(crate::windows_catalog::WindowsSourceCatalog::default()),
            #[cfg(target_os = "macos")]
            mac: Arc::new(Mutex::new(crate::mac_catalog::MacSourceCatalog::default())),
        }
    }
}

impl MediaBackend for NativeBackend {
    fn cleanup_status(&self) -> Option<InputReleaseReport> {
        self.cleanup.status()
    }

    fn retry_cleanup(&self) -> BoxFuture<'static, ShutdownReport> {
        let cleanup = self.cleanup.clone();
        Box::pin(async move { cleanup.retry().await })
    }

    fn retire_context(&self, provider: &ProviderContext) {
        // The workspace calls this only after its source jobs have joined.
        // Source catalogs contain account-bound selection state; the inert
        // release registry deliberately retains none of those credentials.
        #[cfg(target_os = "windows")]
        self.windows.retire_context(provider);
        #[cfg(target_os = "macos")]
        self.mac
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .retire_context(provider);
        #[cfg(not(any(target_os = "windows", target_os = "macos")))]
        let _ = provider;
    }

    fn capabilities(&self) -> Capabilities {
        #[cfg(target_os = "windows")]
        {
            windows_capabilities(crate::windows_capture::capture_supported())
        }
        #[cfg(not(target_os = "windows"))]
        {
            let supported = cfg!(any(target_os = "linux", target_os = "macos"));
            Capabilities {
                can_host: supported,
                can_control: supported,
                uses_system_picker: cfg!(target_os = "linux"),
                unavailable_reason: (!supported)
                    .then(|| "Sharing is unavailable on this platform".into()),
            }
        }
    }

    fn sources(
        &self,
        provider: ProviderContext,
    ) -> BoxFuture<'static, Result<Vec<CaptureSource>, String>> {
        #[cfg(target_os = "windows")]
        {
            let catalog = self.windows.clone();
            return Box::pin(async move {
                // The controller owns this future until the native operation joins.
                tokio::task::spawn_blocking(move || catalog.refresh(&provider))
                    .await
                    .map_err(|_| "The Windows source list did not complete".to_string())?
            });
        }
        #[cfg(target_os = "macos")]
        {
            let catalog = self.mac.clone();
            return Box::pin(async move {
                tokio::task::spawn_blocking(move || {
                    catalog
                        .lock()
                        .map_err(|_| "The macOS source list is unavailable".to_string())?
                        .list(&provider)
                })
                .await
                .map_err(|_| "The macOS source list did not complete".to_string())?
            });
        }
        #[cfg(not(any(target_os = "windows", target_os = "macos")))]
        {
            let _ = provider;
            Box::pin(async { Ok(Vec::new()) })
        }
    }

    fn start_host(
        &self,
        context: StartContext,
    ) -> BoxFuture<'static, Result<StartedHost, StartFailure>> {
        let cleanup = self.cleanup.clone();
        #[cfg(target_os = "windows")]
        let windows = self.windows.clone();
        #[cfg(target_os = "macos")]
        let mac = self.mac.clone();
        Box::pin(async move {
            if *context.stop.borrow()
                || context.stop.has_changed().is_err()
                || context.provider.account_id != context.binding.local_account
            {
                return Err("The sharing account is no longer current"
                    .to_string()
                    .into());
            }
            #[cfg(any(target_os = "linux", target_os = "windows", target_os = "macos"))]
            {
                // Provider-relayed media uses only a logical loopback identity.
                // Direct media needs an actual local interface; neither path
                // changes network configuration or uses public discovery.
                let bind_ip = if uses_provider_route(&context) {
                    std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST)
                } else {
                    local_ip_address::local_ip().map_err(|error| {
                        StartFailure::from(format!("Find local desktop media route: {error}"))
                    })?
                };
                if bind_ip.is_unspecified() || bind_ip.is_multicast() {
                    return Err("No local desktop media route is available"
                        .to_string()
                        .into());
                }
                // Own the single cleanup slot before any OS capture or source
                // consumption. An older failed input release blocks sharing,
                // while independent viewing remains available.
                let reservation = cleanup.reserve().await.map_err(StartFailure::from)?;
                #[cfg(target_os = "linux")]
                let platform = crate::linux_host_platform::start_platform(&context).await;
                #[cfg(target_os = "windows")]
                let platform = {
                    let source_id = context.source_id.clone().ok_or_else(|| {
                        StartFailure::from("Choose a display or window before sharing".to_string())
                    })?;
                    let provider = context.provider.clone();
                    let selected =
                        tokio::task::spawn_blocking(move || windows.consume(&provider, &source_id))
                            .await
                            .map_err(|_| {
                                StartFailure::from(
                                    "The Windows source selection did not complete".to_string(),
                                )
                            })?
                            .map_err(StartFailure::from)?;
                    crate::windows_host::start_platform(&context, selected.0, selected.1).await
                };
                #[cfg(target_os = "macos")]
                let platform = {
                    let source_id = context.source_id.clone().ok_or_else(|| {
                        StartFailure::from("Choose a display or window before sharing".to_string())
                    })?;
                    let provider = context.provider.clone();
                    let selected = tokio::task::spawn_blocking(move || {
                        mac.lock()
                            .map_err(|_| "The macOS source list is unavailable".to_string())?
                            .consume(&provider, &source_id)
                    })
                    .await
                    .map_err(|_| {
                        StartFailure::from(
                            "The macOS source selection did not complete".to_string(),
                        )
                    })?
                    .map_err(StartFailure::from)?;
                    crate::mac_host::start_platform(&context, selected).await
                };
                // Failed starts can retain an OS session. Always hand that owner
                // to the common cleanup path, including stop arriving mid-start.
                crate::host_runtime::start_shared_host(context, bind_ip, platform, reservation)
                    .await
            }
            #[cfg(not(any(target_os = "linux", target_os = "windows", target_os = "macos")))]
            {
                let _ = cleanup;
                Err("Desktop sharing is unavailable on this platform"
                    .to_string()
                    .into())
            }
        })
    }

    fn start_viewer(
        &self,
        context: StartContext,
        offer: Description,
        format: VideoFormat,
        control_permitted: bool,
    ) -> BoxFuture<'static, Result<StartedViewer, StartFailure>> {
        self.viewer
            .start_viewer(context, offer, format, control_permitted)
    }
}

fn uses_provider_route(context: &StartContext) -> bool {
    #[cfg(feature = "provider-route")]
    {
        context.provider_route.is_some()
    }
    #[cfg(not(feature = "provider-route"))]
    {
        let _ = context;
        false
    }
}

#[cfg(any(target_os = "windows", test))]
fn windows_capabilities(support: Result<bool, String>) -> Capabilities {
    let unavailable_reason = match support {
        Ok(true) => None,
        Ok(false) => Some("Screen sharing is unavailable on this Windows device".into()),
        Err(error) => Some(format!(
            "Windows screen sharing support could not be checked: {error}"
        )),
    };
    Capabilities {
        can_host: unavailable_reason.is_none(),
        can_control: unavailable_reason.is_none(),
        uses_system_picker: false,
        unavailable_reason,
    }
}

#[cfg(test)]
mod capability_tests {
    use super::windows_capabilities;

    #[test]
    fn unsupported_windows_capture_does_not_advertise_host_or_control() {
        let capabilities = windows_capabilities(Ok(false));
        assert!(!capabilities.can_host);
        assert!(!capabilities.can_control);
        assert!(!capabilities.uses_system_picker);
        assert!(capabilities.unavailable_reason.is_some());
    }

    #[test]
    fn failed_windows_support_query_preserves_reason_without_advertising_host() {
        let capabilities = windows_capabilities(Err("owned support query failed".into()));
        assert!(!capabilities.can_host);
        assert!(!capabilities.can_control);
        assert!(
            capabilities
                .unavailable_reason
                .unwrap()
                .contains("owned support query failed")
        );
    }

    #[test]
    fn supported_windows_capture_advertises_host_without_starting_capture() {
        let capabilities = windows_capabilities(Ok(true));
        assert!(capabilities.can_host);
        assert!(capabilities.can_control);
        assert!(!capabilities.uses_system_picker);
        assert!(capabilities.unavailable_reason.is_none());
    }
}
