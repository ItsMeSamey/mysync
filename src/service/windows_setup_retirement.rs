//! Only the adapter/address setup transaction can discharge this prerequisite.
use std::future::Future;

#[derive(Clone, Copy)]
pub(crate) enum SetupRetirementGate {
    /// The original setup never crossed its native commit boundary.
    BeforeNativeCommit,
    /// Exact authenticated terminal setup cleanup from the original helper.
    VerifiedSetupOnly,
    Unconfirmed,
}

impl SetupRetirementGate {
    pub(crate) fn complete(self) -> bool {
        matches!(self, Self::BeforeNativeCommit | Self::VerifiedSetupOnly)
    }
}

pub(crate) async fn release_original_after_setup<F, E>(
    retirement: SetupRetirementGate,
    release_original: impl FnOnce() -> F,
) -> bool
where
    F: Future<Output = Result<bool, E>>,
{
    if !retirement.complete() {
        return false;
    }
    matches!(release_original().await, Ok(true))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    #[tokio::test]
    async fn old_cleanup_order_restores_an_exclusion_while_original_helper_is_unresolved() {
        let exclusion_installed = Cell::new(true);
        let restore = || async {
            exclusion_installed.set(false);
            Ok::<_, ()>(true)
        };
        let old_reported_closed =
            restore().await == Ok(true) && SetupRetirementGate::Unconfirmed.complete();
        assert!(!old_reported_closed);
        assert!(!exclusion_installed.get());
    }

    #[tokio::test]
    async fn unresolved_helper_preserves_exclusion_and_verified_retry_rejoins_release() {
        let calls = Cell::new(0);
        let exclusion_installed = Cell::new(true);
        let release = || async {
            let next = calls.get() + 1;
            calls.set(next);
            if next == 1 {
                return Ok::<_, ()>(false);
            }
            exclusion_installed.set(false);
            Ok(true)
        };

        // The former left operand reached release even when the helper still
        // held its original ownership. No attempt may enter that side now.
        assert!(!release_original_after_setup(SetupRetirementGate::Unconfirmed, release).await);
        assert_eq!(calls.get(), 0);
        assert!(exclusion_installed.get());

        assert!(
            !release_original_after_setup(SetupRetirementGate::VerifiedSetupOnly, release).await
        );
        assert_eq!(calls.get(), 1);
        assert!(exclusion_installed.get());
        assert!(
            release_original_after_setup(SetupRetirementGate::VerifiedSetupOnly, release).await
        );
        assert_eq!(calls.get(), 2);
        assert!(!exclusion_installed.get());
    }

    #[tokio::test]
    async fn no_native_commit_may_release_the_original_protection() {
        assert!(
            release_original_after_setup(SetupRetirementGate::BeforeNativeCommit, || async {
                Ok::<_, ()>(true)
            })
            .await
        );
    }
}
