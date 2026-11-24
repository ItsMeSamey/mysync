//! Export the exact Wayland toplevel on Winit's existing event queue.
#![forbid(unsafe_code)]

use std::sync::{Arc, Mutex};

use sctk::globals::GlobalData;
use sctk::reexports::client::globals::GlobalList;
use sctk::reexports::client::protocol::wl_surface::WlSurface;
use sctk::reexports::client::{Connection, Dispatch, Proxy, QueueHandle};
use wayland_protocols::xdg::foreign::{zv1, zv2};
use zv1::client::{zxdg_exported_v1, zxdg_exporter_v1};
use zv2::client::{zxdg_exported_v2, zxdg_exporter_v2};

use super::super::state::WinitState;

#[derive(Clone)]
pub(crate) enum Exporter {
    V1(zxdg_exporter_v1::ZxdgExporterV1),
    V2(zxdg_exporter_v2::ZxdgExporterV2),
}

pub(crate) enum Export {
    V1(zxdg_exported_v1::ZxdgExportedV1, Reply),
    V2(zxdg_exported_v2::ZxdgExportedV2, Reply),
}

#[derive(Clone)]
pub(crate) struct Reply(Arc<Mutex<Option<Box<dyn FnOnce(String) + Send>>>>);

impl Reply {
    fn take(&self) -> Option<Box<dyn FnOnce(String) + Send>> {
        self.0.lock().ok()?.take()
    }

    fn send(&self, handle: String) {
        if let Some(reply) = self.take() {
            reply(handle);
        }
    }
}

impl Exporter {
    pub(crate) fn bind(globals: &GlobalList, queue: &QueueHandle<WinitState>) -> Option<Self> {
        globals.bind(queue, 1..=1, GlobalData).ok().map(Self::V2)
            .or_else(|| globals.bind(queue, 1..=1, GlobalData).ok().map(Self::V1))
    }

    pub(crate) fn request(&self, surface: &WlSurface, queue: &QueueHandle<WinitState>,
        reply: impl FnOnce(String) + Send + 'static,
    ) -> Export {
        let reply = Reply(Arc::new(Mutex::new(Some(Box::new(reply)))));
        match self {
            Self::V1(exporter) => Export::V1(exporter.export(surface, queue, reply.clone()), reply),
            Self::V2(exporter) => Export::V2(exporter.export_toplevel(surface, queue, reply.clone()), reply),
        }
    }
}

impl Drop for Export {
    fn drop(&mut self) {
        match self {
            Self::V1(proxy, reply) => {
                drop(reply.take());
                proxy.destroy();
            }
            Self::V2(proxy, reply) => {
                drop(reply.take());
                proxy.destroy();
            }
        }
    }
}

macro_rules! dispatch_foreign {
    ($module:ident, $exporter:ident, $exported_module:ident, $exported:ident) => {
        impl Dispatch<$module::$exporter, GlobalData> for WinitState {
            fn event(_: &mut Self, _: &$module::$exporter, _: <$module::$exporter as Proxy>::Event,
                _: &GlobalData, _: &Connection, _: &QueueHandle<Self>) {}
        }

        impl Dispatch<$exported_module::$exported, Reply> for WinitState {
            fn event(_: &mut Self, _: &$exported_module::$exported,
                event: <$exported_module::$exported as Proxy>::Event,
                reply: &Reply, _: &Connection, _: &QueueHandle<Self>) {
                if let $exported_module::Event::Handle { handle } = event {
                    reply.send(handle);
                }
            }
        }
    };
}

dispatch_foreign!(zxdg_exporter_v1, ZxdgExporterV1, zxdg_exported_v1, ZxdgExportedV1);
dispatch_foreign!(zxdg_exporter_v2, ZxdgExporterV2, zxdg_exported_v2, ZxdgExportedV2);
