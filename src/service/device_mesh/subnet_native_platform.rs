//! One original platform Consumer writer, retained by the session worker.
use super::{Result, packets};
use std::sync::{Arc, Mutex};
use tokio::sync::Mutex as AsyncMutex;

pub(super) struct PlatformNative {
    prepared: AsyncMutex<Option<packets::DeviceSubnetNativePrepared>>,
    cleanup: Mutex<Option<Arc<packets::DeviceSubnetNativeCleanup>>>,
}
impl PlatformNative {
    pub(super) fn new(prepared: packets::DeviceSubnetNativePrepared) -> Result<Self> {
        if prepared.plan().role != packets::DeviceSubnetNativeRole::Consumer {
            return Err("The platform packet adapter accepts only a subnet Consumer".into());
        }
        Ok(Self {
            prepared: AsyncMutex::new(Some(prepared)),
            cleanup: Mutex::new(None),
        })
    }
    pub(super) async fn claim(&self) -> Result<packets::DeviceSubnetNativeLease> {
        // Hold this guard through activation: Stop cannot observe a taken
        // preparation before its cleanup capability is published or abandoned.
        let mut prepared = self.prepared.lock().await;
        let original = prepared
            .take()
            .ok_or("Original platform subnet preparation already claimed")?;
        let (lease, cleanup) = original.activate().await?;
        *self
            .cleanup
            .lock()
            .map_err(|_| "Original platform cleanup lock poisoned")? = Some(Arc::new(cleanup));
        Ok(lease)
    }
    pub(super) fn status(&self) -> Result<Option<packets::DeviceSubnetNativeStatus>> {
        self.cleanup
            .lock()
            .map_err(|_| "Original platform cleanup lock poisoned")?
            .as_ref()
            .map(|cleanup| cleanup.status())
            .transpose()
    }
    /// Only the original platform owner calls this after its writer joined and
    /// descriptor closed; timeout or a missing JNI reply is not that evidence.
    pub(super) async fn writer_joined(&self) -> Result<()> {
        let mut prepared = self.prepared.lock().await;
        // No writer can subsequently claim an unentered preparation.
        prepared.take();
        let cleanup = self
            .cleanup
            .lock()
            .map_err(|_| "Original platform cleanup lock poisoned")?
            .clone();
        if let Some(cleanup) = cleanup {
            cleanup.writer_joined().await?;
        }
        Ok(())
    }
    pub(super) async fn finish(&self) -> Result<()> {
        let mut prepared = self.prepared.lock().await;
        prepared.take(); // An unclaimed preparation has no descriptor or writer.
        let cleanup = self
            .cleanup
            .lock()
            .map_err(|_| "Original platform cleanup lock poisoned")?
            .clone();
        if let Some(cleanup) = cleanup {
            // Refuses an unjoined writer; retain debt instead of waiting on the
            // counted packet whose completion belongs to the platform owner.
            cleanup.stop().await?;
        }
        Ok(())
    }
}
