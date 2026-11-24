//! Private queue-admission hook. Ordinary BackendWorker clones have no hook.
use super::*;
use std::future::Future;
use std::pin::Pin;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DispatchKind {
    Blocks,
    Append,
    FileRead,
    FileWrite,
    FileInventory,
    Unsupported,
}

#[derive(Clone, Debug)]
pub(crate) struct Dispatch {
    pub(crate) path: PathBuf,
    pub(crate) kind: DispatchKind,
}

// The opaque guard normally owns the Provider state mutex. It is retained only
// through synchronous queue commitment, never across storage work or its reply.
pub(crate) type AdmissionGuard = Box<dyn Send>;
pub(crate) type AdmissionFuture<'a> =
    Pin<Box<dyn Future<Output = Result<AdmissionGuard, String>> + Send + 'a>>;
pub(crate) trait Admission: Send + Sync {
    fn admit<'a>(&'a self, dispatch: &'a Dispatch) -> AdmissionFuture<'a>;
}

impl Command {
    fn dispatch(&self) -> Result<Dispatch, String> {
        let (path, kind) = match self {
            Self::Owned { .. } => {
                return Err("completion-owned Provider work cannot use managed admission".into());
            }
            Self::Blocks { path, .. } => (path, DispatchKind::Blocks),
            Self::Append { path, .. } => (path, DispatchKind::Append),
            Self::File {
                path, operation, ..
            } => (
                path,
                match operation {
                    FileOperation::Get(_)
                    | FileOperation::GetRange(..)
                    | FileOperation::GetLocalForRecovery(_) => DispatchKind::FileRead,
                    FileOperation::Put(..) => DispatchKind::FileWrite,
                    FileOperation::Delete(_) => DispatchKind::Unsupported,
                },
            ),
            Self::Files { path, .. }
            | Self::ValidateFilePaths { path, .. }
            | Self::FilePathsPage { path, .. } => (path, DispatchKind::FileInventory),
            Self::Create { path, .. } | Self::Close { path, .. } => {
                (path, DispatchKind::Unsupported)
            }
            #[cfg(test)]
            Self::TestPause { .. }
            | Self::TestPauseWithoutBudget { .. }
            | Self::TestPanic { .. } => {
                return Err("managed storage admission does not support test commands".into());
            }
        };
        Ok(Dispatch {
            path: path.clone(),
            kind,
        })
    }
}

impl BackendWorker {
    pub(crate) fn with_admission(&self, admission: Arc<dyn Admission>) -> Self {
        let mut worker = self.clone();
        worker.admission = Some(admission);
        worker
    }

    pub(super) async fn send_with_admission(
        &self,
        queued: QueuedCommand,
        admission: &dyn Admission,
        stop: &mut watch::Receiver<bool>,
    ) -> Result<(), String> {
        let dispatch = queued.command.dispatch()?;
        // Never hold the state guard while waiting for queue space.
        let permit = tokio::select! {
            biased;
            _ = backend_stop_requested(stop) => return Err("storage worker stopped".into()),
            permit = self.sender.reserve() => permit.map_err(|_| "storage worker stopped".to_string())?,
        };
        let guard = tokio::select! {
            biased;
            _ = backend_stop_requested(stop) => return Err("storage worker stopped".into()),
            guard = admission.admit(&dispatch) => guard?,
        };
        // There is no suspension, task spawn, or caller-owned future between
        // successful admission (including journal promotion) and queue commit.
        // A successfully promoted mutation is admitted even if a concurrent
        // storage shutdown wins immediately afterward; its journal owns recovery.
        permit.send(queued);
        drop(guard);
        Ok(())
    }
}
