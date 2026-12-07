//! Recovery-only operation; called after exact installed-role/root/inherited-socket validation.
use super::*;
use crate::host_recovery_protocol::{KernelRecoveryOutcome, RecoveryReceipt, RecoveryRequest};

pub async fn recover_exit(
    user: InvokingUser,
    request: &RecoveryRequest,
) -> std::result::Result<RecoveryReceipt, FailureCode> {
    // Recovery requires the existing administrator-owned journal, not a new installation or pool.
    trusted_path(Path::new(JOURNAL_DIRECTORY), true)
        .map_err(|_| FailureCode::CapabilityUnavailable)?;
    crate::helper_setup::trusted_network_program(Path::new(IP))
        .map_err(|_| FailureCode::CapabilityUnavailable)?;
    crate::helper_setup::trusted_network_program(Path::new(NFT))
        .map_err(|_| FailureCode::CapabilityUnavailable)?;
    let lock_path = Path::new(JOURNAL_DIRECTORY).join("allocator.lock");
    let allocator = OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32)
        .open(lock_path)
        .map_err(|_| FailureCode::CleanupPending)?;
    let stat = allocator
        .metadata()
        .map_err(|_| FailureCode::CleanupPending)?;
    if !stat.is_file()
        || stat.uid() != 0
        || stat.nlink() != 1
        || stat.permissions().mode() & 0o077 != 0
    {
        return Err(FailureCode::CleanupPending);
    }
    rustix::fs::flock(
        &allocator,
        rustix::fs::FlockOperation::NonBlockingLockExclusive,
    )
    .map_err(|_| FailureCode::PoolUnavailable)?;
    let selected = if let Some(lease) = request.expected_lease {
        let generation: String = lease.0.iter().map(|byte| format!("{byte:02x}")).collect();
        let path = Path::new(JOURNAL_DIRECTORY).join(format!("{generation}.json"));
        let journal = read_selected(&path)?;
        if journal.lease_id != lease
            || journal.invoking_uid != user.uid()
            || journal
                .request_nonce
                .is_some_and(|nonce| nonce != request.open_nonce)
        {
            return Err(FailureCode::InvalidRequest);
        }
        (path, journal)
    } else {
        // An uncertain Open can be recovered by its nonce only for newer journals that actually
        // persisted that nonce. A missing historical binding is never guessed from time or PID.
        let mut selected = None;
        for (index, entry) in std::fs::read_dir(JOURNAL_DIRECTORY)
            .map_err(|_| FailureCode::CleanupPending)?
            .enumerate()
        {
            if index >= 1024 {
                return Err(FailureCode::CleanupPending);
            }
            let path = entry.map_err(|_| FailureCode::CleanupPending)?.path();
            if path.extension().and_then(|value| value.to_str()) != Some("json") {
                continue;
            }
            let journal = read_selected(&path)?;
            if journal.invoking_uid == user.uid()
                && journal.request_nonce == Some(request.open_nonce)
            {
                if selected.is_some() {
                    return Err(FailureCode::CleanupPending);
                }
                selected = Some((path, journal));
            }
        }
        selected.ok_or(FailureCode::CleanupPending)?
    };
    let (path, journal) = selected;
    let namespace =
        std::fs::metadata("/proc/self/ns/net").map_err(|_| FailureCode::CapabilityUnavailable)?;
    let boot = std::fs::read_to_string("/proc/sys/kernel/random/boot_id")
        .map_err(|_| FailureCode::CapabilityUnavailable)?;
    // Exact shared cleanup: observe old generation gone, remove only its tagged firewall,
    // observe original interface/route absence, and durably close the original root journal.
    // The shared historical predicate proves route removal, but permits an exact old link with
    // no route. Recovery's stronger resource receipt requires that link itself to be absent.
    if !journal.interface.is_empty() {
        let links = command(
            Path::new(IP),
            &["-j", "link", "show"],
            None,
            "confirm recovered link absence",
        )
        .await
        .map_err(|_| FailureCode::CleanupPending)?;
        let links: Vec<serde_json::Value> =
            serde_json::from_slice(&links).map_err(|_| FailureCode::CleanupPending)?;
        if has_owned_link(&links, &journal) {
            return Err(FailureCode::CleanupPending);
        }
    }
    let journal = reconcile_departed_journal(user, &path, journal, &namespace, &boot).await?;
    let receipt = RecoveryReceipt {
        request_id: request.request_id,
        recorded_open_nonce: journal.request_nonce,
        lease_id: journal.lease_id,
        invoking_uid: user.uid(),
        original_owner_pid: journal.owner_pid,
        original_owner_start_ticks: journal.owner_start_ticks,
        original_owner_boot_id: journal.owner_boot_id,
        namespace_device: journal.namespace_device,
        namespace_inode: journal.namespace_inode,
        cleanup: KernelRecoveryOutcome {
            original_owner_generation_gone_observed: true,
            owned_firewall_removed: true,
            original_link_and_route_absent: true,
            journal_finalized: true,
        },
        root_journal_closed: true,
    };
    if !receipt.validates(request, user.uid()) {
        return Err(FailureCode::CleanupPending);
    }
    // Keep the allocator held until the completed observation has been constructed. No mark/table
    // allocation or Open/Activate dispatch occurred; the entry worker sends this exact receipt next.
    drop(allocator);
    Ok(receipt)
}
fn read_selected(path: &Path) -> std::result::Result<ExitCleanupJournal, FailureCode> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32)
        .open(path)
        .map_err(|_| FailureCode::CleanupPending)?;
    let stat = file.metadata().map_err(|_| FailureCode::CleanupPending)?;
    if !stat.is_file()
        || stat.uid() != 0
        || stat.nlink() != 1
        || stat.permissions().mode() & 0o077 != 0
        || stat.len() > 8192
    {
        return Err(FailureCode::CleanupPending);
    }
    let mut bytes = Vec::new();
    file.take(8193)
        .read_to_end(&mut bytes)
        .map_err(|_| FailureCode::CleanupPending)?;
    if bytes.len() > 8192 {
        return Err(FailureCode::CleanupPending);
    }
    let journal: ExitCleanupJournal =
        serde_json::from_slice(&bytes).map_err(|_| FailureCode::CleanupPending)?;
    validate_cleanup_journal(path, &journal)?;
    Ok(journal)
}
